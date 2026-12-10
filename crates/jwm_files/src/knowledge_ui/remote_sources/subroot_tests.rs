//! Native command-profile regression: Git metadata outside the approved source
//! may classify its files, but never widens the ordinary read/list capability.
use super::*;
use crate::knowledge_ui::federated_sources as model;
use std::{ffi::OsStr, path::PathBuf};

#[test]
#[ignore = "requires private loopback OpenSSH, parent Git/worktree fixtures, native display and isolated XDG"]
fn native_command_profile_subroot_git_classifies_without_expanding_grant() {
    let command = std::env::var("JWM_SUBROOT_TEST_COMMAND").expect("private SSH command");
    assert!(command.contains("127.0.0.1"));
    let repository = PathBuf::from(std::env::var_os("JWM_SUBROOT_REPOSITORY").unwrap());
    let worktree = PathBuf::from(std::env::var_os("JWM_SUBROOT_WORKTREE").unwrap());
    let malicious = PathBuf::from(std::env::var_os("JWM_SUBROOT_MALICIOUS").unwrap());
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap());
    for path in [&repository, &worktree, &malicious, &data] {
        assert!(path.starts_with(std::env::temp_dir()));
    }
    let mut store = Store::from_environment().unwrap();
    let space = store.create_space("Subroot Git regression").unwrap();
    let mut roots = Vec::new();
    for base in [&repository, &worktree, &malicious] {
        let profile = Profile::parse(&command, base.join("outputs").to_str().unwrap()).unwrap();
        let uri = store.add_ssh_profile(space, &profile).unwrap();
        roots.push(RemoteLocation::parse(&uri).unwrap().unwrap());
    }
    drop(store);
    gtk::init().unwrap();
    let app = gtk::Application::builder()
        .application_id("org.jwm.Files.SubrootGitAcceptance")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.register(gio::Cancellable::NONE).unwrap();
    let window = gtk::ApplicationWindow::builder().application(&app).build();
    glib::MainContext::default().block_on(async {
        let cancel = gio::Cancellable::new();
        for root in &roots[..2] {
            let request = model::Request {
                scope: model::Scope::Source(root.uri()),
                ..model::Request::default()
            };
            let inventory = model::scan(space, &window, &request, &cancel)
                .await
                .unwrap();
            assert_eq!(inventory.coverage.len(), 1);
            assert!(
                !inventory.coverage[0].git_partial,
                "parent Git metadata must be classified: {:?}",
                inventory.coverage[0].errors
            );
            assert!(
                inventory
                    .hits
                    .iter()
                    .any(|h| h.name == "generated.md" && !h.git_tracked),
                "ignored output remains indexed"
            );
            assert!(
                !inventory.hits.iter().any(|h| h.name == "tracked.md"),
                "parent-index tracked file must not appear in default inventory"
            );
            assert!(
                !inventory
                    .hits
                    .iter()
                    .any(|h| h.name == "outside.md" || h.name == "leak.md")
            );
            let named = model::Request {
                query: "tracked.md".into(),
                scope: request.scope.clone(),
                ..model::Request::default()
            };
            let matched = model::scan(space, &window, &named, &cancel).await.unwrap();
            assert_eq!(matched.hits.len(), 1);
            assert_eq!(matched.hits[0].name, "tracked.md");
            assert!(matched.hits[0].git_tracked);
            let tracked = model::scan(
                space,
                &window,
                &model::Request {
                    tracked: true,
                    ..request
                },
                &cancel,
            )
            .await
            .unwrap();
            assert_eq!(tracked.hits.len(), 1);
            assert_eq!(tracked.hits[0].name, "tracked.md");
            assert!(tracked.hits.iter().all(|h| h.git_tracked));
            let target = root.child(OsStr::new("tracked.md")).unwrap();
            let bytes = remote_ssh::read_document(&target.uri(), 4096, &cancel)
                .await
                .unwrap();
            assert!(String::from_utf8_lossy(&bytes).contains("inside tracked"));
            let outside = root
                .parent()
                .unwrap()
                .child(OsStr::new("outside.md"))
                .unwrap();
            assert!(
                remote_ssh::read_document(&outside.uri(), 4096, &cancel)
                    .await
                    .is_err(),
                "ordinary reads never inherit Git metadata privileges"
            );
            assert!(
                remote_ssh::list(&root.parent().unwrap().uri(), &window, &cancel)
                    .await
                    .is_err(),
                "ordinary listing cannot climb to repository parent"
            );
            let git = root.parent().unwrap().child(OsStr::new(".git")).unwrap();
            assert!(
                remote_ssh::read_document(&git.uri(), 4096, &cancel)
                    .await
                    .is_err()
            );
            let leak = root.child(OsStr::new("leak.md")).unwrap();
            assert!(
                remote_ssh::read_document(&leak.uri(), 4096, &cancel)
                    .await
                    .is_err()
            );
        }
        let good = &roots[0];
        let metadata =
            crate::profile_route::git_index_for_ancestor(&good.uri(), &repository, &cancel)
                .await
                .unwrap()
                .unwrap();
        assert!(metadata.starts_with(b"DIRC"));
        assert!(
            crate::profile_route::git_index_for_ancestor(&good.uri(), &worktree, &cancel)
                .await
                .is_err(),
            "helper rejects unrelated metadata roots"
        );
        let bad = &roots[2];
        assert!(
            crate::profile_route::git_index_for_ancestor(&bad.uri(), &malicious, &cancel)
                .await
                .is_err(),
            "a forged nonreciprocal .git pointer must not import another repository index"
        );
        let classifier = tracked::Classifier::new(bad, &cancel).await;
        assert!(
            classifier.partial,
            "malicious Git metadata is explicit unknown coverage"
        );
        let prefix_sibling = match good {
            RemoteLocation::Sftp { server, .. } => RemoteLocation::Sftp {
                server: server.clone(),
                path: repository.join("outputs-neighbor/secret.md"),
            },
            _ => unreachable!(),
        };
        assert!(
            remote_ssh::read_document(&prefix_sibling.uri(), 4096, &cancel)
                .await
                .is_err(),
            "lexical string prefix is not a directory grant"
        );
    });
    window.close();
}
