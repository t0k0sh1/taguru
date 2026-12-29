//! A minimal circuit breaker shared by every optional network provider
//! (embeddings, and — ADR 0006 §12 — the evidence reranker): open after
//! [`DEFAULT_THRESHOLD`] consecutive attempt failures, then one probe
//! per [`DEFAULT_COOLDOWN`] until a success closes it. Only an attempt
//! that says something about the provider counts as a failure — see
//! [`AttemptFailure`] — and a probe that ends without such a verdict
//! hands its slot to the next caller at once. Exists so a dead
//! provider costs each request a refusal instead of a full timeout —
//! the lanes behind it already know how to degrade; this makes the
//! degradation cheap.
//!
//! `subject` names the provider family in every client-facing refusal
//! string ("the embedding provider circuit is open…", "the reranker
//! provider circuit is open…") and in nothing else — it never carries
//! a URL, model name, or credential.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// Consecutive provider-attempt failures that open the breaker. Counted
/// per ATTEMPT, not per call, so one full retry ladder against a dead
/// provider is enough to open it — the next caller fails fast instead
/// of paying the timeout again.
pub(crate) const DEFAULT_THRESHOLD: u32 = 3;
/// How long an open breaker refuses before letting one probe through.
pub(crate) const DEFAULT_COOLDOWN: Duration = Duration::from_secs(30);
/// A floor under how long a claimed half-open probe sits unsettled
/// before [`ProviderBreaker::admit`] reclaims it (its caller panicked,
/// or was otherwise dropped without `record`/`abandon`) — independent
/// of `cooldown` itself, which tests routinely set to [`Duration::ZERO`]
/// purely to make `Open`'s OWN recovery instant. Without this floor,
/// that same zero would also make a probe reclaimable the instant it
/// is claimed, breaking "one probe in flight at a time" for any
/// zero-cooldown breaker.
const MIN_PROBE_RECLAIM: Duration = Duration::from_millis(50);

/// Shared by handle: a provider holds one and the registry reads the
/// same one for /metrics and its own fast-fail gate.
#[derive(Clone)]
pub(crate) struct ProviderBreaker(Arc<BreakerInner>);

struct BreakerInner {
    subject: &'static str,
    threshold: u32,
    cooldown: Duration,
    state: Mutex<BreakerState>,
    opened_total: AtomicU64,
    short_circuits_total: AtomicU64,
    /// Every half-open probe slot claim (fresh or reclaimed) mints the
    /// next value here — see [`BreakerState::HalfOpen`]'s doc.
    next_probe_generation: AtomicU64,
    /// The generation of the most recently MINTED probe claim, kept
    /// even after the breaker leaves `HalfOpen` (unlike
    /// `BreakerState::HalfOpen`'s own `generation` field, which is
    /// gone the moment `record` transitions to `Open`/`Closed`).
    /// [`ProviderBreaker::record`] compares an [`Admission::Probe`]
    /// against THIS, not against whatever the CURRENT state happens to
    /// be: a probe is stale only when a FRESHER probe has been minted
    /// since (a reclaim) — never merely because the breaker moved to
    /// Open/Closed for some other reason (an unrelated stale `Normal`
    /// admission's success, say) while this probe was still the latest
    /// one in flight. Always written and read while `state`'s lock is
    /// held, so `Relaxed` is sufficient — the mutex is the only
    /// ordering this needs.
    latest_probe_generation: AtomicU64,
    last_answer: Mutex<Option<Instant>>,
}

enum BreakerState {
    Closed {
        consecutive_failures: u32,
    },
    Open {
        since: Instant,
    },
    /// One probe at a time: `probing` is the in-flight claim, released
    /// by the probe's outcome (or [`ProviderBreaker::abandon`]) —
    /// or, if neither runs (a panic between [`ProviderBreaker::admit`]
    /// and its outcome), reclaimed once `since.elapsed()` exceeds
    /// `cooldown` (`admit`), the same recovery window `Open` already
    /// gives itself. Unlike `Open`, a stuck `HalfOpen` has no other
    /// path back to admitting calls, so this claim needs its own clock
    /// too, not the one it copied off `Open` when it was born.
    ///
    /// `generation` names WHICH claim of the slot this is: a probe
    /// reclaimed after its original caller vanished is a fresh claim,
    /// not a continuation, and [`Admission::Probe`] carries the
    /// generation it was granted for so a straggler's outcome — the
    /// original caller was merely slow, not dead, and finally answers
    /// after being reclaimed — can be told apart from the reclaiming
    /// probe's own outcome in [`ProviderBreaker::record`]/[`ProviderBreaker::abandon`].
    /// Without it, a slow success closes a breaker a fresher probe
    /// just correctly re-opened (or the reverse), and a slow abandon
    /// frees a slot a fresher probe is still actively using.
    HalfOpen {
        probing: bool,
        since: Instant,
        generation: u64,
    },
}

/// What [`ProviderBreaker::admit`] granted: an ordinary call, or the
/// half-open probe whose outcome decides the breaker's next state,
/// carrying the generation (see [`BreakerState::HalfOpen`]) its slot
/// claim was minted under.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Admission {
    Normal,
    Probe(u64),
}

/// Why an admitted attempt failed, as far as the breaker is concerned:
/// only [`Self::ProviderFailed`] always counts toward opening it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AttemptFailure {
    /// The provider could not be reached, timed out on its own
    /// ceiling, or answered something that is wrong for every caller.
    ProviderFailed,
    /// The provider answered, and refused this one request's content
    /// (see [`rejects_this_input`]): the next caller's input may be
    /// fine, so the attempt is released without judging the provider.
    RejectedThisInput,
    /// Our own request deadline, tighter than the provider's ceiling,
    /// ended the wait. Counts as a failure unless the provider answered
    /// another attempt while this one was waiting, which shows that
    /// the deadline, not the provider, is what ran out.
    CutByOurDeadline,
}

/// The HTTP statuses with which a provider refuses one request's
/// content and not the caller, the route or the load: malformed or
/// over-long input (400, 422) and an over-large body (413).
pub(crate) fn rejects_this_input(status: u16) -> bool {
    matches!(status, 400 | 413 | 422)
}

/// One scrape's view of the breaker, rendered under
/// `taguru_{subject}_breaker_*` on /metrics.
pub(crate) struct BreakerSnapshot {
    /// 0 = closed, 1 = open, 2 = half-open.
    pub(crate) state: u8,
    pub(crate) consecutive_failures: u64,
    pub(crate) opened_total: u64,
    pub(crate) short_circuits_total: u64,
}

impl ProviderBreaker {
    /// The production policy is [`DEFAULT_THRESHOLD`]/[`DEFAULT_COOLDOWN`].
    pub(crate) fn new(subject: &'static str) -> Self {
        Self::with_policy(subject, DEFAULT_THRESHOLD, DEFAULT_COOLDOWN)
    }

    /// Tests shrink the cooldown to keep the half-open walk fast.
    pub(crate) fn with_policy(subject: &'static str, threshold: u32, cooldown: Duration) -> Self {
        Self(Arc::new(BreakerInner {
            subject,
            threshold: threshold.max(1),
            cooldown,
            state: Mutex::new(BreakerState::Closed {
                consecutive_failures: 0,
            }),
            opened_total: AtomicU64::new(0),
            short_circuits_total: AtomicU64::new(0),
            next_probe_generation: AtomicU64::new(0),
            latest_probe_generation: AtomicU64::new(0),
            last_answer: Mutex::new(None),
        }))
    }

    /// A fresh generation for a probe slot claim — every `Open →
    /// HalfOpen` transition and every reclaim of an already-`HalfOpen`
    /// slot mints one, so [`Admission::Probe`] always names exactly
    /// which claim granted it. Also advances the breaker's
    /// `latest_probe_generation` — the value [`Self::record`] judges
    /// staleness against — see that field's doc.
    fn next_probe_generation(&self) -> u64 {
        let generation = self.0.next_probe_generation.fetch_add(1, Ordering::Relaxed);
        self.0
            .latest_probe_generation
            .store(generation, Ordering::Relaxed);
        generation
    }

    /// Gate one provider attempt. `Err` is the refusal message the
    /// caller returns without touching the provider; `Ok` says whether
    /// this attempt is the half-open probe.
    pub(crate) fn admit(&self) -> Result<Admission, String> {
        let mut state = self.0.state.lock();
        match &mut *state {
            BreakerState::Closed { .. } => Ok(Admission::Normal),
            BreakerState::Open { since } => {
                let elapsed = since.elapsed();
                if elapsed >= self.0.cooldown {
                    let generation = self.next_probe_generation();
                    *state = BreakerState::HalfOpen {
                        probing: true,
                        since: Instant::now(),
                        generation,
                    };
                    Ok(Admission::Probe(generation))
                } else {
                    self.0.short_circuits_total.fetch_add(1, Ordering::Relaxed);
                    Err(self.open_refusal(self.0.cooldown - elapsed))
                }
            }
            BreakerState::HalfOpen {
                probing,
                since,
                generation,
            } => {
                if *probing && since.elapsed() < self.probe_reclaim_after() {
                    self.0.short_circuits_total.fetch_add(1, Ordering::Relaxed);
                    Err(self.probe_busy_refusal())
                } else {
                    // Either idle, or a claimed probe nobody ever
                    // settled (its caller panicked, or was otherwise
                    // dropped without `record`/`abandon`) and has sat
                    // past its own cooldown — reclaim the slot rather
                    // than wedge this breaker half-open for the rest
                    // of the process. A fresh generation means the
                    // original claim's eventual (late) outcome, if it
                    // ever arrives, is recognized as stale rather than
                    // applied to this new claim.
                    *probing = true;
                    *since = Instant::now();
                    *generation = self.next_probe_generation();
                    Ok(Admission::Probe(*generation))
                }
            }
        }
    }

    /// The same refusal arms as [`Self::admit`], WITHOUT claiming the
    /// probe slot — a pre-flight gate, so a short-circuit never lands
    /// in a provider-latency histogram as a ~0s sample. `None` means
    /// "call the provider" (whose own `admit` then claims the probe if
    /// one is due).
    pub(crate) fn refusal(&self) -> Option<String> {
        let state = self.0.state.lock();
        let refusal = match &*state {
            BreakerState::Closed { .. } => None,
            BreakerState::Open { since } => {
                let elapsed = since.elapsed();
                (elapsed < self.0.cooldown).then(|| self.open_refusal(self.0.cooldown - elapsed))
            }
            BreakerState::HalfOpen { probing, since, .. } => (*probing
                && since.elapsed() < self.probe_reclaim_after())
            .then(|| self.probe_busy_refusal()),
        };
        if refusal.is_some() {
            self.0.short_circuits_total.fetch_add(1, Ordering::Relaxed);
        }
        refusal
    }

    /// One admitted attempt's outcome. A success closes the breaker
    /// whatever granted the attempt; a failed probe re-opens for a
    /// fresh cooldown; failed normal attempts count toward the
    /// threshold only while closed (an already-open breaker needs no
    /// more evidence, and a stale straggler must not kill a pending
    /// probe).
    ///
    /// A [`Admission::Probe`] is a no-op ONLY when a FRESHER probe has
    /// been minted since (a reclaim — `generation` no longer matches
    /// `latest_probe_generation`): that fresher probe's own outcome is
    /// this breaker's real answer, and a late straggler must not
    /// overwrite it, success or failure alike. Critically, this is
    /// judged against the latest MINTED generation, not against
    /// whatever `BreakerState` variant the breaker currently sits in —
    /// an intervening stale `Normal` admission's success can close the
    /// breaker out from under a still-current (never reclaimed) probe
    /// (the unconditional `if ok` below applies to `Normal` too, by
    /// design), but that is not a fresher probe's decision, and this
    /// probe's own outcome — still the latest one minted — must still
    /// land normally afterward, exactly as if the interruption never
    /// happened.
    pub(crate) fn record(&self, admission: Admission, ok: bool) {
        let mut state = self.0.state.lock();
        if let Admission::Probe(generation) = admission
            && generation != self.0.latest_probe_generation.load(Ordering::Relaxed)
        {
            return;
        }
        if ok {
            *state = BreakerState::Closed {
                consecutive_failures: 0,
            };
            *self.0.last_answer.lock() = Some(Instant::now());
            return;
        }
        match (admission, &mut *state) {
            (Admission::Probe(_), _) => {
                *state = BreakerState::Open {
                    since: Instant::now(),
                };
                self.0.opened_total.fetch_add(1, Ordering::Relaxed);
            }
            (
                Admission::Normal,
                BreakerState::Closed {
                    consecutive_failures,
                },
            ) => {
                *consecutive_failures += 1;
                if *consecutive_failures >= self.0.threshold {
                    *state = BreakerState::Open {
                        since: Instant::now(),
                    };
                    self.0.opened_total.fetch_add(1, Ordering::Relaxed);
                }
            }
            (Admission::Normal, _) => {}
        }
    }

    /// Settles a failed attempt by what `why` says about the provider.
    /// `waiting_since` is when the attempt started waiting for it.
    pub(crate) fn record_failure(
        &self,
        admission: Admission,
        waiting_since: Instant,
        why: AttemptFailure,
    ) {
        let says_nothing = match why {
            AttemptFailure::ProviderFailed => false,
            AttemptFailure::RejectedThisInput => true,
            AttemptFailure::CutByOurDeadline => self.answered_since(waiting_since),
        };
        if says_nothing {
            self.abandon(admission);
        } else {
            self.record(admission, false);
        }
    }

    fn answered_since(&self, instant: Instant) -> bool {
        self.0
            .last_answer
            .lock()
            .is_some_and(|answered| answered >= instant)
    }

    /// Releases an admitted attempt whose outcome is no verdict on the
    /// provider (a shutdown abandon, or a failure
    /// [`Self::record_failure`] does not count): a claimed probe slot
    /// must not wedge the breaker half-open forever, and an abandoned wait is no evidence
    /// about the provider either way. Generation-gated like
    /// [`Self::record`]: a straggler's late abandon must not free a
    /// slot a fresher probe (which reclaimed it after this one went
    /// quiet) is still actively using — that would let a third caller
    /// claim a SECOND concurrent probe, breaking "one probe at a time."
    pub(crate) fn abandon(&self, admission: Admission) {
        if let Admission::Probe(generation) = admission
            && let BreakerState::HalfOpen {
                probing,
                generation: current,
                ..
            } = &mut *self.0.state.lock()
            && *current == generation
        {
            *probing = false;
        }
    }

    pub(crate) fn snapshot(&self) -> BreakerSnapshot {
        let state = self.0.state.lock();
        let (state_code, consecutive_failures) = match &*state {
            BreakerState::Closed {
                consecutive_failures,
            } => (0, u64::from(*consecutive_failures)),
            BreakerState::Open { .. } => (1, u64::from(self.0.threshold)),
            BreakerState::HalfOpen { .. } => (2, u64::from(self.0.threshold)),
        };
        BreakerSnapshot {
            state: state_code,
            consecutive_failures,
            opened_total: self.0.opened_total.load(Ordering::Relaxed),
            short_circuits_total: self.0.short_circuits_total.load(Ordering::Relaxed),
        }
    }

    /// How long a claimed half-open probe may sit unsettled before
    /// [`Self::admit`]/[`Self::refusal`] treat it as abandoned and
    /// reclaim it — [`MIN_PROBE_RECLAIM`], or `cooldown` itself when
    /// that is the longer of the two (production's 30s cooldown
    /// dominates; a test's zero cooldown does not).
    fn probe_reclaim_after(&self) -> Duration {
        self.0.cooldown.max(MIN_PROBE_RECLAIM)
    }

    /// The open-state refusal. Client-facing (it rides 502 bodies and
    /// explain reasons), so it names the recovery path, never the URL.
    fn open_refusal(&self, retry_in: Duration) -> String {
        format!(
            "the {} circuit is open after {} consecutive failures; \
             the next probe is allowed in {}s",
            self.0.subject,
            self.0.threshold,
            retry_in.as_secs().max(1)
        )
    }

    fn probe_busy_refusal(&self) -> String {
        format!(
            "the {} circuit is half-open with a probe already in flight; \
             not adding load until it settles",
            self.0.subject
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The state machine itself: a success resets the consecutive
    /// count, one probe flies at a time, a failed probe re-opens, an
    /// abandoned probe releases its slot without judging the provider.
    #[test]
    fn the_breaker_state_machine_counts_probes_and_resets() {
        let breaker = ProviderBreaker::with_policy("test provider", 2, Duration::from_secs(1000));
        let first = breaker.admit().unwrap();
        breaker.record(first, false);
        let second = breaker.admit().unwrap();
        breaker.record(second, true);
        let third = breaker.admit().unwrap();
        breaker.record(third, false);
        assert_eq!(
            breaker.snapshot().state,
            0,
            "one failure after a reset stays closed"
        );
        let fourth = breaker.admit().unwrap();
        breaker.record(fourth, false);
        assert_eq!(breaker.snapshot().state, 1, "the second in a row opens");
        assert!(breaker.admit().is_err(), "cooling: nothing admitted");
        assert!(
            breaker.refusal().is_some(),
            "the pre-flight gate refuses too"
        );

        let breaker = ProviderBreaker::with_policy("test provider", 1, Duration::ZERO);
        let only = breaker.admit().unwrap();
        breaker.record(only, false);
        let probe = breaker.admit().unwrap();
        assert!(matches!(probe, Admission::Probe(_)));
        assert!(breaker.admit().is_err(), "one probe at a time");
        breaker.record(probe, false);
        assert_eq!(
            breaker.snapshot().opened_total,
            2,
            "a failed probe re-opens"
        );
        let probe = breaker.admit().unwrap();
        breaker.abandon(probe);
        let probe = breaker
            .admit()
            .expect("an abandoned probe's slot frees immediately");
        breaker.record(probe, true);
        assert_eq!(breaker.snapshot().state, 0);
        assert!(breaker.refusal().is_none());
    }

    /// A claimed probe that nobody ever settles (the caller panicked,
    /// or was otherwise dropped between `admit` and `record`/`abandon`)
    /// must not wedge the breaker half-open for the rest of the
    /// process — `HalfOpen` has no other clock back to admitting calls
    /// the way `Open` does, so it needs its own cooldown-bounded
    /// self-heal.
    #[test]
    fn an_unsettled_probe_is_reclaimed_after_its_own_cooldown() {
        // Duration::ZERO only fast-forwards `Open`'s own cooldown
        // (matching every other test's convention); `probe_reclaim_after`
        // still floors the half-open reclaim window at
        // `MIN_PROBE_RECLAIM` regardless.
        let breaker = ProviderBreaker::with_policy("test provider", 1, Duration::ZERO);
        let only = breaker.admit().unwrap();
        breaker.record(only, false);
        // Claims the sole half-open probe slot, then is simply
        // dropped — simulating a panic mid-attempt: neither `record`
        // nor `abandon` ever runs.
        let stuck = breaker.admit().unwrap();
        assert!(matches!(stuck, Admission::Probe(_)));
        assert!(
            breaker.admit().is_err(),
            "still busy immediately after the leak"
        );
        assert!(breaker.refusal().is_some(), "the pre-flight gate agrees");

        std::thread::sleep(MIN_PROBE_RECLAIM * 2);

        let reclaimed = breaker
            .admit()
            .expect("past its own reclaim window, the stuck slot is reclaimed");
        assert!(matches!(reclaimed, Admission::Probe(_)));
        // Reclaiming makes THIS call the new probe — a third
        // concurrent caller still sees it as busy, exactly as if the
        // original probe had never gone missing.
        assert!(
            breaker.refusal().is_some(),
            "the reclaimed probe is itself in flight"
        );
        breaker.record(reclaimed, true);
        assert_eq!(breaker.snapshot().state, 0, "the new probe closes it");
        assert!(breaker.refusal().is_none(), "closed, nothing in flight");
    }

    /// A reclaimed probe's own outcome, arriving late (its original
    /// caller was merely slow, not dead — the request that made
    /// `admit` reclaim its slot as "unsettled" eventually returns
    /// anyway), must not overwrite what the FRESHER probe that
    /// reclaimed the slot already decided — neither a late success
    /// closing a breaker the fresher probe correctly re-opened, nor a
    /// late failure re-opening one the fresher probe correctly closed.
    /// Without the generation guard this recorded unconditionally,
    /// silently defeating the breaker for as long as a straggler could
    /// keep arriving after each reclaim.
    #[test]
    fn a_stale_reclaimed_probes_late_outcome_cannot_override_the_fresh_one() {
        let breaker = ProviderBreaker::with_policy("test provider", 1, Duration::ZERO);
        let only = breaker.admit().unwrap();
        breaker.record(only, false);

        // Claims the sole half-open probe slot, then goes quiet long
        // enough to be reclaimed — same setup as
        // `an_unsettled_probe_is_reclaimed_after_its_own_cooldown`.
        let stale = breaker.admit().unwrap();
        std::thread::sleep(MIN_PROBE_RECLAIM * 2);
        let fresh = breaker
            .admit()
            .expect("past its own reclaim window, the stuck slot is reclaimed");

        // The fresh probe fails and re-opens the breaker...
        breaker.record(fresh, false);
        assert_eq!(breaker.snapshot().state, 1, "the fresh probe re-opens it");

        // ...and the stale straggler's SUCCESS, arriving after, must
        // not close what the fresh probe just re-opened.
        breaker.record(stale, true);
        assert_eq!(
            breaker.snapshot().state,
            1,
            "a stale straggler's late success must not close a breaker \
             the fresh probe correctly re-opened"
        );

        // Mirror case: a fresh probe succeeds and closes the breaker;
        // a DIFFERENT stale straggler's late failure must not re-open
        // what it just closed.
        let breaker = ProviderBreaker::with_policy("test provider", 1, Duration::ZERO);
        let only = breaker.admit().unwrap();
        breaker.record(only, false);
        let stale = breaker.admit().unwrap();
        std::thread::sleep(MIN_PROBE_RECLAIM * 2);
        let fresh = breaker.admit().unwrap();
        breaker.record(fresh, true);
        assert_eq!(breaker.snapshot().state, 0, "the fresh probe closes it");
        breaker.record(stale, false);
        assert_eq!(
            breaker.snapshot().state,
            0,
            "a stale straggler's late failure must not re-open a breaker \
             the fresh probe correctly closed"
        );
    }

    /// The same staleness guard applies to `abandon`: a straggler that
    /// finally gives up AFTER its slot was reclaimed must not free the
    /// fresh probe's still-in-flight slot — that would let a third
    /// caller claim a second, concurrent probe.
    #[test]
    fn a_stale_reclaimed_probes_late_abandon_cannot_free_the_fresh_ones_slot() {
        let breaker = ProviderBreaker::with_policy("test provider", 1, Duration::ZERO);
        let only = breaker.admit().unwrap();
        breaker.record(only, false);
        let stale = breaker.admit().unwrap();
        std::thread::sleep(MIN_PROBE_RECLAIM * 2);
        let _fresh = breaker
            .admit()
            .expect("past its own reclaim window, the stuck slot is reclaimed");

        breaker.abandon(stale);
        assert!(
            breaker.admit().is_err(),
            "the stale straggler's abandon must not free the fresh probe's slot"
        );
    }

    /// The staleness guard is keyed on "has a FRESHER probe been
    /// minted since" — never on "did the breaker's `BreakerState`
    /// variant change for some other reason." A `Normal` admission
    /// granted before the breaker opened can still be in flight once
    /// it reaches `HalfOpen` (the provider's own per-attempt timeout
    /// can outlast `cooldown`); its success unconditionally closes the
    /// breaker (by design — "a success closes the breaker whatever
    /// granted the attempt"), but that is NOT a fresher probe's
    /// decision. The probe itself — still the only, still the latest,
    /// probe ever minted — must still land its own outcome normally
    /// once it arrives, exactly as if the stale `Normal` success had
    /// never interrupted it.
    #[test]
    fn a_probes_own_outcome_still_lands_after_an_unrelated_stale_normal_success_closes_it() {
        let breaker = ProviderBreaker::with_policy("test provider", 1, Duration::ZERO);

        // Admitted while Closed, before the breaker ever opens — kept
        // unresolved to stand in for a slow provider call that outlives
        // the breaker's own state changes.
        let stale_normal = breaker.admit().unwrap();
        assert!(matches!(stale_normal, Admission::Normal));

        // A DIFFERENT normal attempt fails and opens the breaker
        // (threshold 1).
        let opener = breaker.admit().unwrap();
        breaker.record(opener, false);
        assert_eq!(breaker.snapshot().state, 1, "the opener opens it");

        // Cooldown is zero, so the very next admit claims the half-open
        // probe — the only, and so far the LATEST, probe minted.
        let probe = breaker.admit().unwrap();
        assert!(matches!(probe, Admission::Probe(_)));

        // The stale `Normal` call FINALLY returns, successfully,
        // closing the breaker out from under the still-in-flight probe.
        breaker.record(stale_normal, true);
        assert_eq!(
            breaker.snapshot().state,
            0,
            "a Normal success always closes the breaker, by design"
        );

        // The probe's own (real) outcome arrives after: since no
        // fresher probe superseded it, it must still land — reopening
        // the breaker — not be discarded as if it were a stale
        // straggler.
        breaker.record(probe, false);
        assert_eq!(
            breaker.snapshot().state,
            1,
            "the probe is still the latest one minted, so its own failure \
             must reopen the breaker despite the unrelated stale success \
             that closed it in between"
        );
    }

    /// The refusal strings name the subject a caller configured this
    /// breaker for — the point of parameterizing it — never a URL or
    /// credential.
    #[test]
    fn refusal_strings_name_the_configured_subject() {
        let breaker = ProviderBreaker::with_policy("reranker provider", 1, Duration::from_secs(30));
        let attempt = breaker.admit().unwrap();
        breaker.record(attempt, false);
        let refusal = breaker.refusal().expect("open");
        assert!(
            refusal.contains("reranker provider circuit is open"),
            "{refusal}"
        );

        let breaker = ProviderBreaker::with_policy("reranker provider", 1, Duration::ZERO);
        let attempt = breaker.admit().unwrap();
        breaker.record(attempt, false);
        // The next admit claims the sole probe slot; a second concurrent
        // caller sees the half-open busy refusal.
        let _probe = breaker.admit().unwrap();
        let busy = breaker.admit().unwrap_err();
        assert!(
            busy.contains("reranker provider circuit is half-open"),
            "{busy}"
        );
    }

    fn closed_breaker_after_one_failure(threshold: u32) -> ProviderBreaker {
        let breaker = ProviderBreaker::with_policy("test provider", threshold, Duration::ZERO);
        let failed = breaker.admit().unwrap();
        breaker.record(failed, false);
        breaker
    }

    #[test]
    fn only_content_statuses_reject_this_input() {
        for status in [400, 413, 422] {
            assert!(rejects_this_input(status), "{status}");
        }
        for status in [401, 403, 404, 408, 409, 429, 500, 503] {
            assert!(!rejects_this_input(status), "{status}");
        }
    }

    #[test]
    fn a_provider_failure_counts_toward_opening() {
        let breaker = closed_breaker_after_one_failure(2);
        let attempt = breaker.admit().unwrap();
        breaker.record_failure(attempt, Instant::now(), AttemptFailure::ProviderFailed);
        assert_eq!(breaker.snapshot().state, 1);
        assert_eq!(breaker.snapshot().opened_total, 1);
    }

    #[test]
    fn a_rejected_input_neither_counts_nor_clears_the_failures_before_it() {
        let breaker = closed_breaker_after_one_failure(2);
        for _ in 0..5 {
            let attempt = breaker.admit().unwrap();
            breaker.record_failure(attempt, Instant::now(), AttemptFailure::RejectedThisInput);
        }
        let snapshot = breaker.snapshot();
        assert_eq!(snapshot.state, 0);
        assert_eq!(snapshot.consecutive_failures, 1);

        let attempt = breaker.admit().unwrap();
        breaker.record(attempt, false);
        assert_eq!(breaker.snapshot().state, 1);
    }

    #[test]
    fn a_deadline_cut_counts_while_the_provider_has_answered_nobody_since() {
        let breaker = ProviderBreaker::with_policy("test provider", 2, Duration::ZERO);
        let answered = breaker.admit().unwrap();
        breaker.record(answered, true);
        std::thread::sleep(Duration::from_millis(2));
        for _ in 0..2 {
            let attempt = breaker.admit().unwrap();
            breaker.record_failure(attempt, Instant::now(), AttemptFailure::CutByOurDeadline);
        }
        assert_eq!(breaker.snapshot().state, 1);
    }

    #[test]
    fn a_deadline_cut_is_released_when_the_provider_answered_meanwhile() {
        let breaker = ProviderBreaker::with_policy("test provider", 1, Duration::ZERO);
        let waiting_since = Instant::now();
        let cut = breaker.admit().unwrap();
        let answered = breaker.admit().unwrap();
        breaker.record(answered, true);
        breaker.record_failure(cut, waiting_since, AttemptFailure::CutByOurDeadline);
        assert_eq!(breaker.snapshot().state, 0);

        let cut = breaker.admit().unwrap();
        *breaker.0.last_answer.lock() = Some(waiting_since);
        breaker.record_failure(cut, waiting_since, AttemptFailure::CutByOurDeadline);
        assert_eq!(
            breaker.snapshot().state,
            0,
            "an answer at the very instant the wait began"
        );
    }

    #[test]
    fn a_probe_the_provider_rejects_hands_the_slot_to_one_next_probe() {
        let breaker = ProviderBreaker::with_policy("test provider", 1, Duration::ZERO);
        let opener = breaker.admit().unwrap();
        breaker.record(opener, false);
        let probe = breaker.admit().unwrap();
        assert!(matches!(probe, Admission::Probe(_)));

        breaker.record_failure(probe, Instant::now(), AttemptFailure::RejectedThisInput);
        let snapshot = breaker.snapshot();
        assert_eq!(snapshot.state, 2);
        assert_eq!(snapshot.opened_total, 1);

        let next = breaker.admit().unwrap();
        assert!(matches!(next, Admission::Probe(_)));
        assert!(breaker.admit().is_err(), "one probe at a time");
        breaker.record(next, false);
        assert_eq!(breaker.snapshot().opened_total, 2);
    }

    #[test]
    fn a_probe_cut_by_our_deadline_stays_out_of_a_breaker_an_answer_closed_meanwhile() {
        let breaker = ProviderBreaker::with_policy("test provider", 1, Duration::ZERO);
        let stale_normal = breaker.admit().unwrap();
        let opener = breaker.admit().unwrap();
        breaker.record(opener, false);
        let waiting_since = Instant::now();
        let probe = breaker.admit().unwrap();
        breaker.record(stale_normal, true);

        breaker.record_failure(probe, waiting_since, AttemptFailure::CutByOurDeadline);
        let snapshot = breaker.snapshot();
        assert_eq!(snapshot.state, 0);
        assert_eq!(snapshot.opened_total, 1);
    }

    #[test]
    fn a_probe_cut_by_our_deadline_reopens_when_nobody_was_answered() {
        let breaker = ProviderBreaker::with_policy("test provider", 1, Duration::ZERO);
        let opener = breaker.admit().unwrap();
        breaker.record(opener, false);
        let probe = breaker.admit().unwrap();
        breaker.record_failure(probe, Instant::now(), AttemptFailure::CutByOurDeadline);
        let snapshot = breaker.snapshot();
        assert_eq!(snapshot.state, 1);
        assert_eq!(snapshot.opened_total, 2);
    }
}
