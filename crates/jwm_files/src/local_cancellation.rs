//! Forward GIO cancellation to a blocking file operation. Dropping the
//! waiting future on timeout must stop its worker and disconnect the signal.
use gtk4::{gio, prelude::*};
use jwm_file_core::Cancellation;

pub(super) struct LocalCancellation {
    caller: gio::Cancellable,
    handler: Option<gio::CancelledHandlerId>,
    local: Cancellation,
}

impl LocalCancellation {
    pub(super) fn new(caller: &gio::Cancellable) -> Self {
        let local = Cancellation::default();
        if caller.is_cancelled() {
            local.cancel();
        }
        let watcher = local.clone();
        let handler = caller.connect_cancelled(move |_| watcher.cancel());
        Self {
            caller: caller.clone(),
            handler,
            local,
        }
    }

    pub(super) fn token(&self) -> Cancellation {
        self.local.clone()
    }
}

impl Drop for LocalCancellation {
    fn drop(&mut self) {
        self.local.cancel();
        if let Some(handler) = self.handler.take() {
            self.caller.disconnect_cancelled(handler);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_reaches_each_worker_but_dropping_one_leaves_its_sibling_live() {
        let caller = gio::Cancellable::new();
        let first = LocalCancellation::new(&caller);
        let first_token = first.token();
        let second = LocalCancellation::new(&caller);
        assert!(first_token.check().is_ok());
        drop(first);
        assert!(first_token.check().is_err());
        assert!(second.token().check().is_ok());
        assert!(!caller.is_cancelled());
        caller.cancel();
        assert!(second.token().check().is_err());
        let late = LocalCancellation::new(&caller);
        assert!(late.token().check().is_err());
    }
}
