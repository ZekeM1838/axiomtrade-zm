//! Attribution: from "an order was sent" to "the chain says what happened".
//!
//! Between submit and attribution, real money is exposed with **no computable
//! stop level**, so this path has hard bounds:
//!
//! - poll the chain every **2 s** while anything is pending,
//! - give up after **45 s** from submit,
//! - allow **no new entries** while anything is pending (one unknown exposure
//!   at a time — enforced in [`super::rails`]),
//! - **2 consecutive** unattributed events trip the kill switch.
//!
//! The breaker exists because, if the relay cannot report signatures,
//! attribution failure may be the common case rather than the rare one.
//! Flatten-and-continue would then burn a full round trip per trade until the
//! capital was gone, silently.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AttributionParams {
    pub window_ms: i64,
    pub poll_ms: i64,
    pub breaker_strikes: u32,
}

impl Default for AttributionParams {
    fn default() -> Self {
        Self { window_ms: 45_000, poll_ms: 2_000, breaker_strikes: 2 }
    }
}

/// Which leg is waiting. The two legs fail differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leg {
    Entry,
    Exit,
}

/// What to do when the window elapses with nothing attributed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnattributedAction {
    /// An entry that cannot be attributed may or may not hold tokens, and has
    /// no cost basis either way. Flatten whatever the chain says is held.
    FlattenEntry,
    /// An exit that cannot be attributed must **never be re-submitted**: the
    /// original sell may have landed, and a second one would sell tokens that
    /// are no longer held. Read the on-chain balance, set `tokens_held` to it,
    /// recompute realized PnL from the balance delta, and alert.
    ReconcileExitFromChain,
}

impl Leg {
    pub fn on_unattributed(&self) -> UnattributedAction {
        match self {
            Leg::Entry => UnattributedAction::FlattenEntry,
            Leg::Exit => UnattributedAction::ReconcileExitFromChain,
        }
    }
}

/// One order waiting for the chain.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingAttribution {
    pub leg: Leg,
    pub submitted_ms: i64,
    pub last_poll_ms: Option<i64>,
}

impl PendingAttribution {
    pub fn new(leg: Leg, submitted_ms: i64) -> Self {
        Self { leg, submitted_ms, last_poll_ms: None }
    }

    pub fn deadline_ms(&self, p: &AttributionParams) -> i64 {
        self.submitted_ms + p.window_ms
    }

    /// True once the window has fully elapsed. The boundary instant itself
    /// still counts as inside the window, so a poll landing exactly at 45 s
    /// gets its chance.
    pub fn expired(&self, now_ms: i64, p: &AttributionParams) -> bool {
        now_ms > self.deadline_ms(p)
    }

    /// A chain poll is due: first poll one cadence after submit, then every
    /// cadence after the previous poll.
    pub fn poll_due(&self, now_ms: i64, p: &AttributionParams) -> bool {
        let from = self.last_poll_ms.unwrap_or(self.submitted_ms);
        now_ms - from >= p.poll_ms
    }

    pub fn mark_polled(&mut self, now_ms: i64) {
        self.last_poll_ms = Some(now_ms);
    }
}

/// Two-strike breaker over **consecutive** unattributed events, both legs.
///
/// An exit that fails to attribute is as much evidence that attribution is
/// broken as an entry that does, so both count. Any successful attribution in
/// between resets the count: the claim is "attribution is failing now", not
/// "attribution has ever failed".
///
/// Once tripped it stays tripped until an operator resets it. The trip also
/// writes the kill-switch sentinel (done by the caller), so a restart does not
/// quietly clear it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AttributionBreaker {
    consecutive: u32,
    tripped: bool,
}

impl AttributionBreaker {
    pub fn record_attributed(&mut self) {
        if !self.tripped {
            self.consecutive = 0;
        }
    }

    /// Returns `true` exactly once: on the event that trips it.
    pub fn record_unattributed(&mut self, p: &AttributionParams) -> bool {
        self.consecutive += 1;
        if !self.tripped && self.consecutive >= p.breaker_strikes {
            self.tripped = true;
            return true;
        }
        false
    }

    pub fn is_tripped(&self) -> bool {
        self.tripped
    }

    pub fn consecutive(&self) -> u32 {
        self.consecutive
    }

    /// Operator action only. Never called by the trading loop.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: AttributionParams = AttributionParams { window_ms: 45_000, poll_ms: 2_000, breaker_strikes: 2 };

    #[test]
    fn window_is_45s_from_submit_inclusive() {
        let a = PendingAttribution::new(Leg::Entry, 1_000);
        assert!(!a.expired(46_000, &P), "the 45 s boundary is still inside the window");
        assert!(a.expired(46_001, &P));
    }

    #[test]
    fn polls_every_2s_measured_from_the_last_poll() {
        let mut a = PendingAttribution::new(Leg::Entry, 0);
        assert!(!a.poll_due(1_999, &P));
        assert!(a.poll_due(2_000, &P));
        a.mark_polled(2_500); // a slow poll shifts the cadence rather than bunching
        assert!(!a.poll_due(4_000, &P));
        assert!(a.poll_due(4_500, &P));
    }

    #[test]
    fn an_unattributed_exit_is_never_resubmitted() {
        assert_eq!(Leg::Entry.on_unattributed(), UnattributedAction::FlattenEntry);
        assert_eq!(Leg::Exit.on_unattributed(), UnattributedAction::ReconcileExitFromChain);
    }

    #[test]
    fn breaker_trips_on_the_second_consecutive_strike_and_reports_it_once() {
        let mut b = AttributionBreaker::default();
        assert!(!b.record_unattributed(&P));
        assert!(!b.is_tripped());
        assert!(b.record_unattributed(&P), "second consecutive strike trips");
        assert!(b.is_tripped());
        assert!(!b.record_unattributed(&P), "already tripped: do not re-announce");
        assert!(b.is_tripped());
    }

    #[test]
    fn a_success_between_failures_resets_the_count() {
        let mut b = AttributionBreaker::default();
        b.record_unattributed(&P);
        b.record_attributed();
        assert!(!b.record_unattributed(&P), "not consecutive: must not trip");
        assert_eq!(b.consecutive(), 1);
    }

    #[test]
    fn a_success_after_tripping_does_not_untrip() {
        let mut b = AttributionBreaker::default();
        b.record_unattributed(&P);
        b.record_unattributed(&P);
        b.record_attributed();
        assert!(b.is_tripped(), "only an operator resets a tripped breaker");
        b.reset();
        assert!(!b.is_tripped());
        assert_eq!(b.consecutive(), 0);
    }
}
