fn main() -> std::process::ExitCode {
    if let Some(exit) = jwm_apps::viewer::decode_worker_entry() {
        return exit;
    }
    jwm_apps::run("org.jwm.ImageViewer", "jwm-image-viewer", false)
}
