//! Liveness rails: can the bot still see the price, and is it still running?
//!
//! Two different failures, both top severity because both leave a position
//! with no enforceable stop:
//!
//! - **`StaleMark`** — the bot is running but blind. The feed died, is
//!   delivering old prints, or the mark has not been refreshed in 10 s. The
//!   hard stop and trailing stop are unenforceable, so the position exits at
//!   market. Holding it because the feed broke inverts the rail.
//! - **`StallDetected`** — the bot is alive but stuck: a deadlock, an await
//!   that never resolves, a wedged browser. The main loop stops ticking while
//!   a position is open.
//!
//! # What "stale" means here
//!
//! A mark is the last print's price. On a constant-product pool the price
//! moves only when someone trades, so **a quiet pair's last print is still its
//! current price** — provided the feed is alive and would have delivered a
//! print had one happened. Age of the last print alone therefore cannot tell
//! "feed broke" from "nobody traded".
//!
//! The mark is refreshed by either a print or an independent confirmation
//! ([`MarkMonitor::on_confirm_ok`]). **With no confirmation source wired, a
//! pair that goes 10 s without a print is Stale and exits** — which is the
//! approved design's rule, unchanged. The confirmation hook is how that rule
//! can later stop force-exiting quiet-but-healthy tokens, once a source has
//! been verified. It never loosens anything by itself.
//!
//! Every age is measured on the LOCAL clock (`recv_ms`). The server
//! timestamp on each print is used for one thing only: detecting prints that
//! arrive late ([`FeedClock::on_print`]), which is a frozen or backlogged feed
//! that a local-only clock would read as healthy.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicI64, Ordering};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LivenessParams {
    /// No frame from ANY room for this long: the connection is dead.
    /// `sol-slot` alone ticks several times a second, so this is never a
    /// quiet market.
    pub feed_silence_ms: i64,
    /// Mark not refreshed (print or confirmation) for this long: stale.
    pub mark_max_age_ms: i64,
    /// A print delivered this long after it happened, beyond the baseline
    /// clock offset: the feed is backlogged or replaying.
    pub max_delivery_lag_ms: i64,
    /// Ask for an independent confirmation once the mark is this old, and at
    /// most this often. Three attempts fit inside `mark_max_age_ms`.
    pub confirm_after_ms: i64,
    /// Consecutive confirmation failures that make the mark stale on their
    /// own, before the age limit is reached.
    pub max_confirm_failures: u32,
    /// Main loop quiet this long with any exposure: `StallDetected`.
    pub stall_threshold_ms: i64,
    /// How often the supervisor task checks the main-loop tick.
    pub stall_check_interval_ms: i64,
    /// A flatten that has not finished in this long escalates to
    /// `CannotExit` with manual instructions. **NEW provisional:** the design
    /// requires a hard timeout without fixing its value. A browser sell takes
    /// seconds; 20 s is several of them.
    pub flatten_timeout_ms: i64,
}

impl Default for LivenessParams {
    fn default() -> Self {
        Self {
            feed_silence_ms: 10_000,
            mark_max_age_ms: 10_000,
            max_delivery_lag_ms: 10_000,
            confirm_after_ms: 3_000,
            max_confirm_failures: 3,
            stall_threshold_ms: 30_000,
            stall_check_interval_ms: 10_000,
            flatten_timeout_ms: 20_000,
        }
    }
}

/// Connection-level clock: when did any frame last arrive, and what is the
/// normal offset between Axiom's clock and ours?
#[derive(Debug, Clone)]
pub struct FeedClock {
    last_frame_recv_ms: Option<i64>,
    /// `recv_ms - event_ms` for recent prints. The minimum over the window is
    /// the baseline: clock skew plus the fastest delivery seen. Measured at
    /// −53 ms median in capture, because the local clock trails Axiom's.
    offsets: VecDeque<i64>,
    window: usize,
}

impl Default for FeedClock {
    fn default() -> Self {
        Self::new(256)
    }
}

impl FeedClock {
    pub fn new(window: usize) -> Self {
        Self { last_frame_recv_ms: None, offsets: VecDeque::with_capacity(window), window: window.max(1) }
    }

    /// Any frame, any room. This is the liveness heartbeat.
    pub fn on_frame(&mut self, recv_ms: i64) {
        self.last_frame_recv_ms = Some(self.last_frame_recv_ms.map_or(recv_ms, |t| t.max(recv_ms)));
    }

    /// A trade print. Returns its delivery lag beyond the baseline offset,
    /// always `>= 0`.
    ///
    /// The baseline is a windowed minimum, so a clock step (NTP) ages out of
    /// the window instead of poisoning the baseline forever.
    pub fn on_print(&mut self, recv_ms: i64, event_ms: i64) -> i64 {
        self.on_frame(recv_ms);
        let offset = recv_ms - event_ms;
        if self.offsets.len() == self.window {
            self.offsets.pop_front();
        }
        self.offsets.push_back(offset);
        offset - self.baseline_offset().unwrap_or(offset)
    }

    pub fn baseline_offset(&self) -> Option<i64> {
        self.offsets.iter().copied().min()
    }

    /// How long since any frame arrived. `None` before the first frame.
    pub fn silent_ms(&self, now_ms: i64) -> Option<i64> {
        self.last_frame_recv_ms.map(|t| now_ms - t)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StaleReason {
    /// No price has ever been seen for this pair.
    NoMarkYet,
    /// The last price was not a finite positive number.
    InvalidPrice,
    FeedSilent { silent_ms: i64 },
    /// The feed never delivered a frame at all.
    FeedNeverSeen,
    DeliveryLag { lag_ms: i64 },
    ConfirmFailures { consecutive: u32 },
    /// Neither a print nor a confirmation within the age limit.
    Unrefreshed { age_ms: i64 },
}

impl StaleReason {
    pub fn describe(&self) -> String {
        match self {
            StaleReason::NoMarkYet => "no mark yet".into(),
            StaleReason::InvalidPrice => "last price not a finite positive number".into(),
            StaleReason::FeedSilent { silent_ms } => format!("feed silent {}s", silent_ms / 1000),
            StaleReason::FeedNeverSeen => "feed never delivered a frame".into(),
            StaleReason::DeliveryLag { lag_ms } => format!("prints arriving {}s late", lag_ms / 1000),
            StaleReason::ConfirmFailures { consecutive } => {
                format!("{consecutive} consecutive confirmations failed")
            }
            StaleReason::Unrefreshed { age_ms } => format!("no mark {}s", age_ms / 1000),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MarkHealth {
    /// `price_sol` is SOL per whole token. `age_ms` is local time since the
    /// mark was last refreshed.
    Fresh { price_sol: f64, age_ms: i64 },
    Stale(StaleReason),
}

impl MarkHealth {
    pub fn price(&self) -> Option<f64> {
        match self {
            MarkHealth::Fresh { price_sol, .. } => Some(*price_sol),
            MarkHealth::Stale(_) => None,
        }
    }
}

/// Mark state for one held pair.
#[derive(Debug, Clone, Default)]
pub struct MarkMonitor {
    price_sol: Option<f64>,
    invalid: bool,
    last_print_event_ms: Option<i64>,
    last_print_lag_ms: Option<i64>,
    /// Local time the mark was last refreshed by a print or a confirmation.
    refreshed_ms: Option<i64>,
    last_confirm_attempt_ms: Option<i64>,
    confirm_failures: u32,
}

impl MarkMonitor {
    /// A trade print for this pair. `lag_ms` comes from [`FeedClock::on_print`].
    ///
    /// A print older than the one already held does not move the price — a
    /// late or replayed print must not rewind the mark — but it does count
    /// as evidence the feed is alive, and its lag is recorded.
    pub fn on_print(&mut self, price_sol: f64, recv_ms: i64, event_ms: i64, lag_ms: i64) {
        self.last_print_lag_ms = Some(lag_ms);
        if self.last_print_event_ms.is_some_and(|last| event_ms < last) {
            return;
        }
        self.last_print_event_ms = Some(event_ms);
        self.refreshed_ms = Some(self.refreshed_ms.map_or(recv_ms, |t| t.max(recv_ms)));
        if price_sol.is_finite() && price_sol > 0.0 {
            self.price_sol = Some(price_sol);
            self.invalid = false;
        } else {
            self.invalid = true;
        }
    }

    /// An independent source confirmed the pair's state at `recv_ms`. It may
    /// carry a price; if it does not, it confirms the current one.
    pub fn on_confirm_ok(&mut self, price_sol: Option<f64>, recv_ms: i64) {
        self.confirm_failures = 0;
        self.last_print_lag_ms = None;
        self.refreshed_ms = Some(self.refreshed_ms.map_or(recv_ms, |t| t.max(recv_ms)));
        match price_sol {
            Some(p) if p.is_finite() && p > 0.0 => {
                self.price_sol = Some(p);
                self.invalid = false;
            }
            Some(_) => self.invalid = true,
            None => {}
        }
    }

    pub fn on_confirm_attempt(&mut self, now_ms: i64) {
        self.last_confirm_attempt_ms = Some(now_ms);
    }

    pub fn on_confirm_failed(&mut self) {
        self.confirm_failures += 1;
    }

    /// Whether the loop should ask the confirmation source now.
    pub fn confirm_due(&self, now_ms: i64, p: &LivenessParams) -> bool {
        let mark_old = self.refreshed_ms.is_none_or(|t| now_ms - t >= p.confirm_after_ms);
        let not_recently_asked =
            self.last_confirm_attempt_ms.is_none_or(|t| now_ms - t >= p.confirm_after_ms);
        mark_old && not_recently_asked
    }

    pub fn price(&self) -> Option<f64> {
        self.price_sol
    }

    /// The verdict every exit rule reads. Checks run in severity order and
    /// the first failure is reported.
    pub fn health(&self, feed: &FeedClock, now_ms: i64, p: &LivenessParams) -> MarkHealth {
        let Some(price_sol) = self.price_sol else {
            return MarkHealth::Stale(StaleReason::NoMarkYet);
        };
        if self.invalid {
            return MarkHealth::Stale(StaleReason::InvalidPrice);
        }
        match feed.silent_ms(now_ms) {
            None => return MarkHealth::Stale(StaleReason::FeedNeverSeen),
            Some(s) if s > p.feed_silence_ms => {
                return MarkHealth::Stale(StaleReason::FeedSilent { silent_ms: s });
            }
            _ => {}
        }
        if let Some(lag) = self.last_print_lag_ms {
            if lag > p.max_delivery_lag_ms {
                return MarkHealth::Stale(StaleReason::DeliveryLag { lag_ms: lag });
            }
        }
        if self.confirm_failures >= p.max_confirm_failures {
            return MarkHealth::Stale(StaleReason::ConfirmFailures { consecutive: self.confirm_failures });
        }
        let age_ms = self.refreshed_ms.map_or(i64::MAX, |t| now_ms - t);
        if age_ms > p.mark_max_age_ms {
            return MarkHealth::Stale(StaleReason::Unrefreshed { age_ms });
        }
        MarkHealth::Fresh { price_sol, age_ms }
    }
}

/// Main-loop heartbeat, shared between the loop and the supervisor task.
///
/// An atomic rather than a lock: the supervisor must be able to read it while
/// the main loop is wedged, including wedged holding a lock.
#[derive(Debug)]
pub struct StallClock(AtomicI64);

impl StallClock {
    pub fn new(now_ms: i64) -> Self {
        Self(AtomicI64::new(now_ms))
    }

    /// Called once per main-loop iteration.
    pub fn tick(&self, now_ms: i64) {
        self.0.fetch_max(now_ms, Ordering::Relaxed);
    }

    pub fn last_tick_ms(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// `Some(quiet_ms)` when the loop has not ticked within the threshold while
/// real money is exposed. Never fires when flat: a stuck loop with nothing at
/// risk is an inconvenience, not an emergency.
pub fn check_stall(last_tick_ms: i64, now_ms: i64, exposed: bool, p: &LivenessParams) -> Option<i64> {
    let quiet = now_ms - last_tick_ms;
    (exposed && quiet > p.stall_threshold_ms).then_some(quiet)
}

/// A flatten attempt with a hard deadline.
///
/// The stall detector flattens through the browser, and a wedged browser is
/// one of the causes of a stall. If the flatten blocks on it, only the alarm
/// can still help — so after the timeout the alarm escalates to `CannotExit`,
/// carrying what the operator needs to exit by hand.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlattenDeadline {
    pub started_ms: i64,
    pub timeout_ms: i64,
}

impl FlattenDeadline {
    pub fn start(now_ms: i64, p: &LivenessParams) -> Self {
        Self { started_ms: now_ms, timeout_ms: p.flatten_timeout_ms }
    }

    pub fn escalate(&self, now_ms: i64) -> bool {
        now_ms - self.started_ms > self.timeout_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: LivenessParams = LivenessParams {
        feed_silence_ms: 10_000,
        mark_max_age_ms: 10_000,
        max_delivery_lag_ms: 10_000,
        confirm_after_ms: 3_000,
        max_confirm_failures: 3,
        stall_threshold_ms: 30_000,
        stall_check_interval_ms: 10_000,
        flatten_timeout_ms: 20_000,
    };

    const T0: i64 = 1_789_953_000_000;
    /// Local clock trails Axiom's by ~53 ms, as captured.
    const SKEW: i64 = -53;

    fn live_feed_at(t: i64) -> FeedClock {
        let mut f = FeedClock::default();
        f.on_frame(t);
        f
    }

    fn print(m: &mut MarkMonitor, f: &mut FeedClock, price: f64, event: i64) {
        let recv = event + SKEW;
        let lag = f.on_print(recv, event);
        m.on_print(price, recv, event, lag);
    }

    #[test]
    fn fresh_print_on_a_live_feed_is_fresh() {
        let (mut m, mut f) = (MarkMonitor::default(), FeedClock::default());
        print(&mut m, &mut f, 1e-6, T0);
        match m.health(&f, T0 + 1_000, &P) {
            MarkHealth::Fresh { price_sol, age_ms } => {
                assert_eq!(price_sol, 1e-6);
                assert_eq!(age_ms, 1_000 - SKEW);
            }
            other => panic!("expected Fresh, got {other:?}"),
        }
    }

    #[test]
    fn no_price_is_stale_not_zero() {
        let m = MarkMonitor::default();
        assert_eq!(m.health(&live_feed_at(T0), T0, &P), MarkHealth::Stale(StaleReason::NoMarkYet));
    }

    /// The approved design's rule, which must hold with no confirmation
    /// source wired: 10 s without a print is stale even on a live feed.
    #[test]
    fn quiet_pair_with_no_confirmation_goes_stale_at_10s() {
        let (mut m, mut f) = (MarkMonitor::default(), FeedClock::default());
        print(&mut m, &mut f, 1e-6, T0);
        // The connection stays alive: sol-slot keeps ticking.
        for s in 1..=11 {
            f.on_frame(T0 + s * 1_000);
        }
        let at_10 = T0 + SKEW + 10_000;
        assert!(matches!(m.health(&f, at_10, &P), MarkHealth::Fresh { .. }), "10 s itself is inside");
        assert!(matches!(
            m.health(&f, at_10 + 1, &P),
            MarkHealth::Stale(StaleReason::Unrefreshed { .. })
        ));
    }

    /// A confirmation refreshes a quiet pair's mark. This is the hook that
    /// stops quiet-but-healthy tokens being force-exited, once wired.
    #[test]
    fn confirmation_keeps_a_quiet_pair_fresh() {
        let (mut m, mut f) = (MarkMonitor::default(), FeedClock::default());
        print(&mut m, &mut f, 1e-6, T0);
        for s in 1..=25 {
            f.on_frame(T0 + s * 1_000);
            if m.confirm_due(T0 + s * 1_000, &P) {
                m.on_confirm_attempt(T0 + s * 1_000);
                m.on_confirm_ok(None, T0 + s * 1_000);
            }
        }
        assert!(matches!(m.health(&f, T0 + 25_000, &P), MarkHealth::Fresh { price_sol, .. } if price_sol == 1e-6));
    }

    #[test]
    fn three_failed_confirmations_are_stale_before_the_age_limit() {
        let (mut m, mut f) = (MarkMonitor::default(), FeedClock::default());
        print(&mut m, &mut f, 1e-6, T0);
        f.on_frame(T0 + 7_000);
        for _ in 0..3 {
            m.on_confirm_failed();
        }
        assert_eq!(
            m.health(&f, T0 + 7_000, &P),
            MarkHealth::Stale(StaleReason::ConfirmFailures { consecutive: 3 })
        );
        m.on_confirm_ok(None, T0 + 7_500);
        assert!(matches!(m.health(&f, T0 + 7_500, &P), MarkHealth::Fresh { .. }), "a success resets the count");
    }

    #[test]
    fn dead_connection_is_stale_even_with_a_recent_price() {
        let (mut m, mut f) = (MarkMonitor::default(), FeedClock::default());
        print(&mut m, &mut f, 1e-6, T0);
        m.on_confirm_ok(None, T0 + 9_000); // mark itself is recent
        assert!(matches!(
            m.health(&f, T0 + 10_500, &P),
            MarkHealth::Stale(StaleReason::FeedSilent { .. })
        ));
    }

    #[test]
    fn feed_that_never_delivered_is_stale() {
        let mut m = MarkMonitor::default();
        m.on_confirm_ok(Some(1e-6), T0);
        assert_eq!(
            m.health(&FeedClock::default(), T0, &P),
            MarkHealth::Stale(StaleReason::FeedNeverSeen)
        );
    }

    /// This is what the per-print server timestamp is for: a backlogged feed
    /// delivers prints on time by the local clock, but they happened long ago.
    #[test]
    fn late_prints_are_detected_against_the_baseline_offset() {
        let (mut m, mut f) = (MarkMonitor::default(), FeedClock::default());
        for i in 0..20 {
            print(&mut m, &mut f, 1e-6, T0 + i * 500);
        }
        assert_eq!(f.baseline_offset(), Some(SKEW));

        // A print that happened 15 s before it arrived.
        let event = T0 + 20_000;
        let recv = event + SKEW + 15_000;
        let lag = f.on_print(recv, event);
        assert_eq!(lag, 15_000);
        m.on_print(1.1e-6, recv, event, lag);
        assert!(matches!(
            m.health(&f, recv, &P),
            MarkHealth::Stale(StaleReason::DeliveryLag { lag_ms: 15_000 })
        ));

        // Prompt delivery resumes: healthy again.
        let (recv2, event2) = (recv + 500, recv + 500 - SKEW);
        let lag = f.on_print(recv2, event2);
        assert_eq!(lag, 0);
        m.on_print(1.1e-6, recv2, event2, lag);
        assert!(matches!(m.health(&f, recv2 + 100, &P), MarkHealth::Fresh { .. }));
    }

    #[test]
    fn an_old_print_arriving_late_does_not_rewind_the_mark() {
        let (mut m, mut f) = (MarkMonitor::default(), FeedClock::default());
        print(&mut m, &mut f, 2e-6, T0 + 5_000);
        let lag = f.on_print(T0 + 6_000, T0 + 1_000);
        m.on_print(1e-6, T0 + 6_000, T0 + 1_000, lag);
        assert_eq!(m.price(), Some(2e-6), "an older print must not overwrite a newer mark");
    }

    #[test]
    fn non_finite_or_non_positive_price_is_stale_until_a_good_one() {
        let (mut m, mut f) = (MarkMonitor::default(), FeedClock::default());
        print(&mut m, &mut f, 1e-6, T0);
        print(&mut m, &mut f, f64::NAN, T0 + 100);
        assert_eq!(m.health(&f, T0 + 200, &P), MarkHealth::Stale(StaleReason::InvalidPrice));
        print(&mut m, &mut f, 0.0, T0 + 300);
        assert_eq!(m.health(&f, T0 + 400, &P), MarkHealth::Stale(StaleReason::InvalidPrice));
        print(&mut m, &mut f, 1.2e-6, T0 + 500);
        assert!(matches!(m.health(&f, T0 + 600, &P), MarkHealth::Fresh { price_sol, .. } if price_sol == 1.2e-6));
    }

    #[test]
    fn confirmation_is_rate_limited() {
        let (mut m, mut f) = (MarkMonitor::default(), FeedClock::default());
        print(&mut m, &mut f, 1e-6, T0);
        let t = T0 + SKEW;
        assert!(!m.confirm_due(t + 2_999, &P), "mark still young");
        assert!(m.confirm_due(t + 3_000, &P));
        m.on_confirm_attempt(t + 3_000);
        m.on_confirm_failed();
        assert!(!m.confirm_due(t + 4_000, &P), "just asked");
        assert!(m.confirm_due(t + 6_000, &P));
    }

    #[test]
    fn baseline_is_windowed_so_a_clock_step_ages_out() {
        let mut f = FeedClock::new(4);
        f.on_print(1_000 - 500, 1_000); // an early outlier: local clock 500 ms behind
        for i in 1..=4 {
            f.on_print(1_000 + i * 100 + 10, 1_000 + i * 100);
        }
        assert_eq!(f.baseline_offset(), Some(10), "the outlier left the window");
    }

    #[test]
    fn stall_fires_only_with_exposure_and_only_past_the_threshold() {
        let c = StallClock::new(T0);
        c.tick(T0 + 1_000);
        let last = c.last_tick_ms();
        assert_eq!(check_stall(last, last + 30_000, true, &P), None, "30 s itself is inside");
        assert_eq!(check_stall(last, last + 30_001, true, &P), Some(30_001));
        assert_eq!(check_stall(last, last + 600_000, false, &P), None, "never fires when flat");
    }

    #[test]
    fn stall_clock_never_moves_backwards() {
        let c = StallClock::new(T0);
        c.tick(T0 + 5_000);
        c.tick(T0 + 1_000); // a clock step backwards must not age the heartbeat
        assert_eq!(c.last_tick_ms(), T0 + 5_000);
    }

    #[test]
    fn flatten_escalates_to_cannot_exit_after_its_timeout() {
        let d = FlattenDeadline::start(T0, &P);
        assert!(!d.escalate(T0 + 20_000));
        assert!(d.escalate(T0 + 20_001));
    }
}
