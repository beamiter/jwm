//! A one-shot receipt for a user-activated, durable citation.

use super::{
    Catalog, Job, SavedExcerpt, TabState, View, display_path, error_text, image, media, pdf,
    read_catalog,
};
use jwm_file_core::Cancellation;
use jwm_knowledge::{
    code_workspace::{self, CodeSource, ReopenedCode},
    image_workspace::{self, ReopenedImageExcerpt},
    pdf_workspace::{self, ReopenedPdfExcerpt},
    store::{LocatedExcerpt, Store},
    text_workspace::{self, OpenText, ReopenedExcerpt},
};
use std::{path::Path, rc::Rc};

const UNKNOWN: &str = "找不到此摘录，或其来源已不在授权的知识空间。";
const CHANGED: &str = "摘录的来源位置或授权已变化，请重新打开引用。";

impl TabState {
    pub(crate) fn for_excerpt(id: String) -> Self {
        Self {
            active: true,
            show_collected: true,
            incoming_excerpt: Some(id),
            ..Self::default()
        }
    }
}

struct Receipt {
    target: LocatedExcerpt,
    catalog: Catalog,
    rows: Vec<SavedExcerpt>,
    selected: i32,
}

enum Reopened {
    Text(ReopenedExcerpt),
    Code(ReopenedCode),
    Pdf(Box<ReopenedPdfExcerpt>),
    Image(ReopenedImageExcerpt),
    Media(media::Reopened),
}

impl View {
    pub(super) fn open_incoming_excerpt(self: &Rc<Self>, id: String) {
        self.status.set_text("正在查找引用的摘录…");
        self.run(
            Job::Read,
            None,
            move |store, _| prepare_receipt(&store, &id),
            Self::open_receipt,
        );
    }

    fn open_receipt(self: &Rc<Self>, receipt: Receipt) {
        let Receipt {
            target,
            catalog,
            rows,
            selected,
        } = receipt;
        let Some(state) = self.update(|state| {
            state.space = Some(target.space);
            state.document = Some(target.document.clone());
            state.collection = None;
            state.root = None;
            state.pdf_page = None;
        }) else {
            return;
        };
        self.catalog.replace(catalog);
        self.render_catalog(&state);
        self.layout.reset_reader_scroll();
        self.layout.show_reader(true);
        self.title.set_text(&display_path(&target.path));
        self.reader_stack
            .set_visible_child_name(match &target.excerpt {
                SavedExcerpt::Text(_) => "text",
                SavedExcerpt::Pdf(_) => "pdf",
                SavedExcerpt::Image(_) => "image",
                SavedExcerpt::Media(_) => "media",
            });
        self.show_saved_excerpts(rows);
        self.excerpts
            .select_row(self.excerpts.row_at_index(selected).as_ref());
        let Some(hold) = self.hold(&target.path) else {
            return;
        };
        let space = target.space;
        let document = target.document.clone();
        self.status.set_text("正在核对摘录来源…");
        self.run(
            Job::Read,
            Some(hold),
            move |mut store, cancel| reopen(&mut store, &target, &cancel),
            move |view, reopened| {
                if view.current().is_some_and(|state| {
                    state.space == Some(space)
                        && state.document.as_deref() == Some(document.as_str())
                }) {
                    match reopened {
                        Reopened::Text(reopened) => view.display_reopened_text(reopened),
                        Reopened::Code(reopened) => view.display_reopened_code(reopened),
                        Reopened::Pdf(reopened) => view.display_reopened_pdf(Ok(*reopened)),
                        Reopened::Image(reopened) => view.display_reopened_image(reopened),
                        Reopened::Media(reopened) => view.display_reopened_media(reopened),
                    }
                }
            },
        );
    }
}

fn prepare_receipt(store: &Store, id: &str) -> Result<Receipt, String> {
    let target = store
        .locate_excerpt(id)
        .map_err(error_text)?
        .ok_or(UNKNOWN)?;
    let spaces = store.spaces().map_err(error_text)?;
    if !spaces.iter().any(|(space, _)| *space == target.space) {
        return Err(UNKNOWN.into());
    }
    let (_, _, catalog) = read_catalog(store, spaces, Some(target.space), None, None)?;
    if !catalog
        .documents
        .iter()
        .any(|document| document.id == target.document && document.path == target.path)
    {
        return Err(CHANGED.into());
    }
    let rows = match &target.excerpt {
        SavedExcerpt::Text(_) => store
            .excerpts(target.space, &target.document)
            .map_err(error_text)?
            .into_iter()
            .map(SavedExcerpt::Text)
            .collect::<Vec<_>>(),
        SavedExcerpt::Pdf(_) => store
            .pdf_excerpts(target.space, &target.document)
            .map_err(error_text)?
            .into_iter()
            .map(SavedExcerpt::Pdf)
            .collect(),
        SavedExcerpt::Image(_) => store
            .image_excerpts(target.space, &target.document)
            .map_err(error_text)?
            .into_iter()
            .map(SavedExcerpt::Image)
            .collect(),
        SavedExcerpt::Media(_) => store
            .media_excerpts(target.space, &target.document)
            .map_err(error_text)?
            .into_iter()
            .map(SavedExcerpt::Media)
            .collect(),
    };
    let selected = rows.iter().position(|row| row == &target.excerpt);
    let selected = selected
        .and_then(|selected| i32::try_from(selected).ok())
        .ok_or(UNKNOWN)?;
    Ok(Receipt {
        target,
        catalog,
        rows,
        selected,
    })
}

fn reopen(
    store: &mut Store,
    target: &LocatedExcerpt,
    cancel: &Cancellation,
) -> Result<Reopened, String> {
    verify_receipt(store, target, &target.path)?;
    let accepts = |path: &Path, document: &str| path == target.path && document == target.document;
    let reopened = match &target.excerpt {
        SavedExcerpt::Text(excerpt) if excerpt.anchor.code().is_some() => {
            let result = code_workspace::reopen_excerpt(store, target.space, excerpt, cancel)
                .map_err(error_text)?;
            match result.source.as_ref() {
                Some(CodeSource::Workspace(source)) => verify_text_source(target, source)?,
                Some(CodeSource::Git { path, .. })
                    if !store
                        .version(excerpt.version)
                        .map_err(error_text)?
                        .is_some_and(|version| {
                            version.document_id == target.document && &version.captured_path == path
                        }) =>
                {
                    return Err(CHANGED.into());
                }
                Some(CodeSource::Git { .. }) | None => {}
            }
            Reopened::Code(result)
        }
        SavedExcerpt::Text(excerpt) => {
            let result = text_workspace::reopen_excerpt(store, target.space, excerpt, cancel)
                .map_err(error_text)?;
            if let Some(source) = &result.source {
                verify_text_source(target, source)?;
            }
            Reopened::Text(result)
        }
        SavedExcerpt::Pdf(excerpt) => {
            let result = pdf_workspace::reopen_excerpt(
                store,
                target.space,
                excerpt,
                pdf::RENDER_DIMENSION,
                cancel,
            )
            .map_err(pdf::error)?;
            if result
                .document
                .as_ref()
                .is_some_and(|source| !accepts(source.path(), source.document_id()))
            {
                return Err(CHANGED.into());
            }
            Reopened::Pdf(Box::new(result))
        }
        SavedExcerpt::Image(excerpt) => {
            let result =
                image_workspace::reopen_excerpt(store, target.space, excerpt, image::SIZE, cancel)
                    .map_err(image::error)?;
            if result
                .source
                .as_ref()
                .is_some_and(|source| !accepts(source.path(), source.document_id()))
            {
                return Err(CHANGED.into());
            }
            Reopened::Image(result)
        }
        SavedExcerpt::Media(excerpt) => {
            let result = media::reopen(store, target.space, excerpt, cancel)?;
            if result
                .source()
                .is_some_and(|source| !accepts(source.path(), source.document_id()))
            {
                return Err(CHANGED.into());
            }
            Reopened::Media(result)
        }
    };
    cancel.check().map_err(error_text)?;
    let path = match &reopened {
        Reopened::Text(result) => result
            .source
            .as_ref()
            .map_or(target.path.as_path(), |source| source.path()),
        Reopened::Code(ReopenedCode {
            source: Some(CodeSource::Workspace(source)),
            ..
        }) => source.path(),
        _ => &target.path,
    };
    verify_receipt(store, target, path)?;
    Ok(reopened)
}

fn verify_text_source(target: &LocatedExcerpt, source: &OpenText) -> Result<(), String> {
    if source.document_id() == target.document
        && (source.path() == target.path || source.recovered_from() == Some(target.path.as_path()))
    {
        Ok(())
    } else {
        Err(CHANGED.into())
    }
}

fn verify_receipt(store: &Store, target: &LocatedExcerpt, path: &Path) -> Result<(), String> {
    let Some(current) = store
        .locate_excerpt(target.excerpt.id())
        .map_err(error_text)?
    else {
        return Err(UNKNOWN.into());
    };
    if current.space == target.space
        && current.document == target.document
        && current.excerpt == target.excerpt
        && current.path == path
    {
        Ok(())
    } else {
        Err(CHANGED.into())
    }
}
