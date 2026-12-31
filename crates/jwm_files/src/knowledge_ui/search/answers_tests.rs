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

fn citation_action(passage: &gtk::Label, name: &str) -> gtk::Button {
    // Each citation has its own action row. A dialog-wide lookup could
    // silently open the first reference instead of the passage just verified.
    widget(&passage.next_sibling().expect("citation actions"), name)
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

fn source_window() -> Option<gtk::Window> {
    gtk::Window::list_toplevels()
        .into_iter()
        .find(|window| window.widget_name() == "jwm-knowledge-answer-source" && window.is_mapped())
        .and_downcast()
}

fn selected_source_text(reader: &gtk::TextView) -> Option<String> {
    let buffer = reader.buffer();
    buffer
        .selection_bounds()
        .map(|(start, end)| buffer.text(&start, &end, false).to_string())
}

#[test]
#[ignore = "requires an isolated native display with no generation model"]
fn native_answer_from_selected_source_keeps_other_matches_out() {
    let data = isolated_directory("XDG_DATA_HOME");
    isolated_directory("XDG_STATE_HOME");
    isolated_directory("XDG_CONFIG_HOME");
    isolated_directory("XDG_CACHE_HOME");
    assert!(std::env::var_os("JWM_ANSWER_OLLAMA_MODEL").is_none());
    gtk::init().unwrap();

    let sources = data.join(format!("jwm-answer-scope-{}", std::process::id()));
    fs::create_dir(&sources).unwrap();
    let selected = sources.join("mission.md");
    let selected_marker = "Silver mission annotation";
    let other_marker = "Copper mission annotation";
    fs::write(&selected, format!("{QUERY}\n{QUOTE}\n{selected_marker}\n")).unwrap();
    fs::write(
        sources.join("comparison.md"),
        format!("{QUERY}\n{other_marker}\n"),
    )
    .unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Scoped answer fixture").unwrap();
    text_workspace::attach_root(&mut store, space, &sources).unwrap();
    let root = store.roots(space).unwrap().remove(0);
    TextIndex::from_environment()
        .unwrap()
        .rebuild(&store, space, &root, &Cancellation::default())
        .unwrap();
    drop(store);

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.SelectedAnswerAcceptance")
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
    let results = widget::<gtk::ListBox>(&window, "jwm-knowledge-search-results");
    let options = widget::<gtk::MenuButton>(&window, "jwm-knowledge-search-answer-options");
    let submit = widget::<gtk::Button>(&window, "jwm-knowledge-search");
    // Type on the first main-loop turn after mapping, before the async
    // attach can publish its result even with a warm local database.
    let first_map = entry.connect_map(|entry| {
        let entry = entry.clone();
        glib::idle_add_local_full(glib::Priority::HIGH, move || {
            entry.set_text(QUERY);
            entry.set_position(7);
            glib::ControlFlow::Break
        });
    });
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    until("the knowledge search is visible", 20, || entry.is_mapped());
    entry.disconnect(first_map);
    until("the lexical submit button is usable", 15, || {
        submit.is_sensitive()
    });
    assert_eq!(entry.text(), QUERY);
    assert_eq!(
        entry.position(),
        7,
        "attaching the source must not reset the caret"
    );
    submit.emit_clicked();
    until("two source results", 12, || {
        results.row_at_index(1).is_some()
    });
    widget::<gtk::Button>(&window, "jwm-knowledge-search-answer").emit_clicked();
    until(
        "unconfigured model keeps source inspection only",
        12,
        || {
            answer_window().is_some_and(|dialog| {
                widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-status")
                    .text()
                    .starts_with("未配置")
            })
        },
    );
    let unconfigured = answer_window().unwrap();
    assert!(
        find(unconfigured.upcast_ref(), &|widget| {
            widget.widget_name() == "jwm-knowledge-answer-source-choices"
        })
        .is_none()
    );
    unconfigured.close();
    until("unconfigured evidence dialog closes", 10, || {
        answer_window().is_none()
    });
    let selected_path = display_path(&selected);
    let row = (0..2)
        .filter_map(|ordinal| results.row_at_index(ordinal))
        .find(|row| row.tooltip_text().as_deref() == Some(selected_path.as_str()))
        .unwrap();
    results.select_row(Some(&row));
    assert!(options.is_sensitive());
    options.popup();
    let popover = options.popover().unwrap();
    widget::<gtk::Button>(&popover, "jwm-knowledge-search-answer-selected").emit_clicked();
    let marker = |dialog: &gtk::Window, marker: &str| {
        find(dialog.as_ref(), &|widget| {
            widget
                .downcast_ref::<gtk::Label>()
                .is_some_and(|label| label.text().contains(marker))
        })
        .is_some()
    };
    until("evidence from the selected document", 12, || {
        answer_window().is_some_and(|dialog| marker(&dialog, selected_marker))
    });
    let dialog = answer_window().unwrap();
    assert_eq!(dialog.title().as_deref(), Some("仅从所选资料回答"));
    assert!(!marker(&dialog, other_marker));
    dialog.close();
    window.close();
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
        let evidence = widget::<gtk::Expander>(&dialog, "jwm-knowledge-answer-checked-sources");
        assert!(evidence.is_mapped());
        assert!(!evidence.is_expanded());
        evidence.set_expanded(true);
        assert!(
            find(evidence.upcast_ref(), &|candidate| {
                candidate
                    .downcast_ref::<gtk::Label>()
                    .is_some_and(|label| label.text().contains(QUOTE))
            })
            .is_some()
        );
        evidence.set_expanded(false);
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

    let open_source = widget::<gtk::Button>(&dialog, "jwm-knowledge-answer-open-source");
    open_source.emit_clicked();
    until(
        "the cited original opens in its own read-only reader",
        20,
        || source_window().is_some(),
    );
    let original_window = source_window().unwrap();
    assert_eq!(original_window.transient_for().as_ref(), Some(&dialog));
    let source_status =
        widget::<gtk::Label>(&original_window, "jwm-knowledge-answer-source-status");
    let source_text = widget::<gtk::TextView>(&original_window, "jwm-knowledge-answer-source-text");
    until("the exact source range is selected", 20, || {
        source_status.text().contains("已定位原文引用")
            && selected_source_text(&source_text).as_deref()
                == Some(if model_enabled {
                    QUOTE
                } else {
                    original.trim()
                })
    });
    assert!(!source_text.is_editable());
    let buffer = source_text.buffer();
    assert_eq!(
        buffer.text(&buffer.start_iter(), &buffer.end_iter(), false),
        original
    );
    assert!(
        Store::from_environment()
            .unwrap()
            .documents(space, None)
            .unwrap()
            .is_empty()
    );
    original_window.close();
    until("the original reader closes", 10, || {
        source_window().is_none()
    });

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
    open_source.emit_clicked();
    until("the stale original request has an error view", 20, || {
        source_window().is_some()
    });
    let refused = source_window().unwrap();
    let refused_status = widget::<gtk::Label>(&refused, "jwm-knowledge-answer-source-status");
    let refused_text = widget::<gtk::TextView>(&refused, "jwm-knowledge-answer-source-text");
    until(
        "stale original bytes are refused before display",
        20,
        || refused_status.text().starts_with("知识库操作失败："),
    );
    assert_eq!(refused_text.buffer().char_count(), 0);
    assert!(
        Store::from_environment()
            .unwrap()
            .documents(space, None)
            .unwrap()
            .is_empty()
    );

    dialog.close();
    until("the transient answer dialog closes", 10, || {
        answer_window().is_none() && source_window().is_none()
    });
    assert!(window.is_mapped());
    window.destroy();
    fs::remove_dir_all(&sources).unwrap();
}

#[test]
#[ignore = "requires Poppler and an isolated native display/XDG profile without a configured generator"]
fn native_answer_opens_pdf_original_page_without_collecting_and_refuses_revocation() {
    assert!(std::env::var_os("JWM_ANSWER_OLLAMA_MODEL").is_none());
    let data = isolated_directory("XDG_DATA_HOME");
    for variable in ["XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME"] {
        isolated_directory(variable);
    }
    gtk::init().unwrap();
    let folder = data.join("pdf-answer-source");
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join("paper.pdf");
    fs::write(
        &path,
        include_bytes!("../../../../jwm_pdf/tests/fixtures/layout.pdf"),
    )
    .unwrap();
    let table_path = folder.join("metrics.pdf");
    fs::write(
        &table_path,
        include_bytes!("../../../../jwm_pdf/tests/fixtures/column-table.pdf"),
    )
    .unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("PDF answer references").unwrap();
    text_workspace::attach_root(&mut store, space, &folder).unwrap();
    let root = store.roots(space).unwrap().remove(0);
    let index = TextIndex::from_environment().unwrap();
    index
        .rebuild(&store, space, &root, &Cancellation::default())
        .unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.AnswerPdfOriginal")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &folder,
        &folder,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    window.set_default_size(1280, 900);
    window.activate_action("win.knowledge", None).unwrap();
    let entry = widget::<gtk::Entry>(&window, "jwm-knowledge-query");
    let submit = widget::<gtk::Button>(&window, "jwm-knowledge-search");
    let results = widget::<gtk::ListBox>(&window, "jwm-knowledge-search-results");
    let answer = widget::<gtk::Button>(&window, "jwm-knowledge-search-answer");
    let index_status = widget::<gtk::Label>(&window, "jwm-knowledge-index-status");
    until("the PDF source can be queried", 20, || {
        entry.is_mapped() && index_status.text().contains("已索引 2 项")
    });
    entry.set_text("type:pdf rotated evidence");
    until("the PDF query form is ready", 10, || submit.is_sensitive());
    submit.emit_clicked();
    until("the PDF hit is ready", 20, || {
        visible_result(&results, &path) && answer.is_sensitive()
    });
    answer.emit_clicked();
    until("the PDF answer window maps", 10, || {
        answer_window().is_some()
    });
    let dialog = answer_window().unwrap();
    let status = widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-status");
    until("the verified PDF evidence is displayed", 20, || {
        status.text().starts_with("未配置")
    });
    let open = widget::<gtk::Button>(&dialog, "jwm-knowledge-answer-open-source");
    open.emit_clicked();
    until("the PDF original window maps", 10, || {
        source_window().is_some()
    });
    let original = source_window().unwrap();
    let source_status = widget::<gtk::Label>(&original, "jwm-knowledge-answer-source-status");
    let text = widget::<gtk::TextView>(&original, "jwm-knowledge-answer-source-text");
    let picture = widget::<gtk::Picture>(&original, "jwm-knowledge-answer-source-pdf");
    until(
        "the exact physical PDF page and quote are visible",
        30,
        || {
            source_status.text().contains("PDF 第 2 页 / 共 3 页")
                && picture.is_visible()
                && picture.paintable().is_some()
                && selected_source_text(&text).as_deref() == Some("Rotated evidence")
        },
    );
    assert!(!text.is_editable());
    assert!(store.documents(space, None).unwrap().is_empty());
    original.close();
    until("the PDF original closes", 10, || source_window().is_none());
    dialog.close();
    until("the first answer window closes", 10, || {
        answer_window().is_none()
    });

    entry.set_text("type:pdf What are the baseline macro F1 scores by language?");
    until("the table query form is ready", 10, || {
        submit.is_sensitive()
    });
    submit.emit_clicked();
    until("the table PDF hit is ready", 20, || {
        visible_result(&results, &table_path) && answer.is_sensitive()
    });
    answer.emit_clicked();
    until("the table answer window maps", 10, || {
        answer_window().is_some()
    });
    let dialog = answer_window().unwrap();
    let status = widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-status");
    until("the table evidence is verified", 20, || {
        status.text().starts_with("未配置")
    });
    let open = widget::<gtk::Button>(&dialog, "jwm-knowledge-answer-open-table");
    open.emit_clicked();
    until("the table source window maps", 10, || {
        source_window().is_some()
    });
    let original = source_window().unwrap();
    let status = widget::<gtk::Label>(&original, "jwm-knowledge-answer-source-status");
    let text = widget::<gtk::TextView>(&original, "jwm-knowledge-answer-source-text");
    let picture = widget::<gtk::Picture>(&original, "jwm-knowledge-answer-source-pdf");
    until(
        "the row and associated cells are selected on the original physical page",
        30,
        || {
            status.text().contains("PDF 第 2 页 / 共 2 页")
                && picture.is_visible()
                && picture.paintable().is_some()
                && selected_source_text(&text).is_some_and(|text| {
                    text.lines().any(|line| {
                        line.split_whitespace()
                            .eq(["Beacon", "model", "70.2", "71.3", "72.4"])
                    })
                })
        },
    );
    assert!(store.documents(space, None).unwrap().is_empty());
    original.close();
    until("the original table viewer closes", 10, || {
        source_window().is_none()
    });
    dialog.close();
    until("the table evidence window closes", 10, || {
        answer_window().is_none()
    });

    entry.set_text("type:pdf In Table 3, what is the French macro F1 score for Beacon model?");
    until("the exact cell query form is ready", 10, || {
        submit.is_sensitive()
    });
    submit.emit_clicked();
    until("the exact cell source is ranked", 15, || {
        visible_result(&results, &table_path) && answer.is_sensitive()
    });
    answer.emit_clicked();
    until(
        "the offline lookup displays the original row and column labels",
        20,
        || {
            answer_window().is_some_and(|dialog| {
                find(dialog.upcast_ref(), &|widget| {
                    widget
                        .downcast_ref::<gtk::Label>()
                        .is_some_and(|label| label.text() == "Beacon model · FR · 71.3")
                })
                .is_some()
            })
        },
    );
    let dialog = answer_window().unwrap();
    let open = widget::<gtk::Button>(&dialog, "jwm-knowledge-answer-open-table");
    open.emit_clicked();
    until(
        "the numeric field is selected on physical page 2",
        25,
        || {
            source_window().is_some_and(|original| {
                let reader = widget::<gtk::TextView>(&original, "jwm-knowledge-answer-source-text");
                selected_source_text(&reader).as_deref() == Some("71.3")
                    && widget::<gtk::Label>(&original, "jwm-knowledge-answer-source-status")
                        .text()
                        .contains("PDF 第 2 页 / 共 2 页")
            })
        },
    );
    source_window().unwrap().close();
    until("the exact cell reader closes", 10, || {
        source_window().is_none()
    });
    store.revoke_root(space, &folder).unwrap();
    open.emit_clicked();
    until("the revoked source request window maps", 10, || {
        source_window().is_some()
    });
    let refused = source_window().unwrap();
    let status = widget::<gtk::Label>(&refused, "jwm-knowledge-answer-source-status");
    let text = widget::<gtk::TextView>(&refused, "jwm-knowledge-answer-source-text");
    until("revoked source access is refused", 20, || {
        status.text().starts_with("知识库操作失败：")
    });
    assert_eq!(text.buffer().char_count(), 0);
    assert!(!widget::<gtk::Picture>(&refused, "jwm-knowledge-answer-source-pdf").is_visible());
    assert!(store.documents(space, None).unwrap().is_empty());
    dialog.close();
    until(
        "closing the answer also closes its source readers",
        10,
        || answer_window().is_none() && source_window().is_none(),
    );
    window.close();
}

#[test]
#[ignore = "requires an isolated native display; no generation model"]
fn native_table_arithmetic_shows_expression_and_verified_operands() {
    let data = isolated_directory("XDG_DATA_HOME");
    for name in ["XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME"] {
        isolated_directory(name);
    }
    assert!(std::env::var_os("JWM_ANSWER_OLLAMA_MODEL").is_none());
    gtk::init().unwrap();
    let sources = data.join("table-arithmetic-native");
    fs::create_dir(&sources).unwrap();
    let pdf = sources.join("metrics.pdf");
    fs::write(
        &pdf,
        include_bytes!("../../../../jwm_pdf/tests/fixtures/table-pair.pdf"),
    )
    .unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Arithmetic citation fixture").unwrap();
    text_workspace::attach_root(&mut store, space, &sources).unwrap();
    let root = store.roots(space).unwrap().remove(0);
    TextIndex::from_environment()
        .unwrap()
        .rebuild(&store, space, &root, &Cancellation::default())
        .unwrap();
    drop(store);
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.TableArithmeticAcceptance")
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
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let entry = widget::<gtk::Entry>(&window, "jwm-knowledge-query");
    let submit = widget::<gtk::Button>(&window, "jwm-knowledge-search");
    let answer = widget::<gtk::Button>(&window, "jwm-knowledge-search-answer");
    let index_status = widget::<gtk::Label>(&window, "jwm-knowledge-index-status");
    until("arithmetic index opens", 20, || {
        entry.is_mapped() && index_status.text().contains("已索引 1 项")
    });
    entry.set_text("In Table 3, what is the difference between the French macro F1 scores for Beacon model and Atlas baseline?");
    until("arithmetic search ready", 15, || submit.is_sensitive());
    submit.emit_clicked();
    until("arithmetic answer enabled", 20, || answer.is_sensitive());
    answer.emit_clicked();
    until("arithmetic dialog opens", 10, || answer_window().is_some());
    let dialog = answer_window().unwrap();
    let status = widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-status");
    until("arithmetic verified", 30, || {
        !status.text().contains("正在核对来源")
    });
    assert_eq!(status.text(), "根据已核对的表格数值计算");
    assert!(
        find(dialog.upcast_ref(), &|candidate| candidate
            .downcast_ref::<gtk::Label>()
            .is_some_and(|label| label
                .text()
                .contains("|71.3 − 61.4| = 9.9")
                && label.text().contains("Beacon model · FR · 71.3")
                && label.text().contains("Atlas baseline · FR · 61.4")))
        .is_some()
    );
    let mut verifiers = Vec::new();
    fn collect(root: &gtk::Widget, found: &mut Vec<gtk::Button>) {
        if root.widget_name() == "jwm-knowledge-answer-checked-sources" {
            return;
        }
        if root.widget_name() == "jwm-knowledge-answer-verify" && root.is_mapped() {
            found.push(root.clone().downcast().unwrap());
        }
        let mut next = root.first_child();
        while let Some(child) = next {
            collect(&child, found);
            next = child.next_sibling();
        }
    }
    collect(dialog.upcast_ref(), &mut verifiers);
    assert_eq!(
        verifiers.len(),
        3,
        "two operands and the column header must be cited"
    );
    for verify in verifiers {
        let details = verify.prev_sibling().and_downcast::<gtk::Label>().unwrap();
        assert!(
            details.text().contains("metrics.pdf") && details.text().contains("PDF 第 1 页 · 表格")
        );
        let original = verify.next_sibling().and_downcast::<gtk::Label>().unwrap();
        verify.emit_clicked();
        until("original arithmetic operands reverified", 20, || {
            verify.is_sensitive() && original.is_visible()
        });
        assert!(original.text().contains("71.3") && original.text().contains("61.4"));
    }
    dialog.close();
    window.close();
}

#[test]
#[ignore = "requires an isolated native display; no generation model"]
fn native_category_inventory_reads_the_continued_page() {
    let data = isolated_directory("XDG_DATA_HOME");
    for name in ["XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME"] {
        isolated_directory(name);
    }
    assert!(std::env::var_os("JWM_ANSWER_OLLAMA_MODEL").is_none());
    gtk::init().unwrap();
    let sources = data.join("continued-category");
    fs::create_dir(&sources).unwrap();
    let pdf = sources.join("features.pdf");
    fs::write(
        &pdf,
        include_bytes!("../../../../jwm_pdf/tests/fixtures/category-inventory-continued.pdf"),
    )
    .unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Continued table fixture").unwrap();
    text_workspace::attach_root(&mut store, space, &sources).unwrap();
    let root = store.roots(space).unwrap().remove(0);
    TextIndex::from_environment()
        .unwrap()
        .rebuild(&store, space, &root, &Cancellation::default())
        .unwrap();
    drop(store);

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.ContinuedCategoryAcceptance")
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
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let entry = widget::<gtk::Entry>(&window, "jwm-knowledge-query");
    let submit = widget::<gtk::Button>(&window, "jwm-knowledge-search");
    let results = widget::<gtk::ListBox>(&window, "jwm-knowledge-search-results");
    let answer = widget::<gtk::Button>(&window, "jwm-knowledge-search-answer");
    until("the continued table search opens", 20, || entry.is_mapped());
    entry.set_text("List all six distinct acoustic features and their types from the complete Table 4 in the Moraine report.");
    until("the continued table query is ready", 15, || {
        submit.is_sensitive()
    });
    submit.emit_clicked();
    until("the continued table PDF is ranked", 20, || {
        visible_result(&results, &pdf) && answer.is_sensitive()
    });
    answer.emit_clicked();
    until("the continued table answer opens", 10, || {
        answer_window().is_some()
    });
    let dialog = answer_window().unwrap();
    let status = widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-status");
    until("the continued inventory is verified", 20, || {
        !status.text().contains("正在核对来源")
    });
    assert_eq!(status.text(), "根据已核对的表格分类列出条目");
    let inventory = widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-table-inventory");
    assert!(
        inventory
            .text()
            .starts_with("表 4 · Acoustic features · 6 项 · 跨 2 页")
    );
    assert!(inventory.text().contains("Mean pitch · Real"));
    assert!(inventory.text().contains("Pause ratio · Real"));

    let verify = find(dialog.upcast_ref(), &|entry| {
        entry.widget_name() == "jwm-knowledge-answer-verify"
            && entry
                .prev_sibling()
                .and_downcast::<gtk::Label>()
                .is_some_and(|label| label.text().contains("PDF 第 2 页"))
    })
    .and_downcast::<gtk::Button>()
    .expect("physical page 2 citation");
    let original = verify.next_sibling().and_downcast::<gtk::Label>().unwrap();
    verify.emit_clicked();
    until("page 2 citation is verified", 20, || {
        verify.is_sensitive() && original.is_visible()
    });
    assert!(original.text().contains("Speaking rate") || original.text().contains("part 2 of 2"));
    dialog.close();
    window.close();
}

#[test]
#[ignore = "requires an isolated native display; no generation model"]
fn native_table_category_shows_only_the_requested_rows() {
    let data = isolated_directory("XDG_DATA_HOME");
    for name in ["XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME"] {
        isolated_directory(name);
    }
    assert!(std::env::var_os("JWM_ANSWER_OLLAMA_MODEL").is_none());
    gtk::init().unwrap();
    let sources = data.join("table-category");
    fs::create_dir(&sources).unwrap();
    let pdf = sources.join("features.pdf");
    fs::write(
        &pdf,
        include_bytes!("../../../../jwm_pdf/tests/fixtures/category-inventory.pdf"),
    )
    .unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Category table fixture").unwrap();
    text_workspace::attach_root(&mut store, space, &sources).unwrap();
    let root = store.roots(space).unwrap().remove(0);
    TextIndex::from_environment()
        .unwrap()
        .rebuild(&store, space, &root, &Cancellation::default())
        .unwrap();
    drop(store);

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.TableCategoryAcceptance")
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
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let entry = widget::<gtk::Entry>(&window, "jwm-knowledge-query");
    let submit = widget::<gtk::Button>(&window, "jwm-knowledge-search");
    let results = widget::<gtk::ListBox>(&window, "jwm-knowledge-search-results");
    let answer = widget::<gtk::Button>(&window, "jwm-knowledge-search-answer");
    until("the category search opens", 20, || entry.is_mapped());
    entry.set_text("List every lexical feature in Table 1 with its type and description.");
    until("the category query is ready", 15, || submit.is_sensitive());
    submit.emit_clicked();
    until("the category table PDF is ranked", 20, || {
        visible_result(&results, &pdf) && answer.is_sensitive()
    });
    answer.emit_clicked();
    until("the category answer opens", 10, || {
        answer_window().is_some()
    });
    let dialog = answer_window().unwrap();
    let status = widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-status");
    until("the typed rows are verified", 20, || {
        !status.text().contains("正在核对来源")
    });
    assert_eq!(status.text(), "根据已核对的表格分类列出条目");
    let inventory = widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-table-inventory");
    assert!(
        inventory
            .text()
            .starts_with("表 1 · Lexical features · 3 项")
    );
    assert!(
        inventory
            .text()
            .contains("Token frequency · Real · Frequency normalized by passage length")
    );
    assert!(inventory.text().contains("Lemma flag · Binary"));
    assert!(inventory.text().contains("Prefix class · Nominal"));
    assert!(!inventory.text().contains("Fixation duration"));
    let verify = widget::<gtk::Button>(&dialog, "jwm-knowledge-answer-verify");
    let original = verify.next_sibling().and_downcast::<gtk::Label>().unwrap();
    verify.emit_clicked();
    until("the original PDF fragment is verified", 20, || {
        verify.is_sensitive() && original.is_visible()
    });
    assert!(!original.text().is_empty());
    dialog.close();
    window.close();
}

#[test]
#[ignore = "requires an isolated native display; no generation model"]
fn native_measurement_comparison_verifies_two_files_without_model() {
    let data = isolated_directory("XDG_DATA_HOME");
    for name in ["XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME"] {
        isolated_directory(name);
    }
    assert!(std::env::var_os("JWM_ANSWER_OLLAMA_MODEL").is_none());
    gtk::init().unwrap();
    let sources = data.join("measured-comparison");
    fs::create_dir(&sources).unwrap();
    let statement = |model, value| {
        format!(
            "On the held-out Delta test set in standard mode, {model} accuracy is {value} percent."
        )
    };
    let atlas = statement("Atlas", "91.4");
    let birch = statement("Birch", "89.1");
    fs::write(sources.join("atlas.md"), &atlas).unwrap();
    fs::write(sources.join("birch.md"), &birch).unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Measured comparison fixture").unwrap();
    text_workspace::attach_root(&mut store, space, &sources).unwrap();
    let root = store.roots(space).unwrap().remove(0);
    TextIndex::from_environment()
        .unwrap()
        .rebuild(&store, space, &root, &Cancellation::default())
        .unwrap();
    drop(store);

    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.MeasurementComparisonAcceptance")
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
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let query = widget::<gtk::Entry>(&window, "jwm-knowledge-query");
    let submit = widget::<gtk::Button>(&window, "jwm-knowledge-search");
    let results = widget::<gtk::ListBox>(&window, "jwm-knowledge-search-results");
    let answer = widget::<gtk::Button>(&window, "jwm-knowledge-search-answer");
    until("the measurements search is available", 20, || {
        query.is_mapped()
    });
    query.set_text("Which has higher accuracy, Atlas or Birch, on the held-out Delta test set in standard mode?");
    until("the measurements query is ready", 15, || {
        submit.is_sensitive()
    });
    submit.emit_clicked();
    until("both measurement sources are ranked", 20, || {
        results.row_at_index(1).is_some() && answer.is_sensitive()
    });
    answer.emit_clicked();
    until("the measurement answer opens", 10, || {
        answer_window().is_some()
    });
    let dialog = answer_window().unwrap();
    let status = widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-status");
    until("the numeric comparison is checked", 20, || {
        !status.text().contains("正在核对来源")
    });
    assert_eq!(status.text(), "根据已核对的同条件数值比较");
    let result = widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-measurement-comparison");
    assert_eq!(
        result.text(),
        "accuracy · On the held-out Delta test set in standard mode\nAtlas 91.4% > Birch 89.1%\n比较结果 · Atlas",
    );
    let first = widget::<gtk::Button>(&dialog, "jwm-knowledge-answer-verify");
    let second = std::iter::successors(first.next_sibling(), |widget| widget.next_sibling())
        .find(|widget| widget.widget_name() == "jwm-knowledge-answer-verify")
        .and_downcast::<gtk::Button>()
        .expect("the second measurement citation");
    for (verify, expected) in [(first, atlas), (second, birch)] {
        let original = verify.next_sibling().and_downcast::<gtk::Label>().unwrap();
        verify.emit_clicked();
        until("the measurement citation is reverified", 20, || {
            verify.is_sensitive() && original.is_visible()
        });
        assert!(original.text().contains(&expected));
    }
    dialog.close();
    window.close();
}

#[test]
#[ignore = "requires an isolated native display; no generation model"]
fn native_table_extrema_preserves_all_tied_winners_and_citations() {
    let data = isolated_directory("XDG_DATA_HOME");
    for name in ["XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME"] {
        isolated_directory(name);
    }
    assert!(std::env::var_os("JWM_ANSWER_OLLAMA_MODEL").is_none());
    gtk::init().unwrap();
    let sources = data.join("table-extrema-native");
    fs::create_dir(&sources).unwrap();
    let pdf = sources.join("metrics.pdf");
    fs::write(
        &pdf,
        include_bytes!("../../../../jwm_pdf/tests/fixtures/table-extrema.pdf"),
    )
    .unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Extrema citation fixture").unwrap();
    text_workspace::attach_root(&mut store, space, &sources).unwrap();
    let root = store.roots(space).unwrap().remove(0);
    TextIndex::from_environment()
        .unwrap()
        .rebuild(&store, space, &root, &Cancellation::default())
        .unwrap();
    drop(store);
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.TableExtremaAcceptance")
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
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let entry = widget::<gtk::Entry>(&window, "jwm-knowledge-query");
    let submit = widget::<gtk::Button>(&window, "jwm-knowledge-search");
    let answer = widget::<gtk::Button>(&window, "jwm-knowledge-search-answer");
    let index_status = widget::<gtk::Label>(&window, "jwm-knowledge-index-status");
    until("extrema index opens", 20, || {
        entry.is_mapped() && index_status.text().contains("已索引 1 项")
    });
    entry.set_text("In Table 1, which boards have the highest Gain?");
    until("extrema search ready", 15, || submit.is_sensitive());
    submit.emit_clicked();
    until("extrema answer enabled", 20, || answer.is_sensitive());
    answer.emit_clicked();
    until("extrema dialog opens", 10, || answer_window().is_some());
    let dialog = answer_window().unwrap();
    let status = widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-status");
    until("extrema verified", 30, || {
        !status.text().contains("正在核对来源")
    });
    assert_eq!(status.text(), "根据已核对的表格数值比较");
    let heading = widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-table-selection");
    assert_eq!(heading.text(), "最高值 · 表 1 · 全列比较 3 项 · 2 项并列");
    for row in ["Falcon B", "Falcon C"] {
        assert!(
            find(dialog.upcast_ref(), &|candidate| candidate
                .downcast_ref::<gtk::Label>()
                .is_some_and(
                    |label| label.text() == format!("{row} · Gain · 30")
                ))
            .is_some()
        );
    }
    assert!(
        find(dialog.upcast_ref(), &|candidate| candidate
            .downcast_ref::<gtk::Label>()
            .is_some_and(|label| label.text() == "Falcon A · Gain · 10"))
        .is_none()
    );
    let mut verifiers = Vec::new();
    fn collect(root: &gtk::Widget, found: &mut Vec<gtk::Button>) {
        if root.widget_name() == "jwm-knowledge-answer-checked-sources" {
            return;
        }
        if root.widget_name() == "jwm-knowledge-answer-verify" && root.is_mapped() {
            found.push(root.clone().downcast().unwrap());
        }
        let mut next = root.first_child();
        while let Some(child) = next {
            collect(&child, found);
            next = child.next_sibling();
        }
    }
    collect(dialog.upcast_ref(), &mut verifiers);
    assert!(
        verifiers.len() >= 4,
        "each winning row must retain its numeric and header citations"
    );
    for verify in verifiers {
        let details = verify.prev_sibling().and_downcast::<gtk::Label>().unwrap();
        assert!(
            details.text().contains("metrics.pdf") && details.text().contains("PDF 第 1 页 · 表格")
        );
        let original = verify.next_sibling().and_downcast::<gtk::Label>().unwrap();
        verify.emit_clicked();
        until("original extrema operands reverified", 20, || {
            verify.is_sensitive() && original.is_visible()
        });
        assert!(
            original.text().contains("Falcon B")
                && original.text().contains("Falcon C")
                && original.text().contains("30")
        );
    }
    dialog.close();
    window.close();
}

#[test]
#[ignore = "requires an isolated native display; no generation model"]
fn native_multipart_table_extrema_reverifies_both_physical_parts() {
    let data = isolated_directory("XDG_DATA_HOME");
    for name in ["XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME"] {
        isolated_directory(name);
    }
    assert!(std::env::var_os("JWM_ANSWER_OLLAMA_MODEL").is_none());
    gtk::init().unwrap();
    let sources = data.join("table-multipart-native");
    fs::create_dir(&sources).unwrap();
    let pdf = sources.join("metrics.pdf");
    fs::write(
        &pdf,
        include_bytes!("../../../../jwm_pdf/tests/fixtures/table-multipart.pdf"),
    )
    .unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Multipart citation fixture").unwrap();
    text_workspace::attach_root(&mut store, space, &sources).unwrap();
    let root = store.roots(space).unwrap().remove(0);
    TextIndex::from_environment()
        .unwrap()
        .rebuild(&store, space, &root, &Cancellation::default())
        .unwrap();
    drop(store);
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.TableMultipartAcceptance")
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
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let entry = widget::<gtk::Entry>(&window, "jwm-knowledge-query");
    let submit = widget::<gtk::Button>(&window, "jwm-knowledge-search");
    let answer = widget::<gtk::Button>(&window, "jwm-knowledge-search-answer");
    let index_status = widget::<gtk::Label>(&window, "jwm-knowledge-index-status");
    until("extrema index opens", 20, || {
        entry.is_mapped() && index_status.text().contains("已索引 1 项")
    });
    entry.set_text("In the complete Table 8 across both parts, what is the maximum Score (points), and which nodes attain it?");
    until("extrema search ready", 15, || submit.is_sensitive());
    submit.emit_clicked();
    until("extrema answer enabled", 20, || answer.is_sensitive());
    answer.emit_clicked();
    until("extrema dialog opens", 10, || answer_window().is_some());
    let dialog = answer_window().unwrap();
    let status = widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-status");
    until("extrema verified", 30, || {
        !status.text().contains("正在核对来源")
    });
    assert_eq!(status.text(), "根据已核对的表格数值比较");
    let heading = widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-table-selection");
    assert_eq!(heading.text(), "最高值 · 表 8 · 全列比较 80 项 · 跨 2 页");
    assert!(
        find(dialog.upcast_ref(), &|candidate| candidate
            .downcast_ref::<gtk::Label>()
            .is_some_and(
                |label| label.text() == "Node080 · Score (points) · 999"
            ))
        .is_some()
    );
    let mut verifiers = Vec::new();
    fn collect(root: &gtk::Widget, found: &mut Vec<gtk::Button>) {
        if root.widget_name() == "jwm-knowledge-answer-checked-sources" {
            return;
        }
        if root.widget_name() == "jwm-knowledge-answer-verify" && root.is_mapped() {
            found.push(root.clone().downcast().unwrap());
        }
        let mut next = root.first_child();
        while let Some(child) = next {
            collect(&child, found);
            next = child.next_sibling();
        }
    }
    collect(dialog.upcast_ref(), &mut verifiers);
    assert!(
        verifiers.len() >= 3,
        "winner, header and earlier physical-part scope must be cited"
    );
    let first = &verifiers[0];
    let details = first.prev_sibling().and_downcast::<gtk::Label>().unwrap();
    assert!(
        details.text().contains("metrics.pdf") && details.text().contains("PDF 第 2 页 · 表格")
    );
    let original = first.next_sibling().and_downcast::<gtk::Label>().unwrap();
    first.emit_clicked();
    until("multipart winning value reverified", 20, || {
        first.is_sensitive() && original.is_visible() && !original.text().contains("正在核对引用")
    });
    assert!(original.text().contains("Node080") && original.text().contains("999"));
    let open = citation_action(&original, "jwm-knowledge-answer-open-table");
    open.emit_clicked();
    until("multipart winner opens on physical page 2", 25, || {
        source_window().is_some_and(|source| {
            let reader = widget::<gtk::TextView>(&source, "jwm-knowledge-answer-source-text");
            let status = widget::<gtk::Label>(&source, "jwm-knowledge-answer-source-status");
            selected_source_text(&reader).as_deref() == Some("999")
                && status.text().contains("PDF 第 2 页 / 共 2 页")
                && !reader.is_editable()
        })
    });
    source_window().unwrap().close();
    until("multipart winning source reader closes", 10, || {
        source_window().is_none()
    });

    let scope = verifiers
        .iter()
        .find(|verify| {
            verify
                .prev_sibling()
                .and_downcast::<gtk::Label>()
                .is_some_and(|details| {
                    details.text().contains("metrics.pdf")
                        && details.text().contains("PDF 第 1 页 · 表格")
                })
        })
        .expect("page 1 table-scope citation must remain among answer references");
    let original = scope.next_sibling().and_downcast::<gtk::Label>().unwrap();
    scope.emit_clicked();
    until("multipart first-part scope reverified", 20, || {
        scope.is_sensitive() && original.is_visible() && !original.text().contains("正在核对引用")
    });
    assert!(original.text().contains("Table 8") && original.text().contains("Score"));
    let open = citation_action(&original, "jwm-knowledge-answer-open-table");
    open.emit_clicked();
    until("multipart scope opens on physical page 1", 25, || {
        source_window().is_some_and(|source| {
            let reader = widget::<gtk::TextView>(&source, "jwm-knowledge-answer-source-text");
            widget::<gtk::Label>(&source, "jwm-knowledge-answer-source-status")
                .text()
                .contains("PDF 第 1 页 / 共 2 页")
                && selected_source_text(&reader).is_some_and(|quote| !quote.is_empty())
                && !reader.is_editable()
        })
    });
    source_window().unwrap().close();
    dialog.close();
    window.close();
}

#[test]
#[ignore = "requires isolated native display/XDG and JWM_PDF_COLUMN_FIXTURE pointing to pinned 1712.05999v1.pdf; no model"]
fn native_pdf_column_reader_uses_column_offsets_and_rejects_stale_source() {
    let data = isolated_directory("XDG_DATA_HOME");
    for name in ["XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME"] {
        isolated_directory(name);
    }
    assert!(std::env::var_os("JWM_ANSWER_OLLAMA_MODEL").is_none());
    let fixture = PathBuf::from(
        std::env::var_os("JWM_PDF_COLUMN_FIXTURE").expect("set pinned column PDF fixture"),
    );
    let sources = data.join("column-original-native");
    fs::create_dir(&sources).unwrap();
    let pdf = sources.join("viral-study.pdf");
    fs::copy(fixture, &pdf).unwrap();
    let document = jwm_pdf::PdfDocument::open(fs::File::open(&pdf).unwrap(), &|| false).unwrap();
    let total = document.page_count();
    let extracted = document.extract_page(3, &|| false).unwrap();
    let column = extracted
        .reading_columns()
        .into_iter()
        .find(|column| column.text.contains("more than 1000 times"))
        .expect("physical page 3 must contain the witnessed retweet-threshold column");
    document.verify().unwrap();
    let expected_column = column.text;
    let column_number = column.column;
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Verified PDF column fixture").unwrap();
    text_workspace::attach_root(&mut store, space, &sources).unwrap();
    let root = store.roots(space).unwrap().remove(0);
    TextIndex::from_environment()
        .unwrap()
        .rebuild(&store, space, &root, &Cancellation::default())
        .unwrap();
    drop(store);
    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.ColumnCitationAcceptance")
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
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let entry = widget::<gtk::Entry>(&window, "jwm-knowledge-query");
    let submit = widget::<gtk::Button>(&window, "jwm-knowledge-search");
    let answer = widget::<gtk::Button>(&window, "jwm-knowledge-search-answer");
    let index_status = widget::<gtk::Label>(&window, "jwm-knowledge-index-status");
    until("column index opens", 20, || {
        entry.is_mapped() && index_status.text().contains("已索引 1 项")
    });
    entry.set_text("What is their definition of tweets going viral?");
    until("column search ready", 15, || submit.is_sensitive());
    submit.emit_clicked();
    until("column source answer enabled", 20, || answer.is_sensitive());
    answer.emit_clicked();
    until("column source dialog maps", 10, || {
        answer_window().is_some()
    });
    let dialog = answer_window().unwrap();
    let status = widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-status");
    until("column evidence prepared", 30, || {
        !status.text().contains("正在核对来源")
    });
    let mut verifiers = Vec::new();
    fn collect(root: &gtk::Widget, found: &mut Vec<gtk::Button>, column: u32) {
        if root.widget_name() == "jwm-knowledge-answer-verify" {
            let button = root.clone().downcast::<gtk::Button>().unwrap();
            if button
                .prev_sibling()
                .and_downcast::<gtk::Label>()
                .is_some_and(|label| {
                    label
                        .text()
                        .contains(&format!("PDF 第 3 页 · 第 {column} 栏"))
                })
            {
                found.push(button);
            }
        }
        let mut next = root.first_child();
        while let Some(child) = next {
            collect(&child, found, column);
            next = child.next_sibling();
        }
    }
    collect(dialog.upcast_ref(), &mut verifiers, column_number);
    assert!(
        !verifiers.is_empty(),
        "verified page-local column provenance must be visible"
    );
    let mut chosen = None;
    for verify in verifiers {
        let original = verify.next_sibling().and_downcast::<gtk::Label>().unwrap();
        verify.emit_clicked();
        until("column source bytes reverified", 20, || {
            verify.is_sensitive()
                && original.is_visible()
                && !original.text().contains("正在核对引用")
        });
        if original.text().contains("more than 1000 times") {
            let open = citation_action(&original, "jwm-knowledge-answer-open-source");
            chosen = Some((open, original.text().to_string()));
            break;
        }
    }
    let (open, expected_selection) =
        chosen.expect("the intact threshold must be in verified column evidence");
    open.emit_clicked();
    until("column bytes selected on physical page 3", 25, || {
        source_window().is_some_and(|source| {
            let reader = widget::<gtk::TextView>(&source, "jwm-knowledge-answer-source-text");
            let status = widget::<gtk::Label>(&source, "jwm-knowledge-answer-source-status");
            let picture = widget::<gtk::Picture>(&source, "jwm-knowledge-answer-source-pdf");
            selected_source_text(&reader).as_deref() == Some(expected_selection.as_str())
                && status.text().contains(&format!(
                    "PDF 第 3 页 / 共 {total} 页 · 第 {column_number} 栏"
                ))
                && picture.is_visible()
                && picture.paintable().is_some()
                && !reader.is_editable()
        })
    });
    let source = source_window().unwrap();
    let reader = widget::<gtk::TextView>(&source, "jwm-knowledge-answer-source-text");
    let buffer = reader.buffer();
    assert_eq!(
        buffer.text(&buffer.start_iter(), &buffer.end_iter(), false),
        expected_column
    );
    source.close();
    until("column reader closes", 10, || source_window().is_none());
    let mut changed = fs::read(&pdf).unwrap();
    changed.extend_from_slice(b"\n% native column stale-source control\n");
    fs::write(&pdf, changed).unwrap();
    open.emit_clicked();
    until("changed column source is refused", 20, || {
        source_window().is_some_and(|source| {
            widget::<gtk::Label>(&source, "jwm-knowledge-answer-source-status")
                .text()
                .starts_with("知识库操作失败：")
                && widget::<gtk::TextView>(&source, "jwm-knowledge-answer-source-text")
                    .buffer()
                    .char_count()
                    == 0
        })
    });
    source_window().unwrap().close();
    dialog.close();
    window.close();
}

#[test]
#[ignore = "requires isolated native display/XDG and source-choice-ollama.py fixture with JWM_SOURCE_CHOICE_TRACE"]
fn native_insufficient_answer_retries_only_the_current_chosen_source() {
    let data = isolated_directory("XDG_DATA_HOME");
    for name in ["XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME"] {
        isolated_directory(name);
    }
    assert_eq!(
        std::env::var("JWM_ANSWER_OLLAMA_MODEL").unwrap(),
        "scope-fixture:latest"
    );
    let trace = PathBuf::from(std::env::var_os("JWM_SOURCE_CHOICE_TRACE").unwrap());
    let sources = data.join("source-choice-native");
    fs::create_dir(&sources).unwrap();
    let silver = sources.join("silver.md");
    let copper = sources.join("copper.md");
    fs::write(
        &silver,
        "Silver scope fixture.\nThe retry timeout is 17 seconds.\n",
    )
    .unwrap();
    fs::write(
        &copper,
        "Copper scope fixture.\nThe retry timeout is not specified.\n",
    )
    .unwrap();
    let question = "What retry timeout is used?";
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Source choice fixture").unwrap();
    text_workspace::attach_root(&mut store, space, &sources).unwrap();
    let root = store.roots(space).unwrap().remove(0);
    TextIndex::from_environment()
        .unwrap()
        .rebuild(&store, space, &root, &Cancellation::default())
        .unwrap();
    drop(store);
    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.SourceChoiceAcceptance")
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
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let entry = widget::<gtk::Entry>(&window, "jwm-knowledge-query");
    let submit = widget::<gtk::Button>(&window, "jwm-knowledge-search");
    let answer = widget::<gtk::Button>(&window, "jwm-knowledge-search-answer");
    let results = widget::<gtk::ListBox>(&window, "jwm-knowledge-search-results");
    until("source-choice search maps", 20, || entry.is_mapped());
    entry.set_text(question);
    until("source-choice search ready", 12, || submit.is_sensitive());
    submit.emit_clicked();
    until("two current source hits", 20, || {
        results.row_at_index(1).is_some() && answer.is_sensitive()
    });
    fn choices(dialog: &gtk::Window) -> Vec<gtk::Button> {
        fn collect(root: &gtk::Widget, result: &mut Vec<gtk::Button>) {
            if root.widget_name() == "jwm-knowledge-answer-choose-source" {
                result.push(root.clone().downcast().unwrap());
            }
            let mut next = root.first_child();
            while let Some(child) = next {
                collect(&child, result);
                next = child.next_sibling();
            }
        }
        let mut result = Vec::new();
        collect(dialog.upcast_ref(), &mut result);
        result
    }
    fn initial_requests(path: &Path) -> Vec<serde_json::Value> {
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let value: serde_json::Value = serde_json::from_str(line).unwrap();
                value["request"]["format"]["properties"]
                    .get("claims")
                    .is_some()
                    .then_some(value)
            })
            .collect()
    }
    answer.emit_clicked();
    until("insufficient answer offers checked sources", 20, || {
        answer_window().is_some_and(|dialog| choices(&dialog).len() == 2)
    });
    let dialog = answer_window().unwrap();
    let copper_choice = choices(&dialog)
        .into_iter()
        .find(|button| button.tooltip_text().as_deref() == Some(display_path(&copper).as_str()))
        .unwrap();
    copper_choice.emit_clicked();
    until("chosen insufficient source stays scoped", 20, || {
        answer_window().is_some_and(|dialog| {
            dialog.title().as_deref() == Some("仅从所选资料回答")
                && widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-status").text()
                    == "资料不足以支持回答。"
        })
    });
    let scoped = answer_window().unwrap();
    assert!(choices(&scoped).is_empty());
    scoped.close();
    until("scoped copper dialog closes", 10, || {
        answer_window().is_none()
    });
    answer.emit_clicked();
    until("source choices reopen", 20, || {
        answer_window().is_some_and(|dialog| choices(&dialog).len() == 2)
    });
    let dialog = answer_window().unwrap();
    let silver_choice = choices(&dialog)
        .into_iter()
        .find(|button| button.tooltip_text().as_deref() == Some(display_path(&silver).as_str()))
        .unwrap();
    silver_choice.emit_clicked();
    until("chosen source returns checked answer", 20, || {
        answer_window().is_some_and(|dialog| {
            dialog.title().as_deref() == Some("仅从所选资料回答")
                && widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-status").text()
                    == "从已核对资料摘取的回答"
        })
    });
    let scoped = answer_window().unwrap();
    assert!(choices(&scoped).is_empty());
    assert!(
        find(scoped.upcast_ref(), &|node| node
            .downcast_ref::<gtk::Label>()
            .is_some_and(|label| label.text().contains("17 seconds")))
        .is_some()
    );
    assert!(
        find(scoped.upcast_ref(), &|node| node
            .downcast_ref::<gtk::Label>()
            .is_some_and(|label| label
                .text()
                .contains("Copper scope fixture")))
        .is_none()
    );
    let verify = widget::<gtk::Button>(&scoped, "jwm-knowledge-answer-verify");
    let original = verify.next_sibling().and_downcast::<gtk::Label>().unwrap();
    verify.emit_clicked();
    until("selected-source quote reverified", 15, || {
        verify.is_sensitive() && original.text().contains("The retry timeout is 17 seconds.")
    });
    let requests = initial_requests(&trace);
    assert_eq!(requests.len(), 4);
    assert!(requests.iter().all(|r| r["input"]["question"] == question));
    let last = &requests[3]["input"]["passages"];
    assert!(
        last.as_array()
            .unwrap()
            .iter()
            .all(|p| p["text"].as_str().unwrap().contains("Silver scope fixture"))
    );
    scoped.close();
    until("scoped silver dialog closes", 10, || {
        answer_window().is_none()
    });
    answer.emit_clicked();
    until("choices available for stale-session control", 20, || {
        answer_window().is_some_and(|dialog| choices(&dialog).len() == 2)
    });
    let dialog = answer_window().unwrap();
    let stale = choices(&dialog).remove(0);
    entry.set_text("Silver");
    until("replacement query ready", 10, || submit.is_sensitive());
    submit.emit_clicked();
    until("new current result page published", 20, || {
        results.row_at_index(0).is_some()
            && results.row_at_index(1).is_none()
            && submit.is_sensitive()
    });
    let count = initial_requests(&trace).len();
    stale.emit_clicked();
    assert_eq!(
        widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-status").text(),
        "搜索结果已改变，请从当前资料重新提问。"
    );
    assert!(!widget::<gtk::Box>(&dialog, "jwm-knowledge-answer-source-choices").is_sensitive());
    assert_eq!(initial_requests(&trace).len(), count);
    dialog.close();
    window.close();
}

#[test]
#[ignore = "requires isolated display/XDG, JWM_SCOPED_COUNT_PDFS and scoped-count-ollama.py fixture with JWM_SCOPED_COUNT_TRACE"]
fn native_ranked_scoped_count_recovery_reverifies_the_physical_pdf() {
    let data = isolated_directory("XDG_DATA_HOME");
    for name in ["XDG_STATE_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME"] {
        isolated_directory(name);
    }
    assert_eq!(
        std::env::var("JWM_ANSWER_OLLAMA_MODEL").unwrap(),
        "scoped-count-fixture:latest"
    );
    let fixture = PathBuf::from(std::env::var_os("JWM_SCOPED_COUNT_PDFS").unwrap());
    let trace = PathBuf::from(std::env::var_os("JWM_SCOPED_COUNT_TRACE").unwrap());
    let folder = data.join("ranked-scoped-count-native");
    fs::create_dir(&folder).unwrap();
    let cedar = folder.join("cedar-main.pdf");
    fs::copy(fixture.join("cedar-main.pdf"), &cedar).unwrap();
    fs::copy(fixture.join("oak-rival.pdf"), folder.join("oak-rival.pdf")).unwrap();
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Ranked scoped count fixture").unwrap();
    text_workspace::attach_root(&mut store, space, &folder).unwrap();
    let root = store.roots(space).unwrap().remove(0);
    TextIndex::from_environment()
        .unwrap()
        .rebuild(&store, space, &root, &Cancellation::default())
        .unwrap();
    drop(store);
    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.ScopedCountAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    crate::open_window(
        &app,
        &folder,
        &folder,
        &[],
        &crate::copy_ui::CopyBuffer::default(),
    );
    let window = app.active_window().unwrap();
    gtk::prelude::WidgetExt::activate_action(&window, "win.knowledge", None).unwrap();
    let entry = widget::<gtk::Entry>(&window, "jwm-knowledge-query");
    let submit = widget::<gtk::Button>(&window, "jwm-knowledge-search");
    let answer = widget::<gtk::Button>(&window, "jwm-knowledge-search-answer");
    let results = widget::<gtk::ListBox>(&window, "jwm-knowledge-search-results");
    until("scoped-count search maps", 20, || entry.is_mapped());
    let question = "How many participants were recruited for this visual sorting exercise?";
    entry.set_text(question);
    until("scoped-count query ready", 12, || submit.is_sensitive());
    submit.emit_clicked();
    until(
        "candidate and unrelated source are in current ranked hits",
        20,
        || results.row_at_index(1).is_some() && answer.is_sensitive(),
    );
    answer.emit_clicked();
    until(
        "ranked-hit count recovery returns verified answer",
        25,
        || {
            answer_window().is_some_and(|dialog| {
                widget::<gtk::Label>(&dialog, "jwm-knowledge-answer-status").text()
                    == "从已核对资料摘取的回答"
            })
        },
    );
    let dialog = answer_window().unwrap();
    assert!(
        find(dialog.upcast_ref(), &|node| node
            .downcast_ref::<gtk::Label>()
            .is_some_and(|label| label
                .text()
                .contains("37 participants")))
        .is_some()
    );
    assert!(
        find(dialog.upcast_ref(), &|node| node.widget_name()
            == "jwm-knowledge-answer-source-choices")
        .is_none()
    );
    let verify = widget::<gtk::Button>(&dialog, "jwm-knowledge-answer-verify");
    let details = verify.prev_sibling().and_downcast::<gtk::Label>().unwrap();
    assert!(details.text().contains("cedar-main.pdf") && details.text().contains("PDF 第 2 页"));
    assert!(!details.text().contains("oak-rival.pdf"));
    let original = verify.next_sibling().and_downcast::<gtk::Label>().unwrap();
    verify.emit_clicked();
    until("scoped count native source reread", 15, || {
        verify.is_sensitive()
            && original
                .text()
                .contains("The Cedar study recruited 37 participants.")
    });
    let records: Vec<serde_json::Value> = fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let expected_quote = records[1]["input"]["candidate"]["quotation"]
        .as_str()
        .unwrap();
    assert!(expected_quote.contains("The Cedar study recruited 37 participants."));
    let document = jwm_pdf::PdfDocument::open(fs::File::open(&cedar).unwrap(), &|| false).unwrap();
    assert!(
        document
            .extract_page(2, &|| false)
            .unwrap()
            .text
            .contains(expected_quote)
    );
    document.verify().unwrap();
    let open = citation_action(&original, "jwm-knowledge-answer-open-source");
    open.emit_clicked();
    until("count quote selected on Cedar physical page", 25, || {
        source_window().is_some_and(|source| {
            let reader = widget::<gtk::TextView>(&source, "jwm-knowledge-answer-source-text");
            let status = widget::<gtk::Label>(&source, "jwm-knowledge-answer-source-status");
            let picture = widget::<gtk::Picture>(&source, "jwm-knowledge-answer-source-pdf");
            selected_source_text(&reader).as_deref() == Some(expected_quote)
                && status.text().contains("cedar-main.pdf")
                && status.text().contains("PDF 第 2 页 / 共 2 页")
                && !reader.is_editable()
                && picture.is_visible()
                && picture.paintable().is_some()
        })
    });
    assert_eq!(
        records
            .iter()
            .map(|r| r["stage"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["initial", "scope", "conflict", "directive"]
    );
    assert_eq!(records[0]["input"]["question"], question);
    let scoped = &records[1]["input"];
    assert!(
        scoped["passages"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["document"] == scoped["candidate"]["document"]
                && !p["text"].as_str().unwrap().contains("Oak"))
    );
    assert!(
        records[2]["input"]["original_passages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["text"].as_str().unwrap().contains("Oak"))
    );
    assert_eq!(records[2]["output"]["source"], 0);
    assert_eq!(records[2]["output"]["quotation"], "");
    assert_eq!(records[3]["output"]["model_directive"], false);
    source_window().unwrap().close();
    dialog.close();
    window.close();
}
