use jwm_music::{Library, Result};
use std::path::Path;
use std::sync::atomic::AtomicBool;
fn main() {
    if let Err(error) = run() {
        eprintln!("jwm-music-library: {error}");
        std::process::exit(1);
    }
}
fn run() -> Result<()> {
    let mut args: Vec<_> = std::env::args().skip(1).collect();
    if args.is_empty() || args[0] == "--help" {
        println!(
            "Usage: jwm-music-library [--database PATH] roots|add-root ROOT|remove-root ROOT|scan ROOT|search QUERY\nRoots are scanned only after add-root. Scans are incremental and transactional. Metadata requires ffprobe. Search returns up to 50 observed files. Removing a root deletes its index, preserving audio files."
        );
        return Ok(());
    }
    let database = if args.first().is_some_and(|arg| arg == "--database") {
        if args.len() < 3 {
            return Err("--database requires a path and command".into());
        }
        args.remove(0);
        Some(args.remove(0))
    } else {
        None
    };
    let mut library = match database {
        Some(path) => Library::open(Path::new(&path))?,
        None => Library::open_default()?,
    };
    let output = match args.as_slice() {
        [command] if command == "roots" => serde_json::to_value(library.roots()?)?,
        [command, root] if command == "add-root" => {
            library.add_root(Path::new(root))?;
            serde_json::json!({"added":root})
        }
        [command, root] if command == "remove-root" => {
            serde_json::json!({"removed":library.remove_root(Path::new(root))?})
        }
        [command, root] if command == "scan" => {
            serde_json::to_value(library.scan(Path::new(root), &AtomicBool::new(false))?)?
        }
        [command, query] if command == "search" => {
            serde_json::to_value(library.search(query, 50)?)?
        }
        _ => return Err("Unknown command or arguments; see --help".into()),
    };
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}
