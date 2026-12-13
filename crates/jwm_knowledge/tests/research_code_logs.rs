#![cfg(all(target_os = "linux", feature = "text-index"))]

use jwm_content_index::{Kind, TEXT_BODY_INDEX_BYTES};
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    anchors::{AnchorResolution, AnchorUnavailable, SourceUnavailable},
    code_anchors::CodeLineRange,
    code_workspace::{self, CodeSelection},
    markdown,
    store::Store,
    text_index::{TextIndex, TextIndexError},
    text_workspace::{self, CaptureSelection},
};
use std::{
    ffi::OsStr,
    fs,
    os::unix::{ffi::OsStrExt, fs::symlink},
    path::{Path, PathBuf},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let directory = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "jwm-knowledge-code-logs-{}",
            markdown::new_id().unwrap()
        ));
        fs::create_dir(&directory).unwrap();
        Self(directory)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn scoped_code_and_log_hits_open_and_capture_their_verified_sources() {
    let fixture = Fixture::new();
    let source = fixture.0.join("authorized");
    let external = fixture.0.join("external");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&external).unwrap();
    let code = Path::new(OsStr::from_bytes(b"probe-\xff.rs"));
    let log = Path::new("compile.log");
    const LINE: &str = "##[error] pipeline-marker 链接失败";
    let filler = "build details\r\n";
    let head = filler.repeat(5_000);
    let tail = filler.repeat(TEXT_BODY_INDEX_BYTES / filler.len() + 1);
    let log_text = format!(
        "build begin\r\n{LINE}\r\nbuild ended\r\n{head}deep-log-evidence\r\n{tail}outside-index-evidence\r\n"
    );
    let code_text = "// pipeline-marker\nfn main() {}\n";
    fs::write(source.join(code), code_text).unwrap();
    fs::write(source.join(log), &log_text).unwrap();
    fs::write(
        external.join("private.log"),
        "pipeline-marker outside the grant\n",
    )
    .unwrap();
    symlink(external.join("private.log"), source.join("alias.log")).unwrap();

    let mut store = Store::at(&fixture.0.join("profile")).unwrap();
    let space = store.create_space("Build research").unwrap();
    let private = store.create_space("Other workspace").unwrap();
    text_workspace::attach_root(&mut store, space, &source).unwrap();
    text_workspace::attach_root(&mut store, private, &external).unwrap();
    let root = store.roots(space).unwrap().remove(0);
    let other = store.roots(private).unwrap().remove(0);
    let index = TextIndex::at(&fixture.0.join("index")).unwrap();
    let cancel = Cancellation::default();
    assert!(matches!(
        index.rebuild(&store, space, &other, &cancel),
        Err(TextIndexError::RootNotAuthorized)
    ));
    assert_eq!(
        index
            .rebuild(&store, space, &root, &cancel)
            .unwrap()
            .indexed,
        2
    );
    index.rebuild(&store, private, &other, &cancel).unwrap();
    let search = index
        .search(&store, space, "pipeline-marker", &cancel)
        .unwrap();
    assert_eq!(search.hits.len(), 2);
    let code_hit = search
        .hits
        .iter()
        .find(|hit| hit.kind() == Kind::Code)
        .unwrap();
    let log_hit = search
        .hits
        .iter()
        .find(|hit| hit.kind() == Kind::Log)
        .unwrap();
    assert_eq!(code_hit.relative_path(), code);
    assert_eq!(log_hit.relative_path(), log);
    assert_eq!(code_hit.text_body_is_truncated(), Some(false));
    assert_eq!(log_hit.text_body_is_truncated(), Some(true));
    assert_eq!(
        index
            .search(&store, space, "deep-log-evidence", &cancel)
            .unwrap()
            .hits[0]
            .relative_path(),
        log
    );
    assert!(
        index
            .search(&store, space, "outside-index-evidence", &cancel)
            .unwrap()
            .hits
            .is_empty()
    );
    assert!(matches!(
        index.confirm(&store, private, log_hit, &cancel),
        Err(TextIndexError::RootNotAuthorized)
    ));

    let opened =
        text_workspace::register_indexed_text(&index, &mut store, space, code_hit, None, &cancel)
            .unwrap();
    assert_eq!(opened.text(), code_text);
    let code_excerpt = code_workspace::capture_lines(
        &mut store,
        space,
        &opened,
        CodeSelection {
            request_id: "abcdef0123456789abcdef0123456789",
            lines: CodeLineRange::new(2, 2).unwrap(),
            comment: "evidence from the implementation",
        },
        &cancel,
    )
    .unwrap();
    assert_eq!(code_excerpt.anchor.quote(), "fn main() {}\n");
    assert_eq!(code_excerpt.anchor.code().unwrap().lines().first(), 2);

    let opened =
        text_workspace::register_indexed_text(&index, &mut store, space, log_hit, None, &cancel)
            .unwrap();
    assert_eq!(opened.path(), source.join(log));
    assert_eq!(opened.text(), log_text);
    assert!(text_workspace::prepare_notes_launch(&store, &opened, &cancel).is_err());
    let range = CodeLineRange::new(2, 2)
        .unwrap()
        .byte_range(opened.text())
        .unwrap();
    let log_excerpt = text_workspace::capture_selection(
        &mut store,
        space,
        &opened,
        CaptureSelection {
            request_id: "1234567890abcdef1234567890abcdef",
            range,
            comment: "CI failure evidence",
            markdown_hint: None,
        },
    )
    .unwrap();
    assert_eq!(log_excerpt.anchor.quote(), format!("{LINE}\r\n"));
    let resolution =
        text_workspace::reopen_excerpt(&mut store, space, &log_excerpt, &cancel).unwrap();
    assert_eq!(
        resolution.resolution,
        AnchorResolution::Exact(log_excerpt.anchor.range())
    );

    fs::rename(source.join(log), source.join("retired.log")).unwrap();
    fs::write(source.join(log), &log_text).unwrap();
    assert!(matches!(
        index.confirm(&store, space, log_hit, &cancel),
        Err(TextIndexError::HitExpired)
    ));
    let reopened =
        text_workspace::reopen_excerpt(&mut store, space, &log_excerpt, &cancel).unwrap();
    assert!(matches!(
        reopened.resolution,
        AnchorResolution::Unavailable(AnchorUnavailable::Source(
            SourceUnavailable::Replaced | SourceUnavailable::Unverified
        ))
    ));
    assert!(reopened.source.is_none());
    store.revoke_root(space, &source).unwrap();
    assert!(
        index
            .search(&store, space, "pipeline-marker", &cancel)
            .unwrap()
            .hits
            .is_empty()
    );
    assert!(matches!(
        index.confirm(&store, space, code_hit, &cancel),
        Err(TextIndexError::RootNotAuthorized)
    ));
}
