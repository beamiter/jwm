#![cfg(all(target_os = "linux", feature = "local"))]

//! A disposable, display-free fixture for the external Notes/Files driver.
use std::{
    fs,
    path::{Path, PathBuf},
};

use jwm_file_core::Cancellation;
use jwm_knowledge::{
    anchors::AnchorResolution,
    markdown,
    store::Store,
    text_workspace::{self, CaptureSelection},
};

#[test]
#[ignore = "external editor harness supplies a new private XDG_DATA_HOME"]
fn seed_native_editor_round_trip() {
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("fixture XDG_DATA_HOME"));
    assert!(
        data.is_absolute() && !data.exists(),
        "a fresh fixture is mandatory"
    );
    let parent = data.parent().unwrap().canonicalize().unwrap();
    assert!(parent.starts_with(std::env::temp_dir().canonicalize().unwrap()));
    fs::create_dir(&data).unwrap();
    let root = data.join("notebook");
    fs::create_dir(&root).unwrap();
    let mut store = Store::from_environment().unwrap();
    store.create_space("A Other space").unwrap();
    let name = "B Citation owner";
    let space = store.create_space(name).unwrap();
    text_workspace::attach_root(&mut store, space, &root).unwrap();

    let cancel = Cancellation::default();
    let source_name = "Original source.txt";
    let source = root.join(source_name);
    let body = "早🧪 第一处证据\n中间是不同的上下文\n后一处证据\n";
    let quote = "证据";
    let offset = body.rfind(quote).unwrap();
    fs::write(&source, body).unwrap();
    let original =
        text_workspace::register_text(&mut store, space, &root, Path::new(source_name), &cancel)
            .unwrap();
    let excerpt = text_workspace::capture_selection(
        &mut store,
        space,
        &original,
        CaptureSelection {
            request_id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            range: offset..offset + quote.len(),
            comment: "the second occurrence",
            markdown_hint: None,
        },
    )
    .unwrap();
    let readback = text_workspace::reopen_excerpt(&mut store, space, &excerpt, &cancel).unwrap();
    let AnchorResolution::Exact(range) = readback.resolution else {
        panic!("fixture could not resolve the exact excerpt");
    };
    assert_eq!(range.as_range(), Some(offset..offset + quote.len()));
    assert_eq!(readback.source.unwrap().text(), body);

    let filename = "Research note.md";
    let root_entry = store.roots(space).unwrap().pop().unwrap();
    let note_id = store
        .create_markdown_note(space, &root_entry, filename, None, &cancel)
        .unwrap();
    let note = root.join(filename);
    let initial_note = fs::read_to_string(&note).unwrap();
    assert_eq!(
        markdown::document_id(&initial_note).unwrap().as_deref(),
        Some(note_id.as_str())
    );
    let opened = text_workspace::open_text(&mut store, space, &note_id, &cancel).unwrap();
    let launch = text_workspace::prepare_notes_launch(&store, &opened, &cancel).unwrap();
    assert_eq!(launch.file, note);
    assert_eq!(launch.root, root);
    let located = store.locate_excerpt(&excerpt.id).unwrap().unwrap();
    assert_eq!(located.path, source);
    assert_eq!(located.document, original.document_id());
    let uri = jwm_markdown::references::excerpt_uri(&excerpt.id).unwrap();
    let receipt = serde_json::json!({
        "space": name, "root": root, "source": source, "source_text": body,
        "source_document": located.document, "quote": quote, "quote_byte_start": offset,
        "note": note, "note_id": note_id, "note_initial": initial_note, "excerpt_uri": uri,
    });
    fs::write(
        data.join("editor-fixture.json"),
        serde_json::to_vec_pretty(&receipt).unwrap(),
    )
    .unwrap();
}
