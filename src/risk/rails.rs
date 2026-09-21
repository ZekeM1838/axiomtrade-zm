//! Entry permission, slot accounting, the daily loss cap, and forced exits.
//!
//! [`Rails`] answers one question for entries — "may anything open right
//! now?" — and [`forced_exits`] answers one for positions — "must this close
//! right now, regardless of strategy?". Neither places an order.
//!
//! # Reserve-then-place
//!
//! `max concurrent` and "one pending attribution" are enforced by taking a
//! slot **before** the order is placed, not by checking a count and then
//! acting. Check-then-act lets two candidates both see "2 of 3 open" and both
//! enter. [`Rails::admit`] returns a [`Reservation`] that already occupies the
//! slot; it is consumed by [`Rails::entry_submitted`] or [`Rails::release`].
//!
//! # What a stopped trade really costs
//!
//! The design priced the hard stop at "0.0625 SOL per stopped trade" (25% of
//! the 0.25 clip). The stop is measured on the mark against average cost, and
//! average cost already includes the entry fee; the exit leg then pays its
//! own fee and Jito tip on top. [`stop_loss_budget_lamports`] prices the
//! whole thing: **~0.0765 SOL at the 0.25 clip, before exit price impact and
//! before any gap past the trigger**. The daily cap is enforced against that
//! number, not the optimistic one.

use super::attribution::{AttributionBreaker, AttributionParams, Leg, PendingAttribution, UnattributedAction};
use super::kill::KillState;
use super::liveness::{MarkHealth, StaleReason};
use crate::cost::{lamports_to_sol, sol_to_lamports, CostModel, Side};
use crate::journal::PositionState;
use std::collections::BTreeSet;

pub const MS_PER_DAY: i64 = 86_400_000;

/// Days since the Unix epoch, UTC. The daily cap resets when this changes.
pub fn utc_day(ms: i64) -> i64 {
    ms.div_euclid(MS_PER_DAY)
}

// ── Parameters ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct RiskParams {
    pub clip_lamports: u64,
    pub max_position_lamports: u64,
    pub max_concurrent: usize,
    /// `0.25` == stop at 25% below average cost.
    pub hard_stop_fraction: f64,
    pub daily_loss_cap_lamports: u64,
    pub max_hold_ms: i64,
}

impl Default for RiskParams {
    fn default() -> Self {
        Self {
            clip_lamports: sol_to_lamports(0.25),
            max_position_lamports: sol_to_lamports(0.25),
            max_concurrent: 3,
            hard_stop_fraction: 0.25,
            daily_loss_cap_lamports: sol_to_lamports(1.5),
            max_hold_ms: 30 * 60_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ParamError {
    #[error("{key}={value:?} is not a number. Refusing to guess a risk parameter.")]
    NotANumber { key: &'static str, value: String },
    #[error("{key}={value} is out of range: {why}")]
    OutOfRange { key: &'static str, value: String, why: &'static str },
}

impl RiskParams {
    /// Read from the environment. See [`Self::from_lookup`].
    pub fn from_env() -> Result<Self, ParamError> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// Build from key lookups: `CLIP_SIZE_SOL`, `MAX_POSITION_SOL` (defaults
    /// to the clip), `MAX_CONCURRENT_POSITIONS`, `HARD_STOP_PCT`,
    /// `DAILY_LOSS_CAP_SOL`, `MAX_HOLD_SECONDS`.
    ///
    /// A missing key takes the design default. A **malformed** key is an
    /// error, never a silent fallback: `HARD_STOP_PCT=2O` must stop the bot,
    /// not quietly run with whatever the default happens to be.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, ParamError> {
        let read = |key: &'static str| -> Option<String> {
            get(key).map(|v| v.trim().trim_matches('"').to_string()).filter(|v| !v.is_empty())
        };
        let float = |key: &'static str| -> Result<Option<f64>, ParamError> {
            match read(key) {
                None => Ok(None),
                Some(v) => match v.parse::<f64>() {
                    Ok(x) if x.is_finite() => Ok(Some(x)),
                    _ => Err(ParamError::NotANumber { key, value: v }),
                },
            }
        };
        let int = |key: &'static str| -> Result<Option<i64>, ParamError> {
            match read(key) {
                None => Ok(None),
                Some(v) => v.parse::<i64>().map(Some).map_err(|_| ParamError::NotANumber { key, value: v }),
            }
        };

        let d = Self::default();
        let clip_lamports = float("CLIP_SIZE_SOL")?.map_or(d.clip_lamports, sol_to_lamports_checked);
        let params = Self {
            clip_lamports,
            max_position_lamports: float("MAX_POSITION_SOL")?.map_or(clip_lamports, sol_to_lamports_checked),
            max_concurrent: match int("MAX_CONCURRENT_POSITIONS")? {
                None => d.max_concurrent,
                Some(n) if (1..=10).contains(&n) => n as usize,
                Some(n) => {
                    return Err(ParamError::OutOfRange {
                        key: "MAX_CONCURRENT_POSITIONS",
                        value: n.to_string(),
                        why: "must be 1..=10",
                    });
                }
            },
            hard_stop_fraction: float("HARD_STOP_PCT")?.map_or(d.hard_stop_fraction, |pct| pct / 100.0),
            daily_loss_cap_lamports: float("DAILY_LOSS_CAP_SOL")?
                .map_or(d.daily_loss_cap_lamports, sol_to_lamports_checked),
            max_hold_ms: int("MAX_HOLD_SECONDS")?.map_or(d.max_hold_ms, |s| s.saturating_mul(1_000)),
        };
        params.validate(&CostModel::default())?;
        Ok(params)
    }

    /// Structural sanity. Every bound here exists to catch a typo that would
    /// otherwise run with real money.
    pub fn validate(&self, cost: &CostModel) -> Result<(), ParamError> {
        let sol = |l: u64| format!("{} SOL", lamports_to_sol(l));
        if self.clip_lamports == 0 {
            return Err(ParamError::OutOfRange { key: "CLIP_SIZE_SOL", value: sol(0), why: "must be > 0" });
        }
        if self.clip_lamports > self.max_position_lamports {
            return Err(ParamError::OutOfRange {
                key: "CLIP_SIZE_SOL",
                value: sol(self.clip_lamports),
                why: "exceeds MAX_POSITION_SOL",
            });
        }
        if !(self.hard_stop_fraction > 0.0 && self.hard_stop_fraction <= 0.5) {
            return Err(ParamError::OutOfRange {
                key: "HARD_STOP_PCT",
                value: format!("{}", self.hard_stop_fraction * 100.0),
                why: "must be in (0, 50]; a wider stop is not a stop",
            });
        }
        if !(self.max_hold_ms > 0 && self.max_hold_ms <= MS_PER_DAY) {
            return Err(ParamError::OutOfRange {
                key: "MAX_HOLD_SECONDS",
                value: format!("{}", self.max_hold_ms / 1_000),
                why: "must be in (0, 86400]",
            });
        }
        let budget = self.stop_loss_budget_lamports(cost);
        if self.daily_loss_cap_lamports < budget {
            return Err(ParamError::OutOfRange {
                key: "DAILY_LOSS_CAP_SOL",
                value: sol(self.daily_loss_cap_lamports),
                why: "smaller than one stopped trade, so no entry could ever be admitted",
            });
        }
        Ok(())
    }

    /// Full cost of one max-size position that is stopped out.
    pub fn stop_loss_budget_lamports(&self, cost: &CostModel) -> u64 {
        stop_loss_budget_lamports(cost, self.max_position_lamports, self.hard_stop_fraction)
    }
}

fn sol_to_lamports_checked(sol: f64) -> u64 {
    if sol <= 0.0 { 0 } else { sol_to_lamports(sol) }
}

/// Loss on a position of `notional` that is stopped out at `stop_fraction`
/// below average cost, entry fee to exit fee inclusive.
///
/// Excludes exit price impact and slippage past the trigger, so this is a
/// floor on what a stopped trade costs, not a ceiling.
pub fn stop_loss_budget_lamports(cost: &CostModel, notional: u64, stop_fraction: f64) -> u64 {
    let basis = notional + cost.side_cost_lamports(notional, Side::Buy);
    let value_at_stop = (basis as f64 * (1.0 - stop_fraction)).round() as u64;
    let proceeds = value_at_stop.saturating_sub(cost.side_cost_lamports(value_at_stop, Side::Sell));
    basis - proceeds
}

// ── Daily ledger ────────────────────────────────────────────────────────────

/// Realized PnL for the current UTC day. Persisted through
/// `Journal::add_realized` and reloaded with [`DailyLedger::resume`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DailyLedger {
    pub utc_day: i64,
    /// Net of wins. Negative is a loss.
    pub realized_net_lamports: i64,
}

impl DailyLedger {
    pub fn new(now_ms: i64) -> Self {
        Self { utc_day: utc_day(now_ms), realized_net_lamports: 0 }
    }

    /// Resume from the journal. If the stored day is before today, the
    /// counter starts at zero — the boundary is absolute.
    pub fn resume(stored_day: i64, stored_realized: i64, now_ms: i64) -> Self {
        let mut l = Self { utc_day: stored_day, realized_net_lamports: stored_realized };
        l.roll(now_ms);
        l
    }

    /// Reset at 00:00 UTC. Only ever moves forward: a clock stepping
    /// backwards across midnight must not hand back a spent cap.
    pub fn roll(&mut self, now_ms: i64) -> bool {
        let today = utc_day(now_ms);
        if today > self.utc_day {
            *self = Self { utc_day: today, realized_net_lamports: 0 };
            return true;
        }
        false
    }

    pub fn record(&mut self, now_ms: i64, delta_lamports: i64) -> Realized {
        self.roll(now_ms);
        self.realized_net_lamports += delta_lamports;
        Realized { utc_day: self.utc_day, delta_lamports }
    }

    pub fn loss_lamports(&self) -> u64 {
        (-self.realized_net_lamports).max(0) as u64
    }
}

/// A realization the caller must persist to the journal
/// (`Journal::add_realized`), or a restart forgets it and hands back cap.
#[must_use = "persist this with Journal::add_realized, or a restart forgets the loss"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Realized {
    pub utc_day: i64,
    pub delta_lamports: i64,
}

// ── Slots ───────────────────────────────────────────────────────────────────

pub type Ticket = u64;

#[derive(Debug, Clone, PartialEq)]
pub enum SlotState {
    /// Taken before the order is placed. Nothing has been sent — as far as
    /// anyone knows.
    Reserved { at_ms: i64 },
    /// Entry sent; waiting for the chain. Real money may be exposed with no
    /// stop level.
    Opening(PendingAttribution),
    /// Attributed. `exit` is set while a sell waits for the chain.
    Live { position_id: String, exit: Option<PendingAttribution> },
    /// Tokens may be held with no cost basis: an entry that never
    /// attributed, or tokens found by reconciliation. Being flattened. Still
    /// occupies its slot, because the exposure is real.
    Flattening { position_id: Option<String>, since_ms: i64 },
}

impl SlotState {
    pub fn name(&self) -> &'static str {
        match self {
            SlotState::Reserved { .. } => "Reserved",
            SlotState::Opening(_) => "Opening",
            SlotState::Live { .. } => "Live",
            SlotState::Flattening { .. } => "Flattening",
        }
    }

    /// Anything whose outcome the bot does not yet know.
    fn unresolved(&self) -> bool {
        matches!(
            self,
            SlotState::Opening(_) | SlotState::Flattening { .. } | SlotState::Live { exit: Some(_), .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Slot {
    pub ticket: Ticket,
    pub pair_address: String,
    pub mint: String,
    pub state: SlotState,
}

/// Proof that a slot is held. Not `Clone`: one reservation, one order.
#[must_use = "a reservation holds a slot until it is submitted or released"]
#[derive(Debug, PartialEq, Eq)]
pub struct Reservation {
    ticket: Ticket,
}

impl Reservation {
    pub fn ticket(&self) -> Ticket {
        self.ticket
    }
}

#[derive(Debug, Clone)]
pub struct EntryRequest {
    pub pair_address: String,
    pub mint: String,
    pub notional_lamports: u64,
}

/// Conditions that stop new entries until cleared. The daily cap is not one
/// of these: it is computed, and clears itself at 00:00 UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Halt {
    /// Axiom escalated bot management: exits only.
    CloudflareEscalation,
    /// No `new_pairs` message in 10 minutes: discovery may be dead.
    DiscoveryStale,
    /// A position could not be exited. Never add exposure on top of it.
    CannotExit,
}

impl Halt {
    pub fn name(&self) -> &'static str {
        match self {
            Halt::CloudflareEscalation => "halt_cloudflare",
            Halt::DiscoveryStale => "halt_discovery_stale",
            Halt::CannotExit => "halt_cannot_exit",
        }
    }
}

/// Why an entry was refused. [`Rails::admit`] reports **every** reason, not
/// just the first, so a trace shows the whole picture.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    KillSwitch(KillState),
    BreakerTripped { consecutive: u32 },
    NotReconciled,
    Halted(Halt),
    AttributionPending,
    MaxConcurrent { occupied: usize, max: usize },
    ZeroSize,
    Oversize { requested: u64, max: u64 },
    DailyCapHit { loss: u64, cap: u64 },
    /// Not yet at the cap, but if this entry and every open position were
    /// stopped out, the day would end past it.
    DailyCapHeadroom { loss: u64, at_risk: u64, cap: u64 },
    AlreadyExposed { pair_address: String },
}

impl Refusal {
    pub fn name(&self) -> &'static str {
        match self {
            Refusal::KillSwitch(_) => "kill_switch",
            Refusal::BreakerTripped { .. } => "attribution_breaker",
            Refusal::NotReconciled => "not_reconciled",
            Refusal::Halted(h) => h.name(),
            Refusal::AttributionPending => "attribution_pending",
            Refusal::MaxConcurrent { .. } => "max_concurrent",
            Refusal::ZeroSize => "zero_size",
            Refusal::Oversize { .. } => "oversize",
            Refusal::DailyCapHit { .. } => "daily_cap",
            Refusal::DailyCapHeadroom { .. } => "daily_cap_headroom",
            Refusal::AlreadyExposed { .. } => "already_exposed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RailsError {
    #[error("no slot with ticket {0}")]
    UnknownTicket(Ticket),
    #[error("ticket {ticket} is {found}, expected {expected}")]
    WrongState { ticket: Ticket, expected: &'static str, found: &'static str },
}

/// Something the loop must act on, produced by [`Rails::tick`].
#[derive(Debug, Clone, PartialEq)]
pub enum RailEvent {
    DayRolled { utc_day: i64 },
    /// Poll `getSignaturesForAddress` for this ticket.
    PollChain { ticket: Ticket, leg: Leg },
    Unattributed { ticket: Ticket, leg: Leg, action: UnattributedAction },
    /// Write the kill-switch sentinel. Announced once.
    BreakerTripped { consecutive: u32 },
    /// Announced once per UTC day.
    DailyCapHit { loss: u64, cap: u64 },
    /// A reservation was never submitted or released. Treated as sent,
    /// because nobody can prove it was not.
    ReservationUnresolved { ticket: Ticket },
}

// ── Rails ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Rails {
    params: RiskParams,
    attribution: AttributionParams,
    ledger: DailyLedger,
    slots: Vec<Slot>,
    next_ticket: Ticket,
    breaker: AttributionBreaker,
    halts: BTreeSet<Halt>,
    reconciled: bool,
    cap_announced_day: Option<i64>,
}

impl Rails {
    /// Entries stay blocked until [`Self::mark_reconciled`]: startup
    /// reconciliation must rebuild the slots from the journal and the chain
    /// first, or a crash would leak them.
    pub fn new(params: RiskParams, attribution: AttributionParams, ledger: DailyLedger) -> Self {
        Self {
            params,
            attribution,
            ledger,
            slots: Vec::new(),
            next_ticket: 1,
            breaker: AttributionBreaker::default(),
            halts: BTreeSet::new(),
            reconciled: false,
            cap_announced_day: None,
        }
    }

    pub fn params(&self) -> &RiskParams {
        &self.params
    }
    pub fn ledger(&self) -> &DailyLedger {
        &self.ledger
    }
    pub fn slots(&self) -> &[Slot] {
        &self.slots
    }
    pub fn breaker(&self) -> &AttributionBreaker {
        &self.breaker
    }
    pub fn halts(&self) -> impl Iterator<Item = &Halt> {
        self.halts.iter()
    }
    pub fn occupied(&self) -> usize {
        self.slots.len()
    }

    /// Any occupied slot, including a bare reservation: the browser may be
    /// mid-click. This is what the stall detector reads.
    pub fn exposed(&self) -> bool {
        !self.slots.is_empty()
    }

    pub fn attribution_pending(&self) -> bool {
        self.slots.iter().any(|s| s.state.unresolved())
    }

    // ── startup ──

    /// Reinstate a position the journal and chain agree is open.
    pub fn restore_live(&mut self, pair_address: &str, mint: &str, position_id: &str) -> Ticket {
        self.push(pair_address, mint, SlotState::Live { position_id: position_id.into(), exit: None })
    }

    /// Reinstate tokens with no usable cost basis (`Orphaned`, or a journal
    /// row left `Unattributed`). They flatten.
    pub fn restore_flattening(
        &mut self,
        pair_address: &str,
        mint: &str,
        position_id: Option<&str>,
        now_ms: i64,
    ) -> Ticket {
        self.push(
            pair_address,
            mint,
            SlotState::Flattening { position_id: position_id.map(Into::into), since_ms: now_ms },
        )
    }

    pub fn mark_reconciled(&mut self) {
        self.reconciled = true;
    }

    // ── halts ──

    pub fn halt(&mut self, h: Halt) {
        self.halts.insert(h);
    }
    pub fn clear_halt(&mut self, h: Halt) {
        self.halts.remove(&h);
    }

    /// Operator action only. The kill-switch sentinel the trip wrote must be
    /// cleared separately; this does not touch it.
    pub fn reset_breaker(&mut self) {
        self.breaker.reset();
    }

    // ── entries ──

    /// Take a slot for this entry, or say every reason why not.
    pub fn admit(
        &mut self,
        req: &EntryRequest,
        cost: &CostModel,
        kill: KillState,
        now_ms: i64,
    ) -> Result<Reservation, Vec<Refusal>> {
        self.ledger.roll(now_ms);
        let mut why = Vec::new();

        if kill.blocks_entries() {
            why.push(Refusal::KillSwitch(kill));
        }
        if self.breaker.is_tripped() {
            why.push(Refusal::BreakerTripped { consecutive: self.breaker.consecutive() });
        }
        if !self.reconciled {
            why.push(Refusal::NotReconciled);
        }
        why.extend(self.halts.iter().map(|h| Refusal::Halted(*h)));
        if self.attribution_pending() {
            why.push(Refusal::AttributionPending);
        }
        if self.occupied() >= self.params.max_concurrent {
            why.push(Refusal::MaxConcurrent { occupied: self.occupied(), max: self.params.max_concurrent });
        }
        if req.notional_lamports == 0 {
            why.push(Refusal::ZeroSize);
        } else if req.notional_lamports > self.params.max_position_lamports {
            why.push(Refusal::Oversize { requested: req.notional_lamports, max: self.params.max_position_lamports });
        }

        let loss = self.ledger.loss_lamports();
        let cap = self.params.daily_loss_cap_lamports;
        if loss >= cap {
            why.push(Refusal::DailyCapHit { loss, cap });
        } else {
            let per_position = self.params.stop_loss_budget_lamports(cost);
            let at_risk = per_position * (self.occupied() as u64 + 1);
            if loss + at_risk > cap {
                why.push(Refusal::DailyCapHeadroom { loss, at_risk, cap });
            }
        }

        if self.slots.iter().any(|s| s.pair_address == req.pair_address || s.mint == req.mint) {
            why.push(Refusal::AlreadyExposed { pair_address: req.pair_address.clone() });
        }

        if !why.is_empty() {
            return Err(why);
        }
        let ticket = self.push(&req.pair_address, &req.mint, SlotState::Reserved { at_ms: now_ms });
        Ok(Reservation { ticket })
    }

    /// The order was **certainly** not sent (refused before the browser
    /// acted). If there is any doubt, call [`Self::entry_submitted`] instead
    /// and let attribution read the chain.
    pub fn release(&mut self, r: Reservation) {
        self.slots.retain(|s| s.ticket != r.ticket);
    }

    pub fn entry_submitted(&mut self, r: Reservation, now_ms: i64) -> Ticket {
        if let Some(s) = self.slot_mut(r.ticket) {
            s.state = SlotState::Opening(PendingAttribution::new(Leg::Entry, now_ms));
        }
        r.ticket
    }

    pub fn entry_attributed(&mut self, ticket: Ticket, position_id: &str) -> Result<(), RailsError> {
        let s = self.slot_mut(ticket).ok_or(RailsError::UnknownTicket(ticket))?;
        match s.state {
            SlotState::Opening(_) => {
                s.state = SlotState::Live { position_id: position_id.into(), exit: None };
                self.breaker.record_attributed();
                Ok(())
            }
            ref other => Err(RailsError::WrongState { ticket, expected: "Opening", found: other.name() }),
        }
    }

    /// The chain shows the buy failed: a fee paid, no tokens. The fee is a
    /// real loss and counts toward the cap. The slot is freed.
    pub fn entry_failed_on_chain(
        &mut self,
        ticket: Ticket,
        fee_lamports: u64,
        now_ms: i64,
    ) -> Result<Realized, RailsError> {
        let s = self.slot_mut(ticket).ok_or(RailsError::UnknownTicket(ticket))?;
        if !matches!(s.state, SlotState::Opening(_)) {
            return Err(RailsError::WrongState { ticket, expected: "Opening", found: s.state.name() });
        }
        self.slots.retain(|s| s.ticket != ticket);
        // A known outcome is a working attribution path.
        self.breaker.record_attributed();
        Ok(self.ledger.record(now_ms, -(fee_lamports as i64)))
    }

    // ── exits ──

    pub fn exit_submitted(&mut self, ticket: Ticket, now_ms: i64) -> Result<(), RailsError> {
        let s = self.slot_mut(ticket).ok_or(RailsError::UnknownTicket(ticket))?;
        match &mut s.state {
            SlotState::Live { exit, .. } => {
                *exit = Some(PendingAttribution::new(Leg::Exit, now_ms));
                Ok(())
            }
            other => Err(RailsError::WrongState { ticket, expected: "Live", found: other.name() }),
        }
    }

    /// A sell was attributed. `tokens_remaining` is what the chain says is
    /// still held; zero frees the slot.
    pub fn exit_attributed(
        &mut self,
        ticket: Ticket,
        realized_delta_lamports: i64,
        tokens_remaining: u64,
        now_ms: i64,
    ) -> Result<Realized, RailsError> {
        let s = self.slot_mut(ticket).ok_or(RailsError::UnknownTicket(ticket))?;
        match &mut s.state {
            SlotState::Live { exit, .. } => *exit = None,
            other => return Err(RailsError::WrongState { ticket, expected: "Live", found: other.name() }),
        }
        if tokens_remaining == 0 {
            self.slots.retain(|s| s.ticket != ticket);
        }
        self.breaker.record_attributed();
        Ok(self.ledger.record(now_ms, realized_delta_lamports))
    }

    /// A flatten (or an exit reconciled from chain after failing to
    /// attribute) finished. The chain's balance delta is the realized PnL.
    pub fn position_reconciled_flat(
        &mut self,
        ticket: Ticket,
        realized_delta_lamports: i64,
        now_ms: i64,
    ) -> Result<Realized, RailsError> {
        if self.slot_mut(ticket).is_none() {
            return Err(RailsError::UnknownTicket(ticket));
        }
        self.slots.retain(|s| s.ticket != ticket);
        Ok(self.ledger.record(now_ms, realized_delta_lamports))
    }

    // ── timers ──

    /// Advance every clock the rails own. Call once per loop iteration.
    pub fn tick(&mut self, now_ms: i64) -> Vec<RailEvent> {
        let mut events = Vec::new();
        if self.ledger.roll(now_ms) {
            events.push(RailEvent::DayRolled { utc_day: self.ledger.utc_day });
        }

        let p = self.attribution;
        let mut strikes = 0u32;
        for s in &mut self.slots {
            // A reservation neither submitted nor released may have been sent
            // anyway (the executor died mid-click). Nobody can prove it was
            // not, so hand it to attribution — with a full window from now,
            // so the chain is actually polled before anything is declared
            // unattributed.
            if let SlotState::Reserved { at_ms } = s.state {
                if now_ms - at_ms > p.window_ms {
                    s.state = SlotState::Opening(PendingAttribution::new(Leg::Entry, now_ms));
                    events.push(RailEvent::ReservationUnresolved { ticket: s.ticket });
                    continue;
                }
            }

            let pending = match &mut s.state {
                SlotState::Opening(a) => a,
                SlotState::Live { exit: Some(a), .. } => a,
                _ => continue,
            };
            let leg = pending.leg;
            if pending.expired(now_ms, &p) {
                events.push(RailEvent::Unattributed { ticket: s.ticket, leg, action: leg.on_unattributed() });
                strikes += 1;
                s.state = match (&s.state, leg) {
                    (SlotState::Live { position_id, .. }, Leg::Exit) => {
                        // Never re-submit. Stay Live, pending cleared; the
                        // loop reconciles tokens_held from the chain.
                        SlotState::Live { position_id: position_id.clone(), exit: None }
                    }
                    _ => SlotState::Flattening { position_id: None, since_ms: now_ms },
                };
            } else if pending.poll_due(now_ms, &p) {
                pending.mark_polled(now_ms);
                events.push(RailEvent::PollChain { ticket: s.ticket, leg });
            }
        }
        for _ in 0..strikes {
            if self.breaker.record_unattributed(&p) {
                events.push(RailEvent::BreakerTripped { consecutive: self.breaker.consecutive() });
            }
        }

        let (loss, cap) = (self.ledger.loss_lamports(), self.params.daily_loss_cap_lamports);
        if loss >= cap && self.cap_announced_day != Some(self.ledger.utc_day) {
            self.cap_announced_day = Some(self.ledger.utc_day);
            events.push(RailEvent::DailyCapHit { loss, cap });
        }
        events
    }

    fn push(&mut self, pair_address: &str, mint: &str, state: SlotState) -> Ticket {
        let ticket = self.next_ticket;
        self.next_ticket += 1;
        self.slots.push(Slot { ticket, pair_address: pair_address.into(), mint: mint.into(), state });
        ticket
    }

    fn slot_mut(&mut self, ticket: Ticket) -> Option<&mut Slot> {
        self.slots.iter_mut().find(|s| s.ticket == ticket)
    }
}

// ── Forced exits ────────────────────────────────────────────────────────────

/// What the rails know about one position.
#[derive(Debug, Clone, PartialEq)]
pub struct PositionView {
    pub state: PositionState,
    /// SOL per whole token, entry fees included. `None` when unknown.
    pub avg_cost_per_token_sol: Option<f64>,
    pub opened_ms: i64,
    /// The pool reported liquidity pulled (side code 3 on `t:<pair>`).
    pub liquidity_removed: bool,
}

/// A reason a position must close now, whatever the strategy thinks.
#[derive(Debug, Clone, PartialEq)]
pub enum ForcedExit {
    KillFlatten,
    /// No usable cost basis, so no stop level can be computed.
    NoCostBasis { state: PositionState },
    /// Liquidity was pulled from the pool: a rug or a migration. The price on
    /// this pair no longer means anything, so no stop can be trusted. On the
    /// first recorded tape, one pool with 613 prints never printed again.
    LiquidityRemoved,
    StaleMark(StaleReason),
    HardStop { mark_sol: f64, stop_sol: f64 },
    MaxHold { held_ms: i64 },
}

impl ForcedExit {
    pub fn name(&self) -> &'static str {
        match self {
            ForcedExit::KillFlatten => "kill_flatten",
            ForcedExit::NoCostBasis { .. } => "no_cost_basis",
            ForcedExit::LiquidityRemoved => "liquidity_removed",
            ForcedExit::StaleMark(_) => "stale_mark",
            ForcedExit::HardStop { .. } => "hard_stop",
            ForcedExit::MaxHold { .. } => "max_hold",
        }
    }
}

pub fn hard_stop_price(avg_cost_per_token_sol: f64, stop_fraction: f64) -> f64 {
    avg_cost_per_token_sol * (1.0 - stop_fraction)
}

/// Every forced exit that applies, most severe first. Empty means the rails
/// have no objection; the strategy's own exits still apply.
///
/// All conditions are evaluated rather than stopping at the first, so the
/// trace records, say, a stale mark AND a blown max hold.
pub fn forced_exits(
    params: &RiskParams,
    pos: &PositionView,
    mark: MarkHealth,
    kill: KillState,
    now_ms: i64,
) -> Vec<ForcedExit> {
    // Opening is attribution's problem: no tokens are known yet. Closed has
    // nothing to exit.
    if matches!(pos.state, PositionState::Opening | PositionState::Closed) {
        return Vec::new();
    }

    let mut out = Vec::new();
    if kill == KillState::Flatten {
        out.push(ForcedExit::KillFlatten);
    }

    let avg = pos.avg_cost_per_token_sol.filter(|a| a.is_finite() && *a > 0.0);
    if pos.state.requires_flatten() || avg.is_none() {
        out.push(ForcedExit::NoCostBasis { state: pos.state });
    }
    if pos.liquidity_removed {
        out.push(ForcedExit::LiquidityRemoved);
    }

    match mark {
        MarkHealth::Stale(r) => out.push(ForcedExit::StaleMark(r)),
        MarkHealth::Fresh { price_sol, .. } => {
            if let Some(avg) = avg {
                let stop_sol = hard_stop_price(avg, params.hard_stop_fraction);
                if price_sol <= stop_sol {
                    out.push(ForcedExit::HardStop { mark_sol: price_sol, stop_sol });
                }
            }
        }
    }

    let held_ms = now_ms - pos.opened_ms;
    if held_ms >= params.max_hold_ms {
        out.push(ForcedExit::MaxHold { held_ms });
    }
    out
}

// ── Exit retries ────────────────────────────────────────────────────────────

/// The wallet's on-chain balance of the mint, read before a retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BalanceRead {
    Held(u64),
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitRetry {
    /// Sell this many raw token units — what the CHAIN says is held, not
    /// what the journal thinks.
    Submit { tokens: u64 },
    /// Nothing held: an earlier attempt landed after all. Reconcile, do not
    /// sell again.
    Gone,
    /// The balance could not be read. Do not sell blind; read again.
    ReadAgain,
    /// Raise `CannotExit` with mint, tokens held, avg cost, current mark and
    /// manual-exit steps. Never swallowed by a retry loop.
    CannotExit,
}

/// Retries gated on chain balance, not elapsed time.
///
/// A time ladder built for HTTP fires retry #2 while retry #1's browser click
/// is still in flight, re-creating the duplicate-order bug on the exit leg.
/// The chain answers the only question that matters — do I still hold this —
/// and a slow browser cannot fool it.
///
/// Call [`Self::after_failure`] only once the previous attempt is known to
/// have failed, or its attribution window has elapsed. Reading the balance
/// while a sell is still in flight would see tokens that are about to leave.
#[derive(Debug, Clone, PartialEq)]
pub struct ExitRetryGate {
    attempts: u32,
    failed_reads: u32,
    pub max_attempts: u32,
    pub max_failed_reads: u32,
}

impl Default for ExitRetryGate {
    fn default() -> Self {
        Self { attempts: 0, failed_reads: 0, max_attempts: 3, max_failed_reads: 3 }
    }
}

impl ExitRetryGate {
    /// The first attempt goes immediately: a stop exit must not wait on an
    /// RPC round trip to start.
    pub fn first(&mut self, tokens_held: u64) -> ExitRetry {
        self.attempts = 1;
        ExitRetry::Submit { tokens: tokens_held }
    }

    pub fn after_failure(&mut self, balance: BalanceRead) -> ExitRetry {
        match balance {
            BalanceRead::Unavailable => {
                self.failed_reads += 1;
                if self.failed_reads >= self.max_failed_reads { ExitRetry::CannotExit } else { ExitRetry::ReadAgain }
            }
            BalanceRead::Held(0) => ExitRetry::Gone,
            BalanceRead::Held(tokens) => {
                if self.attempts >= self.max_attempts {
                    ExitRetry::CannotExit
                } else {
                    self.attempts += 1;
                    ExitRetry::Submit { tokens }
                }
            }
        }
    }

    pub fn attempts(&self) -> u32 {
        self.attempts
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// 2026-09-20 00:30 UTC, well clear of a day boundary unless a test
    /// crosses one on purpose.
    const T0: i64 = 20_716 * MS_PER_DAY + 30 * 60_000;
    const CLIP: u64 = 250_000_000;

    fn rails() -> Rails {
        let mut r = Rails::new(RiskParams::default(), AttributionParams::default(), DailyLedger::new(T0));
        r.mark_reconciled();
        r
    }

    fn req(n: u32) -> EntryRequest {
        EntryRequest { pair_address: format!("pair{n}"), mint: format!("mint{n}"), notional_lamports: CLIP }
    }

    fn admit(r: &mut Rails, n: u32, now: i64) -> Result<Reservation, Vec<Refusal>> {
        r.admit(&req(n), &CostModel::default(), KillState::Run, now)
    }

    fn names(why: &[Refusal]) -> Vec<&'static str> {
        why.iter().map(|r| r.name()).collect()
    }

    fn open_live(r: &mut Rails, n: u32, now: i64) -> Ticket {
        let res = admit(r, n, now).unwrap();
        let t = r.entry_submitted(res, now);
        r.entry_attributed(t, &format!("pos{n}")).unwrap();
        t
    }

    // ── params ──

    #[test]
    fn defaults_match_the_design() {
        let p = RiskParams::default();
        assert_eq!(p.clip_lamports, 250_000_000);
        assert_eq!(p.max_position_lamports, 250_000_000);
        assert_eq!(p.max_concurrent, 3);
        assert_eq!(p.hard_stop_fraction, 0.25);
        assert_eq!(p.daily_loss_cap_lamports, 1_500_000_000);
        assert_eq!(p.max_hold_ms, 1_800_000);
        p.validate(&CostModel::default()).unwrap();
    }

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn env_values_parse_and_absent_keys_take_defaults() {
        let p = RiskParams::from_lookup(lookup(&[
            ("CLIP_SIZE_SOL", "0.3"),
            ("HARD_STOP_PCT", "20"),
            ("MAX_HOLD_SECONDS", "900"),
        ]))
        .unwrap();
        assert_eq!(p.clip_lamports, 300_000_000);
        assert_eq!(p.max_position_lamports, 300_000_000, "max position follows the clip when unset");
        assert_eq!(p.hard_stop_fraction, 0.20);
        assert_eq!(p.max_hold_ms, 900_000);
        assert_eq!(p.max_concurrent, 3);
    }

    #[test]
    fn a_malformed_value_is_an_error_not_a_silent_default() {
        let e = RiskParams::from_lookup(lookup(&[("HARD_STOP_PCT", "2O")])).unwrap_err();
        assert_eq!(e, ParamError::NotANumber { key: "HARD_STOP_PCT", value: "2O".into() });
        assert!(RiskParams::from_lookup(lookup(&[("CLIP_SIZE_SOL", "inf")])).is_err());
        assert!(RiskParams::from_lookup(lookup(&[("MAX_CONCURRENT_POSITIONS", "3.5")])).is_err());
    }

    #[test]
    fn out_of_range_values_are_refused() {
        for (k, v) in [
            ("HARD_STOP_PCT", "0"),
            ("HARD_STOP_PCT", "60"),
            ("HARD_STOP_PCT", "-25"),
            ("CLIP_SIZE_SOL", "0"),
            ("CLIP_SIZE_SOL", "-1"),
            ("MAX_CONCURRENT_POSITIONS", "0"),
            ("MAX_CONCURRENT_POSITIONS", "30"),
            ("MAX_HOLD_SECONDS", "0"),
            ("DAILY_LOSS_CAP_SOL", "0.05"),
        ] {
            assert!(
                matches!(RiskParams::from_lookup(lookup(&[(k, v)])), Err(ParamError::OutOfRange { .. })),
                "{k}={v} must be refused"
            );
        }
        let e = RiskParams::from_lookup(lookup(&[("CLIP_SIZE_SOL", "0.5"), ("MAX_POSITION_SOL", "0.25")]));
        assert!(matches!(e, Err(ParamError::OutOfRange { key: "CLIP_SIZE_SOL", .. })));
    }

    #[test]
    fn quoted_env_values_parse() {
        let p = RiskParams::from_lookup(lookup(&[("CLIP_SIZE_SOL", "\"0.25\"")])).unwrap();
        assert_eq!(p.clip_lamports, CLIP);
    }

    /// Pins the real cost of a stopped trade. The design said 0.0625 SOL;
    /// fees on both legs make it ~0.0765 before exit impact and gaps.
    #[test]
    fn a_stopped_trade_costs_more_than_a_quarter_of_the_clip() {
        let budget = RiskParams::default().stop_loss_budget_lamports(&CostModel::default());
        assert_eq!(budget, 76_535_242);
        assert!(budget > CLIP / 4);
        // So the 1.5 SOL cap is ~19 stopped trades, not the ~24 the design implied.
        assert_eq!(1_500_000_000 / budget, 19);
    }

    // ── ledger ──

    #[test]
    fn ledger_resets_at_utc_midnight_not_on_a_rolling_window() {
        let mut l = DailyLedger::new(T0);
        let _ = l.record(T0, -100);
        let last_ms_of_day = (20_716 + 1) * MS_PER_DAY - 1;
        assert!(!l.roll(last_ms_of_day));
        assert_eq!(l.loss_lamports(), 100);
        assert!(l.roll(last_ms_of_day + 1));
        assert_eq!(l.loss_lamports(), 0);
    }

    #[test]
    fn a_clock_stepping_backwards_never_hands_back_a_spent_cap() {
        let mut l = DailyLedger::new(T0 + MS_PER_DAY);
        let _ = l.record(T0 + MS_PER_DAY, -500);
        assert!(!l.roll(T0), "yesterday's timestamp must not reset today");
        assert_eq!(l.loss_lamports(), 500);
    }

    #[test]
    fn resume_keeps_todays_losses_and_drops_yesterdays() {
        let today = DailyLedger::resume(utc_day(T0), -300, T0);
        assert_eq!(today.loss_lamports(), 300, "a restart must not forget the morning");
        let stale = DailyLedger::resume(utc_day(T0) - 1, -300, T0);
        assert_eq!(stale.loss_lamports(), 0);
        assert_eq!(stale.utc_day, utc_day(T0));
    }

    #[test]
    fn wins_offset_losses_within_the_day() {
        let mut l = DailyLedger::new(T0);
        let r = l.record(T0, -700);
        assert_eq!(r, Realized { utc_day: utc_day(T0), delta_lamports: -700 });
        let _ = l.record(T0, 200);
        assert_eq!(l.loss_lamports(), 500);
        let _ = l.record(T0, 900);
        assert_eq!(l.loss_lamports(), 0, "a net-positive day has no loss");
    }

    // ── admission ──

    /// The race reserve-then-place exists to close: the second candidate
    /// must be refused while the first is still only a reservation.
    #[test]
    fn a_reservation_holds_the_slot_before_the_order_is_placed() {
        let mut r = Rails::new(
            RiskParams { max_concurrent: 1, ..RiskParams::default() },
            AttributionParams::default(),
            DailyLedger::new(T0),
        );
        r.mark_reconciled();
        let first = admit(&mut r, 1, T0).unwrap();
        let why = admit(&mut r, 2, T0).unwrap_err();
        assert_eq!(names(&why), vec!["max_concurrent"]);
        r.release(first);
        assert!(admit(&mut r, 2, T0).is_ok(), "released slot is reusable");
    }

    #[test]
    fn every_reason_is_reported_not_just_the_first() {
        let mut r = Rails::new(RiskParams::default(), AttributionParams::default(), DailyLedger::new(T0));
        r.halt(Halt::DiscoveryStale);
        let big = EntryRequest { notional_lamports: CLIP * 4, ..req(1) };
        let why = r.admit(&big, &CostModel::default(), KillState::Halt, T0).unwrap_err();
        assert_eq!(names(&why), vec!["kill_switch", "not_reconciled", "halt_discovery_stale", "oversize"]);
    }

    #[test]
    fn nothing_enters_before_startup_reconciliation() {
        let mut r = Rails::new(RiskParams::default(), AttributionParams::default(), DailyLedger::new(T0));
        r.restore_live("pairA", "mintA", "posA");
        r.restore_flattening("pairB", "mintB", None, T0);
        assert_eq!(names(&admit(&mut r, 1, T0).unwrap_err()), vec!["not_reconciled", "attribution_pending"]);
        assert_eq!(r.occupied(), 2, "reconciliation reclaims the slots");
    }

    #[test]
    fn no_new_entry_while_an_attribution_is_pending() {
        let mut r = rails();
        let res = admit(&mut r, 1, T0).unwrap();
        let t = r.entry_submitted(res, T0);
        assert_eq!(names(&admit(&mut r, 2, T0).unwrap_err()), vec!["attribution_pending"]);
        r.entry_attributed(t, "pos1").unwrap();
        assert!(admit(&mut r, 2, T0).is_ok());
    }

    #[test]
    fn a_pending_exit_also_blocks_entries() {
        let mut r = rails();
        let t = open_live(&mut r, 1, T0);
        r.exit_submitted(t, T0).unwrap();
        assert_eq!(names(&admit(&mut r, 2, T0).unwrap_err()), vec!["attribution_pending"]);
    }

    #[test]
    fn same_pair_or_mint_cannot_be_entered_twice() {
        let mut r = rails();
        open_live(&mut r, 1, T0);
        let same_mint = EntryRequest { pair_address: "other-pair".into(), ..req(1) };
        let why = r.admit(&same_mint, &CostModel::default(), KillState::Run, T0).unwrap_err();
        assert_eq!(names(&why), vec!["already_exposed"]);
    }

    #[test]
    fn zero_size_is_refused() {
        let mut r = rails();
        let zero = EntryRequest { notional_lamports: 0, ..req(1) };
        let why = r.admit(&zero, &CostModel::default(), KillState::Run, T0).unwrap_err();
        assert_eq!(names(&why), vec!["zero_size"]);
    }

    // ── attribution through the rails ──

    #[test]
    fn tick_polls_every_2s_then_gives_up_at_45s_and_flattens_the_entry() {
        let mut r = rails();
        let res = admit(&mut r, 1, T0).unwrap();
        let t = r.entry_submitted(res, T0);

        let polls = (1..=45)
            .flat_map(|s| r.tick(T0 + s * 1_000))
            .filter(|e| matches!(e, RailEvent::PollChain { .. }))
            .count();
        assert_eq!(polls, 22, "every 2 s across the 45 s window");

        let ev = r.tick(T0 + 45_001);
        assert!(ev.contains(&RailEvent::Unattributed { ticket: t, leg: Leg::Entry, action: UnattributedAction::FlattenEntry }));
        assert_eq!(r.slots()[0].state.name(), "Flattening");
        assert!(r.exposed(), "unknown tokens still occupy the slot");
        assert_eq!(names(&admit(&mut r, 2, T0 + 46_000).unwrap_err()), vec!["attribution_pending"]);
    }

    #[test]
    fn two_consecutive_unattributed_trip_the_breaker_once_and_block_entries() {
        let mut r = rails();
        let mut tripped = 0;
        for n in 0..2 {
            let now = T0 + n as i64 * 100_000;
            let res = admit(&mut r, n, now).unwrap();
            let t = r.entry_submitted(res, now);
            tripped += r.tick(now + 45_001).iter().filter(|e| matches!(e, RailEvent::BreakerTripped { .. })).count();
            let _ = r.position_reconciled_flat(t, -10_000_000, now + 50_000).unwrap();
        }
        assert_eq!(tripped, 1);
        assert!(r.breaker().is_tripped());
        assert!(names(&admit(&mut r, 9, T0 + 300_000).unwrap_err()).contains(&"attribution_breaker"));
        assert!(r.tick(T0 + 400_000).iter().all(|e| !matches!(e, RailEvent::BreakerTripped { .. })), "announced once");
    }

    #[test]
    fn a_successful_attribution_between_failures_resets_the_breaker() {
        let mut r = rails();
        let res = admit(&mut r, 1, T0).unwrap();
        let t = r.entry_submitted(res, T0);
        r.tick(T0 + 45_001);
        let _ = r.position_reconciled_flat(t, 0, T0 + 50_000).unwrap();

        open_live(&mut r, 2, T0 + 60_000); // attributed: resets

        let res = admit(&mut r, 3, T0 + 70_000).unwrap();
        r.entry_submitted(res, T0 + 70_000);
        let ev = r.tick(T0 + 115_001);
        assert!(!ev.iter().any(|e| matches!(e, RailEvent::BreakerTripped { .. })));
        assert!(!r.breaker().is_tripped());
    }

    #[test]
    fn an_unattributed_exit_reconciles_instead_of_reselling_and_counts_as_a_strike() {
        let mut r = rails();
        let t = open_live(&mut r, 1, T0);
        r.exit_submitted(t, T0 + 1_000).unwrap();
        let ev = r.tick(T0 + 46_001);
        assert!(ev.contains(&RailEvent::Unattributed {
            ticket: t,
            leg: Leg::Exit,
            action: UnattributedAction::ReconcileExitFromChain
        }));
        assert!(matches!(r.slots()[0].state, SlotState::Live { exit: None, .. }), "still Live, not flattened");
        assert_eq!(r.breaker().consecutive(), 1);
    }

    #[test]
    fn a_failed_buy_frees_the_slot_and_its_fee_counts_toward_the_cap() {
        let mut r = rails();
        let res = admit(&mut r, 1, T0).unwrap();
        let t = r.entry_submitted(res, T0);
        let realized = r.entry_failed_on_chain(t, 6_080_000, T0 + 5_000).unwrap();
        assert_eq!(realized.delta_lamports, -6_080_000);
        assert_eq!(r.occupied(), 0);
        assert_eq!(r.ledger().loss_lamports(), 6_080_000);
    }

    #[test]
    fn a_forgotten_reservation_is_treated_as_sent_not_released() {
        let mut r = rails();
        let res = admit(&mut r, 1, T0).unwrap();
        let ticket = res.ticket();
        std::mem::forget(res); // the executor died mid-click
        let ev = r.tick(T0 + 45_001);
        assert!(ev.contains(&RailEvent::ReservationUnresolved { ticket }));
        assert_eq!(r.slots()[0].state.name(), "Opening", "handed to attribution, slot still held");
    }

    #[test]
    fn partial_exit_keeps_the_slot_full_exit_frees_it() {
        let mut r = rails();
        let t = open_live(&mut r, 1, T0);
        r.exit_submitted(t, T0).unwrap();
        let _ = r.exit_attributed(t, 30_000_000, 5_000, T0 + 3_000).unwrap();
        assert_eq!(r.occupied(), 1);
        r.exit_submitted(t, T0 + 10_000).unwrap();
        let _ = r.exit_attributed(t, -5_000_000, 0, T0 + 13_000).unwrap();
        assert_eq!(r.occupied(), 0);
        assert_eq!(r.ledger().realized_net_lamports, 25_000_000);
    }

    #[test]
    fn state_errors_are_reported_not_ignored() {
        let mut r = rails();
        assert_eq!(r.entry_attributed(99, "p"), Err(RailsError::UnknownTicket(99)));
        let t = open_live(&mut r, 1, T0);
        assert!(matches!(r.entry_attributed(t, "p"), Err(RailsError::WrongState { expected: "Opening", .. })));
    }

    // ── daily cap ──

    #[test]
    fn the_cap_blocks_entries_announces_once_and_clears_at_midnight() {
        let mut r = rails();
        let t = open_live(&mut r, 1, T0);
        r.exit_submitted(t, T0).unwrap();
        let _ = r.exit_attributed(t, -1_500_000_000, 0, T0 + 1_000).unwrap();

        assert!(names(&admit(&mut r, 2, T0 + 2_000).unwrap_err()).contains(&"daily_cap"));
        let hits = |ev: Vec<RailEvent>| ev.iter().filter(|e| matches!(e, RailEvent::DailyCapHit { .. })).count();
        assert_eq!(hits(r.tick(T0 + 2_000)), 1);
        assert_eq!(hits(r.tick(T0 + 3_000)), 0, "announced once per day");

        let tomorrow = (utc_day(T0) + 1) * MS_PER_DAY;
        assert!(r.tick(tomorrow).contains(&RailEvent::DayRolled { utc_day: utc_day(T0) + 1 }));
        assert!(admit(&mut r, 2, tomorrow).is_ok());
    }

    /// Short of the cap, an entry is still refused if it plus every open
    /// position stopping out would end the day past it.
    #[test]
    fn headroom_counts_what_open_positions_could_still_lose() {
        let mut r = rails();
        let budget = r.params().stop_loss_budget_lamports(&CostModel::default());
        let cap = r.params().daily_loss_cap_lamports;

        // Realize a loss leaving room for exactly two stopped trades.
        let t = open_live(&mut r, 0, T0);
        r.exit_submitted(t, T0).unwrap();
        let _ = r.exit_attributed(t, -((cap - 2 * budget) as i64), 0, T0).unwrap();

        open_live(&mut r, 1, T0);
        open_live(&mut r, 2, T0); // two open, two budgets: fits exactly
        let why = admit(&mut r, 3, T0).unwrap_err();
        assert_eq!(names(&why), vec!["daily_cap_headroom"], "a third would breach the cap if all stopped");
    }

    // ── forced exits ──

    fn open_pos(avg: f64) -> PositionView {
        PositionView { state: PositionState::Open, avg_cost_per_token_sol: Some(avg), opened_ms: T0, liquidity_removed: false }
    }

    fn fresh(price: f64) -> MarkHealth {
        MarkHealth::Fresh { price_sol: price, age_ms: 200 }
    }

    fn exit_names(v: &[ForcedExit]) -> Vec<&'static str> {
        v.iter().map(|e| e.name()).collect()
    }

    #[test]
    fn hard_stop_fires_at_75_percent_of_average_cost_inclusive() {
        let p = RiskParams::default();
        let pos = open_pos(1.0e-6);
        assert!(forced_exits(&p, &pos, fresh(0.7501e-6), KillState::Run, T0).is_empty());
        let at = hard_stop_price(1.0e-6, 0.25);
        assert_eq!(exit_names(&forced_exits(&p, &pos, fresh(at), KillState::Run, T0)), vec!["hard_stop"]);
        assert_eq!(exit_names(&forced_exits(&p, &pos, fresh(0.5e-6), KillState::Run, T0)), vec!["hard_stop"]);
    }

    #[test]
    fn a_stale_mark_forces_an_exit_because_the_stop_is_unenforceable() {
        let p = RiskParams::default();
        let stale = MarkHealth::Stale(StaleReason::Unrefreshed { age_ms: 11_000 });
        let got = forced_exits(&p, &open_pos(1e-6), stale, KillState::Run, T0);
        assert_eq!(got, vec![ForcedExit::StaleMark(StaleReason::Unrefreshed { age_ms: 11_000 })]);
    }

    #[test]
    fn max_hold_exits_at_30_minutes() {
        let p = RiskParams::default();
        let pos = open_pos(1e-6);
        assert!(forced_exits(&p, &pos, fresh(2e-6), KillState::Run, T0 + 1_799_999).is_empty());
        assert_eq!(
            exit_names(&forced_exits(&p, &pos, fresh(2e-6), KillState::Run, T0 + 1_800_000)),
            vec!["max_hold"]
        );
    }

    #[test]
    fn flatten_sentinel_exits_even_a_winner() {
        let got = forced_exits(&RiskParams::default(), &open_pos(1e-6), fresh(3e-6), KillState::Flatten, T0);
        assert_eq!(exit_names(&got), vec!["kill_flatten"]);
        let halt = forced_exits(&RiskParams::default(), &open_pos(1e-6), fresh(3e-6), KillState::Halt, T0);
        assert!(halt.is_empty(), "plain halt keeps managing, it does not flatten");
    }

    #[test]
    fn no_cost_basis_means_no_stop_so_it_flattens() {
        let p = RiskParams::default();
        for state in [PositionState::Unattributed, PositionState::Orphaned] {
            let pos = PositionView { state, avg_cost_per_token_sol: None, opened_ms: T0, liquidity_removed: false };
            assert_eq!(exit_names(&forced_exits(&p, &pos, fresh(1e-6), KillState::Run, T0)), vec!["no_cost_basis"]);
        }
        for bad in [None, Some(0.0), Some(f64::NAN), Some(-1e-6)] {
            let pos = PositionView { avg_cost_per_token_sol: bad, ..open_pos(1e-6) };
            assert_eq!(
                exit_names(&forced_exits(&p, &pos, fresh(1e-6), KillState::Run, T0)),
                vec!["no_cost_basis"],
                "avg cost {bad:?} cannot anchor a stop"
            );
        }
    }

    #[test]
    fn every_trigger_is_reported_in_severity_order() {
        let p = RiskParams::default();
        let pos = PositionView { state: PositionState::Unattributed, avg_cost_per_token_sol: None, opened_ms: T0, liquidity_removed: true };
        let stale = MarkHealth::Stale(StaleReason::FeedSilent { silent_ms: 12_000 });
        let got = forced_exits(&p, &pos, stale, KillState::Flatten, T0 + 2_000_000);
        assert_eq!(exit_names(&got), vec!["kill_flatten", "no_cost_basis", "liquidity_removed", "stale_mark", "max_hold"]);
    }

    #[test]
    fn pulled_liquidity_forces_an_exit_even_from_a_winner() {
        let pos = PositionView { liquidity_removed: true, ..open_pos(1e-6) };
        let got = forced_exits(&RiskParams::default(), &pos, fresh(5e-6), KillState::Run, T0);
        assert_eq!(exit_names(&got), vec!["liquidity_removed"]);
    }

    #[test]
    fn opening_and_closed_positions_are_not_the_rails_business() {
        let p = RiskParams::default();
        for state in [PositionState::Opening, PositionState::Closed] {
            let pos = PositionView { state, avg_cost_per_token_sol: None, opened_ms: 0, liquidity_removed: false };
            assert!(forced_exits(&p, &pos, fresh(1e-6), KillState::Flatten, T0 + 9_999_999).is_empty());
        }
    }

    // ── exit retries ──

    #[test]
    fn retries_sell_what_the_chain_says_is_held() {
        let mut g = ExitRetryGate::default();
        assert_eq!(g.first(1_000), ExitRetry::Submit { tokens: 1_000 });
        // Part of the first sell landed.
        assert_eq!(g.after_failure(BalanceRead::Held(400)), ExitRetry::Submit { tokens: 400 });
    }

    #[test]
    fn a_zero_balance_means_an_earlier_attempt_landed_so_never_sell_again() {
        let mut g = ExitRetryGate::default();
        g.first(1_000);
        assert_eq!(g.after_failure(BalanceRead::Held(0)), ExitRetry::Gone);
    }

    #[test]
    fn at_most_three_attempts_then_cannot_exit() {
        let mut g = ExitRetryGate::default();
        g.first(1_000);
        assert_eq!(g.after_failure(BalanceRead::Held(1_000)), ExitRetry::Submit { tokens: 1_000 });
        assert_eq!(g.after_failure(BalanceRead::Held(1_000)), ExitRetry::Submit { tokens: 1_000 });
        assert_eq!(g.attempts(), 3);
        assert_eq!(g.after_failure(BalanceRead::Held(1_000)), ExitRetry::CannotExit);
    }

    #[test]
    fn an_unreadable_balance_never_sells_blind() {
        let mut g = ExitRetryGate::default();
        g.first(1_000);
        assert_eq!(g.after_failure(BalanceRead::Unavailable), ExitRetry::ReadAgain);
        assert_eq!(g.after_failure(BalanceRead::Unavailable), ExitRetry::ReadAgain);
        assert_eq!(g.after_failure(BalanceRead::Unavailable), ExitRetry::CannotExit);
        assert_eq!(g.attempts(), 1, "failed reads never submitted anything");
    }
}
