use std::io;
use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;

use super::quarantined;

#[derive(Default)]
pub(super) struct OwedSave {
    failed_at: Mutex<Option<Instant>>,
    writer: Mutex<()>,
}

impl OwedSave {
    pub(super) fn is_owed(&self) -> bool {
        self.failed_at.lock().is_some()
    }

    pub(super) fn is_due_again(&self) -> bool {
        self.is_owed() && !quarantined(&self.failed_at)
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
        self.record(&saved);
        saved
    }

    pub(super) fn settle<S>(
        &self,
        slot: &Mutex<Option<Arc<S>>>,
        save: impl FnOnce(&S) -> io::Result<()>,
    ) -> io::Result<()> {
        let _writer = self.writer.lock();
        if !self.is_owed() {
            return Ok(());
        }
        let cached = slot.lock().clone();
        let saved = cached.map_or(Ok(()), |store| save(&store));
        self.record(&saved);
        saved
    }

    pub(super) fn drop_unless_owed<S>(&self, slot: &Mutex<Option<Arc<S>>>) -> bool {
        let mut cached = slot.lock();
        !self.is_owed() && cached.take().is_some()
    }

    fn record(&self, saved: &io::Result<()>) {
        *self.failed_at.lock() = saved.is_err().then(Instant::now);
    }

    #[cfg(test)]
    pub(super) fn age_the_failure(&self, by: std::time::Duration) {
        if let Some(failed_at) = &mut *self.failed_at.lock() {
            *failed_at = failed_at
                .checked_sub(by)
                .expect("test ages within the Instant range");
        }
    }
}
