from pathlib import Path
p=Path('crates/jwm_video/src/thumbnail.rs');s=p.read_text();a=s.index('pub fn run_worker(');b=s.index('\n#[cfg(test)]',a)
t=s[a:b]
t=t.replace('    let seconds = seconds.parse', '    let trace_start = Instant::now();\n    let trace = |label| eprintln!("TIMING,{label},{:.6}", trace_start.elapsed().as_secs_f64()*1000.);\n    let seconds = seconds.parse',1)
t=t.replace('    gst::init().map_err(|e| e.to_string())?;', '    trace("validated");\n    gst::init().map_err(|e| e.to_string())?;\n    trace("init");')
t=t.replace('        bin.connect_deep_element_added(|_, _, element| {', '''        let count = std::sync::atomic::AtomicUsize::new(0);
        bin.connect_deep_element_added(move |_, _, element| {
            if count.fetch_add(1, Ordering::Relaxed) < 64 {
                if let Some(factory) = element.factory() {
                    eprintln!("ELEMENT,{},{:.6}", factory.name(), trace_start.elapsed().as_secs_f64()*1000.);
                }
            }''',1)
t=t.replace('    let result = (|| {','    trace("setup");\n    let result = (|| {',1)
t=t.replace('        let began = Instant::now();','        trace("paused");\n        let began = Instant::now();',1)
t=t.replace('        drop(pull()?);','        drop(pull()?);\n        trace("preroll");',1)
t=t.replace('        let sample = pull()?;', '        let sample = pull()?;\n        trace("seek");',1)
t=t.replace('        let mut out = std::io::stdout().lock();','        trace("copied_validated");\n        let mut out = std::io::stdout().lock();',1)
t=t.replace('    let _ = pipeline.set_state(gst::State::Null);','    trace("written");\n    let _ = pipeline.set_state(gst::State::Null);\n    trace("null");',1)
assert t.count('trace("')==9
p.write_text(s[:a]+t+s[b:])
