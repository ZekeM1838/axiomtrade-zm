//! Smart-money event study: is there an edge in a KOL's buy that latency
//! destroys, or no edge at all?
//!
//! The feature study samples a fixed one-minute grid, so its entries sit an
//! arbitrary distance after any KOL trade. This keys every entry to one KOL
//! buy instead, and times it from the KOL's own print, found on the pair's
//! `t:` tape by signature.
//!
//! # Entry timings, earliest first
//!
//! - **before**: filled at the pool's state just before the KOL's trade. A
//!   front-run: impossible without seeing their transaction before it lands.
//!   An upper bound on what the KOL's information is worth.
//! - **with**: filled at the pool's state right after the KOL's trade, same
//!   block. What "back-dated to the second they bought" means on an AMM:
//!   their buy has already moved the price.
//! - **signal + L**: decided when the `smart_money_tx` frame arrived, filled
//!   `L` ms later: what a follower can actually get.
//!
//! Every timing runs through the same exit engine, rails and costs as the
//! simulator, and an event counts only when every timing produced a trade
//! the recorder saw to its end, so the columns compare the same events.
//!
//! # Forward paths
//!
//! The pool's price at the default follower's fill instant, then 10 s to
//! 5 min later, with no costs and no exit rules. If the price reliably falls
//! after a KOL buy, the signal points the other way.
//!
//! Nothing here touches the network or the journal.

use crate::tape::decode::Side;
use crate::tape::replay::PairTape;
use crate::tape::sim::{simulate_entry_after, simulate_entry_at_print, Coverage, SimConfig, SimTrade};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

/// Forward horizons for the price path after the signal.
pub const HORIZONS_MS: [i64; 5] = [10_000, 30_000, 60_000, 120_000, 300_000];

/// One `smart_money_tx:<pair>` event.
#[derive(Debug, Clone, PartialEq)]
pub struct KolEvent {
    pub pair: String,
    /// When the recorder received the frame.
    pub recv_ms: i64,
    /// Axiom's `created_at`.
    pub created_ms: Option<i64>,
    pub is_buy: bool,
    pub signature: String,
    pub maker: String,
    pub handle: String,
    pub sol: f64,
    pub slot: Option<u64>,
}

impl KolEvent {
    pub fn from_frame(recv_ms: i64, content: &Value) -> Option<KolEvent> {
        let text = |k: &str| content.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        let is_buy = match content.get("type")?.as_str()? {
            "buy" => true,
            "sell" => false,
            _ => return None,
        };
        Some(KolEvent {
            pair: content.get("pair_address")?.as_str()?.to_string(),
            recv_ms,
            created_ms: content
                .get("created_at")
                .and_then(Value::as_str)
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.timestamp_millis()),
            is_buy,
            signature: text("signature"),
            maker: text("maker_address"),
            handle: text("kol_handle"),
            sol: content.get("total_sol").and_then(Value::as_f64).unwrap_or(0.0),
            slot: content.get("slot").and_then(Value::as_u64),
        })
    }
}

/// One KOL buy with every timing's outcome.
#[derive(Debug, Clone)]
pub struct EventOutcome {
    pub event: KolEvent,
    /// The KOL's own print on the pair's tape.
    pub kol_print_recv_ms: i64,
    /// Server timestamp on the KOL's print.
    pub kol_ts_ms: i64,
    /// Price the KOL got, vs the print before it: their own push.
    pub kol_push: Option<f64>,
    /// Pool price at the default follower's fill instant vs the KOL's print.
    pub move_to_follower_fill: f64,
    /// The pair's first KOL buy in the recorded tape.
    pub first_on_pair: bool,
    /// `(label, trade)` in timing order: before, with, then each signal delay.
    pub trades: Vec<(String, SimTrade)>,
    /// Pool price at `follower fill + h` vs at the follower fill, per
    /// [`HORIZONS_MS`]. `Some(-1.0)` when the liquidity was pulled by then;
    /// `None` when the recorder did not cover it.
    pub forward: Vec<Option<f64>>,
}

/// Why KOL buys fell out of the study, for the report.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Attrition {
    pub kol_buys: usize,
    pub no_tape: usize,
    pub print_not_found: usize,
    pub no_prior_print: usize,
    pub a_timing_not_simulable: usize,
    pub kept: usize,
}

fn price_at(tape: &PairTape, t: i64) -> Option<f64> {
    let i = tape.trades.partition_point(|(recv, _)| *recv <= t).checked_sub(1)?;
    Some(tape.trades[i].1.price_sol).filter(|p| *p > 0.0)
}

/// Every KOL buy, simulated at every timing. `latencies_ms` are the signal
/// delays to compare, entry only: every exit fills `cfg.sim.latency_ms` after
/// its decision, whatever the entry timing. `follower_ms` is the delay the
/// forward paths start from.
pub fn study(
    tapes: &BTreeMap<String, PairTape>,
    events: &[KolEvent],
    cfg: &SimConfig,
    cov: &Coverage,
    latencies_ms: &[i64],
    follower_ms: i64,
) -> (Vec<EventOutcome>, Attrition) {
    let mut out = Vec::new();
    let mut att = Attrition::default();
    let mut seen_pairs: HashSet<&str> = HashSet::new();

    let mut buys: Vec<&KolEvent> = events.iter().filter(|e| e.is_buy).collect();
    buys.sort_by_key(|e| e.recv_ms);
    for ev in buys {
        att.kol_buys += 1;
        let first_on_pair = seen_pairs.insert(ev.pair.as_str());
        let Some(tape) = tapes.get(&ev.pair) else {
            att.no_tape += 1;
            continue;
        };
        let found = tape.trades.iter().position(|(_, tr)| tr.signature == ev.signature && tr.side == Side::Buy && tr.wallet == ev.maker);
        let Some(k) = found.or_else(|| tape.trades.iter().position(|(_, tr)| tr.signature == ev.signature && tr.side == Side::Buy))
        else {
            att.print_not_found += 1;
            continue;
        };
        if k == 0 {
            att.no_prior_print += 1;
            continue;
        }
        let (kol_recv, kol) = &tape.trades[k];

        let mut trades = vec![
            ("before".to_string(), simulate_entry_at_print(tape, k - 1, cfg, cov)),
            ("with".to_string(), simulate_entry_at_print(tape, k, cfg, cov)),
        ];
        for &l in latencies_ms {
            trades.push((format!("signal+{l}"), simulate_entry_after(tape, ev.recv_ms, l, cfg, cov)));
        }
        let follower_fill = ev.recv_ms + follower_ms;
        let (Some(follower_px), true) = (price_at(tape, follower_fill), trades.iter().all(|(_, t)| t.as_ref().is_some_and(|t| !t.cut_by_gap)))
        else {
            att.a_timing_not_simulable += 1;
            continue;
        };
        let removed = tape.liquidity_removed_at();
        let forward = HORIZONS_MS
            .iter()
            .map(|&h| {
                let at = follower_fill + h;
                if removed.is_some_and(|r| r <= at) {
                    Some(-1.0)
                } else if cov.covers(follower_fill, at) {
                    price_at(tape, at).map(|p| p / follower_px - 1.0)
                } else {
                    None
                }
            })
            .collect();
        let prev = tape.trades[k - 1].1.price_sol;
        att.kept += 1;
        out.push(EventOutcome {
            event: ev.clone(),
            kol_print_recv_ms: *kol_recv,
            kol_ts_ms: kol.ts_ms,
            kol_push: (prev > 0.0 && kol.price_sol > 0.0).then(|| kol.price_sol / prev - 1.0),
            move_to_follower_fill: follower_px / kol.price_sol - 1.0,
            first_on_pair,
            trades: trades.into_iter().map(|(l, t)| (l, t.expect("checked above"))).collect(),
            forward,
        });
    }
    (out, att)
}

/// Mean outcome of one timing over a set of events.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TimingStat {
    pub n: usize,
    pub pairs: usize,
    pub mean_net: f64,
    pub median_net: f64,
    pub win_rate: f64,
    /// Fees, own impact and delay, each as a fraction of cost basis.
    pub fees: f64,
    pub impact: f64,
    pub delay: f64,
}

impl TimingStat {
    /// Net plus every friction: what the price move alone delivered.
    pub fn gross(&self) -> f64 {
        self.mean_net + self.fees + self.impact + self.delay
    }
}

pub fn timing_stat(events: &[&EventOutcome], timing: usize) -> TimingStat {
    let trades: Vec<&SimTrade> = events.iter().filter_map(|e| e.trades.get(timing).map(|(_, t)| t)).collect();
    if trades.is_empty() {
        return TimingStat::default();
    }
    let n = trades.len() as f64;
    let frac = |f: fn(&SimTrade) -> u64| trades.iter().map(|t| f(t) as f64 / t.cost_basis_lamports.max(1) as f64).sum::<f64>() / n;
    let mut nets: Vec<f64> = trades.iter().map(|t| t.net_pct()).collect();
    nets.sort_by(|a, b| a.total_cmp(b));
    TimingStat {
        n: trades.len(),
        pairs: trades.iter().map(|t| t.pair_address.as_str()).collect::<HashSet<_>>().len(),
        mean_net: nets.iter().sum::<f64>() / n,
        median_net: nets[nets.len() / 2],
        win_rate: nets.iter().filter(|x| **x > 0.0).count() as f64 / n,
        fees: frac(|t| t.fees_lamports),
        impact: frac(|t| t.impact_lamports),
        delay: frac(|t| t.latency_lamports),
    }
}

/// `(n, mean, median, share below zero, share pulled)` of one forward horizon.
pub fn forward_stat(events: &[&EventOutcome], h: usize) -> Option<(usize, f64, f64, f64, f64)> {
    let mut v: Vec<f64> = events.iter().filter_map(|e| e.forward.get(h).copied().flatten()).collect();
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let n = v.len() as f64;
    Some((
        v.len(),
        v.iter().sum::<f64>() / n,
        v[v.len() / 2],
        v.iter().filter(|x| **x < 0.0).count() as f64 / n,
        v.iter().filter(|x| **x <= -1.0).count() as f64 / n,
    ))
}

/// One row per kept KOL buy.
pub fn to_csv(events: &[EventOutcome]) -> String {
    let Some(first) = events.first() else { return String::new() };
    let mut s = String::from(
        "pair,signature,handle,kol_sol,slot,signal_recv_ms,created_ms,kol_ts_ms,kol_print_recv_ms,first_on_pair,kol_push,move_to_follower_fill",
    );
    for (label, _) in &first.trades {
        s.push_str(&format!(",net_{label},exit_{label}"));
    }
    for h in HORIZONS_MS {
        s.push_str(&format!(",fwd_{}s", h / 1000));
    }
    s.push('\n');
    let opt = |v: Option<f64>| v.map_or(String::new(), |x| format!("{x:.6}"));
    for e in events {
        let ev = &e.event;
        s.push_str(&format!(
            "{},{},{},{:.6},{},{},{},{},{},{},{},{:.6}",
            ev.pair,
            ev.signature,
            ev.handle.replace(',', " "),
            ev.sol,
            ev.slot.map_or(String::new(), |x| x.to_string()),
            ev.recv_ms,
            ev.created_ms.map_or(String::new(), |x| x.to_string()),
            e.kol_ts_ms,
            e.kol_print_recv_ms,
            e.first_on_pair,
            opt(e.kol_push),
            e.move_to_follower_fill
        ));
        for (_, t) in &e.trades {
            s.push_str(&format!(",{:.6},{}", t.net_pct(), t.final_reason()));
        }
        for f in &e.forward {
            s.push_str(&format!(",{}", opt(*f)));
        }
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::CostModel;
    use crate::risk::liveness::LivenessParams;
    use crate::risk::rails::RiskParams;
    use crate::strategy::exit::ExitParams;
    use crate::tape::decode::Trade;
    use serde_json::json;

    const T0: i64 = 1_789_953_000_000;

    fn print(recv: i64, sig: &str, wallet: &str, price: f64) -> (i64, Trade) {
        (
            recv,
            Trade {
                signature: sig.into(),
                wallet: wallet.into(),
                ts_ms: recv - 300,
                side: Side::Buy,
                price_sol: price,
                price_usd: price * 112.0,
                size_sol: 1.0,
                size_usd: 112.0,
                tokens: 1.0 / price,
                pool_sol_reserve: 80.0,
                pool_token_reserve: 80.0 / price,
                venue_id: 1,
                priority_fee_sol: 0.0,
                unknown_11: 0.0,
            },
        )
    }

    fn cfg() -> SimConfig {
        SimConfig {
            clip_lamports: 250_000_000,
            cost: CostModel::default(),
            risk: RiskParams::default(),
            exit: ExitParams::default(),
            liveness: LivenessParams::default(),
            sim: crate::tape::sim::SimParams {
                step_ms: 1_000,
                stale_exit_on_gap: false,
                lookback_ms: 0,
                adverse_vol_frac: 0.0,
                ..Default::default()
            },
        }
    }

    /// Flat, the KOL buys at +10 s and the price steps up 10% per second for
    /// 3 s, then drifts down to below the start.
    fn pumped() -> BTreeMap<String, PairTape> {
        let mut trades = vec![print(T0, "a", "x", 1.0e-6), print(T0 + 9_000, "b", "x", 1.0e-6)];
        trades.push(print(T0 + 10_000, "KOLSIG", "K", 1.1e-6));
        for (i, p) in [1.2, 1.3, 1.4].iter().enumerate() {
            trades.push(print(T0 + 11_000 + i as i64 * 1_000, &format!("u{i}"), "y", p * 1e-6));
        }
        for i in 0..400 {
            trades.push(print(T0 + 14_000 + i * 1_000, &format!("d{i}"), "z", (1.4 - i as f64 * 0.002).max(0.5) * 1e-6));
        }
        let tape = PairTape { pair_address: "P".into(), trades, lp_burned_pct: Some(100.0), ..Default::default() };
        BTreeMap::from([("P".to_string(), tape)])
    }

    fn event(recv_ms: i64) -> KolEvent {
        KolEvent {
            pair: "P".into(),
            recv_ms,
            created_ms: Some(recv_ms - 50),
            is_buy: true,
            signature: "KOLSIG".into(),
            maker: "K".into(),
            handle: "k".into(),
            sol: 1.0,
            slot: Some(1),
        }
    }

    #[test]
    fn the_earlier_the_entry_the_cheaper_the_fill_on_a_pump() {
        let cov = Coverage::whole((T0, T0 + 500_000));
        let (out, att) = study(&pumped(), &[event(T0 + 10_050)], &cfg(), &cov, &[0, 2_000], 2_000);
        assert_eq!(att.kept, 1, "{att:?}");
        let e = &out[0];
        let paid: Vec<f64> = e.trades.iter().map(|(_, t)| t.entry.effective_sol).collect();
        assert_eq!(e.trades.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>(), ["before", "with", "signal+0", "signal+2000"]);
        assert!(paid.windows(2).all(|w| w[0] <= w[1]), "each later timing pays at least as much: {paid:?}");
        assert!((e.kol_push.unwrap() - 0.1).abs() < 1e-9);
        assert!((e.move_to_follower_fill - (1.3 / 1.1 - 1.0)).abs() < 1e-9, "follower fills at +12.05 s, after the 1.3 print");
        assert!(e.forward[4].unwrap() < 0.0, "five minutes on, the drift has taken it below the follower's price");
    }

    #[test]
    fn a_buy_whose_print_is_not_on_the_tape_is_counted_not_guessed() {
        let cov = Coverage::whole((T0, T0 + 500_000));
        let mut ev = event(T0 + 10_050);
        ev.signature = "missing".into();
        let (out, att) = study(&pumped(), &[ev], &cfg(), &cov, &[2_000], 2_000);
        assert!(out.is_empty());
        assert_eq!(att.print_not_found, 1);
    }

    #[test]
    fn parses_the_recorded_frame_shape() {
        let c = json!({"created_at":"2026-09-21T03:40:48.065Z","maker_address":"M","signature":"S","total_sol":0.96,
            "type":"buy","pair_address":"P","slot":448936542,"kol_handle":"pump:gfree"});
        let e = KolEvent::from_frame(1_789_962_048_133, &c).unwrap();
        assert_eq!(e.created_ms, Some(1_789_962_048_065));
        assert_eq!((e.is_buy, e.slot, e.handle.as_str(), e.signature.as_str()), (true, Some(448_936_542), "pump:gfree", "S"));
    }
}
