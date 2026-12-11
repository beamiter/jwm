use super::*;
use std::{fs, path::PathBuf};
#[test]
#[ignore = "requires isolated GTK/XDG and WebKitGTK 6"]
fn native_report_viewport_changes_css_width_reload_and_retains_draft() {
    gtk::init().unwrap();
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(data.starts_with("/tmp"));
    let folder = data.join("report-viewport");
    fs::create_dir(&folder).unwrap();
    let html = r#"<h1>Responsive report</h1><script>let count=0;addEventListener('message',e=>{if(e.source!==parent)return;if(e.data==='increment')++count;parent.postMessage({tag:'viewport-test',width:innerWidth,count},'*');});</script>"#;
    let path = folder.join("report.html");
    fs::write(&path, html).unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("HTML viewport acceptance").unwrap();
    let identity = local_source::root_identity(&folder).unwrap();
    store
        .allow_root(space, &folder, &identity.key_bytes())
        .unwrap();
    let file = crate::knowledge_ui::source_browser::catalog::scan_roots(
        &store.roots(space).unwrap(),
        &[],
        &Cancellation::default(),
    )
    .unwrap()
    .files
    .remove(0);
    let source = Source::from_file(space, &file).unwrap();
    let stack = gtk::Stack::new();
    stack.add_named(&gtk::Label::new(Some("native source")), Some("text"));
    let pane = Pane::new(&stack);
    stack.add_named(pane.widget(), Some("interactive"));
    let body = gtk::Box::new(gtk::Orientation::Vertical, 0);
    body.append(pane.button());
    body.append(&stack);
    stack.set_vexpand(true);
    let window = gtk::Window::builder()
        .default_width(1700)
        .default_height(750)
        .child(&body)
        .build();
    window.present();
    pane.set_source(Some(source.clone()));
    pane.button.set_active(true);
    assert!(pane.html_controls.is_visible());
    glib::MainContext::default().block_on(async {
        glib::future_with_timeout(Duration::from_secs(25), async {
            ready(&pane).await;
            while width(&pane).await == 0.0 {
                glib::timeout_future(Duration::from_millis(20)).await;
            }
            let available = eval(&pane, "String(document.documentElement.clientWidth)")
                .await
                .parse::<f64>()
                .unwrap();
            assert!(available > 1024.0, "wide native viewport: {available}");
            eval(
                &pane,
                "document.querySelector('iframe').contentWindow.postMessage('increment','*'); 'ok'",
            )
            .await;
            for (id, cap) in [
                ("768", 768.0),
                ("1024", 1024.0),
                ("1440", 1440.0),
                ("100%", f64::MAX),
            ] {
                assert!(pane.viewport.set_active_id(Some(id)));
                loop {
                    let width = width(&pane).await;
                    if (width - available.min(cap)).abs() < 2.0 {
                        break;
                    }
                }
                assert_eq!(
                    eval(&pane, "String(window.__viewportState.count)").await,
                    "1",
                    "viewport change preserves report JS state"
                );
            }
            let old = pane
                .presentation
                .borrow()
                .as_ref()
                .unwrap()
                .0
                .widget()
                .clone();
            pane.reload.emit_clicked();
            ready(&pane).await;
            assert_ne!(
                pane.presentation.borrow().as_ref().unwrap().0.widget(),
                &old
            );
            while width(&pane).await == 0.0 {
                glib::timeout_future(Duration::from_millis(20)).await;
            }
            assert_eq!(
                eval(&pane, "String(window.__viewportState.count)").await,
                "0",
                "reload starts a fresh report document"
            );
            // Rebuild from retained editor content, without writing the source.
            pane.editor.toggle().set_active(true);
            let editor = descendants(pane.editor.widget().upcast_ref())
                .into_iter()
                .find_map(|w| {
                    (w.widget_name() == "jwm-knowledge-live-editor-text")
                        .then(|| w.downcast::<gtk::TextView>().ok())
                        .flatten()
                })
                .unwrap();
            let draft = format!("{html}<p>unsaved viewport draft</p>");
            editor.buffer().set_text(&draft);
            ready(&pane).await;
            pane.viewport.set_active_id(Some("768"));
            pane.reload.emit_clicked();
            ready(&pane).await;
            assert_eq!(pane.editor.text().as_deref(), Some(draft.as_str()));
            assert!(
                pane.editor.toggle().is_active(),
                "reload preserves the open editing mode"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), html);
            let output = export::document(source.clone(), Some(draft)).await.unwrap();
            assert!(output.contains("unsaved viewport draft"));
            assert!(
                !output.contains("--jwm-report-viewport"),
                "viewport is a viewer preference, not exported document CSS"
            );
        })
        .await
        .expect("native HTML viewport/reload did not complete");
    });
    pane.set_source(None);
    assert!(!pane.html_controls.is_visible());
    window.close();
}
async fn eval(pane: &Pane, script: &str) -> String {
    let engine = pane
        .presentation
        .borrow()
        .as_ref()
        .unwrap()
        .0
        .evaluation_handle();
    engine.evaluate(script).await.unwrap()
}
async fn ready(pane: &Pane) {
    loop {
        let has_presentation = pane.presentation.borrow().is_some();
        if has_presentation
            && eval(
                pane,
                "!!document.querySelector('iframe') && document.readyState==='complete'",
            )
            .await
                == "true"
        {
            return;
        }
        glib::timeout_future(Duration::from_millis(25)).await;
    }
}
async fn width(pane: &Pane) -> f64 {
    eval(pane,"if(!window.__viewportListener){addEventListener('message',e=>{if(e.source===document.querySelector('iframe')?.contentWindow&&e.data?.tag==='viewport-test')window.__viewportState=e.data;});window.__viewportListener=true;}document.querySelector('iframe').contentWindow.postMessage('measure','*'); 'ok'").await;
    glib::timeout_future(Duration::from_millis(25)).await;
    eval(pane, "String(window.__viewportState?.width || 0)")
        .await
        .parse()
        .unwrap()
}
fn descendants(root: &gtk::Widget) -> Vec<gtk::Widget> {
    let mut out = vec![];
    let mut pending = vec![root.clone()];
    while let Some(w) = pending.pop() {
        let mut child = w.first_child();
        while let Some(c) = child {
            child = c.next_sibling();
            pending.push(c);
        }
        out.push(w);
    }
    out
}
