fn main() -> std::process::ExitCode {
    if let Some(exit) = jwm_apps::viewer::decode_worker_entry() {
        return exit;
    }
    let status = jwm_apps::run("org.jwm.ImageViewer", "jwm-image-viewer", false);
    jwm_content_recent::flush_pending();
    status
}
