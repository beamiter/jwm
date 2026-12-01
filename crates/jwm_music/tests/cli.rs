use std::path::Path;
use std::process::Command;
fn cli(database: &Path, args: &[&str]) -> serde_json::Value {
    let output = Command::new(env!("CARGO_BIN_EXE_jwm-music-library"))
        .arg("--database")
        .arg(database)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}
#[test]
fn separate_processes_retain_and_remove_an_explicit_library() {
    let root = std::env::temp_dir().join(format!("jwm-music-cli-{}", std::process::id()));
    let music = root.join("music");
    std::fs::create_dir_all(&music).unwrap();
    let database = root.join("catalog.sqlite3");
    let audio = music.join("song.wav");
    assert!(
        Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=0.1",
                "-metadata",
                "title=Persistent Fixture"
            ])
            .arg(&audio)
            .status()
            .unwrap()
            .success()
    );
    cli(&database, &["add-root", music.to_str().unwrap()]);
    assert_eq!(
        cli(&database, &["scan", music.to_str().unwrap()])["indexed"],
        1
    );
    assert_eq!(
        cli(&database, &["search", "Persistent"])[0]["title"],
        "Persistent Fixture"
    );
    assert_eq!(
        cli(&database, &["remove-root", music.to_str().unwrap()])["removed"],
        true
    );
    assert_eq!(
        cli(&database, &["search", "Persistent"]),
        serde_json::json!([])
    );
    assert!(audio.exists());
    std::fs::remove_dir_all(root).unwrap();
}
