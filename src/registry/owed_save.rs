use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::Mutex;

#[derive(Default)]
pub(super) struct OwedSave {
    owed: AtomicBool,
    writer: Mutex<()>,
}

impl OwedSave {
    pub(super) fn is_owed(&self) -> bool {
        self.owed.load(Ordering::Relaxed)
    }

    pub(super) fn publish<S>(
        &self,
        slot: &Mutex<Option<Arc<S>>>,
        store: S,
        differs_from_the_sidecar: bool,
        save: impl FnOnce(&S) -> io::Result<()>,
    ) -> io::Result<()> {
        let _writer = self.writer.lock();
        let saved = if differs_from_the_sidecar || self.is_owed() {
            save(&store)
        } else {
            Ok(())
        };
        let mut cached = slot.lock();
        *cached = Some(Arc::new(store));
        self.owed.store(saved.is_err(), Ordering::Relaxed);
        saved
    }

    pub(super) fn settle<S>(
        &self,
        slot: &Mutex<Option<Arc<S>>>,
        save: impl FnOnce(&S) -> io::Result<()>,
    ) -> io::Result<()> {
        if !self.is_owed() {
            return Ok(());
        }
        let _writer = self.writer.lock();
        let cached = slot.lock().clone();
        if let Some(store) = cached {
            save(&store)?;
        }
        self.owed.store(false, Ordering::Relaxed);
        Ok(())
    }

    pub(super) fn drop_unless_owed<S>(&self, slot: &Mutex<Option<Arc<S>>>) -> bool {
        let mut cached = slot.lock();
        !self.is_owed() && cached.take().is_some()
    }
}
