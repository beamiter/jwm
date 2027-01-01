const MAX_TEXT_BYTES: u64 = 8 * 1024 * 1024;
fn read_limited(reader: impl Read) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_TEXT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_TEXT_BYTES {
        return Err("文件实际内容超过 8 MiB，未打开或修改原文件。".into());
    }
    Ok(bytes)
}

use std::{io::Read,path::PathBuf};
type NotesRows = Vec<(PathBuf,String)>;
#[path = "notes_search.rs"]
mod notes_search;
