#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use parking_lot::Mutex;
    use taguru::deadline::Deadline;

    use crate::embedding::{EmbedPurpose, EmbeddingProvider, PassageVectorStore};
    use crate::registry::test_support::{
        MockEmbeddings, SlowEmbeddings, SwitchableEmbeddings, boot_for_passage_embedding, plain,
        scratch_dir, stem_on_disk,
    };
    use crate::registry::{
        AppState, BootOptions, ContextMeta, LOAD_FAILURE_RETRY, PassageSearchLanes,
        VectorLaneStatus, pvectors_path,
    };

    #[test]
    fn refresh_passage_embeddings_embeds_every_paragraph_once_then_nothing() {
        let dir = scratch_dir("pvec-first");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "doc-a".to_string(),
            "最初の段落。\n\n二番目の段落。".to_string(),
        );
        passages.insert("doc-b".to_string(), "三番目の段落。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();
        assert_eq!(
            state.passage_embed_dirty_contexts(),
            vec![(state.id_of("sake"), "sake".to_string())],
            "a store marks the context for the auto ticker"
        );

        let outcome = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(
            (outcome.embedded, outcome.total, outcome.skipped_over_limit),
            (3, 3, 0)
        );
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "three paragraphs fit one provider batch"
        );
        assert!(
            state.passage_embed_dirty_contexts().is_empty(),
            "the refresh claims the dirty flag"
        );

        // Unchanged corpus: nothing re-embeds. The one provider call is
        // the width probe that guards against a silent backend swap (a
        // changed vector width behind an unchanged model name), the same
        // one-embedding-per-no-op cost the gloss refresh pays.
        let again = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!((again.embedded, again.total), (0, 3));
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        let _ = fs::remove_dir_all(dir);
    }

    /// Issue #677 item 2, passage side: the auto-embed ticker's variant
    /// skips its width probe when a recent embed (this pass or any
    /// other `context`'s) already confirmed the width — unlike an
    /// explicit `refresh_passage_embeddings` call, which always probes
    /// (see the test just above, and that function's own doc).
    #[test]
    fn a_no_op_auto_passage_refresh_right_after_a_real_one_makes_no_provider_call_at_all() {
        let dir = scratch_dir("pvec-no-double-charge");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "最初の段落。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();

        let outcome = state
            .auto_refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(outcome.embedded, 1);
        let after_real = calls.load(Ordering::Relaxed);

        let again = state
            .auto_refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(again.embedded, 0);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            after_real,
            "the no-op ticker refresh's own width probe must be skipped \
             entirely: the pass just above already confirmed this width"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn refresh_passage_embeddings_re_embeds_only_the_changed_paragraph() {
        let dir = scratch_dir("pvec-diff");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "doc-a".to_string(),
            "変わらない段落。\n\n古い版の段落。".to_string(),
        );
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        let mut updated = BTreeMap::new();
        updated.insert(
            "doc-a".to_string(),
            "変わらない段落。\n\n新しい版の段落。".to_string(),
        );
        state
            .store_passages(&state.id_of("sake"), plain(updated))
            .unwrap()
            .unwrap();
        let outcome = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome.embedded, 1,
            "the unchanged paragraph rides its hash, only the edit re-embeds"
        );
        assert_eq!(outcome.total, 2);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn refresh_passage_embeddings_prunes_vectors_for_a_retracted_source() {
        let dir = scratch_dir("pvec-prune");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "残る段落。".to_string());
        passages.insert("doc-b".to_string(), "消える段落。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        state.retract_source(&state.id_of("sake"), "doc-b").unwrap();
        let outcome = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(
            (outcome.embedded, outcome.total),
            (0, 1),
            "the retracted source's row is gone without any re-embedding"
        );
        let sidecar =
            PassageVectorStore::load(&pvectors_path(&dir, &state.stem_of("sake").unwrap()));
        assert_eq!(sidecar.len(), 1, "the prune reached the disk too");

        let _ = fs::remove_dir_all(dir);
    }

    /// A provider that changes output width behind a stable model name (a
    /// backend swap behind the same proxy) must stale the whole carried
    /// passage table, exactly as the gloss refresh does: paragraph hashes
    /// are unchanged, so without a width check old-width rows would pin
    /// the store's dimension and `PassageVectorStore::push` would drop
    /// every new-width row this pass embeds — silently, at a warn.
    #[test]
    fn a_passage_width_change_under_the_same_model_name_re_embeds_everything() {
        struct WidthEmbeddings(Arc<std::sync::atomic::AtomicUsize>, Arc<AtomicUsize>);
        impl EmbeddingProvider for WidthEmbeddings {
            fn model(&self) -> &str {
                "stable-name"
            }
            fn embed(
                &self,
                texts: &[&str],
                _purpose: EmbedPurpose,
                _deadline: Deadline,
            ) -> Result<Vec<Vec<f32>>, String> {
                let width = self.0.load(Ordering::Relaxed);
                self.1.fetch_add(texts.len(), Ordering::Relaxed);
                Ok(texts
                    .iter()
                    .map(|_| {
                        let mut vector = vec![0.0; width];
                        vector[0] = 1.0;
                        vector
                    })
                    .collect())
            }
        }

        let dir = scratch_dir("pvec-width");
        let width = Arc::new(std::sync::atomic::AtomicUsize::new(2));
        let texts_requested = Arc::new(AtomicUsize::new(0));
        let state = boot_for_passage_embedding(
            &dir,
            Arc::new(WidthEmbeddings(
                Arc::clone(&width),
                Arc::clone(&texts_requested),
            )),
            20_000,
        );
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "最初の段落。".to_string());
        passages.insert("doc-b".to_string(), "二番目の段落。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();
        let first = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!((first.embedded, first.total), (2, 2));
        let sidecar =
            PassageVectorStore::load(&pvectors_path(&dir, &state.stem_of("sake").unwrap()));
        assert!(
            sidecar.iter().all(|(_, row)| row.len() == 2),
            "the first pass stored 2-dim rows"
        );

        // Probe path: same passages (every hash carried, nothing else
        // reveals the width) but wider vectors. One probe embedding must
        // catch the change and re-embed every row, or the store keeps its
        // stale 2-dim rows against a provider now speaking 3.
        width.store(3, Ordering::Relaxed);
        let widened = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(
            (widened.embedded, widened.total),
            (2, 2),
            "an unchanged corpus still re-embeds every row on a width change"
        );
        let sidecar =
            PassageVectorStore::load(&pvectors_path(&dir, &state.stem_of("sake").unwrap()));
        assert_eq!(sidecar.len(), 2);
        assert!(
            sidecar.iter().all(|(_, row)| row.len() == 3),
            "every stored row is the new width — none dropped, none left at the old one"
        );

        // Embedded-rows path: a width change that rides alongside an edit
        // is caught from the freshly embedded rows directly, no probe. The
        // one unchanged paragraph must not survive at the old width.
        width.store(4, Ordering::Relaxed);
        let mut edited = BTreeMap::new();
        edited.insert("doc-a".to_string(), "改訂された段落。".to_string());
        edited.insert("doc-b".to_string(), "二番目の段落。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(edited))
            .unwrap()
            .unwrap();
        let before_mixed = texts_requested.load(Ordering::Relaxed);
        let mixed = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(
            (mixed.embedded, mixed.total),
            (2, 2),
            "the edit's new width stales the carried row too"
        );
        assert_eq!(
            texts_requested.load(Ordering::Relaxed) - before_mixed,
            2,
            "doc-a lands once, during the pass that first notices the width \
             change — the redo it triggers must reuse that row, not \
             re-purchase it alongside doc-b"
        );
        let sidecar =
            PassageVectorStore::load(&pvectors_path(&dir, &state.stem_of("sake").unwrap()));
        assert_eq!(sidecar.len(), 2);
        assert!(
            sidecar.iter().all(|(_, row)| row.len() == 4),
            "the carried old-width row was re-embedded, not dropped"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// `PassageVectorStore::push` already drops whichever chunk lands at
    /// a width disagreeing with the dimension the store already
    /// settled on — but the merge loop counted every attempted push as
    /// `embedded` regardless, over-reporting work that `push` silently
    /// threw away. `embedded` must count only rows that actually landed.
    #[test]
    fn passage_refresh_reports_an_accurate_embedded_count_when_a_chunk_disagrees_on_width() {
        struct SplitWidthEmbeddings;
        impl EmbeddingProvider for SplitWidthEmbeddings {
            fn model(&self) -> &str {
                "split-width"
            }
            fn embed(
                &self,
                texts: &[&str],
                _purpose: EmbedPurpose,
                _deadline: Deadline,
            ) -> Result<Vec<Vec<f32>>, String> {
                // The full 128-paragraph chunk answers at width 2; the
                // trailing 44-paragraph chunk answers at width 3 — a
                // provider mid-migration serving two backend versions to
                // concurrent connections.
                let width = if texts.len() >= 128 { 2 } else { 3 };
                Ok(texts.iter().map(|_| vec![0.0; width]).collect())
            }
        }

        let dir = scratch_dir("pvec-split-width");
        let embedder = Arc::new(SplitWidthEmbeddings) as Arc<dyn EmbeddingProvider>;
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            Some(embedder),
            BootOptions {
                embed_passages: true,
                passage_vector_limit: 20_000,
                embed_parallel: 2,
                ..BootOptions::default()
            },
        )
        .unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // 172 paragraphs = a 128-item chunk plus a 44-item remainder.
        let text = (0..172)
            .map(|i| format!("段落その{i}。"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut passages = BTreeMap::new();
        passages.insert("doc-big".to_string(), text);
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();

        let outcome = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(
            (outcome.embedded, outcome.total),
            (128, 128),
            "the disagreeing trailing chunk is dropped, not merely undercounted"
        );
        let sidecar =
            PassageVectorStore::load(&pvectors_path(&dir, &state.stem_of("sake").unwrap()));
        assert!(sidecar.iter().all(|(_, row)| row.len() == 2));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn refresh_passage_embeddings_skips_paragraphs_beyond_the_configured_limit() {
        let dir = scratch_dir("pvec-limit");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state = boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 2);
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "doc-a".to_string(),
            "一つ目。\n\n二つ目。\n\n三つ目。".to_string(),
        );
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();

        let outcome = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(
            (outcome.embedded, outcome.total, outcome.skipped_over_limit),
            (2, 2, 1),
            "past the limit the lexical lane still serves; only the vector lane goes partial"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn refresh_passage_embeddings_persists_partial_progress_after_a_provider_failure() {
        /// Succeeds except on exactly its `fail_on`-th call (0-based).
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

        let dir = scratch_dir("pvec-partial");
        let state = boot_for_passage_embedding(
            &dir,
            Arc::new(FlakyEmbeddings {
                calls: std::sync::atomic::AtomicUsize::new(0),
                fail_on: 1,
            }),
            20_000,
        );
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // 129 paragraphs = one full batch of 128 plus one more, so the
        // second provider call is the one that fails.
        let text = (0..129)
            .map(|i| format!("段落その{i}。"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut passages = BTreeMap::new();
        passages.insert("doc-big".to_string(), text);
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();

        let error = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap_err();
        assert!(error.contains("hiccup"), "{error}");
        let sidecar =
            PassageVectorStore::load(&pvectors_path(&dir, &state.stem_of("sake").unwrap()));
        assert_eq!(
            sidecar.len(),
            128,
            "the batch that landed is durable despite the failure"
        );
        assert_eq!(
            state.passage_embed_dirty_contexts(),
            vec![(state.id_of("sake"), "sake".to_string())],
            "unfinished work stays claimed for the ticker"
        );

        // The next refresh buys only the missing paragraph.
        let outcome = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!((outcome.embedded, outcome.total), (1, 129));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    #[cfg(unix)]
    fn refresh_passage_embeddings_does_not_rebuy_rows_a_failed_save_already_bought() {
        use std::os::unix::fs::PermissionsExt;

        let dir = scratch_dir("pvec-save-fail");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "りんごの段落。".to_string());
        state
            .store_passages(&state.id_of("fruit"), plain(passages))
            .unwrap()
            .unwrap();

        // The disk goes bad right before the save: the provider still
        // gets paid (embed happens before the write), but the sidecar
        // write fails.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
        let error = state
            .refresh_passage_embeddings(&state.id_of("fruit"), Deadline::unbounded())
            .unwrap()
            .unwrap_err();
        assert!(error.contains("not persisted"), "{error}");
        let calls_after_failure = calls.load(Ordering::Relaxed);
        assert!(
            calls_after_failure > 0,
            "the provider must have been paid before the save failed"
        );
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();

        // The disk recovers: the retry must not re-embed the row the
        // failed save already bought (a width probe still spends one
        // call on a no-op refresh, same as any other — see
        // a_width_change_under_the_same_model_name_re_embeds_everything),
        // yet it must still retry the write so the row does not stay
        // unpersisted forever.
        let outcome = state
            .refresh_passage_embeddings(&state.id_of("fruit"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome.embedded, 0,
            "must not re-embed what the failed save already cached"
        );
        assert_eq!(
            calls.load(Ordering::Relaxed),
            calls_after_failure + 1,
            "only the width probe's one call, not a re-embed of the cached row"
        );

        let sidecar =
            PassageVectorStore::load(&pvectors_path(&dir, &state.stem_of("fruit").unwrap()));
        assert_eq!(
            sidecar.len(),
            outcome.total,
            "the retried save must have actually landed on disk"
        );
        assert!(outcome.total > 0);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn refresh_re_embeds_only_the_question_whose_text_changed() {
        let dir = scratch_dir("doc2query-diff");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let submission = |question: &str| {
            let mut passages = BTreeMap::new();
            passages.insert(
                "doc".to_string(),
                crate::passages::PassageSubmission {
                    text: "りんごは真っ赤に実った。".to_string(),
                    questions: vec![(0, question.to_string())],
                    sections: Vec::new(),
                    locators: Vec::new(),
                    meta: crate::passages::SourceMeta::default(),
                },
            );
            passages
        };
        state
            .store_passages(&state.id_of("fruit"), submission("アップルはどんな色?"))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("fruit"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        state
            .store_passages(&state.id_of("fruit"), submission("アップルは何色ですか?"))
            .unwrap()
            .unwrap();
        let outcome = state
            .refresh_passage_embeddings(&state.id_of("fruit"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(
            (outcome.embedded, outcome.total),
            (1, 2),
            "the unchanged paragraph row is carried; only the reworded question re-embeds"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn refresh_counts_question_rows_against_the_vector_limit() {
        let dir = scratch_dir("doc2query-limit");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state = boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 2);
        state
            .create("fruit", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert(
            "doc".to_string(),
            crate::passages::PassageSubmission {
                text: "りんごは真っ赤に実った。".to_string(),
                questions: vec![
                    (0, "アップルはどんな色?".to_string()),
                    (0, "みかんとの違いは?".to_string()),
                ],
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
            (outcome.embedded, outcome.total, outcome.skipped_over_limit),
            (2, 2, 1),
            "a question row spends the same budget a paragraph row does"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn refresh_passage_embeddings_requires_the_opt_in() {
        let dir = scratch_dir("pvec-optin");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let embedder = Some(Arc::new(MockEmbeddings::fruity(&calls)) as Arc<dyn EmbeddingProvider>);
        let state = AppState::boot(dir.clone(), usize::MAX, embedder).unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let error = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap_err();
        assert!(error.contains("TAGURU_EMBED_PASSAGES"), "{error}");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn passage_refresh_dispatches_chunks_concurrently_when_embed_parallel_is_raised() {
        let dir = scratch_dir("passage-parallel");
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let embedder = Arc::new(SlowEmbeddings {
            in_flight: Arc::clone(&in_flight),
            peak: Arc::clone(&peak),
        }) as Arc<dyn EmbeddingProvider>;
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            Some(embedder),
            BootOptions {
                embed_passages: true,
                passage_vector_limit: 20_000,
                embed_parallel: 2,
                ..BootOptions::default()
            },
        )
        .unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // 129 paragraphs = one full batch of 128 plus one more; with
        // embed_parallel=2 both chunks dispatch at once.
        let text = (0..129)
            .map(|i| format!("段落その{i}。"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut passages = BTreeMap::new();
        passages.insert("doc-big".to_string(), text);
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();

        state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();

        assert!(
            peak.load(Ordering::SeqCst) > 1,
            "129 paragraphs split into two chunks; with embed_parallel=2 both \
             should reach the provider at once"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn refresh_passage_embeddings_persists_a_non_prefix_subset_when_parallel_dispatch_fails_early()
    {
        /// Fails every call belonging to chunk 0 (paragraphs 0..128);
        /// later chunks succeed. Which chunk a call belongs to is
        /// recovered from its first text's paragraph index, since the
        /// provider only ever sees texts, not chunk indices.
        struct FailFirstChunk {
            calls: Arc<Mutex<Vec<usize>>>,
        }
        impl EmbeddingProvider for FailFirstChunk {
            fn model(&self) -> &str {
                "fail-first"
            }
            fn embed(
                &self,
                texts: &[&str],
                _purpose: EmbedPurpose,
                _deadline: Deadline,
            ) -> Result<Vec<Vec<f32>>, String> {
                let first_index: usize = texts[0]
                    .trim_start_matches("段落その")
                    .trim_end_matches("。")
                    .parse()
                    .expect("well-formed test fixture text");
                let chunk_index = first_index / 128;
                self.calls.lock().push(chunk_index);
                if chunk_index == 0 {
                    // Delayed so the other two workers have time to
                    // claim and start their own chunks first — an
                    // immediate failure here can otherwise record
                    // `first_failure` before chunk 2's worker even
                    // calls `fetch_add`, gating a chunk that never got
                    // a chance to be "in flight."
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    return Err("boom".to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
                Ok(texts.iter().map(|_| vec![1.0, 0.0]).collect())
            }
        }

        let dir = scratch_dir("pvec-non-prefix");
        let calls: Arc<Mutex<Vec<usize>>> = Arc::new(Mutex::new(Vec::new()));
        let embedder = Arc::new(FailFirstChunk {
            calls: Arc::clone(&calls),
        }) as Arc<dyn EmbeddingProvider>;
        let state = AppState::boot_with(
            dir.clone(),
            usize::MAX,
            Some(embedder),
            BootOptions {
                embed_passages: true,
                passage_vector_limit: 20_000,
                embed_parallel: 3,
                ..BootOptions::default()
            },
        )
        .unwrap();
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        // 300 paragraphs = chunk 0 (index 0..128, fails), chunk 1
        // (128..256, succeeds), chunk 2 (256..300, succeeds) — with
        // embed_parallel=3 all three dispatch at once, so chunks 1 and 2
        // can complete and land before chunk 0's failure is even
        // recorded.
        let text = (0..300)
            .map(|i| format!("段落その{i}。"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut passages = BTreeMap::new();
        passages.insert("doc-big".to_string(), text);
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();

        let error = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap_err();
        assert!(error.contains("boom"), "{error}");

        let sidecar =
            PassageVectorStore::load(&pvectors_path(&dir, &state.stem_of("sake").unwrap()));
        assert_eq!(
            sidecar.len(),
            172,
            "chunks 1 and 2 (128 + 44 paragraphs) persist even though the \
             earlier chunk 0 failed — the surviving subset is not a prefix \
             of the original order"
        );
        assert!(
            sidecar.iter().all(|(key, _)| key.index >= 128),
            "no paragraph from the failed first chunk (index < 128) should be present"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// A width change behind a stable model name must still force a
    /// full re-embed even when a sibling chunk's call fails in the same
    /// pass. Left gated on that failure, the carried row's old
    /// dimension stays pinned on `fresh` and `PassageVectorStore::push`
    /// silently drops every new-width row the surviving chunk just
    /// bought — reported as a mere transient error, with no sign the
    /// work was thrown away.
    #[test]
    fn passage_width_reconciliation_fires_even_when_a_later_chunk_fails() {
        /// Succeeds except on exactly its `fail_on`-th call (0-based);
        /// every successful call answers at `width`.
        struct FlakyWidthEmbeddings {
            calls: AtomicUsize,
            fail_on: usize,
            width: usize,
        }
        impl EmbeddingProvider for FlakyWidthEmbeddings {
            fn model(&self) -> &str {
                "flaky-width"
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
                Ok(texts.iter().map(|_| vec![0.0; self.width]).collect())
            }
        }

        let dir = scratch_dir("pvec-width-reconcile");
        // First boot: one paragraph at width 2, establishing the
        // carried width the second boot must reconcile against.
        {
            let embedder = Arc::new(FlakyWidthEmbeddings {
                calls: AtomicUsize::new(0),
                fail_on: usize::MAX,
                width: 2,
            }) as Arc<dyn EmbeddingProvider>;
            let state = boot_for_passage_embedding(&dir, embedder, 20_000);
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            let mut seed = BTreeMap::new();
            seed.insert("doc-seed".to_string(), "最初の段落。".to_string());
            state
                .store_passages(&state.id_of("sake"), plain(seed))
                .unwrap()
                .unwrap();
            state
                .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
                .unwrap()
                .unwrap();
        }

        // Second boot: same model name, width now 3. 129 new paragraphs
        // split into a 128-item chunk (call 0, succeeds) and a 1-item
        // remainder (call 1, fails) — doc-seed's unchanged paragraph is
        // carried forward, not re-embedded, so it never touches the
        // provider. The surviving chunk already proves the width
        // changed; that must be reconciled regardless of its sibling's
        // failure.
        let embedder = Arc::new(FlakyWidthEmbeddings {
            calls: AtomicUsize::new(0),
            fail_on: 1,
            width: 3,
        }) as Arc<dyn EmbeddingProvider>;
        let state = boot_for_passage_embedding(&dir, embedder, 20_000);
        let text = (0..129)
            .map(|i| format!("段落その{i}。"))
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut passages = BTreeMap::new();
        passages.insert("doc-big".to_string(), text);
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();

        let outcome = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(
            (outcome.embedded, outcome.total),
            (130, 130),
            "the reconciliation retry re-embeds every row, carried and fresh alike"
        );
        let sidecar =
            PassageVectorStore::load(&pvectors_path(&dir, &state.stem_of("sake").unwrap()));
        assert!(
            sidecar.iter().all(|(_, row)| row.len() == 3),
            "a sibling chunk's transient failure must not block reconciling a width \
             disagreement the surviving chunk already proved"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// A pass that buys nothing, prunes nothing, and owes no retry
    /// must neither rewrite the sidecar nor move the config revision —
    /// the no-op refresh is what the auto-ticker hits forever.
    #[test]
    #[cfg(unix)]
    fn a_no_op_passage_refresh_neither_rewrites_the_sidecar_nor_bumps_config() {
        use std::os::unix::fs::MetadataExt;

        let dir = scratch_dir("pvec-no-op");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let mut passages = BTreeMap::new();
        passages.insert("doc-a".to_string(), "最初の段落。".to_string());
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();
        state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        let path = pvectors_path(&dir, &state.stem_of("sake").unwrap());
        let inode = fs::metadata(&path).unwrap().ino();
        let config = state.context_revision(&state.id_of("sake")).unwrap().config;

        let outcome = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(outcome.embedded, 0);
        assert_eq!(
            fs::metadata(&path).unwrap().ino(),
            inode,
            "a no-op refresh rewrote the sidecar (write_atomic mints a new inode)"
        );
        assert_eq!(
            state.context_revision(&state.id_of("sake")).unwrap().config,
            config,
            "nothing served changed; the revision must hold"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// A lowered row limit prunes on disk without buying anything —
    /// the ONLY row-set change is `fresh` being shorter than
    /// `existing`, with the dirty flag long since claimed (the reboot
    /// cleared it), so this is the length clause's own test: the save
    /// must happen and the revision must move on its say-so alone.
    #[test]
    fn a_lowered_passage_limit_prunes_on_disk_without_buying_anything() {
        let dir = scratch_dir("pvec-limit-lowered");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let state =
                boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            let mut passages = BTreeMap::new();
            passages.insert(
                "doc-a".to_string(),
                "最初の段落。\n\n二番目の段落。\n\n三番目の段落。".to_string(),
            );
            state
                .store_passages(&state.id_of("sake"), plain(passages))
                .unwrap()
                .unwrap();
            state
                .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
                .unwrap()
                .unwrap();
            state.flush_dirty();
        }

        let state = boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 2);
        let config = state.context_revision(&state.id_of("sake")).unwrap().config;
        let outcome = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(
            (outcome.embedded, outcome.total, outcome.skipped_over_limit),
            (0, 2, 1),
            "the third row falls to the limit; nothing re-embeds"
        );
        let sidecar =
            PassageVectorStore::load(&pvectors_path(&dir, &state.stem_of("sake").unwrap()));
        assert_eq!(sidecar.len(), 2, "the shrink must reach the disk");
        assert_eq!(
            state.context_revision(&state.id_of("sake")).unwrap().config,
            config + 1,
            "served rows changed; the revision must move"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// A model change over a `context` that has no passages at all must
    /// write nothing: `fresh_model` alone — with an EMPTY fresh table —
    /// is not a change, and minting a sidecar (or bumping config) for
    /// it would churn every passage-less `context` on every model swap.
    #[test]
    fn a_model_change_over_an_empty_passage_store_writes_no_sidecar() {
        let dir = scratch_dir("pvec-model-empty");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        state
            .create("sake", ContextMeta::default())
            .map_err(|_| "create")
            .unwrap();
        let config = state.context_revision(&state.id_of("sake")).unwrap().config;

        let outcome = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!((outcome.embedded, outcome.total), (0, 0));
        assert!(
            !pvectors_path(&dir, &state.stem_of("sake").unwrap()).exists(),
            "a passage-less refresh must not mint a sidecar"
        );
        assert_eq!(
            state.context_revision(&state.id_of("sake")).unwrap().config,
            config
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// An edited paragraph re-embeds under the same row COUNT, and —
    /// with the dirty flag cleared by a reboot — `embedded > 0` is the
    /// only clause left standing: the rewrite must still reach the
    /// disk, or the restored-from-disk store would serve the old
    /// paragraph's vector forever.
    #[test]
    fn an_edit_alone_still_reaches_the_disk_after_a_reboot() {
        let dir = scratch_dir("pvec-edit-reboot");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        {
            let state =
                boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            let mut passages = BTreeMap::new();
            passages.insert(
                "doc-a".to_string(),
                "変わらない段落。\n\n古い版の段落。".to_string(),
            );
            state
                .store_passages(&state.id_of("sake"), plain(passages))
                .unwrap()
                .unwrap();
            state
                .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
                .unwrap()
                .unwrap();
            // The edit lands, the refresh does NOT run — the reboot
            // below clears the in-memory dirty flag it left behind.
            let mut updated = BTreeMap::new();
            updated.insert(
                "doc-a".to_string(),
                "変わらない段落。\n\n新しい版の段落。".to_string(),
            );
            state
                .store_passages(&state.id_of("sake"), plain(updated))
                .unwrap()
                .unwrap();
            state.flush_dirty();
        }

        let path = pvectors_path(&dir, &stem_on_disk(&dir, "sake"));
        let before = fs::read(&path).unwrap();
        let state =
            boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
        let config = state.context_revision(&state.id_of("sake")).unwrap().config;
        let outcome = state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(
            (outcome.embedded, outcome.total),
            (1, 2),
            "only the edited paragraph re-embeds"
        );
        assert_ne!(
            fs::read(&path).unwrap(),
            before,
            "the edited row's rewrite must reach the disk"
        );
        assert_eq!(
            state.context_revision(&state.id_of("sake")).unwrap().config,
            config + 1,
            "a re-embedded row is served content; the revision must move"
        );

        let _ = fs::remove_dir_all(dir);
    }

    /// Issue #677 item 3, passage side — mirrors gloss_tests.rs's
    /// `a_failed_vector_load_is_quarantined_then_recovers`: a genuine
    /// read failure on the paragraph vector sidecar must not be cached
    /// as if the `context` had no passages embedded, or the vector lane
    /// stays silently empty for the rest of this residency even after
    /// the disk recovers.
    #[test]
    fn a_failed_passage_vector_load_is_quarantined_then_recovers() {
        let dir = scratch_dir("pvec-quarantine");
        {
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let state =
                boot_for_passage_embedding(&dir, Arc::new(MockEmbeddings::fruity(&calls)), 20_000);
            state
                .create("sake", ContextMeta::default())
                .map_err(|_| "create")
                .unwrap();
            let mut passages = BTreeMap::new();
            passages.insert("doc-a".to_string(), "りんごの段落。".to_string());
            state
                .store_passages(&state.id_of("sake"), plain(passages))
                .unwrap()
                .unwrap();
            state
                .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
                .unwrap()
                .unwrap();
            state.flush_dirty();
        }

        // A directory at the sidecar's path is unreadable as a file
        // regardless of the running process's own privileges — unlike
        // a permission bit, which root or `CAP_DAC_OVERRIDE` (common
        // in CI containers) simply ignores, making that approach
        // non-deterministic (CodeRabbit, PR #689).
        let path = pvectors_path(&dir, &stem_on_disk(&dir, "sake"));
        let healthy = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();

        let state = boot_for_passage_embedding(
            &dir,
            Arc::new(MockEmbeddings::fruity(&Arc::new(
                std::sync::atomic::AtomicUsize::new(0),
            ))),
            20_000,
        );
        let entry = state.lookup_named("sake").unwrap();

        assert!(
            state
                .entry_passage_vectors(&entry, &state.stem_of("sake").unwrap())
                .is_err()
        );
        assert!(
            entry.passage_vectors.lock().is_none(),
            "a load failure must not be cached as if the context were genuinely empty"
        );

        fs::remove_dir(&path).unwrap();
        fs::write(&path, &healthy).unwrap();

        // Still within the quarantine window: the disk is not re-read
        // yet even though it has already recovered.
        assert!(
            state
                .entry_passage_vectors(&entry, &state.stem_of("sake").unwrap())
                .is_err()
        );

        state.age_load_failures("sake", crate::registry::LOAD_FAILURE_RETRY);
        let recovered = state
            .entry_passage_vectors(&entry, &state.stem_of("sake").unwrap())
            .unwrap();
        assert_eq!(
            recovered.len(),
            1,
            "the quarantine window passing must trigger a real retry, not stay stuck empty forever"
        );
        assert!(
            entry.passage_vectors.lock().is_some(),
            "a genuinely successful load must be cached like any other"
        );

        let _ = fs::remove_dir_all(dir);
    }

    fn boot_sake(dir: &std::path::Path, provider: &Arc<SwitchableEmbeddings>) -> AppState {
        let provider = Arc::clone(provider) as Arc<dyn EmbeddingProvider>;
        boot_for_passage_embedding(dir, provider, 20_000)
    }

    fn store_sake(state: &AppState, source: &str, text: &str) {
        let passages = BTreeMap::from([(source.to_string(), text.to_string())]);
        state
            .store_passages(&state.id_of("sake"), plain(passages))
            .unwrap()
            .unwrap();
    }

    fn refresh_sake(state: &AppState) -> Result<(usize, usize), String> {
        state
            .refresh_passage_embeddings(&state.id_of("sake"), Deadline::unbounded())
            .unwrap()
            .map(|outcome| (outcome.embedded, outcome.total))
    }

    fn search_sake(state: &AppState) -> crate::registry::PassageSearch {
        state
            .search_passages(
                &state.id_of("sake"),
                "一番目",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap()
    }

    #[test]
    fn a_passage_refresh_that_buys_nothing_under_a_new_model_keeps_the_stored_vectors() {
        let dir = scratch_dir("pvec-model-outage");
        {
            let state = boot_sake(&dir, &SwitchableEmbeddings::healthy("good"));
            state.create("sake", ContextMeta::default()).unwrap();
            store_sake(&state, "doc-a", "一番目の段落。\n\n二番目の段落。");
            assert_eq!(refresh_sake(&state).unwrap(), (2, 2));
        }
        let path = pvectors_path(&dir, &stem_on_disk(&dir, "sake"));
        let paid_for = fs::read(&path).unwrap();

        {
            let state = boot_sake(&dir, &SwitchableEmbeddings::down("wrong"));
            store_sake(&state, "doc-b", "三番目の段落。");
            assert!(refresh_sake(&state).unwrap_err().contains("provider down"));
            assert_eq!(state.passage_embed_dirty_contexts().len(), 1);
            let kept = state.embeddings_status(&state.id_of("sake")).unwrap();
            assert_eq!(
                kept.passages.expect("vectors are still stored").model,
                "good"
            );
        }
        assert_eq!(fs::read(&path).unwrap(), paid_for);

        let state = boot_sake(&dir, &SwitchableEmbeddings::healthy("good"));
        assert_eq!(refresh_sake(&state).unwrap(), (1, 3));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_passage_width_redo_keeps_the_stored_vectors() {
        let dir = scratch_dir("pvec-width-outage");
        let provider = SwitchableEmbeddings::healthy("good");
        let state = boot_sake(&dir, &provider);
        state.create("sake", ContextMeta::default()).unwrap();
        store_sake(&state, "doc-a", "一番目の段落。");
        refresh_sake(&state).unwrap();

        provider.width.store(4, Ordering::Relaxed);
        provider.fail_after(1);
        assert!(refresh_sake(&state).unwrap_err().contains("provider down"));
        let path = pvectors_path(&dir, &state.stem_of("sake").unwrap());
        assert_eq!(PassageVectorStore::load(&path).dim(), 2);
        provider.fail_after(usize::MAX);
        let mismatched = search_sake(&state).lanes;
        assert!(matches!(
            mismatched,
            PassageSearchLanes::Ran {
                vector: VectorLaneStatus::WidthChanged { .. }
            }
        ));
        assert!(mismatched.transiently_degraded());

        provider.width.store(2, Ordering::Relaxed);
        provider.fail_after(usize::MAX);
        assert_eq!(refresh_sake(&state).unwrap(), (0, 1));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn unreadable_passage_vectors_are_neither_bought_again_nor_reported_as_absent() {
        let dir = scratch_dir("pvec-unreadable-refresh");
        {
            let state = boot_sake(&dir, &SwitchableEmbeddings::healthy("good"));
            state.create("sake", ContextMeta::default()).unwrap();
            store_sake(&state, "doc-a", "一番目の段落。");
            refresh_sake(&state).unwrap();
        }
        let path = pvectors_path(&dir, &stem_on_disk(&dir, "sake"));
        let set_aside = path.with_extension("aside");
        fs::rename(&path, &set_aside).unwrap();
        fs::create_dir(&path).unwrap();

        let provider = SwitchableEmbeddings::healthy("good");
        let state = boot_sake(&dir, &provider);
        let degraded = search_sake(&state);
        assert_eq!(degraded.hits.len(), 1);
        assert!(matches!(
            degraded.lanes,
            PassageSearchLanes::Ran {
                vector: VectorLaneStatus::Unreadable
            }
        ));
        assert!(degraded.lanes.transiently_degraded());
        provider.take_inputs_sold();

        fs::remove_dir(&path).unwrap();
        fs::rename(&set_aside, &path).unwrap();
        let error = refresh_sake(&state).unwrap_err();
        assert!(error.contains("could not be loaded"), "{error}");
        assert_eq!(provider.take_inputs_sold(), 0);
        assert!(state.passage_embed_dirty_contexts().is_empty());

        state.age_load_failures("sake", crate::registry::LOAD_FAILURE_RETRY);
        assert_eq!(state.passage_embed_dirty_contexts().len(), 1);
        assert_eq!(refresh_sake(&state).unwrap(), (0, 1));
        assert!(!search_sake(&state).lanes.transiently_degraded());
        let _ = fs::remove_dir_all(dir);
    }

    fn vector_lane_ran(state: &AppState) -> bool {
        matches!(
            search_sake(state).lanes,
            PassageSearchLanes::Ran {
                vector: VectorLaneStatus::Ran { .. }
            }
        )
    }

    #[test]
    fn a_query_searched_before_a_width_change_reaches_the_vectors_after_the_refresh() {
        let dir = scratch_dir("pvec-width-cached-query");
        let provider = SwitchableEmbeddings::healthy("good");
        let state = boot_sake(&dir, &provider);
        state.create("sake", ContextMeta::default()).unwrap();
        store_sake(&state, "doc-a", "一番目の段落。");
        refresh_sake(&state).unwrap();
        assert!(vector_lane_ran(&state));

        provider.width.store(4, Ordering::Relaxed);
        assert_eq!(refresh_sake(&state).unwrap(), (1, 1));

        assert!(vector_lane_ran(&state));
        provider.take_inputs_sold();
        assert!(vector_lane_ran(&state));
        assert_eq!(provider.take_inputs_sold(), 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cached_query_reaches_vectors_that_another_process_embedded_at_a_new_width() {
        let dir = scratch_dir("pvec-width-other-process");
        let provider = SwitchableEmbeddings::healthy("good");
        let state = boot_sake(&dir, &provider);
        state.create("sake", ContextMeta::default()).unwrap();
        store_sake(&state, "doc-a", "一番目の段落。");
        refresh_sake(&state).unwrap();
        assert!(vector_lane_ran(&state));

        let other_dir = scratch_dir("pvec-width-other-process-copy");
        fs::create_dir_all(&other_dir).unwrap();
        state.flush_dirty();
        for file in fs::read_dir(&dir).unwrap().map(Result::unwrap) {
            if file.file_type().unwrap().is_file() {
                fs::copy(file.path(), other_dir.join(file.file_name())).unwrap();
            }
        }
        provider.width.store(4, Ordering::Relaxed);
        refresh_sake(&boot_sake(&other_dir, &provider)).unwrap();
        let stem = state.stem_of("sake").unwrap();
        fs::copy(pvectors_path(&other_dir, &stem), pvectors_path(&dir, &stem)).unwrap();
        state.replica_note_replaced_vectors(&stem);
        state.replica_refresh(&stem);

        let keeps_the_cached_vector = || {
            matches!(
                search_sake(&state).lanes,
                PassageSearchLanes::Ran {
                    vector: VectorLaneStatus::WidthChanged {
                        stored: 4,
                        current: 2
                    }
                }
            )
        };
        provider.fail_after(0);
        assert!(keeps_the_cached_vector());
        provider.fail_after(usize::MAX);
        provider.width.store(0, Ordering::Relaxed);
        assert!(keeps_the_cached_vector());
        provider.width.store(4, Ordering::Relaxed);
        assert!(vector_lane_ran(&state));
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(other_dir);
    }

    fn awaits_a_refresh(state: &AppState) -> bool {
        matches!(
            search_sake(state).lanes,
            PassageSearchLanes::Ran {
                vector: VectorLaneStatus::WidthChanged {
                    stored: 2,
                    current: 4
                }
            }
        )
    }

    #[test]
    fn a_cached_query_is_not_bought_again_while_the_vectors_await_a_refresh() {
        let dir = scratch_dir("pvec-width-awaiting-refresh");
        let provider = SwitchableEmbeddings::healthy("good");
        let state = boot_sake(&dir, &provider);
        state.create("sake", ContextMeta::default()).unwrap();
        store_sake(&state, "doc-a", "一番目の段落。");
        refresh_sake(&state).unwrap();
        provider.width.store(4, Ordering::Relaxed);
        assert!(awaits_a_refresh(&state));
        assert_eq!(provider.take_inputs_sold(), 2);

        state.age_width_observation(crate::registry::WIDTH_OBSERVATION_TRUST);
        let entry = state.lookup_named("sake").unwrap();
        *entry.passage_vectors.lock() = None;
        provider.fail_after(0);
        assert!(awaits_a_refresh(&state));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cached_query_still_reaches_vectors_of_its_width_after_another_context_changed_width() {
        let dir = scratch_dir("pvec-width-other-context");
        let provider = SwitchableEmbeddings::healthy("good");
        let state = boot_sake(&dir, &provider);
        state.create("sake", ContextMeta::default()).unwrap();
        store_sake(&state, "doc-a", "一番目の段落。");
        refresh_sake(&state).unwrap();
        assert!(vector_lane_ran(&state));

        let other = state.create("mill", ContextMeta::default()).unwrap();
        let text = BTreeMap::from([("doc".to_string(), "粉。".to_string())]);
        state.store_passages(&other, plain(text)).unwrap().unwrap();
        provider.width.store(4, Ordering::Relaxed);
        state
            .refresh_passage_embeddings(&other, Deadline::unbounded())
            .unwrap()
            .unwrap();

        assert!(vector_lane_ran(&state));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_query_cached_during_a_width_change_that_was_undone_reaches_the_vectors_again() {
        let dir = scratch_dir("pvec-width-undone");
        let provider = SwitchableEmbeddings::healthy("good");
        let state = boot_sake(&dir, &provider);
        state.create("sake", ContextMeta::default()).unwrap();
        store_sake(&state, "doc-a", "一番目の段落。");
        refresh_sake(&state).unwrap();
        provider.width.store(4, Ordering::Relaxed);
        assert!(awaits_a_refresh(&state));

        provider.width.store(2, Ordering::Relaxed);
        assert_eq!(refresh_sake(&state).unwrap(), (0, 1));
        assert!(vector_lane_ran(&state));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_outdated_cached_query_is_not_reported_as_the_provider_s_current_width() {
        let dir = scratch_dir("pvec-width-outdated-outage");
        let provider = SwitchableEmbeddings::healthy("good");
        let state = boot_sake(&dir, &provider);
        state.create("sake", ContextMeta::default()).unwrap();
        store_sake(&state, "doc-a", "一番目の段落。");
        refresh_sake(&state).unwrap();
        assert!(vector_lane_ran(&state));
        provider.width.store(4, Ordering::Relaxed);
        refresh_sake(&state).unwrap();

        provider.fail_after(0);
        assert!(matches!(
            search_sake(&state).lanes,
            PassageSearchLanes::Ran {
                vector: VectorLaneStatus::QueryEmbeddingFailed(_)
            }
        ));
        provider.fail_after(usize::MAX);
        assert!(vector_lane_ran(&state));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_search_whose_passages_cannot_be_read_leaves_the_vectors_unloaded() {
        let dir = scratch_dir("pvec-width-unreadable-passages");
        let provider = SwitchableEmbeddings::healthy("good");
        {
            let state = boot_sake(&dir, &provider);
            state.create("sake", ContextMeta::default()).unwrap();
            store_sake(&state, "doc-a", "一番目の段落。");
            refresh_sake(&state).unwrap();
        }
        let state = boot_sake(&dir, &provider);
        let log = crate::registry::passages_wal_path(&dir, &state.stem_of("sake").unwrap());
        fs::remove_file(&log).unwrap();
        fs::create_dir(&log).unwrap();

        let searched = state.search_passages(
            &state.id_of("sake"),
            "一番目",
            3,
            None,
            None,
            Deadline::unbounded(),
        );
        assert!(searched.unwrap().is_err());
        let entry = state.lookup_named("sake").unwrap();
        assert!(entry.passage_vectors.lock().is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_cached_query_answers_for_every_context_that_awaits_a_refresh_while_the_provider_is_down() {
        let dir = scratch_dir("pvec-width-many-contexts");
        let names: Vec<String> = (0..20).map(|at| format!("mill-{at}")).collect();
        let provider = SwitchableEmbeddings::healthy("good");
        {
            let state = boot_sake(&dir, &provider);
            for name in &names {
                state.create(name, ContextMeta::default()).unwrap();
                let id = state.id_of(name);
                state
                    .write_context(name, |context| {
                        context.associate("りんご", "分類", "果物", 1.0).unwrap();
                    })
                    .map_err(|_| "write")
                    .unwrap();
                let text = BTreeMap::from([("doc".to_string(), "一番目の段落。".to_string())]);
                state.store_passages(&id, plain(text)).unwrap().unwrap();
                state
                    .refresh_embeddings(&id, Deadline::unbounded())
                    .unwrap()
                    .unwrap();
                state
                    .refresh_passage_embeddings(&id, Deadline::unbounded())
                    .unwrap()
                    .unwrap();
            }
            state.flush_dirty();
        }
        provider.width.store(4, Ordering::Relaxed);
        let state = boot_sake(&dir, &provider);
        provider.fail_after(1);

        for name in &names {
            let id = state.id_of(name);
            let found = state
                .search_passages(&id, "一番目", 3, None, None, Deadline::unbounded())
                .unwrap()
                .unwrap();
            assert!(matches!(
                found.lanes,
                PassageSearchLanes::Ran {
                    vector: VectorLaneStatus::WidthChanged {
                        stored: 2,
                        current: 4
                    }
                }
            ));
            let resolved = state
                .semantic_resolve(&id, "一番目", false, None, Deadline::unbounded())
                .unwrap();
            assert_eq!(resolved, Ok(Vec::new()));
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_query_cached_during_an_undone_width_change_reaches_the_vectors_a_replica_picked_up() {
        let dir = scratch_dir("pvec-width-undone-replica");
        let provider = SwitchableEmbeddings::healthy("good");
        let state = boot_sake(&dir, &provider);
        state.create("sake", ContextMeta::default()).unwrap();
        store_sake(&state, "doc-a", "一番目の段落。");
        refresh_sake(&state).unwrap();
        state.flush_dirty();
        assert!(vector_lane_ran(&state));
        provider.width.store(4, Ordering::Relaxed);
        state
            .search_passages(
                &state.id_of("sake"),
                "段落",
                3,
                None,
                None,
                Deadline::unbounded(),
            )
            .unwrap()
            .unwrap();
        assert!(awaits_a_refresh(&state));

        provider.width.store(2, Ordering::Relaxed);
        let stem = state.stem_of("sake").unwrap();
        state.replica_note_replaced_vectors(&stem);
        state.replica_refresh(&stem);
        assert!(vector_lane_ran(&state));
        let _ = fs::remove_dir_all(dir);
    }

    fn buy_passage_vectors_a_blocked_disk_cannot_save(
        dir: &std::path::Path,
        state: &AppState,
    ) -> std::path::PathBuf {
        state.create("sake", ContextMeta::default()).unwrap();
        store_sake(state, "doc-a", "一番目の段落。\n\n二番目の段落。");
        let sidecar = pvectors_path(dir, &state.stem_of("sake").unwrap());
        state.embeddings_status(&state.id_of("sake")).unwrap();
        fs::create_dir(&sidecar).unwrap();
        let error = refresh_sake(state).unwrap_err();
        assert!(error.contains("not persisted"), "{error}");
        sidecar
    }

    #[test]
    fn an_eviction_keeps_passage_vectors_it_cannot_save() {
        let dir = scratch_dir("pvec-evict-unsaved");
        let state = boot_sake(&dir, &SwitchableEmbeddings::healthy("good"));
        let sidecar = buy_passage_vectors_a_blocked_disk_cannot_save(&dir, &state);
        let entry = state.lookup_named("sake").unwrap();

        assert!(state.evict_entry("sake", &entry));
        assert_eq!(entry.passages_footprint(), 0);
        let kept = entry.passage_vectors_footprint();
        assert!(kept > 0);
        assert_eq!(entry.unsaved_vectors_footprint(), kept);
        assert!(vector_lane_ran(&state));

        fs::remove_dir(&sidecar).unwrap();
        assert_eq!(refresh_sake(&state).unwrap(), (0, 2));
        assert_eq!(PassageVectorStore::load(&sidecar).len(), 2);
        assert!(state.evict_entry("sake", &entry));
        assert_eq!(entry.passage_vectors_footprint(), 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_eviction_saves_owed_passage_vectors_before_it_drops_them() {
        let dir = scratch_dir("pvec-evict-saves");
        let state = boot_sake(&dir, &SwitchableEmbeddings::healthy("good"));
        let sidecar = buy_passage_vectors_a_blocked_disk_cannot_save(&dir, &state);
        fs::remove_dir(&sidecar).unwrap();

        let entry = state.lookup_named("sake").unwrap();
        entry
            .passage_vectors_save
            .age_the_failure(LOAD_FAILURE_RETRY);
        assert!(state.evict_entry("sake", &entry));
        assert_eq!(entry.passage_vectors_footprint(), 0);
        assert_eq!(refresh_sake(&state).unwrap(), (0, 2));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_flush_saves_owed_passage_vectors_for_the_next_process() {
        let dir = scratch_dir("pvec-flush-saves");
        {
            let state = boot_sake(&dir, &SwitchableEmbeddings::healthy("good"));
            let sidecar = buy_passage_vectors_a_blocked_disk_cannot_save(&dir, &state);
            fs::remove_dir(&sidecar).unwrap();
            state.flush_dirty();
        }
        let state = boot_sake(&dir, &SwitchableEmbeddings::healthy("good"));
        assert_eq!(refresh_sake(&state).unwrap(), (0, 2));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_replaced_question_leaves_the_sidecar_when_another_one_is_repeated() {
        let dir = scratch_dir("pvec-repeated-question");
        let state = boot_sake(&dir, &SwitchableEmbeddings::healthy("good"));
        state.create("sake", ContextMeta::default()).unwrap();
        let ask = |first: &str, second: &str| {
            let submission = crate::passages::PassageSubmission {
                text: "一番目の段落。".to_string(),
                questions: vec![(0, first.to_string()), (0, second.to_string())],
                sections: Vec::new(),
                locators: Vec::new(),
                meta: crate::passages::SourceMeta::default(),
            };
            state
                .store_passages(
                    &state.id_of("sake"),
                    BTreeMap::from([("doc".to_string(), submission)]),
                )
                .unwrap()
                .unwrap();
        };
        let sidecar = pvectors_path(&dir, &state.stem_of("sake").unwrap());
        let stored_questions = || {
            let hashes: std::collections::BTreeSet<_> = PassageVectorStore::load(&sidecar)
                .iter()
                .filter_map(|(key, _)| key.question_hash)
                .collect();
            hashes.len()
        };
        ask("甲?", "乙?");
        assert_eq!(refresh_sake(&state).unwrap(), (3, 3));
        assert_eq!(stored_questions(), 2);

        ask("甲?", "甲?");
        assert_eq!(refresh_sake(&state).unwrap(), (0, 3));
        assert_eq!(stored_questions(), 1);
        let _ = fs::remove_dir_all(dir);
    }
}
