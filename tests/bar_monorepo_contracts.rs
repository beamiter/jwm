//! Repository-level contracts for status bars that intentionally live outside
//! the root Cargo workspace.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn repository_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn bar_directories() -> BTreeSet<String> {
    fs::read_dir(repository_root().join("bars"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .collect()
}

fn installer_bars() -> BTreeSet<String> {
    let installer = fs::read_to_string(repository_root().join("scripts/install-jwm.sh")).unwrap();
    let (_, array) = installer
        .split_once("ALL_BARS=(")
        .expect("installer must define ALL_BARS");
    let (array, _) = array
        .split_once("\n)")
        .expect("installer ALL_BARS must be a multiline shell array");

    array
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default().trim())
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn cargo_package_directories(root: &Path, packages: &mut BTreeSet<String>) {
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if !entry.file_type().unwrap().is_dir() {
            continue;
        }

        let name = entry.file_name();
        let name = name.to_string_lossy();
        if matches!(name.as_ref(), "target" | "node_modules") || name.starts_with('.') {
            continue;
        }

        if path.join("Cargo.toml").is_file() {
            packages.insert(
                path.strip_prefix(repository_root())
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            );
        }
        cargo_package_directories(&path, packages);
    }
}

fn excluded_bar_packages() -> BTreeSet<String> {
    let manifest = fs::read_to_string(repository_root().join("Cargo.toml")).unwrap();
    let manifest: toml::Value = toml::from_str(&manifest).unwrap();
    manifest["workspace"]["exclude"]
        .as_array()
        .expect("workspace.exclude must be an array")
        .iter()
        .filter_map(toml::Value::as_str)
        .filter(|path| path.starts_with("bars/"))
        .map(str::to_owned)
        .collect()
}

fn cargo_package_name(manifest: &Path) -> String {
    let manifest = fs::read_to_string(manifest).unwrap();
    let manifest: toml::Value = toml::from_str(&manifest).unwrap();
    manifest["package"]["name"]
        .as_str()
        .expect("bar Cargo package needs a name")
        .to_owned()
}

#[test]
fn every_bar_is_selectable_by_the_installer() {
    assert_eq!(
        installer_bars(),
        bar_directories(),
        "bars/ and scripts/install-jwm.sh::ALL_BARS must evolve together"
    );
}

#[test]
fn every_bar_cargo_package_is_explicitly_outside_the_root_workspace() {
    let mut packages = BTreeSet::new();
    cargo_package_directories(&repository_root().join("bars"), &mut packages);

    assert_eq!(
        excluded_bar_packages(),
        packages,
        "every Cargo package below bars/ needs an exact workspace.exclude entry"
    );
}

#[test]
fn every_selectable_bar_has_an_installable_executable_entrypoint() {
    for bar in installer_bars() {
        let directory = repository_root().join("bars").join(&bar);
        let tauri = directory.join("src-tauri");

        if tauri.join("Cargo.toml").is_file() {
            assert!(
                tauri.join("tauri.conf.json").is_file(),
                "{bar} needs src-tauri/tauri.conf.json"
            );
            assert!(
                tauri.join("src/main.rs").is_file(),
                "{bar} needs an executable Tauri target"
            );
            assert_eq!(
                cargo_package_name(&tauri.join("Cargo.toml")),
                bar,
                "the Tauri package name is also its installed executable name"
            );
            assert!(
                directory.join("package.json").is_file()
                    || (directory.join("Cargo.toml").is_file()
                        && directory.join("Trunk.toml").is_file()),
                "{bar} needs either a package-manager frontend or Cargo + Trunk"
            );
        } else {
            assert!(
                directory.join("Cargo.toml").is_file(),
                "{bar} needs a Cargo.toml build entrypoint"
            );
            assert_eq!(
                cargo_package_name(&directory.join("Cargo.toml")),
                bar,
                "a native bar's package name is also its installed executable name"
            );
        }
    }
}

#[test]
fn tauri_install_path_declares_and_checks_its_linux_prerequisites() {
    let root = repository_root();
    let bootstrap = fs::read_to_string(root.join("scripts/bootstrap_deps.sh")).unwrap();
    let installer = fs::read_to_string(root.join("scripts/install-jwm.sh")).unwrap();
    let readme = fs::read_to_string(root.join("README.md")).unwrap();

    assert!(
        bootstrap.contains("--with-tauri") && bootstrap.contains("libwebkit2gtk-4.1-dev"),
        "the optional bootstrap must install Tauri 2's Linux webview dependency"
    );
    assert!(
        installer.contains("check-webkitgtk-version.sh"),
        "the installer must fail early when WebKitGTK 4.1 is unavailable"
    );
    assert!(
        readme.contains("bootstrap_deps.sh --with-tauri"),
        "the documented Tauri path must enable its optional system dependencies"
    );
}

#[test]
fn every_tauri_web_preview_retries_fresh_enter_before_renewing() {
    let sources = [
        "bars/tauri_react_bar/src/App.tsx",
        "bars/tauri_solid_bar/src/App.tsx",
        "bars/tauri_svelte_bar/src/App.svelte",
        "bars/tauri_vue_bar/src/App.vue",
        "bars/tauri_leptos_bar/src/main.rs",
        "bars/tauri_yew_bar/src/main.rs",
    ];
    for source in sources {
        let text = fs::read_to_string(repository_root().join(source)).unwrap();
        for contract in [
            "PREVIEW_ENTER_RETRY_MS",
            "PREVIEW_RENEWAL_MS",
            "Fresh ENTER remains fresh until the invoke is acknowledged.",
            "Compensate a delivered ENTER that outlived its binding.",
        ] {
            assert!(
                text.contains(contract),
                "{source} must preserve preview delivery contract `{contract}`"
            );
        }
        if source.ends_with(".rs") {
            assert!(
                text.contains("preview_enter_decision")
                    && text.contains("PreviewEnterDecision::RetryFreshEnter")
                    && text.contains("PreviewEnterDecision::StartRenewal")
                    && text.contains("preview_leave_unless_reentered")
                    && text.contains("preview_owner_retirement_requires_leave"),
                "{source} must test the fresh-ENTER-to-renewal state transition"
            );
        } else {
            assert!(
                text.contains("renewal: false")
                    && text.contains("renewal: true")
                    && text.contains("sendPreviewLeaveUnlessReentered")
                    && text.contains("sendAutomaticPreviewLeave"),
                "{source} must keep fresh ENTER and renewal requests distinct"
            );
        }
    }
}

#[test]
fn tauri_development_urls_match_their_frontend_server_ports() {
    for frontend in ["react", "solid", "svelte", "vue", "leptos", "yew"] {
        let bar = repository_root().join(format!("bars/tauri_{frontend}_bar"));
        let config: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(bar.join("src-tauri/tauri.conf.json")).unwrap(),
        )
        .unwrap();
        let url = config["build"]["devUrl"].as_str().unwrap();
        let expected_port = if matches!(frontend, "leptos" | "yew") {
            let trunk: toml::Value =
                toml::from_str(&fs::read_to_string(bar.join("Trunk.toml")).unwrap()).unwrap();
            trunk["serve"]["port"].as_integer().unwrap().to_string()
        } else {
            let vite = fs::read_to_string(bar.join("vite.config.ts")).unwrap();
            let server = vite.split_once("server: {").unwrap().1;
            server
                .split_once("port:")
                .unwrap()
                .1
                .split(',')
                .next()
                .unwrap()
                .trim()
                .to_owned()
        };
        assert_eq!(
            url.rsplit(':').next().unwrap().trim_end_matches('/'),
            expected_port,
            "{frontend} must wait on the port its dev server actually binds"
        );
    }
}

#[test]
fn optional_scale_queries_cannot_precede_the_tauri_ready_handshake() {
    for (frontend, source, initializer, query) in [
        (
            "solid",
            "src/App.tsx",
            "onMount(() =>",
            "getCurrentWindow().scaleFactor()",
        ),
        (
            "svelte",
            "src/App.svelte",
            "onMount(() =>",
            "getCurrentWindow().scaleFactor()",
        ),
        (
            "vue",
            "src/App.vue",
            "onMounted(() =>",
            "getCurrentWindow().scaleFactor()",
        ),
        (
            "leptos",
            "src/main.rs",
            "let registration = async {",
            "window.scale_factor().await",
        ),
        (
            "yew",
            "src/main.rs",
            "let registration = async {",
            "window.scale_factor().await",
        ),
    ] {
        let text = fs::read_to_string(
            repository_root().join(format!("bars/tauri_{frontend}_bar/{source}")),
        )
        .unwrap();
        let startup = text.split_once(initializer).unwrap().1;
        assert!(
            startup.find("frontend_ready").unwrap() < startup.find(query).unwrap(),
            "{frontend}'s optional diagnostic query cannot prevent bridge readiness"
        );
    }
}

#[test]
fn gpui_component_layout_controls_have_distinct_stable_ids() {
    let text =
        fs::read_to_string(repository_root().join("bars/gpui_component_bar/src/main.rs")).unwrap();
    let layouts = text
        .split_once("fn render_layouts(")
        .unwrap()
        .1
        .split_once("fn render_usage_pills(")
        .unwrap()
        .0;
    assert!(layouts.contains("SharedString::from(format!(\"layout-option-{layout_index}\"))"));
    assert!(!layouts.contains("\"layout-option\",\n"));
}

#[test]
fn native_battery_views_do_not_fabricate_full_charge() {
    for frontend in [
        "gpui_bar",
        "gpui_component_bar",
        "iced_bar",
        "xilem_bar",
        "dioxus_bar",
    ] {
        let text =
            fs::read_to_string(repository_root().join(format!("bars/{frontend}/src/main.rs")))
                .unwrap();
        assert!(!text.contains("battery.percent.map_or(100.0"), "{frontend}");
        assert!(
            !text.contains("battery_percent.map(f32::from).unwrap_or(100.0)"),
            "{frontend}"
        );
        assert!(
            text.contains("filter(|_| battery.present)")
                || text.contains("filter(|_| state.battery.present)"),
            "{frontend}"
        );
    }
}

#[test]
fn optional_native_alpha_probes_handle_missing_libxcb_without_panicking() {
    for frontend in ["iced_bar", "xilem_bar"] {
        let text =
            fs::read_to_string(repository_root().join(format!("bars/{frontend}/src/main.rs")))
                .unwrap();
        let main = text.split_once("fn main(").unwrap().1;
        assert!(
            main.find("x11rb::xcb_ffi::load_libxcb().is_ok()")
                .is_some_and(|guard| guard < main.find("XCBConnection::connect(None)").unwrap()),
            "{frontend}'s optional probe must catch the documented lazy-loader failure"
        );
    }
}

#[test]
fn shared_shell_inventory_covers_every_frontend_without_counting_the_host() {
    let inventory: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(repository_root().join("docs/shared-shell-coverage.json")).unwrap(),
    )
    .unwrap();
    let names: BTreeSet<String> = inventory["frontends"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names.len(), 29);
    assert_eq!(names, bar_directories());
    assert!(
        repository_root()
            .join("crates/jwm_shell/Cargo.toml")
            .is_file()
    );
    assert!(!names.contains("jwm_shell"));
}

#[test]
fn rust_wasm_frontends_include_an_executable_trunk_entrypoint() {
    for frontend in ["leptos", "yew"] {
        let html = fs::read_to_string(
            repository_root().join(format!("bars/tauri_{frontend}_bar/index.html")),
        )
        .unwrap();
        assert!(
            html.contains("data-trunk rel=\"rust\""),
            "{frontend}: a CSS-only Trunk build renders an empty native webview"
        );
    }
}

#[test]
fn release_bundle_and_source_install_include_the_shared_host_and_default_frontend() {
    let root = repository_root();
    let manifest = fs::read_to_string(root.join("packaging/release-manifest.tsv")).unwrap();
    for name in [
        "jwm-shell",
        "winit_softbuffer_bar",
        "relm_bar",
        "gpui_kit_bar",
        "xilem_bar",
    ] {
        assert!(
            manifest
                .lines()
                .any(|line| line.starts_with(&format!("built\t{name}\t"))),
            "release bundle omits required executable {name}"
        );
    }
    let installer = fs::read_to_string(root.join("scripts/install-jwm.sh")).unwrap();
    assert!(installer.contains("JWM_BAR_NAME=\"${JWM_BAR_NAME:-winit_softbuffer_bar}\""));
    assert!(installer.contains("build_and_install_shell"));
    let packager = fs::read_to_string(root.join("scripts/package-release.sh")).unwrap();
    assert!(packager.contains("--bin winit_softbuffer_bar "));
}
