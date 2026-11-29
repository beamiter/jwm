//! One explicitly selected root, one worker-owned memory index.
use futures_channel::oneshot;
use jwm_file_core::{
    Cancellation, FileIdentity, WalkOptions, WalkSummary, validate_indexed_regular,
};
use jwm_file_index::{IndexError, IndexScope, IndexedItem, NameIndex, SearchCursor, SearchPage};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread;

pub(crate) type SearchReply = Result<SearchPage, IndexError>;
type Ready = oneshot::Receiver<Result<WalkSummary, IndexError>>;

pub(crate) type RevealReply = Result<Option<IndexedItem>, IndexError>;

enum Request {
    Query {
        literal: String,
        after: Option<SearchCursor>,
        reply: oneshot::Sender<SearchReply>,
    },
    Reveal {
        raw: Vec<u8>,
        reply: oneshot::Sender<RevealReply>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Busy {
    Pending,
    Stopped,
}

pub(crate) struct IndexWorker {
    requests: SyncSender<Request>,
    cancel: Cancellation,
}

const ROOT_SLOT: i64 = 1;
const OPTIONS: WalkOptions = WalkOptions {
    entries: 25_000,
    directories: 1_024,
    depth: 24,
    show_hidden: false,
};

impl IndexWorker {
    pub(crate) fn start(
        selected_root: PathBuf,
        expected_identity: FileIdentity,
    ) -> std::io::Result<(Self, Ready)> {
        let cancel = Cancellation::default();
        let worker_cancel = cancel.clone();
        let (send, requests) = mpsc::sync_channel::<Request>(1);
        let (ready, wait) = oneshot::channel();
        thread::Builder::new()
            .name("jwm-file-index".to_owned())
            .spawn(move || {
                let result = build(&selected_root, expected_identity, &worker_cancel);
                match result {
                    Ok((index, scope, summary)) => {
                        if ready.send(Ok(summary)).is_err() {
                            return;
                        }
                        while let Ok(request) = requests.recv() {
                            if worker_cancel.check().is_err() {
                                break;
                            }
                            match request {
                                Request::Query {
                                    literal,
                                    after,
                                    reply,
                                } => {
                                    let result = index.search_page(
                                        ROOT_SLOT,
                                        scope,
                                        &literal,
                                        after.as_ref(),
                                    );
                                    if worker_cancel.check().is_err() {
                                        break;
                                    }
                                    let _ = reply.send(result);
                                }
                                Request::Reveal { raw, reply } => {
                                    let result = index
                                        .observed_regular(ROOT_SLOT, scope, &raw)
                                        .and_then(|observed| {
                                            if let Some(item) = observed {
                                                validate_indexed_regular(
                                                    &selected_root,
                                                    expected_identity,
                                                    Path::new(OsStr::from_bytes(&raw)),
                                                    item.parent_identity,
                                                    item.identity,
                                                    &worker_cancel,
                                                )
                                                .map_err(IndexError::Walk)?;
                                            }
                                            Ok(observed)
                                        });
                                    if worker_cancel.check().is_err() {
                                        break;
                                    }
                                    let _ = reply.send(result);
                                }
                            }
                        }
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                    }
                }
            })?;
        Ok((
            Self {
                requests: send,
                cancel,
            },
            wait,
        ))
    }

    pub(crate) fn query(
        &self,
        literal: String,
        after: Option<SearchCursor>,
    ) -> Result<oneshot::Receiver<SearchReply>, Busy> {
        let (reply, receive) = oneshot::channel();
        self.send(Request::Query {
            literal,
            after,
            reply,
        })?;
        Ok(receive)
    }

    pub(crate) fn reveal(&self, raw: Vec<u8>) -> Result<oneshot::Receiver<RevealReply>, Busy> {
        let (reply, receive) = oneshot::channel();
        self.send(Request::Reveal { raw, reply })?;
        Ok(receive)
    }

    fn send(&self, request: Request) -> Result<(), Busy> {
        self.requests
            .try_send(request)
            .map_err(|error| match error {
                TrySendError::Full(_) => Busy::Pending,
                TrySendError::Disconnected(_) => Busy::Stopped,
            })
    }
}

impl Drop for IndexWorker {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn build(
    root: &std::path::Path,
    identity: FileIdentity,
    cancel: &Cancellation,
) -> Result<(NameIndex, IndexScope, WalkSummary), IndexError> {
    let mut index = NameIndex::memory()?;
    let starting = index.register(ROOT_SLOT, root, identity)?;
    let (complete, summary) = index.rebuild(ROOT_SLOT, starting, OPTIONS, cancel)?;
    Ok((index, complete, summary))
}
