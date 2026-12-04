//! Read-only code citations scoped to collected local sources.

mod git;

use std::path::{Path, PathBuf};

use jwm_file_core::{Cancellation, FileIdentity};
use sha2::{Digest, Sha256};

use crate::{
    anchors::{AnchorResolution, SourceText, SourceUnavailable, TextAnchor, TextRange},
    code_anchors::{CodeAnchor, CodeLineRange},
    local_source::{self, Binding, LocalSourceError, METADATA_BYTES},
    store::{CollectionId, Excerpt, SavedExcerpt, SpaceId, Store, StoreError},
    text_workspace::{self, MAX_TEXT_BYTES, OpenText, TextWorkspaceError},
};

type Result<T> = std::result::Result<T, TextWorkspaceError>;

pub struct CodeSelection<'a> {
    pub request_id: &'a str,
    pub lines: CodeLineRange,
    pub comment: &'a str,
}

#[derive(Debug)]
pub enum CodeSource {
    Workspace(OpenText),
    Git { path: PathBuf, text: String },
}

impl CodeSource {
    pub fn path(&self) -> &Path {
        match self {
            Self::Workspace(opened) => opened.path(),
            Self::Git { path, .. } => path,
        }
    }

    pub fn text(&self) -> &str {
        match self {
            Self::Workspace(opened) => opened.text(),
            Self::Git { text, .. } => text,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodeResolution {
    Exact(TextRange),
    VersionChanged,
    Unavailable(SourceUnavailable),
    InvalidAnchor,
}

#[derive(Debug)]
pub struct ReopenedCode {
    pub resolution: CodeResolution,
    pub source: Option<CodeSource>,
}

/// File names eligible for the bounded UTF-8 code reader.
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
    const EXTENSIONS: &[&str] = &[
        "asm", "bazel", "bash", "c", "cc", "clj", "cmake", "cpp", "cs", "css", "cxx", "dart", "el",
        "erl", "ex", "exs", "fish", "fs", "go", "h", "hpp", "hs", "html", "java", "jl", "js",
        "json", "jsx", "kt", "kts", "lua", "m", "mjs", "ml", "mli", "nix", "php", "pl", "proto",
        "py", "r", "rb", "rs", "scala", "sh", "sql", "svelte", "swift", "tf", "toml", "ts", "tsx",
        "vim", "vue", "xml", "yaml", "yml", "zig", "zsh",
    ];
    path.file_name()
        .is_some_and(|name| NAMES.iter().any(|known| name.eq_ignore_ascii_case(known)))
        || path.extension().is_some_and(|extension| {
            EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

pub fn register_expected_code(
    store: &mut Store,
    space: SpaceId,
    root: &Path,
    relative: &Path,
    expected: FileIdentity,
    collection: Option<CollectionId>,
    cancel: &Cancellation,
) -> Result<OpenText> {
    if !supports_code(relative) {
        return Err(TextWorkspaceError::UnsupportedFormat);
    }
    text_workspace::register_expected_text(
        store, space, root, relative, expected, collection, cancel,
    )
}

pub fn open_code(
    store: &mut Store,
    space: SpaceId,
    document: &str,
    cancel: &Cancellation,
) -> Result<OpenText> {
    let (path, _, _) = text_workspace::saved_source(store, space, document)?;
    if !supports_code(&path) {
        return Err(TextWorkspaceError::UnsupportedFormat);
    }
    text_workspace::open_text(store, space, document, cancel)
}

/// Hold and reverify the selected working-tree revision while looking for an
/// exact HEAD blob. A dirty, untracked or unverified file keeps workspace provenance.
pub fn capture_lines(
    store: &mut Store,
    space: SpaceId,
    displayed: &OpenText,
    selection: CodeSelection<'_>,
    cancel: &Cancellation,
) -> Result<Excerpt> {
    let unverified = || TextWorkspaceError::Unavailable(SourceUnavailable::Unverified);
    if space != displayed.space() || !supports_code(displayed.path()) {
        return Err(unverified());
    }
    let (path, source_identity, root) =
        text_workspace::saved_source(store, space, displayed.document_id())?;
    let (root_revision, roots) = store.root_authorization(space)?;
    if !roots.contains(&root) {
        return Err(unverified());
    }
    let relative = path.strip_prefix(&root.path).map_err(|_| unverified())?;
    let root_identity = text_workspace::verify_root(&root)?;
    if path != displayed.path() {
        return Err(unverified());
    }
    let (identity_key, _) =
        local_source::split_source_key(&source_identity).ok_or_else(unverified)?;
    let pinned = local_source::pin(
        &root.path,
        root_identity,
        relative,
        Some(Binding::Saved {
            identity_key,
            version_key: Some(&displayed.fingerprint()[..METADATA_BYTES]),
        }),
        MAX_TEXT_BYTES,
        cancel,
    )
    .map_err(text_workspace::classify_read_error)?;
    if selection.lines.byte_range(displayed.text()).is_none() {
        return Err(TextWorkspaceError::InvalidSelection);
    }
    let revision = if let Some(located) = store.locate_excerpt(selection.request_id)? {
        // A retry preserves the proof previously saved for this exact capture,
        // even if HEAD moved or Git is temporarily unavailable.
        match located.excerpt {
            SavedExcerpt::Text(saved)
                if located.space == space
                    && saved.version == displayed.version()
                    && saved.comment == selection.comment
                    && saved
                        .anchor
                        .code()
                        .is_some_and(|code| code.lines() == selection.lines) =>
            {
                saved.anchor.code().and_then(CodeAnchor::git).cloned()
            }
            _ => return Err(StoreError::RequestConflict.into()),
        }
    } else {
        git::capture(&root, relative, displayed.text().as_bytes(), cancel)
    };
    pinned
        .verify(cancel)
        .map_err(text_workspace::classify_read_error)?;
    let anchor =
        TextAnchor::capture_code(displayed.text(), CodeAnchor::new(selection.lines, revision))
            .ok_or(TextWorkspaceError::InvalidSelection)?;
    let excerpt = Excerpt {
        id: selection.request_id.to_owned(),
        version: displayed.version(),
        anchor,
        comment: selection.comment.to_owned(),
    };
    store.capture_code(space, &excerpt, root_revision)?;
    Ok(excerpt)
}

/// Resolve only exact selected bytes in the original working revision or Git object.
pub fn reopen_excerpt(
    store: &mut Store,
    space: SpaceId,
    excerpt: &Excerpt,
    cancel: &Cancellation,
) -> Result<ReopenedCode> {
    let unresolved = |resolution| {
        Ok(ReopenedCode {
            resolution,
            source: None,
        })
    };
    let Some(code) = excerpt.anchor.code().filter(|_| excerpt.anchor.is_valid()) else {
        return unresolved(CodeResolution::InvalidAnchor);
    };
    let Some(located) = store.locate_excerpt(&excerpt.id)?.filter(|located| {
        located.space == space
            && matches!(&located.excerpt, SavedExcerpt::Text(record) if record == excerpt)
    }) else {
        return unresolved(CodeResolution::Unavailable(SourceUnavailable::Unverified));
    };
    let Some(captured) = store.version(excerpt.version)? else {
        return unresolved(CodeResolution::Unavailable(SourceUnavailable::Missing));
    };
    let changed = match open_code(store, space, &located.document, cancel) {
        Ok(opened) => {
            let same_bytes_after_verified_move = opened.path() != captured.captured_path
                && captured.fingerprint.get(METADATA_BYTES..)
                    == Some(&opened.fingerprint()[METADATA_BYTES..]);
            if opened.fingerprint().as_slice() == captured.fingerprint
                || same_bytes_after_verified_move
            {
                return Ok(exact(excerpt, CodeSource::Workspace(opened)));
            }
            CodeResolution::VersionChanged
        }
        Err(TextWorkspaceError::Unavailable(reason)) => CodeResolution::Unavailable(reason),
        Err(TextWorkspaceError::UnsupportedFormat) => {
            CodeResolution::Unavailable(SourceUnavailable::Unverified)
        }
        Err(error) => return Err(error),
    };
    if let Some(revision) = code.git() {
        let (root_revision, roots) = store.root_authorization(space)?;
        if let Some(bytes) = git::reopen(&roots, &captured.captured_path, revision, cancel)
            && captured.fingerprint.get(METADATA_BYTES..) == Some(Sha256::digest(&bytes).as_slice())
            && let Ok(text) = String::from_utf8(bytes)
        {
            if store.root_authorization(space)?.0 != root_revision
                || store.locate_excerpt(&excerpt.id)?.as_ref() != Some(&located)
            {
                return unresolved(CodeResolution::Unavailable(SourceUnavailable::Unverified));
            }
            return Ok(exact(
                excerpt,
                CodeSource::Git {
                    path: captured.captured_path,
                    text,
                },
            ));
        }
    }
    cancel.check().map_err(|_| LocalSourceError::Cancelled)?;
    unresolved(changed)
}

fn exact(excerpt: &Excerpt, source: CodeSource) -> ReopenedCode {
    let (resolution, source) = match excerpt.anchor.resolve(SourceText::Unchanged(source.text())) {
        AnchorResolution::Exact(range) => (CodeResolution::Exact(range), Some(source)),
        _ => (CodeResolution::InvalidAnchor, None),
    };
    ReopenedCode { resolution, source }
}

#[cfg(test)]
mod tests;
