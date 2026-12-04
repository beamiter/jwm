use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    if let Some(first) = args.next() {
        if matches!(first.to_str(), Some("--help" | "-h")) && args.next().is_none() {
            println!(
                "Usage: jwm-contentd\nMaintain the current user's opted-in Knowledge indexes."
            );
            return ExitCode::SUCCESS;
        }
        eprintln!("Usage: jwm-contentd");
        return ExitCode::from(2);
    }

    match jwm_knowledge::text_index::run_index_service() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("jwm-contentd: {error}");
            ExitCode::FAILURE
        }
    }
}
