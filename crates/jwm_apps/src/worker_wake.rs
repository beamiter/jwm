//! Completion notifications for workers that can start before window creation.
use std::sync::{Arc, OnceLock, Weak, mpsc};

pub(crate) type Wake = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub(crate) struct Registration(Arc<OnceLock<Wake>>);

impl Registration {
    pub(crate) fn install(&self, wake: &Wake) -> &Wake {
        self.0.get_or_init(|| wake.clone())
    }

    pub(crate) fn callback(&self) -> Option<Wake> {
        self.0.get().cloned()
    }

    pub(crate) fn notifier(&self) -> Notifier {
        Notifier(Arc::downgrade(&self.0))
    }
}

// A detached decoder must not keep a closed preview's registration alive.
#[derive(Default)]
pub(crate) struct Notifier(Weak<OnceLock<Wake>>);

impl Notifier {
    pub(crate) fn notify(&self) {
        if let Some(owner) = self.0.upgrade()
            && let Some(wake) = owner.get()
        {
            wake();
        }
    }

    pub(crate) fn publish<T>(&self, sender: mpsc::Sender<T>, result: T) {
        if sender.send(result).is_ok() {
            self.notify();
        }
    }
}
