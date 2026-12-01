fn main() -> std::process::ExitCode {
    let status = jwm_apps::run("org.jwm.Notes", "jwm-notes", true);
    jwm_content_recent::flush_pending();
    status
}
