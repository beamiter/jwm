use super::*;

use std::{
    ffi::OsString,
    fs,
    os::unix::{ffi::OsStringExt, fs::MetadataExt},
    process::Command,
};

const FIRST: &str = "0123456789abcdef0123456789abcdef";
const SECOND: &str = "0123456789abcdef0123456789abcdee";

struct Fixture {
    directory: PathBuf,
    root: PathBuf,
    store: Store,
    space: SpaceId,
}

impl Fixture {
    fn new() -> Self {
        let directory = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "jwm-code-workspace-{}",
            crate::markdown::new_id().unwrap()
        ));
        fs::create_dir(&directory).unwrap();
        let root = directory.join("sources");
        fs::create_dir(&root).unwrap();
        let mut store = Store::at(&directory.join("knowledge")).unwrap();
        let space = store.create_space("Code").unwrap();
        text_workspace::attach_root(&mut store, space, &root).unwrap();
        Self {
            directory,
            root,
            store,
            space,
        }
    }

    fn register(&mut self, path: &Path) -> OpenText {
        let metadata = fs::metadata(self.root.join(path)).unwrap();
        register_expected_code(
            &mut self.store,
            self.space,
            &self.root,
            path,
            FileIdentity {
                device: metadata.dev(),
                inode: metadata.ino(),
            },
            None,
            &Cancellation::default(),
        )
        .unwrap()
    }

    fn capture(&mut self, opened: &OpenText, id: &str) -> Excerpt {
        capture_lines(
            &mut self.store,
            self.space,
            opened,
            CodeSelection {
                request_id: id,
                lines: CodeLineRange::new(2, 3).unwrap(),
                comment: "evidence",
            },
            &Cancellation::default(),
        )
        .unwrap()
    }

    fn reopen(&mut self, excerpt: &Excerpt) -> ReopenedCode {
        reopen_excerpt(
            &mut self.store,
            self.space,
            excerpt,
            &Cancellation::default(),
        )
        .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

fn git_available() -> bool {
    // SAFETY: ABI discovery uses the mandated null attribute and zero size.
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<u8>(),
            0_usize,
            1_u32,
        )
    };
    abi >= 1 && Path::new("/usr/bin/git").is_file()
}

fn git(command_dir: &Path, args: &[&str]) -> String {
    let output = Command::new("/usr/bin/git")
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("-c")
        .arg("user.name=Code Fixture")
        .arg("-c")
        .arg("user.email=fixture@example.invalid")
        .arg("-c")
        .arg("commit.gpgsign=false")
        .arg("-c")
        .arg("core.hooksPath=/dev/null")
        .current_dir(command_dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

#[test]
fn workspace_citations_keep_exact_lines_and_refuse_changed_or_replaced_code() {
    let mut fixture = Fixture::new();
    let relative = Path::new("explain.rs");
    let full = fixture.root.join(relative);
    fs::write(&full, "header\r\nlet π = 2;\r\n\r\nend").unwrap();
    let opened = fixture.register(relative);
    let excerpt = fixture.capture(&opened, FIRST);
    assert!(excerpt.anchor.code().unwrap().git().is_none());
    assert_eq!(excerpt.anchor.quote(), "let π = 2;\r\n\r\n");
    let resolved = fixture.reopen(&excerpt);
    assert!(matches!(resolved.source, Some(CodeSource::Workspace(_))));
    assert_eq!(
        resolved.resolution,
        CodeResolution::Exact(excerpt.anchor.range())
    );
    let persisted = fixture.store.locate_excerpt(FIRST).unwrap().unwrap();
    assert_eq!(persisted.excerpt, SavedExcerpt::Text(excerpt.clone()));

    fs::write(&full, "a different revision\r\nlet π = 2;\r\n\r\nend").unwrap();
    let resolved = fixture.reopen(&excerpt);
    assert_eq!(resolved.resolution, CodeResolution::VersionChanged);
    assert!(resolved.source.is_none());
    assert!(
        capture_lines(
            &mut fixture.store,
            fixture.space,
            &opened,
            CodeSelection {
                request_id: SECOND,
                lines: CodeLineRange::new(2, 3).unwrap(),
                comment: ""
            },
            &Cancellation::default(),
        )
        .is_err()
    );
    assert!(fixture.store.locate_excerpt(SECOND).unwrap().is_none());

    fs::rename(&full, full.with_extension("old")).unwrap();
    fs::write(&full, opened.text()).unwrap();
    let resolved = fixture.reopen(&excerpt);
    assert_eq!(
        resolved.resolution,
        CodeResolution::Unavailable(SourceUnavailable::Replaced)
    );
    assert!(resolved.source.is_none());
}

#[test]
fn packed_git_citation_preserves_raw_path_and_reopens_original_after_head_changes() {
    if !git_available() {
        eprintln!("skipped: local Git or Landlock is unavailable");
        return;
    }
    let mut fixture = Fixture::new();
    let repo = fixture.root.join("project");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    let relative = Path::new("project").join(OsString::from_vec(b"code\t\xff.rs".to_vec()));
    let full = fixture.root.join(&relative);
    let original = "header\nlet π = 2;\n\nend";
    fs::write(&full, original).unwrap();
    git(&repo, &["add", "--", "."]);
    git(&repo, &["commit", "-qm", "Initial revision"]);
    let commit = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["gc", "--prune=now"]);

    let opened = fixture.register(&relative);
    let excerpt = fixture.capture(&opened, FIRST);
    let revision = excerpt
        .anchor
        .code()
        .unwrap()
        .git()
        .expect("exact local packed Git proof");
    assert_eq!(revision.commit(), commit);
    assert_eq!(revision.repository_path(), Path::new("project"));
    assert_eq!(revision.path(), relative.file_name().unwrap());
    assert_eq!(excerpt.anchor.quote(), "let π = 2;\n\n");
    git(
        &repo,
        &[
            "commit",
            "--allow-empty",
            "-qm",
            "Move HEAD with the same code",
        ],
    );
    assert_eq!(fixture.capture(&opened, FIRST), excerpt);

    fs::write(&full, "header\nlet π = 9;\n\nend").unwrap();
    let dirty = open_code(
        &mut fixture.store,
        fixture.space,
        opened.document_id(),
        &Cancellation::default(),
    )
    .unwrap();
    let dirty_quote = fixture.capture(&dirty, SECOND);
    assert!(dirty_quote.anchor.code().unwrap().git().is_none());
    git(&repo, &["add", "--", "."]);
    git(&repo, &["commit", "-qm", "Change code"]);

    let reopened = fixture.reopen(&excerpt);
    assert_eq!(
        reopened.resolution,
        CodeResolution::Exact(excerpt.anchor.range())
    );
    let Some(CodeSource::Git { path, text }) = reopened.source else {
        panic!("expected a verified historical Git source");
    };
    assert_eq!(path, full);
    assert_eq!(text, original);

    fixture
        .store
        .revoke_root(fixture.space, &fixture.root)
        .unwrap();
    let revoked = fixture.reopen(&excerpt);
    assert_eq!(
        revoked.resolution,
        CodeResolution::Unavailable(SourceUnavailable::Unverified)
    );
    assert!(revoked.source.is_none());
    text_workspace::attach_root(&mut fixture.store, fixture.space, &fixture.root).unwrap();

    let dotgit = repo.join(".git");
    let moved_git = repo.join("saved-git");
    fs::rename(&dotgit, &moved_git).unwrap();
    git(&repo, &["init", "-q"]);
    fs::remove_dir_all(dotgit.join("objects")).unwrap();
    fs::rename(moved_git.join("objects"), dotgit.join("objects")).unwrap();
    git(&repo, &["cat-file", "-e", &commit]);
    let reopened = fixture.reopen(&excerpt);
    assert_eq!(reopened.resolution, CodeResolution::VersionChanged);
    assert!(reopened.source.is_none());
}

#[test]
fn code_provenance_never_reads_an_object_alternate_outside_the_authorized_root() {
    if !git_available() {
        return;
    }
    let mut fixture = Fixture::new();
    let outside = fixture.directory.join("external-repository");
    fs::create_dir(&outside).unwrap();
    let relative = Path::new("sample.rs");
    let content = "header\nlet exact = true;\n\nend";
    fs::write(outside.join(relative), content).unwrap();
    git(&outside, &["init", "-q"]);
    git(&outside, &["add", "--", "."]);
    git(&outside, &["commit", "-qm", "Outside the grant"]);
    let commit = git(&outside, &["rev-parse", "HEAD"]);

    git(&fixture.root, &["init", "-q"]);
    fs::write(
        fixture.root.join(".git/objects/info/alternates"),
        format!("{}\n", outside.join(".git/objects").display()),
    )
    .unwrap();
    git(&fixture.root, &["update-ref", "HEAD", &commit]);
    assert_eq!(git(&fixture.root, &["rev-parse", "HEAD^{commit}"]), commit);
    fs::write(fixture.root.join(relative), content).unwrap();
    let opened = fixture.register(relative);
    let saved = fixture.capture(&opened, FIRST);
    assert!(saved.anchor.code().unwrap().git().is_none());
    assert_eq!(saved.anchor.quote(), "let exact = true;\n\n");
}
