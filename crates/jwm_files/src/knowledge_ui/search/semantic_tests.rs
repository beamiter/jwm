//! Opt-in native exercise of the Files controls with a real local embedding model.

use super::{TextIndex, display_path, text_workspace};
use gtk4::{self as gtk, gio, glib, prelude::*};
use jwm_file_core::Cancellation;
use jwm_knowledge::store::{ReadingState, Store};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const GEOMETRY: &str = "\n# 分离轴定理\n把两个凸多面体沿各候选方向投影。如果任一方向上的投影区间没有重叠，就能确定两者不发生碰撞。候选轴包括面法线和边向量叉积。\n";
const PARAPHRASE: &str = "如何识别三维形体互相穿透？";

fn widget<T: IsA<gtk::Widget>>(root: &gtk::Widget, name: &str) -> T {
    fn find(root: &gtk::Widget, name: &str) -> Option<gtk::Widget> {
        if root.widget_name() == name {
            return Some(root.clone());
        }
        let mut child = root.first_child();
        while let Some(widget) = child {
            if let Some(found) = find(&widget, name) {
                return Some(found);
            }
            child = widget.next_sibling();
        }
        None
    }
    find(root, name)
        .and_downcast::<T>()
        .unwrap_or_else(|| panic!("missing widget {name}"))
}

fn until(reason: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(45);
    while !ready() {
        assert!(Instant::now() < deadline, "semantic UI timed out: {reason}");
        for _ in 0..16 {
            if !glib::MainContext::default().iteration(false) {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn first_path(results: &gtk::ListBox, path: &Path) -> bool {
    results.row_at_index(0).is_some_and(|row| {
        row.is_mapped() && row.tooltip_text().as_deref() == Some(display_path(path).as_str())
    })
}

fn selected_text(reader: &gtk::TextView) -> Option<String> {
    let buffer = reader.buffer();
    let (start, end) = buffer.selection_bounds()?;
    let tag = buffer.tag_table().lookup(super::super::QUOTE_TAG)?;
    (start.starts_tag(Some(&tag)) && end.ends_tag(Some(&tag)))
        .then(|| buffer.text(&start, &end, false).to_string())
}

fn whole_page_highlighted(reader: &gtk::TextView, expected: &str) -> bool {
    let buffer = reader.buffer();
    let start = buffer.start_iter();
    let end = buffer.end_iter();
    buffer.text(&start, &end, false) == expected
        && buffer
            .tag_table()
            .lookup(super::super::QUOTE_TAG)
            .is_some_and(|tag| start.starts_tag(Some(&tag)) && end.ends_tag(Some(&tag)))
}

#[test]
#[ignore = "requires an isolated native display, XDG directories and the local Ollama Qwen model"]
fn native_semantic_search_builds_ranks_and_opens_verified_passages() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("isolated XDG_DATA_HOME"));
    let state = PathBuf::from(std::env::var_os("XDG_STATE_HOME").expect("isolated XDG_STATE_HOME"));
    assert!(data.starts_with(std::env::temp_dir()) && state.starts_with(std::env::temp_dir()));
    std::env::var("JWM_KNOWLEDGE_OLLAMA_PORT")
        .expect("isolated local-only Ollama port")
        .parse::<u16>()
        .expect("numeric loopback Ollama port");
    gtk::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_property("gtk-enable-animations", false);

    let source = data.join(format!("jwm-semantic-native-{}", std::process::id()));
    fs::create_dir_all(&source).unwrap();
    let geometry = source.join("02-geometry.md");
    let throttle = source.join("03-throttle.md");
    let pdf = source.join("05-layout.pdf");
    // Keep the real model's passage unchanged while exercising deep source
    // offsets beyond the ordinary file preview and legacy vector prefix.
    let leading_space = format!("{}\n", " ".repeat(1023)).repeat(160);
    let geometry_text = format!("{leading_space}{GEOMETRY}");
    assert!(geometry_text.find(GEOMETRY).unwrap() > jwm_file_core::TEXT_PREVIEW_LIMIT);
    fs::write(&geometry, &geometry_text).unwrap();
    fs::write(&throttle, "# Token bucket\nA bucket accumulates permits at a steady cadence up to a fixed capacity. Requests consume tokens.").unwrap();
    fs::write(source.join("01-archive.md"), "# Archive rotation\nThe operator periodically copies closed image archives to removable storage. A weekly manifest records content hashes.").unwrap();
    fs::write(source.join("04-assembly.md"), "# 维护零件\n按照维修手册释放机械压力。每个轴承的外壳上应标注生产批次，装配时对照规格表检查公差。").unwrap();
    fs::write(
        &pdf,
        include_bytes!("../../../../jwm_pdf/tests/fixtures/layout.pdf"),
    )
    .unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store
        .create_space("Multilingual semantic evidence")
        .unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();
    let collection = store.create_collection(space, "已核对 推导").unwrap();
    let collected = text_workspace::register_text(
        &mut store,
        space,
        &source,
        Path::new("02-geometry.md"),
        &Cancellation::default(),
    )
    .unwrap();
    store
        .set_membership(space, collection, collected.document_id(), true)
        .unwrap();
    store
        .set_reading_state(space, collected.document_id(), ReadingState::Reading)
        .unwrap();
    let root = store.roots(space).unwrap().remove(0);
    let scan = TextIndex::from_environment()
        .unwrap()
        .rebuild(&store, space, &root, &Cancellation::default())
        .unwrap();
    assert_eq!((scan.indexed, scan.pdf_text_pages), (5, 2));
    drop(store);

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.SemanticSearchAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &source,
        &source,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    let tree = window.upcast_ref::<gtk::Widget>();
    let entry = widget::<gtk::Entry>(tree, "jwm-knowledge-query");
    let submit = widget::<gtk::Button>(tree, "jwm-knowledge-search");
    let toggle = widget::<gtk::CheckButton>(tree, "jwm-knowledge-semantic-toggle");
    let build = widget::<gtk::Button>(tree, "jwm-knowledge-semantic-build");
    let build_status = widget::<gtk::Label>(tree, "jwm-knowledge-semantic-status");
    let index_status = widget::<gtk::Label>(tree, "jwm-knowledge-index-status");
    let results = widget::<gtk::ListBox>(tree, "jwm-knowledge-search-results");
    let summary = widget::<gtk::Label>(tree, "jwm-knowledge-search-summary");
    let reader = widget::<gtk::TextView>(tree, "jwm-knowledge-reader");
    let pdf_reader = widget::<gtk::TextView>(tree, "jwm-knowledge-pdf-text");
    let pdf_page = widget::<gtk::Label>(tree, "jwm-knowledge-pdf-page");
    let status = widget::<gtk::Label>(tree, "jwm-knowledge-status");
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    until("the lexical index and active source have settled", || {
        toggle.is_mapped() && toggle.is_sensitive() && index_status.text().contains("已索引 5 项")
    });
    assert!(!toggle.is_active() && !build.is_visible());

    let query = |text: &str| {
        entry.set_text(text);
        until("search input becomes available", || submit.is_sensitive());
        submit.emit_clicked();
    };
    query("分离轴定理");
    until("an ordinary lexical result is visible", || {
        first_path(&results, &geometry)
    });
    assert!(!summary.text().contains("语义"));

    toggle.set_active(true);
    until(
        "explicit opt-in falls back to the same lexical hit before the build",
        || {
            build.is_mapped()
                && summary.text().contains("已显示词法结果")
                && first_path(&results, &geometry)
        },
    );
    query(PARAPHRASE);
    until(
        "the unbuilt index yields no lexical results for the paraphrase",
        || summary.text().contains("已显示词法结果") && results.row_at_index(0).is_none(),
    );
    build.emit_clicked();
    assert!(build_status.text().contains("正在"));
    assert!(
        submit.is_sensitive(),
        "semantic build must leave search usable"
    );
    until(
        "the real model finished and the Chinese paraphrase ranked the desired path first",
        || {
            build_status.text().contains("qwen3-embedding:0.6b")
                && summary.text().contains("混合检索")
                && first_path(&results, &geometry)
        },
    );
    assert!(build_status.text().contains("5 份资料"));
    query(&format!(
        "type:note collection:\"已核对 推导\" status:reading {PARAPHRASE}"
    ));
    until(
        "the collected scope admits only its verified source",
        || {
            summary.text().contains("混合检索")
                && first_path(&results, &geometry)
                && results.row_at_index(1).is_none()
        },
    );
    results.emit_by_name::<()>("row-activated", &[&results.row_at_index(0).unwrap()]);
    until(
        "the exact Chinese source is open with the verified source passage selected",
        || reader.is_mapped() && selected_text(&reader).as_deref() == Some(GEOMETRY.trim()),
    );
    let buffer = reader.buffer();
    assert_eq!(
        buffer.text(&buffer.start_iter(), &buffer.end_iter(), false),
        geometry_text
    );
    assert_eq!(status.text(), "已定位核对后的语义片段。");

    query("rotated evidence");
    until("the real PDF result is ranked first", || {
        first_path(&results, &pdf)
    });
    let pdf_row = results.row_at_index(0).unwrap();
    let detail = pdf_row
        .child()
        .and_then(|row| row.first_child())
        .and_then(|title| title.next_sibling())
        .and_downcast::<gtk::Label>()
        .unwrap();
    assert!(
        detail.text().contains("语义命中第 2 页"),
        "{}",
        detail.text()
    );
    results.emit_by_name::<()>("row-activated", &[&pdf_row]);
    until("the PDF reader opens the inferred physical page", || {
        !pdf_page.text().is_empty()
    });
    assert_eq!(pdf_page.text(), "2 / 3");
    assert!(
        pdf_reader.is_mapped(),
        "the loaded PDF reader must be visible"
    );
    let buffer = pdf_reader.buffer();
    assert!(
        whole_page_highlighted(&pdf_reader, "Rotated evidence"),
        "PDF reader text {:?}, status {:?}",
        buffer.text(&buffer.start_iter(), &buffer.end_iter(), false),
        status.text(),
    );

    let before_refresh = Store::from_environment().unwrap();
    let index = TextIndex::from_environment().unwrap();
    let cancel = Cancellation::default();
    let prior = index.index_revision(&before_refresh, space, &root).unwrap();
    let new_note = source.join("06-new.md");
    fs::write(&new_note, "retained-refresh-proof").unwrap();
    until(
        "the new file is published in the live lexical catalog",
        || {
            index
                .index_revision(&before_refresh, space, &root)
                .is_ok_and(|revision| revision.is_some() && revision != prior)
                && index
                    .search_page(
                        &before_refresh,
                        space,
                        "retained-refresh-proof",
                        None,
                        1,
                        &cancel,
                    )
                    .is_ok_and(|page| {
                        page.search
                            .hits
                            .first()
                            .is_some_and(|hit| hit.path() == new_note)
                    })
        },
    );
    until("the live watcher marks the old search page expired", || {
        summary.text().contains("搜索结果已过期")
    });
    query(PARAPHRASE);
    until(
        "an unchanged deep semantic passage remains available after publication",
        || summary.text().contains("已核对未变更的片段") && first_path(&results, &geometry),
    );

    until("the reader finishes opening the source", || {
        submit.is_sensitive()
    });
    toggle.set_active(false);
    until("semantic search controls are hidden", || {
        !build.is_visible() && !build_status.is_visible()
    });
    query(PARAPHRASE);
    until(
        "the existing semantic cache is bypassed in model-free browsing",
        || {
            summary.text().contains("已索引来源没有命中")
                && !summary.text().contains("语义")
                && results.row_at_index(0).is_none()
        },
    );
    query("token bucket");
    until(
        "a new model-free lexical query returns the exact text result",
        || first_path(&results, &throttle),
    );
    assert!(!summary.text().contains("qwen3"));
    window.destroy();
    fs::remove_dir_all(&source).unwrap();
}
