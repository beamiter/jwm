//! Real XTest wheel regression: JavaScript only observes the opaque frame.
use super::*;
use std::{fs, path::PathBuf, process::Command};

#[test]
#[ignore = "requires isolated Xvfb X11, xdotool and WebKitGTK 6"]
fn native_canvas_real_wheel_scrolls_docked_split_and_expanded() {
    assert_eq!(std::env::var("GDK_BACKEND").unwrap(), "x11");
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    assert!(data.starts_with("/tmp"));
    let folder = data.join("wheel-report");
    fs::create_dir(&folder).unwrap();
    let path = folder.join("wheel.canvas.tsx");
    fs::write(&path,r#"export default function WheelReport(){return <div style={{padding:16}}><h1>Native wheel regression</h1>{Array.from({length:120},(_,i)=><section key={i} style={{minHeight:72,padding:12,borderBottom:'1px solid #cccccc'}}>Verified row {i+1}: scrolling must work through real X11 wheel input.</section>)}</div>}"#).unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Native Canvas wheel").unwrap();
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
    gtk::init().unwrap();
    let stack = gtk::Stack::new();
    stack.add_named(&gtk::Label::new(Some("native source")), Some("text"));
    let pane = Pane::new(&stack);
    stack.add_named(pane.widget(), Some("interactive"));
    let column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    column.set_hexpand(true);
    column.set_vexpand(true);
    column.append(pane.button());
    column.append(&stack);
    stack.set_vexpand(true);
    let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 4);
    sidebar.set_size_request(160, -1);
    sidebar.append(&gtk::Label::new(Some("Knowledge sources")));
    let body = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    body.append(&sidebar);
    body.append(&column);
    let window = gtk::Window::builder()
        .title("JWM Canvas Wheel Regression")
        .default_width(1280)
        .default_height(760)
        .child(&body)
        .build();
    window.present();
    pane.set_source(Some(Source::from_file(space, &file).unwrap()));
    pane.button.set_active(true);
    glib::MainContext::default().block_on(async {
        glib::future_with_timeout(Duration::from_secs(35), async {
            while pane.presentation.borrow().is_none() {
                glib::timeout_future(Duration::from_millis(25)).await;
            }
            glib::timeout_future(Duration::from_millis(200)).await;
            let xid = xdotool(&[
                "search",
                "--onlyvisible",
                "--name",
                "^JWM Canvas Wheel Regression$",
            ])
            .trim()
            .lines()
            .next()
            .unwrap()
            .to_owned();
            xdotool(&["windowfocus", "--sync", &xid]);
            let mut docked_width = 0.0;
            for mode in ["docked", "split", "expanded"] {
                if mode == "split" {
                    pane.editor.toggle().set_active(true);
                }
                if mode == "expanded" {
                    pane.editor.toggle().set_active(false);
                    sidebar.set_visible(false);
                    window.set_default_size(1580, 920);
                }
                glib::timeout_future(Duration::from_millis(200)).await;
                let engine = pane
                    .presentation
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .0
                    .evaluation_handle();
                let bounds = engine
                    .widget()
                    .compute_bounds(&window)
                    .expect("mapped WebKit viewport");
                assert!(
                    bounds.width() > 200.0 && bounds.height() > 200.0,
                    "usable {mode} viewport"
                );
                if mode == "docked" {
                    docked_width = bounds.width();
                }
                if mode == "split" {
                    assert!(
                        bounds.width() < docked_width - 100.0,
                        "real split editor constrains preview width"
                    );
                }
                if mode == "expanded" {
                    assert!(
                        bounds.width() > docked_width,
                        "expanded reader uses wider viewport"
                    );
                }
                let x = (bounds.x() + bounds.width() / 2.0).round().to_string();
                let y = (bounds.y() + bounds.height() / 2.0).round().to_string();
                xdotool(&["mousemove", "--sync", "--window", &xid, &x, &y]);
                // Return to the top only with physical wheel-up events.
                xdotool(&["click", "--repeat", "80", "--delay", "3", "4"]);
                glib::timeout_future(Duration::from_millis(150)).await;
                let before = fraction(&pane).await;
                assert!(before < 0.02, "wheel-up resets real {mode} frame: {before}");
                let started = std::time::Instant::now();
                let after = loop {
                    xdotool(&["click", "--repeat", "8", "--delay", "20", "5"]);
                    glib::timeout_future(Duration::from_millis(100)).await;
                    let position = fraction(&pane).await;
                    if position > before + 0.04 {
                        break position;
                    }
                    assert!(
                        started.elapsed() < Duration::from_secs(6),
                        "real X11 wheel failed in {mode} preview: before={before},after={position}"
                    );
                };
                eprintln!(
                    "{mode}: WebKit {}x{}, real wheel scroll {before:.3} → {after:.3}",
                    bounds.width(),
                    bounds.height()
                );
                assert!(
                    engine
                        .evaluate("document.querySelector('iframe').getAttribute('sandbox')")
                        .await
                        .unwrap()
                        == "allow-scripts",
                    "wheel support must not broaden sandbox access"
                );
            }
        })
        .await
        .expect("real wheel regression timed out");
    });
    pane.set_source(None);
    window.close();
}
async fn fraction(pane: &Pane) -> f64 {
    // First call requests the current inner-frame position; second reads the
    // response. No scrollTo/evaluate input is used by this test.
    let _ = pane.comparison_scroll_fraction().await;
    glib::timeout_future(Duration::from_millis(30)).await;
    pane.comparison_scroll_fraction().await.unwrap()
}
fn xdotool(args: &[&str]) -> String {
    let output = Command::new("xdotool").args(args).output().unwrap();
    assert!(
        output.status.success(),
        "xdotool {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}
