fn main() -> std::process::ExitCode {
    if let Some(status) = jwm_apps::viewer::decode_worker_entry() {
        return status;
    }
    if let Some(status) = jwm_apps::notes::mermaid_worker_entry() {
        return status;
    }
    let status = jwm_apps::run("org.jwm.Notes", "jwm-notes", true);
    jwm_content_recent::flush_pending();
    status
}
