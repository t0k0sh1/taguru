//! Optional semantic entry tier: embeddings over concept and label
//! GLOSSES — each name plus its heaviest graph facts, because a lone
//! word carries too little signal for sentence-trained embedding
//! models, and the graph already owns the context. Retrieval itself
//! stays structural; only the entry needs meaning. Configured via `TAGURU_EMBED_URL` /
//! `TAGURU_EMBED_MODEL` / `TAGURU_EMBED_API_KEY` against any
//! OpenAI-compatible `/embeddings` endpoint; absent config disables the
//! tier and resolve stays purely lexical.
//!
//! Vectors are a derived cache of (model × name), kept per `context` in a
//! `{name}.vectors.bin` sidecar — refreshed explicitly (POST
//! /contexts/{id}/embeddings/refresh), loaded on demand by the
//! semantic fallback, and discarded wholesale when the model changes —
//! or when its output width changes behind a stable model name (a
//! dimensions setting is a request-time parameter on modern models):
//! the sidecar records both, the refresh detects both, and the serve
//! paths refuse to score across either mismatch.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use taguru::deadline::{Deadline, DeadlineExceeded};

pub(crate) use crate::breaker::BreakerSnapshot;
use crate::breaker::{AttemptFailure, ProviderBreaker, rejects_this_input};

/// The embedding provider's circuit breaker: [`crate::breaker::ProviderBreaker`]
/// with `subject = "embedding provider"` (ADR 0006 §12 gives the
/// reranker its own instance of the same shared type, `rerank provider`).
pub(crate) type EmbedBreaker = ProviderBreaker;

/// Why a batch is being embedded: glosses entering the store (`Index`)
/// or a live cue looking things up (`Query`). Modern embedding APIs
/// (Cohere, Voyage) encode documents and queries asymmetrically; the
/// OpenAI request shape cannot carry the distinction, so the HTTP
/// provider forwards it as an `X-Taguru-Embed-Purpose` header for
/// bridging proxies to map (e.g. onto Cohere's `input_type`). Plain
/// OpenAI-compatible servers ignore the header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmbedPurpose {
    Index,
    Query,
}

impl EmbedPurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            EmbedPurpose::Index => "index",
            EmbedPurpose::Query => "query",
        }
    }
}

/// The process-wide "a stop signal has arrived" latch, cloned into
/// [`HttpEmbeddings`] so an in-flight provider wait is abandoned the
/// moment the graceful drain starts — the one blocking call in the
/// serve path that neither the request timeout nor the runtime can
/// preempt otherwise. Set once, never cleared: the process is exiting.
#[derive(Clone, Default)]
pub struct ShutdownFlag(Arc<AtomicBool>);

impl ShutdownFlag {
    pub fn begin(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn active(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// Anything that can turn short strings into vectors. The HTTP provider
/// is the real one; tests inject a deterministic mock.
pub trait EmbeddingProvider: Send + Sync {
    fn model(&self) -> &str;
    /// Returns one vector per input text, all the same dimension. Each
    /// attempt is bounded by the smaller of the provider timeout and
    /// `deadline`'s remaining budget, and the whole call gives up
    /// early once the deadline expires or the process starts shutting
    /// down.
    fn embed(
        &self,
        texts: &[&str],
        purpose: EmbedPurpose,
        deadline: Deadline,
    ) -> Result<Vec<Vec<f32>>, String>;
    /// The provider's circuit breaker, when it has one — the registry
    /// reads it for /metrics and its own fast-fail gate. Mocks keep
    /// the default `None` and stay breaker-free.
    fn breaker(&self) -> Option<&EmbedBreaker> {
        None
    }
}

/// OpenAI-compatible `/embeddings` client: `{model, input: [...]}` in,
/// `{data: [{embedding: [...]}]}` out.
pub struct HttpEmbeddings {
    url: String,
    model: String,
    api_key: Option<String>,
    agent: ureq::Agent,
    /// One attempt's wall-clock ceiling (`TAGURU_EMBED_TIMEOUT_SECS`);
    /// a request whose remaining budget is smaller shrinks the attempt
    /// to that budget.
    timeout: Duration,
    shutdown: ShutdownFlag,
    breaker: EmbedBreaker,
}

/// Transient provider failures retry this many times past the first
/// attempt, sleeping [`RETRY_INITIAL_BACKOFF`] then five times that.
/// Small on purpose: the refresh paths hold per-`context` refresh locks
/// across the round trip, and resolve's caller is an interactive
/// request — a provider that is down stays down; the retries are for
/// the blip, not the outage.
const RETRY_ATTEMPTS: usize = 2;
const RETRY_INITIAL_BACKOFF: Duration = Duration::from_millis(100);

/// How often the wait on a worker-thread attempt re-checks the
/// shutdown flag.
const SHUTDOWN_POLL: Duration = Duration::from_millis(50);

/// What `embed()` answers once the stop signal is up — before an
/// attempt starts, or mid-wait when the attempt is abandoned.
const SHUTDOWN_REFUSAL: &str = "the embedding call was abandoned: the server is shutting down";

/// One failed attempt: what to tell the caller, and whether trying
/// again could plausibly answer differently — a dropped connection, a
/// timeout, a 429 or a 5xx can; a 4xx refusal or a malformed response
/// body cannot.
struct Refusal {
    message: String,
    retryable: bool,
    why: AttemptFailure,
}

impl HttpEmbeddings {
    pub fn from_env(shutdown: ShutdownFlag) -> Option<Self> {
        let url = std::env::var("TAGURU_EMBED_URL").ok()?;
        // A URL without a model is almost certainly a typo, not a
        // deliberate choice — warn as `HttpReranker::from_env` does for
        // its own half-configuration, rather than leaving the lane off
        // with nothing in the boot log to say why.
        let Ok(model) = std::env::var("TAGURU_EMBED_MODEL") else {
            tracing::warn!(
                "TAGURU_EMBED_URL and TAGURU_EMBED_MODEL must both be set \
                 (url set: true, model set: false); the embedding lane stays off"
            );
            tracing::info!(taguru.reason = "vector_off", "taguru.degrade");
            return None;
        };
        let api_key = match crate::env::env_text("TAGURU_EMBED_API_KEY") {
            Ok(api_key) => api_key,
            Err(error) => {
                tracing::warn!("{error}; the embedding lane stays off");
                tracing::info!(taguru.reason = "vector_off", "taguru.degrade");
                return None;
            }
        };
        // The per-attempt ceiling (TAGURU_EMBED_TIMEOUT_SECS, default
        // 60): one provider round trip never runs longer — and a
        // request deadline tighter than this bounds the attempt
        // further still (see `supervised_attempt`). Floored to 1 like
        // the other second knobs.
        let timeout_secs = crate::env::env_number("TAGURU_EMBED_TIMEOUT_SECS", 60).max(1);
        let timeout = Duration::from_secs(timeout_secs as u64);
        Some(Self {
            url,
            model,
            api_key,
            agent: ureq::Agent::config_builder()
                .timeout_global(Some(timeout))
                .build()
                .into(),
            timeout,
            shutdown,
            breaker: EmbedBreaker::new("embedding provider"),
        })
    }
}

/// The one provider selection every entrance (serve, import,
/// taguru-code sync) shares. `TAGURU_EMBED_URL` unset = lane off, as
/// ever; the special value `local` (#474) picks the in-process
/// provider when the binary carries the (default) `local-embed`
/// feature, and
/// warns-then-disables when it does not — a URL scheme was ruled out
/// because `local` is not an endpoint, and silently treating it as
/// one would hand ureq a nonsense URL to fail on later; anything
/// else is an OpenAI-compatible endpoint, exactly as before.
pub fn provider_from_env(shutdown: ShutdownFlag) -> Option<Arc<dyn EmbeddingProvider>> {
    let url = std::env::var("TAGURU_EMBED_URL").ok()?;
    if url.eq_ignore_ascii_case("local") {
        #[cfg(feature = "local-embed")]
        {
            return match LocalEmbeddings::from_env(shutdown) {
                Ok(provider) => Some(Arc::new(provider) as Arc<dyn EmbeddingProvider>),
                Err(error) => {
                    // Operator guidance in the warn, plus ADR 0008
                    // §6.2's structured event beside it — the same
                    // human-line + `taguru.degrade` pairing the stdio
                    // bridge uses for `bridge_unreachable`.
                    tracing::warn!("TAGURU_EMBED_URL=local: {error}; the embedding lane stays off");
                    tracing::info!(taguru.reason = "vector_off", "taguru.degrade");
                    None
                }
            };
        }
        #[cfg(not(feature = "local-embed"))]
        {
            tracing::warn!(
                "TAGURU_EMBED_URL=local: this binary was built without the local-embed \
                 feature (--no-default-features); the embedding lane stays off"
            );
            tracing::info!(taguru.reason = "vector_off", "taguru.degrade");
            return None;
        }
    }
    HttpEmbeddings::from_env(shutdown)
        .map(|provider| Arc::new(provider) as Arc<dyn EmbeddingProvider>)
}

/// One local model `TAGURU_EMBED_URL=local` accepts. Compiled
/// feature-free so `taguru-code models` can teach what a default
/// build COULD run; the feature-gated provider below is its only
/// other reader, which leaves it dark in a default `taguru` server
/// build (hence the allow).
#[allow(dead_code)]
pub struct LocalModelInfo {
    pub name: &'static str,
    /// Size of the one-time download, in MiB: the full cache-directory
    /// footprint fastembed leaves behind (ONNX weights plus tokenizer
    /// and config files), measured empirically rather than read off
    /// the model card (issue #710, fastembed 6.0.0).
    pub download_mib: u32,
    pub dims: u32,
    pub multilingual: bool,
    /// Model-weight license. Commercial use must stay unrestricted
    /// (Apache-2.0/MIT only): cargo-deny audits crates, not weights,
    /// so this column IS the audit — check it before adding a row.
    pub license: &'static str,
    /// The e5 family scores properly only when texts carry the model
    /// card's `query: ` / `passage: ` markers; the provider applies
    /// them from [`EmbedPurpose`] when this is set.
    pub e5_prefix: bool,
    pub note: &'static str,
}

/// Supported local models, BEST PICK FIRST — `taguru-code models`
/// prints this order verbatim, and the unknown-name error recites the
/// same names. Keep the ordering an actual recommendation, not
/// insertion history.
#[allow(dead_code)]
pub const LOCAL_MODELS: [LocalModelInfo; 5] = [
    LocalModelInfo {
        name: "paraphrase-multilingual-minilm-l12-v2-q",
        download_mib: 241,
        dims: 384,
        multilingual: true,
        license: "Apache-2.0",
        e5_prefix: false,
        note: "default pick: smallest multilingual (Japanese included)",
    },
    LocalModelInfo {
        name: "multilingual-e5-small",
        download_mib: 465,
        dims: 384,
        multilingual: true,
        license: "MIT",
        e5_prefix: true,
        note: "retrieval-trained multilingual; stronger, twice the download",
    },
    LocalModelInfo {
        name: "all-minilm-l6-v2-q",
        download_mib: 23,
        dims: 384,
        multilingual: false,
        license: "Apache-2.0",
        e5_prefix: false,
        note: "smallest and fastest; English-only corpora",
    },
    LocalModelInfo {
        name: "bge-small-en-v1.5",
        download_mib: 128,
        dims: 384,
        multilingual: false,
        license: "MIT",
        e5_prefix: false,
        note: "stronger English retrieval than MiniLM",
    },
    LocalModelInfo {
        name: "multilingual-e5-base",
        download_mib: 1075,
        dims: 768,
        multilingual: true,
        license: "MIT",
        e5_prefix: true,
        note: "highest quality here; a 1 GiB download",
    },
];

/// Where local models actually land. fastembed lets `HF_HOME`
/// override any `with_cache_dir` it is handed, so this mirrors that
/// precedence rather than promising `~/.taguru/models` and being
/// wrong whenever a Hugging Face cache is already configured — the
/// path this resolves is the path that fills up, and `taguru-code
/// models` prints it. Feature-free (with the same allow rationale as
/// [`LOCAL_MODELS`]): the default `taguru` server build compiles it
/// dark.
#[allow(dead_code)]
pub fn model_cache_dir() -> Option<std::path::PathBuf> {
    #[cfg(unix)]
    let home = std::env::var_os("HOME");
    #[cfg(not(unix))]
    let home = std::env::var_os("USERPROFILE");
    cache_dir_from(std::env::var_os("HF_HOME"), home)
}

/// [`model_cache_dir`]'s precedence, pulled out as a pure function of
/// its two env values: real env vars are process-global and shared
/// across every test nextest runs in parallel, so setting them from a
/// test is flaky by construction — this is what a test can call
/// instead.
fn cache_dir_from(
    hf_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<std::path::PathBuf> {
    if let Some(hf_home) = hf_home.filter(|value| !value.is_empty()) {
        return Some(std::path::PathBuf::from(hf_home));
    }
    home.filter(|home| !home.is_empty()).map(|home| {
        std::path::PathBuf::from(home)
            .join(".taguru")
            .join("models")
    })
}

/// In-process provider (#474): a fastembed ONNX model,
/// downloaded once into [`model_cache_dir`] and run on the CPU — the
/// embedding lane with no external service to stand up. Selected by
/// `TAGURU_EMBED_URL=local` + `TAGURU_EMBED_MODEL` naming one of
/// [`LOCAL_MODELS`].
#[cfg(feature = "local-embed")]
mod local {
    use super::{
        Deadline, DeadlineExceeded, EmbedPurpose, EmbeddingProvider, LOCAL_MODELS, LocalModelInfo,
        SHUTDOWN_POLL, SHUTDOWN_REFUSAL, ShutdownFlag,
    };
    use parking_lot::Mutex;

    /// The one place a listed name becomes a fastembed model. Kept as
    /// a match beside the table (not in it) so the table stays
    /// feature-free; the tests below hold the two in lockstep.
    fn fastembed_model(name: &str) -> Option<fastembed::EmbeddingModel> {
        Some(match name {
            "paraphrase-multilingual-minilm-l12-v2-q" => {
                fastembed::EmbeddingModel::ParaphraseMLMiniLML12V2Q
            }
            "multilingual-e5-small" => fastembed::EmbeddingModel::MultilingualE5Small,
            "all-minilm-l6-v2-q" => fastembed::EmbeddingModel::AllMiniLML6V2Q,
            "bge-small-en-v1.5" => fastembed::EmbeddingModel::BGESmallENV15,
            "multilingual-e5-base" => fastembed::EmbeddingModel::MultilingualE5Base,
            _ => return None,
        })
    }

    fn supported() -> String {
        LOCAL_MODELS
            .iter()
            .map(|info| info.name)
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub struct LocalEmbeddings {
        model_name: String,
        /// From the table row: whether texts need the e5 family's
        /// `query: ` / `passage: ` markers prepended.
        e5_prefix: bool,
        /// The same drain latch the HTTP provider holds: a caller
        /// queued on the engine lock must notice the stop signal, not
        /// sit out another batch's inference first.
        shutdown: ShutdownFlag,
        /// fastembed's session, serialized behind a lock: one
        /// inference at a time is the current posture (the refresh
        /// paths batch internally, so parallel sessions would buy
        /// throughput at a memory multiple — a later measurement).
        engine: Mutex<fastembed::TextEmbedding>,
    }

    impl LocalEmbeddings {
        /// Loads (downloading on first use) the model named by
        /// `TAGURU_EMBED_MODEL`. Blocking by design: every caller
        /// constructs providers at boot, and a missing model is a
        /// boot-time condition an operator must see, not a per-request
        /// surprise.
        pub fn from_env(shutdown: ShutdownFlag) -> Result<LocalEmbeddings, String> {
            let name = std::env::var("TAGURU_EMBED_MODEL").map_err(|_| {
                format!(
                    "TAGURU_EMBED_MODEL must name the local model; supported: {}",
                    supported()
                )
            })?;
            LocalEmbeddings::from_parts(&name, shutdown)
        }

        /// The env-free core `from_env` wraps — also the smoke test's
        /// entrance, which must not race other tests over the real
        /// `TAGURU_EMBED_MODEL`.
        fn from_parts(name: &str, shutdown: ShutdownFlag) -> Result<LocalEmbeddings, String> {
            let info: &LocalModelInfo = LOCAL_MODELS
                .iter()
                .find(|info| info.name.eq_ignore_ascii_case(name))
                .ok_or_else(|| {
                    format!("unknown local model '{name}'; supported: {}", supported())
                })?;
            let model = fastembed_model(info.name)
                .expect("every LOCAL_MODELS row maps (held by the lockstep test)");
            let cache = super::model_cache_dir()
                .ok_or_else(|| "no home directory to cache the model under".to_string())?;
            let engine = fastembed::TextEmbedding::try_new(
                fastembed::TextInitOptions::new(model)
                    .with_cache_dir(cache)
                    .with_show_download_progress(true),
            )
            .map_err(|error| format!("loading local embedding model '{name}': {error}"))?;
            Ok(LocalEmbeddings {
                model_name: info.name.to_string(),
                e5_prefix: info.e5_prefix,
                shutdown,
                engine: Mutex::new(engine),
            })
        }
    }

    /// The finiteness gate the HTTP provider's `decode` applies at its
    /// boundary, applied to local inference's output too: a NaN or
    /// ±inf component would pass `PassageVectorStore::push` (which
    /// checks the width only) and sit in the live store as a row every
    /// `total_cmp`-ranked similarity places at one extreme — served as
    /// the top match until a disk reload's `from_bytes` finally
    /// refused it. Named here instead, like any malformed answer.
    fn reject_non_finite(vectors: Vec<Vec<f32>>) -> Result<Vec<Vec<f32>>, String> {
        for (index, vector) in vectors.iter().enumerate() {
            if let Some(position) = vector.iter().position(|value| !value.is_finite()) {
                return Err(format!(
                    "local embedding failed: entry {index} contains a non-finite component \
                     at {position}"
                ));
            }
        }
        Ok(vectors)
    }

    impl EmbeddingProvider for LocalEmbeddings {
        fn model(&self) -> &str {
            &self.model_name
        }

        fn embed(
            &self,
            texts: &[&str],
            purpose: EmbedPurpose,
            deadline: Deadline,
        ) -> Result<Vec<Vec<f32>>, String> {
            let span = crate::trace::span!(
                "taguru.embed",
                otel.kind = "client",
                taguru.embed.model = %self.model_name,
                taguru.embed.inputs = texts.len() as i64,
                taguru.embed.purpose = purpose.as_str(),
            );
            let _guard = span.enter();
            // The engine admits one batch at a time, so a caller can
            // spend its whole budget QUEUED behind someone else's
            // inference. Waiting is therefore chopped into
            // SHUTDOWN_POLL slices, each bounded by the remaining
            // budget, with both exits re-checked between slices —
            // the same contract the HTTP provider's supervised wait
            // keeps. Once the lock is held, deadline and shutdown are
            // checked once more; past that the batch rides to
            // completion (ONNX inference has no cancellation point),
            // bounded by batch size rather than a network's patience.
            let mut engine = loop {
                if self.shutdown.active() {
                    return Err(SHUTDOWN_REFUSAL.to_string());
                }
                if deadline.expired() {
                    return Err(DeadlineExceeded.to_string());
                }
                let slice = SHUTDOWN_POLL.min(deadline.remaining());
                if let Some(engine) = self.engine.try_lock_for(slice) {
                    break engine;
                }
            };
            if self.shutdown.active() {
                return Err(SHUTDOWN_REFUSAL.to_string());
            }
            if deadline.expired() {
                return Err(DeadlineExceeded.to_string());
            }
            if self.e5_prefix {
                // The e5 card's asymmetric markers — the same
                // distinction the HTTP provider can only hint at via
                // its purpose header, applied for real here.
                let marker = match purpose {
                    EmbedPurpose::Index => "passage: ",
                    EmbedPurpose::Query => "query: ",
                };
                let marked: Vec<String> =
                    texts.iter().map(|text| format!("{marker}{text}")).collect();
                return engine
                    .embed(marked, None)
                    .map_err(|error| format!("local embedding failed: {error}"))
                    .and_then(reject_non_finite);
            }
            engine
                .embed(texts, None)
                .map_err(|error| format!("local embedding failed: {error}"))
                .and_then(reject_non_finite)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::time::{Duration, Instant};

        /// The feature-free table and the feature-gated match must
        /// name the same models — a row added to one without the
        /// other would otherwise surface only as a runtime panic.
        /// Local inference output passes the same finiteness gate the
        /// HTTP provider applies at its boundary: a NaN or ±inf
        /// component is a named refusal, never a stored row.
        #[test]
        fn reject_non_finite_names_the_entry_and_component() {
            let clean = vec![vec![0.1, 0.2], vec![0.3, 0.4]];
            assert_eq!(reject_non_finite(clean.clone()).unwrap(), clean);
            assert!(reject_non_finite(Vec::new()).unwrap().is_empty());
            for (bad, position) in [(f32::NAN, 1), (f32::INFINITY, 0), (f32::NEG_INFINITY, 1)] {
                let mut vectors = clean.clone();
                vectors[1][position] = bad;
                let error = reject_non_finite(vectors).unwrap_err();
                assert_eq!(
                    error,
                    format!(
                        "local embedding failed: entry 1 contains a non-finite component at \
                         {position}"
                    ),
                    "{bad}"
                );
            }
        }

        #[test]
        fn every_listed_model_maps_to_a_fastembed_model() {
            for info in &LOCAL_MODELS {
                assert!(
                    fastembed_model(info.name).is_some(),
                    "{} is listed but unmapped",
                    info.name
                );
            }
        }

        #[test]
        fn supported_lists_every_local_model_by_name() {
            let listed = supported();
            for info in &LOCAL_MODELS {
                assert!(
                    listed.contains(info.name),
                    "{} missing from supported(): {listed}",
                    info.name
                );
            }
            assert_eq!(
                listed.matches(", ").count(),
                LOCAL_MODELS.len() - 1,
                "expected {} comma-separated entries: {listed}",
                LOCAL_MODELS.len()
            );
        }

        fn cosine(a: &[f32], b: &[f32]) -> f32 {
            let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
            let norm = |v: &[f32]| v.iter().map(|x| x * x).sum::<f32>().sqrt();
            dot / (norm(a) * norm(b))
        }

        /// The local provider's feasibility probe — downloads a real model
        /// (~30 MB, network) so it never runs in the default suite:
        /// `cargo test -- --ignored local_model`
        #[test]
        #[ignore = "downloads a model from Hugging Face; needs network"]
        fn local_model_embeds_with_sane_geometry() {
            let provider =
                LocalEmbeddings::from_parts("all-minilm-l6-v2-q", ShutdownFlag::default()).unwrap();
            let texts = [
                "a function that parses batches of records",
                "parse_batch reads one record batch",
                "the weather in Lisbon is sunny today",
            ];
            let started = Instant::now();
            let vectors = provider
                .embed(
                    &texts,
                    EmbedPurpose::Index,
                    Deadline::after(Duration::from_secs(60)),
                )
                .unwrap();
            let elapsed = started.elapsed();
            assert_eq!(vectors.len(), 3);
            assert_eq!(vectors[0].len(), 384, "MiniLM-L6 is 384-wide");
            assert!(vectors.iter().all(|v| v.len() == vectors[0].len()));
            let related = cosine(&vectors[0], &vectors[1]);
            let unrelated = cosine(&vectors[0], &vectors[2]);
            assert!(
                related > unrelated,
                "semantic neighbors must score above strangers: {related} vs {unrelated}"
            );
            eprintln!(
                "smoke: 3 texts in {:?} ({related:.3} related vs {unrelated:.3} unrelated)",
                elapsed
            );
        }
    }
}

#[cfg(feature = "local-embed")]
pub use local::LocalEmbeddings;

impl EmbeddingProvider for HttpEmbeddings {
    fn model(&self) -> &str {
        &self.model
    }

    fn embed(
        &self,
        texts: &[&str],
        purpose: EmbedPurpose,
        deadline: Deadline,
    ) -> Result<Vec<Vec<f32>>, String> {
        // A client span per provider round trip — the one downstream
        // call whose latency Taguru's own timings cannot explain. Runs
        // on the caller's thread (block_in_place), so a request span
        // in scope becomes its parent automatically. Retries stay
        // inside the one span: one logical embed, one client call.
        // `taguru.`-prefixed per ADR 0008 §5 (renamed from the bare
        // `"embed"`/`embed.*` this predates — no wire or test depends
        // on the old spelling).
        let span = crate::trace::span!(
            "taguru.embed",
            otel.kind = "client",
            taguru.embed.model = %self.model,
            taguru.embed.inputs = texts.len() as i64,
            taguru.embed.purpose = purpose.as_str(),
        );
        let _guard = span.enter();
        let mut backoff = RETRY_INITIAL_BACKOFF;
        let mut attempt = 0;
        loop {
            if self.shutdown.active() {
                return Err(SHUTDOWN_REFUSAL.to_string());
            }
            if deadline.expired() {
                return Err(DeadlineExceeded.to_string());
            }
            let admission = self.breaker.admit()?;
            let waiting_since = Instant::now();
            match self.supervised_attempt(texts, purpose, deadline) {
                AttemptOutcome::ShutDown => {
                    // No outcome to judge the provider by — release the
                    // admission (a claimed probe slot must not wedge)
                    // and report the drain, not the provider.
                    self.breaker.abandon(admission);
                    return Err(SHUTDOWN_REFUSAL.to_string());
                }
                AttemptOutcome::Finished(Ok(vectors)) => {
                    self.breaker.record(admission, true);
                    return Ok(vectors);
                }
                AttemptOutcome::Finished(Err(refusal)) => {
                    self.breaker
                        .record_failure(admission, waiting_since, refusal.why);
                    if refusal.retryable
                        && attempt < RETRY_ATTEMPTS
                        && !deadline.expired()
                        && !self.shutdown.active()
                    {
                        attempt += 1;
                        // Not `error =`: this fires inside the active
                        // `taguru.embed` span, and that field name is
                        // what tracing-opentelemetry special-cases into
                        // an exception event and an ERROR status (ADR
                        // 0008 §9) — which a retry that goes on to
                        // succeed must not leave behind.
                        tracing::warn!(
                            attempt,
                            of = RETRY_ATTEMPTS,
                            reason = %refusal.message,
                            "transient embedding failure; retrying"
                        );
                        std::thread::sleep(backoff.min(deadline.remaining()));
                        backoff *= 5;
                    } else {
                        return Err(refusal.message);
                    }
                }
            }
        }
    }

    fn breaker(&self) -> Option<&EmbedBreaker> {
        Some(&self.breaker)
    }
}

/// One worker-thread attempt's result — or the news that nobody stayed
/// to hear it.
enum AttemptOutcome {
    Finished(Result<Vec<Vec<f32>>, Refusal>),
    /// The stop signal arrived mid-wait: the worker thread is left to
    /// run out its own (bounded) timeout and exit; its result goes
    /// nowhere.
    ShutDown,
}

impl HttpEmbeddings {
    /// Runs one provider round trip on its own thread and waits for it,
    /// re-checking the shutdown flag every [`SHUTDOWN_POLL`]. A
    /// blocking ureq call cannot be interrupted — but the WAIT can be
    /// abandoned, which is what lets a graceful drain proceed the
    /// moment the stop signal lands instead of waiting out the
    /// provider timeout. The attempt itself is bounded by the smaller
    /// of the provider timeout and the deadline's remaining budget, so
    /// an abandoned worker exits on its own soon after.
    fn supervised_attempt(
        &self,
        texts: &[&str],
        purpose: EmbedPurpose,
        deadline: Deadline,
    ) -> AttemptOutcome {
        let call = Arc::new(AttemptCall {
            agent: self.agent.clone(),
            url: self.url.clone(),
            api_key: self.api_key.clone(),
            body: serde_json::json!({ "model": self.model, "input": texts }).to_string(),
            purpose,
            timeout: self.timeout.min(deadline.remaining()),
            deadline,
            expected: texts.len(),
        });
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = {
            let call = Arc::clone(&call);
            move || {
                let _ = sender.send(call.run());
            }
        };
        if std::thread::Builder::new()
            .name("taguru-embed".to_string())
            .spawn(worker)
            .is_err()
        {
            // No thread to be had (fd/memory pressure): run inline.
            // Loses only the shutdown abandon, never the deadline
            // bound the call itself carries.
            return AttemptOutcome::Finished(call.run());
        }
        loop {
            match receiver.recv_timeout(SHUTDOWN_POLL) {
                Ok(outcome) => return AttemptOutcome::Finished(outcome),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if self.shutdown.active() {
                        return AttemptOutcome::ShutDown;
                    }
                }
                // The worker panicking would drop its sender; ureq does
                // not panic on I/O failure, so this names a bug rather
                // than a provider state.
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return AttemptOutcome::Finished(Err(Refusal {
                        message: "the embedding worker thread died mid-call".to_string(),
                        retryable: false,
                        why: AttemptFailure::ProviderFailed,
                    }));
                }
            }
        }
    }
}

/// Everything one provider round trip needs, owned outright, so the
/// attempt can run on a worker thread the caller is free to stop
/// waiting on.
struct AttemptCall {
    agent: ureq::Agent,
    url: String,
    api_key: Option<String>,
    body: String,
    purpose: EmbedPurpose,
    /// This attempt's whole-call ceiling: the provider timeout, or the
    /// request's remaining budget when that is tighter.
    timeout: Duration,
    deadline: Deadline,
    expected: usize,
}

impl AttemptCall {
    /// One provider round trip, classified for the retry loop above.
    fn run(&self) -> Result<Vec<Vec<f32>>, Refusal> {
        // Everything past the transport is a hard refusal: a malformed
        // body will be malformed again.
        let hard = |message: String| Refusal {
            message,
            retryable: false,
            why: AttemptFailure::ProviderFailed,
        };
        let mut request = self
            .agent
            .post(&self.url)
            .config()
            .timeout_global(Some(self.timeout))
            .build()
            .header("Content-Type", "application/json")
            .header("X-Taguru-Embed-Purpose", self.purpose.as_str());
        if let Some(key) = &self.api_key {
            request = request.header("Authorization", format!("Bearer {key}"));
        }
        // The messages stay clear of the provider URL: these strings
        // travel to CLIENTS in 502 bodies (refresh, resolve's semantic
        // tier), and the endpoint an operator configured is
        // infrastructure detail, not client business. The status code /
        // transport kind is what a caller can act on.
        let response = request.send(self.body.as_str()).map_err(|error| {
            let (message, retryable, why) = match &error {
                // Overload and server-side failure answer differently
                // in a moment; a 4xx refusal does not.
                ureq::Error::StatusCode(code) => (
                    format!("embedding provider answered HTTP {code}"),
                    *code == 429 || *code >= 500,
                    if rejects_this_input(*code) {
                        AttemptFailure::RejectedThisInput
                    } else {
                        AttemptFailure::ProviderFailed
                    },
                ),
                // Dropped connections and timeouts are the blip the
                // retries exist for.
                transport => (
                    format!("embedding provider unreachable ({transport})"),
                    true,
                    if matches!(transport, ureq::Error::Timeout(_)) && self.deadline.expired() {
                        AttemptFailure::CutByOurDeadline
                    } else {
                        AttemptFailure::ProviderFailed
                    },
                ),
            };
            Refusal {
                message,
                retryable,
                why,
            }
        })?;
        decode(response, self.expected).map_err(hard)
    }
}

/// Decodes one successful response into per-input vectors (`expected`
/// of them).
fn decode(
    response: ureq::http::Response<ureq::Body>,
    expected: usize,
) -> Result<Vec<Vec<f32>>, String> {
    // ureq's `read_to_string`/`read_json` cap their reads at 10 MiB,
    // below the largest honest reply — and the agent's 60s timeout
    // bounds time, not bytes, so a misbehaving or misaddressed
    // provider must not get an unbounded buffer either. Read through
    // an explicit cap instead: 64 MiB clears the largest honest
    // reply several times over (128 inputs × 4096 dims × ~24 JSON
    // bytes per component ≈ 13 MiB) while keeping the buffer finite.
    const MAX_RESPONSE_BYTES: u64 = 64 * 1024 * 1024;
    let mut body = Vec::new();
    {
        use std::io::Read;
        response
            .into_body()
            .into_reader()
            .take(MAX_RESPONSE_BYTES + 1)
            .read_to_end(&mut body)
            .map_err(|error| format!("embedding response unreadable: {error}"))?;
    }
    if body.len() as u64 > MAX_RESPONSE_BYTES {
        return Err(format!(
            "embedding response is larger than {MAX_RESPONSE_BYTES} bytes; \
                 refusing to buffer it"
        ));
    }
    let parsed: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|error| format!("embedding response unreadable: {error}"))?;
    let data = parsed
        .get("data")
        .and_then(|d| d.as_array())
        .ok_or("embedding response carries no data array")?;
    if data.len() != expected {
        return Err(format!(
            "embedding response returned {} vectors for {expected} inputs",
            data.len(),
        ));
    }
    // A provider or proxy may return `data` out of input order; each
    // entry's `index` names the input it belongs to (the OpenAI
    // embedding contract). Place each vector at its index rather than
    // trust array order, so a reordered response cannot silently pair
    // every embedding with the wrong text. An entry that omits `index`
    // falls back to its array position — the old, order-trusting
    // behavior, so a provider that never sends `index` still works.
    let mut slots: Vec<Option<Vec<f32>>> = vec![None; expected];
    let mut width: Option<usize> = None;
    for (position, item) in data.iter().enumerate() {
        let index = item
            .get("index")
            .and_then(serde_json::Value::as_u64)
            .and_then(|index| usize::try_from(index).ok())
            .unwrap_or(position);
        if index >= slots.len() {
            return Err(format!(
                "embedding response index {index} out of range for {expected} inputs"
            ));
        }
        let embedding = item
            .get("embedding")
            .and_then(|e| e.as_array())
            .ok_or("embedding entry carries no vector")?;
        // Every other malformed shape here (missing vector, wrong
        // width, out-of-range or repeated index) fails the whole
        // response rather than patching around it; a non-numeric
        // component gets the same treatment instead of silently
        // becoming 0.0 and corrupting the stored vector's geometry.
        let mut vector: Vec<f32> = embedding
            .iter()
            .map(|component| {
                let value = component.as_f64().ok_or_else(|| {
                    format!("embedding entry {index} contains a non-numeric component")
                })? as f32;
                // A finite f64 past f32::MAX casts to ±inf; carried
                // into `normalize` it poisons the stored vector (inf
                // becomes NaN, or a norm that overflows and zeroes
                // every component). Name it at the boundary like any
                // other malformed component instead of persisting it.
                if !value.is_finite() {
                    return Err(format!(
                        "embedding entry {index} contains an out-of-range component"
                    ));
                }
                Ok(value)
            })
            .collect::<Result<_, _>>()?;
        // One response, one model, one width. A mixed-width response
        // is a provider bug; carried into a store it would feed
        // `similarity` mismatched dimensions later, which score as
        // nothing — better to name the bug at the boundary.
        match width {
            None => width = Some(vector.len()),
            Some(expected) if expected != vector.len() => {
                return Err(format!(
                    "embedding response mixes vector widths ({expected} and {})",
                    vector.len()
                ));
            }
            Some(_) => {}
        }
        normalize(&mut vector)?;
        if slots[index].replace(vector).is_some() {
            return Err(format!("embedding response repeated index {index}"));
        }
    }
    // No slot can remain empty here — the count matched and no index
    // repeated — but guard rather than unwrap so a response that both
    // omits `index` and collides two entries onto one position fails
    // cleanly instead of panicking.
    slots
        .into_iter()
        .enumerate()
        .map(|(index, slot)| {
            slot.ok_or_else(|| format!("embedding response missing index {index}"))
        })
        .collect()
}

/// Scales a vector to unit length, so similarity is a plain dot
/// product. A zero vector is left as-is — there is nothing to scale
/// toward, and an all-zero embedding is a legitimate (if useless)
/// value, not an error.
///
/// A non-finite norm is rejected outright rather than silently left
/// unnormalized. Accumulating in f64 (a large but finite f32
/// component squares past f32::MAX, overflowing an f32 sum of squares
/// to +inf) keeps this unreachable for any realistic width given the
/// caller's own component-by-component finiteness check — but should
/// that guard ever lapse, a NaN- or Inf-carrying vector must not
/// reach the store silently: every similarity score computed against
/// it downstream would be corrupted, invisibly, until then.
pub fn normalize(vector: &mut [f32]) -> Result<(), String> {
    let norm = vector
        .iter()
        .map(|v| f64::from(*v) * f64::from(*v))
        .sum::<f64>()
        .sqrt() as f32;
    if !norm.is_finite() {
        return Err(format!("embedding vector norm is not finite: {norm}"));
    }
    if norm > 0.0 {
        for value in vector.iter_mut() {
            *value /= norm;
        }
    }
    Ok(())
}

/// Cosine similarity of two unit vectors (a dot product).
///
/// Widths must agree: `zip` would silently truncate to the shorter
/// side, turning a dimension mismatch (a provider changing output
/// width behind a stable model name) into a plausible-looking but
/// meaningless score. No signal is the honest answer.
pub fn similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// name → (gloss hash, unit vector). The hash is of the gloss the
/// vector was computed from, so a refresh re-embeds exactly the names
/// whose graph context changed.
pub type VectorTable = HashMap<String, (u64, Vec<f32>)>;

/// One `context`'s name vectors: a derived cache keyed by the model that
/// produced it. Wholesale discarded on model change — vectors from two
/// models must never be compared.
#[derive(Debug, Default, Clone)]
pub struct VectorStore {
    pub model: String,
    pub concepts: VectorTable,
    pub labels: VectorTable,
}

const VECTOR_MAGIC: &[u8; 8] = b"TAGURUV3";
/// The pre-#133 gloss header, model only — no dimension field. Accepted
/// on load (the width is taken from the rows themselves, which the same
/// load verifies are uniform) and stamped to the current header by the
/// next save, so the upgrade costs no provider spend.
const LEGACY_VECTOR_MAGIC: &[u8; 8] = b"TAGURUV2";

impl VectorStore {
    /// The one dimension every stored row shares — `None` while nothing
    /// is stored. Uniformity is an invariant, enforced at both ends: a
    /// refresh drops rows that disagree with their batch and wipes the
    /// store on a width change, and `from_bytes` refuses a file whose
    /// rows mix widths — so the first row speaks for all of them.
    pub fn width(&self) -> Option<usize> {
        self.concepts
            .values()
            .chain(self.labels.values())
            .map(|(_, vector)| vector.len())
            .next()
    }
    /// Reads a sidecar, returning an empty store on any problem — a
    /// corrupt vector cache costs a re-embed, never an outage. A read
    /// failure other than "not written yet" is warned by
    /// [`crate::storage::read_sidecar`] — otherwise a permanently
    /// unreadable sidecar pays a full re-embed every residency with
    /// nothing in the logs to say why.
    ///
    /// A thin wrapper over [`VectorStore::load_checked`] for a test
    /// reading a sidecar back to assert its contents, which does not
    /// care whether an empty result would mean "nothing written yet"
    /// or "a read failed" — production code always goes through
    /// `load_checked` directly (`AppState::entry_vectors`), the caller
    /// that does care.
    #[cfg(test)]
    pub fn load(path: &Path) -> Self {
        Self::load_checked(path).unwrap_or_default()
    }

    /// Like [`VectorStore::load`], but reports a genuine read failure
    /// as `Err(())` instead of folding it into the same empty default
    /// a cold, never-embedded `context` also returns — the distinction
    /// [`AppState::entry_vectors`](crate::registry::AppState) needs to
    /// quarantine a disk hiccup (issue #677 item 3) instead of caching
    /// its empty answer as if the `context` were genuinely bare.
    pub fn load_checked(path: &Path) -> Result<Self, ()> {
        match crate::storage::read_sidecar_checked(path, "vector store")? {
            Some(bytes) => Ok(Self::from_bytes(&bytes).unwrap_or_else(|| {
                tracing::warn!("ignoring corrupt vector store at {}", path.display());
                Self::default()
            })),
            None => Ok(Self::default()),
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        crate::storage::write_atomic(path, &self.to_bytes())
    }

    /// Rough resident bytes when this store is held in memory, so the
    /// cache budget can account for it.
    pub fn footprint(&self) -> usize {
        const ENTRY_OVERHEAD: usize = 64;
        let table = |table: &VectorTable| -> usize {
            table
                .iter()
                .map(|(name, (_, vector))| name.len() + vector.len() * 4 + ENTRY_OVERHEAD)
                .sum()
        };
        table(&self.concepts) + table(&self.labels)
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(VECTOR_MAGIC);
        write_string(&mut out, &self.model);
        out.extend_from_slice(&(self.width().unwrap_or(0) as u32).to_le_bytes());
        write_table(&mut out, &self.concepts);
        write_table(&mut out, &self.labels);
        out
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let mut pos = 0usize;
        let magic = bytes.get(..8)?;
        let legacy = magic == LEGACY_VECTOR_MAGIC;
        if !legacy && magic != VECTOR_MAGIC {
            return None;
        }
        pos += 8;
        let model = read_string(bytes, &mut pos)?;
        let declared = if legacy {
            None
        } else {
            Some(read_u32(bytes, &mut pos)? as usize)
        };
        let concepts = read_table(bytes, &mut pos)?;
        let labels = read_table(bytes, &mut pos)?;
        if pos != bytes.len() {
            return None;
        }
        let store = Self {
            model,
            concepts,
            labels,
        };
        // Rows mixing widths cannot come from any honest writer, and
        // served they would feed `similarity` mismatched dimensions —
        // rows that score as silent zeros. Same for a header whose
        // declared width disagrees with the rows under it: corrupt,
        // re-embed, never serve.
        let width = store.width();
        let uniform = store
            .concepts
            .values()
            .chain(store.labels.values())
            .all(|(_, vector)| Some(vector.len()) == width);
        if !uniform || declared.is_some_and(|declared| declared != width.unwrap_or(0)) {
            return None;
        }
        Some(store)
    }
}

/// One embedded row's identity: the source id attributions carry, the
/// paragraph's position within that source's current split, and the
/// FNV-1a hash of exactly its bytes — the staleness detector, same as
/// gloss vectors. `question_hash` discriminates doc2query rows: a
/// paragraph can carry several vectors (its own text plus each stored
/// question, all pointing AT the paragraph), and without the
/// discriminator they would share one key and collapse into a single
/// carried-forward row on refresh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassageKey {
    pub source: String,
    pub index: u32,
    pub hash: u64,
    /// `None` = the paragraph text's own row; `Some(fnv1a(question))`
    /// = a question row for that paragraph.
    pub question_hash: Option<u64>,
}

const PASSAGE_VECTOR_MAGIC: &[u8; 8] = b"TAGURUP2";
/// The pre-doc2query row format. Discarded politely on load — the same
/// wholesale-discard contract as a model change: the next refresh
/// re-embeds, nothing is lost but provider spend.
const LEGACY_PASSAGE_VECTOR_MAGIC: &[u8; 8] = b"TAGURUP1";

/// Below this many rows, [`PassageVectorStore::top_matches`] sweeps
/// every row exactly — the flat layout already IS a fine index at
/// that scale, and exact ranking is worth more than the fraction of a
/// millisecond an approximation would save. At or above it, an
/// approximate [`PassageAnnIndex`] narrows the sweep instead of
/// scanning every row on every query.
///
/// Calibrated by `passage_ann_threshold_calibration_sweep` (run it
/// after touching the index): at 10k rows the exact sweep costs
/// 6–14 ms of read-fenced CPU per query (dim 768–1536) against
/// <1 ms for the index at ~100% measured recall@10, and the one-time
/// lazy build (0.6–1.3 s) fits comfortably inside a request budget —
/// which the build at the old 50k threshold (7–15 s) did not reliably
/// do. Sits at half [`crate::registry::DEFAULT_PASSAGE_VECTOR_LIMIT`]
/// so the index engages in default configuration with headroom (a
/// `const` assertion beside that limit pins the relationship).
pub const PASSAGE_ANN_THRESHOLD: usize = 10_000;

/// How often a search waiting on someone ELSE's ANN build (the lock
/// in [`PassageVectorStore::ensure_ann_index`]) re-checks its own
/// deadline — the same shape as `LocalEmbeddings::embed`'s
/// `SHUTDOWN_POLL` wait on its engine lock.
const ANN_LOCK_POLL: Duration = Duration::from_millis(50);

/// Paragraph vectors for one `context`, `{stem}.pvectors.bin`. Unlike
/// the gloss [`VectorStore`] this is a FLAT table — one contiguous
/// `Vec<f32>` of unit rows — because every query scans all of it (a
/// nearest-neighbor sweep has no point lookups), and at 10⁴–10⁵ rows
/// sequential prefetch is what the scan lives on. Kept separate from
/// the gloss store on purpose: glosses are small and ride every
/// resolve, paragraphs are big and ride only passage search — one
/// file, one Arc, one budget entry each, so neither pays for the
/// other. Same derived-cache contract: corrupt means re-embed, never
/// an outage, and a model change discards it wholesale.
#[derive(Debug, Default)]
pub struct PassageVectorStore {
    pub model: String,
    dim: usize,
    keys: Vec<PassageKey>,
    data: Vec<f32>,
    /// Built lazily by the first search that needs it (see
    /// [`Self::top_matches`]) and cached for this store's lifetime —
    /// nested here rather than beside it in the registry's `Entry` so
    /// the index's lifetime is tied to the exact rows it was built
    /// from: a refresh replaces the whole `Arc<PassageVectorStore>`
    /// rather than mutating this one, so there is no separate
    /// generation to invalidate this against. A concurrent search
    /// waits on this lock only up to [`ANN_LOCK_POLL`] slices of its
    /// OWN deadline (see [`Self::ensure_ann_index`]) rather than
    /// blocking through the whole build — the exact sweep it falls
    /// back to is a fine substitute, never a degraded one.
    ann: Mutex<Option<Arc<PassageAnnIndex>>>,
}

impl PassageVectorStore {
    pub fn new(model: &str) -> Self {
        Self {
            model: model.to_string(),
            ..Default::default()
        }
    }

    /// Appends one row. The first row fixes the dimension; a
    /// mismatched later row is a provider bug and is dropped loudly
    /// rather than corrupting the flat layout.
    pub fn push(&mut self, key: PassageKey, vector: Vec<f32>) {
        if self.keys.is_empty() {
            self.dim = vector.len();
        }
        if vector.len() != self.dim || self.dim == 0 {
            tracing::warn!(
                "dropping a {}-dim passage vector from a {}-dim store",
                vector.len(),
                self.dim
            );
            return;
        }
        self.keys.push(key);
        self.data.extend_from_slice(&vector);
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// The store's row dimension — 0 until the first row lands. The
    /// serve path compares a query vector against this before sweeping:
    /// a mismatched width matches nothing (`similarity` scores it 0.0),
    /// and that silence must be named, not served as an empty page.
    pub fn dim(&self) -> usize {
        self.dim
    }

    /// Every (key, unit row) pair, in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&PassageKey, &[f32])> {
        self.keys
            .iter()
            .zip(self.data.chunks_exact(self.dim.max(1)))
    }

    /// Whether `top_matches(_, pool)` would consult the
    /// [`PassageAnnIndex`] (deadline aside) — the same two-part
    /// condition `top_matches` checks: a narrower-than-whole-store
    /// request, at or above [`PASSAGE_ANN_THRESHOLD`]. Exposed so a
    /// caller that needs to replay several pool sizes through the
    /// exact SAME path a search would take (`explain_passage_search`,
    /// #601) can tell, per pool, whether that means calling back into
    /// `top_matches` or — below the threshold, or at `limit >= len()`
    /// — safely taking a prefix of its own single unbounded sweep,
    /// which is byte-for-byte what the exact path would return anyway.
    pub(crate) fn approximates(&self, pool: usize) -> bool {
        pool < self.len() && self.len() >= PASSAGE_ANN_THRESHOLD
    }

    /// Fixed per-row bookkeeping [`Self::footprint`] charges on top of a
    /// row's floats and source-name bytes: the `PassageKey` itself plus
    /// its share of the `keys` Vec — a rough constant, not a measurement.
    const KEY_OVERHEAD: usize = 48;

    /// What one `dim`-wide row keyed by a `source_len`-byte source name
    /// adds to [`Self::footprint`]. Pure arithmetic, so `estimate` can
    /// project a store's footprint without allocating the rows it
    /// projects; `footprint` is defined as the sum of this over every
    /// row, so the two cannot drift. Saturating because `estimate` feeds
    /// it an arbitrary user-supplied `dim` — a real store's rows are far
    /// from the limit.
    pub(crate) fn row_footprint(dim: usize, source_len: usize) -> usize {
        dim.saturating_mul(4)
            .saturating_add(source_len)
            .saturating_add(Self::KEY_OVERHEAD)
    }

    /// Rough resident bytes when held in memory, for the cache budget.
    pub fn footprint(&self) -> usize {
        self.keys
            .iter()
            .map(|key| Self::row_footprint(self.dim, key.source.len()))
            .sum()
    }

    /// Top `limit` rows by cosine against a unit query. Ties break by
    /// (source, index) ascending for deterministic output; a query of
    /// the wrong dimension matches nothing.
    ///
    /// `eligible` is the pre-lane source filter (#167): only rows
    /// whose source is in the set are scored and served. Cluster
    /// lists have no source locality, so the ANN path applies the
    /// same row-level membership check the exact sweep does — it just
    /// keeps pulling clusters until the oversample target is met among
    /// ELIGIBLE rows (or every cluster is in), so a filter can starve
    /// recall only when the corpus itself runs out of eligible rows.
    ///
    /// A caller asking for every row (`limit >= len()`, as
    /// `explain_passage_search` always does) always gets an exact
    /// sweep — the only way to honestly return every row is to look at
    /// every row. Below [`PASSAGE_ANN_THRESHOLD`] every caller does,
    /// full stop. At or above it, a narrower request instead consults
    /// a [`PassageAnnIndex`] built lazily here (within `deadline`) and
    /// cached on this store for as long as it lives. A `deadline` too
    /// tight to build the index yet falls back to the same exact sweep
    /// — approximation is an optimization here, never a requirement.
    pub fn top_matches(
        &self,
        query: &[f32],
        limit: usize,
        deadline: Deadline,
        eligible: Option<&std::collections::BTreeSet<String>>,
    ) -> Vec<(&PassageKey, f32)> {
        if self.dim == 0 || query.len() != self.dim {
            return Vec::new();
        }
        // On the semantic lane's own scoped thread (`registry/search.rs`'s
        // `thread::scope`), whose `taguru.search.bm25`-style parent is
        // already re-entered by the caller — this only needs its own
        // span, not the parent hand-off (ADR 0008 §6.2).
        let span = crate::trace::span!(
            "taguru.search.ann",
            otel.kind = "internal",
            // The EFFECTIVE pool cap, not the raw request: explain's
            // sweep passes `usize::MAX` for "everything"
            // (`registry/search.rs`), which a bare `as i64` would
            // record as -1. Clamping to the row count loses nothing —
            // a sweep can never return more rows than exist.
            taguru.search.pool = limit.min(self.len()) as i64,
            taguru.search.rows = self.len() as i64,
            taguru.search.exact = tracing::field::Empty,
            taguru.search.hits = tracing::field::Empty,
        );
        let _guard = span.enter();
        let hits = if self.approximates(limit)
            && let Some(index) = self.ensure_ann_index(deadline)
        {
            span.record("taguru.search.exact", false);
            index.search(self, query, limit, eligible)
        } else {
            span.record("taguru.search.exact", true);
            self.exact_top_matches(query, limit, eligible)
        };
        span.record("taguru.search.hits", hits.len() as i64);
        hits
    }

    /// The linear cosine sweep [`Self::top_matches`] takes below
    /// [`PASSAGE_ANN_THRESHOLD`], and always for a `limit` covering the
    /// whole store — the flat layout alone IS a fine index at that
    /// scale or for that shape of query.
    fn exact_top_matches(
        &self,
        query: &[f32],
        limit: usize,
        eligible: Option<&std::collections::BTreeSet<String>>,
    ) -> Vec<(&PassageKey, f32)> {
        let mut scored: Vec<(&PassageKey, f32)> = self
            .iter()
            .filter(|(key, _)| eligible.is_none_or(|set| set.contains(&key.source)))
            .map(|(key, row)| (key, similarity(query, row)))
            .collect();
        scored.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| a.0.source.cmp(&b.0.source))
                .then_with(|| a.0.index.cmp(&b.0.index))
        });
        scored.truncate(limit);
        scored
    }

    /// Whether the ANN index has been built yet — the observable side
    /// effect a caller outside this module can check (`ann` itself is
    /// private) to tell "consulted `top_matches` for real" apart from
    /// "took a cheaper equivalent path" without depending on result
    /// contents, which the two paths can share even when only one of
    /// them actually touched the index (`registry::search`'s explain
    /// tests, #601 item 2).
    #[cfg(test)]
    pub(crate) fn ann_built(&self) -> bool {
        self.ann.lock().is_some()
    }

    /// The cached index, building it first if this is the first search
    /// to need one. `None` when `deadline` is already spent, or when
    /// it runs out while waiting on a build already in progress on
    /// another thread — either way the caller falls back to the exact
    /// sweep for just this call and tries again next time.
    fn ensure_ann_index(&self, deadline: Deadline) -> Option<Arc<PassageAnnIndex>> {
        // Try FIRST, check the deadline only on a miss: an
        // uncontended lock always wins immediately regardless of the
        // slice passed, so a spent deadline still gets the CACHED
        // index rather than being pushed onto the exact sweep for
        // nothing. Only a genuine wait — someone else is mid-build —
        // is what a spent deadline should cut short, so this caller
        // can fall back to its own exact sweep instead of blocking
        // through a build (0.6–1.3 s at [`PASSAGE_ANN_THRESHOLD`]) it
        // has no visibility into.
        let mut cached = loop {
            if let Some(guard) = self
                .ann
                .try_lock_for(ANN_LOCK_POLL.min(deadline.remaining()))
            {
                break guard;
            }
            if deadline.expired() {
                return None;
            }
        };
        if let Some(index) = &*cached {
            return Some(Arc::clone(index));
        }
        if deadline.expired() {
            return None;
        }
        let index = Arc::new(PassageAnnIndex::build(self, deadline));
        *cached = Some(Arc::clone(&index));
        Some(index)
    }

    /// Reads the sidecar, returning an empty store on any problem — a
    /// corrupt vector cache costs a re-embed, never an outage. A
    /// pre-doc2query file (TAGURUP1) is discarded the same way, minus
    /// the alarm: it is an upgrade, not corruption. A read failure
    /// other than "not written yet" is warned by
    /// [`crate::storage::read_sidecar`] — otherwise a permanently
    /// unreadable sidecar pays a full re-embed every residency with
    /// nothing in the logs to say why.
    ///
    /// A thin wrapper over [`PassageVectorStore::load_checked`] for a
    /// test reading a sidecar back to assert its contents, which does
    /// not care whether an empty result would mean "nothing written
    /// yet" or "a read failed" — production code always goes through
    /// `load_checked` directly (`AppState::entry_passage_vectors`), the
    /// caller that does care.
    #[cfg(test)]
    pub fn load(path: &Path) -> Self {
        Self::load_checked(path).unwrap_or_default()
    }

    /// Like [`PassageVectorStore::load`], but reports a genuine read
    /// failure as `Err(())` instead of folding it into the same empty
    /// default a cold, never-embedded `context` also returns — the
    /// distinction
    /// [`AppState::entry_passage_vectors`](crate::registry::AppState)
    /// needs to quarantine a disk hiccup (issue #677 item 3) instead of
    /// caching its empty answer as if the `context` genuinely had no
    /// passages embedded.
    pub fn load_checked(path: &Path) -> Result<Self, ()> {
        match crate::storage::read_sidecar_checked(path, "passage vector store")? {
            Some(bytes) => Ok(Self::from_bytes(&bytes).unwrap_or_else(|| {
                if bytes.get(..8) == Some(LEGACY_PASSAGE_VECTOR_MAGIC.as_slice()) {
                    tracing::info!(
                        "passage vectors at {} predate doc2query; re-embedding",
                        path.display()
                    );
                } else {
                    tracing::warn!(
                        "ignoring corrupt passage vector store at {}",
                        path.display()
                    );
                }
                Self::default()
            })),
            None => Ok(Self::default()),
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        crate::storage::write_atomic(path, &self.to_bytes())
    }

    fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(PASSAGE_VECTOR_MAGIC);
        write_string(&mut out, &self.model);
        out.extend_from_slice(&(self.dim as u32).to_le_bytes());
        out.extend_from_slice(&(self.keys.len() as u32).to_le_bytes());
        for key in &self.keys {
            write_string(&mut out, &key.source);
            out.extend_from_slice(&key.index.to_le_bytes());
            out.extend_from_slice(&key.hash.to_le_bytes());
            match key.question_hash {
                Some(question_hash) => {
                    out.push(1);
                    out.extend_from_slice(&question_hash.to_le_bytes());
                }
                None => out.push(0),
            }
        }
        for value in &self.data {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let mut pos = 0usize;
        if bytes.get(..8)? != PASSAGE_VECTOR_MAGIC {
            return None;
        }
        pos += 8;
        let model = read_string(bytes, &mut pos)?;
        let dim = read_u32(bytes, &mut pos)? as usize;
        let count = read_u32(bytes, &mut pos)? as usize;
        // Rows without a dimension cannot exist through push(); a file
        // claiming them is corrupt, not merely empty.
        if count > 0 && dim == 0 {
            return None;
        }
        let mut keys = Vec::with_capacity(count.min(1 << 20));
        for _ in 0..count {
            let source = read_string(bytes, &mut pos)?;
            let index = read_u32(bytes, &mut pos)?;
            let hash_bytes = bytes.get(pos..pos + 8)?;
            pos += 8;
            let hash = u64::from_le_bytes(hash_bytes.try_into().ok()?);
            let question_hash = match bytes.get(pos)? {
                0 => {
                    pos += 1;
                    None
                }
                1 => {
                    pos += 1;
                    let question_bytes = bytes.get(pos..pos + 8)?;
                    pos += 8;
                    Some(u64::from_le_bytes(question_bytes.try_into().ok()?))
                }
                _ => return None,
            };
            keys.push(PassageKey {
                source,
                index,
                hash,
                question_hash,
            });
        }
        let mut data = Vec::with_capacity((count * dim).min(1 << 26));
        for _ in 0..count * dim {
            let slice = bytes.get(pos..pos + 4)?;
            pos += 4;
            let value = f32::from_le_bytes(slice.try_into().ok()?);
            // NaN/inf can only reach this file through corruption or a
            // hand-edited sidecar — the write path (`normalize`, the
            // HTTP boundary above) never produces one. Carried into
            // `similarity`'s dot product it poisons every score it
            // touches; `total_cmp` then sorts that poisoned row as the
            // maximum instead of a candidate that would fail cleanly.
            if !value.is_finite() {
                return None;
            }
            data.push(value);
        }
        (pos == bytes.len()).then_some(Self {
            model,
            dim,
            keys,
            data,
            ann: Mutex::new(None),
        })
    }
}

/// How many extra candidate rows [`PassageAnnIndex::search`] gathers
/// beyond `limit` before scoring exactly, to absorb the
/// approximation's ragged edges — a true top-`limit` row landing in
/// the 2nd- or 3rd-nearest cluster rather than the closest one.
const PASSAGE_ANN_OVERSAMPLE: usize = 8;
/// A floor under the oversample product so a small `limit` (a narrow
/// rerank pool) still probes enough of the index for reasonable
/// recall.
const PASSAGE_ANN_MIN_CANDIDATES: usize = 256;

/// A coarse IVF (inverted-file) index over one [`PassageVectorStore`]'s
/// rows: past [`PASSAGE_ANN_THRESHOLD`] rows, sweeping every one of
/// them on every query stops paying for itself, so
/// [`PassageVectorStore::top_matches`] narrows the sweep to whichever
/// clusters are nearest the query instead. Hand-rolled rather than an
/// external ANN crate, matching every other binary index in this
/// codebase (BM25, the graph image itself).
///
/// Centroids come from one deterministic farthest-point pass (greedy
/// k-center: pick a seed row, then repeatedly add whichever remaining
/// row is least similar to every centroid chosen so far) rather than
/// iterated k-means — no RNG, no non-convergence to guard against, and
/// a single `O(centroids × rows)` sweep gets both the centroids AND
/// (for free, as a side effect of tracking each row's best centroid so
/// far) every row's list assignment in the same pass.
///
/// Approximate by construction — see `search`'s oversample — so this
/// must never back an exact-ranking contract. `top_matches` keeps that
/// guarantee structurally, via its own `limit >= len()` brute-force
/// branch, not by asking this type to be exact.
#[derive(Debug)]
struct PassageAnnIndex {
    /// Centroid rows, flat like `PassageVectorStore::data`:
    /// `centroids.len() / dim` of them.
    centroids: Vec<f32>,
    /// Row indices under each centroid; `lists.len() == centroids.len() / dim`.
    lists: Vec<Vec<u32>>,
}

impl PassageAnnIndex {
    /// One coarse cluster per ~sqrt(rows) — the classic IVF rule of
    /// thumb, keeping both the centroid sweep and the average list
    /// size close to `sqrt(rows)` so neither half of a query's cost
    /// dominates the other.
    fn centroid_count(rows: usize) -> usize {
        (rows as f64).sqrt().round().max(1.0) as usize
    }

    /// Builds centroids and inverted lists in one pass, stopping early
    /// (with however many centroids it has so far) if `deadline` runs
    /// out — callers that need every row exactly never reach here (see
    /// [`PassageVectorStore::top_matches`]), so a coarser-than-intended
    /// index only ever costs recall, never correctness.
    fn build(store: &PassageVectorStore, deadline: Deadline) -> Self {
        let n = store.len();
        // `centroid_count(0)` is still 1, so without this gate the
        // seed row below would slice an empty `data` and panic —
        // today's only caller sits behind the ANN threshold and can't
        // pass 0 rows, but this function's contract shouldn't lean on
        // that.
        if n == 0 {
            return Self {
                centroids: Vec::new(),
                lists: Vec::new(),
            };
        }
        let dim = store.dim.max(1);
        let target = Self::centroid_count(n);
        let row = |i: usize| -> &[f32] { &store.data[i * dim..i * dim + dim] };

        let mut centroids: Vec<f32> = Vec::with_capacity(target * dim);
        // Running "similarity to the nearest centroid chosen so far"
        // per row, and which centroid that was — updated incrementally
        // as each new centroid is added, so the final pass over these
        // two arrays IS the list assignment, no separate pass needed.
        let mut best_sim = vec![f32::NEG_INFINITY; n];
        let mut best_centroid = vec![0u32; n];
        let mut seed = 0usize;
        let mut built = 0usize;
        while built < target {
            if built > 0 && deadline.expired() {
                break;
            }
            let centroid_row = row(seed);
            centroids.extend_from_slice(centroid_row);
            let id = built as u32;
            for (i, slot) in best_sim.iter_mut().enumerate() {
                let sim = similarity(row(i), centroid_row);
                if sim > *slot {
                    *slot = sim;
                    best_centroid[i] = id;
                }
            }
            built += 1;
            if built < target {
                // The farthest-from-everything-chosen-so-far row is
                // the least-committed candidate for the next cluster.
                seed = (0..n)
                    .min_by(|&a, &b| best_sim[a].total_cmp(&best_sim[b]))
                    .unwrap_or(0);
            }
        }

        let mut lists = vec![Vec::new(); built];
        for (i, &centroid) in best_centroid.iter().enumerate() {
            lists[centroid as usize].push(i as u32);
        }
        Self { centroids, lists }
    }

    fn centroid(&self, id: usize, dim: usize) -> &[f32] {
        &self.centroids[id * dim..id * dim + dim]
    }

    /// Scores the rows under whichever centroids are nearest `query`,
    /// growing the probe cluster-by-cluster until there are enough
    /// candidates for `limit` to be a meaningful cutoff (or every
    /// cluster is in), then ranks exactly within just that candidate
    /// set — same tie-break as [`PassageVectorStore::exact_top_matches`].
    /// With an `eligible` filter, ineligible rows never become
    /// candidates, and the probe keeps widening until the target is
    /// met among eligible rows — the filter narrows the answer, never
    /// the effort spent finding it.
    fn search<'a>(
        &self,
        store: &'a PassageVectorStore,
        query: &[f32],
        limit: usize,
        eligible: Option<&std::collections::BTreeSet<String>>,
    ) -> Vec<(&'a PassageKey, f32)> {
        let dim = store.dim.max(1);
        let mut order: Vec<(u32, f32)> = (0..self.lists.len())
            .map(|id| (id as u32, similarity(query, self.centroid(id, dim))))
            .collect();
        order.sort_by(|a, b| b.1.total_cmp(&a.1));

        let wanted = limit
            .saturating_mul(PASSAGE_ANN_OVERSAMPLE)
            .max(PASSAGE_ANN_MIN_CANDIDATES);
        let mut candidates: Vec<u32> = Vec::new();
        for (id, _) in order {
            match eligible {
                None => candidates.extend_from_slice(&self.lists[id as usize]),
                Some(set) => candidates.extend(
                    self.lists[id as usize]
                        .iter()
                        .copied()
                        .filter(|&row| set.contains(&store.keys[row as usize].source)),
                ),
            }
            if candidates.len() >= wanted {
                break;
            }
        }

        let mut scored: Vec<(&PassageKey, f32)> = candidates
            .into_iter()
            .map(|row| {
                let row = row as usize;
                let vector = &store.data[row * dim..row * dim + dim];
                (&store.keys[row], similarity(query, vector))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| a.0.source.cmp(&b.0.source))
                .then_with(|| a.0.index.cmp(&b.0.index))
        });
        scored.truncate(limit);
        scored
    }
}

fn write_string(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&(text.len() as u32).to_le_bytes());
    out.extend_from_slice(text.as_bytes());
}

fn write_table(out: &mut Vec<u8>, table: &VectorTable) {
    out.extend_from_slice(&(table.len() as u32).to_le_bytes());
    // Sorted for byte-stable files under identical content.
    let mut names: Vec<&String> = table.keys().collect();
    names.sort();
    for name in names {
        let (hash, vector) = &table[name];
        write_string(out, name);
        out.extend_from_slice(&hash.to_le_bytes());
        out.extend_from_slice(&(vector.len() as u32).to_le_bytes());
        for value in vector {
            out.extend_from_slice(&value.to_le_bytes());
        }
    }
}

/// Consumes `len` bytes at `*pos`, `checked_add`ed like every other
/// arena/section reader in this codebase (`context::image`'s
/// `checked_arena_str`/`Reader::take`) — `len` comes straight off the
/// wire (a parsed `u32`), so it must never be added to `*pos` unchecked.
fn take<'a>(bytes: &'a [u8], pos: &mut usize, len: usize) -> Option<&'a [u8]> {
    let end = pos.checked_add(len)?;
    let slice = bytes.get(*pos..end)?;
    *pos = end;
    Some(slice)
}

fn read_string(bytes: &[u8], pos: &mut usize) -> Option<String> {
    let len = read_u32(bytes, pos)? as usize;
    let slice = take(bytes, pos, len)?;
    String::from_utf8(slice.to_vec()).ok()
}

fn read_table(bytes: &[u8], pos: &mut usize) -> Option<VectorTable> {
    let count = read_u32(bytes, pos)? as usize;
    let mut table = HashMap::with_capacity(count.min(1 << 20));
    for _ in 0..count {
        let name = read_string(bytes, pos)?;
        let hash_bytes = take(bytes, pos, 8)?;
        let hash = u64::from_le_bytes(hash_bytes.try_into().ok()?);
        let dim = read_u32(bytes, pos)? as usize;
        let mut vector = Vec::with_capacity(dim.min(1 << 16));
        for _ in 0..dim {
            let slice = take(bytes, pos, 4)?;
            let value = f32::from_le_bytes(slice.try_into().ok()?);
            // Same guard as `PassageVectorStore::from_bytes`: a NaN or
            // infinite component poisons every `similarity` dot product
            // it touches, and `total_cmp` then sorts that poisoned row
            // as the maximum instead of failing the load cleanly.
            if !value.is_finite() {
                return None;
            }
            vector.push(value);
        }
        table.insert(name, (hash, vector));
    }
    Some(table)
}

fn read_u32(bytes: &[u8], pos: &mut usize) -> Option<u32> {
    let slice = take(bytes, pos, 4)?;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::{FNV1A_OFFSET, fnv1a_fold};

    /// A provider aimed at a local stub listener: a fresh breaker and a
    /// never-raised shutdown flag per test, so no test can trip
    /// another's circuit.
    fn stub_provider(addr: std::net::SocketAddr, timeout: Duration) -> HttpEmbeddings {
        HttpEmbeddings {
            url: format!("http://{addr}"),
            model: "stub-model".to_string(),
            api_key: None,
            agent: ureq::Agent::config_builder()
                .timeout_global(Some(timeout))
                .build()
                .into(),
            timeout,
            shutdown: ShutdownFlag::default(),
            breaker: EmbedBreaker::new("embedding provider"),
        }
    }

    /// `registry/boot.rs` wires `/metrics`' embed-breaker gauge and
    /// the fast-fail gate through `EmbeddingProvider::breaker()`, not
    /// the struct field directly — every other breaker test here
    /// reaches `provider.breaker` straight, which would stay green
    /// even if `breaker()` were disconnected from it (issue #708).
    /// Pointer identity (not just `is_some()`) pins that it is the
    /// SAME breaker, not a fresh stand-in.
    #[test]
    fn breaker_is_reachable_through_the_trait_method_not_only_the_field() {
        let provider = stub_provider("127.0.0.1:1".parse().unwrap(), Duration::from_millis(1));
        let field_ptr = std::ptr::addr_of!(provider.breaker);
        let via_trait: &dyn EmbeddingProvider = &provider;
        let breaker = via_trait
            .breaker()
            .expect("HttpEmbeddings must wire its breaker through the trait method");
        assert_eq!(breaker as *const EmbedBreaker, field_ptr);
    }

    #[test]
    fn cache_dir_from_treats_an_empty_hf_home_as_absent() {
        let empty_hf_home = Some(std::ffi::OsString::from(""));
        let home = Some(std::ffi::OsString::from("/home/x"));
        assert_eq!(
            cache_dir_from(empty_hf_home, home),
            Some(std::path::PathBuf::from("/home/x/.taguru/models")),
            "an empty HF_HOME must fall through to the HOME-based default, not win as a real override"
        );
    }

    #[test]
    fn cache_dir_from_treats_an_empty_home_as_absent() {
        assert_eq!(
            cache_dir_from(None, Some(std::ffi::OsString::from(""))),
            None,
            "an empty HOME must not produce a bogus /.taguru/models path"
        );
    }

    #[test]
    fn cache_dir_from_prefers_a_real_hf_home_over_home() {
        assert_eq!(
            cache_dir_from(
                Some(std::ffi::OsString::from("/hf-cache")),
                Some(std::ffi::OsString::from("/home/x")),
            ),
            Some(std::path::PathBuf::from("/hf-cache")),
        );
    }

    #[test]
    fn vector_store_roundtrips_and_rejects_garbage() {
        let mut store = VectorStore {
            model: "test-model".into(),
            ..Default::default()
        };
        store.concepts.insert("りんご".into(), (7, vec![1.0, 0.0]));
        store.labels.insert("好き".into(), (9, vec![0.0, 1.0]));

        let bytes = store.to_bytes();
        let loaded = VectorStore::from_bytes(&bytes).unwrap();
        assert_eq!(loaded.model, "test-model");
        assert_eq!(loaded.concepts["りんご"], (7, vec![1.0, 0.0]));
        assert_eq!(loaded.labels["好き"], (9, vec![0.0, 1.0]));

        assert!(VectorStore::from_bytes(b"garbage").is_none());
        assert!(VectorStore::from_bytes(&bytes[..bytes.len() - 1]).is_none());
    }

    #[test]
    fn vector_store_footprint_pins_the_byte_estimate_formula() {
        // Distinct, coprime-ish sizes per entry so a `+`<->`*` or
        // `*`<->`/` mutation anywhere in `footprint` changes the
        // total; the expected value is hand-derived, not re-derived
        // from the same formula, so the assertion cannot mask the
        // mutation it targets.
        let mut store = VectorStore {
            model: "test-model".into(),
            ..Default::default()
        };
        store.concepts.insert("c1".into(), (0, vec![0.0; 3])); // 2 + 3*4 + 64 = 78
        store
            .concepts
            .insert("concept-two".into(), (0, vec![0.0; 5])); // 11 + 5*4 + 64 = 95
        store.labels.insert("L".into(), (0, vec![0.0; 2])); // 1 + 2*4 + 64 = 73
        assert_eq!(store.footprint(), 78 + 95 + 73);
    }

    /// A legacy TAGURUV2 sidecar (model only, no width field) loads as
    /// it always did — the upgrade must not cost a re-embed — and the
    /// next save writes the current header, width included.
    #[test]
    fn a_legacy_v2_sidecar_loads_and_the_next_save_stamps_the_width() {
        let mut legacy = Vec::new();
        legacy.extend_from_slice(LEGACY_VECTOR_MAGIC);
        write_string(&mut legacy, "test-model");
        let mut concepts = VectorTable::new();
        concepts.insert("りんご".into(), (7, vec![1.0, 0.0]));
        write_table(&mut legacy, &concepts);
        write_table(&mut legacy, &VectorTable::new());

        let loaded = VectorStore::from_bytes(&legacy).expect("V2 must stay loadable");
        assert_eq!(loaded.model, "test-model");
        assert_eq!(loaded.width(), Some(2));

        let stamped = loaded.to_bytes();
        assert_eq!(&stamped[..8], VECTOR_MAGIC);
        let restamped = VectorStore::from_bytes(&stamped).expect("the stamp must round-trip");
        assert_eq!(restamped.concepts["りんご"], (7, vec![1.0, 0.0]));
        assert_eq!(restamped.width(), Some(2));
    }

    /// Rows mixing widths cannot come from any honest writer; served,
    /// they would feed `similarity` mismatched dimensions — rows that
    /// score as silent zeros. Refused whole, on the legacy header too.
    #[test]
    fn a_sidecar_mixing_row_widths_is_refused_as_corrupt() {
        let mut concepts = VectorTable::new();
        concepts.insert("a".into(), (1, vec![1.0, 0.0]));
        let mut labels = VectorTable::new();
        labels.insert("b".into(), (2, vec![0.0, 1.0, 0.0]));

        for magic in [VECTOR_MAGIC, LEGACY_VECTOR_MAGIC] {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(magic);
            write_string(&mut bytes, "test-model");
            if magic == VECTOR_MAGIC {
                bytes.extend_from_slice(&2u32.to_le_bytes());
            }
            write_table(&mut bytes, &concepts);
            write_table(&mut bytes, &labels);
            assert!(
                VectorStore::from_bytes(&bytes).is_none(),
                "mixed widths must refuse to load (magic {magic:?})"
            );
        }
    }

    /// A width header disagreeing with the rows under it is the same
    /// kind of corruption: whichever side is right, serving the other
    /// would be scoring against the wrong geometry.
    #[test]
    fn a_width_header_disagreeing_with_its_rows_is_refused() {
        let mut store = VectorStore {
            model: "test-model".into(),
            ..Default::default()
        };
        store.concepts.insert("a".into(), (1, vec![1.0, 0.0]));
        let mut bytes = store.to_bytes();
        // The width field sits right after the magic and the model
        // string: 8 + 4 + len("test-model").
        let at = 8 + 4 + "test-model".len();
        bytes[at..at + 4].copy_from_slice(&5u32.to_le_bytes());
        assert!(VectorStore::from_bytes(&bytes).is_none());
    }

    /// A NaN or infinite component can only reach this file through
    /// corruption — the write path never produces one — but if it did,
    /// it would poison every `similarity` dot product it touches and
    /// `total_cmp` would then sort that poisoned row as the maximum.
    #[test]
    fn vector_store_rejects_non_finite_components() {
        let mut store = VectorStore {
            model: "test-model".into(),
            ..Default::default()
        };
        // A distinctive value unlikely to collide with any length
        // prefix or hash elsewhere in the serialized bytes.
        let marker = 12345.678_f32;
        store.concepts.insert("a".into(), (1, vec![marker, 2.0]));

        let bytes = store.to_bytes();
        let at = bytes
            .windows(4)
            .position(|window| window == marker.to_le_bytes())
            .expect("marker component must appear in the serialized bytes");

        for corrupt in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut corrupted = bytes.clone();
            corrupted[at..at + 4].copy_from_slice(&corrupt.to_le_bytes());
            assert!(VectorStore::from_bytes(&corrupted).is_none());
        }
    }

    #[test]
    fn similarity_is_a_dot_product_over_unit_vectors() {
        let mut a = vec![3.0, 4.0];
        normalize(&mut a).unwrap();
        assert!((similarity(&a, &a) - 1.0).abs() < 1e-6);
        let b = vec![-a[1], a[0]];
        assert!(similarity(&a, &b).abs() < 1e-6);
        // A width mismatch is no signal — never a truncated dot product
        // that would read as a plausible score.
        assert_eq!(similarity(&a, &[1.0]), 0.0);
        assert_eq!(similarity(&[], &a), 0.0);
    }

    #[test]
    fn normalize_leaves_a_zero_vector_untouched() {
        let mut zero = vec![0.0, 0.0, 0.0];
        normalize(&mut zero).unwrap();
        assert_eq!(zero, vec![0.0, 0.0, 0.0]);
    }

    #[test]
    fn normalize_rejects_a_non_finite_norm_instead_of_leaving_it_unnormalized() {
        for corrupt in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut vector = vec![corrupt, 1.0];
            assert!(
                normalize(&mut vector).is_err(),
                "{corrupt} must be rejected, not silently passed through"
            );
        }
    }

    /// Reads one whole HTTP request — headers plus the Content-Length
    /// body. Replying after the headers alone races the reply (and the
    /// close behind it) against the client's body write; under parallel
    /// test load that surfaces as a connection reset inside `embed`.
    fn read_full_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
        use std::io::Read;

        let mut request = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            if let Some(header_end) = request
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|at| at + 4)
            {
                let headers = String::from_utf8_lossy(&request[..header_end]).to_lowercase();
                let body_len = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if request.len() >= header_end + body_len {
                    return request;
                }
            }
            let read = stream.read(&mut buffer).unwrap();
            if read == 0 {
                return request;
            }
            request.extend_from_slice(&buffer[..read]);
        }
    }

    /// Two 503s then a 200: the transient-failure retries absorb the
    /// blip and the caller sees one clean Ok — while a 4xx refusal
    /// (here 401) surfaces immediately, because retrying a rejected
    /// credential three times just triples the noise.
    #[test]
    fn transient_provider_failures_retry_and_hard_refusals_do_not() {
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&hits);
        std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = read_full_request(&mut stream);
                let attempt = counted.fetch_add(1, Ordering::SeqCst);
                if attempt < 2 {
                    let _ = stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\
                          Connection: close\r\n\r\n",
                    );
                } else {
                    let body = br#"{"data":[{"embedding":[3.0,4.0]}]}"#;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(body);
                }
            }
        });
        let provider = stub_provider(addr, Duration::from_secs(5));
        let vectors = provider
            .embed(&["x"], EmbedPurpose::Query, Deadline::unbounded())
            .unwrap();
        assert_eq!(vectors, vec![vec![0.6, 0.8]]);
        assert_eq!(hits.load(Ordering::SeqCst), 3, "503, 503, then the 200");

        // The hard-refusal half: one 401, no second attempt.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&hits);
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let _ = read_full_request(&mut stream);
                counted.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\
                      Connection: close\r\n\r\n",
                );
            }
        });
        let provider = stub_provider(addr, Duration::from_secs(5));
        let error = provider
            .embed(&["x"], EmbedPurpose::Query, Deadline::unbounded())
            .unwrap_err();
        assert!(error.contains("401"), "{error}");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "a 4xx never retries");
    }

    /// `backoff *= 5` between retries (issue #708) — a `*=`->`/=`
    /// mutant would shrink the wait instead of growing it. Same
    /// 503/503/200 ladder as the test above (whose hit-count
    /// assertions don't observe timing at all), but timed: two
    /// backoff sleeps of RETRY_INITIAL_BACKOFF (100ms) then 5x that
    /// (500ms) is at least 550ms; the mutant's 100ms then 20ms is
    /// under 150ms.
    #[test]
    fn retry_backoff_grows_five_fold_not_shrinks() {
        use std::io::Write;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&hits);
        std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = read_full_request(&mut stream);
                let attempt = counted.fetch_add(1, Ordering::SeqCst);
                if attempt < 2 {
                    let _ = stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\
                          Connection: close\r\n\r\n",
                    );
                } else {
                    let body = br#"{"data":[{"embedding":[3.0,4.0]}]}"#;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(body);
                }
            }
        });
        let provider = stub_provider(addr, Duration::from_secs(5));
        let started = std::time::Instant::now();
        let vectors = provider
            .embed(&["x"], EmbedPurpose::Query, Deadline::unbounded())
            .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(vectors, vec![vec![0.6, 0.8]]);
        assert!(
            elapsed >= Duration::from_millis(550),
            "backoff must grow 5x between retries, not shrink: {elapsed:?}"
        );
    }

    /// A listener that accepts, reads the request, and never answers —
    /// the black-holed provider every cancellation test needs. Held
    /// open (not closed) so the client sees silence, not a reset.
    fn black_hole() -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let _ = read_full_request(&mut stream);
                std::thread::sleep(Duration::from_secs(120));
            }
        });
        addr
    }

    /// A single slow round trip used to be uncancellable — the agent's
    /// global timeout was the only ceiling, whatever the request had
    /// left. The attempt itself is now bounded by the deadline's
    /// remaining budget: a black-holed provider costs a request about
    /// its own budget, never the provider ceiling.
    #[test]
    fn an_attempt_is_bounded_by_the_request_deadline() {
        let addr = black_hole();
        let provider = stub_provider(addr, Duration::from_secs(60));
        let started = std::time::Instant::now();
        let error = provider
            .embed(
                &["x"],
                EmbedPurpose::Query,
                Deadline::after(Duration::from_millis(500)),
            )
            .unwrap_err();
        assert!(error.contains("unreachable"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the attempt must be cut near the deadline, not the 60s provider \
             ceiling: {:?}",
            started.elapsed()
        );
    }

    /// The stop signal abandons an in-flight provider wait: the drain
    /// proceeds in well under the provider timeout, and the orphaned
    /// worker thread runs out its own bounded call in the background.
    #[test]
    fn the_stop_signal_abandons_an_in_flight_call() {
        let addr = black_hole();
        let shutdown = ShutdownFlag::default();
        let mut provider = stub_provider(addr, Duration::from_secs(30));
        provider.shutdown = shutdown.clone();

        let raiser = std::thread::spawn({
            let shutdown = shutdown.clone();
            move || {
                std::thread::sleep(Duration::from_millis(300));
                shutdown.begin();
            }
        });
        let started = std::time::Instant::now();
        let error = provider
            .embed(&["x"], EmbedPurpose::Query, Deadline::unbounded())
            .unwrap_err();
        raiser.join().unwrap();
        assert!(error.contains("shutting down"), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the wait must end moments after the flag, not at the 30s \
             provider ceiling: {:?}",
            started.elapsed()
        );
    }

    /// One full retry ladder against a dead provider opens the breaker
    /// (attempts count, not calls), and the next call is refused
    /// without a round trip — the whole point: an outage costs each
    /// caller a refusal, not a timeout.
    #[test]
    fn the_breaker_opens_after_one_ladder_and_short_circuits_the_next_call() {
        use std::io::Write;
        use std::sync::atomic::AtomicUsize;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&hits);
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let _ = read_full_request(&mut stream);
                counted.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\
                      Connection: close\r\n\r\n",
                );
            }
        });

        let provider = stub_provider(addr, Duration::from_secs(5));
        let error = provider
            .embed(&["x"], EmbedPurpose::Query, Deadline::unbounded())
            .unwrap_err();
        assert!(error.contains("503"), "{error}");
        assert_eq!(hits.load(Ordering::SeqCst), 3, "the full ladder ran");

        let error = provider
            .embed(&["x"], EmbedPurpose::Query, Deadline::unbounded())
            .unwrap_err();
        assert!(error.contains("circuit is open"), "{error}");
        assert_eq!(hits.load(Ordering::SeqCst), 3, "no fourth round trip");

        let snapshot = provider.breaker.snapshot();
        assert_eq!(snapshot.state, 1);
        assert_eq!(snapshot.opened_total, 1);
        assert!(snapshot.short_circuits_total >= 1);
    }

    /// Once the cooldown lets a probe through and the provider has
    /// recovered, the breaker closes and traffic resumes — the outage
    /// costs nothing past its own duration plus one cooldown.
    #[test]
    fn a_half_open_probe_closes_the_breaker_once_the_provider_recovers() {
        use std::io::Write;
        use std::sync::atomic::AtomicUsize;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&hits);
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let _ = read_full_request(&mut stream);
                let attempt = counted.fetch_add(1, Ordering::SeqCst);
                if attempt < 3 {
                    let _ = stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\
                          Connection: close\r\n\r\n",
                    );
                } else {
                    let body = br#"{"data":[{"embedding":[3.0,4.0]}]}"#;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(body);
                }
            }
        });

        let mut provider = stub_provider(addr, Duration::from_secs(5));
        provider.breaker = EmbedBreaker::with_policy("embedding provider", 3, Duration::ZERO);
        let error = provider
            .embed(&["x"], EmbedPurpose::Query, Deadline::unbounded())
            .unwrap_err();
        assert!(error.contains("503"), "{error}");
        assert_eq!(provider.breaker.snapshot().state, 1, "opened by the ladder");

        let vectors = provider
            .embed(&["x"], EmbedPurpose::Query, Deadline::unbounded())
            .unwrap();
        assert_eq!(vectors, vec![vec![0.6, 0.8]]);
        assert_eq!(provider.breaker.snapshot().state, 0, "the probe closed it");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            4,
            "one probe, no extra traffic"
        );
    }

    struct ScriptedProvider {
        addr: std::net::SocketAddr,
        hits: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ScriptedProvider {
        fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }

        fn wait_for_hits(&self, expected: usize) {
            let patience = std::time::Instant::now();
            while self.hits() < expected {
                assert!(
                    patience.elapsed() < Duration::from_secs(20),
                    "only {} of {expected} requests arrived",
                    self.hits()
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    const HANG: &str = "hang";

    fn status(code: u16) -> String {
        format!("status {code}")
    }

    fn scripted_provider() -> ScriptedProvider {
        use std::io::Write;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let counted = Arc::clone(&counted);
                std::thread::spawn(move || {
                    let request = read_full_request(&mut stream);
                    let body_start = request
                        .windows(4)
                        .position(|window| window == b"\r\n\r\n")
                        .map_or(request.len(), |at| at + 4);
                    let body: serde_json::Value =
                        serde_json::from_slice(&request[body_start..]).unwrap_or_default();
                    let input = body["input"][0].as_str().unwrap_or_default().to_string();
                    counted.fetch_add(1, Ordering::SeqCst);
                    if input == HANG {
                        std::thread::sleep(Duration::from_secs(120));
                    } else if let Some(code) = input.strip_prefix("status ") {
                        let _ = stream.write_all(
                            format!(
                                "HTTP/1.1 {code} Scripted\r\nContent-Length: 0\r\n\
                                 Connection: close\r\n\r\n"
                            )
                            .as_bytes(),
                        );
                    } else {
                        let body = br#"{"data":[{"embedding":[3.0,4.0]}]}"#;
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(body);
                    }
                });
            }
        });
        ScriptedProvider { addr, hits }
    }

    fn embed_one(provider: &HttpEmbeddings, input: &str, deadline: Deadline) -> String {
        provider
            .embed(&[input], EmbedPurpose::Query, deadline)
            .map(|_| "answered".to_string())
            .unwrap_or_else(|error| error)
    }

    #[test]
    fn a_status_about_one_input_leaves_the_breaker_closed() {
        for code in [400, 413, 422] {
            let scripted = scripted_provider();
            let provider = stub_provider(scripted.addr, Duration::from_secs(5));
            for _ in 0..4 {
                let error = embed_one(&provider, &status(code), Deadline::unbounded());
                assert_eq!(error, format!("embedding provider answered HTTP {code}"));
            }
            assert_eq!(scripted.hits(), 4, "{code}: asked each time, never retried");
            let snapshot = provider.breaker.snapshot();
            assert_eq!(snapshot.state, 0, "{code}");
            assert_eq!(snapshot.consecutive_failures, 0, "{code}");
            assert_eq!(snapshot.opened_total, 0, "{code}");
            assert_eq!(snapshot.short_circuits_total, 0, "{code}");
        }
    }

    #[test]
    fn every_other_refusal_status_still_opens_the_breaker() {
        for code in [401, 403, 404, 408] {
            let scripted = scripted_provider();
            let provider = stub_provider(scripted.addr, Duration::from_secs(5));
            for _ in 0..3 {
                let error = embed_one(&provider, &status(code), Deadline::unbounded());
                assert_eq!(error, format!("embedding provider answered HTTP {code}"));
            }
            let error = embed_one(&provider, &status(code), Deadline::unbounded());
            assert!(error.contains("circuit is open"), "{code}: {error}");
            assert_eq!(scripted.hits(), 3, "{code}");
            assert_eq!(provider.breaker.snapshot().opened_total, 1, "{code}");
        }
    }

    #[test]
    fn rejected_inputs_between_failures_do_not_hide_an_outage() {
        let scripted = scripted_provider();
        let provider = stub_provider(scripted.addr, Duration::from_secs(5));
        for code in [404, 400, 404, 422, 404] {
            embed_one(&provider, &status(code), Deadline::unbounded());
        }
        assert_eq!(provider.breaker.snapshot().state, 1);
        assert_eq!(scripted.hits(), 5);
    }

    #[test]
    fn a_probe_the_provider_rejects_leaves_the_next_call_to_probe() {
        let scripted = scripted_provider();
        let mut provider = stub_provider(scripted.addr, Duration::from_secs(5));
        provider.breaker = EmbedBreaker::with_policy("embedding provider", 3, Duration::ZERO);
        for _ in 0..3 {
            embed_one(&provider, &status(404), Deadline::unbounded());
        }
        assert_eq!(provider.breaker.snapshot().state, 1);

        let error = embed_one(&provider, &status(400), Deadline::unbounded());
        assert_eq!(error, "embedding provider answered HTTP 400");
        let snapshot = provider.breaker.snapshot();
        assert_eq!(snapshot.state, 2, "still waiting for a probe's verdict");
        assert_eq!(snapshot.opened_total, 1);

        assert_eq!(embed_one(&provider, "x", Deadline::unbounded()), "answered");
        assert_eq!(provider.breaker.snapshot().state, 0);
        assert_eq!(scripted.hits(), 5);
    }

    #[test]
    fn calls_our_deadline_cuts_while_the_provider_answers_others_leave_the_breaker_closed() {
        let scripted = scripted_provider();
        let provider = stub_provider(scripted.addr, Duration::from_secs(60));
        std::thread::scope(|scope| {
            let cut: Vec<_> = (0..3)
                .map(|_| {
                    scope.spawn(|| {
                        embed_one(&provider, HANG, Deadline::after(Duration::from_secs(4)))
                    })
                })
                .collect();
            scripted.wait_for_hits(3);
            assert_eq!(embed_one(&provider, "x", Deadline::unbounded()), "answered");
            for call in cut {
                let error = call.join().unwrap();
                assert!(error.contains("unreachable"), "{error}");
            }
        });
        let snapshot = provider.breaker.snapshot();
        assert_eq!(snapshot.state, 0);
        assert_eq!(snapshot.consecutive_failures, 0);
        assert_eq!(snapshot.opened_total, 0);
    }

    #[test]
    fn calls_our_deadline_cuts_open_the_breaker_when_the_provider_answers_nobody() {
        let scripted = scripted_provider();
        let provider = stub_provider(scripted.addr, Duration::from_secs(60));
        for _ in 0..3 {
            let error = embed_one(&provider, HANG, Deadline::after(Duration::from_millis(500)));
            assert!(error.contains("unreachable"), "{error}");
        }
        assert_eq!(provider.breaker.snapshot().state, 1);
        scripted.wait_for_hits(3);
        assert_eq!(scripted.hits(), 3);
    }

    #[test]
    fn the_providers_own_timeout_counts_even_when_it_answered_another_call_meanwhile() {
        let scripted = scripted_provider();
        let mut provider = stub_provider(scripted.addr, Duration::from_secs(3));
        provider.breaker =
            EmbedBreaker::with_policy("embedding provider", 1, Duration::from_secs(1000));
        std::thread::scope(|scope| {
            let timed_out = scope.spawn(|| embed_one(&provider, HANG, Deadline::unbounded()));
            scripted.wait_for_hits(1);
            assert_eq!(embed_one(&provider, "x", Deadline::unbounded()), "answered");
            let error = timed_out.join().unwrap();
            assert!(error.contains("circuit is open"), "{error}");
        });
        assert_eq!(provider.breaker.snapshot().opened_total, 1);
        assert_eq!(scripted.hits(), 2, "the retry was refused, not sent");
    }

    // The state machine itself now lives in `src/breaker.rs`'s own
    // tests (`the_breaker_state_machine_counts_probes_and_resets`),
    // since `EmbedBreaker` is just `crate::breaker::ProviderBreaker`
    // with `subject = "embedding provider"`. What stays here is the
    // end-to-end behavior through `HttpEmbeddings::embed` above and
    // below.

    /// The HTTP provider must tell a bridging proxy WHY it is embedding
    /// (Cohere-style asymmetric models need `input_type`), and must
    /// normalize whatever comes back. One stub round trip checks both.
    #[test]
    fn http_embeddings_sends_the_purpose_header_and_normalizes() {
        use std::io::Write;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_full_request(&mut stream);
            let body = br#"{"data":[{"embedding":[3.0,4.0]}]}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(body).unwrap();
            String::from_utf8_lossy(&request).to_string()
        });

        let provider = stub_provider(addr, Duration::from_secs(5));
        let vectors = provider
            .embed(&["こんにちは"], EmbedPurpose::Query, Deadline::unbounded())
            .unwrap();
        // 3-4-5 triangle, normalized on receipt.
        assert_eq!(vectors, vec![vec![0.6, 0.8]]);

        let request = served.join().unwrap().to_lowercase();
        assert!(
            request.contains("x-taguru-embed-purpose: query"),
            "{request}"
        );
    }

    /// A provider (or a proxy in front of one) that returns an
    /// oversized body must be refused at the byte cap, never buffered
    /// whole — the agent's timeout bounds seconds, not bytes.
    #[test]
    fn an_oversized_embedding_response_is_refused_not_buffered() {
        use std::io::Write;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_full_request(&mut stream);
            // 65 MiB claimed and streamed: one past the reader's cap.
            // The client stops reading there and hangs up, so tolerate
            // the broken pipe instead of unwrapping it.
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                65 * 1024 * 1024
            );
            if stream.write_all(head.as_bytes()).is_err() {
                return;
            }
            let chunk = vec![b'x'; 1024 * 1024];
            for _ in 0..65 {
                if stream.write_all(&chunk).is_err() {
                    return;
                }
            }
        });

        let provider = stub_provider(addr, Duration::from_secs(10));
        let error = provider
            .embed(&["こんにちは"], EmbedPurpose::Query, Deadline::unbounded())
            .unwrap_err();
        assert!(error.contains("refusing to buffer"), "{error}");
    }

    /// The exact-boundary sibling of the test above: `MAX_RESPONSE_BYTES`
    /// (64 MiB) itself is honest, legitimate size, not the first byte
    /// refused — a `>`->`>=` mutant on the cap check would refuse an
    /// exactly-64-MiB reply too.
    #[test]
    fn a_response_of_exactly_64_mib_is_accepted_not_refused() {
        use std::io::Write;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        const CAP: usize = 64 * 1024 * 1024;
        let prefix = br#"{"data":[{"embedding":[3.0,4.0]}],"pad":""#;
        let suffix = br#""}"#;
        let pad_len = CAP - prefix.len() - suffix.len();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_full_request(&mut stream);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {CAP}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(prefix).unwrap();
            let chunk = vec![b'x'; 1024 * 1024];
            let mut remaining = pad_len;
            while remaining > 0 {
                let n = remaining.min(chunk.len());
                stream.write_all(&chunk[..n]).unwrap();
                remaining -= n;
            }
            stream.write_all(suffix).unwrap();
        });

        let provider = stub_provider(addr, Duration::from_secs(15));
        let vectors = provider
            .embed(&["x"], EmbedPurpose::Query, Deadline::unbounded())
            .unwrap();
        assert_eq!(vectors, vec![vec![0.6, 0.8]]);
    }

    /// A provider that returns `data` out of input order is realigned by
    /// each entry's `index`, never trusted in array order — otherwise
    /// every embedding would pair with the wrong text.
    #[test]
    fn http_embeddings_realigns_a_reordered_response_by_index() {
        use std::io::Write;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_full_request(&mut stream);
            // Wire order is the REVERSE of the input order: index 1 first.
            let body = br#"{"data":[{"index":1,"embedding":[0.0,2.0]},{"index":0,"embedding":[3.0,4.0]}]}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(body).unwrap();
        });

        let provider = stub_provider(addr, Duration::from_secs(5));
        let vectors = provider
            .embed(
                &["first", "second"],
                EmbedPurpose::Query,
                Deadline::unbounded(),
            )
            .unwrap();
        served.join().unwrap();
        // Input 0 keeps index 0's vector (3-4-5 → 0.6, 0.8); input 1 keeps
        // index 1's (0, 2 → 0, 1). Trusting array order would swap them.
        assert_eq!(vectors, vec![vec![0.6, 0.8], vec![0.0, 1.0]]);
    }

    /// One response, one model, one width: an entry whose vector width
    /// disagrees with the rest is a provider bug named at the boundary,
    /// not carried into stores for `similarity` to score as nothing.
    #[test]
    fn http_embeddings_reject_a_mixed_width_response() {
        use std::io::Write;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_full_request(&mut stream);
            let body =
                br#"{"data":[{"index":0,"embedding":[3.0,4.0]},{"index":1,"embedding":[1.0]}]}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(body).unwrap();
        });

        let provider = stub_provider(addr, Duration::from_secs(5));
        let error = provider
            .embed(
                &["first", "second"],
                EmbedPurpose::Query,
                Deadline::unbounded(),
            )
            .unwrap_err();
        served.join().unwrap();
        assert!(error.contains("widths"), "{error}");
    }

    /// A non-numeric component must fail the whole response, the same as
    /// a missing vector or a mixed width — never fall back to 0.0 and
    /// carry a silently corrupted vector into the store.
    #[test]
    fn http_embeddings_reject_a_non_numeric_component() {
        use std::io::Write;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_full_request(&mut stream);
            let body = br#"{"data":[{"index":0,"embedding":[3.0,"oops"]}]}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(body).unwrap();
        });

        let provider = stub_provider(addr, Duration::from_secs(5));
        let error = provider
            .embed(&["first"], EmbedPurpose::Query, Deadline::unbounded())
            .unwrap_err();
        served.join().unwrap();
        assert!(error.contains("non-numeric"), "{error}");
    }

    #[test]
    fn passage_vector_store_footprint_pins_the_byte_estimate_formula() {
        // Same rationale as vector_store_footprint_pins_the_byte_estimate_formula:
        // distinct sizes per row, hand-derived expected total.
        let mut store = PassageVectorStore::new("test-model");
        store.push(
            PassageKey {
                source: "src-a".into(), // 5
                index: 0,
                hash: 1,
                question_hash: None,
            },
            vec![0.0; 3],
        );
        store.push(
            PassageKey {
                source: "source-two".into(), // 10
                index: 1,
                hash: 2,
                question_hash: None,
            },
            vec![0.0; 3],
        );
        // data.len() = 6 (2 rows * dim 3) -> 6*4 = 24
        // keys: (5 + 48) + (10 + 48) = 111
        assert_eq!(store.footprint(), 24 + 111);
    }

    #[test]
    fn passage_vector_store_footprint_is_the_sum_of_row_footprints() {
        // `estimate` projects a store's size from `row_footprint` alone,
        // never building the store — so the two must agree row for row.
        let mut store = PassageVectorStore::new("test-model");
        let sources = ["a", "docs/longer-source.md", ""];
        for (index, source) in sources.iter().enumerate() {
            store.push(
                PassageKey {
                    source: (*source).into(),
                    index: index as u32,
                    hash: index as u64,
                    question_hash: None,
                },
                vec![0.0; 7],
            );
        }
        let expected: usize = sources
            .iter()
            .map(|source| PassageVectorStore::row_footprint(7, source.len()))
            .sum();
        assert_eq!(store.footprint(), expected);
        assert_eq!(PassageVectorStore::row_footprint(7, 1), 7 * 4 + 1 + 48);
    }

    #[test]
    fn passage_vector_store_round_trips_and_rejects_garbage() {
        let mut store = PassageVectorStore::new("test-model");
        store.push(
            PassageKey {
                source: "docs/aomine.md".into(),
                index: 0,
                hash: 7,
                question_hash: None,
            },
            vec![1.0, 0.0],
        );
        // A doc2query question row: SAME paragraph key, its own
        // discriminator — two rows for one paragraph must both survive
        // the round trip.
        store.push(
            PassageKey {
                source: "docs/aomine.md".into(),
                index: 0,
                hash: 7,
                question_hash: Some(41),
            },
            vec![0.6, 0.8],
        );
        store.push(
            PassageKey {
                source: "docs/aomine.md".into(),
                index: 1,
                hash: 9,
                question_hash: None,
            },
            vec![0.0, 1.0],
        );
        // A wrong-dimension row is dropped, not silently misaligned.
        store.push(
            PassageKey {
                source: "bad".into(),
                index: 0,
                hash: 1,
                question_hash: None,
            },
            vec![1.0, 0.0, 0.0],
        );
        assert_eq!(store.len(), 3);

        let bytes = store.to_bytes();
        let loaded = PassageVectorStore::from_bytes(&bytes).unwrap();
        assert_eq!(loaded.model, "test-model");
        assert_eq!(loaded.len(), 3);
        let rows: Vec<(&PassageKey, &[f32])> = loaded.iter().collect();
        assert_eq!(rows[0].0.index, 0);
        assert_eq!(rows[0].0.question_hash, None);
        assert_eq!(rows[0].1, &[1.0, 0.0]);
        assert_eq!(rows[1].0.question_hash, Some(41));
        assert_eq!(rows[1].1, &[0.6, 0.8]);
        assert_eq!(rows[2].0.hash, 9);
        assert_eq!(rows[2].1, &[0.0, 1.0]);

        assert!(PassageVectorStore::from_bytes(b"garbage").is_none());
        assert!(PassageVectorStore::from_bytes(&bytes[..bytes.len() - 1]).is_none());
        let mut padded = bytes.clone();
        padded.push(0);
        assert!(PassageVectorStore::from_bytes(&padded).is_none());
    }

    /// Same guard as `vector_store_rejects_non_finite_components`, for
    /// the flat passage-vector layout.
    #[test]
    fn passage_vector_store_rejects_non_finite_components() {
        let mut store = PassageVectorStore::new("test-model");
        let marker = 12345.678_f32;
        store.push(
            PassageKey {
                source: "docs/aomine.md".into(),
                index: 0,
                hash: 7,
                question_hash: None,
            },
            vec![marker, 2.0],
        );

        let bytes = store.to_bytes();
        let at = bytes
            .windows(4)
            .position(|window| window == marker.to_le_bytes())
            .expect("marker component must appear in the serialized bytes");

        for corrupt in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut corrupted = bytes.clone();
            corrupted[at..at + 4].copy_from_slice(&corrupt.to_le_bytes());
            assert!(PassageVectorStore::from_bytes(&corrupted).is_none());
        }
    }

    #[test]
    fn passage_vector_store_from_bytes_refuses_rows_claiming_a_zero_dimension() {
        // Rows without a dimension cannot exist through `push()` (a
        // width mismatch is dropped loudly, never stored) — a file
        // that declares `dim == 0` alongside `count > 0` can only be
        // hand-corrupted, and must be refused even when the rest of
        // the bytes would otherwise parse cleanly.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(PASSAGE_VECTOR_MAGIC);
        write_string(&mut bytes, "test-model");
        bytes.extend_from_slice(&0u32.to_le_bytes()); // dim = 0
        bytes.extend_from_slice(&1u32.to_le_bytes()); // count = 1
        write_string(&mut bytes, "docs/a.md"); // key.source
        bytes.extend_from_slice(&0u32.to_le_bytes()); // key.index
        bytes.extend_from_slice(&0u64.to_le_bytes()); // key.hash
        bytes.push(0); // question_hash = None
        // dim == 0, so no data floats follow — these bytes parse
        // cleanly end-to-end if the count>0-and-dim==0 guard is
        // bypassed.
        assert!(PassageVectorStore::from_bytes(&bytes).is_none());
    }

    // -----------------------------------------------------------------
    // Passage ANN index
    // -----------------------------------------------------------------

    /// A small, fully deterministic "random-looking" unit vector, built
    /// from [`fnv1a_fold`] rather than an RNG crate — every ANN test
    /// below needs reproducible data, not entropy.
    fn deterministic_unit_vector(seed: u64, dim: usize) -> Vec<f32> {
        let base = fnv1a_fold(FNV1A_OFFSET, seed.to_le_bytes());
        let mut v: Vec<f32> = (0..dim as u64)
            .map(|d| {
                let bits = fnv1a_fold(base, d.to_le_bytes());
                (bits as f64 / u64::MAX as f64) as f32 * 2.0 - 1.0
            })
            .collect();
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            for x in &mut v {
                *x /= norm;
            }
        }
        v
    }

    fn synthetic_passage_store(rows: usize, dim: usize) -> PassageVectorStore {
        let mut store = PassageVectorStore::new("ann-test-model");
        for i in 0..rows {
            store.push(
                PassageKey {
                    source: format!("doc-{i}"),
                    index: 0,
                    hash: i as u64,
                    question_hash: None,
                },
                deterministic_unit_vector(i as u64, dim),
            );
        }
        store
    }

    fn unit(mut v: Vec<f32>) -> Vec<f32> {
        let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            for x in &mut v {
                *x /= norm;
            }
        }
        v
    }

    /// Rows drawn around a few dozen topic centroids — the shape real
    /// text embeddings take, and the structure IVF recall lives on;
    /// [`synthetic_passage_store`]'s uniform rows are its structureless
    /// counterpart, the adversarial floor for the same measurements.
    fn clustered_passage_store(rows: usize, dim: usize) -> PassageVectorStore {
        const CENTERS: u64 = 48;
        let mut store = PassageVectorStore::new("ann-test-model");
        for i in 0..rows {
            let center = deterministic_unit_vector(0xC_000_000 + (i as u64 % CENTERS), dim);
            let noise = deterministic_unit_vector(i as u64, dim);
            let v = unit(
                center
                    .iter()
                    .zip(&noise)
                    .map(|(c, n)| c + 0.55 * n)
                    .collect(),
            );
            store.push(
                PassageKey {
                    source: format!("doc-{i}"),
                    index: 0,
                    hash: i as u64,
                    question_hash: None,
                },
                v,
            );
        }
        store
    }

    /// Sorted descending by score, same tie-break as
    /// [`PassageVectorStore::exact_top_matches`] — computed independently
    /// here (not by calling that private method) so these tests stay an
    /// honest ground truth rather than checking the code against itself.
    fn brute_force_top<'a>(
        store: &'a PassageVectorStore,
        query: &[f32],
        limit: usize,
    ) -> Vec<(&'a PassageKey, f32)> {
        let mut scored: Vec<(&PassageKey, f32)> = store
            .iter()
            .map(|(key, row)| (key, similarity(query, row)))
            .collect();
        scored.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| a.0.source.cmp(&b.0.source))
                .then_with(|| a.0.index.cmp(&b.0.index))
        });
        scored.truncate(limit);
        scored
    }

    #[test]
    fn passage_ann_index_centroid_count_grows_like_sqrt_of_rows() {
        assert_eq!(PassageAnnIndex::centroid_count(1), 1);
        assert_eq!(PassageAnnIndex::centroid_count(100), 10);
        assert_eq!(PassageAnnIndex::centroid_count(PASSAGE_ANN_THRESHOLD), 100);
    }

    #[test]
    fn passage_ann_index_build_on_an_empty_store_is_empty_not_a_panic() {
        let store = synthetic_passage_store(0, 6);
        let index = PassageAnnIndex::build(&store, Deadline::unbounded());
        assert!(index.centroids.is_empty());
        assert!(index.lists.is_empty());
    }

    #[test]
    fn passage_ann_index_build_partitions_every_row_into_exactly_one_list() {
        let rows = 500;
        let store = synthetic_passage_store(rows, 6);
        let index = PassageAnnIndex::build(&store, Deadline::unbounded());
        assert_eq!(index.lists.len(), PassageAnnIndex::centroid_count(rows));

        let mut seen = vec![false; rows];
        let mut total = 0usize;
        for list in &index.lists {
            for &row in list {
                assert!(!seen[row as usize], "row {row} assigned to two lists");
                seen[row as usize] = true;
                total += 1;
            }
        }
        assert_eq!(total, rows);
        assert!(
            seen.into_iter().all(|hit| hit),
            "every row must land somewhere"
        );
    }

    #[test]
    fn passage_ann_index_build_stops_after_one_centroid_when_the_deadline_is_already_spent() {
        // The `built > 0` half of the break guard exists so the FIRST
        // centroid always gets built even on an already-spent deadline
        // (the doc comment's "without this gate the seed row would
        // slice an empty `data` and panic") — the deadline only cuts
        // the loop short starting from the second centroid onward.
        let dim = 4;
        let rows = 25; // centroid_count(25) == 5, so a full run would
        // build 5 centroids; an expired deadline must stop at 1.
        let store = synthetic_passage_store(rows, dim);
        let deadline = Deadline::after(Duration::ZERO);
        std::thread::sleep(Duration::from_millis(1));
        assert!(deadline.expired());

        let index = PassageAnnIndex::build(&store, deadline);
        assert_eq!(index.centroids.len(), dim, "exactly one centroid");
        assert_eq!(index.lists.len(), 1);
        assert_eq!(index.lists[0].len(), rows, "every row lands in it");
    }

    #[test]
    fn passage_ann_index_build_breaks_similarity_ties_toward_the_earlier_centroid() {
        // A dim-1 store where the THIRD row scores an EXACT tie
        // (`0.0`, bit-identical since one factor is always zero)
        // against both centroids — `sim > *slot` (strict) must keep
        // the row on the earlier (first-built) centroid rather than
        // reassigning it on the tie, and the farthest-row reselection
        // between centroids must actually run (not stay stuck on the
        // first seed).
        let mut store = PassageVectorStore::new("tie-test");
        for (i, value) in [1.0f32, -1.0, 0.0].into_iter().enumerate() {
            store.push(
                PassageKey {
                    source: format!("r{i}"),
                    index: 0,
                    hash: i as u64,
                    question_hash: None,
                },
                vec![value],
            );
        }
        assert_eq!(PassageAnnIndex::centroid_count(3), 2);
        let index = PassageAnnIndex::build(&store, Deadline::unbounded());
        assert_eq!(index.lists.len(), 2);
        assert_eq!(index.lists[0], vec![0, 2], "row 2 keeps the earlier tie");
        assert_eq!(index.lists[1], vec![1], "seed reselection must fire");
    }

    #[test]
    fn passage_ann_index_build_slices_each_rows_own_vector_not_a_neighbors() {
        // Every centroid pushed is `row(seed)` — a wrong start offset
        // for `seed != 0` would push a wrong-length slice (or panic),
        // silently corrupting the flat `centroids` layout while still
        // partitioning every row somewhere. The total length is the
        // one assertion no accidental partition coincidence can pass
        // by luck.
        let dim = 8;
        let rows = 50;
        let store = synthetic_passage_store(rows, dim);
        let index = PassageAnnIndex::build(&store, Deadline::unbounded());
        let target = PassageAnnIndex::centroid_count(rows);
        assert_eq!(index.lists.len(), target);
        assert_eq!(index.centroids.len(), target * dim);
    }

    #[test]
    fn passage_ann_index_search_is_sorted_descending_and_respects_limit() {
        let store = synthetic_passage_store(2_000, 8);
        let index = PassageAnnIndex::build(&store, Deadline::unbounded());
        let query = deterministic_unit_vector(999_999, 8);
        let hits = index.search(&store, &query, 15, None);
        assert_eq!(hits.len(), 15);
        for window in hits.windows(2) {
            assert!(window[0].1 >= window[1].1, "{hits:?}");
        }
    }

    #[test]
    fn top_matches_returns_nothing_for_a_width_mismatched_query_not_a_zero_scored_sweep() {
        // A `||`->`&&` mutation on the width gate is invisible on an
        // empty store (nothing to score either way) — the store here
        // must be non-empty so a mismatched query that slips past the
        // gate would otherwise fall through to `exact_top_matches`,
        // whose `similarity` returns 0.0 for every mismatched row
        // instead of the empty result the doc comment promises.
        let dim = 6;
        let store = synthetic_passage_store(5, dim);
        let query = deterministic_unit_vector(1, dim + 1);
        let hits = store.top_matches(&query, 10, Deadline::unbounded(), None);
        assert!(hits.is_empty(), "{hits:?}");
    }

    #[test]
    fn top_matches_stays_exact_below_the_ann_threshold() {
        let dim = 6;
        let store = synthetic_passage_store(64, dim);
        let query = deterministic_unit_vector(777, dim);

        let expected = brute_force_top(&store, &query, 10);
        let actual = store.top_matches(&query, 10, Deadline::unbounded(), None);
        assert_eq!(
            actual.iter().map(|&(k, _)| k).collect::<Vec<_>>(),
            expected.iter().map(|&(k, _)| k).collect::<Vec<_>>(),
        );
        assert!(
            store.ann.lock().is_none(),
            "below threshold must never build the index"
        );
    }

    #[test]
    fn explain_style_calls_bypass_the_ann_index_even_above_the_threshold() {
        let dim = 12;
        let store = synthetic_passage_store(PASSAGE_ANN_THRESHOLD, dim);
        let query = deterministic_unit_vector(0x5EED, dim);

        let expected = brute_force_top(&store, &query, store.len());
        let actual = store.top_matches(&query, usize::MAX, Deadline::unbounded(), None);
        assert_eq!(actual.len(), store.len());
        assert_eq!(
            actual.iter().map(|&(k, _)| k).collect::<Vec<_>>(),
            expected.iter().map(|&(k, _)| k).collect::<Vec<_>>(),
        );
        assert!(
            store.ann.lock().is_none(),
            "limit >= len() must never touch the index"
        );
    }

    #[test]
    fn approximates_matches_the_exact_three_part_condition_top_matches_checks() {
        // `explain_passage_search` (#601 item 2) replays several pool
        // sizes through this same call rather than duplicating
        // `top_matches`'s branch, so its correctness rests entirely on
        // this method staying in lockstep with the private condition
        // inside `top_matches` — pinned here independent of that.
        let below_threshold = synthetic_passage_store(64, 6);
        assert!(
            !below_threshold.approximates(10),
            "below the threshold, even a narrow pool stays exact"
        );

        let at_threshold = synthetic_passage_store(PASSAGE_ANN_THRESHOLD, 6);
        assert!(
            !at_threshold.approximates(usize::MAX),
            "a pool covering every row is always exact, any store size"
        );
        assert!(
            !at_threshold.approximates(at_threshold.len()),
            "limit == len() is still 'every row', not 'narrower than'"
        );
        assert!(
            at_threshold.approximates(at_threshold.len() - 1),
            "at or above the threshold, a strictly narrower pool approximates"
        );
        assert!(
            at_threshold.approximates(1),
            "a small pool still approximates once the store crosses the threshold"
        );
    }

    #[test]
    fn top_matches_falls_back_to_the_exact_sweep_when_the_deadline_is_already_spent() {
        let dim = 12;
        let store = synthetic_passage_store(PASSAGE_ANN_THRESHOLD, dim);
        let query = deterministic_unit_vector(0xFACE, dim);

        let expected = brute_force_top(&store, &query, 20);
        let spent = Deadline::after(Duration::ZERO);
        std::thread::sleep(Duration::from_millis(1));
        assert!(spent.expired());

        let actual = store.top_matches(&query, 20, spent, None);
        assert_eq!(
            actual.iter().map(|&(k, _)| k).collect::<Vec<_>>(),
            expected.iter().map(|&(k, _)| k).collect::<Vec<_>>(),
        );
        assert!(
            store.ann.lock().is_none(),
            "a spent deadline must skip building the index, not error"
        );
    }

    #[test]
    fn ensure_ann_index_gives_up_waiting_once_its_own_deadline_expires() {
        let dim = 12;
        let store = synthetic_passage_store(PASSAGE_ANN_THRESHOLD, dim);

        // Stands in for a build already in progress on another
        // thread: `parking_lot::Mutex` is not reentrant, so this
        // thread's own `try_lock_for` behaves exactly like a real
        // contended wait would — it can never win the lock while the
        // guard below is held, deadline or not.
        let guard = store.ann.lock();
        let waited = Deadline::after(Duration::from_millis(20));
        let result = store.ensure_ann_index(waited);
        drop(guard);

        assert!(
            result.is_none(),
            "a wait that outlasts its own deadline must give up rather than block through \
             someone else's build"
        );
    }

    #[test]
    fn ensure_ann_index_returns_the_cached_index_even_past_an_already_expired_deadline() {
        let dim = 12;
        let store = synthetic_passage_store(PASSAGE_ANN_THRESHOLD, dim);
        assert!(
            store.ensure_ann_index(Deadline::unbounded()).is_some(),
            "the first call builds the index"
        );

        // Try-first, deadline-second: an UNCONTENDED lock must win
        // immediately no matter how spent the deadline already is —
        // only a genuine wait should be what a deadline cuts short.
        let spent = Deadline::after(Duration::ZERO);
        std::thread::sleep(Duration::from_millis(1));
        assert!(spent.expired());
        assert!(
            store.ensure_ann_index(spent).is_some(),
            "an uncontended lock must still hand back the cached index past a spent deadline"
        );
    }

    #[test]
    fn top_matches_uses_the_ann_index_at_the_threshold_and_finds_planted_matches() {
        let dim = 16;
        let mut store = synthetic_passage_store(PASSAGE_ANN_THRESHOLD, dim);
        let query = deterministic_unit_vector(0xA11CE, dim);
        // Ten scattered rows (including row 0, the deterministic first
        // centroid seed, and the last row) become exact copies of the
        // query: an unambiguous top-10 the index must surface in full,
        // not just "mostly". Spread relative to the threshold so the
        // fixture keeps covering the whole store when the threshold is
        // recalibrated.
        let planted: Vec<usize> = (0..10)
            .map(|k| k * (PASSAGE_ANN_THRESHOLD - 1) / 9)
            .collect();
        for &row in &planted {
            let start = row * dim;
            store.data[start..start + dim].copy_from_slice(&query);
        }
        let mut expected_keys: Vec<&PassageKey> =
            planted.iter().map(|&row| &store.keys[row]).collect();
        expected_keys.sort_by(|a, b| a.source.cmp(&b.source).then_with(|| a.index.cmp(&b.index)));

        let hits = store.top_matches(&query, planted.len(), Deadline::unbounded(), None);
        assert!(
            store.ann.lock().is_some(),
            "a store this large, asked for far fewer rows than it has, must engage the index"
        );
        assert_eq!(
            hits.iter().map(|&(k, _)| k).collect::<Vec<_>>(),
            expected_keys,
            "every planted exact match must surface"
        );
        for &(_, score) in &hits {
            assert!(score > 0.999, "{score}");
        }
    }

    /// The #167 source filter on both serve paths. Exact path: the
    /// filtered sweep equals the unfiltered sweep with ineligible rows
    /// removed (scoring is per-row, so filter-then-score and
    /// score-then-filter agree). ANN path: planted exact matches split
    /// across eligible and ineligible sources — every eligible plant
    /// must surface, no ineligible source may, and the page still
    /// fills because the probe widens until the oversample target is
    /// met among eligible rows.
    #[test]
    fn filtered_top_matches_serve_only_eligible_rows_on_both_paths() {
        let dim = 16;
        let even_sources = |rows: usize| -> std::collections::BTreeSet<String> {
            (0..rows).step_by(2).map(|i| format!("doc-{i}")).collect()
        };

        // Exact path (below the threshold).
        let small = synthetic_passage_store(100, dim);
        let query = deterministic_unit_vector(0xF117, dim);
        let eligible = even_sources(100);
        let filtered = small.top_matches(&query, 10, Deadline::unbounded(), Some(&eligible));
        assert_eq!(filtered.len(), 10);
        let expected: Vec<&PassageKey> = brute_force_top(&small, &query, usize::MAX)
            .into_iter()
            .map(|(key, _)| key)
            .filter(|key| eligible.contains(&key.source))
            .take(10)
            .collect();
        assert_eq!(
            filtered.iter().map(|&(k, _)| k).collect::<Vec<_>>(),
            expected,
            "the filtered sweep is the unfiltered sweep minus ineligible rows"
        );

        // ANN path (at the threshold).
        let mut store = synthetic_passage_store(PASSAGE_ANN_THRESHOLD, dim);
        let eligible = even_sources(PASSAGE_ANN_THRESHOLD);
        let planted: Vec<usize> = (0..10)
            .map(|k| k * (PASSAGE_ANN_THRESHOLD - 1) / 9)
            .collect();
        for &row in &planted {
            let start = row * dim;
            store.data[start..start + dim].copy_from_slice(&query);
        }
        let eligible_plants: Vec<&PassageKey> = planted
            .iter()
            .filter(|&&row| row.is_multiple_of(2))
            .map(|&row| &store.keys[row])
            .collect();
        assert!(
            !eligible_plants.is_empty() && eligible_plants.len() < planted.len(),
            "the fixture must split plants across both sides of the filter"
        );

        let hits = store.top_matches(&query, 10, Deadline::unbounded(), Some(&eligible));
        assert!(
            store.ann.lock().is_some(),
            "the filtered search must still engage the index at this scale"
        );
        assert_eq!(hits.len(), 10, "the probe widens until the page fills");
        assert!(
            hits.iter().all(|(key, _)| eligible.contains(&key.source)),
            "nothing outside the eligible set may be served"
        );
        for plant in eligible_plants {
            assert!(
                hits.iter().any(|&(key, _)| key == plant),
                "every eligible planted match must surface"
            );
        }
    }

    #[test]
    fn top_matches_has_reasonable_recall_against_the_exact_sweep() {
        let dim = 16;
        let top = 50;
        let store = synthetic_passage_store(PASSAGE_ANN_THRESHOLD, dim);
        let query = deterministic_unit_vector(0xC0FFEE, dim);

        let expected: std::collections::HashSet<(String, u32)> =
            brute_force_top(&store, &query, top)
                .into_iter()
                .map(|(k, _)| (k.source.clone(), k.index))
                .collect();
        let actual = store.top_matches(&query, top, Deadline::unbounded(), None);
        assert_eq!(actual.len(), top);
        let overlap = actual
            .iter()
            .filter(|&&(k, _)| expected.contains(&(k.source.clone(), k.index)))
            .count();
        // Observed recall on this deterministic fixture is 50/50; 80% is
        // a comfortable margin under that so this stays a "still high
        // recall" regression guard rather than a brittle exact pin.
        assert!(
            overlap * 100 >= top * 80,
            "recall too low against the exact sweep: {overlap}/{top}"
        );
    }

    #[test]
    #[ignore = "wall-clock comparison for manual inspection: cargo test -- --ignored --nocapture"]
    fn passage_ann_index_is_faster_than_the_exact_sweep_at_scale() {
        let dim = 32;
        let rows = 300_000;
        let store = synthetic_passage_store(rows, dim);
        let query = deterministic_unit_vector(0xBEEF, dim);

        let started = std::time::Instant::now();
        let exact = store.exact_top_matches(&query, 50, None);
        let exact_elapsed = started.elapsed();

        // Warm-up: the first call pays the one-time build cost, which
        // this benchmark is not measuring.
        store.top_matches(&query, 50, Deadline::unbounded(), None);
        let started = std::time::Instant::now();
        let approx = store.top_matches(&query, 50, Deadline::unbounded(), None);
        let approx_elapsed = started.elapsed();

        eprintln!(
            "exact sweep: {exact_elapsed:?} for {rows} rows; ann search: {approx_elapsed:?} (after a one-time build)"
        );
        assert_eq!(exact.len(), approx.len());
        assert!(
            approx_elapsed < exact_elapsed,
            "expected the index to beat a full sweep at {rows} rows: exact={exact_elapsed:?} ann={approx_elapsed:?}"
        );
    }

    /// The data [`PASSAGE_ANN_THRESHOLD`] was calibrated on: exact
    /// sweep vs ANN (one-time build + per-query search) wall clock and
    /// ANN recall, swept across corpus sizes bracketing the threshold,
    /// at realistic embedding dimensions, over both data shapes that
    /// bound reality — topic-clustered rows and structureless uniform
    /// ones. Queries are perturbed copies of stored rows (the
    /// paraphrase case the lane exists for). Run it in release or the
    /// numbers lie:
    /// `cargo test --release passage_ann_threshold_calibration -- --ignored --nocapture`
    #[test]
    #[ignore = "calibration sweep for manual inspection: cargo test --release -- --ignored --nocapture"]
    fn passage_ann_threshold_calibration_sweep() {
        const QUERIES: usize = 20;
        // lane_pool(5): what the semantic lane actually asks for at the
        // default serve limit.
        const SERVE_POOL: usize = 50;
        for &dim in &[768usize, 1536] {
            for &rows in &[5_000usize, 10_000, 20_000, 50_000] {
                for clustered in [true, false] {
                    let store = if clustered {
                        clustered_passage_store(rows, dim)
                    } else {
                        synthetic_passage_store(rows, dim)
                    };
                    let queries: Vec<Vec<f32>> = (0..QUERIES)
                        .map(|j| {
                            let row = (j * rows) / QUERIES;
                            let base = &store.data[row * dim..(row + 1) * dim];
                            let noise = deterministic_unit_vector(0x9_000_000 + j as u64, dim);
                            unit(base.iter().zip(&noise).map(|(b, n)| b + 0.6 * n).collect())
                        })
                        .collect();

                    let mut exact_total = Duration::ZERO;
                    let truths: Vec<Vec<(&PassageKey, f32)>> = queries
                        .iter()
                        .map(|q| {
                            let at = std::time::Instant::now();
                            let hits = store.exact_top_matches(q, SERVE_POOL, None);
                            exact_total += at.elapsed();
                            hits
                        })
                        .collect();

                    let at = std::time::Instant::now();
                    let index = PassageAnnIndex::build(&store, Deadline::unbounded());
                    let build = at.elapsed();

                    let mut ann_total = Duration::ZERO;
                    let mut hit10 = 0usize;
                    let mut hit50 = 0usize;
                    for (q, truth) in queries.iter().zip(&truths) {
                        let at = std::time::Instant::now();
                        let hits = index.search(&store, q, SERVE_POOL, None);
                        ann_total += at.elapsed();
                        let id = |key: &PassageKey| (key.source.clone(), key.index);
                        let want10: std::collections::HashSet<_> =
                            truth.iter().take(10).map(|&(k, _)| id(k)).collect();
                        let want50: std::collections::HashSet<_> =
                            truth.iter().map(|&(k, _)| id(k)).collect();
                        hit10 += hits
                            .iter()
                            .take(10)
                            .filter(|&&(k, _)| want10.contains(&id(k)))
                            .count();
                        hit50 += hits
                            .iter()
                            .filter(|&&(k, _)| want50.contains(&id(k)))
                            .count();
                    }
                    eprintln!(
                        "dim {dim:>4} rows {rows:>6} {} | exact {:>10.1?}/q | ann {:>9.1?}/q build {:>10.1?} | recall@10 {:>5.1}% @50 {:>5.1}%",
                        if clustered { "clustered" } else { "uniform  " },
                        exact_total / QUERIES as u32,
                        ann_total / QUERIES as u32,
                        build,
                        hit10 as f64 * 100.0 / (10 * QUERIES) as f64,
                        hit50 as f64 * 100.0 / (SERVE_POOL * QUERIES) as f64,
                    );
                }
            }
        }
    }

    mod proptests {
        use super::*;
        use proptest::prelude::*;

        fn proptest_config() -> ProptestConfig {
            let cases = std::env::var("PROPTEST_CASES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(32);
            ProptestConfig {
                cases,
                ..ProptestConfig::default()
            }
        }

        fn finite_f32_strategy() -> impl Strategy<Value = f32> {
            -1000.0f32..1000.0f32
        }

        fn name_strategy() -> impl Strategy<Value = String> {
            prop_oneof![
                Just("りんご"),
                Just("バナナ"),
                Just("好き"),
                Just("嫌い"),
                Just("concept-a"),
                Just("concept-b"),
                Just("label-x"),
            ]
            .prop_map(|s| s.to_string())
        }

        /// Every row across BOTH tables shares one dimension — the
        /// invariant the refresh enforces (one settled width per pass, a
        /// change wipes the store) and `from_bytes` verifies — so the
        /// dimension is fixed once and threaded through every row.
        fn vector_table_strategy(dim: usize) -> impl Strategy<Value = VectorTable> {
            prop::collection::hash_map(
                name_strategy(),
                (
                    any::<u64>(),
                    prop::collection::vec(finite_f32_strategy(), dim..=dim),
                ),
                0..8,
            )
        }

        fn vector_store_strategy() -> impl Strategy<Value = VectorStore> {
            (1usize..6).prop_flat_map(|dim| {
                (
                    "[a-z0-9-]{1,12}",
                    vector_table_strategy(dim),
                    vector_table_strategy(dim),
                )
                    .prop_map(|(model, concepts, labels)| VectorStore {
                        model,
                        concepts,
                        labels,
                    })
            })
        }

        fn passage_key_strategy() -> impl Strategy<Value = PassageKey> {
            (
                "[a-z/.]{1,12}",
                any::<u32>(),
                any::<u64>(),
                prop::option::of(any::<u64>()),
            )
                .prop_map(|(source, index, hash, question_hash)| PassageKey {
                    source,
                    index,
                    hash,
                    question_hash,
                })
        }

        /// Every row in one store shares a dimension (as `push` enforces),
        /// so the dimension is fixed once and then threaded through every
        /// generated row.
        fn passage_rows_strategy() -> impl Strategy<Value = Vec<(PassageKey, Vec<f32>)>> {
            (1usize..6).prop_flat_map(|dim| {
                prop::collection::vec(
                    (
                        passage_key_strategy(),
                        prop::collection::vec(finite_f32_strategy(), dim..=dim),
                    ),
                    0..8,
                )
            })
        }

        proptest! {
            #![proptest_config(proptest_config())]

            #[test]
            fn vector_store_round_trips_through_bytes(store in vector_store_strategy()) {
                let bytes = store.to_bytes();
                let loaded = VectorStore::from_bytes(&bytes)
                    .expect("a freshly serialized store must always decode");
                prop_assert_eq!(loaded.model, store.model);
                prop_assert_eq!(loaded.concepts, store.concepts);
                prop_assert_eq!(loaded.labels, store.labels);
            }

            #[test]
            fn vector_store_from_bytes_never_panics_on_arbitrary_bytes(
                bytes in prop::collection::vec(any::<u8>(), 0..512),
            ) {
                let _ = VectorStore::from_bytes(&bytes);
            }

            #[test]
            fn vector_store_from_bytes_never_panics_on_mutated_valid_bytes(
                store in vector_store_strategy(),
                mutations in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..16),
            ) {
                let mut bytes = store.to_bytes();
                for (pick, value) in mutations {
                    *pick.get_mut(&mut bytes) = value;
                }
                let _ = VectorStore::from_bytes(&bytes);
            }

            #[test]
            fn passage_vector_store_round_trips_through_bytes(rows in passage_rows_strategy()) {
                let mut store = PassageVectorStore::new("test-model");
                for (key, vector) in rows.clone() {
                    store.push(key, vector);
                }
                prop_assert_eq!(store.len(), rows.len(), "matching dims never get dropped");

                let bytes = store.to_bytes();
                let loaded = PassageVectorStore::from_bytes(&bytes)
                    .expect("a freshly serialized store must always decode");
                prop_assert_eq!(&loaded.model, "test-model");
                let actual: Vec<(PassageKey, Vec<f32>)> = loaded
                    .iter()
                    .map(|(key, vector)| (key.clone(), vector.to_vec()))
                    .collect();
                prop_assert_eq!(actual, rows);
            }

            #[test]
            fn passage_vector_store_from_bytes_never_panics_on_arbitrary_bytes(
                bytes in prop::collection::vec(any::<u8>(), 0..512),
            ) {
                let _ = PassageVectorStore::from_bytes(&bytes);
            }

            #[test]
            fn passage_vector_store_from_bytes_never_panics_on_mutated_valid_bytes(
                rows in passage_rows_strategy(),
                mutations in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..16),
            ) {
                let mut store = PassageVectorStore::new("test-model");
                for (key, vector) in rows {
                    store.push(key, vector);
                }
                let mut bytes = store.to_bytes();
                for (pick, value) in mutations {
                    *pick.get_mut(&mut bytes) = value;
                }
                let _ = PassageVectorStore::from_bytes(&bytes);
            }
        }
    }
}
