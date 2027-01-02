use super::*;
use crate::registry::test_support::capture_logs;
use crate::wal::{self, WalOp};
use object_store::memory::InMemory;

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("taguru-ship-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn state_for(dir: &FsPath) -> AppState {
    AppState::boot(dir.to_path_buf(), 64 * 1024 * 1024, None).unwrap()
}

fn associate(subject: &str) -> WalOp {
    WalOp::Associate(crate::registry::AssocOp {
        subject: subject.to_string(),
        label: "好き".to_string(),
        object: "りんご".to_string(),
        weight: 1.0,
        source: None,
        paragraph: None,
    })
}

async fn claimed(
    store: &Arc<InMemory>,
    dir: &FsPath,
    state: &AppState,
    progress: &Arc<ShipProgress>,
) -> Shipper {
    claimed_dyn(
        Arc::clone(store) as Arc<dyn ObjectStore>,
        dir,
        state,
        progress,
    )
    .await
}

async fn claimed_dyn(
    store: Arc<dyn ObjectStore>,
    dir: &FsPath,
    state: &AppState,
    progress: &Arc<ShipProgress>,
) -> Shipper {
    Shipper::claim(
        store,
        StorePath::default(),
        "mem://test".to_string(),
        dir.to_path_buf(),
        Arc::clone(progress),
        state.clone(),
        None,
        true,
    )
    .await
    .unwrap()
}

async fn read_object(store: &Arc<InMemory>, key: &str) -> Vec<u8> {
    fetch(
        store.as_ref() as &dyn ObjectStore,
        &StorePath::parse(key).unwrap(),
    )
    .await
    .unwrap()
}

async fn shipped_key(store: &Arc<InMemory>, name: &str) -> String {
    let manifest = read_object(store, "gen-00000000000000000001/complete").await;
    let manifest: Manifest = serde_json::from_slice(&manifest).unwrap();
    manifest.files[name]
        .key(&gen_root(&StorePath::default(), 1), name)
        .to_string()
}

async fn object_names(store: &Arc<InMemory>) -> Vec<String> {
    let mut names = Vec::new();
    let mut listing = (store.as_ref() as &dyn ObjectStore).list(None);
    while let Some(meta) = listing.next().await {
        names.push(meta.unwrap().location.to_string());
    }
    names.sort();
    names
}

/// A store that delegates every call to `inner` except three dials
/// this test module turns: `fail_puts` and `fail_deletes` each
/// count down by one on a matching call, answering a transient I/O
/// error while `> 0` and falling through to the real store once
/// they hit zero — "the bucket flaked N times, then came back",
/// the shape a retry-on-next-cycle fix needs proof against.
/// `fail_puts_permanently` answers `PermissionDenied` instead — a
/// deployment-shaped failure `store_error` must classify as
/// `ShipError::Permanent`, never `Io` — and never counts down (a
/// revoked credential does not spontaneously heal).
#[derive(Debug)]
struct FlakyStore {
    inner: Arc<dyn ObjectStore>,
    fail_puts: Arc<Mutex<usize>>,
    fail_deletes: Arc<Mutex<usize>>,
    fail_puts_permanently: Arc<Mutex<bool>>,
    writes_left: Arc<Mutex<usize>>,
    puts_land_but_fail: Arc<Mutex<usize>>,
    puts_sent_twice: Arc<Mutex<usize>>,
    undeletable: Option<&'static str>,
    refused: Refusals,
    unreadable: Refusals,
    next_get_fails: Arc<Mutex<Option<object_store::Error>>>,
    listings_fail: Arc<Mutex<bool>>,
    listings_hang: Arc<Mutex<bool>>,
    manifest_reads_take: Duration,
}

#[derive(Debug, Default, Clone)]
struct Refusals {
    parts: Arc<Mutex<Vec<&'static str>>>,
    answered: Arc<Mutex<usize>>,
}

impl Refusals {
    fn set(&self, parts: &[&'static str]) {
        *self.parts.lock() = parts.to_vec();
        *self.answered.lock() = 0;
    }

    fn check(&self, location: &StorePath) -> object_store::Result<()> {
        let parts = self.parts.lock();
        if parts.iter().any(|part| location.as_ref().contains(part)) {
            *self.answered.lock() += 1;
            return Err(injected("refused"));
        }
        Ok(())
    }
}

impl FlakyStore {
    fn over(inner: &Arc<InMemory>) -> Self {
        Self {
            inner: Arc::clone(inner) as Arc<dyn ObjectStore>,
            fail_puts: Arc::default(),
            fail_deletes: Arc::default(),
            fail_puts_permanently: Arc::default(),
            writes_left: Arc::new(Mutex::new(usize::MAX)),
            puts_land_but_fail: Arc::default(),
            puts_sent_twice: Arc::default(),
            undeletable: None,
            refused: Refusals::default(),
            unreadable: Refusals::default(),
            next_get_fails: Arc::default(),
            listings_fail: Arc::default(),
            listings_hang: Arc::default(),
            manifest_reads_take: Duration::ZERO,
        }
    }
}

fn spend(writes_left: &Mutex<usize>, operation: &'static str) -> object_store::Result<()> {
    let mut left = writes_left.lock();
    *left = left.checked_sub(1).ok_or_else(|| injected(operation))?;
    Ok(())
}

impl std::fmt::Display for FlakyStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FlakyStore({})", self.inner)
    }
}

fn injected(operation: &'static str) -> object_store::Error {
    object_store::Error::Generic {
        store: "flaky",
        source: format!("injected transient {operation} failure").into(),
    }
}

fn spend_failure(
    failures_left: &Mutex<usize>,
    operation: &'static str,
) -> object_store::Result<()> {
    let mut left = failures_left.lock();
    match left.checked_sub(1) {
        Some(rest) => {
            *left = rest;
            Err(injected(operation))
        }
        None => Ok(()),
    }
}

#[async_trait::async_trait]
impl ObjectStore for FlakyStore {
    async fn put_opts(
        &self,
        location: &StorePath,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        if *self.fail_puts_permanently.lock() {
            return Err(object_store::Error::PermissionDenied {
                path: location.to_string(),
                source: "injected revoked credential".into(),
            });
        }
        self.refused.check(location)?;
        spend_failure(&self.fail_puts, "put")?;
        spend(&self.writes_left, "put")?;
        if spend_failure(&self.puts_sent_twice, "put").is_err() {
            self.inner
                .put_opts(location, payload.clone(), opts.clone())
                .await?;
        }
        let landed = self.inner.put_opts(location, payload, opts).await?;
        spend_failure(&self.puts_land_but_fail, "put")?;
        Ok(landed)
    }

    async fn put_multipart_opts(
        &self,
        location: &StorePath,
        opts: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &StorePath,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        if let Some(error) = self.next_get_fails.lock().take() {
            return Err(error);
        }
        self.unreadable.check(location)?;
        if location.filename() == Some(COMPLETE_MARKER) && !options.head {
            tokio::time::sleep(self.manifest_reads_take).await;
        }
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: futures_util::stream::BoxStream<'static, object_store::Result<StorePath>>,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<StorePath>> {
        let inner = Arc::clone(&self.inner);
        let fail_deletes = Arc::clone(&self.fail_deletes);
        let writes_left = Arc::clone(&self.writes_left);
        let undeletable = self.undeletable;
        locations
            .then(move |location| {
                let inner = Arc::clone(&inner);
                let fail_deletes = Arc::clone(&fail_deletes);
                let writes_left = Arc::clone(&writes_left);
                async move {
                    let location = location?;
                    spend_failure(&fail_deletes, "delete")?;
                    if undeletable.is_some_and(|part| location.as_ref().contains(part)) {
                        return Err(injected("delete"));
                    }
                    spend(&writes_left, "delete")?;
                    inner.delete(&location).await?;
                    Ok(location)
                }
            })
            .boxed()
    }

    fn list(
        &self,
        prefix: Option<&StorePath>,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
    {
        if *self.listings_hang.lock() {
            return futures_util::stream::pending().boxed();
        }
        if *self.listings_fail.lock() {
            return futures_util::stream::iter([Err(injected("list"))]).boxed();
        }
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&StorePath>,
    ) -> object_store::Result<object_store::ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &StorePath,
        to: &StorePath,
        options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

type DirContents = BTreeMap<String, Vec<u8>>;

fn contents(dir: &FsPath) -> DirContents {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| classify(name) != EntryKind::Skip)
        .map(|name| {
            let bytes = std::fs::read(dir.join(&name)).unwrap();
            (name, bytes)
        })
        .collect()
}

async fn restored_contents(store: &dyn ObjectStore, tag: &str) -> DirContents {
    let out = scratch_dir(tag);
    restore_into(store, &StorePath::default(), &out)
        .await
        .unwrap_or_else(|error| panic!("{tag}: the newest generation must restore: {error}"));
    let restored = contents(&out);
    let _ = std::fs::remove_dir_all(&out);
    restored
}

struct RationedWriter {
    dir: PathBuf,
    bucket: Arc<InMemory>,
    writes_left: Arc<Mutex<usize>>,
    refused: Refusals,
    unreadable: Refusals,
    next_get_fails: Arc<Mutex<Option<object_store::Error>>>,
    listings_fail: Arc<Mutex<bool>>,
    state: AppState,
    progress: Arc<ShipProgress>,
    shipper_store: Arc<dyn ObjectStore>,
    shipper: Shipper,
}

impl RationedWriter {
    async fn with_two_shipped_contexts(tag: &str) -> Self {
        let dir = scratch_dir(tag);
        let state = state_for(&dir);
        for stem in ["ctx_a", "ctx_b"] {
            std::fs::write(dir.join(format!("{stem}.ctx")), b"image-v1").unwrap();
            let log = dir.join(format!("{stem}.wal.jsonl"));
            wal::append_batch(&log, 1, &[associate("first")]).unwrap();
        }
        let bucket = Arc::new(InMemory::new());
        let writes_left = Arc::new(Mutex::new(usize::MAX));
        let refused = Refusals::default();
        let unreadable = Refusals::default();
        let next_get_fails = Arc::default();
        let listings_fail = Arc::default();
        let store: Arc<dyn ObjectStore> = Arc::new(FlakyStore {
            writes_left: Arc::clone(&writes_left),
            refused: refused.clone(),
            unreadable: unreadable.clone(),
            next_get_fails: Arc::clone(&next_get_fails),
            listings_fail: Arc::clone(&listings_fail),
            ..FlakyStore::over(&bucket)
        });
        let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
        let mut shipper = claimed_dyn(Arc::clone(&store), &dir, &state, &progress).await;
        shipper.cycle().await.unwrap();
        Self {
            dir,
            bucket,
            writes_left,
            refused,
            unreadable,
            next_get_fails,
            listings_fail,
            state,
            progress,
            shipper_store: store,
            shipper,
        }
    }

    async fn cycle_with(&mut self, writes: usize) -> Result<bool, ShipError> {
        *self.writes_left.lock() = writes;
        self.shipper.cycle().await
    }

    async fn restored(&self) -> DirContents {
        let tag = self.dir.file_name().unwrap().to_str().unwrap();
        restored_contents(&self.bucket, &format!("{tag}-out")).await
    }

    fn metrics(&self) -> String {
        let gauges = self.state.gauge_snapshot();
        self.state.metrics().render_prometheus(&gauges)
    }

    fn metric(&self, series: &str) -> u64 {
        let metrics = self.metrics();
        let value = metrics
            .lines()
            .find_map(|line| line.strip_prefix(series)?.strip_prefix(' '))
            .unwrap_or_else(|| panic!("{series} is missing from {metrics}"));
        value.parse().unwrap()
    }

    fn append_to_a(&self, seq: u64) {
        let log = self.dir.join("ctx_a.wal.jsonl");
        wal::append_batch(&log, seq, &[associate("late")]).unwrap();
    }

    fn forget_lag(&self) {
        for stem in ["ctx_a", "ctx_b"] {
            let metrics = self.state.metrics();
            metrics.forget_replication_lane(stem, "graph");
        }
    }

    fn spawned(&self, claimed: Option<WonClaim>) -> handle::ShipperHandle {
        self.forget_lag();
        spawn(
            Arc::clone(&self.shipper_store),
            StorePath::default(),
            ReplicateConfig {
                url: "mem://test".to_string(),
                interval: Duration::from_millis(5),
            },
            self.dir.clone(),
            Arc::clone(&self.progress),
            self.state.clone(),
            None,
            false,
            claimed,
        )
    }

    async fn shows(&self, row: &str) {
        let row = format!("{row}\n");
        let shown = tokio::time::timeout(Duration::from_secs(20), async {
            while !self.metrics().contains(&row) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let shown = shown.await;
        shown.unwrap_or_else(|_| panic!("{row} never showed: {}", self.metrics()));
    }

    async fn shows_lag(&self, stem: &str, records: u64) {
        self.shows(&format!("{} {records}", graph_lag(stem))).await;
    }

    async fn stops(&self, shipping: handle::ShipperHandle) {
        tokio::time::timeout(Duration::from_secs(20), shipping.shutdown())
            .await
            .expect("the shipper shuts down");
    }

    fn flush_a_and_delete_b(&self) {
        self.flush_a();
        self.delete_b();
    }

    fn flush_a(&self) {
        std::fs::write(self.dir.join("ctx_a.ctx"), b"image-v2").unwrap();
        let log = self.dir.join("ctx_a.wal.jsonl");
        wal::reset(&log).unwrap();
        wal::append_batch(&log, 2, &[associate("second")]).unwrap();
    }

    fn delete_b(&self) {
        std::fs::remove_file(self.dir.join("ctx_b.ctx")).unwrap();
        std::fs::remove_file(self.dir.join("ctx_b.wal.jsonl")).unwrap();
    }
}

impl Drop for RationedWriter {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn a_writer_lost_after_any_write_of_a_cycle_leaves_a_restorable_generation() {
    let mut old_state_restored = 0;
    let mut new_state_restored = 0;
    for writes in 0.. {
        let mut writer = RationedWriter::with_two_shipped_contexts("lost-writer").await;
        let before = contents(&writer.dir);
        writer.flush_a_and_delete_b();
        let after = contents(&writer.dir);
        let _ = writer.cycle_with(writes).await;
        let finished = *writer.writes_left.lock() > 0;

        let restored = restored_contents(&writer.bucket, "lost-writer-out").await;
        if restored == before {
            assert_eq!(new_state_restored, 0, "after {writes} writes");
            old_state_restored += 1;
        } else {
            assert_eq!(restored, after, "after {writes} writes");
            new_state_restored += 1;
        }
        if finished {
            break;
        }
    }
    assert!(old_state_restored > 1, "{old_state_restored}");
    assert!(new_state_restored > 1, "{new_state_restored}");
}

#[tokio::test]
async fn a_finished_cycle_leaves_only_the_objects_its_manifest_names() {
    let mut writer = RationedWriter::with_two_shipped_contexts("no-leftovers").await;
    writer.flush_a_and_delete_b();
    writer.cycle_with(usize::MAX).await.unwrap();
    let published: Vec<_> = object_names(&writer.bucket)
        .await
        .into_iter()
        .filter(|name| name.contains("/files/") || name.contains("ctx_b"))
        .collect();
    assert_eq!(published, [shipped_key(&writer.bucket, "ctx_a.ctx").await]);
}

#[tokio::test]
async fn a_context_recreated_before_its_deletion_reached_the_manifest_spares_the_old_log() {
    let mut writer = RationedWriter::with_two_shipped_contexts("recreated").await;
    let before = contents(&writer.dir);
    writer.delete_b();
    writer.cycle_with(0).await.unwrap_err();

    let log = writer.dir.join("ctx_b.wal.jsonl");
    wal::append_batch(&log, 1, &[associate("reborn")]).unwrap();
    writer.cycle_with(1).await.unwrap_err();
    assert_eq!(
        restored_contents(&writer.bucket, "recreated-old-out").await,
        before
    );

    writer.cycle_with(usize::MAX).await.unwrap();
    assert_eq!(
        restored_contents(&writer.bucket, "recreated-new-out").await,
        contents(&writer.dir)
    );
    let segments = object_names(&writer.bucket)
        .await
        .into_iter()
        .filter(|name| name.contains("ctx_b"))
        .count();
    assert_eq!(segments, 1, "the deleted context's segment must go");
}

#[tokio::test]
async fn a_file_returning_to_its_shipped_content_keeps_its_object() {
    let mut writer = RationedWriter::with_two_shipped_contexts("returning").await;
    let image = writer.dir.join("ctx_a.ctx");
    std::fs::write(&image, b"image-v2-longer").unwrap();
    writer.cycle_with(1).await.unwrap_err();
    std::fs::write(&image, b"image-v1").unwrap();
    writer.cycle_with(usize::MAX).await.unwrap();
    assert_eq!(
        restored_contents(&writer.bucket, "returning-out").await,
        contents(&writer.dir)
    );
    let objects: Vec<_> = object_names(&writer.bucket)
        .await
        .into_iter()
        .filter(|name| name.contains("/files/ctx_a.ctx"))
        .collect();
    assert_eq!(objects, [shipped_key(&writer.bucket, "ctx_a.ctx").await]);
}

async fn shipper_of(dir: &FsPath, store: FlakyStore) -> Shipper {
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    claimed_dyn(Arc::new(store), dir, &state_for(dir), &progress).await
}

async fn count_objects(bucket: &Arc<InMemory>, part: &str) -> usize {
    let names = object_names(bucket).await;
    names.iter().filter(|name| name.contains(part)).count()
}

#[tokio::test]
async fn a_bucket_that_refuses_deletes_receives_every_change_and_is_asked_once_a_minute() {
    let dir = scratch_dir("no-deletes");
    let bucket = Arc::new(InMemory::new());
    let fail_deletes = Arc::new(Mutex::new(usize::MAX));
    let store = FlakyStore {
        fail_deletes: Arc::clone(&fail_deletes),
        ..FlakyStore::over(&bucket)
    };
    let mut shipper = shipper_of(&dir, store).await;
    for image in [b"image-v1", b"image-v2", b"image-v3"] {
        std::fs::write(dir.join("ctx_a.ctx"), image).unwrap();
        shipper.cycle().await.unwrap();
        assert!(!shipper.cycle().await.unwrap());
        assert_eq!(
            restored_contents(&bucket, "no-deletes-out").await,
            contents(&dir)
        );
    }
    assert_eq!(usize::MAX - *fail_deletes.lock(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_rejected_upload_leaves_nothing_to_delete() {
    let dir = scratch_dir("rejected");
    let bucket = Arc::new(InMemory::new());
    let revoked = Arc::new(Mutex::new(false));
    let fail_deletes = Arc::new(Mutex::new(usize::MAX));
    let store = FlakyStore {
        fail_puts_permanently: Arc::clone(&revoked),
        fail_deletes: Arc::clone(&fail_deletes),
        ..FlakyStore::over(&bucket)
    };
    let mut shipper = shipper_of(&dir, store).await;
    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    shipper.last_heartbeat = Some(Instant::now());
    *revoked.lock() = true;
    let error = shipper.cycle().await.unwrap_err();
    assert!(error.to_string().contains("ctx_a.ctx"), "{error}");
    assert_eq!(*fail_deletes.lock(), usize::MAX);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_deleted_context_takes_every_series_of_its_log_along() {
    let mut writer = RationedWriter::with_two_shipped_contexts("every-series").await;
    let log = writer.dir.join("ctx_b.wal.jsonl");
    for seq in 2..4 {
        wal::reset(&log).unwrap();
        wal::append_batch(&log, seq, &[associate("next")]).unwrap();
        writer.cycle_with(usize::MAX).await.unwrap();
    }
    assert_eq!(count_objects(&writer.bucket, "/wal/ctx_b").await, 3);
    writer.delete_b();
    writer.cycle_with(usize::MAX).await.unwrap();
    assert_eq!(count_objects(&writer.bucket, "ctx_b").await, 0);
}

#[tokio::test]
async fn an_undeletable_object_does_not_keep_the_others() {
    let dir = scratch_dir("undeletable");
    let bucket = Arc::new(InMemory::new());
    let store = FlakyStore {
        undeletable: Some("ctx_a"),
        ..FlakyStore::over(&bucket)
    };
    let mut shipper = shipper_of(&dir, store).await;
    let names = ["ctx_a.ctx", "ctx_b.ctx", "ctx_c.ctx"];
    for name in names {
        std::fs::write(dir.join(name), b"image-v1").unwrap();
    }
    shipper.cycle().await.unwrap();
    for name in names {
        std::fs::remove_file(dir.join(name)).unwrap();
    }
    for _ in 0..2 {
        shipper.last_failed_delete = None;
        shipper.cycle().await.unwrap();
    }
    assert_eq!(count_objects(&bucket, "ctx_a").await, 1);
    assert_eq!(count_objects(&bucket, "ctx_b").await, 0);
    assert_eq!(count_objects(&bucket, "ctx_c").await, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_corrupt_log_stops_neither_the_other_contexts_nor_the_cleanup() {
    let mut writer = RationedWriter::with_two_shipped_contexts("corrupt-log").await;
    let mut expected = contents(&writer.dir);
    append_corrupt_line(&writer.dir.join("ctx_b.wal.jsonl"));
    for version in 0..4 {
        let image = format!("image-of-round-{version}").into_bytes();
        std::fs::write(writer.dir.join("ctx_a.ctx"), &image).unwrap();
        let error = writer.cycle_with(usize::MAX).await.unwrap_err();
        assert!(error.to_string().contains("ctx_b.wal.jsonl"), "{error}");
        expected.insert("ctx_a.ctx".to_string(), image);
        assert_eq!(writer.restored().await, expected);
    }
    assert_eq!(count_objects(&writer.bucket, "/files/ctx_a.ctx/").await, 1);
}

fn graph_lag(stem: &str) -> String {
    let labels = format!("context=\"{stem}\",context_id=\"{stem}\",lane=\"graph\"");
    format!("taguru_replication_lag_records{{{labels}}}")
}

fn append_corrupt_line(log: &FsPath) {
    let mut bytes = std::fs::read(log).unwrap_or_default();
    bytes.extend_from_slice(b"corrupt\n{\"seq\":9}\n");
    std::fs::write(log, bytes).unwrap();
}

fn replace_with_directory(path: &FsPath) {
    std::fs::remove_file(path).unwrap();
    std::fs::create_dir(path).unwrap();
}

#[tokio::test]
async fn a_retraction_whose_graph_half_cannot_ship_keeps_the_passage_half_back() {
    let mut writer = RationedWriter::with_two_shipped_contexts("half-retraction").await;
    let graph = writer.dir.join("ctx_a.wal.jsonl");
    let passages = writer.dir.join(PASSAGE_LOG);
    wal::append_batch(&passages, 1, &[associate("passage")]).unwrap();
    writer.cycle_with(usize::MAX).await.unwrap();
    let before = contents(&writer.dir);

    writer.refused.set(&["/wal/ctx_a.wal"]);
    wal::append_batch(&graph, 2, &[associate("retraction")]).unwrap();
    wal::append_batch(&passages, 2, &[associate("retraction")]).unwrap();
    for _ in 0..3 {
        writer.cycle_with(usize::MAX).await.unwrap_err();
        assert_eq!(writer.restored().await, before);
    }
}

#[tokio::test]
async fn an_image_refused_once_never_leaves_its_log_out_of_the_first_manifest() {
    let dir = scratch_dir("refused-once");
    let bucket = Arc::new(InMemory::new());
    let store = FlakyStore::over(&bucket);
    let refused = store.refused.clone();
    let mut shipper = shipper_of(&dir, store).await;
    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    wal::append_batch(&dir.join("ctx_a.wal.jsonl"), 1, &[associate("only here")]).unwrap();
    refused.set(&["ctx_a.ctx"]);
    shipper.cycle().await.unwrap_err();
    refused.set(&[]);
    shipper.cycle().await.unwrap();
    let restored = restored_contents(&bucket, "refused-once-out").await;
    assert_eq!(restored, contents(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_first_manifest_with_a_lost_answer_does_not_freeze_the_next_ones() {
    let dir = scratch_dir("lost-first-manifest");
    let bucket = Arc::new(InMemory::new());
    let store = FlakyStore::over(&bucket);
    let puts_land_but_fail = Arc::clone(&store.puts_land_but_fail);
    let mut shipper = shipper_of(&dir, store).await;
    shipper.last_heartbeat = Some(Instant::now());
    *puts_land_but_fail.lock() = 1;
    shipper.cycle().await.unwrap_err();
    assert_eq!(count_objects(&bucket, "/complete").await, 1);

    std::fs::write(dir.join("ctx_b.ctx"), b"image-v1").unwrap();
    let expected = contents(&dir);
    append_corrupt_line(&dir.join("ctx_a.wal.jsonl"));
    shipper.cycle().await.unwrap_err();
    let restored = restored_contents(&bucket, "lost-first-manifest-out").await;
    assert_eq!(restored, expected);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_refused_heartbeat_does_not_keep_other_refused_files_from_their_retry() {
    let dir = scratch_dir("refused-heartbeat");
    let bucket = Arc::new(InMemory::new());
    let store = FlakyStore::over(&bucket);
    let refused = store.refused.clone();
    let mut shipper = shipper_of(&dir, store).await;
    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    refused.set(&["/heartbeat", "ctx_a.ctx"]);
    for _ in 0..2 {
        shipper.cycle().await.unwrap_err();
    }
    refused.set(&["/heartbeat"]);
    for _ in 0..2 {
        shipper.cycle().await.unwrap_err();
    }
    let restored = restored_contents(&bucket, "refused-heartbeat-out").await;
    assert_eq!(restored, contents(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_schema_that_never_shipped_keeps_the_first_manifest_back() {
    let dir = scratch_dir("first-schema");
    let bucket = Arc::new(InMemory::new());
    let mut shipper = shipper_of(&dir, FlakyStore::over(&bucket)).await;
    std::fs::write(dir.join(IMAGE), b"image-v1").unwrap();
    std::fs::write(dir.join(SIDECAR), sidecar_recording(None)).unwrap();
    append_corrupt_line(&dir.join("ctx_b.wal.jsonl"));
    shipper.cycle().await.unwrap_err();

    std::fs::remove_file(dir.join("ctx_b.wal.jsonl")).unwrap();
    std::fs::write(dir.join(SIDECAR), sidecar_recording(Some(b"schema-v1"))).unwrap();
    std::fs::write(dir.join(SCHEMA), b"schema-v1").unwrap();
    let scan = shipper.scan().unwrap();
    replace_with_directory(&dir.join(SCHEMA));
    shipper.ship_scan(scan).await.unwrap_err();
    assert_eq!(count_objects(&bucket, "/complete").await, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_log_that_cannot_ship_shows_as_an_error_and_as_lag() {
    let mut writer = RationedWriter::with_two_shipped_contexts("stuck-metrics").await;
    let errors_before = writer.metric("taguru_replication_errors_total");
    append_corrupt_line(&writer.dir.join("ctx_b.wal.jsonl"));
    append_corrupt_line(&writer.dir.join("ctx_c.wal.jsonl"));
    std::fs::write(writer.dir.join("ctx_a.ctx"), b"image-v2").unwrap();
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert_eq!(
        writer.metric("taguru_replication_errors_total"),
        errors_before + 2
    );
    assert_eq!(writer.metric(&graph_lag("ctx_b")), 8);
    assert_eq!(writer.metric(&graph_lag("ctx_c")), 9);

    std::fs::remove_file(writer.dir.join("ctx_c.wal.jsonl")).unwrap();
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert!(!writer.metrics().contains("ctx_c"));
}

#[tokio::test]
async fn a_log_is_released_once_its_records_are_uploaded_before_a_manifest_names_them() {
    let mut writer = RationedWriter::with_two_shipped_contexts("released-unnamed").await;
    let log = writer.dir.join("ctx_a.wal.jsonl");
    let is_released = |writer: &RationedWriter| {
        let progress = &writer.progress;
        progress.allows_reset(&log, Incarnation::default(), 2, 0)
    };
    writer.append_to_a(2);
    assert!(!is_released(&writer));
    let named_before = writer.restored().await;

    writer.refused.set(&["/complete"]);
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert_eq!(writer.restored().await, named_before);
    assert!(is_released(&writer));
}

#[tokio::test]
async fn a_log_shipped_behind_an_unreadable_file_still_shows_as_lag() {
    let mut writer = RationedWriter::with_two_shipped_contexts("held-lag").await;
    let log = writer.dir.join("ctx_a.wal.jsonl");
    wal::append_batch(&log, 2, &[associate("second")]).unwrap();
    let sources = writer.dir.join("ctx_a.sources.json");
    std::fs::write(&sources, b"{}").unwrap();
    let scan = writer.shipper.scan().unwrap();
    replace_with_directory(&sources);
    writer.shipper.ship_scan(scan).await.unwrap_err();
    assert_eq!(writer.metric(&graph_lag("ctx_a")), 1);
    assert!(
        !writer
            .progress
            .allows_reset(&log, Incarnation::default(), 2, 0)
    );

    wal::reset(&log).unwrap();
    for _ in 0..2 {
        let mut scan = writer.shipper.scan().unwrap();
        scan.changed.push("ctx_a.sources.json".to_string());
        writer.shipper.ship_scan(scan).await.unwrap_err();
        assert_eq!(writer.metric(&graph_lag("ctx_a")), 1);
    }

    std::fs::remove_dir(&sources).unwrap();
    writer.cycle_with(usize::MAX).await.unwrap();
    assert_eq!(writer.metric(&graph_lag("ctx_a")), 0);

    wal::append_batch(&log, 3, &[associate("third")]).unwrap();
    writer.cycle_with(usize::MAX).await.unwrap();
    assert!(
        writer
            .progress
            .allows_reset(&log, Incarnation::default(), 3, 0)
    );
}

fn graph_lag_seconds(stem: &str) -> String {
    graph_lag(stem).replace("_records", "_seconds")
}

#[tokio::test]
async fn the_lag_counts_every_unshipped_record_until_the_fence_check_is_answered_again() {
    let mut writer = RationedWriter::with_two_shipped_contexts("fence-check-lag").await;
    let log = writer.dir.join("ctx_a.wal.jsonl");
    let new_log = writer.dir.join("ctx_c.wal.jsonl");
    wal::reset(&log).unwrap();
    writer.shipper.cycle().await.unwrap();
    *writer.listings_fail.lock() = true;
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.metric(&graph_lag("ctx_a")), 0);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    wal::append_batch(&log, 2, &[associate("second"), associate("third")]).unwrap();
    wal::append_batch(&new_log, 1, &[associate("first")]).unwrap();
    writer.shipper.cycle().await.unwrap_err();
    for (stem, behind) in [("ctx_a", 2), ("ctx_b", 0), ("ctx_c", 1)] {
        assert_eq!(writer.metric(&graph_lag(stem)), behind, "{stem}");
        assert_eq!(writer.metric(&graph_lag_seconds(stem)), 0, "{stem}");
    }

    tokio::time::sleep(Duration::from_millis(1100)).await;
    wal::reset(&log).unwrap();
    std::fs::remove_file(&new_log).unwrap();
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.metric(&graph_lag("ctx_a")), 2);
    assert!(writer.metric(&graph_lag_seconds("ctx_a")) >= 1);
    assert_eq!(writer.metric(&graph_lag_seconds("ctx_b")), 0);
    assert!(!writer.metrics().contains("ctx_c"));

    wal::append_batch(&log, 4, &[associate("fourth")]).unwrap();
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.metric(&graph_lag("ctx_a")), 3);

    *writer.listings_fail.lock() = false;
    writer.shipper.cycle().await.unwrap();
    assert_eq!(writer.metric(&graph_lag("ctx_a")), 0);
    assert_eq!(writer.metric(&graph_lag_seconds("ctx_a")), 0);

    *writer.listings_fail.lock() = true;
    wal::append_batch(&log, 5, &[associate("fifth")]).unwrap();
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.metric(&graph_lag("ctx_a")), 1);
    assert_eq!(writer.metric(&graph_lag_seconds("ctx_a")), 0);
}

#[tokio::test]
async fn the_lag_grows_while_the_fence_check_waits_for_an_answer() {
    let dir = scratch_dir("hanging-fence-check");
    let log = dir.join("ctx_a.wal.jsonl");
    wal::append_batch(&log, 1, &[associate("first")]).unwrap();
    let store = FlakyStore::over(&Arc::new(InMemory::new()));
    let listings_hang = Arc::clone(&store.listings_hang);
    let mut shipper = shipper_of(&dir, store).await;
    shipper.cycle().await.unwrap();
    let state = shipper.state.clone();
    let lag_reaches = async |records: u64| {
        let row = format!("{} {records}\n", graph_lag("ctx_a"));
        let shows = || {
            let metrics = state.metrics().render_prometheus(&state.gauge_snapshot());
            metrics.contains(&row)
        };
        while !shows() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };

    *listings_hang.lock() = true;
    let writes = async {
        for seq in 2..4 {
            wal::append_batch(&log, seq, &[associate("late")]).unwrap();
            lag_reaches(seq - 1).await;
        }
    };
    tokio::select! {
        cycle = shipper.cycle() => panic!("the check was not answered: {cycle:?}"),
        () = writes => {}
        () = tokio::time::sleep(Duration::from_secs(20)) => panic!("the lag never showed"),
    }

    *listings_hang.lock() = false;
    shipper.cycle().await.unwrap();
    lag_reaches(0).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_context_created_again_during_an_outage_starts_its_lag_over() {
    let mut writer = RationedWriter::with_two_shipped_contexts("recreated-lag").await;
    let log = writer.dir.join("ctx_a.wal.jsonl");
    let old_log = writer.dir.join("old-log");
    let late = ["second", "third", "fourth"].map(associate);
    wal::append_batch(&log, 2, &late).unwrap();
    *writer.listings_fail.lock() = true;
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.metric(&graph_lag("ctx_a")), 3);

    std::fs::rename(&log, &old_log).unwrap();
    std::fs::write(&log, b"").unwrap();
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.metric(&graph_lag("ctx_a")), 0);
    wal::append_batch(&log, 1, &[associate("other"), associate("again")]).unwrap();
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.metric(&graph_lag("ctx_a")), 2);
}

#[tokio::test]
async fn a_context_deleted_before_it_ever_shipped_takes_its_lag_along() {
    let dir = scratch_dir("only-new-deleted");
    let store = FlakyStore::over(&Arc::new(InMemory::new()));
    let listings_fail = Arc::clone(&store.listings_fail);
    let mut shipper = shipper_of(&dir, store).await;
    shipper.cycle().await.unwrap();
    let lag_is_shown = |shipper: &Shipper| {
        let gauges = shipper.state.gauge_snapshot();
        let metrics = shipper.state.metrics().render_prometheus(&gauges);
        metrics.contains(&format!("{} 1\n", graph_lag("ctx_c")))
    };

    let log = dir.join("ctx_c.wal.jsonl");
    wal::append_batch(&log, 1, &[associate("first")]).unwrap();
    *listings_fail.lock() = true;
    shipper.cycle().await.unwrap_err();
    assert!(lag_is_shown(&shipper));

    *listings_fail.lock() = false;
    std::fs::remove_file(&log).unwrap();
    assert!(!shipper.cycle().await.unwrap());
    assert!(!lag_is_shown(&shipper));
    let _ = std::fs::remove_dir_all(&dir);
}

fn associate_someone(state: &AppState, id: &str) {
    let WalOp::Associate(op) = associate("someone") else {
        unreachable!()
    };
    let deadline = taguru::deadline::Deadline::unbounded();
    let written = state.add_associations(id, vec![op], deadline);
    assert!(matches!(written, Ok(Ok(1))));
}

pub(super) fn lag_of_sake(state: &AppState, id: &str, lane: &str) -> [u64; 2] {
    let metrics = state.metrics().render_prometheus(&state.gauge_snapshot());
    ["records", "seconds"].map(|unit| {
        let row = format!(
            "taguru_replication_lag_{unit}{{context=\"sake\",context_id=\"{id}\",lane=\"{lane}\"}} "
        );
        let value = metrics.lines().find_map(|line| line.strip_prefix(&row));
        let value = value.unwrap_or_else(|| panic!("{row} is missing"));
        value.parse().unwrap()
    })
}

struct LiveWriter {
    dir: PathBuf,
    state: AppState,
    id: String,
    store: Arc<dyn ObjectStore>,
    shipper: Shipper,
    listings_fail: Arc<Mutex<bool>>,
    refused: Refusals,
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl LiveWriter {
    async fn with_one_shipped_record(tag: &str, pause_on: &str) -> Self {
        let dir = scratch_dir(tag);
        let state = state_for(&dir);
        let id = state.create("sake", Default::default()).unwrap();
        let store = FlakyStore::over(&Arc::new(InMemory::new()));
        let listings_fail = Arc::clone(&store.listings_fail);
        let refused = store.refused.clone();
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let store: Arc<dyn ObjectStore> = Arc::new(PausingStore {
            inner: Arc::new(store),
            pause_on: StorePath::parse(pause_on).unwrap(),
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        });
        let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
        let shipper = claimed_dyn(Arc::clone(&store), &dir, &state, &progress).await;
        let mut writer = Self {
            dir,
            state,
            id,
            store,
            shipper,
            listings_fail,
            refused,
            started,
            release,
        };
        writer.associate();
        writer.release.notify_one();
        writer.shipper.cycle().await.unwrap();
        writer
    }

    fn associate(&self) {
        associate_someone(&self.state, &self.id);
    }

    fn store_passage(&self, source: &str) {
        store_a_passage(&self.state, &self.id, source);
    }

    fn log(&self, suffix: &str) -> PathBuf {
        self.dir.join(format!("{}{suffix}", self.id))
    }

    fn lag(&self, lane: &str) -> [u64; 2] {
        lag_of_sake(&self.state, &self.id, lane)
    }

    async fn restart(&mut self) {
        let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
        let elsewhere = self.dir.with_extension("restarting");
        self.state = state_for(&elsewhere);
        let unused = Arc::new(InMemory::new());
        self.shipper = claimed_dyn(unused, &elsewhere, &self.state, &progress).await;

        self.state = state_for(&self.dir);
        let store = Arc::clone(&self.store);
        self.shipper = claimed_dyn(store, &self.dir, &self.state, &progress).await;
        let _ = std::fs::remove_dir_all(&elsewhere);
    }

    fn save(&self) {
        save_both_lanes(&self.state, &self.id);
    }

    async fn read_baseline(&self) {
        let root = StorePath::default();
        let is_read = self.shipper.lag.read_baseline(self.store.as_ref(), &root);
        assert!(is_read.await);
    }

    async fn restored(&self) -> DirContents {
        restored_contents(&self.store, &format!("{}-out", self.id)).await
    }

    async fn cycle_paused_by(&mut self, meanwhile: impl Fn(&AppState, &str)) {
        let (started, release) = (Arc::clone(&self.started), Arc::clone(&self.release));
        let (state, id) = (self.state.clone(), self.id.clone());
        let ((), ()) = tokio::join!(
            async {
                let _ = self.shipper.cycle().await;
            },
            async {
                tokio::time::timeout(Duration::from_secs(20), started.notified())
                    .await
                    .expect("the paused upload starts");
                meanwhile(&state, &id);
                release.notify_one();
            }
        );
    }
}

impl Drop for LiveWriter {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const GRAPH_LOG: &str = ".wal.jsonl";

#[tokio::test]
async fn a_log_emptied_while_its_manifest_was_refused_still_shows_as_lag() {
    let complete = complete_key(&gen_root(&StorePath::default(), 1));
    let mut writer = LiveWriter::with_one_shipped_record("emptied-lag", complete.as_ref()).await;
    writer.started.notified().await;
    writer.associate();
    writer.refused.set(&["/complete"]);
    let log = writer.log(GRAPH_LOG);
    writer
        .cycle_paused_by(|_, _| wal::reset(&log).unwrap())
        .await;
    assert_eq!(writer.lag("graph")[0], 1);
}

#[tokio::test]
async fn records_written_while_a_cycle_uploads_show_as_lag_that_does_not_age() {
    let complete = complete_key(&gen_root(&StorePath::default(), 1));
    let mut writer =
        LiveWriter::with_one_shipped_record("written-meanwhile", complete.as_ref()).await;
    writer.started.notified().await;
    assert_eq!(writer.lag("graph"), [0, 0]);
    writer.associate();
    for _ in 0..2 {
        writer.cycle_paused_by(associate_someone).await;
        assert_eq!(writer.lag("graph"), [1, 0]);
        tokio::time::sleep(Duration::from_millis(1100)).await;
    }
    writer.release.notify_one();
    writer.shipper.cycle().await.unwrap();
    assert_eq!(writer.lag("graph"), [0, 0]);
}

#[tokio::test]
async fn a_record_that_was_never_acknowledged_is_no_lag() {
    let mut writer = LiveWriter::with_one_shipped_record("rolled-back-lag", "none").await;
    let log = writer.log(GRAPH_LOG);
    wal::reset(&log).unwrap();
    writer.shipper.cycle().await.unwrap();

    *writer.listings_fail.lock() = true;
    wal::append_batch(&log, 2, &[associate("refused")]).unwrap();
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.lag("graph")[0], 0);
    wal::reset(&log).unwrap();
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.lag("graph")[0], 0);

    writer.associate();
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.lag("graph")[0], 1);
}

#[tokio::test]
async fn a_record_uploaded_and_then_rolled_back_does_not_hide_the_one_that_took_its_number() {
    let mut writer = LiveWriter::with_one_shipped_record("uploaded-rolled-back", "none").await;
    let log = writer.log(GRAPH_LOG);
    wal::reset(&log).unwrap();
    writer.shipper.cycle().await.unwrap();
    wal::append_batch(&log, 2, &[associate("refused")]).unwrap();
    writer.shipper.cycle().await.unwrap();
    assert_eq!(writer.lag("graph"), [0, 0]);

    *writer.listings_fail.lock() = true;
    wal::reset(&log).unwrap();
    writer.associate();
    wal::reset(&log).unwrap();
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.lag("graph")[0], 1);
}

#[tokio::test]
async fn until_its_first_manifest_a_writer_counts_what_the_newest_complete_generation_lacks() {
    let mut writer = RationedWriter::with_two_shipped_contexts("inherited-baseline").await;
    writer.append_to_a(2);
    restarted(&mut writer).await;
    writer.forget_lag();
    let store = Arc::clone(&writer.shipper_store);
    let lag = writer.shipper.lag.clone();
    let read = async || {
        lag.read_baseline(store.as_ref(), &StorePath::default())
            .await
    };
    let lags =
        |writer: &RationedWriter| ["ctx_a", "ctx_b"].map(|stem| writer.metric(&graph_lag(stem)));

    *writer.listings_fail.lock() = true;
    writer.shipper.cycle().await.unwrap_err();
    assert!(!writer.metrics().contains(&graph_lag("ctx_a")));
    assert!(!read().await);
    assert_eq!(lags(&writer), [2, 1]);

    *writer.listings_fail.lock() = false;
    assert!(read().await);
    assert_eq!(lags(&writer), [1, 0]);
    writer.refused.set(&["/complete"]);
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(
        count_objects(&writer.bucket, "gen-00000000000000000002/wal/").await,
        2
    );
    assert_eq!(lags(&writer), [1, 0]);

    writer.refused.set(&[]);
    writer.shipper.cycle().await.unwrap();
    assert_eq!(lags(&writer), [0, 0]);
    empty(&writer.bucket).await;
    assert!(read().await);
    writer.append_to_a(3);
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(lags(&writer), [1, 0]);
}

#[tokio::test]
async fn a_context_the_bucket_lacks_counts_the_records_in_its_snapshot_too() {
    let mut writer = RationedWriter::with_two_shipped_contexts("never-shipped").await;
    std::fs::write(writer.dir.join("ctx_c.ctx"), b"image-v1").unwrap();
    let log = writer.dir.join("ctx_c.wal.jsonl");
    wal::append_batch(&log, 8, &[associate("eighth")]).unwrap();
    restarted(&mut writer).await;
    let store = Arc::clone(&writer.shipper_store);
    let root = StorePath::default();
    let lag = writer.shipper.lag.clone();
    assert!(lag.read_baseline(store.as_ref(), &root).await);
    assert_eq!(writer.metric(&graph_lag("ctx_c")), 8);
    writer.shipper.cycle().await.unwrap();
    assert_eq!(writer.metric(&graph_lag("ctx_c")), 0);
}

#[tokio::test]
async fn a_writer_that_cannot_claim_yet_shows_its_lag() {
    let writer = RationedWriter::with_two_shipped_contexts("unclaimed-lag").await;
    writer.append_to_a(2);
    *writer.listings_fail.lock() = true;
    let shipping = writer.spawned(None);
    writer.shows_lag("ctx_a", 2).await;
    writer.shows_lag("ctx_b", 1).await;
    writer.append_to_a(3);
    writer.shows_lag("ctx_a", 3).await;

    writer.refused.set(&["fence/"]);
    *writer.listings_fail.lock() = false;
    writer.shows_lag("ctx_a", 2).await;
    writer.shows_lag("ctx_b", 0).await;
    assert_eq!(count_objects(&writer.bucket, "fence/").await, 1);

    writer.refused.set(&[]);
    writer.shows_lag("ctx_a", 0).await;
    writer.stops(shipping).await;
    assert_eq!(count_objects(&writer.bucket, "fence/").await, 2);
}

#[tokio::test]
async fn a_manifest_read_slower_than_the_claim_retries_still_counts() {
    let mut writer = RationedWriter::with_two_shipped_contexts("slow-manifest").await;
    let refused = Refusals::default();
    refused.set(&["fence/"]);
    writer.shipper_store = Arc::new(FlakyStore {
        refused,
        manifest_reads_take: Duration::from_millis(1500),
        ..FlakyStore::over(&writer.bucket)
    });
    let shipping = writer.spawned(None);
    writer.shows("taguru_replication_errors_total 3").await;
    writer.shows_lag("ctx_b", 0).await;
    writer.stops(shipping).await;
}

#[tokio::test]
async fn passages_compacted_before_the_first_manifest_show_as_lag_however_often_it_is_read() {
    let mut writer = LiveWriter::with_one_shipped_record("reread-baseline", "none").await;
    let log = writer.log(".passages.wal.jsonl");
    writer.store_passage("first");
    writer.save();
    writer.shipper.cycle().await.unwrap();

    writer.restart().await;
    writer.read_baseline().await;
    assert_eq!(writer.lag("passages")[0], 0);
    writer.store_passage("second");
    writer.shipper.refresh_lag().await;
    assert_eq!(writer.lag("passages")[0], 1);
    wal::reset(&log).unwrap();
    writer.read_baseline().await;
    assert_eq!(writer.lag("passages")[0], 1);
    writer.shipper.cycle().await.unwrap();
    assert_eq!(writer.lag("passages")[0], 0);
}

#[tokio::test]
async fn a_newer_writer_that_went_on_with_a_log_holds_what_was_flushed_here() {
    let mut writer = LiveWriter::with_one_shipped_record("overtaken-log", "none").await;
    let complete = complete_key(&gen_root(&StorePath::default(), 1));
    let manifest = fetch(writer.store.as_ref(), &complete).await.unwrap();
    let mut manifest: Manifest = serde_json::from_slice(&manifest).unwrap();
    let lane = manifest.lanes.get_mut(&format!("{}{GRAPH_LOG}", writer.id));
    let lane = lane.unwrap();
    lane.seq += 2;
    lane.len += 100;
    let manifest = serde_json::to_vec(&manifest).unwrap();
    writer.store.put(&complete, manifest.into()).await.unwrap();

    writer.state.flush_dirty();
    writer.restart().await;
    let deadline = taguru::deadline::Deadline::unbounded();
    writer.state.compact_context(&writer.id, deadline).unwrap();
    wal::reset(&writer.log(GRAPH_LOG)).unwrap();
    writer.read_baseline().await;
    assert_eq!(writer.lag("graph")[0], 0);
}

#[tokio::test]
async fn a_writer_shows_its_lag_while_the_bucket_never_answers() {
    let mut writer = RationedWriter::with_two_shipped_contexts("silent-bucket").await;
    let hangs = Arc::new(Mutex::new(true));
    writer.shipper_store = Arc::new(FlakyStore {
        listings_hang: Arc::clone(&hangs),
        ..FlakyStore::over(&writer.bucket)
    });
    let shipping = writer.spawned(None);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!writer.metrics().contains(&graph_lag("ctx_b")));
    writer.shows_lag("ctx_b", 1).await;
    drop(shipping);
}

#[tokio::test]
async fn a_restart_shows_no_lag_for_records_the_former_generation_holds() {
    let writer = RationedWriter::with_two_shipped_contexts("quiet-restart").await;
    writer.refused.set(&["gen-00000000000000000002/complete"]);
    let shipping = writer.spawned(None);
    let shown = async {
        let row = graph_lag("ctx_b");
        while !writer.metrics().contains(&row) {
            tokio::task::yield_now().await;
        }
        for _ in 0..200 {
            assert_eq!(writer.metric(&row), 0);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(20), shown)
        .await
        .expect("the lag shows");
    writer.refused.set(&[]);
    writer.stops(shipping).await;
}

#[tokio::test]
async fn a_writer_fenced_at_its_start_shows_what_the_newest_complete_generation_lacks() {
    for newer_writer_has_shipped in [false, true] {
        let tag = "fenced-start";
        let writer = RationedWriter::with_two_shipped_contexts(tag).await;
        if newer_writer_has_shipped {
            claimed_and_shipped_by_another_writer(&writer.bucket, tag).await;
        } else {
            let newer = fence_key(&StorePath::default(), 2);
            let claim = PutPayload::from_static(b"{}");
            writer.bucket.put(&newer, claim).await.unwrap();
        }
        let left_there = objects(&writer.bucket).await;

        let shipping = writer.spawned(None);
        writer.shows("taguru_replication_fenced 1").await;
        let held_there = u64::from(!newer_writer_has_shipped);
        writer.shows_lag("ctx_b", 1 - held_there).await;
        for seq in 2..4 {
            writer.append_to_a(seq);
            writer.shows_lag("ctx_a", seq - held_there).await;
        }
        writer.stops(shipping).await;
        assert_eq!(objects(&writer.bucket).await, left_there);
    }
}

#[tokio::test]
async fn a_writer_whose_claim_is_gone_before_its_first_manifest_still_shows_its_lag() {
    for is_emptied_before_the_start in [false, true] {
        let mut writer = RationedWriter::with_two_shipped_contexts("lost-start").await;
        restarted(&mut writer).await;
        writer.refused.set(&["/complete"]);
        if is_emptied_before_the_start {
            empty(&writer.bucket).await;
        }
        let shipping = writer.spawned(Some(writer.shipper.claim.clone()));
        let held_there = u64::from(!is_emptied_before_the_start);
        writer.shows_lag("ctx_a", 1 - held_there).await;
        empty(&writer.bucket).await;
        writer.shows("taguru_replication_fenced 1").await;
        for seq in 2..4 {
            writer.append_to_a(seq);
            writer.shows_lag("ctx_a", seq - held_there).await;
        }
        writer.stops(shipping).await;
    }
}

#[tokio::test]
async fn an_emptied_log_does_not_inherit_what_a_deleted_one_had_shipped() {
    for anew in [&["first"][..], &["first", "second", "third"]] {
        let mut writer = LiveWriter::with_one_shipped_record("inherited-lag", "none").await;
        for source in ["first", "second", "third"] {
            writer.store_passage(source);
        }
        writer.save();
        writer.shipper.cycle().await.unwrap();

        *writer.listings_fail.lock() = true;
        writer.state.delete(&writer.id).unwrap().unwrap();
        let created = writer
            .state
            .create_if_absent(&writer.id, "sake", Default::default());
        assert!(created.unwrap());
        for source in anew {
            writer.store_passage(source);
        }
        writer.save();
        writer.shipper.cycle().await.unwrap_err();
        assert_eq!(writer.lag("passages")[0], anew.len() as u64);

        *writer.listings_fail.lock() = false;
        writer.shipper.cycle().await.unwrap();
        assert_eq!(writer.lag("passages")[0], 0);
    }
}

#[tokio::test]
async fn passages_compacted_away_before_they_were_measured_show_as_lag() {
    let mut writer = LiveWriter::with_one_shipped_record("compacted-lag", "none").await;
    writer.store_passage("first");
    writer.shipper.cycle().await.unwrap();
    assert_eq!(writer.lag("passages")[0], 0);

    *writer.listings_fail.lock() = true;
    writer.store_passage("second");
    writer.store_passage("third");
    wal::reset(&writer.log(".passages.wal.jsonl")).unwrap();
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.lag("passages")[0], 2);
}

#[tokio::test]
async fn a_context_whose_unshipped_log_was_compacted_catches_up_with_its_snapshot() {
    let mut writer = LiveWriter::with_one_shipped_record("compacted-idle", "none").await;
    let log = writer.log(".passages.wal.jsonl");
    writer.store_passage("first");
    wal::reset(&log).unwrap();
    writer.shipper.cycle().await.unwrap();
    assert_eq!(writer.lag("passages"), [0, 0]);

    *writer.listings_fail.lock() = true;
    writer.store_passage("second");
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.lag("passages")[0], 1);
    wal::reset(&log).unwrap();
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.lag("passages")[0], 1);

    *writer.listings_fail.lock() = false;
    writer.shipper.cycle().await.unwrap();
    assert_eq!(writer.lag("passages"), [0, 0]);
}

#[tokio::test]
async fn the_lag_does_not_age_while_every_slow_cycle_ships_what_it_found() {
    let complete = complete_key(&gen_root(&StorePath::default(), 1));
    let mut writer = LiveWriter::with_one_shipped_record("slow-cycles", complete.as_ref()).await;
    writer.started.notified().await;
    writer.associate();
    for _ in 0..3 {
        let (state, id) = (writer.state.clone(), writer.id.clone());
        let (started, release) = (Arc::clone(&writer.started), Arc::clone(&writer.release));
        let (cycle, ()) = tokio::join!(writer.shipper.cycle(), async {
            started.notified().await;
            associate_someone(&state, &id);
            tokio::time::sleep(Duration::from_millis(1300)).await;
            release.notify_one();
        });
        cycle.unwrap();
        let [records, seconds] = writer.lag("graph");
        assert_eq!(records, 1);
        assert!(seconds <= 1, "{seconds}");
    }
}

#[tokio::test]
async fn a_context_left_out_of_the_first_manifest_shows_what_the_bucket_lacks() {
    let dir = scratch_dir("left-out-lag");
    let bucket = Arc::new(InMemory::new());
    let store = FlakyStore::over(&bucket);
    let mut shipper = shipper_of(&dir, store).await;
    for stem in ["ctx_a", "ctx_b"] {
        std::fs::write(dir.join(format!("{stem}.ctx")), b"image-v1").unwrap();
        let log = dir.join(format!("{stem}.wal.jsonl"));
        wal::append_batch(&log, 1, &[associate("first"), associate("second")]).unwrap();
    }
    for unreadable in ["ctx_b.sources.json", "ctx_a.sources.json"] {
        let unreadable = dir.join(unreadable);
        std::fs::write(&unreadable, b"{}").unwrap();
        let scan = shipper.scan().unwrap();
        replace_with_directory(&unreadable);
        shipper.ship_scan(scan).await.unwrap_err();
        std::fs::remove_dir(&unreadable).unwrap();
        shipper.pair_patience = Duration::ZERO;
    }
    let shipped = manifest_of(&bucket, 1).await;
    assert!(!shipped.lanes.contains_key("ctx_a.wal.jsonl"));
    let gauges = shipper.state.gauge_snapshot();
    let metrics = shipper.state.metrics().render_prometheus(&gauges);
    for (stem, behind) in [("ctx_a", 2), ("ctx_b", 0)] {
        assert!(
            metrics.contains(&format!("{} {behind}\n", graph_lag(stem))),
            "{metrics}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_second_manifest_refused_in_a_cycle_does_not_undo_what_the_first_one_named() {
    let dir = scratch_dir("second-manifest");
    let state = state_for(&dir);
    let store = FlakyStore::over(&Arc::new(InMemory::new()));
    let refused = store.refused.clone();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let store = Arc::new(PausingStore {
        inner: Arc::new(store),
        pause_on: StorePath::from(
            "gen-00000000000000000001/wal/ctx_a.wal.jsonl/0000000000-0000000001.jsonl",
        ),
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    });
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let mut shipper = claimed_dyn(store, &dir, &state, &progress).await;
    let logs = ["ctx_a", "ctx_b"].map(|stem| dir.join(format!("{stem}.wal.jsonl")));
    for log in &logs {
        wal::append_batch(log, 1, &[associate("first")]).unwrap();
    }
    shipper.cycle().await.unwrap();
    wal::append_batch(&logs[0], 2, &[associate("second")]).unwrap();
    refused.set(&["/wal/ctx_a.wal"]);
    release.notify_one();
    shipper.cycle().await.unwrap_err();
    started.notified().await;

    refused.set(&[]);
    wal::append_batch(&logs[1], 2, &[associate("second")]).unwrap();
    let (cycle, ()) = tokio::join!(shipper.cycle(), async {
        started.notified().await;
        refused.set(&["/complete"]);
        release.notify_one();
    });
    cycle.unwrap_err();
    let metrics = state.metrics().render_prometheus(&state.gauge_snapshot());
    for (stem, behind) in [("ctx_a", 1), ("ctx_b", 0)] {
        let row = format!("{} {behind}\n", graph_lag(stem));
        assert!(metrics.contains(&row), "{metrics}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_new_context_whose_log_was_emptied_before_it_shipped_shows_as_lag() {
    let mut writer = LiveWriter::with_one_shipped_record("new-emptied", "none").await;
    *writer.listings_fail.lock() = true;
    writer.id = writer.state.create("sake", Default::default()).unwrap();
    writer.store_passage("first");
    writer.store_passage("second");
    let log = writer.log(".passages.wal.jsonl");
    wal::reset(&log).unwrap();
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.lag("passages")[0], 2);

    *writer.listings_fail.lock() = false;
    writer.shipper.cycle().await.unwrap();
    assert_eq!(writer.lag("passages"), [0, 0]);
}

#[tokio::test]
async fn the_log_of_a_context_created_since_the_start_begins_at_the_first_series() {
    let writer = LiveWriter::with_one_shipped_record("first-series", "none").await;
    let lane = format!("{}{GRAPH_LOG}", writer.id);
    let first_segment =
        lane_prefix(&gen_root(&StorePath::default(), 1), &lane).join(segment_name(0, 0));
    let shipped = fetch(writer.store.as_ref(), &first_segment).await.unwrap();
    assert_eq!(shipped, std::fs::read(writer.log(GRAPH_LOG)).unwrap());
}

#[tokio::test]
async fn the_lag_grows_while_an_upload_waits_for_an_answer() {
    let complete = complete_key(&gen_root(&StorePath::default(), 1));
    let mut writer = LiveWriter::with_one_shipped_record("hanging-upload", complete.as_ref()).await;
    writer.started.notified().await;
    writer.associate();
    let (state, id) = (writer.state.clone(), writer.id.clone());
    let started = Arc::clone(&writer.started);
    let lag_becomes = async |records: u64| {
        while lag_of_sake(&state, &id, "graph")[0] != records {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let writes = async {
        started.notified().await;
        lag_becomes(1).await;
        associate_someone(&state, &id);
        lag_becomes(2).await;
    };
    tokio::select! {
        cycle = writer.shipper.cycle() => panic!("the upload was not answered: {cycle:?}"),
        () = writes => {}
        () = tokio::time::sleep(Duration::from_secs(20)) => panic!("the lag never showed"),
    }
}

#[tokio::test]
async fn a_log_emptied_and_grown_past_its_old_length_counts_its_new_records() {
    let mut writer = RationedWriter::with_two_shipped_contexts("regrown-lag").await;
    let log = writer.dir.join("ctx_a.wal.jsonl");
    writer.refused.set(&["/complete"]);
    wal::append_batch(&log, 2, &[associate("second")]).unwrap();
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.metric(&graph_lag("ctx_a")), 1);

    wal::reset(&log).unwrap();
    *writer.listings_fail.lock() = true;
    let longer = "third".repeat(200);
    wal::append_batch(&log, 3, &[associate(&longer)]).unwrap();
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.metric(&graph_lag("ctx_a")), 2);
}

#[tokio::test]
async fn a_cycle_cut_short_anywhere_still_reports_the_lag_of_every_context() {
    type CutShort = fn(&mut RationedWriter);
    let cuts: [(&str, usize, CutShort); 4] = [
        ("claim", 2, |writer| {
            *writer.next_get_fails.lock() = Some(injected("get"));
        }),
        ("heartbeat", 1, |writer| {
            writer.shipper.last_heartbeat = None;
            writer.refused.set(&["/heartbeat"]);
        }),
        ("upload", 1, |writer| {
            writer.refused.set(&["/wal/ctx_a.wal"])
        }),
        ("manifest", 2, |writer| writer.refused.set(&["/complete"])),
    ];
    for (tag, cycles_behind, cut_short) in cuts {
        let mut writer = RationedWriter::with_two_shipped_contexts(&format!("cut-{tag}")).await;
        for stem in ["ctx_a", "ctx_b"] {
            let log = writer.dir.join(format!("{stem}.wal.jsonl"));
            wal::append_batch(&log, 2, &[associate("second")]).unwrap();
        }
        for _ in 0..cycles_behind {
            cut_short(&mut writer);
            writer.shipper.cycle().await.unwrap_err();
            for stem in ["ctx_a", "ctx_b"] {
                assert_eq!(writer.metric(&graph_lag(stem)), 1, "{tag}: {stem}");
            }
        }

        writer.refused.set(&[]);
        writer.shipper.cycle().await.unwrap();
        for stem in ["ctx_a", "ctx_b"] {
            assert_eq!(writer.metric(&graph_lag(stem)), 0, "{tag}: {stem}");
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_lag_of_known_logs_grows_while_the_data_directory_cannot_be_listed() {
    use std::os::unix::fs::PermissionsExt as _;
    let mut writer = RationedWriter::with_two_shipped_contexts("unlistable").await;
    let log = writer.dir.join("ctx_a.wal.jsonl");
    wal::append_batch(&log, 2, &[associate("second")]).unwrap();
    let set_mode = |mode| {
        std::fs::set_permissions(&writer.dir, std::fs::Permissions::from_mode(mode)).unwrap()
    };
    set_mode(0o300);
    let cycle = writer.shipper.cycle().await;
    set_mode(0o755);
    assert!(matches!(cycle, Err(ShipError::Local(_))), "{cycle:?}");
    assert_eq!(writer.metric(&graph_lag("ctx_a")), 1);
}

#[tokio::test]
async fn the_lag_keeps_growing_after_shipping_has_stopped_for_good() {
    for newer_writer in [true, false] {
        let writer = RationedWriter::with_two_shipped_contexts("stopped-lag").await;
        let shipping = writer.spawned(Some(writer.shipper.claim.clone()));
        writer.shows_lag("ctx_a", 0).await;
        if newer_writer {
            let newer = fence_key(&StorePath::default(), 2);
            let claim = PutPayload::from_static(b"{}");
            writer.bucket.put(&newer, claim).await.unwrap();
        } else {
            empty(&writer.bucket).await;
        }
        writer.shows("taguru_replication_fenced 1").await;
        let left_there = objects(&writer.bucket).await;

        for seq in 2..5 {
            writer.append_to_a(seq);
            writer.shows_lag("ctx_a", seq - 1).await;
        }

        writer.stops(shipping).await;
        assert_eq!(objects(&writer.bucket).await, left_there);
    }
}

#[tokio::test]
async fn an_object_the_store_always_refuses_does_not_stop_the_others() {
    let mut writer = RationedWriter::with_two_shipped_contexts("refused-objects").await;
    let mut expected = contents(&writer.dir);
    writer.refused.set(&["0.group", "ctx_a.ctx", "ctx_a.wal"]);
    std::fs::write(writer.dir.join("0.group"), b"{}").unwrap();
    writer.flush_a();
    let log = writer.dir.join("ctx_b.wal.jsonl");
    wal::append_batch(&log, 2, &[associate("healthy")]).unwrap();
    expected.insert("ctx_b.wal.jsonl".to_string(), std::fs::read(&log).unwrap());
    let mut cycles = 0;
    while writer.restored().await != expected {
        cycles += 1;
        assert!(cycles <= 4, "the healthy context never shipped");
        writer.cycle_with(usize::MAX).await.unwrap_err();
    }
    for _ in 0..3 {
        writer.cycle_with(usize::MAX).await.unwrap_err();
        assert_eq!(writer.restored().await, expected);
    }

    writer.refused.set(&["ctx_a.ctx"]);
    std::fs::write(writer.dir.join("0.group"), b"{\"v\":2}").unwrap();
    expected.insert("0.group".to_string(), b"{\"v\":2}".to_vec());
    for _ in 0..3 {
        writer.cycle_with(usize::MAX).await.unwrap_err();
    }
    assert_eq!(writer.restored().await, expected);

    writer.refused.set(&[]);
    writer.cycle_with(usize::MAX).await.unwrap();
    assert_eq!(writer.restored().await, contents(&writer.dir));
}

#[tokio::test]
async fn an_unreachable_store_costs_one_failed_upload_per_cycle() {
    let mut writer = RationedWriter::with_two_shipped_contexts("outage").await;
    writer.refused.set(&["gen-"]);
    for round in 2..8 {
        for stem in ["ctx_a", "ctx_b", "ctx_c"] {
            let image = format!("image-of-round-{round}");
            std::fs::write(writer.dir.join(format!("{stem}.ctx")), image).unwrap();
        }
        *writer.refused.answered.lock() = 0;
        writer.cycle_with(usize::MAX).await.unwrap_err();
        assert_eq!(*writer.refused.answered.lock(), 1, "round {round}");
    }
    writer.refused.set(&[]);
    writer.cycle_with(usize::MAX).await.unwrap();
    assert_eq!(writer.restored().await, contents(&writer.dir));
}

#[tokio::test]
async fn an_unreadable_file_of_a_new_context_keeps_only_that_context_out() {
    let mut writer = RationedWriter::with_two_shipped_contexts("unreadable-new").await;
    let mut expected = contents(&writer.dir);
    let errors_before = writer.metric("taguru_replication_errors_total");
    std::fs::write(writer.dir.join("ctx_a.ctx"), b"image-v2").unwrap();
    expected.insert("ctx_a.ctx".to_string(), b"image-v2".to_vec());
    std::fs::write(writer.dir.join("ctx_c.ctx"), b"image-v1").unwrap();
    let sources = writer.dir.join("ctx_c.sources.json");
    std::fs::write(&sources, b"{}").unwrap();
    let scan = writer.shipper.scan().unwrap();
    replace_with_directory(&sources);
    writer.shipper.ship_scan(scan).await.unwrap_err();
    assert_eq!(writer.restored().await, expected);
    assert_eq!(
        writer.metric("taguru_replication_errors_total"),
        errors_before + 1
    );

    std::fs::remove_dir(&sources).unwrap();
    std::fs::write(&sources, b"{}").unwrap();
    writer.cycle_with(usize::MAX).await.unwrap();
    assert_eq!(writer.restored().await, contents(&writer.dir));
}

#[tokio::test]
async fn a_new_context_deleted_during_a_cycle_ships_whole_or_not_at_all() {
    let mut writer = RationedWriter::with_two_shipped_contexts("new-deleted").await;
    let before = contents(&writer.dir);
    for name in ["ctx_c.ctx", "ctx_c.sources.json"] {
        std::fs::write(writer.dir.join(name), b"{}").unwrap();
    }
    let scan = writer.shipper.scan().unwrap();
    std::fs::remove_file(writer.dir.join("ctx_c.sources.json")).unwrap();
    writer.shipper.ship_scan(scan).await.unwrap();
    assert_eq!(writer.restored().await, before);
}

#[tokio::test]
async fn a_restarted_log_that_cannot_ship_keeps_its_new_snapshot_out_of_the_manifest() {
    let mut writer = RationedWriter::with_two_shipped_contexts("restarted-log").await;
    let log = writer.dir.join("ctx_a.wal.jsonl");
    wal::append_batch(&log, 2, &[associate("rolled back")]).unwrap();
    writer.cycle_with(usize::MAX).await.unwrap();
    let before = contents(&writer.dir);

    wal::reset(&log).unwrap();
    wal::append_batch(&log, 2, &[associate("second")]).unwrap();
    std::fs::write(writer.dir.join("ctx_a.ctx"), b"image-v2").unwrap();
    writer.refused.set(&["ctx_a.wal"]);
    for _ in 0..3 {
        writer.cycle_with(usize::MAX).await.unwrap_err();
        assert_eq!(writer.restored().await, before);
        assert_eq!(writer.metric(&graph_lag("ctx_a")), 1);
    }

    writer.refused.set(&[]);
    writer.cycle_with(usize::MAX).await.unwrap();
    assert_eq!(writer.restored().await, contents(&writer.dir));
    assert_eq!(count_objects(&writer.bucket, "/files/ctx_a.ctx/").await, 1);
}

#[tokio::test]
async fn a_log_deleted_before_its_retry_keeps_its_new_snapshot_out_of_the_manifest() {
    let mut writer = RationedWriter::with_two_shipped_contexts("deleted-before-retry").await;
    let before = contents(&writer.dir);
    writer.flush_a();
    writer.refused.set(&["ctx_a.wal"]);
    writer.cycle_with(usize::MAX).await.unwrap_err();
    writer.refused.set(&[]);
    let scan = writer.shipper.scan().unwrap();
    std::fs::remove_file(writer.dir.join("ctx_a.wal.jsonl")).unwrap();
    writer.shipper.ship_scan(scan).await.unwrap();
    assert_eq!(writer.restored().await, before);
}

#[tokio::test]
async fn a_generation_missing_a_file_is_alive_but_not_restorable() {
    let dir = scratch_dir("damaged-baseline");
    let bucket = Arc::new(InMemory::new());
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let mut shipper = claimed(&bucket, &dir, &state, &progress).await;
    for stem in ["ctx_a", "ctx_b"] {
        std::fs::write(dir.join(format!("{stem}.ctx")), b"image-v1").unwrap();
    }
    let log = dir.join("ctx_a.wal.jsonl");
    append_corrupt_line(&log);
    let error = shipper.cycle().await.unwrap_err();
    assert!(error.to_string().contains("not restorable"), "{error}");
    let metrics = state.metrics().render_prometheus(&state.gauge_snapshot());
    assert!(metrics.contains("taguru_replication_last_success_timestamp_seconds 0\n"));
    assert_eq!(count_objects(&bucket, "/files/ctx_b.ctx/").await, 1);
    assert_eq!(count_objects(&bucket, "/heartbeat").await, 1);
    assert_eq!(count_objects(&bucket, "/complete").await, 0);

    std::fs::remove_file(&log).unwrap();
    shipper.cycle().await.unwrap();
    let restored = restored_contents(&bucket, "damaged-baseline-out").await;
    assert_eq!(restored, contents(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

async fn manifest_of(bucket: &Arc<InMemory>, generation: u64) -> Manifest {
    let root = gen_root(&StorePath::default(), generation);
    read_manifest(bucket.as_ref(), &root)
        .await
        .unwrap()
        .unwrap()
}

async fn restarted(writer: &mut RationedWriter) {
    writer.shipper = claimed_dyn(
        Arc::clone(&writer.shipper_store),
        &writer.dir,
        &writer.state,
        &writer.progress,
    )
    .await;
}

#[tokio::test]
async fn a_restart_beside_a_damaged_context_keeps_the_others_restorable() {
    let mut writer = RationedWriter::with_two_shipped_contexts("carried").await;
    let before = contents(&writer.dir);
    let log = writer.dir.join("ctx_a.wal.jsonl");
    let healthy_log = std::fs::read(&log).unwrap();
    std::fs::write(writer.dir.join("ctx_a.ctx"), b"image-v2").unwrap();
    append_corrupt_line(&log);
    std::fs::write(writer.dir.join("ctx_b.ctx"), b"image-v2").unwrap();
    restarted(&mut writer).await;

    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert_eq!(count_objects(&writer.bucket, "/complete").await, 1);
    assert_eq!(writer.restored().await, before);

    writer.shipper.pair_patience = Duration::ZERO;
    writer.cycle_with(usize::MAX).await.unwrap_err();
    let mut expected = before.clone();
    expected.insert("ctx_b.ctx".to_string(), b"image-v2".to_vec());
    assert_eq!(writer.restored().await, expected);
    let held_back = manifest_of(&writer.bucket, 2).await.held_back;
    assert_eq!(held_back.keys().collect::<Vec<_>>(), ["ctx_a"]);

    std::fs::write(writer.dir.join("ctx_b.ctx"), b"image-v3").unwrap();
    expected.insert("ctx_b.ctx".to_string(), b"image-v3".to_vec());
    for _ in 0..3 {
        writer.cycle_with(usize::MAX).await.unwrap_err();
        assert_eq!(writer.restored().await, expected);
    }
    assert_eq!(manifest_of(&writer.bucket, 2).await.held_back, held_back);

    std::fs::write(&log, healthy_log).unwrap();
    writer.cycle_with(usize::MAX).await.unwrap();
    assert_eq!(writer.restored().await, contents(&writer.dir));
    let manifest = manifest_of(&writer.bucket, 2).await;
    assert!(manifest.held_back.is_empty());
    let root = gen_root(&StorePath::default(), 2);
    let mut named: Vec<_> = (manifest.files.iter())
        .map(|(name, file)| file.key(&root, name).to_string())
        .collect();
    named.sort();
    let mut published = object_names(&writer.bucket).await;
    published.retain(|name| name.starts_with(&format!("{root}/files/")));
    assert_eq!(published, named);
    wal::append_batch(&log, 2, &[associate("after the repair")]).unwrap();
    writer.cycle_with(usize::MAX).await.unwrap();
    assert_eq!(writer.restored().await, contents(&writer.dir));
}

#[tokio::test]
async fn a_carried_context_survives_the_next_restarts() {
    let mut writer = RationedWriter::with_two_shipped_contexts("carried-twice").await;
    let expected = contents(&writer.dir);
    append_corrupt_line(&writer.dir.join("ctx_a.wal.jsonl"));
    let mut since = None;
    for generation in 2..4 {
        restarted(&mut writer).await;
        writer.shipper.pair_patience = Duration::ZERO;
        writer.cycle_with(usize::MAX).await.unwrap_err();
        let manifest = manifest_of(&writer.bucket, generation).await;
        assert_eq!(writer.restored().await, expected);
        let held_since = manifest.held_back["ctx_a"];
        assert_eq!(*since.get_or_insert(held_since), held_since);
    }
}

#[tokio::test]
async fn a_carried_context_keeps_one_state_across_both_logs() {
    let mut writer = RationedWriter::with_two_shipped_contexts("carried-lanes").await;
    let passages = writer.dir.join("ctx_a.passages.wal.jsonl");
    wal::append_batch(&passages, 1, &[associate("passage")]).unwrap();
    writer.cycle_with(usize::MAX).await.unwrap();
    let expected = contents(&writer.dir);
    wal::append_batch(&passages, 2, &[associate("newer passage")]).unwrap();
    let log = writer.dir.join("ctx_a.wal.jsonl");
    let healthy_log = std::fs::read(&log).unwrap();
    append_corrupt_line(&log);
    restarted(&mut writer).await;
    writer.shipper.pair_patience = Duration::ZERO;
    for _ in 0..3 {
        writer.cycle_with(usize::MAX).await.unwrap_err();
        assert_eq!(writer.restored().await, expected);
    }

    std::fs::write(&log, healthy_log).unwrap();
    writer.cycle_with(usize::MAX).await.unwrap();
    wal::append_batch(&passages, 3, &[associate("newest passage")]).unwrap();
    writer.cycle_with(usize::MAX).await.unwrap();
    assert_eq!(writer.restored().await, contents(&writer.dir));
}

#[tokio::test]
async fn a_context_deleted_since_is_not_carried_over() {
    let mut writer = RationedWriter::with_two_shipped_contexts("carried-deleted").await;
    restarted(&mut writer).await;
    writer.delete_b();
    writer.cycle_with(usize::MAX).await.unwrap();
    let expected = contents(&writer.dir);

    std::fs::write(writer.dir.join("ctx_b.ctx"), b"reborn").unwrap();
    append_corrupt_line(&writer.dir.join("ctx_b.wal.jsonl"));
    restarted(&mut writer).await;
    writer.shipper.pair_patience = Duration::ZERO;
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert_eq!(writer.restored().await, expected);
    let held_back = manifest_of(&writer.bucket, 3).await.held_back;
    assert_eq!(held_back.keys().collect::<Vec<_>>(), ["ctx_b"]);
}

#[tokio::test]
async fn a_context_recreated_in_the_generation_that_deleted_it_does_not_get_its_old_state_back() {
    let mut writer = RationedWriter::with_two_shipped_contexts("carried-reborn").await;
    restarted(&mut writer).await;
    writer.delete_b();
    writer.cycle_with(usize::MAX).await.unwrap();
    let expected = contents(&writer.dir);
    std::fs::write(writer.dir.join("ctx_b.ctx"), b"reborn").unwrap();
    append_corrupt_line(&writer.dir.join("ctx_b.wal.jsonl"));
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert_eq!(manifest_of(&writer.bucket, 2).await.held_back.len(), 1);

    restarted(&mut writer).await;
    writer.shipper.pair_patience = Duration::ZERO;
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert_eq!(count_objects(&writer.bucket, "/complete").await, 3);
    assert_eq!(writer.restored().await, expected);
}

#[tokio::test]
async fn damage_on_an_idle_writer_is_named_once_and_unnamed_after_the_repair() {
    for damaged in ["ctx_a.wal.jsonl", "ctx_a.meta.json"] {
        let tag = format!("idle-{damaged}");
        let mut writer = RationedWriter::with_two_shipped_contexts(&tag).await;
        let path = writer.dir.join(damaged);
        if !path.exists() {
            std::fs::write(&path, b"{}").unwrap();
            writer.cycle_with(usize::MAX).await.unwrap();
        }
        let expected = contents(&writer.dir);
        let healthy = std::fs::read(&path).unwrap();
        match damaged.ends_with(".wal.jsonl") {
            true => append_corrupt_line(&path),
            false => replace_with_directory(&path),
        }
        writer.cycle_with(0).await.unwrap_err();
        assert!(manifest_of(&writer.bucket, 1).await.held_back.is_empty());
        writer.cycle_with(usize::MAX).await.unwrap_err();
        let named = manifest_of(&writer.bucket, 1).await.held_back;
        assert_eq!(named.keys().collect::<Vec<_>>(), ["ctx_a"], "{damaged}");
        assert_eq!(writer.restored().await, expected, "{damaged}");
        for _ in 0..2 {
            writer.cycle_with(0).await.unwrap_err();
            assert_eq!(manifest_of(&writer.bucket, 1).await.held_back, named);
        }

        if path.is_dir() {
            std::fs::remove_dir(&path).unwrap();
        }
        std::fs::write(&path, healthy).unwrap();
        writer.cycle_with(usize::MAX).await.unwrap();
        assert!(manifest_of(&writer.bucket, 1).await.held_back.is_empty());
        assert_eq!(writer.restored().await, contents(&writer.dir));
    }
}

#[tokio::test]
async fn a_shutdown_names_every_context_it_carries() {
    let mut writer = RationedWriter::with_two_shipped_contexts("carry-shutdown").await;
    let expected = contents(&writer.dir);
    for stem in ["ctx_a", "ctx_b"] {
        std::fs::write(writer.dir.join(format!("{stem}.vectors.json")), b"{}").unwrap();
    }
    writer
        .refused
        .set(&["ctx_a.vectors.json", "ctx_b.vectors.json"]);
    restarted(&mut writer).await;
    for _ in 0..3 {
        writer.cycle_with(usize::MAX).await.unwrap_err();
    }
    assert_eq!(count_objects(&writer.bucket, "/complete").await, 1);
    writer.shipper.pair_patience = Duration::ZERO;
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert_eq!(count_objects(&writer.bucket, "/complete").await, 2);
    assert_eq!(writer.restored().await, expected);
    let held_back = manifest_of(&writer.bucket, 2).await.held_back;
    assert_eq!(held_back.keys().collect::<Vec<_>>(), ["ctx_a", "ctx_b"]);
}

#[tokio::test]
async fn an_object_refused_by_name_keeps_the_older_generation_until_it_is_accepted() {
    let mut writer = RationedWriter::with_two_shipped_contexts("carry-refused").await;
    let before = contents(&writer.dir);
    std::fs::write(writer.dir.join("ctx_b.ctx"), b"image-v2").unwrap();
    writer.refused.set(&["files/ctx_a.ctx"]);
    restarted(&mut writer).await;
    for _ in 0..3 {
        writer.cycle_with(usize::MAX).await.unwrap_err();
    }
    writer.shipper.pair_patience = Duration::ZERO;
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert_eq!(writer.restored().await, before);

    writer.refused.set(&[]);
    writer.cycle_with(usize::MAX).await.unwrap();
    assert_eq!(writer.restored().await, contents(&writer.dir));
}

#[tokio::test]
async fn each_context_that_cannot_ship_gets_its_own_wait() {
    let mut writer = RationedWriter::with_two_shipped_contexts("own-wait").await;
    append_corrupt_line(&writer.dir.join("ctx_a.wal.jsonl"));
    restarted(&mut writer).await;
    let patience = Duration::from_secs(2);
    writer.shipper.pair_patience = patience;
    writer.cycle_with(usize::MAX).await.unwrap_err();
    tokio::time::sleep(patience).await;
    append_corrupt_line(&writer.dir.join("ctx_b.wal.jsonl"));
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert_eq!(count_objects(&writer.bucket, "/complete").await, 1);
    tokio::time::sleep(patience).await;
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert_eq!(count_objects(&writer.bucket, "/complete").await, 2);
}

#[tokio::test]
async fn a_copy_that_rotted_is_taken_from_the_generation_before() {
    let mut writer = RationedWriter::with_two_shipped_contexts("carried-rot").await;
    let expected = contents(&writer.dir);
    restarted(&mut writer).await;
    writer.cycle_with(usize::MAX).await.unwrap();
    let manifest = manifest_of(&writer.bucket, 2).await;
    let image = manifest.files["ctx_a.ctx"].key(&gen_root(&StorePath::default(), 2), "ctx_a.ctx");
    writer.bucket.put(&image, "rot".into()).await.unwrap();

    append_corrupt_line(&writer.dir.join("ctx_a.wal.jsonl"));
    restarted(&mut writer).await;
    writer.shipper.pair_patience = Duration::ZERO;
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert_eq!(writer.restored().await, expected);
}

async fn with_an_older_and_a_newer_generation(tag: &str) -> (RationedWriter, DirContents) {
    let mut writer = RationedWriter::with_two_shipped_contexts(tag).await;
    std::fs::write(writer.dir.join("ctx_a.ctx"), b"image-v2").unwrap();
    restarted(&mut writer).await;
    writer.cycle_with(usize::MAX).await.unwrap();
    let newest = contents(&writer.dir);
    append_corrupt_line(&writer.dir.join("ctx_a.wal.jsonl"));
    restarted(&mut writer).await;
    writer.shipper.pair_patience = Duration::ZERO;
    (writer, newest)
}

#[tokio::test]
async fn an_unreadable_manifest_is_not_passed_over_for_an_older_generation() {
    let (mut writer, newest) = with_an_older_and_a_newer_generation("carry-outage").await;
    writer
        .unreadable
        .set(&["gen-00000000000000000002/complete"]);
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert_eq!(count_objects(&writer.bucket, "/complete").await, 2);

    writer.unreadable.set(&[]);
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert_eq!(count_objects(&writer.bucket, "/complete").await, 3);
    assert_eq!(writer.restored().await, newest);
}

#[tokio::test]
async fn a_rotten_manifest_is_passed_over_for_an_older_generation() {
    let (mut writer, newest) = with_an_older_and_a_newer_generation("carry-rotten").await;
    let complete = gen_root(&StorePath::default(), 2).join(COMPLETE_MARKER);
    writer.bucket.put(&complete, "rot".into()).await.unwrap();
    writer.cycle_with(usize::MAX).await.unwrap_err();
    let mut expected = newest;
    expected.insert("ctx_a.ctx".to_string(), b"image-v1".to_vec());
    assert_eq!(writer.restored().await, expected);
}

#[tokio::test]
async fn a_context_that_never_had_a_log_is_carried_over() {
    let mut writer = RationedWriter::with_two_shipped_contexts("carried-no-log").await;
    std::fs::write(writer.dir.join("ctx_c.ctx"), b"image-v1").unwrap();
    writer.cycle_with(usize::MAX).await.unwrap();
    let expected = contents(&writer.dir);
    append_corrupt_line(&writer.dir.join("ctx_c.wal.jsonl"));
    restarted(&mut writer).await;
    writer.shipper.pair_patience = Duration::ZERO;
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert_eq!(count_objects(&writer.bucket, "/complete").await, 2);
    assert_eq!(writer.restored().await, expected);
}

#[tokio::test]
async fn a_carried_context_is_named_since_the_generation_that_first_held_it_back() {
    let mut writer = RationedWriter::with_two_shipped_contexts("carried-since").await;
    let mut manifest = manifest_of(&writer.bucket, 1).await;
    manifest.held_back.insert("ctx_a".to_string(), 7);
    let complete = gen_root(&StorePath::default(), 1).join(COMPLETE_MARKER);
    let bytes = serde_json::to_vec(&manifest).unwrap();
    writer.bucket.put(&complete, bytes.into()).await.unwrap();
    append_corrupt_line(&writer.dir.join("ctx_a.wal.jsonl"));
    restarted(&mut writer).await;
    writer.shipper.pair_patience = Duration::ZERO;
    writer.cycle_with(usize::MAX).await.unwrap_err();
    let held_back = manifest_of(&writer.bucket, 2).await.held_back;
    assert_eq!(held_back, BTreeMap::from([("ctx_a".to_string(), 7)]));
}

#[tokio::test]
async fn a_carried_context_goes_without_a_rotten_file_that_can_be_rebuilt() {
    let mut writer = RationedWriter::with_two_shipped_contexts("carried-rebuildable").await;
    let expected = contents(&writer.dir);
    let index = "ctx_a.bm25.bin";
    std::fs::write(writer.dir.join(index), b"derived").unwrap();
    writer.cycle_with(usize::MAX).await.unwrap();
    let published = manifest_of(&writer.bucket, 1).await.files[index]
        .key(&gen_root(&StorePath::default(), 1), index);
    writer.bucket.put(&published, "rot".into()).await.unwrap();
    append_corrupt_line(&writer.dir.join("ctx_a.wal.jsonl"));
    restarted(&mut writer).await;
    writer.shipper.pair_patience = Duration::ZERO;
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert_eq!(count_objects(&writer.bucket, "/complete").await, 2);
    assert_eq!(writer.restored().await, expected);
}

#[tokio::test]
async fn a_carried_log_never_reuses_the_name_of_an_uploaded_segment() {
    const SEGMENTS: &str = "gen-00000000000000000002/wal/ctx_a.wal.jsonl/";
    let mut writer = RationedWriter::with_two_shipped_contexts("carried-series").await;
    writer.append_to_a(2);
    writer.cycle_with(usize::MAX).await.unwrap();
    let expected = contents(&writer.dir);
    let log = writer.dir.join("ctx_a.wal.jsonl");
    restarted(&mut writer).await;
    append_corrupt_line(&writer.dir.join("ctx_b.wal.jsonl"));
    writer.append_to_a(3);
    let healthy_log = std::fs::read(&log).unwrap();
    writer.cycle_with(usize::MAX).await.unwrap_err();
    let uploaded = shipped_segments(&writer.bucket, SEGMENTS).await;
    assert_eq!(uploaded.len(), 1);
    assert_eq!(count_objects(&writer.bucket, "/complete").await, 1);

    append_corrupt_line(&log);
    writer.shipper.pair_patience = Duration::ZERO;
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert_eq!(writer.restored().await, expected);
    let beside_the_copy = shipped_segments(&writer.bucket, SEGMENTS).await;
    for (name, bytes) in &uploaded {
        assert_eq!(beside_the_copy.get(name), Some(bytes), "{name}");
    }

    std::fs::write(&log, healthy_log).unwrap();
    writer.cycle_with(usize::MAX).await.unwrap_err();
    let lane = manifest_of(&writer.bucket, 2).await.lanes["ctx_a.wal.jsonl"];
    let left = shipped_segments(&writer.bucket, SEGMENTS).await;
    let named = segment_name(lane.series, 0);
    let left: Vec<_> = left.keys().collect();
    assert_eq!(left, [&format!("{SEGMENTS}{named}")]);
}

async fn shipped_segments(bucket: &Arc<InMemory>, prefix: &str) -> BTreeMap<String, Vec<u8>> {
    let mut segments = BTreeMap::new();
    for name in object_names(bucket).await {
        if name.starts_with(prefix) {
            let bytes = read_object(bucket, &name).await;
            segments.insert(name, bytes);
        }
    }
    segments
}

#[tokio::test]
async fn an_emptied_log_is_carried_over_without_a_segment() {
    let mut writer = RationedWriter::with_two_shipped_contexts("carried-empty-log").await;
    let log = writer.dir.join("ctx_a.wal.jsonl");
    std::fs::write(writer.dir.join("ctx_a.ctx"), b"image-v2").unwrap();
    wal::reset(&log).unwrap();
    writer.cycle_with(usize::MAX).await.unwrap();
    let expected = contents(&writer.dir);
    append_corrupt_line(&log);
    restarted(&mut writer).await;
    writer.shipper.pair_patience = Duration::ZERO;
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert_eq!(writer.restored().await, expected);
    let segments = "gen-00000000000000000002/wal/ctx_a.wal.jsonl/";
    assert_eq!(count_objects(&writer.bucket, segments).await, 0);
}

#[tokio::test]
async fn a_refused_file_is_tried_again_before_its_context_is_carried_over() {
    let mut writer = RationedWriter::with_two_shipped_contexts("retry-first").await;
    std::fs::write(writer.dir.join("ctx_a.ctx"), b"image-v2").unwrap();
    writer.refused.set(&["files/ctx_a.ctx"]);
    restarted(&mut writer).await;
    for _ in 0..2 {
        writer.cycle_with(usize::MAX).await.unwrap_err();
    }
    writer.refused.set(&[]);
    writer.shipper.pair_patience = Duration::ZERO;
    let (image, log_segment, manifest) = (1, 1, 1);
    let shipped = writer.cycle_with(image + log_segment + manifest).await;
    shipped.expect("nothing is copied from the older generation");
    assert_eq!(writer.restored().await, contents(&writer.dir));
}

#[tokio::test]
async fn a_first_manifest_does_not_wait_for_a_refused_file_that_can_be_rebuilt() {
    let dir = scratch_dir("refused-index-first");
    let bucket = Arc::new(InMemory::new());
    let store = FlakyStore::over(&bucket);
    let refused = store.refused.clone();
    let writes_left = Arc::clone(&store.writes_left);
    let mut shipper = shipper_of(&dir, store).await;
    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    let expected = contents(&dir);
    std::fs::write(dir.join("ctx_a.bm25.bin"), b"derived").unwrap();
    refused.set(&[".bm25.bin"]);
    shipper.cycle().await.unwrap_err();
    assert_eq!(count_objects(&bucket, "/complete").await, 0);

    refused.set(&[]);
    let manifest = 1;
    *writes_left.lock() = manifest;
    shipper.cycle().await.unwrap_err();
    let restored = restored_contents(&bucket, "refused-index-first-out").await;
    assert_eq!(restored, expected);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_context_is_unnamed_once_its_shipped_sidecar_is_back() {
    let dir = scratch_dir("sidecar-back");
    let aside = scratch_dir("sidecar-back-aside");
    let bucket = Arc::new(InMemory::new());
    let mut shipper = shipper_of(&dir, FlakyStore::over(&bucket)).await;
    std::fs::write(dir.join(IMAGE), b"image-v1").unwrap();
    std::fs::write(dir.join(SIDECAR), b"{}").unwrap();
    shipper.cycle().await.unwrap();

    std::fs::rename(dir.join(SIDECAR), aside.join(SIDECAR)).unwrap();
    std::fs::create_dir(dir.join(SIDECAR)).unwrap();
    shipper.cycle().await.unwrap_err();
    let held_back = manifest_of(&bucket, 1).await.held_back;
    assert_eq!(held_back.keys().collect::<Vec<_>>(), ["ctx_a"]);

    std::fs::remove_dir(dir.join(SIDECAR)).unwrap();
    std::fs::rename(aside.join(SIDECAR), dir.join(SIDECAR)).unwrap();
    shipper.cycle().await.unwrap();
    assert!(manifest_of(&bucket, 1).await.held_back.is_empty());
    for dir in [dir, aside] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test]
async fn a_damaged_context_no_generation_holds_is_left_out_and_named() {
    let mut writer = RationedWriter::with_two_shipped_contexts("left-out").await;
    let expected = contents(&writer.dir);
    std::fs::write(writer.dir.join("ctx_c.ctx"), b"image-v1").unwrap();
    append_corrupt_line(&writer.dir.join("ctx_c.wal.jsonl"));
    std::fs::create_dir(writer.dir.join("not-a-file.ctx")).unwrap();
    restarted(&mut writer).await;
    writer.shipper.pair_patience = Duration::ZERO;
    let logs = capture_logs(tracing::Level::WARN);
    let secs_now = || {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        now.unwrap().as_secs()
    };
    let started = secs_now();
    writer.cycle_with(usize::MAX).await.unwrap_err();
    let since = manifest_of(&writer.bucket, 2).await.held_back["ctx_c"];
    assert!((started..=secs_now()).contains(&since));
    let logged = logs.text();
    let left_out = logged
        .lines()
        .find(|line| line.contains("no older generation holds them"));
    assert!(
        left_out.is_some_and(|line| line.contains("ctx_c")),
        "{logged}"
    );

    let out = scratch_dir("left-out-out");
    let report = restore_into(writer.bucket.as_ref(), &StorePath::default(), &out)
        .await
        .unwrap();
    assert_eq!(contents(&out), expected);
    assert_eq!(report.left_out, ["ctx_c"]);
    assert!(report.held_back.is_empty());
    let _ = std::fs::remove_dir_all(&out);
}

#[tokio::test]
async fn an_interrupted_copy_is_not_published_and_starts_again() {
    for writes in 0..6 {
        let tag = format!("carry-cut-{writes}");
        let mut writer = RationedWriter::with_two_shipped_contexts(&tag).await;
        let expected = contents(&writer.dir);
        append_corrupt_line(&writer.dir.join("ctx_a.wal.jsonl"));
        restarted(&mut writer).await;
        writer.cycle_with(usize::MAX).await.unwrap_err();
        writer.shipper.pair_patience = Duration::ZERO;
        writer.cycle_with(writes).await.unwrap_err();
        assert_eq!(writer.restored().await, expected, "{writes}");
        writer.cycle_with(usize::MAX).await.unwrap_err();
        assert_eq!(writer.restored().await, expected, "{writes}");
        let manifest = manifest_of(&writer.bucket, 2).await;
        assert_eq!(manifest.held_back.len(), 1, "{writes}");
    }
}

#[tokio::test]
async fn an_unreachable_store_is_not_taken_for_a_context_that_cannot_ship() {
    let mut writer = RationedWriter::with_two_shipped_contexts("outage-marks").await;
    writer.flush_a();
    writer.cycle_with(0).await.unwrap_err();
    writer.cycle_with(0).await.unwrap_err();
    writer.cycle_with(usize::MAX).await.unwrap();
    writer.refused.set(&["ctx_a.ctx"]);
    std::fs::write(writer.dir.join("ctx_a.ctx"), b"image-v3").unwrap();
    writer.cycle_with(usize::MAX).await.unwrap_err();
    writer.cycle_with(usize::MAX).await.unwrap_err();
    assert!(manifest_of(&writer.bucket, 1).await.held_back.is_empty());

    std::fs::write(writer.dir.join("ctx_b.ctx"), b"image-v3").unwrap();
    writer.cycle_with(usize::MAX).await.unwrap_err();
    let held_back = manifest_of(&writer.bucket, 1).await.held_back;
    assert_eq!(held_back.keys().collect::<Vec<_>>(), ["ctx_a"]);
}

#[test]
fn naming_a_held_back_context_does_not_change_what_a_manifest_identifies() {
    let plain = Manifest::default();
    let bytes = serde_json::to_string(&plain).unwrap();
    assert!(!bytes.contains("held_back"));
    let named = Manifest {
        held_back: BTreeMap::from([("ctx_a".to_string(), 7)]),
        ..plain.clone()
    };
    assert_eq!(named.digest(), plain.digest());
    let read: Manifest = serde_json::from_slice(&serde_json::to_vec(&named).unwrap()).unwrap();
    assert_eq!(read, named);
}

#[tokio::test]
async fn a_generation_without_its_derived_sidecars_is_restorable() {
    let dir = scratch_dir("derived-sidecar");
    let bucket = Arc::new(InMemory::new());
    let store = FlakyStore::over(&bucket);
    let derived = [".bm25.bin", ".vectors.bin", ".pvectors.bin"];
    store.refused.set(&derived);
    let mut shipper = shipper_of(&dir, store).await;
    for stem in ["ctx_a", "ctx_b"] {
        std::fs::write(dir.join(format!("{stem}.ctx")), b"image-v1").unwrap();
    }
    let expected = contents(&dir);
    for suffix in derived {
        for stem in ["ctx_a", "ctx_b"] {
            std::fs::write(dir.join(format!("{stem}{suffix}")), b"derived").unwrap();
        }
    }
    for _ in 0..7 {
        shipper.cycle().await.unwrap_err();
    }
    let restored = restored_contents(&bucket, "derived-sidecar-out").await;
    assert_eq!(restored, expected);
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn files_that_cannot_be_inspected_are_not_taken_for_deleted() {
    use std::os::unix::fs::PermissionsExt;
    let mut writer = RationedWriter::with_two_shipped_contexts("uninspectable").await;
    let before = contents(&writer.dir);
    let set_mode = |mode| {
        let permissions = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&writer.dir, permissions).unwrap();
    };
    set_mode(0o600);
    let permissions_apply = std::fs::metadata(writer.dir.join("ctx_a.ctx")).is_err();
    let outcome = writer.shipper.cycle().await;
    set_mode(0o700);
    assert_eq!(outcome.is_err(), permissions_apply);
    assert_eq!(writer.restored().await, before);
}

#[tokio::test]
async fn an_upload_that_landed_but_reported_failure_is_cleaned_up() {
    let dir = scratch_dir("landed");
    let bucket = Arc::new(InMemory::new());
    let puts_land_but_fail = Arc::new(Mutex::new(0));
    let store = FlakyStore {
        puts_land_but_fail: Arc::clone(&puts_land_but_fail),
        ..FlakyStore::over(&bucket)
    };
    let mut shipper = shipper_of(&dir, store).await;
    shipper.cycle().await.unwrap();

    for name in ["ctx_a.ctx", "ctx_a.wal.jsonl"] {
        let path = dir.join(name);
        wal::append_batch(&path, 1, &[associate("a")]).unwrap();
        *puts_land_but_fail.lock() = 1;
        shipper.cycle().await.unwrap_err();
        std::fs::remove_file(&path).unwrap();
        shipper.cycle().await.unwrap();
        assert_eq!(count_objects(&bucket, "ctx_a").await, 0, "{name}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_manifest_that_landed_but_reported_failure_keeps_its_objects() {
    let dir = scratch_dir("landed-manifest");
    let bucket = Arc::new(InMemory::new());
    let writes_left = Arc::new(Mutex::new(usize::MAX));
    let puts_land_but_fail = Arc::new(Mutex::new(0));
    let store = FlakyStore {
        writes_left: Arc::clone(&writes_left),
        puts_land_but_fail: Arc::clone(&puts_land_but_fail),
        ..FlakyStore::over(&bucket)
    };
    let mut shipper = shipper_of(&dir, store).await;
    let image = dir.join("ctx_a.ctx");
    std::fs::write(&image, b"image-v1").unwrap();
    shipper.cycle().await.unwrap();

    std::fs::write(&image, b"image-v2").unwrap();
    *writes_left.lock() = 1;
    shipper.cycle().await.unwrap_err();
    let named_by_the_landed_manifest = contents(&dir);
    *writes_left.lock() = usize::MAX;
    *puts_land_but_fail.lock() = 1;
    shipper.cycle().await.unwrap_err();

    std::fs::write(&image, b"image-v3").unwrap();
    *writes_left.lock() = 1;
    shipper.cycle().await.unwrap_err();
    *writes_left.lock() = usize::MAX;
    shipper.last_failed_delete = None;
    shipper.delete_unreferenced().await;
    assert_eq!(
        restored_contents(&bucket, "landed-manifest-out").await,
        named_by_the_landed_manifest
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn reshipped_content_never_reuses_a_deleted_key() {
    let mut writer = RationedWriter::with_two_shipped_contexts("fresh-keys").await;
    let first = shipped_key(&writer.bucket, "ctx_a.ctx").await;
    for image in [b"image-v2", b"image-v1"] {
        std::fs::write(writer.dir.join("ctx_a.ctx"), image).unwrap();
        writer.cycle_with(usize::MAX).await.unwrap();
    }
    assert_ne!(shipped_key(&writer.bucket, "ctx_a.ctx").await, first);
}

#[tokio::test]
async fn a_generation_shipped_before_1277_still_restores() {
    let dir = scratch_dir("pre-1277");
    let bucket = scratch_dir("pre-1277-bucket");
    let state = state_for(&dir);
    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    let store: Arc<dyn ObjectStore> =
        Arc::new(object_store::local::LocalFileSystem::new_with_prefix(&bucket).unwrap());
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let mut shipper = claimed_dyn(Arc::clone(&store), &dir, &state, &progress).await;
    shipper.cycle().await.unwrap();
    test_support::rewrite_as_a_pre_1277_generation(&bucket, 1);

    let out = scratch_dir("pre-1277-out");
    restore_into(store.as_ref(), &StorePath::default(), &out)
        .await
        .unwrap();
    assert_eq!(contents(&out), contents(&dir));
    for dir in [dir, bucket, out] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Delegates everything to `inner` except reads of one specific key,
/// which always answer a non-`NotFound` error — the shape
/// `newest_complete_generation`'s `head()` check on the newest
/// candidate generation must fail loudly on rather than silently
/// falling back to an older, possibly-complete generation (#616 item
/// 5). `head()`'s default implementation routes through `get_opts`
/// (see `object_store::ObjectStore::head`), so overriding `get_opts`
/// alone is enough to reach it.
#[derive(Debug)]
struct GetFailsOnStore {
    inner: Arc<dyn ObjectStore>,
    fails_on: StorePath,
}

impl std::fmt::Display for GetFailsOnStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GetFailsOnStore({})", self.inner)
    }
}

#[async_trait::async_trait]
impl ObjectStore for GetFailsOnStore {
    async fn put_opts(
        &self,
        location: &StorePath,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &StorePath,
        opts: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &StorePath,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        if *location == self.fails_on {
            return Err(injected("get"));
        }
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: futures_util::stream::BoxStream<'static, object_store::Result<StorePath>>,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<StorePath>> {
        self.inner.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&StorePath>,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
    {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&StorePath>,
    ) -> object_store::Result<object_store::ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &StorePath,
        to: &StorePath,
        options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

/// Delegates everything to `inner`, except `put_opts` on one specific
/// key: that FIRST call signals `started`, then blocks on `release`
/// before proceeding — a deterministic window for a test to inject a
/// competing write through the unwrapped store before this call's own
/// `put_opts` actually lands, without relying on non-deterministic
/// task-scheduling luck to force a real race.
#[derive(Debug)]
struct PausingStore {
    inner: Arc<dyn ObjectStore>,
    pause_on: StorePath,
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl std::fmt::Display for PausingStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PausingStore({})", self.inner)
    }
}

#[async_trait::async_trait]
impl ObjectStore for PausingStore {
    async fn put_opts(
        &self,
        location: &StorePath,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<object_store::PutResult> {
        if *location == self.pause_on {
            self.started.notify_one();
            self.release.notified().await;
        }
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &StorePath,
        opts: object_store::PutMultipartOptions,
    ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &StorePath,
        options: object_store::GetOptions,
    ) -> object_store::Result<object_store::GetResult> {
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: futures_util::stream::BoxStream<'static, object_store::Result<StorePath>>,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<StorePath>> {
        self.inner.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&StorePath>,
    ) -> futures_util::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
    {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&StorePath>,
    ) -> object_store::Result<object_store::ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &StorePath,
        to: &StorePath,
        options: object_store::CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

#[tokio::test]
async fn claims_are_monotonic_and_a_race_converges_on_distinct_generations() {
    let dir = scratch_dir("claim");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());

    let first = claimed(&store, &dir, &state, &progress).await;
    let second = claimed(&store, &dir, &state, &progress).await;
    assert_eq!(first.claim.generation, 1);
    assert_eq!(
        second.claim.generation, 2,
        "a second claimant must outbid the first"
    );

    // Two claimants racing one generation: whoever loses the
    // conditional create bids one higher — both end up holding a
    // generation, and they are never equal.
    let (a, b) = tokio::join!(
        claimed(&store, &dir, &state, &progress),
        claimed(&store, &dir, &state, &progress),
    );
    assert_ne!(a.claim.generation, b.claim.generation);
    assert!(a.claim.generation > 2 && b.claim.generation > 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn ships_files_and_lane_segments_and_restore_round_trips() {
    let dir = scratch_dir("roundtrip");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());

    // A hand-laid family: an image stand-in and a real WAL written
    // by the real appender. The shipper reads the directory, not
    // the registry, so files are the whole fixture.
    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    std::fs::write(dir.join("ctx_a.meta.json"), b"{}").unwrap();
    let wal_path = dir.join("ctx_a.wal.jsonl");
    wal::append_batch(&wal_path, 1, &[associate("a"), associate("b")]).unwrap();

    let mut shipper = claimed(&store, &dir, &state, &progress).await;
    assert!(
        shipper.cycle().await.unwrap(),
        "first cycle ships the baseline"
    );

    let names = object_names(&store).await;
    assert!(
        names.contains(&"fence/00000000000000000001".to_string()),
        "{names:?}"
    );
    assert!(names.contains(&"gen-00000000000000000001/complete".to_string()));
    assert!(
        names.contains(&shipped_key(&store, "ctx_a.ctx").await),
        "{names:?}"
    );
    assert!(
        names.contains(
            &"gen-00000000000000000001/wal/ctx_a.wal.jsonl/0000000000-0000000000.jsonl".to_string()
        ),
        "{names:?}"
    );

    // A quiet cycle ships nothing and stays quiet.
    assert!(!shipper.cycle().await.unwrap());

    // More appends become the next segment of the same series.
    wal::append_batch(&wal_path, 3, &[associate("c")]).unwrap();
    assert!(shipper.cycle().await.unwrap());
    let segment = read_object(
        &store,
        "gen-00000000000000000001/wal/ctx_a.wal.jsonl/0000000000-0000000001.jsonl",
    )
    .await;
    assert!(segment.ends_with(b"\n"));

    // The concatenated segments are byte-identical to the local
    // log — the restore-equivalence property at its smallest.
    let restored_dir = scratch_dir("roundtrip-out");
    let report = restore_into(
        store.as_ref() as &dyn ObjectStore,
        &StorePath::default(),
        &restored_dir,
    )
    .await
    .unwrap();
    assert_eq!(report.generation, 1);
    assert_eq!(report.lanes, 1);
    assert_eq!(report.records, 3);
    assert_eq!(
        std::fs::read(restored_dir.join("ctx_a.wal.jsonl")).unwrap(),
        std::fs::read(&wal_path).unwrap(),
    );
    assert_eq!(
        std::fs::read(restored_dir.join("ctx_a.ctx")).unwrap(),
        b"image-v1"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&restored_dir);
}

#[tokio::test]
async fn a_reset_lane_restarts_its_series_behind_a_fresh_parent_snapshot() {
    let dir = scratch_dir("series");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());

    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    let wal_path = dir.join("ctx_a.wal.jsonl");
    wal::append_batch(&wal_path, 1, &[associate("a"), associate("b")]).unwrap();

    let mut shipper = claimed(&store, &dir, &state, &progress).await;
    shipper.cycle().await.unwrap();

    // The flush shape: a fresh image lands, the log resets, new
    // appends continue at higher seqs.
    std::fs::write(dir.join("ctx_a.ctx"), b"image-v2-covers-seq-2").unwrap();
    wal::reset(&wal_path).unwrap();
    wal::append_batch(&wal_path, 3, &[associate("c")]).unwrap();
    shipper.cycle().await.unwrap();

    let names = object_names(&store).await;
    assert!(
        names.contains(
            &"gen-00000000000000000001/wal/ctx_a.wal.jsonl/0000000001-0000000000.jsonl".to_string()
        ),
        "series must restart after a reset: {names:?}"
    );
    // The restored lane is exactly the new series — the old
    // series' records are covered by the (also restored) parent.
    let restored_dir = scratch_dir("series-out");
    restore_into(
        store.as_ref() as &dyn ObjectStore,
        &StorePath::default(),
        &restored_dir,
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read(restored_dir.join("ctx_a.wal.jsonl")).unwrap(),
        std::fs::read(&wal_path).unwrap(),
    );
    assert_eq!(
        std::fs::read(restored_dir.join("ctx_a.ctx")).unwrap(),
        b"image-v2-covers-seq-2",
        "the parent snapshot must ship before (and so survive into) the new series"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&restored_dir);
}

#[tokio::test]
async fn a_rewritten_prefix_diverges_the_lane_and_restarts_its_series() {
    let dir = scratch_dir("rewrite");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());

    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    let wal_path = dir.join("ctx_a.wal.jsonl");
    wal::append_batch(&wal_path, 1, &[associate("a"), associate("b")]).unwrap();

    let mut shipper = claimed(&store, &dir, &state, &progress).await;
    shipper.cycle().await.unwrap();

    // A rollback's shape: the file rewinds past the shipped
    // offset, then different bytes grow over the same offsets
    // (same seqs, different ops — the un-acknowledged batch was
    // replaced by the write that actually happened).
    wal::truncate_to(&wal_path, 0).unwrap();
    wal::append_batch(
        &wal_path,
        1,
        &[associate("x"), associate("y"), associate("z")],
    )
    .unwrap();
    shipper.cycle().await.unwrap();

    let restored_dir = scratch_dir("rewrite-out");
    restore_into(
        store.as_ref() as &dyn ObjectStore,
        &StorePath::default(),
        &restored_dir,
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read(restored_dir.join("ctx_a.wal.jsonl")).unwrap(),
        std::fs::read(&wal_path).unwrap(),
        "the restored lane must be the rewritten history, not the shipped-then-rolled-back one"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&restored_dir);
}

const PASSAGE_LOG: &str = "ctx_a.passages.wal.jsonl";
const PASSAGE_SNAPSHOT: &str = "ctx_a.passages.bin";

struct PassageWriter {
    dir: PathBuf,
    out_tag: String,
    bucket: Arc<InMemory>,
    shipper: Shipper,
    passages: crate::passages::PassageStore,
}

impl PassageWriter {
    async fn with_compacted_passage_shipped(tag: &str) -> Self {
        let dir = scratch_dir(tag);
        let passages = Self::load(&dir);
        store_passage(&passages, "first");
        passages.compact().unwrap();
        let bucket = Arc::new(InMemory::new());
        let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
        let mut shipper = claimed(&bucket, &dir, &state_for(&dir), &progress).await;
        shipper.cycle().await.unwrap();
        Self {
            out_tag: format!("{tag}-out"),
            dir,
            bucket,
            shipper,
            passages,
        }
    }

    fn load(dir: &FsPath) -> crate::passages::PassageStore {
        let legacy = dir.join("ctx_a.sources.json");
        let log = dir.join(PASSAGE_LOG);
        crate::passages::PassageStore::load(dir.join(PASSAGE_SNAPSHOT), &legacy, log, 0, true)
            .unwrap()
            .0
    }

    async fn restored_sources(&self) -> Vec<String> {
        let out = scratch_dir(&self.out_tag);
        restore_into(self.bucket.as_ref(), &StorePath::default(), &out)
            .await
            .unwrap();
        let sources = Self::load(&out).source_ids();
        let _ = std::fs::remove_dir_all(&out);
        sources
    }
}

impl Drop for PassageWriter {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn store_passage(passages: &crate::passages::PassageStore, source: &str) {
    let submission = crate::passages::PassageSubmission::plain("text");
    passages
        .store(BTreeMap::from([(source.to_string(), submission)]))
        .unwrap();
}

#[tokio::test]
async fn a_log_compacted_during_a_cycle_ships_behind_the_snapshot_that_covers_it() {
    let mut writer = PassageWriter::with_compacted_passage_shipped("compacted-mid-cycle").await;
    let scan = writer.shipper.scan().unwrap();
    store_passage(&writer.passages, "second");
    writer.passages.compact().unwrap();
    store_passage(&writer.passages, "third");
    writer.shipper.ship_scan(scan).await.unwrap();
    assert_eq!(
        writer.restored_sources().await,
        ["first", "second", "third"]
    );
}

#[tokio::test]
async fn a_log_whose_snapshot_was_deleted_during_a_cycle_waits_for_the_next_one() {
    let mut writer = PassageWriter::with_compacted_passage_shipped("snapshot-deleted").await;
    let scan = writer.shipper.scan().unwrap();
    store_passage(&writer.passages, "second");
    std::fs::remove_file(writer.dir.join(PASSAGE_SNAPSHOT)).unwrap();
    writer.shipper.ship_scan(scan).await.unwrap();
    assert_eq!(writer.restored_sources().await, ["first"]);

    std::fs::remove_file(writer.dir.join(PASSAGE_LOG)).unwrap();
    writer.shipper.cycle().await.unwrap();
    assert!(writer.restored_sources().await.is_empty());
}

#[tokio::test]
async fn a_context_recreated_during_a_cycle_never_ships_with_the_old_passages() {
    let mut writer = PassageWriter::with_compacted_passage_shipped("recreated-mid-cycle").await;
    let image = writer.dir.join("ctx_a.ctx");
    std::fs::write(&image, b"image-v1").unwrap();
    store_passage(&writer.passages, "second");
    writer.shipper.cycle().await.unwrap();

    std::fs::write(&image, b"image-v2").unwrap();
    let scan = writer.shipper.scan().unwrap();
    std::fs::remove_file(writer.dir.join(PASSAGE_SNAPSHOT)).unwrap();
    std::fs::remove_file(writer.dir.join(PASSAGE_LOG)).unwrap();
    std::fs::write(&image, b"image-of-the-new-context").unwrap();
    writer.passages = PassageWriter::load(&writer.dir);
    store_passage(&writer.passages, "reborn");
    writer.shipper.ship_scan(scan).await.unwrap();
    assert_eq!(writer.restored_sources().await, ["reborn"]);
}

#[tokio::test]
async fn a_log_scanned_before_its_image_waits_for_the_next_cycle() {
    let dir = scratch_dir("log-before-image");
    let log = dir.join("ctx_a.wal.jsonl");
    wal::append_batch(&log, 1, &[associate("first")]).unwrap();
    let bucket = Arc::new(InMemory::new());
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let mut shipper = claimed(&bucket, &dir, &state_for(&dir), &progress).await;
    let scan = shipper.scan().unwrap();
    std::fs::write(dir.join("ctx_a.meta.json"), br#"{"id":"ctx_a"}"#).unwrap();
    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    shipper.ship_scan(scan).await.unwrap();
    assert!(
        restored_contents(&bucket, "log-before-image-1")
            .await
            .is_empty()
    );

    shipper.cycle().await.unwrap();
    let restored = restored_contents(&bucket, "log-before-image-2").await;
    assert_eq!(restored, contents(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn a_log_whose_snapshot_cannot_be_inspected_fails_the_cycle() {
    let mut writer = PassageWriter::with_compacted_passage_shipped("snapshot-unreadable").await;
    store_passage(&writer.passages, "second");
    let snapshot = writer.dir.join(PASSAGE_SNAPSHOT);
    std::fs::remove_file(&snapshot).unwrap();
    std::os::unix::fs::symlink(&snapshot, &snapshot).unwrap();
    writer.shipper.cycle().await.unwrap_err();
    assert_eq!(writer.restored_sources().await, ["first"]);
}

#[tokio::test]
async fn a_newer_claim_fences_the_shipper_on_its_next_dirty_cycle() {
    let dir = scratch_dir("fence");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());

    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    let mut shipper = claimed(&store, &dir, &state, &progress).await;
    shipper.cycle().await.unwrap();

    // A second writer claims the bucket out from under us.
    let usurper = claimed(&store, &dir, &state, &progress).await;
    assert_eq!(usurper.claim.generation, 2);

    // An idle cycle stays quiet — deposition matters only when
    // there is something to ship.
    assert!(!shipper.cycle().await.unwrap());

    // A dirty cycle discovers the fence and fail-stops.
    std::fs::write(dir.join("ctx_a.ctx"), b"image-v2").unwrap();
    match shipper.cycle().await {
        Err(ShipError::Fenced { newer_generation }) => assert_eq!(newer_generation, 2),
        other => panic!("expected Fenced, got {other:?}"),
    }
    // Nothing of v2 leaked into the bucket.
    let names = object_names(&store).await;
    assert_eq!(
        names
            .into_iter()
            .filter(|name| name.contains("/files/"))
            .collect::<Vec<_>>(),
        ["gen-00000000000000000001/files/ctx_a.ctx/0000000000"]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_lane_deleted_between_the_scan_and_its_own_turn_ships_nothing_not_an_error() {
    let dir = scratch_dir("vanished-mid-cycle");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());

    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    let ctx_b_wal = dir.join("ctx_b.wal.jsonl");
    wal::append_batch(&ctx_b_wal, 1, &[associate("b")]).unwrap();

    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    // ctx_a.ctx's publish PUT: a `scan.changed` entry, which the
    // whole `scan.changed` loop finishes BEFORE the `scan.lanes` loop
    // (that reaches ctx_b's wal file) ever begins — a real `.await`
    // boundary a test can pause on, deterministically, unlike a race
    // WITHIN one `ship_lane` call (no `.await` between its own
    // `fs::metadata`/`fs::read` pair for a test to land in).
    let files_key = StorePath::from("gen-00000000000000000001/files/ctx_a.ctx/0000000000");
    let store: Arc<dyn ObjectStore> = Arc::new(PausingStore {
        inner: Arc::clone(&inner),
        pause_on: files_key,
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    });

    let dir2 = dir.clone();
    let state2 = state.clone();
    let progress2 = Arc::clone(&progress);
    let cycle_task = tokio::spawn(async move {
        let mut shipper = claimed_dyn(store, &dir2, &state2, &progress2).await;
        shipper.cycle().await
    });

    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("the paused put must start");
    std::fs::remove_file(&ctx_b_wal).unwrap();
    release.notify_one();

    let result = tokio::time::timeout(Duration::from_secs(5), cycle_task)
        .await
        .expect("must not hang")
        .unwrap();
    assert!(
        result.is_ok(),
        "a lane deleted between the directory scan and the lanes loop reaching its own \
         turn must ship as if nothing changed there, not fail the whole cycle: {result:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_vanished_family_is_retired_remotely_including_its_segments() {
    let dir = scratch_dir("retire");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());

    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    let wal_path = dir.join("ctx_a.wal.jsonl");
    wal::append_batch(&wal_path, 1, &[associate("a")]).unwrap();
    let mut shipper = claimed(&store, &dir, &state, &progress).await;
    shipper.cycle().await.unwrap();

    std::fs::remove_file(dir.join("ctx_a.ctx")).unwrap();
    std::fs::remove_file(&wal_path).unwrap();
    shipper.cycle().await.unwrap();

    let names = object_names(&store).await;
    assert!(
        !names.iter().any(|name| name.contains("ctx_a")),
        "every trace of the deleted family must leave the bucket: {names:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A retire whose remote delete fails transiently must leave the
/// name retryable — not silently orphan the object in the bucket.
#[tokio::test]
async fn a_failed_retire_delete_is_retried_not_orphaned() {
    let dir = scratch_dir("retire-flaky");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let inner = Arc::new(InMemory::new());
    let fail_deletes = Arc::new(Mutex::new(0usize));
    let store: Arc<dyn ObjectStore> = Arc::new(FlakyStore {
        fail_deletes: Arc::clone(&fail_deletes),
        ..FlakyStore::over(&inner)
    });

    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    let mut shipper = claimed_dyn(Arc::clone(&store), &dir, &state, &progress).await;
    shipper.cycle().await.unwrap();
    assert!(
        object_names(&inner)
            .await
            .iter()
            .any(|name| name.contains("ctx_a")),
        "the file must have shipped before this test deletes it locally"
    );

    std::fs::remove_file(dir.join("ctx_a.ctx")).unwrap();
    *fail_deletes.lock() = 1;
    shipper.cycle().await.unwrap();
    assert!(
        object_names(&inner)
            .await
            .iter()
            .any(|name| name.contains("ctx_a")),
        "the object must still be in the bucket after the failed delete"
    );

    shipper.last_failed_delete = None;
    shipper.cycle().await.unwrap();
    let names = object_names(&inner).await;
    assert!(
        !names.iter().any(|name| name.contains("ctx_a")),
        "the retry must finish retiring the object: {names:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_failed_lane_retire_delete_is_retried_not_orphaned() {
    let dir = scratch_dir("retire-lane-flaky");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let inner = Arc::new(InMemory::new());
    let fail_deletes = Arc::new(Mutex::new(0usize));
    let store: Arc<dyn ObjectStore> = Arc::new(FlakyStore {
        fail_deletes: Arc::clone(&fail_deletes),
        ..FlakyStore::over(&inner)
    });

    let wal_path = dir.join("ctx_a.wal.jsonl");
    wal::append_batch(&wal_path, 1, &[associate("a")]).unwrap();
    let mut shipper = claimed_dyn(Arc::clone(&store), &dir, &state, &progress).await;
    shipper.cycle().await.unwrap();
    assert!(
        object_names(&inner)
            .await
            .iter()
            .any(|name| name.contains("ctx_a")),
        "the lane must have shipped before this test deletes it locally"
    );

    std::fs::remove_file(&wal_path).unwrap();
    *fail_deletes.lock() = 1;
    shipper.cycle().await.unwrap();
    assert!(
        object_names(&inner)
            .await
            .iter()
            .any(|name| name.contains("ctx_a")),
        "the lane's segments must still be in the bucket after the failed delete"
    );

    shipper.last_failed_delete = None;
    shipper.cycle().await.unwrap();
    let names = object_names(&inner).await;
    assert!(
        !names.iter().any(|name| name.contains("ctx_a")),
        "the retry must finish retiring the lane: {names:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A `put_manifest` that fails on its own — every file/lane upload
/// in the cycle already succeeded — must not go unretried. Before
/// the fix, the retry condition was `shipped` (this cycle's own
/// upload activity), which a `context` deletion clears from
/// `self.files`/`self.lanes` before the next cycle even looks —
/// so a manifest describing already-deleted objects would stand
/// forever once the server went idle.
#[tokio::test]
async fn a_failed_manifest_put_is_retried_on_the_next_idle_cycle() {
    let dir = scratch_dir("manifest-flaky");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let inner = Arc::new(InMemory::new());
    let fail_puts = Arc::new(Mutex::new(0usize));
    let store: Arc<dyn ObjectStore> = Arc::new(FlakyStore {
        fail_puts: Arc::clone(&fail_puts),
        ..FlakyStore::over(&inner)
    });

    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    let mut shipper = claimed_dyn(Arc::clone(&store), &dir, &state, &progress).await;
    shipper.cycle().await.unwrap();
    assert!(
        !read_object(&inner, "gen-00000000000000000001/complete")
            .await
            .is_empty(),
        "the baseline manifest must land on the first cycle"
    );

    std::fs::remove_file(dir.join("ctx_a.ctx")).unwrap();
    *fail_puts.lock() = 1;
    let error = shipper.cycle().await.unwrap_err();
    assert!(matches!(error, ShipError::Io(_)), "{error}");
    assert!(
        object_names(&inner)
            .await
            .contains(&shipped_key(&inner, "ctx_a.ctx").await),
        "an object the bucket's manifest still names must stay"
    );
    let stale = read_object(&inner, "gen-00000000000000000001/complete").await;
    let stale: Manifest = serde_json::from_slice(&stale).unwrap();
    assert!(
        stale.files.contains_key("ctx_a.ctx"),
        "the manifest is still the pre-retire one: {stale:?}"
    );

    // Nothing local changed, so an old (buggy) `shipped`-only gate
    // would see this cycle as having nothing to do and skip the
    // manifest PUT forever. The fix must retry it here.
    shipper.cycle().await.unwrap();
    let fresh = read_object(&inner, "gen-00000000000000000001/complete").await;
    let fresh: Manifest = serde_json::from_slice(&fresh).unwrap();
    assert!(
        !fresh.files.contains_key("ctx_a.ctx"),
        "the manifest must catch up to the retire on the very next cycle: {fresh:?}"
    );
    assert!(
        !object_names(&inner)
            .await
            .iter()
            .any(|name| name.contains("ctx_a")),
        "once no manifest names the object, it must go"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A deployment-shaped store failure (revoked credentials) must reach
/// the caller as `ShipError::Permanent`, not the generic `Io` every
/// other injected failure in this module produces — that distinction
/// is the whole fix (#616 item 1): a `handle::spawn` that only ever
/// sees `Io` cannot tell "the network blipped" from "this will never
/// succeed again without operator action".
#[tokio::test]
async fn a_permission_denied_upload_classifies_as_a_permanent_ship_error() {
    let dir = scratch_dir("permission-denied");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let inner = Arc::new(InMemory::new());
    let fail_puts_permanently = Arc::new(Mutex::new(false));
    let store: Arc<dyn ObjectStore> = Arc::new(FlakyStore {
        fail_puts_permanently: Arc::clone(&fail_puts_permanently),
        ..FlakyStore::over(&inner)
    });

    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    let mut shipper = claimed_dyn(Arc::clone(&store), &dir, &state, &progress).await;
    *fail_puts_permanently.lock() = true;
    let error = shipper.cycle().await.unwrap_err();
    assert!(
        matches!(error, ShipError::Permanent(_)),
        "a PermissionDenied upload must classify as Permanent, got: {error}"
    );

    // Unlike a transient failure, this does not spontaneously heal —
    // the very next cycle hits the same wall, still classified the
    // same way (no accidental one-shot "permanent" that quietly
    // reverts to Io on retry).
    let error = shipper.cycle().await.unwrap_err();
    assert!(matches!(error, ShipError::Permanent(_)), "{error}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn restore_refuses_a_gapped_segment_run() {
    let dir = scratch_dir("gap");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());

    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    let wal_path = dir.join("ctx_a.wal.jsonl");
    let mut shipper = claimed(&store, &dir, &state, &progress).await;
    for seq in 1..=3u64 {
        wal::append_batch(&wal_path, seq, &[associate("a")]).unwrap();
        shipper.cycle().await.unwrap();
    }
    (store.as_ref() as &dyn ObjectStore)
        .delete(
            &StorePath::parse(
                "gen-00000000000000000001/wal/ctx_a.wal.jsonl/0000000000-0000000001.jsonl",
            )
            .unwrap(),
        )
        .await
        .unwrap();

    let restored_dir = scratch_dir("gap-out");
    let error = restore_into(
        store.as_ref() as &dyn ObjectStore,
        &StorePath::default(),
        &restored_dir,
    )
    .await
    .expect_err("a hole in the segment run holds acknowledged writes — refuse");
    assert!(error.to_string().contains("segment"), "{error}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&restored_dir);
}

#[tokio::test]
async fn restore_picks_the_newest_complete_generation_not_the_newest_claim() {
    let dir = scratch_dir("newest");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());

    std::fs::write(dir.join("ctx_a.ctx"), b"gen1-image").unwrap();
    let mut shipper = claimed(&store, &dir, &state, &progress).await;
    shipper.cycle().await.unwrap();

    // A second claimant exists but never finished its baseline —
    // its generation must not shadow the restorable one.
    let _mid_claim = claimed(&store, &dir, &state, &progress).await;

    let restored_dir = scratch_dir("newest-out");
    let report = restore_into(
        store.as_ref() as &dyn ObjectStore,
        &StorePath::default(),
        &restored_dir,
    )
    .await
    .unwrap();
    assert_eq!(report.generation, 1);
    assert_eq!(
        std::fs::read(restored_dir.join("ctx_a.ctx")).unwrap(),
        b"gen1-image"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&restored_dir);
}

/// The fail-loud counterpart to the test above (#616 item 5): a
/// genuine store error while checking the NEWEST candidate generation
/// must propagate immediately, not be swallowed the way `NotFound`
/// is — falling back to an older, possibly-complete generation on ANY
/// store error would risk restoring stale data while believing the
/// newest generation was simply never shipped, when the bucket may in
/// fact be unreachable or the object corrupt in a way `NotFound`
/// never means.
#[tokio::test]
async fn newest_complete_generation_fails_loudly_rather_than_falling_back_past_a_store_error() {
    let dir = scratch_dir("newest-store-error");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let inner = Arc::new(InMemory::new());

    // Generation 1: a real, complete baseline.
    std::fs::write(dir.join("ctx_a.ctx"), b"gen1-image").unwrap();
    let mut first = claimed(&inner, &dir, &state, &progress).await;
    first.cycle().await.unwrap();
    assert_eq!(first.claim.generation, 1);

    // Generation 2: claimed but never shipped — ordinarily its
    // missing complete marker would make `newest_complete_generation`
    // skip it and fall back to generation 1 (the test above pins
    // exactly that). Here the store is wrapped so reading THAT marker
    // answers a real error instead of the natural `NotFound`.
    let second = claimed(&inner, &dir, &state, &progress).await;
    assert_eq!(second.claim.generation, 2);
    let marker = StorePath::parse("gen-00000000000000000002/complete").unwrap();
    let wrapped: Arc<dyn ObjectStore> = Arc::new(GetFailsOnStore {
        inner: Arc::clone(&inner) as Arc<dyn ObjectStore>,
        fails_on: marker,
    });

    let error = newest_complete_generation(wrapped.as_ref(), &StorePath::default())
        .await
        .unwrap_err();
    assert_ne!(
        error.kind(),
        io::ErrorKind::NotFound,
        "a genuine store error must not be reported as simply not-shipped-yet: {error}"
    );
    assert!(
        error.to_string().contains("checking generation 2"),
        "{error}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `run`'s exit-code contract (#616 item 3): a usage mistake in the
/// URL is exit 2, a store that refuses to open is exit 1 — end to end
/// through the real CLI entry point, not just `open_store` in
/// isolation.
#[test]
fn run_maps_a_usage_mistake_and_a_rejected_store_to_different_exit_codes() {
    let out = scratch_dir("run-exit-codes-out");

    let usage_code = run(&[
        "--out".to_string(),
        out.display().to_string(),
        "not a url at all".to_string(),
    ]);
    assert_eq!(usage_code, 2, "a malformed URL must be a usage error");

    let _env = crate::ship::test_support::ScrubbedAzureEnv::new();
    let rejected_code = run(&[
        "--out".to_string(),
        out.display().to_string(),
        "az://some-bucket".to_string(),
    ]);
    assert_eq!(
        rejected_code, 1,
        "a well-formed URL the store refuses to open must be bucket-unusable, not a usage error"
    );

    let _ = std::fs::remove_dir_all(&out);
}

/// #618: an unrecognized flag must refuse as a usage error naming the
/// flag, DURING ARGUMENT PARSING — before `--out`'s directory is ever
/// touched. A dash-prefixed string can never parse as a URL either, so
/// a mutant that disables this guard and lets the flag fall through to
/// the positional arm still ultimately fails with the same usage exit
/// code (2) once `open_store` rejects it as malformed — the exit code
/// alone cannot distinguish the two. Whether `--out`'s directory got
/// CREATED can: `open_store` runs well after `create_dir_all`, so only
/// the buggy, later failure leaves it behind.
#[test]
fn run_refuses_an_unrecognized_flag_before_touching_out() {
    let out = std::env::temp_dir().join(format!(
        "taguru-run-unknown-flag-out-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&out);
    let code = run(&[
        "--out".to_string(),
        out.display().to_string(),
        "--bogus".to_string(),
    ]);
    assert_eq!(code, 2, "an unrecognized flag must be a usage error");
    assert!(
        !out.exists(),
        "an unrecognized flag must be refused during argument parsing, before --out's \
         directory is created"
    );
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn allows_reset_defers_until_shipped_and_caps_the_deferral() {
    let progress = ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES);
    let log = FsPath::new("/data/x.wal.jsonl");

    // Nothing shipped yet: defer (the shipper will get there).
    assert!(!progress.allows_reset(log, Incarnation::default(), 5, 1024));
    // Shipped past the watermark: reset freely.
    progress.note_shipped(log, Incarnation::default(), 5);
    assert!(progress.allows_reset(log, Incarnation::default(), 5, 1024));
    assert!(!progress.allows_reset(log, Incarnation::default(), 9, 1024));
    // Past the deferral budget the reset proceeds regardless — a
    // dead bucket must never walk the log into its cap.
    assert!(progress.allows_reset(log, Incarnation::default(), 9, DEFAULT_DEFER_CAP_BYTES));
    // A forgotten lane defers again from scratch.
    progress.forget(log);
    assert!(!progress.allows_reset(log, Incarnation::default(), 1, 0));
    // A zero watermark has nothing to lose.
    assert!(progress.allows_reset(log, Incarnation::default(), 0, 0));
}

#[tokio::test]
async fn the_manifest_records_every_shipped_extent_and_restore_verifies_it() {
    let dir = scratch_dir("manifest");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());

    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    let wal_path = dir.join("ctx_a.wal.jsonl");
    wal::append_batch(&wal_path, 1, &[associate("a")]).unwrap();
    let mut shipper = claimed(&store, &dir, &state, &progress).await;
    shipper.cycle().await.unwrap();

    let manifest: Manifest =
        serde_json::from_slice(&read_object(&store, "gen-00000000000000000001/complete").await)
            .expect("complete carries the manifest now");
    assert_eq!(manifest.generation, 1);
    let image = manifest
        .files
        .get("ctx_a.ctx")
        .expect("the image is listed");
    assert_eq!(image.len, 8);
    assert_eq!(image.crc, crate::crc32c::crc32c(b"image-v1"));
    let wal_bytes = std::fs::read(&wal_path).unwrap();
    let lane = manifest
        .lanes
        .get("ctx_a.wal.jsonl")
        .expect("the lane is listed");
    assert_eq!((lane.series, lane.segments, lane.seq), (0, 1, 1));
    assert_eq!(lane.len, wal_bytes.len() as u64);
    assert_eq!(lane.crc, crate::crc32c::crc32c(&wal_bytes));

    // Tampered bytes no longer restore quietly: the manifest CRC
    // refuses them by name.
    (store.as_ref() as &dyn ObjectStore)
        .put(
            &StorePath::from(shipped_key(&store, "ctx_a.ctx").await),
            PutPayload::from(b"tampered".to_vec()),
        )
        .await
        .unwrap();
    let restored_dir = scratch_dir("manifest-out");
    let error = restore_into(
        store.as_ref() as &dyn ObjectStore,
        &StorePath::default(),
        &restored_dir,
    )
    .await
    .expect_err("bytes that contradict the manifest must refuse");
    assert!(error.to_string().contains("manifest"), "{error}");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&restored_dir);
}

/// A manifest is bucket data, not the writer's own local state —
/// bucket-write access lets an attacker add a file entry under a
/// name like `"../escaped.txt"`, with the CRC computed over their
/// own uploaded bytes (so [`verify_file_bytes`] alone would pass
/// it). Restore must refuse the whole manifest before ever
/// `out.join`-ing that name, not just refuse the content mismatch.
#[tokio::test]
async fn restore_refuses_a_manifest_naming_a_path_outside_the_target_directory() {
    let dir = scratch_dir("manifest-traversal");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());

    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    let mut shipper = claimed(&store, &dir, &state, &progress).await;
    shipper.cycle().await.unwrap();

    // Tamper with the manifest itself, not just an object's bytes:
    // add an entry naming a path outside the restore target, with
    // its CRC computed over the attacker's own payload so content
    // verification alone would accept it.
    let generation_root = gen_root(&StorePath::default(), 1);
    let traversal_name = "../taguru-test-escaped-payload.txt";
    let payload = b"hijacked!".to_vec();
    let key = generation_root.clone().join("files").join(traversal_name);
    (store.as_ref() as &dyn ObjectStore)
        .put(&key, PutPayload::from(payload.clone()))
        .await
        .unwrap();
    let bytes = read_object(&store, "gen-00000000000000000001/complete").await;
    let mut manifest: Manifest = serde_json::from_slice(&bytes).unwrap();
    manifest
        .files
        .insert(traversal_name.to_string(), ManifestFile::of(&payload));
    (store.as_ref() as &dyn ObjectStore)
        .put(
            &generation_root.clone().join(COMPLETE_MARKER),
            PutPayload::from(serde_json::to_vec(&manifest).unwrap()),
        )
        .await
        .unwrap();

    let restored_dir = scratch_dir("manifest-traversal-out");
    let escape_target = restored_dir
        .parent()
        .expect("scratch dirs always have a parent")
        .join("taguru-test-escaped-payload.txt");
    let _ = std::fs::remove_file(&escape_target);
    let error = restore_into(
        store.as_ref() as &dyn ObjectStore,
        &StorePath::default(),
        &restored_dir,
    )
    .await
    .expect_err("a manifest naming a path outside the target must refuse");
    assert!(
        error.to_string().contains("not a safe file name"),
        "{error}"
    );
    assert!(
        !escape_target.exists(),
        "the traversal name must never be written outside the restore target"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&restored_dir);
    let _ = std::fs::remove_file(&escape_target);
}

/// A manifest naming the SAME entry as both a file and a lane must
/// refuse, not let one silently clobber the other's already-restored
/// bytes (issue #638 review): never produced by a real shipper (files
/// and lanes are named from disjoint suffixes), so this is bucket rot
/// or tampering, exactly the posture `safe_manifest_name` exists for.
#[tokio::test]
async fn restore_refuses_a_manifest_naming_the_same_entry_as_a_file_and_a_lane() {
    let dir = scratch_dir("manifest-file-lane-collision");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());

    std::fs::write(dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    let wal_path = dir.join("ctx_a.wal.jsonl");
    wal::append_batch(&wal_path, 1, &[associate("a")]).unwrap();
    let mut shipper = claimed(&store, &dir, &state, &progress).await;
    shipper.cycle().await.unwrap();

    // Tamper the manifest: insert a FILES entry under the same name as
    // the already-shipped LANE — a real CRC over an arbitrary payload,
    // so content verification alone would accept it.
    let generation_root = gen_root(&StorePath::default(), 1);
    let colliding_name = "ctx_a.wal.jsonl";
    let payload = b"clobbered!".to_vec();
    let key = generation_root.clone().join("files").join(colliding_name);
    (store.as_ref() as &dyn ObjectStore)
        .put(&key, PutPayload::from(payload.clone()))
        .await
        .unwrap();
    let bytes = read_object(&store, "gen-00000000000000000001/complete").await;
    let mut manifest: Manifest = serde_json::from_slice(&bytes).unwrap();
    assert!(
        manifest.lanes.contains_key(colliding_name),
        "the fixture must already ship this name as a lane: {manifest:?}"
    );
    manifest
        .files
        .insert(colliding_name.to_string(), ManifestFile::of(&payload));
    (store.as_ref() as &dyn ObjectStore)
        .put(
            &generation_root.clone().join(COMPLETE_MARKER),
            PutPayload::from(serde_json::to_vec(&manifest).unwrap()),
        )
        .await
        .unwrap();

    let restored_dir = scratch_dir("manifest-file-lane-collision-out");
    let error = restore_into(
        store.as_ref() as &dyn ObjectStore,
        &StorePath::default(),
        &restored_dir,
    )
    .await
    .expect_err("a name that is both a file and a lane must refuse");
    assert!(
        error.to_string().contains("both a file and a lane"),
        "{error}"
    );

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&restored_dir);
}

#[tokio::test]
async fn a_claim_is_recorded_locally_and_liveness_markers_land() {
    let dir = scratch_dir("liveness");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());

    let mut shipper = claimed(&store, &dir, &state, &progress).await;
    let record = read_replication_record(&dir)
        .unwrap()
        .expect("the claim writes the record");
    assert_eq!(record.claimed_generation, Some(1));
    assert_eq!(record.url, "mem://test");
    assert!(record.hydrated_from.is_none());

    shipper.cycle().await.unwrap();
    let names = object_names(&store).await;
    assert!(
        names.contains(&"gen-00000000000000000001/heartbeat".to_string()),
        "the first cycle beats: {names:?}"
    );
    assert!(
        !names.iter().any(|name| name.contains(REPLICATION_RECORD)),
        "the local record must never ship: {names:?}"
    );

    shipper.retire_generation().await;
    assert!(
        object_names(&store)
            .await
            .contains(&"gen-00000000000000000001/retired".to_string())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn classification_and_lane_parents_agree_with_the_family_layout() {
    assert_eq!(classify(".taguru.lock"), EntryKind::Skip);
    assert_eq!(classify(REPLICATION_RECORD), EntryKind::Skip);
    assert_eq!(classify("x.ctx.tmp42"), EntryKind::Skip);
    // The shape `storage::staging_path` actually builds — a flush
    // racing a ship cycle leaves exactly this beside x.ctx.
    assert_eq!(classify("x.tmp72943-9"), EntryKind::Skip);
    assert_eq!(classify("x.meta.tmp72943-10"), EntryKind::Skip);
    // A name that only WEARS a tmp-ish suffix still ships.
    assert_eq!(classify("x.tmp"), EntryKind::Published);
    assert_eq!(classify("x.ctx"), EntryKind::Published);
    assert_eq!(classify("x.meta.json"), EntryKind::Published);
    assert_eq!(classify("x.wal.jsonl"), EntryKind::LogLane);
    assert_eq!(classify("x.passages.wal.jsonl"), EntryKind::LogLane);
    assert_eq!(classify("oauth.json"), EntryKind::Published);
    assert_eq!(classify("x.deleted"), EntryKind::Published);
    assert_eq!(classify("x.hydrating"), EntryKind::Skip);

    assert_eq!(parent_snapshot_of("x.wal.jsonl").unwrap(), "x.ctx");
    assert_eq!(
        parent_snapshot_of("x.passages.wal.jsonl").unwrap(),
        "x.passages.bin"
    );
    assert_eq!(parent_snapshot_of("x.ctx"), None);
}

/// #638 review: `newest_seq` pinned directly, on the exact input
/// shapes `ship_lane` actually passes it (complete lines, or complete
/// lines followed by a torn tail — never a lone line with no trailing
/// newline at all, which `ship_lane` only ever reads as part of a
/// larger buffer that already ends `\n`-terminated up to the last
/// complete record).
#[test]
fn newest_seq_reports_the_highest_seq_among_complete_lines() {
    assert_eq!(newest_seq(b""), None);
    assert_eq!(newest_seq(b"{\"seq\":1}\n"), Some(1));
    assert_eq!(newest_seq(b"{\"seq\":1}\n{\"seq\":2}\n"), Some(2));
    // A torn tail (no trailing newline) is ignored, same as
    // `shippable_records`'s own trailing-segment-pop.
    assert_eq!(newest_seq(b"{\"seq\":1}\n{\"seq\":2}\n{\"seq\":3"), Some(2));
}

/// #618: a `.taguru.replication` record that exists but cannot be
/// parsed must surface as an error, never silently treated as absent
/// — `prepare`/`prepare_replica` both refuse to boot on it rather than
/// risk forking the lineage. A directory in place of the file is an
/// easy, portable way to make the read fail with something other than
/// `NotFound`.
#[test]
fn a_corrupt_replication_record_is_an_error_not_a_missing_one() {
    let dir = scratch_dir("corrupt-replication-record");
    std::fs::create_dir(dir.join(REPLICATION_RECORD)).unwrap();
    let error = read_replication_record(&dir)
        .expect_err("a directory in place of the record must not read as 'never written'");
    assert_ne!(error.kind(), io::ErrorKind::NotFound, "{error}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// #618: `Shipper::claim`'s retry loop must land on a generation past
/// one taken between its own `newest_fence` read and its own
/// `put_opts` — not loop forever on the same number. Forced
/// deterministically (no reliance on real task-scheduling luck): a
/// wrapper store pauses THIS claim's very first `put_opts` attempt
/// until the test has stolen that exact generation out from under it
/// via a raw write through the unwrapped store.
#[tokio::test]
async fn a_claim_retries_past_a_generation_taken_between_its_check_and_its_write() {
    let dir = scratch_dir("claim-retry-race");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let target = fence_key(&StorePath::default(), 1);
    let store: Arc<dyn ObjectStore> = Arc::new(PausingStore {
        inner: Arc::clone(&inner),
        pause_on: target.clone(),
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    });

    let dir2 = dir.clone();
    let state2 = state.clone();
    let progress2 = Arc::clone(&progress);
    let claim_task =
        tokio::spawn(async move { claimed_dyn(store, &dir2, &state2, &progress2).await });

    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("the paused put must start");
    inner
        .put_opts(
            &target,
            PutPayload::from(Vec::new()),
            PutOptions::from(PutMode::Create),
        )
        .await
        .expect("stealing generation 1 out from under the paused claim");
    release.notify_one();

    // Bounded, not `claim_task.await` bare: a retry that never
    // advances past the stolen generation loops forever bidding the
    // same taken number — this must fail fast, not hang the suite.
    let shipper = tokio::time::timeout(Duration::from_secs(5), claim_task)
        .await
        .expect("a claim retrying past a taken generation must not loop forever")
        .unwrap();
    assert_eq!(
        shipper.claim.generation, 2,
        "a generation taken between the check and this claim's own write must be \
         retried past, not looped on forever"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// #618: the replication record's `hydrated_from` carries forward only
/// when the EXISTING record names the SAME bucket url this claim is
/// against — a directory whose record predates a re-pointed bucket
/// must not inherit a generation number that means nothing there.
#[tokio::test]
async fn a_claim_carries_hydrated_from_forward_only_for_the_same_bucket_url() {
    let dir = scratch_dir("claim-hydrated-from");
    write_replication_record(
        &dir,
        &ReplicationRecord {
            url: "mem://test".to_string(),
            claimed_generation: None,
            claim_id: None,
            claims_since: None,
            hydrated_from: Some(5),
            hydrated_manifest: ManifestFile::of(b"as hydrated").sha256,
            hydration_landed: true,
            pending_claim: None,
        },
    )
    .unwrap();
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());

    // `claimed()` always claims against "mem://test" — the same url
    // the pre-seeded record above names.
    claimed(&store, &dir, &state, &progress).await;
    let record = read_replication_record(&dir).unwrap().unwrap();
    assert_eq!(
        record.hydrated_from,
        Some(5),
        "a claim against the SAME bucket must carry the prior hydrated_from forward"
    );
    assert_eq!(
        record.hydrated_manifest,
        ManifestFile::of(b"as hydrated").sha256
    );
    assert!(record.hydration_landed);
    let _ = std::fs::remove_dir_all(&dir);

    // The other half of the `record.url == url` filter: a directory
    // whose EXISTING record names a DIFFERENT bucket must not inherit
    // a generation number that means nothing there — removing the
    // filter (or inverting it) would still pass the same-url assertion
    // above, so this is the branch that actually pins the condition.
    let other_dir = scratch_dir("claim-hydrated-from-different-url");
    write_replication_record(
        &other_dir,
        &ReplicationRecord {
            url: "mem://a-different-bucket".to_string(),
            claimed_generation: None,
            claim_id: None,
            claims_since: None,
            hydrated_from: Some(5),
            hydrated_manifest: ManifestFile::of(b"as hydrated").sha256,
            hydration_landed: true,
            pending_claim: None,
        },
    )
    .unwrap();
    let other_state = state_for(&other_dir);
    claimed(&store, &other_dir, &other_state, &progress).await;
    let other_record = read_replication_record(&other_dir).unwrap().unwrap();
    assert_eq!(
        other_record.hydrated_from, None,
        "a claim against a DIFFERENT bucket than the existing record names must not \
         inherit its hydrated_from"
    );
    assert_eq!(other_record.hydrated_manifest, None);
    assert!(!other_record.hydration_landed);
    let _ = std::fs::remove_dir_all(&other_dir);
}

#[tokio::test]
async fn a_claim_remembers_since_when_no_other_writer_claimed_in_between() {
    let dir = scratch_dir("claims-since");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());
    let claims_since = async || {
        claimed(&store, &dir, &state, &progress).await;
        let record = read_replication_record(&dir).unwrap().unwrap();
        (record.claimed_generation, record.claims_since)
    };

    assert_eq!(claims_since().await, (Some(1), Some(1)));
    assert_eq!(claims_since().await, (Some(2), Some(1)));

    let mut from_before_the_field = read_replication_record(&dir).unwrap().unwrap();
    from_before_the_field.claims_since = None;
    write_replication_record(&dir, &from_before_the_field).unwrap();
    assert_eq!(claims_since().await, (Some(3), Some(2)));

    (store.as_ref() as &dyn ObjectStore)
        .put(
            &fence_key(&StorePath::default(), 4),
            PutPayload::from_static(b"{}"),
        )
        .await
        .unwrap();
    assert_eq!(claims_since().await, (Some(5), Some(5)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_writer_overtaken_while_claiming_is_fenced_unless_told_to_take_over() {
    for take_over in [false, true] {
        let dir = scratch_dir("claim-overtaken");
        write_replication_record(
            &dir,
            &ReplicationRecord {
                url: "mem://test".to_string(),
                claimed_generation: Some(1),
                claim_id: None,
                claims_since: None,
                hydrated_from: None,
                hydrated_manifest: None,
                hydration_landed: false,
                pending_claim: None,
            },
        )
        .unwrap();
        let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let take = async |generation| {
            inner
                .put_opts(
                    &fence_key(&StorePath::default(), generation),
                    PutPayload::from(Vec::new()),
                    PutOptions::from(PutMode::Create),
                )
                .await
                .unwrap();
        };
        take(1).await;
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let claim = tokio::spawn(Shipper::claim(
            Arc::new(PausingStore {
                inner: Arc::clone(&inner),
                pause_on: fence_key(&StorePath::default(), 2),
                started: Arc::clone(&started),
                release: Arc::clone(&release),
            }),
            StorePath::default(),
            "mem://test".to_string(),
            dir.clone(),
            Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES)),
            state_for(&dir),
            None,
            take_over,
        ));
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        take(2).await;
        release.notify_one();

        let outcome = tokio::time::timeout(Duration::from_secs(5), claim)
            .await
            .unwrap()
            .unwrap();
        match outcome {
            Ok(shipper) => assert!(take_over && shipper.claim.generation == 3),
            Err(ShipError::Fenced { newer_generation }) => {
                assert!(!take_over && newer_generation == 2);
            }
            Err(error) => panic!("{error}"),
        }
        let newest = newest_fence(&inner, &StorePath::default()).await.unwrap();
        assert_eq!(newest.unwrap().generation, if take_over { 3 } else { 2 });
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn only_a_never_hydrated_writer_with_an_older_or_lost_claim_is_superseded() {
    for (claimed_generation, hydrated_from, claim_is_lost, superseded) in [
        (Some(1), None, false, true),
        (Some(2), None, false, false),
        (Some(2), None, true, true),
        (Some(3), None, true, false),
        (Some(1), Some(1), false, false),
        (Some(2), Some(1), true, false),
        (None, None, false, false),
    ] {
        let record = ReplicationRecord {
            url: "mem://test".to_string(),
            claimed_generation,
            claim_id: None,
            claims_since: None,
            hydrated_from,
            hydrated_manifest: None,
            hydration_landed: false,
            pending_claim: None,
        };
        assert_eq!(
            record.is_superseded_writer(2, claim_is_lost),
            superseded,
            "{record:?}"
        );
    }
}

async fn bid(
    store: Arc<dyn ObjectStore>,
    dir: &FsPath,
    state: &AppState,
) -> Result<Shipper, ShipError> {
    Shipper::claim(
        store,
        StorePath::default(),
        "mem://test".to_string(),
        dir.to_path_buf(),
        Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES)),
        state.clone(),
        None,
        false,
    )
    .await
}

#[tokio::test]
async fn a_writer_does_not_supersede_one_that_reached_its_number_in_a_recreated_bucket() {
    let dir = scratch_dir("number-reached");
    let other_dir = scratch_dir("number-reached-other");
    let state = state_for(&dir);
    let recreated: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    bid(Arc::new(InMemory::new()), &dir, &state).await.unwrap();
    bid(Arc::clone(&recreated), &other_dir, &state)
        .await
        .unwrap();

    assert!(matches!(
        bid(Arc::clone(&recreated), &dir, &state).await,
        Err(ShipError::Fenced {
            newer_generation: 1
        })
    ));
    let other = bid(recreated, &other_dir, &state).await.unwrap();
    assert_eq!(other.claim.generation, 2);
    for dir in [dir, other_dir] {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

async fn empty(bucket: &Arc<InMemory>) {
    for name in object_names(bucket).await {
        bucket.delete(&StorePath::from(name)).await.unwrap();
    }
}

async fn objects(bucket: &Arc<InMemory>) -> DirContents {
    let mut objects = DirContents::new();
    for name in object_names(bucket).await {
        let bytes = read_object(bucket, &name).await;
        objects.insert(name, bytes);
    }
    objects
}

async fn claimed_and_shipped_by_another_writer(bucket: &Arc<InMemory>, tag: &str) {
    let dir = scratch_dir(&format!("{tag}-other"));
    let mut other = shipper_of(&dir, FlakyStore::over(bucket)).await;
    std::fs::write(dir.join("ctx_other.ctx"), b"other").unwrap();
    assert!(other.cycle().await.unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_running_writer_whose_claim_is_gone_ships_nothing_more() {
    for (tag, restarts, another_claims) in [
        ("claim-gone-same-number", 0, true),
        ("claim-gone-lower-number", 1, true),
        ("claim-gone-emptied", 0, false),
    ] {
        for changed in [true, false] {
            let mut writer = RationedWriter::with_two_shipped_contexts(tag).await;
            for _ in 0..restarts {
                restarted(&mut writer).await;
                writer.shipper.cycle().await.unwrap();
            }
            empty(&writer.bucket).await;
            if another_claims {
                claimed_and_shipped_by_another_writer(&writer.bucket, tag).await;
            }
            let left_there = objects(&writer.bucket).await;

            if changed {
                writer.flush_a_and_delete_b();
            } else {
                writer.shipper.last_heartbeat = None;
            }
            let cycle = writer.shipper.cycle().await;

            assert_eq!(objects(&writer.bucket).await, left_there, "{tag} {changed}");
            assert!(
                matches!(cycle, Err(ShipError::ClaimLost { generation })
                    if generation == restarts + 1),
                "{tag} {changed}: {cycle:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_claim_lost_during_a_cycle_spares_the_other_writers_manifest_and_files() {
    let generation_root = gen_root(&StorePath::default(), 1);
    let complete = complete_key(&generation_root);
    let uploads_of_the_group = generation_root.join("files").join("0.group");
    let first_upload = uploads_of_the_group.clone().join("0000000000");
    let second_upload = uploads_of_the_group.join("0000000001");
    for (pause_on, spared, first_cycle_pauses) in [
        (&second_upload, &complete, false),
        (&complete, &first_upload, true),
    ] {
        let dirs = ["lost-midway", "lost-midway-other"].map(scratch_dir);
        let [dir, other_dir] = &dirs;
        let (state, other_state) = (state_for(dir), state_for(other_dir));
        let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
        let bucket = Arc::new(InMemory::new());
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let store = Arc::new(PausingStore {
            inner: Arc::clone(&bucket) as Arc<dyn ObjectStore>,
            pause_on: pause_on.clone(),
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        });
        let mut shipper = claimed_dyn(store, dir, &state, &progress).await;
        std::fs::write(dir.join("0.group"), b"{\"v\":1}").unwrap();
        if first_cycle_pauses {
            release.notify_one();
        }
        shipper.cycle().await.unwrap();
        if first_cycle_pauses {
            started.notified().await;
        }
        std::fs::write(dir.join("0.group"), b"{\"v\":2}").unwrap();
        let cycle = tokio::spawn(async move { shipper.cycle().await });
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("the paused upload starts");

        empty(&bucket).await;
        let mut other = claimed(&bucket, other_dir, &other_state, &progress).await;
        std::fs::write(other_dir.join("0.group"), b"{\"other\":1}").unwrap();
        other.cycle().await.unwrap();
        let left_there = read_object(&bucket, spared.as_ref()).await;
        release.notify_one();

        let cycle = cycle.await.unwrap();
        assert!(
            matches!(cycle, Err(ShipError::ClaimLost { generation: 1 })),
            "{pause_on}: {cycle:?}"
        );
        assert_eq!(read_object(&bucket, spared.as_ref()).await, left_there);
        for dir in dirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[tokio::test]
async fn a_writer_still_hydrating_ships_nothing_more_once_its_claim_is_gone() {
    let (store, dir, mut shipper) = shipper_with_undrained_hydration("undrained-lost").await;
    let log = dir.join("ctx_a.wal.jsonl");
    wal::append_batch(&log, 1, &[associate("a")]).unwrap();
    assert!(shipper.cycle().await.unwrap());

    empty(&store).await;
    wal::append_batch(&log, 2, &[associate("b"), associate("c")]).unwrap();

    let cycle = shipper.cycle().await;
    assert!(
        matches!(cycle, Err(ShipError::ClaimLost { generation: 2 })),
        "{cycle:?}"
    );
    let gauges = shipper.state.gauge_snapshot();
    let metrics = shipper.state.metrics().render_prometheus(&gauges);
    assert!(metrics.contains(&format!("{} 3\n", graph_lag("ctx_a"))));
    assert_eq!(object_names(&store).await, [""; 0]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_claim_that_cannot_be_read_is_not_taken_for_a_lost_one() {
    let revoked = object_store::Error::PermissionDenied {
        path: "fence".to_string(),
        source: "injected revoked credential".into(),
    };
    for (error, is_permanent) in [(injected("get"), false), (revoked, true)] {
        let mut writer = RationedWriter::with_two_shipped_contexts("claim-unreadable").await;
        let errors = writer.metric("taguru_replication_errors_total");
        writer.flush_a_and_delete_b();
        *writer.next_get_fails.lock() = Some(error);

        let failed = writer.shipper.cycle().await;
        assert!(
            match failed {
                Err(ShipError::Permanent(_)) => is_permanent,
                Err(ShipError::Io(_)) => !is_permanent,
                _ => false,
            },
            "{failed:?}"
        );
        assert_eq!(writer.metric("taguru_replication_errors_total"), errors + 1);

        assert!(writer.shipper.cycle().await.unwrap());
        let shipped = manifest_of(&writer.bucket, 1).await;
        assert!(!shipped.files.contains_key("ctx_b.ctx"));
    }
}

#[tokio::test]
async fn a_writer_whose_last_claim_was_recorded_without_its_id_ships() {
    let mut writer = RationedWriter::with_two_shipped_contexts("claim-without-id").await;
    let record = read_replication_record(&writer.dir).unwrap().unwrap();
    let of_an_older_version = ReplicationRecord {
        claim_id: None,
        ..record
    };
    write_replication_record(&writer.dir, &of_an_older_version).unwrap();
    let fence = fence_key(&StorePath::default(), 1);
    let body = br#"{"generation":1,"holder":"old","claimed_at_epoch_secs":1}"#;
    writer
        .bucket
        .put(&fence, PutPayload::from_static(body))
        .await
        .unwrap();

    restarted(&mut writer).await;

    for _ in 0..2 {
        writer.flush_a();
        assert!(writer.shipper.cycle().await.unwrap());
    }
}

#[tokio::test]
async fn a_generation_is_marked_only_while_the_claim_on_it_is_held() {
    for marker in [RETIRED_MARKER, HEARTBEAT_MARKER] {
        let writer = RationedWriter::with_two_shipped_contexts("marked").await;
        let store = Arc::clone(&writer.shipper_store);
        let claim = writer.shipper.claim.clone();
        let key = gen_root(&StorePath::default(), 1).join(marker);
        let mark = async || {
            let _ = writer.bucket.delete(&key).await;
            if marker == RETIRED_MARKER {
                writer.shipper.retire_generation().await;
            } else {
                let root = StorePath::default();
                let beat = beat_until_aborted(Arc::clone(&store), root, claim.clone());
                for _ in 0..100 {
                    tokio::task::yield_now().await;
                }
                beat.abort();
            }
            count_objects(&writer.bucket, key.as_ref()).await
        };

        assert_eq!(mark().await, 1, "{marker}");
        *writer.next_get_fails.lock() = Some(injected("get"));
        assert_eq!(mark().await, 0, "{marker}: the claim could not be read");
        empty(&writer.bucket).await;
        claimed_and_shipped_by_another_writer(&writer.bucket, "marked").await;
        assert_eq!(mark().await, 0, "{marker}: another writer's generation");
    }
}

#[tokio::test]
async fn a_shutdown_marks_and_ships_nothing_once_the_claim_is_gone() {
    for (is_lost, changed) in [(false, true), (true, true), (true, false)] {
        let tag = "shutdown-claim-gone";
        let writer = RationedWriter::with_two_shipped_contexts(tag).await;
        if !changed {
            for stem in ["ctx_a", "ctx_b"] {
                std::fs::remove_file(writer.dir.join(format!("{stem}.wal.jsonl"))).unwrap();
            }
        }
        let complete = complete_key(&gen_root(&StorePath::default(), 1));
        writer.bucket.delete(&complete).await.unwrap();
        let shipping = spawn(
            Arc::clone(&writer.shipper_store),
            StorePath::default(),
            ReplicateConfig {
                url: "mem://test".to_string(),
                interval: Duration::from_secs(3600),
            },
            writer.dir.clone(),
            Arc::clone(&writer.progress),
            writer.state.clone(),
            None,
            false,
            Some(writer.shipper.claim.clone()),
        );
        while count_objects(&writer.bucket, COMPLETE_MARKER).await == 0 {
            tokio::task::yield_now().await;
        }
        if is_lost {
            empty(&writer.bucket).await;
            claimed_and_shipped_by_another_writer(&writer.bucket, tag).await;
        }
        let before = objects(&writer.bucket).await;

        if changed {
            writer.flush_a();
        }
        shipping.shutdown().await;

        assert_eq!(objects(&writer.bucket).await == before, is_lost);
        assert_eq!(
            count_objects(&writer.bucket, RETIRED_MARKER).await,
            usize::from(!is_lost)
        );
        assert_eq!(
            writer.metric("taguru_replication_fenced"),
            u64::from(is_lost && changed)
        );
    }
}

#[tokio::test]
async fn a_shutdown_whose_last_cycle_failed_leaves_the_generation_unretired() {
    let writer = RationedWriter::with_two_shipped_contexts("shutdown-cycle-failed").await;
    let complete = complete_key(&gen_root(&StorePath::default(), 1));
    writer.bucket.delete(&complete).await.unwrap();
    let shipping = spawn(
        Arc::clone(&writer.shipper_store),
        StorePath::default(),
        ReplicateConfig {
            url: "mem://test".to_string(),
            interval: Duration::from_secs(3600),
        },
        writer.dir.clone(),
        Arc::clone(&writer.progress),
        writer.state.clone(),
        None,
        false,
        Some(writer.shipper.claim.clone()),
    );
    while count_objects(&writer.bucket, COMPLETE_MARKER).await == 0 {
        tokio::task::yield_now().await;
    }

    writer.flush_a();
    writer.refused.set(&["ctx_a"]);
    writer.stops(shipping).await;

    assert!(*writer.refused.answered.lock() > 0);
    assert_eq!(count_objects(&writer.bucket, RETIRED_MARKER).await, 0);
    assert_ne!(writer.restored().await, contents(&writer.dir));
}

async fn stopped_at_once(shipper: Shipper) {
    let state = shipper.state.clone();
    let (_stop, mut stopped) = tokio::sync::watch::channel(true);
    handle::ship_until_stopped(shipper, &state, Duration::ZERO, &mut stopped).await;
}

#[tokio::test]
async fn a_shutdown_before_the_generation_has_a_manifest_leaves_it_unretired() {
    let (store, dir, shipper) = shipper_with_undrained_hydration("shutdown-undrained").await;
    wal::append_batch(&dir.join("ctx_a.wal.jsonl"), 1, &[associate("a")]).unwrap();
    let generation = gen_root(&StorePath::default(), shipper.claim.generation);

    stopped_at_once(shipper).await;

    let count = async |part: &str| count_objects(&store, &format!("{generation}/{part}")).await;
    assert_eq!(count("wal/ctx_a.wal.jsonl/").await, 1);
    assert_eq!(count(COMPLETE_MARKER).await, 0);
    assert_eq!(count(RETIRED_MARKER).await, 0);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_shutdown_that_keeps_a_changed_sidecar_back_leaves_the_generation_unretired() {
    let dir = scratch_dir("shutdown-held-back");
    let bucket = Arc::new(InMemory::new());
    let mut shipper = shipper_of(&dir, FlakyStore::over(&bucket)).await;
    std::fs::write(dir.join(IMAGE), b"image-v1").unwrap();
    std::fs::write(dir.join(SIDECAR), sidecar_recording(Some(b"schema-v1"))).unwrap();
    std::fs::write(dir.join(SCHEMA), b"schema-v1").unwrap();
    shipper.cycle().await.unwrap();
    let shipped = objects(&bucket).await;

    std::fs::write(dir.join(SIDECAR), sidecar_recording(Some(b"schema-v2"))).unwrap();
    stopped_at_once(shipper).await;

    assert_eq!(objects(&bucket).await, shipped);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_shutdown_that_finds_nothing_left_of_a_file_kept_back_earlier_retires_the_generation() {
    let dir = scratch_dir("shutdown-kept-back-gone");
    let bucket = Arc::new(InMemory::new());
    let mut shipper = shipper_of(&dir, FlakyStore::over(&bucket)).await;
    std::fs::write(dir.join(IMAGE), b"image-v1").unwrap();
    shipper.cycle().await.unwrap();
    std::fs::write(dir.join("ctx_b.ctx"), b"image-v1").unwrap();
    let scan = shipper.scan().unwrap();
    std::fs::remove_file(dir.join("ctx_b.ctx")).unwrap();
    shipper.ship_scan(scan).await.unwrap();

    stopped_at_once(shipper).await;

    assert_eq!(count_objects(&bucket, RETIRED_MARKER).await, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

fn losing_the_next_answer(bucket: &Arc<InMemory>) -> Arc<dyn ObjectStore> {
    Arc::new(FlakyStore {
        puts_land_but_fail: Arc::new(Mutex::new(1)),
        ..FlakyStore::over(bucket)
    })
}

#[tokio::test]
async fn a_claim_whose_answer_was_lost_does_not_fence_its_own_writer() {
    for overtaken in [false, true] {
        let dir = scratch_dir("claim-answer-lost");
        let state = state_for(&dir);
        let bucket = Arc::new(InMemory::new());
        let store = Arc::clone(&bucket) as Arc<dyn ObjectStore>;
        bid(Arc::clone(&store), &dir, &state).await.unwrap();
        assert!(matches!(
            bid(losing_the_next_answer(&bucket), &dir, &state).await,
            Err(ShipError::Io(_))
        ));
        if overtaken {
            store
                .put(
                    &fence_key(&StorePath::default(), 3),
                    PutPayload::from_static(b"{}"),
                )
                .await
                .unwrap();
        }

        match bid(Arc::clone(&store), &dir, &state).await {
            Ok(shipper) => {
                assert!(!overtaken);
                assert_eq!(shipper.claim.generation, 3);
                let record = read_replication_record(&dir).unwrap().unwrap();
                assert_eq!(record.claimed_generation, Some(3));
                assert_eq!(record.claims_since, Some(1));
                assert_eq!(record.pending_claim, None);
            }
            Err(ShipError::Fenced { newer_generation }) => {
                assert!(overtaken);
                assert_eq!(newer_generation, 3);
            }
            Err(error) => panic!("{error}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn a_claim_the_store_client_sent_twice_is_won_once() {
    let dir = scratch_dir("claim-sent-twice");
    let state = state_for(&dir);
    let bucket = Arc::new(InMemory::new());
    let store = Arc::new(FlakyStore {
        puts_sent_twice: Arc::new(Mutex::new(1)),
        ..FlakyStore::over(&bucket)
    });

    assert_eq!(bid(store, &dir, &state).await.unwrap().claim.generation, 1);
    let newest = newest_fence(&(bucket as Arc<dyn ObjectStore>), &StorePath::default()).await;
    assert_eq!(newest.unwrap().unwrap().generation, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_take_over_that_cannot_read_the_record_makes_no_claim() {
    let dir = scratch_dir("claim-unreadable-for-now");
    let state = state_for(&dir);
    std::fs::create_dir(dir.join(REPLICATION_RECORD)).unwrap();
    let bucket = Arc::new(InMemory::new());

    let claim = Shipper::claim(
        Arc::clone(&bucket) as Arc<dyn ObjectStore>,
        StorePath::default(),
        "mem://test".to_string(),
        dir.clone(),
        Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES)),
        state,
        None,
        true,
    )
    .await;
    assert!(matches!(claim, Err(ShipError::Io(_))));
    assert!(object_names(&bucket).await.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn a_directory_that_cannot_record_a_claim_makes_none() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = scratch_dir("claim-unrecordable");
    let state = state_for(&dir);
    let bucket = Arc::new(InMemory::new());
    let store = Arc::clone(&bucket) as Arc<dyn ObjectStore>;

    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let refused = bid(Arc::clone(&store), &dir, &state).await;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(refused, Err(ShipError::Io(_))));
    assert!(object_names(&bucket).await.is_empty());

    assert_eq!(bid(store, &dir, &state).await.unwrap().claim.generation, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_unfinished_claim_leaves_what_the_record_said_before_in_place() {
    let elsewhere = ReplicationRecord {
        url: "mem://a-different-bucket".to_string(),
        claimed_generation: Some(4),
        claim_id: None,
        claims_since: Some(2),
        hydrated_from: Some(1),
        hydrated_manifest: ManifestFile::of(b"as hydrated").sha256,
        hydration_landed: true,
        pending_claim: None,
    };
    for before in [None, Some(elsewhere)] {
        let dir = scratch_dir("claim-unfinished");
        if let Some(record) = &before {
            write_replication_record(&dir, record).unwrap();
        }
        let state = state_for(&dir);
        let bucket = Arc::new(InMemory::new());
        bid(losing_the_next_answer(&bucket), &dir, &state)
            .await
            .err()
            .expect("the answer was lost");

        let mut record = read_replication_record(&dir).unwrap().unwrap();
        assert!(record.pending_claim.take().is_some());
        let expected = before.unwrap_or_else(ReplicationRecord::of_no_bucket);
        assert_eq!(
            serde_json::to_value(&record).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );

        bid(bucket, &dir, &state).await.unwrap();
        let record = read_replication_record(&dir).unwrap().unwrap();
        assert_eq!(record.url, "mem://test");
        assert_eq!(record.claimed_generation, Some(2));
        assert_eq!(record.claims_since, Some(1));
        assert_eq!(record.hydrated_from, None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn a_claim_leaves_a_record_it_cannot_read_untouched() {
    let dir = scratch_dir("claim-unreadable-record");
    let record = dir.join(REPLICATION_RECORD);
    std::fs::write(&record, b"{ rotted").unwrap();
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));

    let shipper = claimed(&Arc::new(InMemory::new()), &dir, &state, &progress).await;
    assert_eq!(shipper.claim.generation, 1);
    assert_eq!(std::fs::read(&record).unwrap(), b"{ rotted");
    let _ = std::fs::remove_dir_all(&dir);
}

fn append_hydrated_records(dir: &FsPath) {
    let records = [associate("first"), associate("second")];
    wal::append_batch(&dir.join("ctx_h.wal.jsonl"), 1, &records).unwrap();
}

/// #618: under a lazy (not-yet-drained) hydration, a cycle whose ONLY
/// activity is a lane shipping something for the first time must still
/// report `true` — the manifest-publish step that (when hydration IS
/// drained) would independently re-assert `shipped = true` is exactly
/// the step this scenario skips, so the lane loop's own return value
/// is what the caller actually sees.
async fn shipper_with_undrained_hydration(tag: &str) -> (Arc<InMemory>, PathBuf, Shipper) {
    // A separate, already-shipped bucket to hydrate FROM: a real
    // claimed generation with two context families, so `prepare`
    // returns a hydrator whose stems start `Pending` (undrained) and
    // stay that way — nothing here ever calls `ensure_context`.
    let source_dir = scratch_dir(&format!("{tag}-source"));
    let source_state = state_for(&source_dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());
    std::fs::write(source_dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    std::fs::write(source_dir.join("ctx_h.ctx"), b"image-v1").unwrap();
    append_hydrated_records(&source_dir);
    let mut source_shipper = claimed(&store, &source_dir, &source_state, &progress).await;
    source_shipper.cycle().await.unwrap();

    let target_dir = scratch_dir(&format!("{tag}-target"));
    let hydrator = crate::hydrate::prepare(
        &(store.clone() as Arc<dyn ObjectStore>),
        &StorePath::default(),
        "mem://test",
        &target_dir,
        true,
    )
    .await
    .expect("hydrates")
    .expect("an empty directory hydrates");
    assert!(
        !hydrator.drained(),
        "a freshly prepared hydrator with a real family must start undrained"
    );

    let target_state = state_for(&target_dir);
    let shipper = Shipper::claim(
        store.clone() as Arc<dyn ObjectStore>,
        StorePath::default(),
        "mem://test".to_string(),
        target_dir.clone(),
        Arc::clone(&progress),
        target_state,
        Some(hydrator),
        true,
    )
    .await
    .unwrap();

    let _ = std::fs::remove_dir_all(&source_dir);
    (store, target_dir, shipper)
}

#[tokio::test]
async fn records_that_came_from_the_bucket_are_no_lag() {
    let (store, dir, mut shipper) = shipper_with_undrained_hydration("hydrated-lag").await;
    empty(&store).await;
    append_hydrated_records(&dir);
    let cycle = shipper.cycle().await;
    assert!(
        matches!(cycle, Err(ShipError::ClaimLost { .. })),
        "{cycle:?}"
    );
    let lag_is = |shipper: &Shipper, records: u64| {
        let gauges = shipper.state.gauge_snapshot();
        let metrics = shipper.state.metrics().render_prometheus(&gauges);
        metrics.contains(&format!("{} {records}\n", graph_lag("ctx_h")))
    };
    assert!(lag_is(&shipper, 0));

    let log = dir.join("ctx_h.wal.jsonl");
    wal::append_batch(&log, 3, &[associate("local")]).unwrap();
    shipper.refresh_lag().await;
    assert!(lag_is(&shipper, 1));

    let root = StorePath::default();
    assert!(shipper.lag.read_baseline(store.as_ref(), &root).await);
    assert!(lag_is(&shipper, 3));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_context_no_complete_generation_holds_while_hydration_is_undrained_shows_as_lag() {
    let (_store, dir, mut shipper) = shipper_with_undrained_hydration("undrained-held").await;
    let log = dir.join("ctx_n.wal.jsonl");
    wal::append_batch(&log, 1, &[associate("first")]).unwrap();
    let sources = dir.join("ctx_n.sources.json");
    std::fs::write(&sources, b"{}").unwrap();
    let scan = shipper.scan().unwrap();
    replace_with_directory(&sources);
    shipper.ship_scan(scan).await.unwrap_err();
    let lag_is = |shipper: &Shipper, records: u64| {
        let gauges = shipper.state.gauge_snapshot();
        let metrics = shipper.state.metrics().render_prometheus(&gauges);
        metrics.contains(&format!("{} {records}\n", graph_lag("ctx_n")))
    };
    assert!(lag_is(&shipper, 1));

    std::fs::remove_dir(&sources).unwrap();
    shipper.cycle().await.unwrap();
    assert!(lag_is(&shipper, 1));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_log_replaced_from_the_bucket_during_hydration_is_no_lag() {
    let (store, dir, shipper) = shipper_with_undrained_hydration("replaced-lag").await;
    let origin = scratch_dir("replaced-lag-origin");
    let id = state_for(&origin)
        .create("sake", Default::default())
        .unwrap();
    for suffix in ["ctx", "meta.json"] {
        let name = format!("{id}.{suffix}");
        std::fs::copy(origin.join(&name), dir.join(&name)).unwrap();
    }
    shipper.state.replica_register(&id).unwrap();
    let mut hydrated = manifest_of(&store, 1).await;
    let image = hydrated.files["ctx_h.ctx"];
    hydrated.files.insert(format!("{id}.ctx"), image);
    let hydrated = serde_json::to_vec(&hydrated).unwrap();
    let root = StorePath::default();
    let complete = complete_key(&gen_root(&root, 1));
    store.put(&complete, hydrated.into()).await.unwrap();
    assert!(shipper.lag.read_baseline(store.as_ref(), &root).await);
    associate_someone(&shipper.state, &id);
    shipper.refresh_lag().await;
    assert_eq!(lag_of_sake(&shipper.state, &id, "graph")[0], 1);

    let log = dir.join(format!("{id}{GRAPH_LOG}"));
    std::fs::remove_file(&log).unwrap();
    std::fs::write(&log, b"").unwrap();
    shipper.refresh_lag().await;
    assert_eq!(lag_of_sake(&shipper.state, &id, "graph")[0], 0);
    let _ = std::fs::remove_dir_all(&origin);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_record_seen_half_written_counts_once_it_is_complete() {
    let mut writer = RationedWriter::with_two_shipped_contexts("torn-lag").await;
    let log = writer.dir.join("ctx_a.wal.jsonl");
    wal::append_batch(&log, 2, &[associate("second")]).unwrap();
    *writer.listings_fail.lock() = true;
    writer.shipper.cycle().await.unwrap_err();
    let torn_at = std::fs::metadata(&log).unwrap().len() as usize + 5;
    wal::append_batch(&log, 3, &[associate("third")]).unwrap();
    let complete = std::fs::read(&log).unwrap();
    for (bytes, behind) in [(&complete[..torn_at], 1), (&complete[..], 2)] {
        std::fs::write(&log, bytes).unwrap();
        writer.shipper.cycle().await.unwrap_err();
        assert_eq!(writer.metric(&graph_lag("ctx_a")), behind);
    }
}

#[tokio::test]
async fn a_file_replaced_while_hydration_is_undrained_leaves_one_object() {
    let (store, dir, mut shipper) = shipper_with_undrained_hydration("undrained-replace").await;
    for group in [b"{\"v\":1}", b"{\"v\":2}"] {
        std::fs::write(dir.join("0.group"), group).unwrap();
        shipper.cycle().await.unwrap();
    }
    let objects = object_names(&store)
        .await
        .into_iter()
        .filter(|name| name.contains("/files/0.group/"))
        .count();
    assert_eq!(objects, 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_cycle_with_undrained_hydration_still_reports_a_shipped_lane() {
    let (_store, target_dir, mut shipper) = shipper_with_undrained_hydration("undrained").await;
    // A genuinely new local write, unrelated to the hydration above —
    // the server keeps accepting writes while background-hydrating.
    wal::append_batch(&target_dir.join("ctx_a.wal.jsonl"), 1, &[associate("a")]).unwrap();

    assert!(
        shipper.cycle().await.unwrap(),
        "a lane that genuinely shipped something must report true even when hydration \
         has not drained and the manifest-publish step is skipped entirely"
    );
    let _ = std::fs::remove_dir_all(&target_dir);
}

#[tokio::test]
async fn an_empty_directory_still_completes_its_generation() {
    let dir = scratch_dir("empty-baseline");
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());
    let mut shipper = claimed(&store, &dir, &state_for(&dir), &progress).await;
    shipper.cycle().await.unwrap();
    let generation_root = gen_root(&StorePath::default(), shipper.claim.generation);
    read_manifest(store.as_ref(), &generation_root)
        .await
        .unwrap()
        .expect("nothing to upload is still a complete state");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_family_landing_after_the_scan_waits_for_the_next_cycle_to_complete_the_generation() {
    let source_dir = scratch_dir("late-family-source");
    let source_state = state_for(&source_dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());
    std::fs::write(source_dir.join("ctx_a.ctx"), b"image-v1").unwrap();
    let mut source_shipper = claimed(&store, &source_dir, &source_state, &progress).await;
    source_shipper.cycle().await.unwrap();

    let target_dir = scratch_dir("late-family-target");
    let hydrator = crate::hydrate::prepare(
        &(store.clone() as Arc<dyn ObjectStore>),
        &StorePath::default(),
        "mem://test",
        &target_dir,
        true,
    )
    .await
    .unwrap()
    .unwrap();
    let mut shipper = Shipper::claim(
        store.clone() as Arc<dyn ObjectStore>,
        StorePath::default(),
        "mem://test".to_string(),
        target_dir.clone(),
        Arc::clone(&progress),
        state_for(&target_dir),
        Some(Arc::clone(&hydrator)),
        true,
    )
    .await
    .unwrap();
    let generation_root = gen_root(&StorePath::default(), shipper.claim.generation);

    let scan = shipper.scan().unwrap();
    hydrator.ensure_context("ctx_a").unwrap();
    shipper.ship_scan(scan).await.unwrap();
    assert!(
        read_manifest(store.as_ref(), &generation_root)
            .await
            .is_err(),
        "the scan never saw the family, so the generation is not complete"
    );

    shipper.cycle().await.unwrap();
    let manifest = read_manifest(store.as_ref(), &generation_root)
        .await
        .unwrap()
        .unwrap();
    assert!(manifest.files.contains_key("ctx_a.ctx"));
    let _ = std::fs::remove_dir_all(&source_dir);
    let _ = std::fs::remove_dir_all(&target_dir);
}

/// #618: `fence_holder` was never directly exercised — only ever
/// called from `main`'s replica-status wiring.
#[tokio::test]
async fn fence_holder_reads_back_the_claiming_holder() {
    let dir = scratch_dir("fence-holder");
    let state = state_for(&dir);
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());

    let shipper = claimed(&store, &dir, &state, &progress).await;
    let holder = fence_holder(
        store.as_ref() as &dyn ObjectStore,
        &StorePath::default(),
        shipper.claim.generation,
    )
    .await
    .expect("the just-claimed generation's fence body reads back");
    assert!(holder.contains('#'), "the holder is HOSTNAME#pid: {holder}");

    // A generation nothing ever claimed: best-effort `None`, not an
    // error or a panic.
    assert!(
        fence_holder(
            store.as_ref() as &dyn ObjectStore,
            &StorePath::default(),
            9999
        )
        .await
        .is_none()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The restore-equivalence property, generated: any interleaving
/// of appends, ship cycles, and flush-shaped resets must leave the
/// bucket restorable to exactly the acknowledged state — the
/// export/import fixed-point analog issue #127 asks for, phrased
/// at the lane level where this module's correctness argument
/// lives. The parent snapshot is a stand-in whose bytes ARE the
/// watermark, so the assertion can replay the restored lane over
/// the restored snapshot's watermark exactly as a real boot
/// replays a real image.
mod proptests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(crate::context_proptest::config())]

        #[test]
        fn any_ship_reset_interleaving_restores_the_acknowledged_suffix(
            generated in proptest::collection::vec(
                crate::context_proptest::wal_op_strategy(),
                1..16,
            ),
            schedule in proptest::collection::vec((any::<bool>(), any::<bool>()), 16),
        ) {
            let ops: Vec<WalOp> = generated.into_iter().map(WalOp::from).collect();
            let dir = scratch_dir("prop");
            let state = state_for(&dir);
            let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
            let store = Arc::new(InMemory::new());
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();

            let ctx_path = dir.join("ctx_a.ctx");
            let wal_path = dir.join("ctx_a.wal.jsonl");
            let mut watermark = 0u64;
            std::fs::write(&ctx_path, watermark.to_le_bytes()).unwrap();
            let mut shipper =
                runtime.block_on(claimed(&store, &dir, &state, &progress));

            for (index, op) in ops.iter().enumerate() {
                let seq = index as u64 + 1;
                wal::append_batch(&wal_path, seq, std::slice::from_ref(op)).unwrap();
                let (ship, flush) = schedule[index];
                if ship {
                    runtime.block_on(shipper.cycle()).unwrap();
                }
                if flush {
                    // The flush shape: the image (stand-in) bakes
                    // everything in, then the log resets — with or
                    // without the shipper having read it first.
                    watermark = seq;
                    std::fs::write(&ctx_path, watermark.to_le_bytes()).unwrap();
                    wal::reset(&wal_path).unwrap();
                }
            }
            runtime.block_on(shipper.cycle()).unwrap();

            let restored_dir = scratch_dir("prop-out");
            runtime
                .block_on(restore_into(
                    store.as_ref() as &dyn ObjectStore,
                    &StorePath::default(),
                    &restored_dir,
                ))
                .unwrap();

            let restored_watermark = u64::from_le_bytes(
                std::fs::read(restored_dir.join("ctx_a.ctx"))
                    .unwrap()
                    .try_into()
                    .expect("the stand-in image is exactly its watermark"),
            );
            let (restored_ops, top) = wal::replay::<WalOp>(
                &restored_dir.join("ctx_a.wal.jsonl"),
                restored_watermark,
            )
            .unwrap();
            // Replaying the restored lane over the restored
            // snapshot's watermark yields exactly the acknowledged
            // suffix: nothing doubled, nothing skipped, ending at
            // the newest acknowledged write.
            prop_assert_eq!(
                &restored_ops[..],
                &ops[restored_watermark as usize..],
                "restored replay must be the suffix past watermark {}",
                restored_watermark
            );
            prop_assert_eq!(top, ops.len() as u64);

            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&restored_dir);
        }
    }
}

#[test]
fn a_manifest_entry_tells_images_of_equal_length_apart_only_by_their_digest() {
    let image = |object: &str| {
        let mut context = taguru::context::Context::default();
        context.associate("s", "l", object, 1.0).unwrap();
        context.to_bytes()
    };
    let without_digest = |bytes: &[u8]| ManifestFile {
        sha256: None,
        ..ManifestFile::of(bytes)
    };
    let (red, tan) = (image("red"), image("tan"));
    assert_eq!(without_digest(&red), without_digest(&tan));

    assert!(ManifestFile::of(&red).is_same_content(&ManifestFile::of(&red)));
    assert!(!ManifestFile::of(&red).is_same_content(&ManifestFile::of(&tan)));
    assert!(!without_digest(&red).is_same_content(&ManifestFile::of(&red)));
    assert!(without_digest(b"{}").is_same_content(&ManifestFile::of(b"{}")));
    assert!(!without_digest(b"{}").is_same_content(&ManifestFile::of(b"[]")));

    assert!(super::verify_file_bytes("x", &red, ManifestFile::of(&red)).is_ok());
    assert!(super::verify_file_bytes("x", &tan, ManifestFile::of(&red)).is_err());
    assert!(super::verify_file_bytes("x", &red, without_digest(&red)).is_ok());
}

#[test]
fn a_manifest_entry_carries_its_digest_as_hex_and_reads_entries_without_one() {
    let entry = ManifestFile::of(b"abc");
    let json = serde_json::to_string(&entry).unwrap();
    assert_eq!(
        json,
        r#"{"len":3,"crc":910901175,"sha256":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"}"#
    );
    assert_eq!(serde_json::from_str::<ManifestFile>(&json).unwrap(), entry);

    let older = r#"{"len":3,"crc":910901175}"#;
    let parsed: ManifestFile = serde_json::from_str(older).unwrap();
    assert_eq!(parsed.sha256, None);
    assert_eq!(serde_json::to_string(&parsed).unwrap(), older);

    for digest in [
        "ba78".to_string(),
        "g".repeat(64),
        "+1".repeat(32),
        "é".repeat(32),
    ] {
        let bad = format!(r#"{{"len":3,"crc":910901175,"sha256":"{digest}"}}"#);
        assert!(
            serde_json::from_str::<ManifestFile>(&bad).is_err(),
            "{digest}"
        );
    }
}

const SIDECAR: &str = "ctx_a.meta.json";
const SCHEMA: &str = "ctx_a.schema.json";
const IMAGE: &str = "ctx_a.ctx";

fn sidecar_recording(schema: Option<&[u8]>) -> Vec<u8> {
    let digest = schema.map(crate::sha256::sha256_hex);
    serde_json::to_vec(&serde_json::json!({
        "id": "ctx_a", "name": "sake", "schema_digest": digest,
    }))
    .unwrap()
}

struct SchemaWriter {
    inner: RationedWriter,
    out_tag: String,
}

impl SchemaWriter {
    fn over(inner: RationedWriter, tag: &str) -> Self {
        Self {
            inner,
            out_tag: format!("{tag}-out"),
        }
    }

    async fn with_schema_v1_shipped(tag: &str) -> Self {
        let inner = RationedWriter::with_two_shipped_contexts(tag).await;
        let mut writer = Self::over(inner, tag);
        writer.write(SIDECAR, &sidecar_recording(Some(b"schema-v1")));
        writer.write(SCHEMA, b"schema-v1");
        writer.ship().await;
        assert_eq!(writer.restored().await, contents(&writer.inner.dir));
        writer
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.inner.dir.join(name), bytes).unwrap();
    }

    fn remove(&self, name: &str) {
        std::fs::remove_file(self.inner.dir.join(name)).unwrap();
    }

    async fn ship(&mut self) {
        self.inner.shipper.last_failed_delete = None;
        self.inner.cycle_with(usize::MAX).await.unwrap();
    }

    async fn restored(&self) -> DirContents {
        restored_contents(&self.inner.bucket, &self.out_tag).await
    }

    async fn assert_ships_everything(&mut self) {
        self.ship().await;
        assert_eq!(self.restored().await, contents(&self.inner.dir));
        for name in [SIDECAR, SCHEMA] {
            let expected = usize::from(self.inner.dir.join(name).exists());
            let part = format!("/files/{name}");
            assert_eq!(count_objects(&self.inner.bucket, &part).await, expected);
        }
    }
}

#[tokio::test]
async fn a_schema_put_during_a_cycle_leaves_a_generation_that_boots() {
    let install = |state: &AppState, mode: &str| {
        let document = serde_json::json!({
            "type": "schema", "mode": mode, "closed_labels": false, "types": {}, "relations": {},
        });
        let document = serde_json::from_value(document).unwrap();
        let installed = crate::schema::install(document).unwrap();
        let id = state.id_of("sake");
        state.put_schema(&id, installed).unwrap().unwrap();
    };
    let dir = scratch_dir("schema-put-mid-cycle");
    let state = state_for(&dir);
    state
        .create("sake", crate::registry::ContextMeta::default())
        .map_err(|_| "create")
        .unwrap();
    install(&state, "warn");
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let store = Arc::new(InMemory::new());
    let mut shipper = claimed(&store, &dir, &state, &progress).await;
    shipper.cycle().await.unwrap();

    let description = Some("only the sidecar changes".to_string());
    state
        .update_meta(&state.id_of("sake"), description, None, None, None)
        .unwrap()
        .unwrap();
    let scan = shipper.scan().unwrap();
    install(&state, "strict");
    shipper.ship_scan(scan).await.unwrap();

    let out = scratch_dir("schema-put-mid-cycle-out");
    restore_into(store.as_ref(), &StorePath::default(), &out)
        .await
        .unwrap();
    let restored = state_for(&out);
    let schema = restored.schema_of(&restored.id_of("sake"));
    let schema = schema.unwrap().unwrap().unwrap();
    assert_eq!(schema.document().mode.as_str(), "strict");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&out);
}

#[tokio::test]
async fn a_half_written_schema_keeps_the_old_pair_while_other_files_ship() {
    let mut writer = SchemaWriter::with_schema_v1_shipped("schema-half-written").await;
    let mut expected = contents(&writer.inner.dir);
    writer.write(SIDECAR, &sidecar_recording(Some(b"schema-v2")));
    writer.write(IMAGE, b"image-v2");
    writer.ship().await;
    expected.insert(IMAGE.to_string(), b"image-v2".to_vec());
    assert_eq!(writer.restored().await, expected);

    writer.write(SCHEMA, b"schema-v2");
    writer.assert_ships_everything().await;
}

#[tokio::test]
async fn a_pair_that_is_held_back_is_named_in_the_log_once() {
    let mut writer = SchemaWriter::with_schema_v1_shipped("schema-held-back-log").await;
    let logs = capture_logs(tracing::Level::WARN);
    let warnings = || logs.text().matches("replication held back").count();
    writer.write(IMAGE, b"image-v2");
    writer.ship().await;
    assert_eq!(warnings(), 0);

    writer.write(SIDECAR, &sidecar_recording(Some(b"schema-v2")));
    for _ in 0..3 {
        writer.ship().await;
        assert_eq!(warnings(), 1);
    }

    writer.write(SCHEMA, b"schema-v2");
    writer.assert_ships_everything().await;
    assert_eq!(warnings(), 1);
}

#[tokio::test]
async fn a_new_context_with_a_half_written_schema_waits_for_its_pair() {
    let mut writer = RationedWriter::with_two_shipped_contexts("schema-new-context").await;
    let before = contents(&writer.dir);
    std::fs::write(writer.dir.join(IMAGE), b"image-v2").unwrap();
    let sidecar = sidecar_recording(Some(b"schema-v1"));
    std::fs::write(writer.dir.join(SIDECAR), sidecar).unwrap();
    writer.cycle_with(usize::MAX).await.unwrap();
    assert_eq!(
        restored_contents(&writer.bucket, "schema-new-old-out").await,
        before
    );

    std::fs::write(writer.dir.join(SCHEMA), b"schema-v1").unwrap();
    SchemaWriter::over(writer, "schema-new-context")
        .assert_ships_everything()
        .await;
}

#[tokio::test]
async fn an_orphan_schema_file_does_not_stop_the_manifest() {
    let mut writer = RationedWriter::with_two_shipped_contexts("schema-orphan").await;
    std::fs::write(writer.dir.join("ctx_c.schema.json"), b"orphan").unwrap();
    std::fs::write(writer.dir.join(IMAGE), b"image-v2").unwrap();
    writer.cycle_with(usize::MAX).await.unwrap();
    let restored = restored_contents(&writer.bucket, "schema-orphan-out").await;
    assert_eq!(restored[IMAGE], b"image-v2");
}

#[tokio::test]
async fn a_pair_cut_off_between_its_uploads_never_ships_half() {
    let mut writer = SchemaWriter::with_schema_v1_shipped("schema-cut-off").await;
    let before = contents(&writer.inner.dir);
    writer.write(SIDECAR, &sidecar_recording(Some(b"schema-v2")));
    writer.write(SCHEMA, b"schema-v2");
    writer.inner.cycle_with(1).await.unwrap_err();

    writer.write(SIDECAR, &sidecar_recording(Some(b"schema-v3")));
    writer.ship().await;
    assert_eq!(writer.restored().await, before);

    writer.write(SCHEMA, b"schema-v3");
    writer.assert_ships_everything().await;
}

#[tokio::test]
async fn a_missing_schema_file_keeps_the_shipped_pair_until_the_sidecar_agrees() {
    let mut writer = SchemaWriter::with_schema_v1_shipped("schema-missing").await;
    let before = contents(&writer.inner.dir);
    writer.remove(SCHEMA);
    writer.ship().await;
    assert_eq!(writer.restored().await, before);

    writer.write(SIDECAR, &sidecar_recording(None));
    writer.assert_ships_everything().await;
}

#[tokio::test]
async fn a_family_deleted_during_a_cycle_ships_whole_or_not_at_all() {
    let mut writer = SchemaWriter::with_schema_v1_shipped("schema-deleted").await;
    let before = contents(&writer.inner.dir);
    writer.write(SIDECAR, &sidecar_recording(Some(b"schema-v1")));
    let scan = writer.inner.shipper.scan().unwrap();
    writer.remove(SIDECAR);
    writer.remove(SCHEMA);
    writer.inner.shipper.ship_scan(scan).await.unwrap();
    assert_eq!(writer.restored().await, before);

    writer.remove(IMAGE);
    writer.remove("ctx_a.wal.jsonl");
    writer.assert_ships_everything().await;
}

#[tokio::test]
async fn an_unreadable_schema_file_keeps_the_shipped_pair_while_other_files_ship() {
    let mut writer = SchemaWriter::with_schema_v1_shipped("schema-unreadable").await;
    let mut expected = contents(&writer.inner.dir);
    writer.write(SIDECAR, &sidecar_recording(Some(b"schema-v1")));
    writer.write(IMAGE, b"image-v2");
    let scan = writer.inner.shipper.scan().unwrap();
    writer.remove(SCHEMA);
    std::fs::create_dir(writer.inner.dir.join(SCHEMA)).unwrap();
    let error = writer.inner.shipper.ship_scan(scan).await.unwrap_err();
    assert!(error.to_string().starts_with(SCHEMA), "{error}");
    expected.insert(IMAGE.to_string(), b"image-v2".to_vec());
    assert_eq!(writer.restored().await, expected);
}

#[tokio::test]
async fn an_unreadable_sidecar_that_never_shipped_fails_the_cycle() {
    let mut writer = RationedWriter::with_two_shipped_contexts("sidecar-unreadable").await;
    std::fs::write(writer.dir.join(SIDECAR), sidecar_recording(None)).unwrap();
    let scan = writer.shipper.scan().unwrap();
    std::fs::remove_file(writer.dir.join(SIDECAR)).unwrap();
    std::fs::create_dir(writer.dir.join(SIDECAR)).unwrap();
    writer.shipper.ship_scan(scan).await.unwrap_err();
}

#[tokio::test]
async fn a_pair_that_never_settles_does_not_withhold_the_manifest_forever() {
    let mut writer = RationedWriter::with_two_shipped_contexts("schema-never-settles").await;
    let before = contents(&writer.dir);
    let sidecar = sidecar_recording(Some(b"schema-v1"));
    std::fs::write(writer.dir.join(SIDECAR), sidecar).unwrap();
    std::fs::write(writer.dir.join("ctx_b.ctx"), b"image-v2").unwrap();
    writer.cycle_with(usize::MAX).await.unwrap();
    let restored = restored_contents(&writer.bucket, "schema-never-settles-old-out").await;
    assert_eq!(restored, before);

    writer.shipper.pair_patience = Duration::ZERO;
    writer.cycle_with(usize::MAX).await.unwrap();
    let restored = restored_contents(&writer.bucket, "schema-never-settles-out").await;
    assert_eq!(restored, contents(&writer.dir));
}

#[tokio::test]
async fn a_withheld_manifest_does_not_count_as_a_replication_success() {
    let dir = scratch_dir("withheld-metric");
    let state = state_for(&dir);
    std::fs::write(dir.join(IMAGE), b"image-v1").unwrap();
    let sidecar = sidecar_recording(Some(b"schema-v1"));
    std::fs::write(dir.join(SIDECAR), sidecar).unwrap();
    let progress = Arc::new(ShipProgress::new(crate::registry::DEFAULT_WAL_MAX_BYTES));
    let mut shipper = claimed(&Arc::new(InMemory::new()), &dir, &state, &progress).await;
    let never_succeeded = || {
        let metrics = state.metrics().render_prometheus(&state.gauge_snapshot());
        metrics.contains("taguru_replication_last_success_timestamp_seconds 0\n")
    };
    shipper.cycle().await.unwrap();
    assert!(never_succeeded());

    std::fs::write(dir.join(SCHEMA), b"schema-v1").unwrap();
    shipper.cycle().await.unwrap();
    assert!(!never_succeeded());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn only_a_context_the_store_refuses_is_named_while_the_rest_ships() {
    for (refused, named) in [("ctx_a.ctx", &["ctx_a"][..]), ("0.group", &[])] {
        let tag = format!("refused-while-running-{refused}");
        let mut writer = RationedWriter::with_two_shipped_contexts(&tag).await;
        std::fs::write(writer.dir.join(refused), b"image-v2").unwrap();
        writer.refused.set(&[refused]);
        for image in [b"image-v2", b"image-v3", b"image-v4"] {
            std::fs::write(writer.dir.join("ctx_b.ctx"), image).unwrap();
            writer.cycle_with(usize::MAX).await.unwrap_err();
        }

        let manifest = manifest_of(&writer.bucket, 1).await;

        assert_eq!(
            manifest.files["ctx_b.ctx"].crc,
            crate::crc32c::crc32c(b"image-v4")
        );
        assert_eq!(manifest.held_back.keys().collect::<Vec<_>>(), named);
    }
}

#[tokio::test]
async fn a_change_of_the_sidecar_alone_leaves_the_shipped_schema_in_place() {
    let mut writer = SchemaWriter::with_schema_v1_shipped("sidecar-alone").await;
    let bucket = Arc::clone(&writer.inner.bucket);
    let old_sidecar = shipped_key(&bucket, SIDECAR).await;
    let old_schema = shipped_key(&bucket, SCHEMA).await;
    let mut sidecar = sidecar_recording(Some(b"schema-v1"));
    sidecar.push(b'\n');
    writer.write(SIDECAR, &sidecar);
    writer.assert_ships_everything().await;

    assert_ne!(shipped_key(&bucket, SIDECAR).await, old_sidecar);
    assert_eq!(shipped_key(&bucket, SCHEMA).await, old_schema);
}

fn bid_of_an_earlier_boot(url: &str) -> PendingClaim {
    PendingClaim {
        url: url.to_string(),
        id: "earlier".to_string(),
        first_bid: 1,
        before_serving: true,
    }
}

#[tokio::test]
async fn a_claim_repeats_the_bid_it_may_have_landed_before_only_for_the_same_bucket() {
    for (url, repeats) in [("mem://test", true), ("mem://a-different-bucket", false)] {
        let dir = scratch_dir("repeated-bid");
        let record = ReplicationRecord {
            pending_claim: Some(bid_of_an_earlier_boot(url)),
            ..ReplicationRecord::of_no_bucket()
        };
        write_replication_record(&dir, &record).unwrap();

        let shipper = bid(Arc::new(InMemory::new()), &dir, &state_for(&dir)).await;

        assert_eq!(shipper.unwrap().claim.id == "earlier", repeats, "{url}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn a_failed_claim_of_a_running_server_records_that_it_serves_unclaimed() {
    let dir = scratch_dir("serving-bid");
    let url = "mem://test";
    let record = ReplicationRecord {
        url: url.to_string(),
        pending_claim: Some(bid_of_an_earlier_boot(url)),
        ..ReplicationRecord::of_no_bucket()
    };
    write_replication_record(&dir, &record).unwrap();
    let store = FlakyStore::over(&Arc::new(InMemory::new()));
    store.refused.set(&["fence/"]);

    let claimed = bid(Arc::new(store), &dir, &state_for(&dir)).await;

    assert!(claimed.is_err());
    let record = read_replication_record(&dir).unwrap().unwrap();
    assert!(record.has_served_unclaimed(url));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_directory_serving_unclaimed_keeps_its_bid_for_the_bucket_or_starts_past_what_it_knows() {
    let url = "mem://test";
    let bid_for = |url| Some(bid_of_an_earlier_boot(url));
    for (pending_claim, claimed_generation, hydrated_from, kept, first_bid) in [
        (bid_for(url), Some(3), None, true, 1),
        (bid_for("mem://other"), Some(3), Some(5), false, 6),
        (None, Some(7), Some(5), false, 8),
        (None, None, None, false, 0),
    ] {
        let record = ReplicationRecord {
            url: url.to_string(),
            claimed_generation,
            hydrated_from,
            pending_claim,
            ..ReplicationRecord::of_no_bucket()
        };

        let bid = record.serving_unclaimed(url).pending_claim.unwrap();

        assert_eq!(bid.id == "earlier", kept);
        assert_eq!((bid.url.as_str(), bid.first_bid), (url, first_bid));
        assert!(!bid.before_serving);
    }
}

#[test]
fn a_held_back_context_is_named_with_whether_the_bucket_has_any_of_it() {
    let manifest = Manifest {
        files: BTreeMap::from([("ctx_a.ctx".to_string(), ManifestFile::of(b"older"))]),
        held_back: BTreeMap::from([("ctx_a".to_string(), 7), ("ctx_b".to_string(), 8)]),
        ..Manifest::default()
    };
    let logs = capture_logs(tracing::Level::WARN);

    manifest.warn_of_held_back_contexts();

    let logged = logs.text();
    for (stem, left_out) in [("ctx_a", "left_out=false"), ("ctx_b", "left_out=true")] {
        let line = logged.lines().find(|line| line.contains(stem));
        assert!(line.is_some_and(|line| line.contains(left_out)), "{logged}");
    }
}

#[test]
fn run_refuses_a_repeated_option_before_touching_out_and_takes_a_single_one() {
    let dir = scratch_dir("run-repeated-options");
    let config = dir.join("empty.env");
    std::fs::write(&config, b"").unwrap();
    let config = config.display().to_string();
    let (first, second) = (dir.join("first"), dir.join("second"));
    let [out, other_out] = [&first, &second].map(|path| path.display().to_string());
    for (args, starts) in [
        (vec!["--out", &out, "--out", &other_out], false),
        (
            vec!["--out", &out, "--config", &config, "--config", &config],
            false,
        ),
        (vec!["--out", &out, "--config", &config], true),
    ] {
        let args: Vec<_> = args
            .into_iter()
            .chain(["not a url"])
            .map(str::to_string)
            .collect();
        assert_eq!(run(&args), 2, "{args:?}");
        assert_eq!(first.exists() || second.exists(), starts, "{args:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_manifest_names_only_files_directly_in_the_directory() {
    let bucket = InMemory::new();
    let root = gen_root(&StorePath::default(), 1);
    for (name, is_safe) in [
        ("ctx_a.ctx", true),
        ("nested/ctx_a.ctx", false),
        ("..", false),
        ("", false),
    ] {
        let manifest = Manifest {
            files: BTreeMap::from([(name.to_string(), ManifestFile::of(b"image"))]),
            ..Manifest::default()
        };
        let bytes = serde_json::to_vec(&manifest).unwrap();
        bucket
            .put(&complete_key(&root), bytes.into())
            .await
            .unwrap();

        assert_eq!(
            read_manifest(&bucket, &root).await.is_ok(),
            is_safe,
            "{name:?}"
        );
    }
}

#[tokio::test]
async fn restore_counts_files_and_refuses_a_segment_replaced_by_one_of_the_same_length() {
    let writer = RationedWriter::with_two_shipped_contexts("replaced-segment").await;
    let out = scratch_dir("replaced-segment-out");
    let report = restore_into(writer.bucket.as_ref(), &StorePath::default(), &out).await;
    assert_eq!(report.unwrap().files, 2);

    let log = writer.dir.join("ctx_a.wal.jsonl");
    let shipped = std::fs::read(&log).unwrap();
    wal::reset(&log).unwrap();
    wal::append_batch(&log, 1, &[associate("other")]).unwrap();
    let replacement = std::fs::read(&log).unwrap();
    assert_eq!(replacement.len(), shipped.len());
    assert_ne!(replacement, shipped);
    let segment = lane_prefix(&gen_root(&StorePath::default(), 1), "ctx_a.wal.jsonl")
        .join(segment_name(0, 0));
    writer
        .bucket
        .put(&segment, replacement.into())
        .await
        .unwrap();

    let refused = restore_into(writer.bucket.as_ref(), &StorePath::default(), &out).await;

    let error = refused.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
    let _ = std::fs::remove_dir_all(&out);
}

#[tokio::test]
async fn a_search_below_a_generation_leaves_that_generation_out() {
    let mut writer = RationedWriter::with_two_shipped_contexts("search-below").await;
    restarted(&mut writer).await;
    writer.shipper.cycle().await.unwrap();
    let (bucket, root) = (writer.bucket.as_ref(), StorePath::default());
    for (bound, newest) in [(3, 2), (2, 1)] {
        let found = newest_complete_generation_below(bucket, &root, bound).await;
        assert_eq!(found.unwrap(), newest);
    }
}

#[tokio::test]
async fn a_log_that_can_no_longer_be_read_keeps_its_last_known_lag() {
    let mut writer = RationedWriter::with_two_shipped_contexts("unreadable-lag").await;
    let log = writer.dir.join("ctx_b.wal.jsonl");
    wal::append_batch(&log, 2, &[associate("second")]).unwrap();
    *writer.listings_fail.lock() = true;
    writer.shipper.cycle().await.unwrap_err();
    for stem in ["ctx_a", "ctx_b"] {
        replace_with_directory(&writer.dir.join(format!("{stem}.wal.jsonl")));
    }
    tokio::time::sleep(Duration::from_millis(1100)).await;

    writer.shipper.refresh_lag().await;

    assert_eq!(writer.metric(&graph_lag("ctx_a")), 0);
    assert_eq!(writer.metric(&graph_lag_seconds("ctx_a")), 0);
    assert_eq!(writer.metric(&graph_lag("ctx_b")), 1);
    assert!(writer.metric(&graph_lag_seconds("ctx_b")) >= 1);
}

#[tokio::test]
async fn a_record_written_after_the_cycle_began_but_uploaded_by_it_is_no_lag() {
    let heartbeat = gen_root(&StorePath::default(), 1).join(HEARTBEAT_MARKER);
    let mut writer = LiveWriter::with_one_shipped_record("uploaded-late", heartbeat.as_ref()).await;
    writer.started.notified().await;
    writer.shipper.last_heartbeat = None;
    writer.cycle_paused_by(associate_someone).await;
    assert_eq!(writer.lag("graph"), [0, 0]);
}

#[tokio::test]
async fn a_record_written_at_the_end_of_a_slow_cycle_starts_its_own_age() {
    let complete = complete_key(&gen_root(&StorePath::default(), 1));
    let mut writer = LiveWriter::with_one_shipped_record("late-record", complete.as_ref()).await;
    writer.started.notified().await;
    writer.associate();
    let (state, id) = (writer.state.clone(), writer.id.clone());
    let (started, release) = (Arc::clone(&writer.started), Arc::clone(&writer.release));
    let (cycle, ()) = tokio::join!(writer.shipper.cycle(), async {
        started.notified().await;
        tokio::time::sleep(Duration::from_millis(1300)).await;
        associate_someone(&state, &id);
        release.notify_one();
    });
    cycle.unwrap();
    assert_eq!(writer.lag("graph"), [1, 0]);
}

#[tokio::test]
async fn records_shipped_in_a_snapshot_before_their_context_was_loaded_are_no_lag() {
    let dir = scratch_dir("shipped-cold");
    let id = {
        let state = state_for(&dir);
        let id = state.create("sake", Default::default()).unwrap();
        for _ in 0..5 {
            associate_someone(&state, &id);
        }
        state.flush_dirty();
        id
    };
    let mut shipper = shipper_of(&dir, FlakyStore::over(&Arc::new(InMemory::new()))).await;
    shipper.cycle().await.unwrap();

    associate_someone(&shipper.state, &id);
    shipper.refresh_lag().await;

    assert_eq!(lag_of_sake(&shipper.state, &id, "graph")[0], 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_context_the_store_keeps_refusing_does_not_restart_its_wait() {
    let mut writer = RationedWriter::with_two_shipped_contexts("refused-wait").await;
    std::fs::write(writer.dir.join("ctx_a.sources.json"), b"{}").unwrap();
    writer.refused.set(&["ctx_a.sources.json"]);
    restarted(&mut writer).await;
    let patience = Duration::from_secs(1);
    writer.shipper.pair_patience = patience;
    for _ in 0..2 {
        writer.cycle_with(usize::MAX).await.unwrap_err();
    }
    tokio::time::sleep(patience).await;

    writer.cycle_with(usize::MAX).await.unwrap_err();

    assert_eq!(count_objects(&writer.bucket, "/complete").await, 2);
}

#[tokio::test]
async fn records_of_a_new_context_saved_before_its_log_was_measured_show_as_lag() {
    for (measured_after_the_first, written_after_the_save, behind) in
        [(false, 1, 3), (false, 0, 2), (true, 1, 3)]
    {
        let mut writer = LiveWriter::with_one_shipped_record("saved-unmeasured", "none").await;
        writer.id = writer.state.create("sake", Default::default()).unwrap();
        writer.shipper.cycle().await.unwrap();

        *writer.listings_fail.lock() = true;
        writer.associate();
        if measured_after_the_first {
            writer.shipper.refresh_lag().await;
        }
        writer.associate();
        writer.state.flush_dirty();
        for _ in 0..written_after_the_save {
            writer.associate();
        }
        writer.shipper.refresh_lag().await;
        assert_eq!(writer.lag("graph")[0], behind);

        *writer.listings_fail.lock() = false;
        writer.shipper.cycle().await.unwrap();
        assert_eq!(writer.lag("graph"), [0, 0]);
    }
}

fn store_a_passage(state: &AppState, id: &str, source: &str) {
    let passage = crate::passages::PassageSubmission::plain("text");
    let passages = BTreeMap::from([(source.to_string(), passage)]);
    state.store_passages(id, passages).unwrap().unwrap();
}

fn save_both_lanes(state: &AppState, id: &str) {
    let compacted = state.compact_context(id, taguru::deadline::Deadline::unbounded());
    assert!(compacted.unwrap().passages_compacted);
    state.flush_dirty();
}

#[tokio::test]
async fn records_saved_right_after_a_restart_show_as_lag_beyond_the_shipped_snapshot() {
    let dir = scratch_dir("saved-after-restart");
    let id = {
        let state = state_for(&dir);
        let id = state.create("sake", Default::default()).unwrap();
        for source in ["first", "second", "third"] {
            associate_someone(&state, &id);
            store_a_passage(&state, &id, source);
        }
        save_both_lanes(&state, &id);
        id
    };
    let store = FlakyStore::over(&Arc::new(InMemory::new()));
    let listings_fail = Arc::clone(&store.listings_fail);
    let mut shipper = shipper_of(&dir, store).await;
    shipper.cycle().await.unwrap();

    *listings_fail.lock() = true;
    for _ in 0..2 {
        associate_someone(&shipper.state, &id);
    }
    store_a_passage(&shipper.state, &id, "fourth");
    save_both_lanes(&shipper.state, &id);
    for log in [".wal.jsonl", ".passages.wal.jsonl"] {
        let log = std::fs::metadata(dir.join(format!("{id}{log}"))).unwrap();
        assert_eq!(log.len(), 0);
    }
    shipper.refresh_lag().await;

    assert_eq!(lag_of_sake(&shipper.state, &id, "graph")[0], 2);
    assert_eq!(lag_of_sake(&shipper.state, &id, "passages")[0], 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_context_created_again_between_the_uploads_of_a_cycle_ships_whole_or_not_at_all() {
    let mut writer = LiveWriter::with_one_shipped_record("recreated-uploads", "none").await;
    writer.store_passage("first");
    writer.state.flush_dirty();
    writer.associate();
    let passage_log = format!("{}.passages.wal.jsonl", writer.id);
    let segments = lane_prefix(&gen_root(&StorePath::default(), 2), &passage_log);
    writer.started = Arc::default();
    writer.release = Arc::default();
    writer.store = Arc::new(PausingStore {
        inner: Arc::clone(&writer.store),
        pause_on: segments.join(segment_name(0, 1)),
        started: Arc::clone(&writer.started),
        release: Arc::clone(&writer.release),
    });
    writer.restart().await;
    writer.shipper.cycle().await.unwrap();
    let before = writer.restored().await;
    assert_eq!(before, contents(&writer.dir));

    writer.store_passage("second");
    writer
        .cycle_paused_by(|state, id| {
            state.delete(id).unwrap().unwrap();
            let created = state.create_if_absent(id, "sake", Default::default());
            assert!(created.unwrap());
            associate_someone(state, id);
        })
        .await;
    assert_eq!(writer.restored().await, before);

    writer.shipper.cycle().await.unwrap();
    assert_eq!(writer.restored().await, contents(&writer.dir));
}

struct DeletionUnderWay {
    proceed: std::sync::mpsc::Sender<()>,
    reader: std::thread::JoinHandle<()>,
    deletion: std::thread::JoinHandle<()>,
}

impl DeletionUnderWay {
    fn of(writer: &LiveWriter) -> Self {
        let (proceed, may_proceed) = std::sync::mpsc::channel();
        let (reading, is_reading) = std::sync::mpsc::channel();
        let (state, id) = (writer.state.clone(), writer.id.clone());
        let name = state.name_of_stem(&id);
        let reader = std::thread::spawn(move || {
            let read = state.write_context(&name, |_| {
                reading.send(()).unwrap();
                may_proceed.recv().unwrap();
            });
            read.unwrap();
        });
        is_reading.recv().unwrap();
        let state = writer.state.clone();
        let deletion = std::thread::spawn(move || state.delete(&id).unwrap().unwrap());
        let deadline = Instant::now() + Duration::from_secs(20);
        while writer.state.context_id_exists(&writer.id) {
            assert!(Instant::now() < deadline, "the deletion starts");
            std::thread::yield_now();
        }
        Self {
            proceed,
            reader,
            deletion,
        }
    }

    fn finish(self) {
        self.proceed.send(()).unwrap();
        self.reader.join().unwrap();
        self.deletion.join().unwrap();
    }
}

#[tokio::test]
async fn a_cycle_uploads_nothing_of_a_context_whose_deletion_is_under_way() {
    let mut writer = LiveWriter::with_one_shipped_record("deletion-under-way", "none").await;
    let before = writer.restored().await;
    let objects = async |store: &dyn ObjectStore| {
        let listed = store.list(None).map(|object| object.unwrap().location);
        listed.collect::<BTreeSet<_>>().await
    };
    let shipped = objects(&writer.store).await;

    let deletion = DeletionUnderWay::of(&writer);
    writer.shipper.cycle().await.unwrap();
    assert_eq!(objects(&writer.store).await, shipped);
    assert_eq!(writer.restored().await, before);

    deletion.finish();
    writer.shipper.cycle().await.unwrap();
    assert_eq!(writer.restored().await, contents(&writer.dir));
}

#[cfg(unix)]
#[tokio::test]
async fn a_file_read_while_its_context_is_created_again_is_not_uploaded() {
    use std::io::Write;
    use std::os::unix::fs::FileTypeExt;
    let mut writer = LiveWriter::with_one_shipped_record("recreated-mid-read", "none").await;
    let before = writer.restored().await;
    let images = async |store: &dyn ObjectStore| {
        let listed = store.list(None).map(|object| object.unwrap().location);
        let images = listed.filter(|key| std::future::ready(key.as_ref().contains(".ctx")));
        images.collect::<BTreeSet<_>>().await
    };
    let shipped = images(&writer.store).await;

    let image = writer.log(".ctx");
    std::fs::write(&image, b"image of the deleted context").unwrap();
    let scan = writer.shipper.scan().unwrap();
    std::fs::remove_file(&image).unwrap();
    let made = std::process::Command::new("mkfifo").arg(&image).status();
    assert!(made.unwrap().success());
    let (state, id, fifo) = (writer.state.clone(), writer.id.clone(), image.clone());
    let created_again = std::thread::spawn(move || {
        let mut being_read = std::fs::File::options().write(true).open(&fifo).unwrap();
        state.delete(&id).unwrap().unwrap();
        let created = state.create_if_absent(&id, "sake", Default::default());
        assert!(created.unwrap());
        being_read
            .write_all(b"image of the deleted context")
            .unwrap();
    });
    writer.shipper.ship_scan(scan).await.unwrap();
    let not_deleted = std::fs::metadata(&image).is_ok_and(|file| file.file_type().is_fifo());
    assert!(
        !not_deleted,
        "the shipper never opened the image, or deleting its context failed"
    );
    created_again.join().unwrap();

    assert_eq!(images(&writer.store).await, shipped);
    assert_eq!(writer.restored().await, before);

    writer.shipper.cycle().await.unwrap();
    assert_eq!(writer.restored().await, contents(&writer.dir));
}

#[tokio::test]
async fn a_context_being_created_again_does_not_share_a_manifest_with_the_deleted_one() {
    for scanned_during_the_deletion in [false, true] {
        let mut writer = LiveWriter::with_one_shipped_record("half-recreated", "none").await;
        writer.id = writer.state.create("deleted", Default::default()).unwrap();
        writer.restart().await;
        writer.shipper.cycle().await.unwrap();
        let before = writer.restored().await;

        let [image, sidecar] = [".ctx", ".meta.json"].map(|suffix| writer.log(suffix));
        let old_sidecar = std::fs::read_to_string(&sidecar).unwrap();
        std::fs::write(&sidecar, format!("{old_sidecar}\n")).unwrap();
        let scan = if scanned_during_the_deletion {
            let deletion = DeletionUnderWay::of(&writer);
            let scan = writer.shipper.scan().unwrap();
            deletion.finish();
            scan
        } else {
            let scan = writer.shipper.scan().unwrap();
            writer.state.delete(&writer.id).unwrap().unwrap();
            scan
        };
        std::fs::write(&sidecar, old_sidecar.replace("deleted", "reborn")).unwrap();
        std::fs::write(&image, b"image of the new context").unwrap();
        writer.shipper.ship_scan(scan).await.unwrap();

        assert_eq!(writer.restored().await, before);
    }
}

#[tokio::test]
async fn a_context_created_again_waits_for_its_schema_without_the_sidecar_of_the_deleted_one() {
    let mut writer = LiveWriter::with_one_shipped_record("recreated-schema", "none").await;
    let before = writer.restored().await;
    writer.state.delete(&writer.id).unwrap().unwrap();
    let created = writer
        .state
        .create_if_absent(&writer.id, "reborn", Default::default());
    assert!(created.unwrap());
    writer.associate();
    writer.state.flush_dirty();
    let schema = br#"{"half":"written"}"#;
    let sidecar = writer.log(".meta.json");
    let mut meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&sidecar).unwrap()).unwrap();
    meta["schema_digest"] = crate::sha256::sha256_hex(schema).into();
    std::fs::write(&sidecar, meta.to_string()).unwrap();
    writer.shipper.cycle().await.unwrap();
    assert_eq!(writer.restored().await, before);

    std::fs::write(writer.log(".schema.json"), schema).unwrap();
    writer.shipper.cycle().await.unwrap();
    assert_eq!(writer.restored().await, contents(&writer.dir));
}

#[tokio::test]
async fn the_first_manifest_keeps_the_older_state_of_a_context_whose_deletion_is_under_way() {
    let mut writer = LiveWriter::with_one_shipped_record("deletion-first-cycle", "none").await;
    let before = writer.restored().await;
    writer.restart().await;
    let deletion = DeletionUnderWay::of(&writer);
    writer.shipper.cycle().await.unwrap();
    let complete = complete_key(&gen_root(&StorePath::default(), 2));
    writer.store.head(&complete).await.unwrap();
    assert_eq!(writer.restored().await, before);

    deletion.finish();
    writer.shipper.cycle().await.unwrap();
    assert_eq!(writer.restored().await, contents(&writer.dir));
}

#[tokio::test]
async fn a_context_deleted_during_the_first_cycle_does_not_delay_the_first_manifest() {
    let mut writer = LiveWriter::with_one_shipped_record("deleted-first-cycle", "none").await;
    let deleted = writer.state.create("deleted", Default::default()).unwrap();
    writer.shipper.cycle().await.unwrap();
    writer.restart().await;
    let scan = writer.shipper.scan().unwrap();
    writer.state.delete(&deleted).unwrap().unwrap();
    writer.shipper.ship_scan(scan).await.unwrap();

    let complete = complete_key(&gen_root(&StorePath::default(), 2));
    writer.store.head(&complete).await.unwrap();
    assert_eq!(writer.restored().await, contents(&writer.dir));
}

#[tokio::test]
async fn a_context_created_again_is_not_released_by_what_the_deleted_one_shipped() {
    let mut writer = LiveWriter::with_one_shipped_record("recreated-position", "none").await;
    writer.associate();
    writer.associate();
    writer.shipper.cycle().await.unwrap();
    let is_released_up_to = |writer: &LiveWriter, seq| {
        let incarnation = writer.state.incarnation_of(&writer.id);
        let progress = &writer.shipper.progress;
        progress.allows_reset(&writer.log(GRAPH_LOG), incarnation, seq, 0)
    };
    assert!(is_released_up_to(&writer, 3));

    writer.state.delete(&writer.id).unwrap().unwrap();
    let created = writer
        .state
        .create_if_absent(&writer.id, "sake", Default::default());
    assert!(created.unwrap());
    writer.associate();
    assert!(!is_released_up_to(&writer, 1));

    writer.refused.set(&["wal.jsonl"]);
    writer.shipper.cycle().await.unwrap_err();
    assert!(!is_released_up_to(&writer, 1));

    writer.refused.set(&[]);
    writer.shipper.cycle().await.unwrap();
    writer.shipper.cycle().await.unwrap();
    assert_eq!(writer.restored().await, contents(&writer.dir));
    assert!(is_released_up_to(&writer, 1));
}

#[tokio::test]
async fn a_context_created_again_shows_records_equal_to_what_the_deleted_one_shipped_as_lag() {
    let writer = LiveWriter::with_one_shipped_record("recreated-same-records", "none").await;
    *writer.listings_fail.lock() = true;
    writer.state.delete(&writer.id).unwrap().unwrap();
    let created = writer
        .state
        .create_if_absent(&writer.id, "sake", Default::default());
    assert!(created.unwrap());
    writer.associate();

    writer.shipper.refresh_lag().await;

    assert_eq!(writer.lag("graph")[0], 1);
}

#[tokio::test]
async fn a_new_context_saved_before_any_manifest_was_read_shows_as_lag() {
    let (_store, dir, shipper) = shipper_with_undrained_hydration("saved-unread").await;
    let id = shipper.state.create("sake", Default::default()).unwrap();
    for source in ["first", "second"] {
        store_a_passage(&shipper.state, &id, source);
    }
    save_both_lanes(&shipper.state, &id);

    shipper.refresh_lag().await;

    assert_eq!(lag_of_sake(&shipper.state, &id, "passages")[0], 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_shipped_context_whose_deletion_is_under_way_shows_no_lag() {
    let writer = LiveWriter::with_one_shipped_record("deleting-shipped", "none").await;
    let deletion = DeletionUnderWay::of(&writer);

    writer.shipper.refresh_lag().await;

    assert_eq!(writer.lag("graph"), [0, 0]);
    deletion.finish();
}

#[tokio::test]
async fn records_in_a_first_manifest_whose_answer_was_lost_show_as_lag_until_the_next_one_lands() {
    let dir = scratch_dir("lost-answer-lag");
    let bucket = Arc::new(InMemory::new());
    let store = FlakyStore::over(&bucket);
    let (refused, puts_land_but_fail) = (store.refused.clone(), store.puts_land_but_fail.clone());
    let mut shipper = shipper_of(&dir, store).await;
    let id = shipper.state.create("sake", Default::default()).unwrap();
    associate_someone(&shipper.state, &id);
    refused.set(&["/complete"]);
    shipper.cycle().await.unwrap_err();

    refused.set(&[]);
    shipper.last_heartbeat = Some(Instant::now());
    *puts_land_but_fail.lock() = 1;
    shipper.cycle().await.unwrap_err();
    assert_eq!(count_objects(&bucket, "/complete").await, 1);
    let root = StorePath::default();
    assert!(shipper.lag.read_baseline(bucket.as_ref(), &root).await);
    assert_eq!(lag_of_sake(&shipper.state, &id, "graph")[0], 1);

    shipper.cycle().await.unwrap();

    assert_eq!(lag_of_sake(&shipper.state, &id, "graph")[0], 0);
    let _ = std::fs::remove_dir_all(&dir);
}
