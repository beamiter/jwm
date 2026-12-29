//! Filename conventions for the bounded UTF-8 code and log readers.

use std::path::Path;

/// File names eligible for the read-only code reader.
pub fn supports_code(path: &Path) -> bool {
    const NAMES: &[&str] = &[
        "build",
        "cmakelists.txt",
        "dockerfile",
        "gemfile",
        "justfile",
        "makefile",
        "rakefile",
    ];
    matches_name(path, NAMES, &[]) || code_extension(path).is_some()
}

/// The canonical extension for the shared code reader and editor.
pub fn code_extension(path: &Path) -> Option<&'static str> {
    const EXTENSIONS: &[&str] = &[
        "asm", "bazel", "bash", "c", "cc", "clj", "cmake", "cpp", "cs", "css", "cxx", "dart", "el",
        "erl", "ex", "exs", "fish", "fs", "go", "h", "hpp", "hs", "htm", "html", "java", "jl",
        "js", "json", "jsx", "kt", "kts", "lua", "m", "mjs", "ml", "mli", "nix", "php", "pl",
        "proto", "py", "r", "rb", "rs", "scala", "sh", "sql", "svelte", "swift", "tf", "toml",
        "ts", "tsx", "vim", "vue", "xml", "yaml", "yml", "zig", "zsh",
    ];
    let extension = path.extension()?;
    EXTENSIONS
        .iter()
        .copied()
        .find(|known| extension.eq_ignore_ascii_case(known))
}

/// File names commonly used for plain logs and captured process output.
pub fn supports_log(path: &Path) -> bool {
    matches_name(path, &["stdout", "stderr"], &["log", "out", "err"])
}

fn matches_name(path: &Path, names: &[&str], extensions: &[&str]) -> bool {
    path.file_name()
        .is_some_and(|name| names.iter().any(|known| name.eq_ignore_ascii_case(known)))
        || path.extension().is_some_and(|extension| {
            extensions
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}
