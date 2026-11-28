//! Read-only review of a historical move record's currently named files.
use crate::{
    Cancellation, ContentMatch, ContentSelection, ContentVerifyError, DirectoryHandle, MoveIntent,
    compare_regular_content, read_move_intent,
};
use std::{io, path::Path};

fn review_error(error: io::Error) -> ContentVerifyError {
    match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => {
            ContentVerifyError::SelectionChanged
        }
        _ => ContentVerifyError::Io(error),
    }
}

fn check(cancel: &Cancellation) -> Result<(), ContentVerifyError> {
    cancel.check().map_err(|_| ContentVerifyError::Cancelled)
}

/// Compare the current endpoints of a record already selected by the caller.
/// Both entries must still be regular files with the recorded identities.
/// This is an observation, not proof of durability or authority to rename.
pub fn review_move_intent_contents(
    source: &DirectoryHandle,
    displayed_source: &Path,
    slot: u8,
    expected: &MoveIntent,
    cancel: &Cancellation,
) -> Result<ContentMatch, ContentVerifyError> {
    check(cancel)?;
    let before = read_move_intent(source, displayed_source, slot).map_err(review_error)?;
    if &before != expected {
        return Err(ContentVerifyError::SelectionChanged);
    }
    let destination =
        DirectoryHandle::open_without_symlinks(&before.destination_path).map_err(review_error)?;
    if destination.identity() != before.destination_parent {
        return Err(ContentVerifyError::SelectionChanged);
    }
    let result = compare_regular_content(
        ContentSelection {
            parent: source,
            displayed_parent: displayed_source,
            name: &before.source_name,
            identity: before.source_file,
        },
        ContentSelection {
            parent: &destination,
            displayed_parent: &before.destination_path,
            name: &before.destination_name,
            identity: before.destination_file,
        },
        cancel,
    )?;
    check(cancel)?;
    let after = read_move_intent(source, displayed_source, slot).map_err(review_error)?;
    if after != before {
        return Err(ContentVerifyError::SelectionChanged);
    }
    check(cancel)?;
    Ok(result)
}
