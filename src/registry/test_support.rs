use std::sync::atomic::AtomicUsize;

use super::*;

pub(crate) use crate::scratch::{ScratchPath, scratch_dir, scratch_path};

pub(crate) use super::passages::arm_before_index_fold_checkpoint;

/// Log lines at `level` and above, captured on the calling thread for
/// as long as this lives.
pub(crate) struct CapturedLogs {
    bytes: Arc<std::sync::Mutex<Vec<u8>>>,
    _guard: tracing::subscriber::DefaultGuard,
}

impl CapturedLogs {
    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.bytes.lock().unwrap().clone()).unwrap()
    }
}

#[derive(Clone)]
struct CapturedWriter(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) fn capture_logs(level: tracing::Level) -> CapturedLogs {
    let bytes: Arc<std::sync::Mutex<Vec<u8>>> = Arc::default();
    let writer = CapturedWriter(Arc::clone(&bytes));
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    CapturedLogs {
        bytes,
        _guard: tracing::subscriber::set_default(subscriber),
    }
}

pub(crate) struct ScratchState {
    state: AppState,
    pub(crate) dir: ScratchPath,
}

pub(crate) fn scratch_state(tag: &str) -> ScratchState {
    let dir = scratch_path(tag);
    ScratchState {
        state: AppState::boot(dir.clone(), usize::MAX, None).unwrap(),
        dir,
    }
}

impl std::ops::Deref for ScratchState {
    type Target = AppState;

    fn deref(&self) -> &AppState {
        &self.state
    }
}

pub(crate) fn rewrite_while_reload_waits<L, T: Send>(
    reload_lock: &parking_lot::Mutex<L>,
    rewrite: impl FnOnce(),
    reload: impl FnOnce() -> T + Send,
) -> T {
    let held = reload_lock.lock();
    std::thread::scope(|scope| {
        let reload = scope.spawn(reload);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !reload.is_finished() && !has_parked_waiter(reload_lock) {
            assert!(
                std::time::Instant::now() < deadline,
                "the reload neither finished nor parked on the reload lock"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        rewrite();
        drop(held);
        reload.join().unwrap()
    })
}

fn has_parked_waiter<L>(lock: &parking_lot::Mutex<L>) -> bool {
    // SAFETY: `raw` is used only for the address parking_lot parks this
    // mutex's waiters under. The filter unparks nobody, and neither
    // closure panics or calls into parking_lot.
    unsafe {
        let key = std::ptr::from_ref(lock.raw()).addr();
        parking_lot_core::unpark_filter(
            key,
            |_| parking_lot_core::FilterOp::Stop,
            |_| parking_lot_core::DEFAULT_UNPARK_TOKEN,
        )
        .have_more_threads
    }
}

/// The stem (id) of the `context` named `name` in `dir`, read back
/// from the sidecar metas on disk — for assertions that outlive the
/// `AppState` that created the context (a reboot boundary), where
/// `AppState::stem_of` has nothing to answer from. Panics on a name
/// no sidecar records.
pub(crate) fn stem_on_disk(dir: &Path, name: &str) -> String {
    for dir_entry in fs::read_dir(dir).expect("data dir must be listable") {
        let path = dir_entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stem) = file_name.strip_suffix(".meta.json") else {
            continue;
        };
        let Ok(bytes) = fs::read(&path) else { continue };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        if value.get("name").and_then(|v| v.as_str()) == Some(name) {
            return stem.to_string();
        }
    }
    panic!("no sidecar in {} records the name '{name}'", dir.display());
}

pub(crate) fn loaded_map(state: &AppState) -> HashMap<String, bool> {
    state
        .directory()
        .into_iter()
        .map(|entry| (entry.name, entry.loaded))
        .collect()
}

/// The rendered /metrics body — the public read surface every
/// counter assertion goes through.
pub(crate) fn rendered(state: &AppState) -> String {
    state.metrics().render_prometheus(&state.gauge_snapshot())
}

pub(crate) fn assoc_op(
    subject: &str,
    label: &str,
    object: &str,
    weight: f64,
    source: Option<&str>,
) -> AssocOp {
    AssocOp {
        subject: subject.to_string(),
        label: label.to_string(),
        object: object.to_string(),
        weight,
        source: source.map(String::from),
        paragraph: None,
    }
}

/// Wraps a plain source→text map as submissions — the shape almost
/// every passage test wants.
pub(crate) fn plain(
    passages: BTreeMap<String, String>,
) -> BTreeMap<String, crate::passages::PassageSubmission> {
    passages
        .into_iter()
        .map(|(source, text)| (source, crate::passages::PassageSubmission::plain(text)))
        .collect()
}

pub(crate) fn boot_for_passage_embedding(
    dir: &Path,
    embedder: Arc<dyn EmbeddingProvider>,
    limit: usize,
) -> AppState {
    AppState::boot_with(
        dir.to_path_buf(),
        usize::MAX,
        Some(embedder),
        BootOptions {
            embed_passages: true,
            passage_vector_limit: limit,
            ..BootOptions::default()
        },
    )
    .unwrap()
}

pub(crate) fn assert_a_later_cache_use_evicts_the_context_used_before(
    tag: &str,
    cache_use: impl Fn(&AppState, &str),
) {
    let dir = scratch_dir(tag);
    let one_context = {
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        for name in ["first", "second"] {
            state
                .create(name, ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            state
                .store_passages(
                    &state.id_of(name),
                    plain(BTreeMap::from([(
                        "doc".to_string(),
                        "仕込み水は雲居山の伏流水。\n\n".repeat(400),
                    )])),
                )
                .unwrap()
                .unwrap();
        }
        state.flush_dirty();
        let first = state.lookup_named("first").unwrap();
        assert!(state.evict_entry("first", &first));
        cache_use(&state, &state.id_of("first"));
        first.cache_footprint()
    };
    assert!(one_context > 0, "{tag}: the use loads no cache at all");

    let state = AppState::boot(dir.clone(), one_context + one_context / 2, None).unwrap();
    let first = state.lookup_named("first").unwrap();
    let second = state.lookup_named("second").unwrap();
    cache_use(&state, &state.id_of("first"));
    assert!(first.cache_footprint() > 0, "{tag}: first is not resident");
    cache_use(&state, &state.id_of("second"));
    assert_eq!(
        first.cache_footprint(),
        0,
        "{tag}: two contexts stayed resident under a budget with room for one"
    );
    assert!(
        second.cache_footprint() > 0,
        "{tag}: the context just used was evicted"
    );
}

/// Deterministic provider: a text starting with a mapped key gets
/// that key's unit vector (glosses start with their name), anything
/// else lands on an axis orthogonal to all of them. Counts provider
/// round trips so cache behavior is observable.
pub(crate) struct MockEmbeddings {
    pub(crate) keys: Vec<(String, Vec<f32>)>,
    pub(crate) calls: Arc<AtomicUsize>,
}

impl MockEmbeddings {
    pub(crate) fn fruity(calls: &Arc<AtomicUsize>) -> Self {
        Self {
            keys: vec![
                ("りんご".to_string(), vec![1.0, 0.0, 0.0]),
                ("アップル".to_string(), vec![0.96, 0.28, 0.0]),
                ("みかん".to_string(), vec![0.28, 0.96, 0.0]),
            ],
            calls: Arc::clone(calls),
        }
    }
}

impl EmbeddingProvider for MockEmbeddings {
    fn model(&self) -> &str {
        "mock"
    }

    fn embed(
        &self,
        texts: &[&str],
        _purpose: EmbedPurpose,
        _deadline: Deadline,
    ) -> Result<Vec<Vec<f32>>, String> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(texts
            .iter()
            .map(|text| {
                self.keys
                    .iter()
                    .find(|(key, _)| text.starts_with(key.as_str()))
                    .map(|(_, vector)| vector.clone())
                    .unwrap_or_else(|| vec![0.0, 0.0, 1.0])
            })
            .collect())
    }
}

pub(crate) struct SwitchableEmbeddings {
    pub(crate) model: &'static str,
    pub(crate) width: AtomicUsize,
    pub(crate) calls_until_outage: AtomicUsize,
    pub(crate) inputs_sold: AtomicUsize,
}

impl SwitchableEmbeddings {
    pub(crate) fn healthy(model: &'static str) -> Arc<Self> {
        Arc::new(Self {
            model,
            width: AtomicUsize::new(2),
            calls_until_outage: AtomicUsize::new(usize::MAX),
            inputs_sold: AtomicUsize::new(0),
        })
    }

    pub(crate) fn down(model: &'static str) -> Arc<Self> {
        let provider = Self::healthy(model);
        provider.fail_after(0);
        provider
    }

    pub(crate) fn fail_after(&self, calls: usize) {
        self.calls_until_outage.store(calls, Ordering::Relaxed);
    }

    pub(crate) fn take_inputs_sold(&self) -> usize {
        self.inputs_sold.swap(0, Ordering::Relaxed)
    }
}

impl EmbeddingProvider for SwitchableEmbeddings {
    fn model(&self) -> &str {
        self.model
    }

    fn embed(
        &self,
        texts: &[&str],
        _purpose: EmbedPurpose,
        _deadline: Deadline,
    ) -> Result<Vec<Vec<f32>>, String> {
        let left = self.calls_until_outage.load(Ordering::Relaxed);
        if left == 0 {
            return Err("provider down".to_string());
        }
        self.calls_until_outage.store(left - 1, Ordering::Relaxed);
        self.inputs_sold.fetch_add(texts.len(), Ordering::Relaxed);
        let width = self.width.load(Ordering::Relaxed);
        Ok(texts.iter().map(|_| vec![1.0; width]).collect())
    }
}

/// A provider whose `embed` call blocks for 150ms while tracking how
/// many calls are in flight at once (and the peak concurrency
/// observed) — long enough that concurrent calls MUST overlap unless
/// something serializes or gates them. Shared by the refresh
/// concurrency tests below.
pub(crate) struct SlowEmbeddings {
    pub(crate) in_flight: Arc<AtomicUsize>,
    pub(crate) peak: Arc<AtomicUsize>,
}

impl EmbeddingProvider for SlowEmbeddings {
    fn model(&self) -> &str {
        "slow"
    }

    fn embed(
        &self,
        texts: &[&str],
        _purpose: EmbedPurpose,
        _deadline: Deadline,
    ) -> Result<Vec<Vec<f32>>, String> {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(150));
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        Ok(texts.iter().map(|_| vec![1.0, 0.0]).collect())
    }
}

/// A fixed context id for `name` — for tests that must declare an
/// id-keyed setting (`TAGURU_CONTEXT_QUOTAS`) at boot, before the
/// context exists, and then create the context under that id with
/// `create_if_absent`.
pub(crate) fn test_id(name: &str) -> String {
    crate::registry::derived_context_id(name)
}

/// The locking contract's observable half: runs `call` on another
/// thread while THIS thread holds `entry`'s write lock (a cold load or
/// compaction stand-in), then reports whether the registry lock was
/// still free for a writer while `call` was parked on that entry lock
/// — it is not if `call` took the entry lock under a registry guard.
/// Hands back `call`'s result once the entry lock is released.
pub(crate) fn registry_free_while_entry_locked<T: Send + 'static>(
    state: &AppState,
    entry: &Entry,
    call: impl FnOnce(&AppState) -> T + Send + 'static,
) -> (bool, T) {
    let held = entry.inner.write();
    let worker = {
        let state = state.clone();
        std::thread::spawn(move || call(&state))
    };
    // Long enough for the worker to reach — and park on — the entry
    // lock; a writer that still gets the registry after that proves
    // the worker holds no registry guard while it waits.
    std::thread::sleep(std::time::Duration::from_millis(100));
    let free = state
        .0
        .registry
        .try_write_for(std::time::Duration::from_millis(500))
        .is_some();
    drop(held);
    (
        free,
        worker
            .join()
            .expect("the call completes once the entry lock is released"),
    )
}
