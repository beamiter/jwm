#![allow(dead_code)]
pub fn note_title(text: &str) -> String {
    text.lines()
        .find(|line| !line.trim().is_empty() && !jwm_knowledge::markdown::is_metadata_line(line))
        .map(|line| line.trim().chars().take(48).collect())
        .unwrap_or_else(|| "未命名备忘录".into())
}

mod notes_scope;
#[path = "notes_shim.rs"]
mod notes;
