use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use taguru::deadline::{Deadline, DeadlineExceeded};

use super::{
    AppState, ContextMeta, Entry, FusedHit, LimitToReach, PassageExplainLookup, PassageSearch,
    PassageSearchExplanation, PassageSearchHit, PassageSearchLanes, PassageVectorGate, StoredWidth,
    VectorLaneIdle, VectorLaneReport, VectorLaneStatus, bm25_path, passage_terms,
    spelled_passage_terms,
};

impl AppState {
    /// Full-text search over the registered passages — the second lane
    /// beside the graph, for knowledge that does not decompose into
    /// triples (procedures, conditions, discourse). Scored per
    /// PARAGRAPH: the ranking unit is what an answer actually cites,
    /// and a long document no longer buries its best paragraph inside
    /// its own length normalization.
    ///
    /// Two ranking lanes, fused: the lexical one runs on the resident
    /// [`crate::bm25::Bm25Index`] (built once per residency, updated in
    /// place by store/retract — a query never re-tokenizes the corpus),
    /// and, where paragraph embedding is on, a semantic one sweeps the
    /// paragraph vectors with the query embedded as
    /// [`EmbedPurpose::Query`]. Fusion is reciprocal rank (k = 60):
    /// rank-based, so the two lanes' incomparable score scales never
    /// need reconciling. Each hit reports its per-lane rank and raw
    /// score — the server presents evidence, the reading LLM judges,
    /// same as resolve's tiers. With the vector lane off or its
    /// provider failing, results degrade to pure BM25 (raw score,
    /// evidence intact) — a broken decoration never breaks the answer.
    ///
    /// Texts resolve through the store afterwards, hash-checked: a
    /// paragraph that changed between a lane's view and now is dropped
    /// rather than served with a stale score against fresh text.
    ///
    /// `floor_override` is the one-call override of the vector lane's
    /// cosine floor — the same chain resolve's `semantic_floor` walks:
    /// override beats `context` setting beats server default. It floors
    /// the only lane with an absolute scale; the fused score is rank
    /// arithmetic (raw BM25 in lexical-only deployments) and carries
    /// no floorable meaning.
    ///
    /// `filter` is the pre-lane source filter (#167): the eligible
    /// source set is computed ONCE from the store's metadata, before
    /// either lane runs, and both lanes serve only from it — BM25
    /// skips ineligible slots, the vector sweep skips ineligible rows
    /// (its ANN probe widening until the oversample target is met
    /// among eligible rows). The returned `filter` report carries the
    /// eligible/total counts the response plan surfaces. Collection
    /// statistics stay corpus-global — see [`crate::bm25::Bm25Index::search`].
    pub fn search_passages(
        &self,
        id: &str,
        query: &str,
        limit: usize,
        floor_override: Option<f32>,
        filter: Option<&crate::passages::SourceFilter>,
        deadline: Deadline,
    ) -> Option<io::Result<PassageSearch>> {
        self.budgeted_cache_use(id, |entry| {
            if limit == 0 {
                tracing::info!(taguru.reason = "zero_limit", "taguru.skip");
                return entry.read_unless_deleted().map(|_fence| {
                    self.short_circuit_filter_report(entry, id, filter)
                        .map(|filter| PassageSearch {
                            hits: Vec::new(),
                            lanes: PassageSearchLanes::ZeroLimit,
                            filter,
                        })
                });
            }
            let query_grams = deduped_query_grams(query);
            if query_grams.is_empty() {
                tracing::info!(taguru.reason = "no_query_terms", "taguru.skip");
                return entry.read_unless_deleted().map(|_fence| {
                    self.short_circuit_filter_report(entry, id, filter)
                        .map(|filter| PassageSearch {
                            hits: Vec::new(),
                            lanes: PassageSearchLanes::NoQueryTerms,
                            filter,
                        })
                });
            }
            let pool = lane_pool(limit);

            // The semantic lane's query embedding runs BEFORE any lock: a
            // provider round trip must never extend the fence below.
            let cue = self.passage_query_cue(entry, query, deadline);
            if let Err(error) = &cue {
                // Degrade, loudly: the lexical lane still answers, and the
                // plan hands the caller the same account this line logs.
                //
                // The field is deliberately never named `error`:
                // tracing-opentelemetry special-cases exactly that name
                // into an exception event and (by default) an ERROR
                // status, which would color the whole active span ERROR
                // for a request that goes on to answer successfully from
                // the lexical lane alone (ADR 0008 §9). `taguru.degrade`,
                // the actual span event for this outcome, is recorded
                // separately where `VectorLaneStatus::QueryEmbeddingFailed`
                // is known (`semantic_work`, below).
                tracing::warn!(
                    context = %id,
                    reason = %error,
                    "passage query embedding failed; serving the lexical lane alone"
                );
            }

            // Everything below holds the read fence: deletion is excluded
            // for the whole search, so `store` IS the resident store
            // throughout — an index built from a handle that predates a
            // reload would silently hide writes that landed in the freshly
            // reloaded store until the next rebuild. Eviction is a
            // different story: this fence lets `Slot::Cold` through, so
            // what actually keeps `evict_entry`'s teardown (`engine.rs`)
            // from racing this search is narrower and holds separately —
            // the resident `store` handle below is an `Arc` the eviction's
            // `passages.take()` cannot invalidate out from under it, and
            // `bm25_index` below hands back the index's own read guard,
            // held for the rest of this call, which likewise keeps
            // eviction's `bm25.take()` waiting until this search is done.
            let fence = entry.read_unless_deleted()?;
            let store = match self.entry_passages(entry, &entry.id) {
                Ok(store) => store,
                Err(error) => return Some(Err(error)),
            };

            // The eligibility set, decided once before either lane runs —
            // both lanes then serve from exactly this set, so they cannot
            // disagree about who was allowed to answer.
            let eligibility = filter.map(|filter| store.eligible_sources(filter));
            let eligible = eligibility.as_ref().map(|(set, _)| set);
            let filter_report =
                eligibility
                    .as_ref()
                    .map(|(set, total)| super::SourceFilterReport {
                        eligible: set.len(),
                        total: *total,
                    });

            let index = match self.bm25_index(entry, &store, id, deadline) {
                Ok(index) => index,
                Err(DeadlineExceeded) => return Some(Err(io::Error::other(DeadlineExceeded))),
            };
            // The two lanes touch disjoint locks — `entry.bm25` (held above
            // as `index`, for the rest of this call) vs. the
            // `passage_vectors` slot behind `passage_vector_gate` — and
            // neither reads the other's output, so they run on their own
            // scoped threads instead of back to back (same `thread::scope`
            // shape `preload_pinned` uses, sized to exactly the two lanes
            // there are) — but only when the semantic lane has real work
            // to do. A failed or absent query embedding resolves to a
            // fixed status with no lock and no sweep, so a lexical-only
            // deployment (or any request whose embedding call failed)
            // would spend a thread-spawn on that fixed lookup for nothing;
            // both lanes run inline on the calling thread instead.

            // `tracing`'s current-span stack is thread-local, so a lane on
            // its own scoped thread would otherwise export as the root of
            // a fresh trace. Captured HERE, on the calling thread — inside
            // `taguru.passage_search` — and re-entered inside each lane,
            // whichever thread it ends up running on (ADR 0008 §10).
            // `Span::none()` when export is off, and `in_scope` on that is
            // a closure call the optimizer removes.
            let parent = tracing::Span::current();

            // Lexical lane: BM25 over the resident index. Hoisted into a
            // closure (previously duplicated between the two branches
            // below) so the span is written once.
            let lexical_work = || {
                parent.in_scope(|| {
                    let span = crate::trace::span!(
                        "taguru.search.bm25",
                        otel.kind = "internal",
                        taguru.search.terms = query_grams.len() as i64,
                        taguru.search.pool = pool as i64,
                        taguru.search.hits = tracing::field::Empty,
                    );
                    let _guard = span.enter();
                    let hits = index.search(&query_grams, pool, eligible);
                    span.record("taguru.search.hits", hits.len() as i64);
                    hits
                })
            };

            // Semantic lane: sweep the paragraph vectors with the
            // pre-embedded query, then drop candidates below the same
            // floor semantic_resolve applies to its own cosine matches
            // — the caller's one-call override beats the context
            // setting beats the server default (`fence` is already
            // this entry's read lock, taken above). Every arm also
            // names what it did: the status the handler serializes
            // into the response's plan, and — for every arm but `Ran` —
            // a `taguru.degrade` span event names it too (ADR 0008 §6.2).
            let semantic_work = || -> (Vec<(String, u32, u64, f32)>, VectorLaneStatus) {
                parent.in_scope(|| {
                    // Mirrors explain's own lazy gate read: only worth the
                    // call once a cue exists to check it against.
                    let gate = match &cue {
                        Ok(Some(_)) => Some(self.passage_vector_gate(entry, &entry.id)),
                        _ => None,
                    };
                    let (hits, status) = match classify_vector_lane(
                        &cue,
                        gate.as_ref(),
                        self.0.embedder.is_some(),
                    ) {
                        Ok((cue, vectors)) => {
                            let floor = self.effective_semantic_floor(floor_override, &fence.meta);
                            (
                                semantic_lane_hits(
                                    vectors.top_matches(cue, pool, deadline, eligible),
                                    floor,
                                ),
                                VectorLaneStatus::Ran { floor },
                            )
                        }
                        Err(idle) => (Vec::new(), idle.into()),
                    };
                    if !matches!(status, VectorLaneStatus::Ran { .. }) {
                        let reason = format!("vector_{}", status.code());
                        tracing::info!(taguru.reason = %reason, "taguru.degrade");
                    }
                    (hits, status)
                })
            };

            let (lexical, (semantic, vector)) = if matches!(cue, Ok(Some(_))) {
                std::thread::scope(|scope| {
                    let lexical_lane = scope.spawn(lexical_work);
                    let semantic_lane = scope.spawn(semantic_work);

                    // A lane panic surfaces exactly like it would have before
                    // this ran on two threads — propagate, not degrade (unlike
                    // hydrate's ensure_context, nothing here waits on a condvar
                    // that a swallowed panic would otherwise strand forever).
                    (
                        lexical_lane.join().expect("lexical lane thread panicked"),
                        semantic_lane.join().expect("semantic lane thread panicked"),
                    )
                })
            } else {
                (lexical_work(), semantic_work())
            };

            let fuse_span = crate::trace::span!(
                "taguru.search.fuse",
                otel.kind = "internal",
                taguru.search.lexical_pool = lexical.len() as i64,
                taguru.search.semantic_pool = semantic.len() as i64,
                taguru.passage.hit_count = tracing::field::Empty,
            );
            let _fuse_guard = fuse_span.enter();
            // Fused iff the lane RAN, not iff any of its candidates
            // survived the floor: a lane that swept and found nothing
            // above the floor still ran, and the score scale it committed
            // to (RRF) must not silently revert to raw BM25 underneath a
            // plan that reports `vector.ran = true` (#601).
            let vector_ran = matches!(vector, VectorLaneStatus::Ran { .. });
            let hits = fuse_passage_lanes(&store, lexical, semantic, limit, vector_ran);
            fuse_span.record("taguru.passage.hit_count", hits.len() as i64);

            Some(Ok(PassageSearch {
                hits,
                lanes: PassageSearchLanes::Ran { vector },
                filter: filter_report,
            }))
        })
    }

    /// The whole account of one source (or one of its paragraphs)
    /// against one query — the same search re-run with nothing
    /// truncated, the target located in it, and each lane's reason
    /// when it has no evidence. `paragraph: None` settles on the
    /// source's best showing: its best-ranked paragraph, or the one
    /// sharing the most query terms when nothing ranked. `limit` is
    /// the search call being explained — the serve/cutoff boundary is
    /// recomputed exactly as `search_passages(limit)` computes it,
    /// pool caps included, `floor_override` too: an explanation under
    /// a different floor would account for a call nobody made.
    /// Read-only. Cost: one unbounded sweep per lane (each honoring
    /// the SAME ANN-vs-exact choice `search_passages` would make for
    /// its own pool size, #601 item 2), then O(log(raw row count))
    /// reruns of the ranking alone — never the paragraph text (#601
    /// item 3) — to verify `limit_to_reach`, `deadline`-checked before
    /// each rerun so a huge corpus's iteration count cannot outrun the
    /// caller's own timeout budget. A target that never ranked at all
    /// additionally costs one `index.explain` per paragraph of the
    /// source, to find the best-sharing one.
    ///
    /// `filter` is the source filter of the search being explained
    /// (#167), applied exactly as `search_passages` applies it: an
    /// ineligible TARGET verdicts `filtered_out` before any scoring,
    /// and an eligible target is ranked against the eligible field
    /// only — an explanation against the unfiltered field would
    /// account for a call nobody made.
    // One parameter per field of the wire request being explained —
    // bundling them would just rename the same arity.
    #[allow(clippy::too_many_arguments)]
    pub fn explain_passage_search(
        &self,
        id: &str,
        query: &str,
        source: &str,
        paragraph: Option<u32>,
        limit: usize,
        floor_override: Option<f32>,
        filter: Option<&crate::passages::SourceFilter>,
        deadline: Deadline,
    ) -> Option<io::Result<PassageExplainLookup>> {
        self.budgeted_cache_use(id, |entry| {
            let query_terms = deduped_spelled_query_terms(query);
            let query_grams: Vec<u64> = query_terms.iter().map(|&(_, gram)| gram).collect();

            // Mirror search_passages: the embedding runs only when a search
            // would have reached it, and before the fence.
            let cue = if query_grams.is_empty() {
                Ok(None)
            } else {
                self.passage_query_cue(entry, query, deadline)
            };

            let fence = entry.read_unless_deleted()?;
            let store = match self.entry_passages(entry, &entry.id) {
                Ok(store) => store,
                Err(error) => return Some(Err(error)),
            };

            let Some(record) = store.get(source) else {
                return Some(Ok(PassageExplainLookup::UnknownSource));
            };
            let paragraphs = record.paragraphs.len();
            if let Some(index) = paragraph
                && (index as usize) >= paragraphs
            {
                return Some(Ok(PassageExplainLookup::IndexOutOfRange { paragraphs }));
            }
            if paragraphs == 0 {
                return Some(Ok(PassageExplainLookup::IndexOutOfRange { paragraphs }));
            }
            // The filter verdict sits between the target checks and the
            // lane verdicts: the target exists and is validly addressed,
            // but the search being explained never considered it.
            if let Some(filter) = filter
                && !filter.matches(&record)
            {
                return Some(Ok(PassageExplainLookup::FilteredOut));
            }
            if query_grams.is_empty() {
                return Some(Ok(PassageExplainLookup::NoQueryTerms));
            }

            let eligibility = filter.map(|filter| store.eligible_sources(filter));
            let eligible = eligibility.as_ref().map(|(set, _)| set);

            let index = match self.bm25_index(entry, &store, id, deadline) {
                Ok(index) => index,
                Err(DeadlineExceeded) => return Some(Err(io::Error::other(DeadlineExceeded))),
            };

            // Sweep both lanes whole, once: a lane's pool cap is a prefix
            // of the same deterministically ordered sweep, so every pool
            // size fusion needs below is a `take` away.
            let lexical_full = index.search(&query_grams, usize::MAX, eligible);
            let floor = self.effective_semantic_floor(floor_override, &fence.meta);
            let gate = match &cue {
                Ok(Some(_)) => Some(self.passage_vector_gate(entry, &entry.id)),
                _ => None,
            };
            let vector_rows: Vec<(String, u32, u64, f32)> = match (&cue, &gate) {
                (Ok(Some(cue)), Some(PassageVectorGate::Ready(vectors))) => vectors
                    .top_matches(cue, usize::MAX, deadline, eligible)
                    .into_iter()
                    .map(|(key, score)| (key.source.clone(), key.index, key.hash, score))
                    .collect(),
                _ => Vec::new(),
            };
            let lexical_lane = |pool: usize| -> Vec<crate::bm25::IndexHit> {
                lexical_full.iter().take(pool).cloned().collect()
            };
            // Cheap owned handles (an `Arc` clone each, no data copy) to
            // the cue and the ready store, stable across `semantic_lane`'s
            // several calls below (#601 item 2's retry-loop replays call
            // back into `top_matches` for a pool the search itself would
            // approximate) instead of re-deriving them from `cue`/`gate`
            // each time. `Some` under exactly the condition
            // `VectorLaneReport::Ran` below settles on.
            let ann_source: Option<(Arc<Vec<f32>>, Arc<crate::embedding::PassageVectorStore>)> =
                match (&cue, &gate) {
                    (Ok(Some(cue)), Some(PassageVectorGate::Ready(vectors)))
                        if cue.len() == vectors.dim() =>
                    {
                        Some((Arc::clone(cue), Arc::clone(vectors)))
                    }
                    _ => None,
                };
            // Whether the vector lane RAN — never "iff a candidate
            // survived the floor" (#601 item 1, mirrors search_passages).
            let lane_ran = ann_source.is_some();
            // Pool first, floor second — the order search_passages applies
            // them in (`top_matches(cue, pool)` then the filter). A pool
            // the real search would approximate replays through the SAME
            // `top_matches` call a search makes (#601 item 2) — below the
            // ANN threshold, or at the full unbounded sweep, that call and
            // taking a prefix of `vector_rows` return byte-for-byte the
            // same rows, so the cheap prefix stays the fast path there.
            let semantic_lane = |pool: usize| -> Vec<(String, u32, u64, f32)> {
                if let Some((cue, vectors)) = &ann_source
                    && vectors.approximates(pool)
                {
                    vectors
                        .top_matches(cue, pool, deadline, eligible)
                        .into_iter()
                        .filter(|&(_, score)| score >= floor)
                        .map(|(key, score)| (key.source.clone(), key.index, key.hash, score))
                        .collect()
                } else {
                    vector_rows
                        .iter()
                        .take(pool)
                        .filter(|&&(.., score)| score >= floor)
                        .cloned()
                        .collect()
                }
            };

            // Rankings only, never the text (#601 item 3): every use below
            // — locating the target, its rank/score/lane evidence, the
            // `served`/`cutoff_score` verdicts, and the `limit_to_reach`
            // probe's reruns — reads nothing but (source, index) identity
            // and lane evidence.
            let full = fuse_passage_ranking(
                &store,
                lexical_lane(usize::MAX),
                semantic_lane(usize::MAX),
                usize::MAX,
                lane_ran,
            );
            // The served list exactly as `search_passages(limit)` builds it.
            let served_hits = fuse_passage_ranking(
                &store,
                lexical_lane(lane_pool(limit)),
                semantic_lane(lane_pool(limit)),
                limit,
                lane_ran,
            );

            let chosen = paragraph
                .or_else(|| ranked_paragraph_of(&full, source, &record))
                .unwrap_or_else(|| {
                    // Nothing of this record generation ranked: the best
                    // showing is the paragraph sharing the most query terms
                    // (the first one, when they tie — including at zero).
                    //
                    // When the source ranked nowhere at all, `shared` is 0
                    // for EVERY paragraph here (issue #604): a live posting
                    // with `tf > 0.0` for any query gram is precisely what
                    // `Bm25Index::search` touches to populate `full`. The
                    // loop sees a nonzero count only when hits of a NEWER
                    // generation (a re-register racing this read) were set
                    // aside by `ranked_paragraph_of`; whatever it then picks
                    // is in range for `record`, and the hash filter below
                    // withholds evidence about bytes this record lacks.
                    let mut best = (0u32, 0usize);
                    for at in 0..paragraphs as u32 {
                        let shared = index.explain(&query_grams, source, at).map_or(0, |lex| {
                            lex.terms.iter().filter(|term| term.tf > 0.0).count()
                        });
                        if shared > best.1 {
                            best = (at, shared);
                        }
                    }
                    best.0
                });
            // `chosen` is in range by construction: an explicit `paragraph`
            // was bounds-checked against `record` above, a ranked one is
            // taken only from a hit carrying this very `record` generation
            // (`ranked_paragraph_of`), and the fallback loop walks
            // `0..paragraphs`. The `let else` keeps that a checked
            // invariant rather than a panic if any of those ever drifts.
            let Some((span, text)) = record.paragraph(chosen as usize) else {
                return Some(Ok(PassageExplainLookup::IndexOutOfRange { paragraphs }));
            };

            // The index answered for the text it saw; evidence about an
            // edited paragraph would explain the wrong bytes, so it is
            // withheld exactly like a stale search hit.
            let lexical = index
                .explain(&query_grams, source, chosen)
                .filter(|lex| lex.hash == span.hash);
            let overlap = lexical
                .as_ref()
                .is_some_and(|lex| lex.terms.iter().any(|term| term.tf > 0.0));
            let paragraph_terms = (!overlap).then(|| {
                // Both sides of the 表記ゆれ verdict on one table: the
                // paragraph's own spellings, questions included, deduped.
                let mut seen = std::collections::HashSet::new();
                let mut terms: Vec<String> = Vec::new();
                let mut take = |raw: &str| {
                    for (spelling, gram) in spelled_passage_terms(raw) {
                        if seen.insert(gram) {
                            terms.push(spelling);
                        }
                    }
                };
                take(text);
                for (at, question) in &record.questions {
                    if *at == chosen {
                        take(question);
                    }
                }
                terms
            });

            let vector = match classify_vector_lane(&cue, gate.as_ref(), self.0.embedder.is_some())
            {
                Ok(_) => {
                    // The target's best cosine across its rows (text row
                    // and doc2query question rows alike), current-text rows
                    // only — a stale row IS "not yet re-embedded". The
                    // sweep is score-descending, so the first row is the
                    // best one, floor or no floor. (A width mismatch never
                    // reaches here — `classify_vector_lane` already routed
                    // it to `WidthChanged`, so `vector_rows` being empty
                    // from `top_matches` refusing the query can't be
                    // misread as `Ran { cosine: None }`, "not yet
                    // embedded", the wrong diagnosis with the wrong repair.)
                    let cosine = vector_rows
                        .iter()
                        .find(|&&(ref row_source, row_index, hash, _)| {
                            row_source == source && row_index == chosen && hash == span.hash
                        })
                        .map(|&(.., score)| score);
                    VectorLaneReport::Ran { floor, cosine }
                }
                Err(idle) => idle.into(),
            };

            // Generation-safe like `chosen` itself: a newer generation's
            // hit at the same (source, index) is evidence about other
            // bytes, so it neither supplies the rank/lane evidence nor
            // counts as served / reached.
            let is_target = |hit: &RankedPassage| is_hit_of_record(hit, source, chosen, &record);
            let rank = full.iter().position(is_target);
            let target = rank.map(|at| &full[at]);
            let served = served_hits.iter().any(is_target);

            // The smallest VERIFIED limit that serves the target: start at
            // its full-ranking rank (and low enough lane pools), rerun the
            // real serve computation, and grow on a miss — RRF against
            // capped pools can seat late double-lane candidates above a
            // mid-pool single-lane hit, so the unbounded rank alone is a
            // floor, not an answer. Three different endings, told apart by
            // `LimitToReach` (#601 item 4): served already, never ranked
            // at all (`rank` itself is `None` — nothing below needs to
            // probe), or the probe below exhausts the raw ceiling without
            // reaching it.
            let limit_to_reach = if served {
                LimitToReach::At(limit)
            } else {
                match rank {
                    None => LimitToReach::NotRanked,
                    Some(at) => {
                        let first = at + 1;
                        let lane_need = target
                            .and_then(|hit| match (hit.bm25, hit.vector) {
                                (Some((bm25, _)), Some((vector, _))) => Some(bm25.max(vector)),
                                (Some((lane, _)), None) | (None, Some((lane, _))) => Some(lane),
                                (None, None) => None,
                            })
                            .map_or(1, lane_pool_floor);
                        // `lane_need` sizes the pool a RAW lane rank would
                        // need, unlike `first` it is not bounded by
                        // `full.len()` — two different things can inflate a
                        // raw rank past it. Under heavy staleness, many raw
                        // lane hits get filtered out before `full` is
                        // built, so `lane_need` overshoots what is actually
                        // necessary there and `full.len()` — always a
                        // legal, still-untried candidate — is the right
                        // first try. But a paragraph can also own several
                        // LIVE rows in a lane (doc2query question rows in
                        // the vector lane), and then `lane_need` is exactly
                        // right while `full.len()`'s own pool
                        // (`lane_pool(full.len())`) is too small to ever
                        // reach it — no amount of retrying at or below
                        // `full.len()` would. So: try the cheap
                        // `full.len()`-bounded candidate first (keeps the
                        // staleness case minimal), and only once that is
                        // exhausted widen to the raw row ceiling `lane_need`
                        // was actually sized for.
                        let raw_ceiling = lexical_full.len().max(vector_rows.len()).max(full.len());
                        let mut candidate = first.max(lane_need).min(full.len());
                        let mut widened = false;
                        let mut reached = None;
                        for _ in 0..probe_budget(raw_ceiling) {
                            // `probe_budget` bounds the ITERATION count, not
                            // wall-clock: each rerun re-ranks up to
                            // `lane_pool(raw_ceiling)` rows, so a caller's
                            // deadline must still cut this short on a huge
                            // corpus rather than trusting the log-scaled
                            // budget alone. A cut-short probe cannot claim
                            // "tried the whole raw ceiling and failed" any
                            // more truthfully than it can claim success, so
                            // it settles on the same `Unreachable` a
                            // completed-but-failed probe does (#601).
                            if deadline.expired() {
                                break;
                            }
                            let rerun = fuse_passage_ranking(
                                &store,
                                lexical_lane(lane_pool(candidate)),
                                semantic_lane(lane_pool(candidate)),
                                candidate,
                                lane_ran,
                            );
                            if rerun.iter().any(is_target) {
                                reached = Some(candidate);
                                break;
                            }
                            if candidate >= raw_ceiling {
                                break;
                            }
                            candidate = advance_probe_candidate(
                                candidate,
                                lane_need,
                                full.len(),
                                raw_ceiling,
                                &mut widened,
                            );
                        }
                        reached.map_or(LimitToReach::Unreachable, LimitToReach::At)
                    }
                }
            };

            Some(Ok(PassageExplainLookup::Explained(Box::new(
                PassageSearchExplanation {
                    paragraph: chosen,
                    paragraphs,
                    paragraph_named: paragraph.is_some(),
                    query_terms,
                    lexical,
                    paragraph_terms,
                    vector,
                    fused: lane_ran,
                    ranked: full.len(),
                    rank: rank.map(|at| at + 1),
                    score: target.map(|hit| hit.score),
                    bm25_lane: target.and_then(|hit| hit.bm25),
                    vector_lane: target.and_then(|hit| hit.vector),
                    limit,
                    served,
                    cutoff_score: served_hits.last().map(|hit| hit.score),
                    limit_to_reach,
                },
            ))))
        })
    }

    /// A resident BM25 index for this entry: build on the residency's
    /// first search, repair a drifted sidecar per source, rebuild when
    /// tombstones have piled up. Double-checked so concurrent first
    /// searches build once. Called under the entry's read fence with
    /// every passage-store lock released — the documented order for
    /// `Entry::bm25` (holding `bm25` while READING the store is fine,
    /// and is how the build works). `Err` when `deadline` expires
    /// before a needed rebuild starts; the index is left as it was.
    ///
    /// Returns the resident index's OWN read guard, taken (or, on a
    /// build/repair, write-then-downgraded) without ever releasing
    /// `entry.bm25` in between — the caller is required to hold it for
    /// as long as it uses the index. That is what actually excludes
    /// [`crate::registry::engine::AppState::evict_entry`]'s `bm25.take()`:
    /// the read fence above (`Slot::Deleted` only) lets `Slot::Cold`
    /// through, so without this the index could be built here, then
    /// snatched out from under a caller that only re-locked to read it
    /// a moment later.
    fn bm25_index<'a>(
        &self,
        entry: &'a Entry,
        store: &crate::passages::PassageStore,
        name: &str,
        deadline: Deadline,
    ) -> Result<parking_lot::MappedRwLockReadGuard<'a, crate::bm25::Bm25Index>, DeadlineExceeded>
    {
        let guard = entry.bm25.read();
        if guard.as_ref().is_some_and(|index| !index.needs_reclaim()) {
            return Ok(parking_lot::RwLockReadGuard::map(guard, |index| {
                index
                    .as_ref()
                    .expect("checked Some above, under the same guard")
            }));
        }
        drop(guard);

        let mut guard = entry.bm25.write();
        let rebuild = match &*guard {
            None => true,
            Some(index) => index.needs_reclaim(),
        };
        if rebuild {
            if deadline.expired() {
                return Err(DeadlineExceeded);
            }
            let records = store.snapshot();
            let built_at = std::time::Instant::now();
            let index = if guard.take().is_some() {
                // Tombstone reclamation: rebuild fresh from the store.
                entry.bm25_dirty.store(true, Ordering::Relaxed);
                crate::bm25::Bm25Index::build(&records)
            } else if let Some(mut loaded) =
                crate::bm25::Bm25Index::load(&bm25_path(&self.0.data_dir, &entry.id))
            {
                // A sidecar spares the re-tokenization, but its save
                // cadence is the flush tick — repair whatever drifted
                // (per source, both directions) instead of trusting
                // or rebuilding wholesale.
                let mut disk = loaded.source_digests();
                let mut drifted = 0usize;
                for (source, record) in &records {
                    if disk.remove(source) != crate::bm25::record_digest(record) {
                        loaded.upsert_source(source, record);
                        drifted += 1;
                    }
                }
                drifted += disk.len();
                for source in disk.keys() {
                    loaded.remove_source(source);
                }
                if drifted > 0 {
                    entry.bm25_dirty.store(true, Ordering::Relaxed);
                }
                loaded
            } else {
                entry.bm25_dirty.store(true, Ordering::Relaxed);
                crate::bm25::Bm25Index::build(&records)
            };
            *guard = Some(index);
            tracing::info!(
                context = %name,
                sources = records.len(),
                ms = built_at.elapsed().as_millis() as u64,
                "BM25 index ready",
            );
        }
        // `guard` is never released between here and the map below —
        // downgrade swaps the lock's mode in place, so eviction's
        // `bm25.write()` still cannot slip in before the caller is done.
        let guard = parking_lot::RwLockWriteGuard::downgrade(guard);
        Ok(parking_lot::RwLockReadGuard::map(guard, |index| {
            index
                .as_ref()
                .expect("just built or confirmed present above, under the same guard")
        }))
    }

    /// The `filter` report a zero-limit or no-query-terms short-circuit
    /// owes the caller: neither lane runs, but the request's source
    /// filter (#167) is still evaluated against the resident store
    /// under the caller's read fence — the same eligibility count the
    /// full search computes — so an empty page under a narrow filter
    /// stays diagnosable without a second call, even when nothing was
    /// searched at all. `None` filter costs nothing extra: the store is
    /// never touched.
    fn short_circuit_filter_report(
        &self,
        entry: &Entry,
        _name: &str,
        filter: Option<&crate::passages::SourceFilter>,
    ) -> io::Result<Option<super::SourceFilterReport>> {
        let Some(filter) = filter else {
            return Ok(None);
        };
        let store = self.entry_passages(entry, &entry.id)?;
        let (eligible, total) = store.eligible_sources(filter);
        Ok(Some(super::SourceFilterReport {
            eligible: eligible.len(),
            total,
        }))
    }

    /// The semantic lane's query embedding, run BEFORE any lock — a
    /// provider round trip must never extend an entry fence. `Ok(None)`
    /// when the lane is off; `Err` carries the provider's refusal for
    /// the caller to log (search) or report (explain).
    fn passage_query_cue(
        &self,
        entry: &Entry,
        query: &str,
        deadline: Deadline,
    ) -> Result<Option<Arc<Vec<f32>>>, String> {
        if !self.passage_embedding_enabled() {
            return Ok(None);
        }
        let embedder = self.0.embedder.clone().expect("enabled implies a provider");
        let stored_width = self.servable_passage_width(entry).map(|width| StoredWidth {
            width,
            seen: &entry.passage_width_seen,
        });
        self.cue_vector(&*embedder, query, stored_width, deadline)
            .map(Some)
    }

    fn servable_passage_width(&self, entry: &Entry) -> Option<usize> {
        let _fence = entry.read_unless_deleted()?;
        self.entry_passages(entry, &entry.id).ok()?;
        match self.passage_vector_gate(entry, &entry.id) {
            PassageVectorGate::Ready(vectors) => Some(vectors.dim()),
            _ => None,
        }
    }

    /// Why the vector lane can or cannot sweep this entry's paragraphs.
    /// Search takes the `Ready` arm and silently skips the rest;
    /// explain names them.
    fn passage_vector_gate(&self, entry: &Entry, stem: &str) -> PassageVectorGate {
        let Some(embedder) = self.0.embedder.as_ref().filter(|_| self.0.embed_passages) else {
            return PassageVectorGate::Disabled;
        };
        let Ok(vectors) = self.entry_passage_vectors(entry, stem) else {
            return PassageVectorGate::Unreadable;
        };
        if vectors.is_empty() {
            return PassageVectorGate::Empty;
        }
        if vectors.model != embedder.model() {
            return PassageVectorGate::ModelChanged {
                stored: vectors.model.clone(),
                current: embedder.model().to_string(),
            };
        }
        PassageVectorGate::Ready(vectors)
    }

    /// The floor the semantic lane drops cosine matches below — the
    /// same chain `semantic_resolve` walks: the caller's one-call
    /// override beats the `context` setting beats the server default.
    fn effective_semantic_floor(&self, floor_override: Option<f32>, meta: &ContextMeta) -> f32 {
        floor_override
            .or(meta.semantic_floor)
            .unwrap_or(self.0.default_semantic_floor)
            .clamp(0.0, 1.0)
    }
}

/// Each lane's over-fetch for one served `limit`: fusion can promote a
/// hit neither lane put in its own top `limit`, and the staleness
/// checks drop stragglers.
fn lane_pool(limit: usize) -> usize {
    limit.saturating_mul(4).max(50)
}

/// The exact inverse of [`lane_pool`] (issue #605): the smallest
/// `limit` whose pool covers a raw lane rank of `lane`. `lane_pool`'s
/// own `.max(50)` floor means any `lane` at or under it needs no more
/// than `limit = 1` — a second, hand-written `lane.div_ceil(4)` at this
/// function's one call site ignored that floor and asked probes to
/// start wider than necessary (conservative, never wrong, just wasted
/// iterations).
fn lane_pool_floor(lane: usize) -> usize {
    if lane <= 50 { 1 } else { lane.div_ceil(4) }
}

/// Classifies the vector lane from `(cue, gate)` — `Ok` once it can
/// actually run (the caller sweeps and builds its own `Ran`, the one
/// variant [`VectorLaneIdle`] leaves out), `Err` with the shared idle
/// reason otherwise. `search_passages`' `semantic_work` and
/// `explain_passage_search` both classify from this exact shape
/// (`gate` is only ever computed once `cue` is `Ok(Some(_))`, so
/// `(Ok(Some(_)), None)` is unreachable by construction, not a case
/// this function must answer for); issue #605 pulled it out of the two
/// independent matches that used to hand-build the shared 5 variants.
fn classify_vector_lane<'a>(
    cue: &'a Result<Option<Arc<Vec<f32>>>, String>,
    gate: Option<&'a PassageVectorGate>,
    provider_configured: bool,
) -> Result<(&'a Arc<Vec<f32>>, &'a crate::embedding::PassageVectorStore), VectorLaneIdle> {
    match (cue, gate) {
        (Err(error), _) => Err(VectorLaneIdle::QueryEmbeddingFailed(error.clone())),
        (Ok(None), _) => Err(VectorLaneIdle::Off {
            provider_configured,
        }),
        // The gate checks the model NAME; the width can still disagree
        // (a dimensions setting changed behind a stable name, #133).
        // Swept anyway, every row would be `similarity`'s silent 0.0 —
        // an empty lane that would then read as "ran" — so the
        // mismatch is named instead, exactly like a model change.
        (Ok(Some(cue)), Some(PassageVectorGate::Ready(vectors))) if cue.len() != vectors.dim() => {
            Err(VectorLaneIdle::WidthChanged {
                stored: vectors.dim(),
                current: cue.len(),
            })
        }
        (Ok(Some(cue)), Some(PassageVectorGate::Ready(vectors))) => Ok((cue, vectors)),
        (Ok(Some(_)), Some(PassageVectorGate::Empty)) => Err(VectorLaneIdle::NoVectors),
        (Ok(Some(_)), Some(PassageVectorGate::Unreadable)) => Err(VectorLaneIdle::Unreadable),
        (Ok(Some(_)), Some(PassageVectorGate::ModelChanged { stored, current })) => {
            Err(VectorLaneIdle::ModelChanged {
                stored: stored.clone(),
                current: current.clone(),
            })
        }
        // Unreachable in practice (a cue exists only when the lane is
        // on), kept for the same defensiveness as the `None` arm below.
        (Ok(Some(_)), Some(PassageVectorGate::Disabled)) => Err(VectorLaneIdle::Off {
            provider_configured,
        }),
        (Ok(Some(_)), None) => unreachable!("the gate is read whenever a cue exists"),
    }
}

/// One step of the `limit_to_reach` probe's candidate growth (#601
/// item 4): a one-time non-doubling widen to at least `lane_need` once
/// `candidate` reaches `full_len`, then doubling, always capped at
/// `raw_ceiling` — see [`probe_budget`] for why this reaches
/// `raw_ceiling` within budget regardless of where it starts.
fn advance_probe_candidate(
    candidate: usize,
    lane_need: usize,
    full_len: usize,
    raw_ceiling: usize,
    widened: &mut bool,
) -> usize {
    if !*widened && candidate >= full_len {
        *widened = true;
        lane_need.max(candidate + 1).min(raw_ceiling)
    } else {
        candidate.saturating_mul(2).min(raw_ceiling)
    }
}

/// How many tries the `limit_to_reach` probe allows itself (#601 item
/// 4): doubling from candidate 1 reaches any `raw_ceiling` within
/// ⌈log2(raw_ceiling)⌉ + 1 tries; +2 covers the initial try and the
/// one-time non-doubling widen step ([`advance_probe_candidate`]),
/// regardless of where the probe actually starts — a higher start only
/// needs FEWER tries. Scales with the search space instead of a fixed
/// constant that silently under-covers a large corpus.
fn probe_budget(raw_ceiling: usize) -> usize {
    raw_ceiling.max(1).ilog2() as usize + 3
}

/// The deduplicated term keys of one query — first occurrence of each
/// key wins, so the stream keeps [`passage_terms`] order.
fn deduped_query_grams(query: &str) -> Vec<u64> {
    let mut seen = std::collections::HashSet::new();
    passage_terms(query)
        .into_iter()
        .filter(|gram| seen.insert(*gram))
        .collect()
}

/// [`deduped_query_grams`] with each key's spelling — the explain
/// path's view of the same stream (same walker, same dedup rule).
fn deduped_spelled_query_terms(query: &str) -> Vec<(String, u64)> {
    let mut seen = std::collections::HashSet::new();
    spelled_passage_terms(query)
        .into_iter()
        .filter(|&(_, gram)| seen.insert(gram))
        .collect()
}

/// The floor-filtered lane view of one vector sweep, in sweep order —
/// the pool cap is the caller's (`top_matches` already applied it).
fn semantic_lane_hits(
    rows: Vec<(&crate::embedding::PassageKey, f32)>,
    floor: f32,
) -> Vec<(String, u32, u64, f32)> {
    rows.into_iter()
        .filter(|&(_, score)| score >= floor)
        .map(|(key, score)| (key.source.clone(), key.index, key.hash, score))
        .collect()
}

/// The best-ranked paragraph of `source` in `ranking`, counting only
/// hits validated against the SAME record generation as `record`
/// (`Arc::ptr_eq`). `explain_passage_search` holds `record` from one
/// `store.get`, while fusion re-reads the store per candidate; a
/// concurrent `store_passages` (not excluded by the shared
/// `read_unless_deleted` fence) can swap in a new generation between
/// the two, whose hit may name a paragraph the held record does not
/// have — or a different text at the same index. Such a hit is not
/// evidence about `record`, so it is treated as not ranked.
fn ranked_paragraph_of(
    ranking: &[RankedPassage],
    source: &str,
    record: &Arc<crate::passages::PassageRecord>,
) -> Option<u32> {
    ranking
        .iter()
        .find(|hit| hit.source == source && Arc::ptr_eq(&hit.record, record))
        .map(|hit| hit.index)
}

/// Whether `hit` is paragraph `index` of `source` validated against
/// the SAME record generation as `record` — the identity
/// [`ranked_paragraph_of`] selects by, applied to locating the chosen
/// paragraph's rank/lane evidence so a racing newer generation's hit
/// at the same index is never mistaken for it.
fn is_hit_of_record(
    hit: &RankedPassage,
    source: &str,
    index: u32,
    record: &Arc<crate::passages::PassageRecord>,
) -> bool {
    hit.source == source && hit.index == index && Arc::ptr_eq(&hit.record, record)
}

/// One ranked candidate, staleness-validated against the store's
/// current paragraph — everything [`fuse_passage_lanes`] computes
/// except the materialized text. `record` is an `Arc` clone (a
/// refcount bump, not a copy) of the SAME immutable snapshot this
/// candidate's hash was checked against — re-storing a source swaps
/// in a whole new `Arc` rather than mutating one in place, so
/// deferring `.paragraph()` off this held handle carries none of the
/// re-validation risk a fresh store lookup would. `explain_passage_
/// search` reruns fusion many times (one unbounded sweep, then
/// O(log candidates) pool replays for `limit_to_reach`, #601 item 3)
/// and only ever needs rank/score/lane evidence and (source, index)
/// identity from those reruns — never the text.
struct RankedPassage {
    source: String,
    index: u32,
    score: f32,
    bm25: Option<(usize, f32)>,
    vector: Option<(usize, f32)>,
    record: Arc<crate::passages::PassageRecord>,
}

/// The ranking core [`fuse_passage_lanes`] wraps: fuse by rank, then
/// validate EACH LANE against the store's current paragraph SPAN —
/// every lane scored the text it saw, and vectors routinely lag the
/// text between refreshes, so a stale lane must neither smuggle its
/// outdated score onto fresh text nor veto the other lane's fresh
/// match; each loses exactly its own evidence (and its fusion term).
/// `fused` is whether the vector lane RAN this call — not whether
/// `semantic` (already floor-filtered) came back non-empty: a lane
/// that swept and found nothing above the floor still ran, and the
/// RRF scale it committed to must not silently revert to raw BM25
/// underneath it (#601 item 1). The top-level score stays the raw
/// BM25 number only when `fused` is false, so a lexical-only
/// deployment (or a call whose embedding failed) keeps its historical
/// score semantics.
fn fuse_passage_ranking(
    store: &crate::passages::PassageStore,
    lexical: Vec<crate::bm25::IndexHit>,
    semantic: Vec<(String, u32, u64, f32)>,
    limit: usize,
    fused: bool,
) -> Vec<RankedPassage> {
    const RRF_K: f32 = 60.0;
    let mut accumulated: HashMap<(String, u32), FusedHit> = HashMap::new();
    // Both lanes are first-wins (issue #605): `Bm25Index::upsert_source`
    // tombstones a source before rebuilding its slots, so at most one
    // alive slot exists per (source, index) and the BM25 lane cannot
    // actually emit a duplicate today — but nothing enforced that here,
    // and the vector lane's rationale below applies just as much to a
    // future BM25 lane change. Matching policies means one comment
    // documents both instead of two contradicting each other.
    for (rank, (source, index, hash, score)) in lexical.into_iter().enumerate() {
        let slot = accumulated.entry((source, index)).or_default();
        if slot.bm25.is_none() {
            slot.bm25 = Some((rank + 1, score, hash));
        }
    }
    for (rank, (source, index, hash, score)) in semantic.into_iter().enumerate() {
        // A paragraph can hit this lane several times (its own text
        // row plus its doc2query question rows); ranks ascend, so
        // the first arrival is its best showing and later ones must
        // not overwrite it.
        let slot = accumulated.entry((source, index)).or_default();
        if slot.vector.is_none() {
            slot.vector = Some((rank + 1, score, hash));
        }
    }

    let rrf =
        |lane: &Option<(usize, f32)>| lane.map_or(0.0, |(rank, _)| 1.0 / (RRF_K + rank as f32));
    let mut ranked: Vec<RankedPassage> = Vec::new();
    for ((source, index), lanes) in accumulated {
        let Some(record) = store.get(&source) else {
            continue;
        };
        let Some((span, _)) = record.paragraph(index as usize) else {
            continue;
        };
        let bm25 = lanes
            .bm25
            .filter(|&(.., hash)| hash == span.hash)
            .map(|(rank, score, _)| (rank, score));
        let vector = lanes
            .vector
            .filter(|&(.., hash)| hash == span.hash)
            .map(|(rank, score, _)| (rank, score));
        if bm25.is_none() && vector.is_none() {
            continue;
        }
        let score = if fused {
            rrf(&bm25) + rrf(&vector)
        } else {
            // Unreachable (issue #605): `fused` is false only when the
            // vector lane never ran, which both callers arrange to
            // also mean `vector` (this slot's own lane hit) is `None`
            // — `search_passages`' `semantic_lane` only ever returns
            // hits under `VectorLaneStatus::Ran`, and explain's
            // `vector_rows` (built from `top_matches`) is empty
            // whenever `ann_source`/`lane_ran` is `None` (a width
            // mismatch makes `top_matches` refuse the query too, see
            // `PassageVectorStore::top_matches`). So whenever this
            // branch runs, `bm25.is_none() && vector.is_none()` above
            // would already have `continue`d unless `bm25` is `Some` —
            // this `unwrap_or` never actually falls back to its
            // default.
            bm25.map(|(_, score)| score).unwrap_or(0.0)
        };
        ranked.push(RankedPassage {
            source,
            index,
            score,
            bm25,
            vector,
            record,
        });
    }
    ranked.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.source.cmp(&b.source))
            .then_with(|| a.index.cmp(&b.index))
    });
    ranked.truncate(limit);
    ranked
}

/// [`fuse_passage_ranking`] plus the materialized paragraph text —
/// `search_passages`'s own wrapper: every served hit needs text, but
/// only for the (already truncated to `limit`) survivors, so this
/// stays a plain `map` over the ranking rather than a second pass
/// over the whole candidate pool.
fn fuse_passage_lanes(
    store: &crate::passages::PassageStore,
    lexical: Vec<crate::bm25::IndexHit>,
    semantic: Vec<(String, u32, u64, f32)>,
    limit: usize,
    fused: bool,
) -> Vec<PassageSearchHit> {
    fuse_passage_ranking(store, lexical, semantic, limit, fused)
        .into_iter()
        .filter_map(|ranked| {
            let (_, text) = ranked.record.paragraph(ranked.index as usize)?;
            let annotations =
                store.annotations_on(&ranked.source, Some(ranked.index), &ranked.record);
            Some(PassageSearchHit {
                annotations,
                source: ranked.source,
                index: ranked.index,
                score: ranked.score,
                text: text.to_string(),
                bm25: ranked.bm25,
                vector: ranked.vector,
                record: ranked.record,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use super::*;
    use crate::embedding::{EmbedPurpose, EmbeddingProvider};
    use crate::registry::test_support::{
        MockEmbeddings, boot_for_passage_embedding, plain, scratch_dir,
    };

    #[test]
    fn passage_search_ranks_the_answering_text_first() {
        let dir = scratch_dir("bm25");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "第2段落".to_string(),
            "原料米には主に山田錦を使い、精米歩合は50パーセントまで磨く。".to_string(),
        );
        passages.insert(
            "第3段落".to_string(),
            "杜氏の高瀬は南部杜氏の出身で、経験は30年を超える。".to_string(),
        );
        passages.insert(
            "第5段落".to_string(),
            "蔵開きの祭りでは、雲居山の伏流水で仕込んだ新酒がふるまわれる。".to_string(),
        );
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();

        // The procedural question never became a triple; the text lane
        // must still hand back the passage that answers it, first.
        let hits = state
            .search_passages(
                &state.id_of("sake"),
                "精米歩合はどこまで磨く?",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert_eq!(hits[0].source, "第2段落");
        assert!(hits[0].score > 0.0);

        // No shared bigrams at all → nothing, not noise.
        assert!(
            state
                .search_passages(
                    &state.id_of("sake"),
                    "unrelated english words",
                    3,
                    None,
                    None,
                    Deadline::unbounded()
                )
                .unwrap()
                .unwrap()
                .hits
                .is_empty()
        );
        assert!(
            state
                .search_passages(
                    &state.id_of("nope"),
                    "x",
                    3,
                    None,
                    None,
                    Deadline::unbounded()
                )
                .is_none()
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn passage_search_discriminates_english_by_words() {
        let dir = scratch_dir("bm25-english");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("papers", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // English prose shares nearly every character pair across
        // documents; only word terms can tell these two apart. The
        // real-world case: a famous quote had to be found in the essay
        // that contains it, not in whichever essay mentions the topic.
        let mut passages = BTreeMap::new();
        passages.insert(
            "第51篇".to_string(),
            "The great security against a gradual concentration of the several powers \
             in the same department consists in giving to those who administer each \
             department the necessary constitutional means and personal motives to \
             resist encroachments of the others. Ambition must be made to counteract \
             ambition."
                .to_string(),
        );
        passages.insert(
            "第70篇".to_string(),
            "Energy in the executive is a leading character in the definition of good \
             government. It is essential to the protection of the community against \
             foreign attacks and to the security of liberty against the enterprises \
             and assaults of ambition, of faction, and of anarchy."
                .to_string(),
        );
        state
            .store_passages(&state.id_of("papers"), plain(passages))
            .unwrap()
            .unwrap();

        let hits = state
            .search_passages(
                &state.id_of("papers"),
                "ambition must be made to counteract ambition",
                2,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert_eq!(hits[0].source, "第51篇");
        assert!(
            hits.len() < 2 || hits[0].score > hits[1].score,
            "the containing passage must win decisively, not by tie-break"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_camel_case_piece_finds_the_passage() {
        let dir = scratch_dir("camel");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("code", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // "AppState" and "PathBuf" occur only as camelCase tokens here —
        // none of their pieces appears as a standalone word.
        let mut passages = BTreeMap::new();
        passages.insert(
            "src/registry.rs:AppState".to_string(),
            "impl AppState { pub fn boot_with(dir: PathBuf) -> Self { todo!() } }".to_string(),
        );
        state
            .store_passages(&state.id_of("code"), plain(passages))
            .unwrap()
            .unwrap();

        for query in ["state", "State", "app", "path"] {
            let hits = state
                .search_passages(
                    &state.id_of("code"),
                    query,
                    3,
                    None,
                    None,
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap()
                .hits;
            assert_eq!(
                hits.first().map(|hit| hit.source.as_str()),
                Some("src/registry.rs:AppState"),
                "a piece of a camelCase identifier must reach its passage (query {query:?})"
            );
        }

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn passage_search_returns_the_answering_paragraph_not_the_whole_document() {
        let dir = scratch_dir("bm25-paragraph");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // One document, three paragraphs; only the middle one answers.
        let mut passages = BTreeMap::new();
        passages.insert(
            "docs/aomine.md".to_string(),
            "青嶺酒造は雲居県霧沢町の蔵元である。\n\n原料米には山田錦を使い、精米歩合は50パーセントまで磨く。\n\n蔵開きの祭りでは新酒がふるまわれる。".to_string(),
        );
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();

        let hits = state
            .search_passages(
                &state.id_of("sake"),
                "精米歩合はどこまで磨く?",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert_eq!(
            (hits[0].source.as_str(), hits[0].index),
            ("docs/aomine.md", 1),
            "the hit names the paragraph, not just the document"
        );
        assert_eq!(
            hits[0].text, "原料米には山田錦を使い、精米歩合は50パーセントまで磨く。",
            "the text is the answering paragraph alone"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_store_after_the_first_search_updates_the_index_in_place() {
        let dir = scratch_dir("bm25-incremental");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("第1章".to_string(), "青嶺酒造の創業は1907年。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();

        // First search builds the resident index.
        assert!(
            !state
                .search_passages(
                    &state.id_of("sake"),
                    "創業はいつ",
                    3,
                    None,
                    None,
                    Deadline::unbounded()
                )
                .unwrap()
                .unwrap()
                .hits
                .is_empty()
        );

        // A later store must reach searches through the in-place
        // update — no reclaim is due, so a rebuild cannot be the
        // reason this passes.
        let mut more = BTreeMap::new();
        more.insert(
            "第2章".to_string(),
            "杜氏の高瀬は南部杜氏の出身。".to_string(),
        );
        state
            .store_passages(&state.id_of("sake"), plain(more))
            .unwrap()
            .unwrap();
        let hits = state
            .search_passages(
                &state.id_of("sake"),
                "杜氏の出身",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert_eq!(hits[0].source, "第2章");

        // And a retraction disappears the same way.
        state.retract_source(&state.id_of("sake"), "第2章").unwrap();
        assert!(
            state
                .search_passages(
                    &state.id_of("sake"),
                    "杜氏の出身",
                    3,
                    None,
                    None,
                    Deadline::unbounded()
                )
                .unwrap()
                .unwrap()
                .hits
                .iter()
                .all(|hit| hit.source != "第2章"),
            "a retracted source must leave the index too"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn passage_search_survives_a_restart_without_retokenizing() {
        let dir = scratch_dir("bm25-persist");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            let mut passages = BTreeMap::new();
            passages.insert("第1章".to_string(), "青嶺酒造の創業は1907年。".to_string());
            state
                .store_passages(&state.id_of("sake"), plain(passages))
                .unwrap()
                .unwrap();
            // First search builds and marks dirty; the tick persists.
            state
                .search_passages(
                    &state.id_of("sake"),
                    "創業はいつ",
                    3,
                    None,
                    None,
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state.flush_dirty();
            let stem = state.stem_of("sake").unwrap();
            assert!(bm25_path(&dir, &stem).exists());
        }

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let hits = state
            .search_passages(
                &state.id_of("sake"),
                "創業はいつ",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert_eq!(hits[0].source, "第1章");
        let entry = state.lookup_named("sake").unwrap();
        assert!(
            !entry.bm25_dirty.load(Ordering::Relaxed),
            "a clean sidecar loads as-is — nothing drifted, nothing re-tokenized"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_whitespace_only_source_does_not_leave_the_sidecar_permanently_dirty() {
        // #603: a source whose text splits to zero paragraphs (a
        // whitespace-only passage — `interpret_passages` lets it
        // through the public API uncaught) used to make `record_digest`
        // return `Some(FNV1A_OFFSET)` while `source_digests` carried no
        // entry for it at all. The repair loop in `bm25_index` read
        // that as permanent drift: `bm25_dirty` got set on every
        // residency, the sidecar got rewritten on every flush, and
        // `upsert_source` never had anything to append that would make
        // the two sides agree.
        let dir = scratch_dir("bm25-blank-source");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            let mut passages = BTreeMap::new();
            passages.insert("第1章".to_string(), "青嶺酒造の創業は1907年。".to_string());
            passages.insert("空欄".to_string(), "   \n\n\t \n".to_string());
            state
                .store_passages(&state.id_of("sake"), plain(passages))
                .unwrap()
                .unwrap();
            state
                .search_passages(
                    &state.id_of("sake"),
                    "創業はいつ",
                    3,
                    None,
                    None,
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state.flush_dirty();
        }

        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let hits = state
            .search_passages(
                &state.id_of("sake"),
                "創業はいつ",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert_eq!(hits[0].source, "第1章");
        let entry = state.lookup_named("sake").unwrap();
        assert!(
            !entry.bm25_dirty.load(Ordering::Relaxed),
            "a whitespace-only source must not read as drifted on a clean sidecar"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_stale_index_sidecar_is_repaired_by_the_source_digest_mismatch() {
        let dir = scratch_dir("bm25-stale");
        {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            let mut passages = BTreeMap::new();
            passages.insert("第1章".to_string(), "杜氏は高瀬である。".to_string());
            passages.insert("第2章".to_string(), "仕込み水は伏流水。".to_string());
            state
                .store_passages(&state.id_of("sake"), plain(passages))
                .unwrap()
                .unwrap();
            state
                .search_passages(
                    &state.id_of("sake"),
                    "杜氏",
                    3,
                    None,
                    None,
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            state.flush_dirty(); // the sidecar now says 高瀬
        }

        // A new run edits 第1章 and searches BEFORE any flush: the
        // sidecar on disk still carries the old paragraph.
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        let mut edited = BTreeMap::new();
        edited.insert("第1章".to_string(), "杜氏は佐伯に交代した。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(edited))
            .unwrap()
            .unwrap();
        let hits = state
            .search_passages(
                &state.id_of("sake"),
                "杜氏は誰",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert!(
            hits[0].text.contains("佐伯"),
            "the digest mismatch must repair 第1章 from the store, got {:?}",
            hits[0].text
        );
        let entry = state.lookup_named("sake").unwrap();
        assert!(
            entry.bm25_dirty.load(Ordering::Relaxed),
            "a repair leaves the sidecar stale until the next tick"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_corrupt_index_sidecar_falls_back_to_a_full_rebuild_not_an_outage() {
        let dir = scratch_dir("bm25-corrupt");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "第1章".to_string(),
            "蔵開きの祭りでは新酒がふるまわれる。".to_string(),
        );
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();
        let stem = state.stem_of("sake").unwrap();
        fs::write(bm25_path(&dir, &stem), b"not an index").unwrap();

        let hits = state
            .search_passages(
                &state.id_of("sake"),
                "蔵開きの祭り",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert_eq!(hits[0].source, "第1章");
        state.flush_dirty();
        assert!(
            crate::bm25::Bm25Index::load(&bm25_path(&dir, &stem)).is_some(),
            "the tick replaces the corpse with a valid sidecar"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn eviction_drops_the_resident_index_and_a_later_search_rebuilds_it() {
        let dir = scratch_dir("bm25-evict");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "第1章".to_string(),
            "蔵開きの祭りでは新酒がふるまわれる。".to_string(),
        );
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();
        assert!(
            !state
                .search_passages(
                    &state.id_of("sake"),
                    "蔵開きの祭り",
                    3,
                    None,
                    None,
                    Deadline::unbounded()
                )
                .unwrap()
                .unwrap()
                .hits
                .is_empty()
        );

        let entry = state.lookup_named("sake").unwrap();
        assert!(state.evict_entry("sake", &entry));
        assert!(
            entry.bm25.read().is_none(),
            "eviction must drop the resident index"
        );
        assert_eq!(
            state
                .search_passages(
                    &state.id_of("sake"),
                    "蔵開きの祭り",
                    3,
                    None,
                    None,
                    Deadline::unbounded()
                )
                .unwrap()
                .unwrap()
                .hits[0]
                .source,
            "第1章",
            "the next search rebuilds and still answers"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// The fix for the reachable panic #600 item 1 documents: the read
    /// fence (`read_unless_deleted`) lets `Slot::Cold` through, so it
    /// alone never excluded `evict_entry`'s unlocked `bm25.take()`
    /// (`engine.rs`) — only the index's OWN guard, held for the
    /// caller's whole use, does. Exercises both paths `bm25_index`
    /// takes: building fresh (no resident index yet) and reading an
    /// already-resident one — `evict_entry`'s `entry.bm25.write()`
    /// must find the lock held throughout either.
    #[test]
    fn bm25_index_holds_its_read_guard_against_a_racing_eviction() {
        let dir = scratch_dir("bm25-guard");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "第1章".to_string(),
            "蔵開きの祭りでは新酒がふるまわれる。".to_string(),
        );
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();

        let entry = state.lookup_named("sake").unwrap();
        let store = state.entry_passages(&entry, &entry.id).unwrap();

        // Build path: nothing resident yet.
        {
            let guard = state
                .bm25_index(&entry, &store, "sake", Deadline::unbounded())
                .unwrap();
            assert!(
                entry.bm25.try_write().is_none(),
                "the just-built index's guard must still hold entry.bm25, \
                 exactly what would block evict_entry's take()"
            );
            assert!(
                !guard
                    .search(&deduped_query_grams("蔵開きの祭り"), 3, None)
                    .is_empty(),
                "the held guard still serves a real search"
            );
        }
        assert!(
            entry.bm25.try_write().is_some(),
            "the guard releases entry.bm25 once the caller is done with it"
        );

        // Cached path: the index built above is already resident and
        // not due for reclaim, so this call takes the cheap read-only
        // branch — which must hold the guard exactly the same way.
        {
            let guard = state
                .bm25_index(&entry, &store, "sake", Deadline::unbounded())
                .unwrap();
            assert!(
                entry.bm25.try_write().is_none(),
                "the cached index's guard must also still hold entry.bm25"
            );
            drop(guard);
        }

        let _ = fs::remove_dir_all(dir);
    }

    /// The fast-path check (`is_some_and(|index| !index.needs_reclaim())`)
    /// must only skip the write-locked rebuild for an index that is
    /// actually fresh — flipping that `!` would instead skip the
    /// rebuild for a STALE one (serving it forever, tombstones and
    /// all) while every other test here only ever exercises a fresh
    /// index, so nothing else catches the flip. Forces the resident
    /// index into "needs reclaim" directly (many upserts of the same
    /// single-paragraph source, each tombstoning the previous one) —
    /// far cheaper than driving 1000+ real store round trips through
    /// `store_passages` to cross the reclaim threshold.
    #[test]
    fn bm25_index_reclaims_a_stale_resident_index_instead_of_serving_it_as_is() {
        let dir = scratch_dir("bm25-reclaim");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "第1章".to_string(),
            "蔵開きの祭りでは新酒がふるまわれる。".to_string(),
        );
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();

        let entry = state.lookup_named("sake").unwrap();
        let store = state.entry_passages(&entry, &entry.id).unwrap();
        let record = store.get("第1章").unwrap();

        let mut stale = crate::bm25::Bm25Index::build(&[("第1章".to_string(), record.clone())]);
        for _ in 0..1026 {
            stale.upsert_source("第1章", &record);
        }
        assert!(
            stale.needs_reclaim(),
            "test setup: this index must actually be stale"
        );
        *entry.bm25.write() = Some(stale);

        let guard = state
            .bm25_index(&entry, &store, "sake", Deadline::unbounded())
            .unwrap();
        assert!(
            !guard.needs_reclaim(),
            "a stale resident index must be reclaimed on the next call, \
             not handed back exactly as it was"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// [`AppState::bm25_index`]'s `Err(DeadlineExceeded)` path — the one
    /// arm the guard-holding tests above never take. An already-expired
    /// deadline against an entry with no resident index at all: the
    /// build is required (`rebuild` is unconditionally true when the
    /// slot is `None`) and must be refused, without leaving a stray
    /// write lock behind for the caller.
    #[test]
    fn bm25_index_refuses_to_build_once_the_deadline_has_expired() {
        let dir = scratch_dir("bm25-deadline");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "第1章".to_string(),
            "蔵開きの祭りでは新酒がふるまわれる。".to_string(),
        );
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();

        let entry = state.lookup_named("sake").unwrap();
        let store = state.entry_passages(&entry, &entry.id).unwrap();
        let already_expired = Deadline::after(std::time::Duration::ZERO);

        assert!(
            state
                .bm25_index(&entry, &store, "sake", already_expired)
                .is_err(),
            "a build against an expired deadline must be refused"
        );
        assert!(
            entry.bm25.read().is_none(),
            "a refused build must leave no index behind"
        );
        assert!(
            entry.bm25.try_write().is_some(),
            "a refused build must release entry.bm25, not strand the write lock"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// A regression for a false-negative `limit_to_reach`: a raw semantic
    /// lane rank counts every row the vector store holds for a source,
    /// stale ones included, so it can run far ahead of `full.len()` (the
    /// count that actually survives the staleness filter). `lane_need`
    /// derives from that raw rank; before the fix it sized the starting
    /// candidate past `full.len()` and the search bailed out with "no
    /// limit reaches it" without ever trying `full.len()` itself — which,
    /// being the target's own rank in `full`, always would have.
    #[test]
    fn limit_to_reach_is_not_a_false_negative_when_stale_rows_inflate_the_raw_lane_rank() {
        struct MarkerEmbeddings;
        impl EmbeddingProvider for MarkerEmbeddings {
            fn model(&self) -> &str {
                "marker"
            }
            fn embed(
                &self,
                texts: &[&str],
                _purpose: EmbedPurpose,
                _deadline: Deadline,
            ) -> Result<Vec<Vec<f32>>, String> {
                Ok(texts
                    .iter()
                    .map(|text| {
                        if text.starts_with("TARGETMARKER") {
                            vec![0.5, 0.8660254]
                        } else {
                            vec![1.0, 0.0]
                        }
                    })
                    .collect())
            }
        }

        let dir = scratch_dir("limit-to-reach-stale");
        let state = boot_for_passage_embedding(&dir, Arc::new(MarkerEmbeddings), 20_000);
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();

        let mut passages = BTreeMap::new();
        passages.insert("fresh-doc".to_string(), "FRESHMARKER".to_string());
        passages.insert("target-doc".to_string(), "TARGETMARKER".to_string());
        for i in 0..15 {
            passages.insert(format!("decoy-{i:02}"), "DECOYMARKER".to_string());
        }
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        // Edit every decoy without re-embedding: their vector rows stay
        // in the store at the old hash, tied with `fresh-doc` at the top
        // of the raw cosine sweep, but staleness drops all 15 out of
        // `full` — so they inflate the target's raw rank without ever
        // occupying a `full` slot themselves.
        let mut edited = BTreeMap::new();
        for i in 0..15 {
            edited.insert(format!("decoy-{i:02}"), "DECOYMARKER-EDITED".to_string());
        }
        state
            .store_passages(&state.id_of("sake"), plain(edited))
            .unwrap()
            .unwrap();

        let explanation = state
            .explain_passage_search(
                &state.id_of("sake"),
                "QUERYMARKER",
                "target-doc",
                None,
                1,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let PassageExplainLookup::Explained(explanation) = explanation else {
            panic!("expected an Explained verdict");
        };
        assert!(
            !explanation.served,
            "fresh-doc alone fills the one requested seat"
        );
        assert_eq!(
            explanation.ranked, 2,
            "only fresh-doc and target-doc survive the staleness filter"
        );
        assert_eq!(
            explanation.limit_to_reach,
            LimitToReach::At(2),
            "full.len() (2) is itself a valid, untried candidate — it must not \
             be skipped as unreachable just because lane_need overshoots it"
        );

        let hits = state
            .search_passages(
                &state.id_of("sake"),
                "QUERYMARKER",
                2,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert!(
            hits.iter().any(|hit| hit.source == "target-doc"),
            "limit_to_reach must actually reach it: {hits:?}"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// A false-negative twin of the regression above, this time from a
    /// healthy cause: doc2query gives one paragraph several vector rows
    /// (its text plus each stored question), so a raw semantic-lane rank
    /// can run far past `full.len()` even when every row is current. The
    /// fix above clamps the starting candidate to `full.len()`, but
    /// `full.len()` is only a valid candidate when ITS OWN lane pool
    /// (`full.len() * 4`, floored at 50) actually reaches the target's
    /// raw row — here two decoys carrying 30 questions each plant 62
    /// perfect-cosine rows ahead of the target's one, past that 50-row
    /// floor, so clamping to `full.len()` (3) still bails out on a limit
    /// that would have served it.
    #[test]
    fn limit_to_reach_is_not_a_false_negative_when_doc2query_questions_inflate_the_raw_lane_rank() {
        struct MarkerEmbeddings;
        impl EmbeddingProvider for MarkerEmbeddings {
            fn model(&self) -> &str {
                "marker"
            }
            fn embed(
                &self,
                texts: &[&str],
                _purpose: EmbedPurpose,
                _deadline: Deadline,
            ) -> Result<Vec<Vec<f32>>, String> {
                Ok(texts
                    .iter()
                    .map(|text| {
                        if text.starts_with("TARGETMARKER") {
                            vec![0.5, 0.8660254]
                        } else {
                            vec![1.0, 0.0]
                        }
                    })
                    .collect())
            }
        }

        let dir = scratch_dir("limit-to-reach-doc2query");
        let state = boot_for_passage_embedding(&dir, Arc::new(MarkerEmbeddings), 20_000);
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();

        let mut passages = BTreeMap::new();
        passages.insert(
            "target-doc".to_string(),
            crate::passages::PassageSubmission {
                text: "TARGETMARKER".to_string(),
                questions: Vec::new(),
                sections: Vec::new(),
                locators: Vec::new(),
                meta: crate::passages::SourceMeta::default(),
            },
        );
        for i in 0..2 {
            let questions = (0..30)
                .map(|q| (0, format!("DECOYQUESTION{i}X{q}")))
                .collect();
            passages.insert(
                format!("decoy-{i:02}"),
                crate::passages::PassageSubmission {
                    text: "DECOYMARKER".to_string(),
                    questions,
                    sections: Vec::new(),
                    locators: Vec::new(),
                    meta: crate::passages::SourceMeta::default(),
                },
            );
        }
        state
            .store_passages(&state.id_of("sake"), passages)
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        let explanation = state
            .explain_passage_search(
                &state.id_of("sake"),
                "QUERYMARKER",
                "target-doc",
                None,
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let PassageExplainLookup::Explained(explanation) = explanation else {
            panic!("expected an Explained verdict");
        };
        assert!(
            !explanation.served,
            "the two decoys alone fill all three requested seats"
        );
        assert_eq!(
            explanation.ranked, 3,
            "target-doc and both decoys all survive — nothing here is stale"
        );
        assert_eq!(
            explanation.limit_to_reach,
            LimitToReach::At(16),
            "target-doc's raw vector-lane rank is 63rd (62 decoy rows \
             ahead of it); lane_pool(16) = 64 is the smallest pool that \
             reaches it, and full.len() (3) must widen to it rather than \
             give up once its own 50-row pool comes up short"
        );
        let LimitToReach::At(reach) = explanation.limit_to_reach else {
            panic!("expected At, got {:?}", explanation.limit_to_reach);
        };

        let hits = state
            .search_passages(
                &state.id_of("sake"),
                "QUERYMARKER",
                reach,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert!(
            hits.iter().any(|hit| hit.source == "target-doc"),
            "limit_to_reach must actually reach it: {hits:?}"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_stored_question_row_answers_a_question_shaped_query_at_its_paragraph() {
        let dir = scratch_dir("doc2query-hit");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "doc".to_string(),
            crate::passages::PassageSubmission {
                text: "りんごは真っ赤に実った。".to_string(),
                questions: vec![(0, "アップルはどんな色?".to_string())],
                sections: Vec::new(),
                locators: Vec::new(),
                meta: crate::passages::SourceMeta::default(),
            },
        );
        state
            .store_passages(&state.id_of("fruit"), passages)
            .unwrap()
            .unwrap();
        let outcome = state
            .refresh_passage_embeddings(&state.id_of("fruit"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(
            (outcome.embedded, outcome.total),
            (2, 2),
            "the paragraph row and its question row both embed"
        );

        // The query matches the QUESTION row's wording, not the text's;
        // both rows point at the same paragraph, so the lane must fold
        // them into one hit at the question row's better rank.
        let hits = state
            .search_passages(
                &state.id_of("fruit"),
                "アップル",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert_eq!(hits.len(), 1, "one paragraph, one hit — never a dup");
        assert_eq!((hits[0].source.as_str(), hits[0].index), ("doc", 0));
        assert!(
            hits[0].text.contains("りんご"),
            "the text served is the PARAGRAPH"
        );
        let (rank, cosine) = hits[0].vector.expect("found via the question row");
        assert_eq!(rank, 1);
        assert!(cosine > 0.99, "{cosine}");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn hybrid_search_surfaces_a_vector_only_hit_that_shares_no_letters() {
        // The Q→A gap in miniature: the query shares no bigrams with
        // the stored paragraph, so the lexical lane alone returns
        // nothing — the vector lane is what finds it, and the response
        // says so.
        let dir = scratch_dir("hybrid-vector-only");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "りんごは真っ赤に実った。".to_string());
        state
            .store_passages(&state.id_of("fruit"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("fruit"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        let hits = state
            .search_passages(
                &state.id_of("fruit"),
                "アップル",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert_eq!(hits[0].source, "doc-a");
        assert!(
            hits[0].bm25.is_none(),
            "no shared bigram — the lexical lane must not have seen this"
        );
        let (rank, cosine) = hits[0].vector.expect("the vector lane found it");
        assert_eq!(rank, 1);
        assert!(cosine > 0.9, "{cosine}");
        assert!(
            (hits[0].score - 1.0 / 61.0).abs() < 1e-6,
            "one lane at rank 1 fuses to 1/(60+1), got {}",
            hits[0].score
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn hybrid_search_reports_both_lanes_when_both_agree() {
        let dir = scratch_dir("hybrid-both");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "りんごは真っ赤に実った。".to_string());
        state
            .store_passages(&state.id_of("fruit"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("fruit"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        let hits = state
            .search_passages(
                &state.id_of("fruit"),
                "りんごは真っ赤",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert_eq!(hits[0].source, "doc-a");
        let (bm25_rank, bm25_score) = hits[0].bm25.expect("shared bigrams");
        let (vector_rank, _) = hits[0].vector.expect("same fruit, same axis");
        assert_eq!((bm25_rank, vector_rank), (1, 1));
        assert!(bm25_score > 0.0);
        assert!(
            (hits[0].score - 2.0 / 61.0).abs() < 1e-6,
            "two lanes at rank 1 fuse to 2/(60+1), got {}",
            hits[0].score
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_lane_that_scored_outdated_text_loses_its_evidence_not_the_hit() {
        // Vectors refresh on their own cadence and routinely lag the
        // text. After an edit, the in-place-updated BM25 lane must
        // keep answering while the vector lane's stale evidence is
        // dropped — never attached to text it did not score, and never
        // vetoing the fresh lexical match.
        let dir = scratch_dir("hybrid-stale-lane");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "りんごは真っ赤に実った。".to_string());
        state
            .store_passages(&state.id_of("fruit"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("fruit"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        // The text changes; the vector sidecar is NOT refreshed.
        let mut edited = BTreeMap::new();
        edited.insert(
            "doc-a".to_string(),
            "りんごは青森の名産である。".to_string(),
        );
        state
            .store_passages(&state.id_of("fruit"), plain(edited))
            .unwrap()
            .unwrap();

        let hits = state
            .search_passages(
                &state.id_of("fruit"),
                "りんご",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert_eq!(hits[0].source, "doc-a");
        assert!(hits[0].text.contains("青森"), "the CURRENT text is served");
        assert!(
            hits[0].bm25.is_some(),
            "the lexical lane scored the fresh text and survives"
        );
        assert!(
            hits[0].vector.is_none(),
            "the vector lane scored the OLD text; its evidence must drop"
        );
        let (bm25_rank, _) = hits[0].bm25.unwrap();
        assert!(
            (hits[0].score - 1.0 / (60.0 + bm25_rank as f32)).abs() < 1e-6,
            "the fused score counts surviving lanes only, got {}",
            hits[0].score
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn hybrid_search_degrades_to_bm25_when_the_query_embedding_fails() {
        struct FlakyEmbeddings {
            calls: std::sync::atomic::AtomicUsize,
            fail_on: usize,
        }
        impl EmbeddingProvider for FlakyEmbeddings {
            fn model(&self) -> &str {
                "flaky"
            }
            fn embed(
                &self,
                texts: &[&str],
                _purpose: EmbedPurpose,
                _deadline: Deadline,
            ) -> Result<Vec<Vec<f32>>, String> {
                let call = self.calls.fetch_add(1, Ordering::Relaxed);
                if call == self.fail_on {
                    return Err("provider hiccup".to_string());
                }
                Ok(texts.iter().map(|_| vec![1.0, 0.0]).collect())
            }
        }

        let dir = scratch_dir("hybrid-degrade");
        let state = boot_for_passage_embedding(
            &dir,
            Arc::new(FlakyEmbeddings {
                calls: std::sync::atomic::AtomicUsize::new(0),
                fail_on: 1, // the refresh succeeds; the QUERY embed fails
            }),
            20_000,
        );
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "りんごは真っ赤に実った。".to_string());
        state
            .store_passages(&state.id_of("fruit"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("fruit"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        let hits = state
            .search_passages(
                &state.id_of("fruit"),
                "りんご",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert_eq!(
            hits[0].source, "doc-a",
            "a broken decoration must not break the answer"
        );
        assert!(hits[0].vector.is_none());
        let (_, bm25_score) = hits[0].bm25.unwrap();
        assert_eq!(
            hits[0].score, bm25_score,
            "with no semantic lane the score stays the raw BM25 number"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn lexical_only_deployments_keep_raw_bm25_scores() {
        let dir = scratch_dir("hybrid-lexical-only");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "りんごは真っ赤に実った。".to_string());
        state
            .store_passages(&state.id_of("fruit"), plain(passages))
            .unwrap()
            .unwrap();

        let hits = state
            .search_passages(
                &state.id_of("fruit"),
                "りんご",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert!(hits[0].vector.is_none());
        let (rank, bm25_score) = hits[0].bm25.unwrap();
        assert_eq!(rank, 1);
        assert_eq!(hits[0].score, bm25_score);
        assert!(hits[0].score > 0.1, "raw BM25, not a tiny RRF quotient");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn search_passages_vector_lane_drops_candidates_below_the_default_semantic_floor() {
        // みかん×りんご sits at cosine 0.28 — under the 0.35 default
        // floor — and the query shares no bigram with the stored text,
        // so a fusion that ignored the floor would surface a
        // near-irrelevant paragraph on the vector lane alone.
        let dir = scratch_dir("passages-floor-default");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "りんごは真っ赤に実った。".to_string());
        state
            .store_passages(&state.id_of("fruit"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("fruit"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        let hits = state
            .search_passages(
                &state.id_of("fruit"),
                "みかん",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert!(
            hits.is_empty(),
            "cosine 0.28 sits under the default floor: {hits:?}"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn search_passages_vector_lane_honors_a_lowered_context_semantic_floor() {
        // Same 0.28 cosine as the default-floor test, but the context's
        // floor is lowered under it: the candidate must now clear the
        // vector lane and contribute its RRF term, same as
        // semantic_resolve honors the context setting over the server
        // default.
        let dir = scratch_dir("passages-floor-context");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "りんごは真っ赤に実った。".to_string());
        state
            .store_passages(&state.id_of("fruit"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("fruit"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        state
            .update_meta(&state.id_of("fruit"), None, None, None, Some(0.2))
            .unwrap()
            .unwrap();

        let hits = state
            .search_passages(
                &state.id_of("fruit"),
                "みかん",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].source, "doc-a");
        let (rank, cosine) = hits[0].vector.expect("cleared the lowered floor");
        assert_eq!(rank, 1);
        assert!((cosine - 0.28).abs() < 1e-6, "{cosine}");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn search_passages_request_floor_override_beats_the_context_and_server_floors() {
        // The same 0.28 cosine as the two floor tests above, pushed
        // through the third rung of the chain: a request override of
        // 0.2 admits it past the untouched 0.35 server default, and a
        // request override of 0.5 then drops it even though the
        // context's own floor was lowered under it — the caller's word
        // beats both, exactly as resolve's semantic_floor override.
        let dir = scratch_dir("passages-floor-override");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "りんごは真っ赤に実った。".to_string());
        state
            .store_passages(&state.id_of("fruit"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("fruit"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        let hits = state
            .search_passages(
                &state.id_of("fruit"),
                "みかん",
                3,
                Some(0.2),
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert_eq!(
            hits.len(),
            1,
            "an override under the cosine admits it past the server default: {hits:?}"
        );
        assert_eq!(hits[0].source, "doc-a");
        let (rank, cosine) = hits[0].vector.expect("cleared the request floor");
        assert_eq!(rank, 1);
        assert!((cosine - 0.28).abs() < 1e-6, "{cosine}");

        state
            .update_meta(&state.id_of("fruit"), None, None, None, Some(0.2))
            .unwrap()
            .unwrap();
        let hits = state
            .search_passages(
                &state.id_of("fruit"),
                "みかん",
                3,
                Some(0.5),
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert!(
            hits.is_empty(),
            "an override above the cosine drops it even under a context floor lowered below it: {hits:?}"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_vector_lane_that_floored_every_candidate_still_scores_by_rrf() {
        // The document's own text starts with "みかん" (cosine axis
        // [0.28, 0.96, 0]); the query starts with "りんご" ([1, 0, 0]),
        // giving a 0.28 cosine — under the 0.35 default floor, so the
        // ONLY vector candidate is dropped. But the query and the text
        // still share the literal substring "りんご", so the lexical
        // lane matches: the lane ran and found nothing servable, which
        // must still count as "ran" for the score scale (#601) — unlike
        // `search_passages_vector_lane_drops_candidates_below_the_
        // default_semantic_floor`, where BM25 has nothing to match
        // either and the whole case is degenerate.
        let dir = scratch_dir("passages-floored-rrf");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "doc-a".to_string(),
            "みかんとりんごを箱に詰めた。".to_string(),
        );
        state
            .store_passages(&state.id_of("fruit"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("fruit"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        let found = state
            .search_passages(
                &state.id_of("fruit"),
                "りんごは美味しい",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let PassageSearchLanes::Ran { vector } = &found.lanes else {
            panic!("expected Ran, got {:?}", found.lanes);
        };
        assert!(
            matches!(vector, VectorLaneStatus::Ran { .. }),
            "the sweep ran; the floor is a per-candidate filter, not a lane-off signal: {vector:?}"
        );

        let hits = found.hits;
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(
            hits[0].vector.is_none(),
            "the only candidate sits under the floor"
        );
        let (rank, bm25_score) = hits[0].bm25.expect("the lexical lane matched");
        assert_eq!(rank, 1);
        assert_ne!(
            hits[0].score, bm25_score,
            "fused iff the lane ran, not iff a candidate survived the floor (#601)"
        );
        assert!(
            hits[0].score < 0.02,
            "RRF scale (~1/61), not raw BM25: {}",
            hits[0].score
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn explain_reports_fused_when_the_lane_ran_with_nothing_above_the_floor() {
        // Same geometry as the search test above, mirrored on the
        // explain path (#601): `fused` must track whether the vector
        // lane ran, not whether `semantic_lane(usize::MAX)` — already
        // floor-filtered — came back non-empty.
        let dir = scratch_dir("explain-floored-rrf");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "doc-a".to_string(),
            "みかんとりんごを箱に詰めた。".to_string(),
        );
        state
            .store_passages(&state.id_of("fruit"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("fruit"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        let explanation = state
            .explain_passage_search(
                &state.id_of("fruit"),
                "りんごは美味しい",
                "doc-a",
                None,
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let PassageExplainLookup::Explained(explanation) = explanation else {
            panic!("expected an Explained verdict");
        };
        assert!(
            matches!(explanation.vector, VectorLaneReport::Ran { .. }),
            "the sweep ran: {:?}",
            explanation.vector
        );
        assert!(
            explanation.fused,
            "the lane ran, even though its one candidate sat under the floor"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn search_passages_reports_the_filter_at_a_zero_limit() {
        // #601: an early return must not silently drop the `filter`
        // report — a narrow filter and "nothing eligible" have to stay
        // distinguishable even when neither lane ever runs.
        let dir = scratch_dir("passages-filter-zero-limit");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "doc-a".to_string(),
            crate::passages::PassageSubmission {
                text: "杜氏の話。".to_string(),
                questions: Vec::new(),
                sections: Vec::new(),
                locators: Vec::new(),
                meta: crate::passages::SourceMeta {
                    stored_at: None,
                    date: None,
                    tags: vec!["酒".to_string()],
                },
            },
        );
        passages.insert(
            "doc-b".to_string(),
            crate::passages::PassageSubmission {
                text: "蔵開きの話。".to_string(),
                questions: Vec::new(),
                sections: Vec::new(),
                locators: Vec::new(),
                meta: crate::passages::SourceMeta::default(),
            },
        );
        state
            .store_passages(&state.id_of("sake"), passages)
            .unwrap()
            .unwrap();

        let filter = crate::passages::SourceFilter {
            tags: vec!["酒".to_string()],
            since: None,
            until: None,
        };
        let found = state
            .search_passages(
                &state.id_of("sake"),
                "杜氏",
                0,
                None,
                Some(&filter),
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        assert!(matches!(found.lanes, PassageSearchLanes::ZeroLimit));
        assert!(found.hits.is_empty());
        let report = found.filter.expect("a filter was requested");
        assert_eq!(report.eligible, 1, "only doc-a carries the tag");
        assert_eq!(report.total, 2);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn search_passages_reports_the_filter_when_the_query_has_no_terms() {
        // Same short-circuit, the other reason (#601).
        let dir = scratch_dir("passages-filter-no-terms");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "doc-a".to_string(),
            crate::passages::PassageSubmission {
                text: "杜氏の話。".to_string(),
                questions: Vec::new(),
                sections: Vec::new(),
                locators: Vec::new(),
                meta: crate::passages::SourceMeta {
                    stored_at: None,
                    date: None,
                    tags: vec!["酒".to_string()],
                },
            },
        );
        passages.insert(
            "doc-b".to_string(),
            crate::passages::PassageSubmission {
                text: "蔵開きの話。".to_string(),
                questions: Vec::new(),
                sections: Vec::new(),
                locators: Vec::new(),
                meta: crate::passages::SourceMeta::default(),
            },
        );
        state
            .store_passages(&state.id_of("sake"), passages)
            .unwrap()
            .unwrap();

        let filter = crate::passages::SourceFilter {
            tags: vec!["酒".to_string()],
            since: None,
            until: None,
        };
        // An empty query yields no searchable terms at all — distinct
        // from a query that has terms but shares none with the corpus.
        let found = state
            .search_passages(
                &state.id_of("sake"),
                "",
                3,
                None,
                Some(&filter),
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        assert!(matches!(found.lanes, PassageSearchLanes::NoQueryTerms));
        assert!(found.hits.is_empty());
        let report = found.filter.expect("a filter was requested");
        assert_eq!(report.eligible, 1, "only doc-a carries the tag");
        assert_eq!(report.total, 2);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn explain_passage_search_reports_the_request_floor_override_it_ran_under() {
        // The explanation accounts for the call actually made: under
        // the override the vector report carries the overridden floor,
        // and the 0.28 cosine the default floor would have filtered is
        // scored and shown.
        let dir = scratch_dir("passages-explain-floor-override");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "りんごは真っ赤に実った。".to_string());
        state
            .store_passages(&state.id_of("fruit"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("fruit"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        let explanation = state
            .explain_passage_search(
                &state.id_of("fruit"),
                "みかん",
                "doc-a",
                None,
                3,
                Some(0.2),
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let PassageExplainLookup::Explained(explanation) = explanation else {
            panic!("expected an Explained verdict");
        };
        let VectorLaneReport::Ran { floor, cosine } = explanation.vector else {
            panic!("expected the vector lane to have run");
        };
        assert!((floor - 0.2).abs() < 1e-6, "{floor}");
        let cosine = cosine.expect("the target's cosine is scored, not filtered");
        assert!((cosine - 0.28).abs() < 1e-6, "{cosine}");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn explain_names_a_width_mismatch_instead_of_smuggling_it_into_top_matches() {
        // A provider whose QUERY-purpose embedding width differs from
        // its INDEX-purpose one (#133: a dimensions setting changed
        // behind a stable model name). The regression case for the
        // `ann_source` binding (#601 item 2): forcing it to hold the
        // mismatched pair regardless would smuggle a wrong-width query
        // into `top_matches` instead of skipping the lane — `fused`
        // stays false and the target's rank comes from BM25 alone.
        struct WidthShiftingEmbeddings;
        impl EmbeddingProvider for WidthShiftingEmbeddings {
            fn model(&self) -> &str {
                "shifty"
            }
            fn embed(
                &self,
                texts: &[&str],
                purpose: EmbedPurpose,
                _deadline: Deadline,
            ) -> Result<Vec<Vec<f32>>, String> {
                let dim = match purpose {
                    EmbedPurpose::Index => 3,
                    EmbedPurpose::Query => 2,
                };
                Ok(texts.iter().map(|_| vec![1.0; dim]).collect())
            }
        }

        let dir = scratch_dir("explain-width-mismatch");
        let state = boot_for_passage_embedding(&dir, Arc::new(WidthShiftingEmbeddings), 20_000);
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "りんごは真っ赤に実った。".to_string());
        state
            .store_passages(&state.id_of("fruit"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("fruit"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        let explanation = state
            .explain_passage_search(
                &state.id_of("fruit"),
                "りんご",
                "doc-a",
                None,
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let PassageExplainLookup::Explained(explanation) = explanation else {
            panic!("expected an Explained verdict");
        };
        assert!(
            matches!(
                explanation.vector,
                VectorLaneReport::WidthChanged {
                    stored: 3,
                    current: 2
                }
            ),
            "{:?}",
            explanation.vector
        );
        assert!(
            !explanation.fused,
            "a width mismatch never runs the lane; the ranking must stay raw BM25"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn explain_calls_back_into_top_matches_for_a_pool_the_search_would_approximate() {
        // Below `PASSAGE_ANN_THRESHOLD` (or at `limit >= len()`), the
        // exact sweep and a prefix of `vector_rows` are byte-for-byte
        // identical, so nothing OBSERVABLE distinguishes explain's two
        // `semantic_lane` code paths — the only reliable signal that
        // the real `top_matches` ran (and not the cheaper prefix) is
        // whether it built the ANN index (#601 item 2). Only the
        // `served_hits`/`limit_to_reach` pools go through this path;
        // `full` always covers the whole store and stays exact.
        struct AxisEmbeddings;
        impl EmbeddingProvider for AxisEmbeddings {
            fn model(&self) -> &str {
                "axis"
            }
            fn embed(
                &self,
                texts: &[&str],
                _purpose: EmbedPurpose,
                _deadline: Deadline,
            ) -> Result<Vec<Vec<f32>>, String> {
                // Keyed independently of the query TEXT (unlike
                // `MockEmbeddings::fruity`'s `starts_with`, which would
                // make the query and the target share a literal prefix
                // — and therefore a BM25 bigram, contaminating the
                // "only the vector lane can serve this" setup below):
                // only the target paragraph's own marker prefix and
                // the literal query string align; everything else,
                // decoys included, is orthogonal.
                Ok(texts
                    .iter()
                    .map(|&text| {
                        if text == "あいうえお" || text.starts_with("targetmarker") {
                            vec![1.0, 0.0]
                        } else {
                            vec![0.0, 1.0]
                        }
                    })
                    .collect())
            }
        }

        let dir = scratch_dir("explain-ann-path");
        let state = boot_for_passage_embedding(&dir, Arc::new(AxisEmbeddings), usize::MAX);
        state
            .create("big", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();

        // The query shares no bigram with either paragraph kind (same
        // vector-only-hit shape `hybrid_search_surfaces_a_vector_only_
        // hit_that_shares_no_letters` uses): only the vector lane, and
        // therefore only this code path, can serve the target.
        let mut passages = BTreeMap::new();
        passages.insert(
            "target-doc".to_string(),
            "targetmarkerかきくけこ。".to_string(),
        );
        for i in 0..crate::embedding::PASSAGE_ANN_THRESHOLD {
            passages.insert(format!("decoy-{i}"), "さしすせそ。".to_string());
        }
        state
            .store_passages(&state.id_of("big"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("big"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        let vectors = state
            .entry_passage_vectors(&state.lookup_named("big").unwrap(), "big")
            .unwrap();
        assert!(
            !vectors.ann_built(),
            "lazy: nothing has searched this store yet"
        );

        // `lane_pool(1) = 50`, well under the corpus size — the served
        // pool this call replays is a case `PassageVectorStore::
        // approximates` says yes to.
        let explanation = state
            .explain_passage_search(
                &state.id_of("big"),
                "あいうえお",
                "target-doc",
                None,
                1,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let PassageExplainLookup::Explained(explanation) = explanation else {
            panic!("expected an Explained verdict");
        };

        assert!(
            vectors.ann_built(),
            "the served pool should have called back into the real top_matches, \
             not just taken a prefix of the unbounded sweep"
        );
        assert!(
            explanation.bm25_lane.is_none(),
            "no shared bigram — only the vector lane can have served this"
        );
        assert!(
            explanation.served,
            "the aligned target must clear the ANN-narrowed pool and the floor: {explanation:?}"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn eviction_persists_a_dirty_index_for_the_next_residency() {
        let dir = scratch_dir("bm25-evict-save");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "第1章".to_string(),
            "麹室の湿度は五十パーセント。".to_string(),
        );
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .search_passages(
                &state.id_of("sake"),
                "麹室の湿度",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();

        let entry = state.lookup_named("sake").unwrap();
        assert!(state.evict_entry("sake", &entry));
        assert!(
            bm25_path(&dir, &entry.id).exists(),
            "a dirty index rides out with the eviction"
        );
        // The next residency loads it clean instead of re-tokenizing.
        state
            .search_passages(
                &state.id_of("sake"),
                "麹室の湿度",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let entry = state.lookup_named("sake").unwrap();
        assert!(!entry.bm25_dirty.load(Ordering::Relaxed));

        let _ = fs::remove_dir_all(dir);
    }

    /// With no paragraph named, the explained paragraph is the
    /// TARGET source's own best-ranked hit — never another source's.
    /// And an overlapping target reports no 表記ゆれ term table: the
    /// lexical evidence already explains the hit.
    #[test]
    fn explain_picks_the_targets_own_ranked_paragraph() {
        let dir = scratch_dir("explain-own-hit");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "杜氏は高瀬である。".to_string());
        passages.insert(
            "doc-b".to_string(),
            "仕込み水は伏流水。\n\n杜氏の交代が続いた。".to_string(),
        );
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();

        let explanation = state
            .explain_passage_search(
                &state.id_of("sake"),
                "杜氏",
                "doc-b",
                None,
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let PassageExplainLookup::Explained(explanation) = explanation else {
            panic!("expected an Explained verdict");
        };
        assert_eq!(
            explanation.paragraph, 1,
            "doc-b's own ranked paragraph, not doc-a's"
        );
        assert!(
            explanation.lexical.is_some(),
            "the overlap is lexical evidence"
        );
        assert!(
            explanation.paragraph_terms.is_none(),
            "an overlapping target needs no 表記ゆれ table"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// A target sharing NOTHING with the query falls back to its
    /// first paragraph — the tie at zero is broken by "first", never
    /// "last" — and the 表記ゆれ table carries the CHOSEN paragraph's
    /// own question spellings, not a sibling's. (Nonzero shares cannot
    /// reach this fallback at all: BM25's smoothed idf keeps every
    /// tf>0 paragraph in the unbounded ranking.)
    #[test]
    fn explain_fallback_takes_the_first_paragraph_at_a_zero_share_tie() {
        let dir = scratch_dir("explain-fallback-zero");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut submissions = BTreeMap::new();
        submissions.insert(
            "doc-a".to_string(),
            crate::passages::PassageSubmission {
                text: "杜氏は高瀬である。".to_string(),
                questions: Vec::new(),
                sections: Vec::new(),
                locators: Vec::new(),
                meta: crate::passages::SourceMeta::default(),
            },
        );
        submissions.insert(
            "doc-c".to_string(),
            crate::passages::PassageSubmission {
                text: "無関係な文。\n\n別の無関係。".to_string(),
                questions: vec![
                    (0, "選択質問マーカー".to_string()),
                    (1, "無関係の質問マーカー".to_string()),
                ],
                sections: Vec::new(),
                locators: Vec::new(),
                meta: crate::passages::SourceMeta::default(),
            },
        );
        state
            .store_passages(&state.id_of("sake"), submissions)
            .unwrap()
            .unwrap();

        let explanation = state
            .explain_passage_search(
                &state.id_of("sake"),
                "杜氏",
                "doc-c",
                None,
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let PassageExplainLookup::Explained(explanation) = explanation else {
            panic!("expected an Explained verdict");
        };
        assert_eq!(
            explanation.paragraph, 0,
            "a zero-share tie is broken by FIRST paragraph"
        );
        let terms = explanation
            .paragraph_terms
            .as_ref()
            .expect("no overlap — the 表記ゆれ table renders");
        // Spellings arrive as normalized 2-grams: 選択 rides only on
        // the chosen paragraph's question, の質 only on the sibling's
        // (its text neighbors are 係な, never 係の).
        assert!(
            terms.iter().any(|term| term == "選択"),
            "the chosen paragraph's question spellings ride along: {terms:?}"
        );
        assert!(
            !terms.iter().any(|term| term == "の質"),
            "a sibling paragraph's question must not: {terms:?}"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// The vector verdict's cosine is the TARGET row's own score —
    /// matched on source AND paragraph AND content hash — and an
    /// edited (stale) row reports "not yet re-embedded", never the
    /// stale score.
    #[test]
    fn explain_cosine_is_the_targets_own_row_and_stale_rows_report_none() {
        let dir = scratch_dir("explain-cosine-row");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-x".to_string(), "りんごは真っ赤に実った。".to_string());
        passages.insert("doc-y".to_string(), "アップルパイの記録。".to_string());
        state
            .store_passages(&state.id_of("fruit"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("fruit"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        let explain = |state: &AppState, source: &str| {
            let explanation = state
                .explain_passage_search(
                    &state.id_of("fruit"),
                    "みかん",
                    source,
                    None,
                    3,
                    Some(0.1),
                    None,
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
            let PassageExplainLookup::Explained(explanation) = explanation else {
                panic!("expected an Explained verdict");
            };
            let VectorLaneReport::Ran { cosine, .. } = explanation.vector else {
                panic!("expected the vector lane to have run");
            };
            cosine
        };

        // doc-y (アップル, 0.5376) outranks doc-x (りんご, 0.28) at the
        // same paragraph index: the explained cosine must still be the
        // target's own row.
        let cosine = explain(&state, "doc-x").expect("doc-x's row is live");
        assert!((cosine - 0.28).abs() < 1e-6, "{cosine}");

        // An edit makes doc-x's row stale (hash mismatch): the verdict
        // is "not yet re-embedded", not the stale row's score.
        let mut edited = BTreeMap::new();
        edited.insert("doc-x".to_string(), "青りんごに切り替えた。".to_string());
        state
            .store_passages(&state.id_of("fruit"), plain(edited))
            .unwrap()
            .unwrap();
        assert!(
            explain(&state, "doc-x").is_none(),
            "a stale row must read as not-yet-re-embedded"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// `limit_to_reach` starts its verification at rank + 1 exactly:
    /// a start one low doubles PAST the true answer and reports a
    /// limit larger than the one that actually serves the target.
    #[test]
    fn explain_limit_to_reach_is_the_exact_serving_limit() {
        let dir = scratch_dir("explain-limit-exact");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // Five sources with strictly descending 杜氏 frequency: the
        // target sits at rank 2 (third place) of a five-deep ranking.
        let mut passages = BTreeMap::new();
        passages.insert(
            "doc-1".to_string(),
            "杜氏、杜氏、杜氏、杜氏、杜氏の五連。".to_string(),
        );
        passages.insert("doc-2".to_string(), "杜氏と杜氏と杜氏と杜氏。".to_string());
        passages.insert("doc-3".to_string(), "杜氏の杜氏による杜氏。".to_string());
        passages.insert("doc-4".to_string(), "杜氏と杜氏の記録。".to_string());
        passages.insert("doc-5".to_string(), "杜氏の単独記録。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();

        let explanation = state
            .explain_passage_search(
                &state.id_of("sake"),
                "杜氏",
                "doc-3",
                None,
                1,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        let PassageExplainLookup::Explained(explanation) = explanation else {
            panic!("expected an Explained verdict");
        };
        assert_eq!(
            explanation.limit_to_reach,
            LimitToReach::At(3),
            "rank 2 serves at limit 3, and the probe must start there"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn limit_to_reach_probe_stops_at_an_expired_deadline_instead_of_ignoring_it() {
        // Same corpus and target as `..._is_the_exact_serving_limit`
        // above, where an unbounded deadline lets the probe reach
        // `At(3)`. `probe_budget` bounds ITERATIONS, not wall-clock —
        // without its own deadline check the loop would keep re-
        // ranking regardless of how long the caller intended to wait
        // (CodeRabbit, PR #609). The first call warms the BM25 index
        // (and the query embedding cache, when the vector lane is on)
        // under an unbounded deadline so the SECOND, expired-deadline
        // call fails inside the probe itself, not earlier at index
        // build or embedding.
        let dir = scratch_dir("explain-limit-deadline");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "doc-1".to_string(),
            "杜氏、杜氏、杜氏、杜氏、杜氏の五連。".to_string(),
        );
        passages.insert("doc-2".to_string(), "杜氏と杜氏と杜氏と杜氏。".to_string());
        passages.insert("doc-3".to_string(), "杜氏の杜氏による杜氏。".to_string());
        passages.insert("doc-4".to_string(), "杜氏と杜氏の記録。".to_string());
        passages.insert("doc-5".to_string(), "杜氏の単独記録。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .explain_passage_search(
                &state.id_of("sake"),
                "杜氏",
                "doc-3",
                None,
                1,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();

        let expired = Deadline::after(std::time::Duration::ZERO);
        std::thread::sleep(std::time::Duration::from_millis(1));
        assert!(expired.expired());

        let explanation = state
            .explain_passage_search(
                &state.id_of("sake"),
                "杜氏",
                "doc-3",
                None,
                1,
                None,
                None,
                expired,
            )
            .unwrap()
            .unwrap();
        let PassageExplainLookup::Explained(explanation) = explanation else {
            panic!("expected an Explained verdict");
        };
        assert_eq!(
            explanation.rank,
            Some(3),
            "the target still ranks — an expired deadline degrades the \
             probe, not the rest of the explanation"
        );
        assert_eq!(
            explanation.limit_to_reach,
            LimitToReach::Unreachable,
            "an expired deadline must stop the probe before it ever tries \
             candidate 3, which an unbounded deadline reaches: {explanation:?}"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn limit_to_reach_probe_budget_covers_the_raw_ceiling() {
        // The old fixed budget of 8 could exhaust before the doubling
        // schedule ever reached a large `raw_ceiling`, misreporting a
        // genuinely reachable limit as if nothing served it (#601 item
        // 4). Replays the exact growth step the real probe uses
        // (`advance_probe_candidate`) against `probe_budget`'s derived
        // ceiling, from every start the real probe could hand it, for
        // ceilings well past what budget 8 would have covered.
        for raw_ceiling in [1usize, 2, 3, 7, 8, 9, 64, 1000, 10_000, 1_000_000] {
            for start in [1usize, raw_ceiling / 2 + 1, raw_ceiling] {
                let mut candidate = start.clamp(1, raw_ceiling);
                let mut widened = false;
                let mut reached = candidate >= raw_ceiling;
                for _ in 0..probe_budget(raw_ceiling) {
                    if reached {
                        break;
                    }
                    candidate = advance_probe_candidate(candidate, 1, 0, raw_ceiling, &mut widened);
                    reached = candidate >= raw_ceiling;
                }
                assert!(
                    reached,
                    "budget {} never reaches raw_ceiling {raw_ceiling} from start {start} \
                     (stalled at {candidate})",
                    probe_budget(raw_ceiling)
                );
            }
        }
    }

    #[test]
    fn lane_pool_floor_is_lane_pools_exact_inverse() {
        // At or under lane_pool's own `.max(50)` floor, limit=1 always
        // suffices — this is the branch a hand-written `div_ceil(4)`
        // (this function's predecessor, issue #605) got wrong.
        assert_eq!(lane_pool_floor(1), 1);
        assert_eq!(lane_pool_floor(50), 1);
        // Past the floor, it's the ceiling division.
        assert_eq!(lane_pool_floor(51), 13);
        assert_eq!(lane_pool_floor(200), 50);
        // The defining property, for a spread of inputs: `lane_pool`
        // of the floor must cover the lane it was computed for.
        for lane in [1, 2, 49, 50, 51, 52, 100, 1000, 100_000] {
            assert!(
                lane_pool(lane_pool_floor(lane)) >= lane,
                "lane_pool_floor({lane}) must be large enough for lane_pool to reach it back"
            );
        }
    }

    #[test]
    fn advance_probe_candidate_widen_step_targets_candidate_plus_one_or_lane_need() {
        // `candidate >= full_len` is the ONE-TIME widen trigger; its
        // target is `candidate + 1`, unless `lane_need` asks for more.
        // The looser `..._covers_the_raw_ceiling` sweep above does not
        // pin this exact arithmetic: an off-by-one here just costs one
        // extra doubling, absorbed by that test's budget margin (#601
        // item 4).
        let mut widened = false;
        assert_eq!(
            advance_probe_candidate(10, 5, 10, 100, &mut widened),
            11,
            "lane_need (5) is smaller than candidate + 1 (11): candidate + 1 wins"
        );
        assert!(widened, "the widen step fired");

        let mut widened = false;
        assert_eq!(
            advance_probe_candidate(10, 50, 10, 100, &mut widened),
            50,
            "lane_need (50) is larger than candidate + 1 (11): lane_need wins"
        );
        assert!(widened);
    }

    #[test]
    fn advance_probe_candidate_never_widens_twice() {
        let mut widened = true;
        assert_eq!(
            advance_probe_candidate(10, 999, 10, 100, &mut widened),
            20,
            "already widened: doubles from candidate regardless of lane_need"
        );
    }

    #[test]
    fn probe_budget_is_ilog2_of_the_ceiling_plus_three() {
        // ilog2(1) = 0 makes `+` vs `*` maximally distinguishable
        // (3 vs 0) right away; the rest pin the scaling (#601 item 4).
        assert_eq!(probe_budget(1), 3);
        assert_eq!(probe_budget(2), 4);
        assert_eq!(probe_budget(8), 6);
        assert_eq!(probe_budget(1024), 13);
    }

    /// A source retracted while its digest still sits in the BM25
    /// sidecar is repair work the reload must count and perform — the
    /// leftover digests are drift exactly like edited ones.
    #[test]
    fn a_reloaded_bm25_sidecar_drops_a_retracted_sources_rows() {
        let dir = scratch_dir("bm25-retract-drift");
        let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "杜氏は高瀬である。".to_string());
        passages.insert("doc-b".to_string(), "仕込み水は伏流水。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .search_passages(
                &state.id_of("sake"),
                "杜氏",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        // Persist the two-source sidecar, then retract one source and
        // drop the in-memory index so the next search must reload.
        let entry = state.lookup_named("sake").unwrap();
        assert!(state.evict_entry("sake", &entry));
        state.retract_source(&state.id_of("sake"), "doc-b").unwrap();
        let entry = state.lookup_named("sake").unwrap();
        assert!(
            entry.bm25.read().is_none(),
            "the eviction dropped the index"
        );

        let hits = state
            .search_passages(
                &state.id_of("sake"),
                "伏流水",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
            .hits;
        assert!(
            hits.is_empty(),
            "the retracted source's rows must not survive the sidecar reload: {hits:?}"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn explain_selection_skips_hits_from_a_newer_record_generation() {
        // A concurrent re-store swapped in a longer generation between
        // explain's `store.get` and fusion's per-candidate re-read: its
        // hit names paragraph 2, which the held one-paragraph record
        // lacks. Taking it would panic in `record.paragraph(..)`.
        let held = crate::passages::PassageRecord::for_tests("one");
        let newer = crate::passages::PassageRecord::for_tests("one\n\ntwo\n\nthree");
        let hit = |index: u32, record: &Arc<crate::passages::PassageRecord>| RankedPassage {
            source: "a.md".to_string(),
            index,
            score: 1.0,
            bm25: None,
            vector: None,
            record: Arc::clone(record),
        };

        let stale_first = vec![hit(2, &newer), hit(0, &held)];
        assert_eq!(ranked_paragraph_of(&stale_first, "a.md", &held), Some(0));

        let only_stale = vec![hit(2, &newer)];
        assert_eq!(ranked_paragraph_of(&only_stale, "a.md", &held), None);

        // No race: the same generation's best hit is taken as before.
        let same = vec![hit(0, &held)];
        assert_eq!(ranked_paragraph_of(&same, "b.md", &held), None);
        assert_eq!(ranked_paragraph_of(&same, "a.md", &held), Some(0));
    }

    #[test]
    fn explain_target_match_skips_a_newer_generations_hit_at_the_same_index() {
        let held = crate::passages::PassageRecord::for_tests("one");
        let newer = crate::passages::PassageRecord::for_tests("uno");
        let hit = |index: u32, record: &Arc<crate::passages::PassageRecord>| RankedPassage {
            source: "a.md".to_string(),
            index,
            score: 1.0,
            bm25: None,
            vector: None,
            record: Arc::clone(record),
        };
        let ranking = [hit(0, &newer), hit(0, &held)];
        assert_eq!(
            ranking
                .iter()
                .position(|h| is_hit_of_record(h, "a.md", 0, &held)),
            Some(1),
            "the newer generation's same-index hit must not be the target"
        );
        assert!(!is_hit_of_record(&hit(0, &held), "b.md", 0, &held));
        assert!(!is_hit_of_record(&hit(1, &held), "a.md", 0, &held));
    }

    #[test]
    fn passage_searches_keep_resident_passages_within_the_cache_budget() {
        use crate::registry::test_support::assert_a_later_cache_use_evicts_the_context_used_before as assert_budgeted;

        assert_budgeted("budget-search", |state, id| {
            let found = state
                .search_passages(id, "仕込み水", 3, None, None, Deadline::unbounded())
                .unwrap()
                .unwrap();
            assert!(!found.hits.is_empty());
        });
        assert_budgeted("budget-explain", |state, id| {
            state
                .explain_passage_search(
                    id,
                    "仕込み水",
                    "doc",
                    None,
                    3,
                    None,
                    None,
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
        });
        assert_budgeted("budget-zero-limit", |state, id| {
            state
                .search_passages(
                    id,
                    "仕込み水",
                    0,
                    None,
                    Some(&crate::passages::SourceFilter {
                        tags: Vec::new(),
                        since: None,
                        until: None,
                    }),
                    Deadline::unbounded(),
                )
                .unwrap()
                .unwrap();
        });
    }

    fn three_searchable_contexts_with_room_for_two(tag: &str) -> (std::path::PathBuf, AppState) {
        let dir = scratch_dir(tag);
        let one_context = {
            let state = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
            for name in ["a", "b", "c"] {
                state
                    .create(name, ContextMeta::default())
                    .map_err(|_| "create")
                    .unwrap();
                state
                    .store_passages(
                        &state.id_of(name),
                        plain(BTreeMap::from([(
                            "doc".to_string(),
                            "蔵開きの祭りでは新酒がふるまわれる。\n\n".repeat(400),
                        )])),
                    )
                    .unwrap()
                    .unwrap();
            }
            state.flush_dirty();
            search_for_the_festival(&state, "a");
            state.lookup_named("a").unwrap().cache_footprint()
        };
        let state = AppState::boot(dir.clone(), one_context * 5 / 2, None).unwrap();
        (dir, state)
    }

    fn search_for_the_festival(state: &AppState, name: &str) {
        let found = state
            .search_passages(
                &state.id_of(name),
                "蔵開きの祭り",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(found.hits[0].source, "doc", "{name}");
    }

    #[test]
    fn a_search_marks_its_context_as_recently_used_for_eviction() {
        let (dir, state) = three_searchable_contexts_with_room_for_two("search-lru");
        let [a, b, c] = ["a", "b", "c"].map(|name| state.lookup_named(name).unwrap());

        search_for_the_festival(&state, "a");
        search_for_the_festival(&state, "b");
        search_for_the_festival(&state, "a");
        assert!(a.last_touch.load(Ordering::Relaxed) > b.last_touch.load(Ordering::Relaxed));
        search_for_the_festival(&state, "c");

        assert_eq!(b.cache_footprint(), 0, "the least recently searched goes");
        assert!(a.cache_footprint() > 0, "searched after b, so it stays");
        assert!(c.cache_footprint() > 0);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn concurrent_searches_and_stores_under_a_tight_budget_all_answer_and_lose_nothing() {
        let (dir, state) = three_searchable_contexts_with_room_for_two("search-budget-race");
        const ROUNDS: usize = 40;

        std::thread::scope(|scope| {
            for name in ["a", "b", "c"] {
                let state = &state;
                scope.spawn(move || {
                    for round in 0..ROUNDS {
                        search_for_the_festival(state, name);
                        state
                            .store_passages(
                                &state.id_of(name),
                                plain(BTreeMap::from([(
                                    format!("note-{round}"),
                                    format!("{name} の {round} 回目の追記。"),
                                )])),
                            )
                            .unwrap()
                            .unwrap();
                    }
                });
            }
        });

        for _ in 0..crate::registry::BUDGET_SWEEP_PERIOD {
            search_for_the_festival(&state, "a");
        }
        let resident: usize = ["a", "b", "c"]
            .map(|name| state.lookup_named(name).unwrap().cache_footprint())
            .iter()
            .sum();
        assert!(
            resident <= state.0.cache_bytes,
            "{resident} bytes resident under a budget of {}",
            state.0.cache_bytes
        );
        drop(state);

        let reopened = AppState::boot(dir.clone(), usize::MAX, None).unwrap();
        for name in ["a", "b", "c"] {
            let wanted: Vec<String> = (0..ROUNDS).map(|round| format!("note-{round}")).collect();
            let (found, missing, _) = reopened
                .lookup_passages(&reopened.id_of(name), &wanted)
                .unwrap()
                .unwrap();
            assert_eq!(missing, Vec::<String>::new(), "{name}");
            assert_eq!(found.len(), ROUNDS, "{name}");
        }

        let _ = fs::remove_dir_all(dir);
    }
}
