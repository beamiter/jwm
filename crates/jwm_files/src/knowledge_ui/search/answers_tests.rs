//! Native acceptance for explicit answers and model-free citation readback.

use super::{TextIndex, display_path, text_workspace};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::Cancellation;
use jwm_knowledge::store::Store;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const QUOTE: &str = "Voyager 2 flew past Neptune on August 25, 1989.";
const QUERY: &str = "Which planet did Voyager 2 fly past in 1989?";

fn find(root: &gtk::Widget, predicate: &impl Fn(&gtk::Widget) -> bool) -> Option<gtk::Widget> {
    if predicate(root) {
        return Some(root.clone());
    }
    let mut next = root.first_child();
    while let Some(child) = next {
        if let Some(found) = find(&child, predicate) {
            return Some(found);
        }
        next = child.next_sibling();
    }
    None
}

fn widget<T: IsA<gtk::Widget>>(root: &impl IsA<gtk::Widget>, name: &str) -> T {
    find(root.as_ref(), &|widget| widget.widget_name() == name)
        .and_downcast::<T>()
        .unwrap_or_else(|| panic!("missing widget {name}"))
}

fn until(reason: &str, seconds: u64, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "native answer timed out ({reason})"
        );
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn isolated_directory(name: &str) -> PathBuf {
    let path =
        PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("set an isolated {name}")));
    assert!(
        path.canonicalize()
            .unwrap()
            .starts_with(std::env::temp_dir().canonicalize().unwrap())
    );
    path
}

fn visible_result(results: &gtk::ListBox, path: &Path) -> bool {
    results.row_at_index(0).is_some_and(|row| {
        row.is_mapped() && row.tooltip_text().as_deref() == Some(display_path(path).as_str())
    })
}

fn answer_window() -> Option<gtk::Window> {
    gtk::Window::list_toplevels()
        .into_iter()
        .find(|window| window.widget_name() == "jwm-knowledge-answer" && window.is_mapped())
        .and_downcast()
}

#[test]
#[ignore = "requires an isolated native display and accepts an optional local Ollama model"]
fn native_answer_reverifies_exact_citations_and_rejects_stale_sources() {
    let data = isolated_directory("XDG_DATA_HOME");
    isolated_directory("XDG_STATE_HOME");
    isolated_directory("XDG_CONFIG_HOME");
    isolated_directory("XDG_CACHE_HOME");
    let model_enabled = std::env::var_os("JWM_ANSWER_OLLAMA_MODEL").is_some();
    if model_enabled {
        let port = std::env::var("JWM_ANSWER_OLLAMA_PORT")
            .expect("isolated local-only Ollama port")
            .parse::<u16>()
            .expect("numeric loopback Ollama port");
        assert_ne!(
            port, 11434,
            "use a private cloud-disabled daemon for the fixture"
        );
        std::env::var("JWM_ANSWER_OLLAMA_DIGEST").expect("pinned local model digest");
    }
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);

    let sources = data.join(format!("jwm-answer-native-{}", std::process::id()));
    fs::create_dir(&sources).unwrap();
    let mission = sources.join("voyager.md");
    let original =
        format!("# Voyager 2 planetary flyby record\n\nResearch question: {QUERY}\n\n{QUOTE}\n");
    fs::write(&mission, &original).unwrap();
    fs::write(
        sources.join("archive.md"),
        "# Archive rotation\nThe operator files a weekly manifest.\n",
    )
    .unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Voyager citation fixture").unwrap();
    text_workspace::attach_root(&mut store, space, &sources).unwrap();
    let root = store.roots(space).unwrap().remove(0);
    let scan = TextIndex::from_environment()
        .unwrap()
        .rebuild(&store, space, &root, &Cancellation::default())
        .unwrap();
    assert_eq!(scan.indexed, 2);
    drop(store);

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.AnswerAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &sources,
        &sources,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let entry = widget::<gtk::Entry>(&window, "jwm-knowledge-query");
    let submit = widget::<gtk::Button>(&window, "jwm-knowledge-search");
    let toggle = widget::<gtk::CheckButton>(&window, "jwm-knowledge-semantic-toggle");
    let results = widget::<gtk::ListBox>(&window, "jwm-knowledge-search-results");
    let summary = widget::<gtk::Label>(&window, "jwm-knowledge-search-summary");
    let index_status = widget::<gtk::Label>(&window, "jwm-knowledge-index-status");
    let answer = widget::<gtk::Button>(&window, "jwm-knowledge-search-answer");

    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    until("the lexical index becomes visible", 20, || {
        entry.is_mapped() && index_status.text().contains("已索引 2 项")
    });
    assert!(!toggle.is_active());
    assert!(!answer.is_sensitive());
    assert!(answer_window().is_none());
    entry.set_text(QUERY);
    until("the lexical submit button is usable", 15, || {
        submit.is_sensitive()
    });
    submit.emit_clicked();
    until(
        "the ordinary lexical hit enables explicit generation",
        20,
        || visible_result(&results, &mission) && answer.is_mapped() && answer.is_sensitive(),
    );
    assert!(results.row_at_index(1).is_none());
    assert!(!summary.text().contains("语义"));
    assert!(answer_window().is_none());

    answer.emit_clicked();
    until("the native answer dialog maps", 10, || {
        answer_window().is_some()
    });
    let dialog = answer_window().unwrap();
    assert_eq!(
        dialog.transient_for().as_ref(),
        Some(window.upcast_ref::<gtk::Window>())
    );
    let status = widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-status");
    until("the answer or verified evidence finishes", 105, || {
        !status.text().contains("正在核对来源")
    });
    if model_enabled {
        assert_eq!(status.text(), "从已核对资料摘取的回答");
    } else {
        assert_eq!(
            status.text(),
            "未配置本机生成模型。可查看已核对的资料片段。"
        );
    }
    let claim = find(dialog.upcast_ref(), &|candidate| {
        candidate.downcast_ref::<gtk::Label>().is_some_and(|label| {
            label.is_mapped()
                && if model_enabled {
                    label.text() == QUOTE
                } else {
                    label.text().contains(QUOTE)
                }
        })
    });
    assert!(
        claim.is_some(),
        "the displayed answer should contain the exact Voyager quote"
    );

    let verify = widget::<gtk::Button>(&dialog, "jwm-knowledge-answer-verify");
    let details = verify.prev_sibling().and_downcast::<gtk::Label>().unwrap();
    let passage = verify.next_sibling().and_downcast::<gtk::Label>().unwrap();
    assert!(verify.is_mapped() && verify.is_sensitive());
    assert!(details.text().contains("voyager.md") && details.text().contains("字节"));
    assert!(!passage.is_visible());
    verify.emit_clicked();
    until("the cited original passage is reverified", 20, || {
        verify.is_sensitive() && passage.is_visible() && passage.text().contains(QUOTE)
    });
    assert_eq!(passage.text(), original.trim());

    let replacement_marker = "New source bytes after the answer was displayed.";
    fs::write(&mission, format!("{replacement_marker}\n{QUOTE}\n")).unwrap();
    verify.emit_clicked();
    until("the stale citation has been refused", 20, || {
        verify.is_sensitive() && passage.text().starts_with("知识库操作失败：")
    });
    assert!(
        passage.text().contains("search result has expired"),
        "{}",
        passage.text()
    );
    assert!(!passage.text().contains(QUOTE) && !passage.text().contains(replacement_marker));

    dialog.close();
    until("the transient answer dialog closes", 10, || {
        answer_window().is_none()
    });
    assert!(window.is_mapped());
    window.destroy();
    fs::remove_dir_all(&sources).unwrap();
}
