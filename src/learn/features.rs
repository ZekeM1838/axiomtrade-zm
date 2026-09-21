//! Point-in-time signals for one pair at one instant.
//!
//! Every feature at `t` is computed only from frames that had ARRIVED by `t`
//! (`recv_ms <= t`). A feature that peeks past `t` makes any study of it
//! flatter the signal, which is the one mistake this module must not make;
//! there is a test for it.
//!
//! Sources, all already in the recorded tape:
//! - `t:<pair>` prints: price, size, side, **wallet**.
//! - `new_pairs`: the deployer wallet, launch platform, socials, LP burned,
//!   initial liquidity.
//! - `smart_money_tx:<pair>`: KOL trades (every recorded event carries a KOL
//!   handle).
//!
//! `td:<pair>` is recorded but NOT used: its rows carry dates months before
//! the token launched, and what they describe is unverified.

use crate::tape::decode::Side;
use crate::tape::flow::{FAST_HALFLIFE_MS, FLOW_WINDOW_MS, SLOW_HALFLIFE_MS, TOXICITY_BUCKET_SOL};
use crate::tape::replay::PairTape;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

const MIN_MS: i64 = 60_000;

/// What `new_pairs` said about a pair at launch.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PairMeta {
    pub deployer: Option<String>,
    /// `Pump V1`, `LaunchLab`, `Meteora AMM V2`, …
    pub protocol: String,
    /// Any of twitter / telegram / website present.
    pub has_socials: bool,
    /// 0-100.
    pub lp_burned_pct: Option<f64>,
    pub initial_liquidity_sol: Option<f64>,
}

impl PairMeta {
    pub fn from_new_pairs(content: &Value) -> Option<(String, PairMeta)> {
        let pair = content.get("pair_address")?.as_str()?.to_string();
        let text = |k: &str| content.get(k).and_then(Value::as_str).filter(|s| !s.trim().is_empty());
        Some((
            pair,
            PairMeta {
                deployer: text("deployer_address").map(String::from),
                protocol: text("protocol").unwrap_or("unknown").to_string(),
                has_socials: ["twitter", "telegram", "website"].iter().any(|k| text(k).is_some()),
                lp_burned_pct: content.get("lp_burned").and_then(Value::as_f64),
                initial_liquidity_sol: content.get("initial_liquidity_sol").and_then(Value::as_f64),
            },
        ))
    }
}

/// One KOL trade from `smart_money_tx:<pair>`.
#[derive(Debug, Clone, PartialEq)]
pub struct KolTrade {
    pub recv_ms: i64,
    pub is_buy: bool,
    pub sol: f64,
    pub maker: String,
}

impl KolTrade {
    pub fn from_frame(recv_ms: i64, content: &Value) -> Option<(String, KolTrade)> {
        let pair = content.get("pair_address")?.as_str()?.to_string();
        let is_buy = match content.get("type")?.as_str()? {
            "buy" => true,
            "sell" => false,
            _ => return None,
        };
        Some((
            pair,
            KolTrade {
                recv_ms,
                is_buy,
                sol: content.get("total_sol").and_then(Value::as_f64).unwrap_or(0.0),
                maker: content.get("maker_address").and_then(Value::as_str).unwrap_or_default().to_string(),
            },
        ))
    }
}

/// The signals at one instant. `numeric` keeps a fixed order, so every
/// sample lines up column for column.
#[derive(Debug, Clone, PartialEq)]
pub struct Features {
    pub numeric: Vec<(&'static str, Option<f64>)>,
    pub categorical: Vec<(&'static str, String)>,
}

impl Features {
    pub fn get(&self, name: &str) -> Option<f64> {
        self.numeric.iter().find(|(n, _)| *n == name).and_then(|(_, v)| *v)
    }
    pub fn category(&self, name: &str) -> Option<&str> {
        self.categorical.iter().find(|(n, _)| *n == name).map(|(_, v)| v.as_str())
    }
}

fn ratio(a: f64, b: f64) -> Option<f64> {
    (b > 0.0).then(|| a / b)
}

/// Signals for `tape` at instant `t`, from what had arrived by `t` only.
pub fn compute(tape: &PairTape, meta: Option<&PairMeta>, kol: &[KolTrade], t: i64) -> Features {
    let known = &tape.trades[..tape.trades.partition_point(|(recv, _)| *recv <= t)];
    let first = known.first().map(|(r, _)| *r);
    let last = known.last();
    let price = last.map(|(_, tr)| tr.price_sol);

    // Windows over the prints known at t, by arrival time.
    let since = |ms: i64| &known[known.partition_point(|(recv, _)| *recv < t - ms)..];
    let w1 = since(MIN_MS);
    let w5 = since(5 * MIN_MS);
    let prior5 = {
        let lo = known.partition_point(|(recv, _)| *recv < t - 10 * MIN_MS);
        let hi = known.partition_point(|(recv, _)| *recv < t - 5 * MIN_MS);
        &known[lo..hi]
    };
    let vol = |w: &[(i64, crate::tape::decode::Trade)]| w.iter().map(|(_, tr)| tr.size_sol).sum::<f64>();
    let buy_vol = |w: &[(i64, crate::tape::decode::Trade)]| {
        w.iter().filter(|(_, tr)| tr.side == Side::Buy).map(|(_, tr)| tr.size_sol).sum::<f64>()
    };
    let price_at_or_before = |ms: i64| known[..known.partition_point(|(recv, _)| *recv <= t - ms)].last().map(|(_, tr)| tr.price_sol);

    let holders = crate::tape::holders::profile(&tape.trades, t, crate::tape::holders::BUNDLE_WINDOW_MS);

    let mut by_buyer: HashMap<&str, f64> = HashMap::new();
    let mut sellers: HashSet<&str> = HashSet::new();
    for (_, tr) in w5 {
        match tr.side {
            Side::Buy => *by_buyer.entry(tr.wallet.as_str()).or_default() += tr.size_sol,
            Side::Sell => {
                sellers.insert(tr.wallet.as_str());
            }
        }
    }
    let top_buyer = by_buyer.values().cloned().fold(0.0_f64, f64::max);

    let running_high = known.iter().map(|(_, tr)| tr.price_sol).fold(0.0_f64, f64::max);
    let rv5 = {
        let prices: Vec<f64> = w5.iter().map(|(_, tr)| tr.price_sol).filter(|p| *p > 0.0).collect();
        let sum_sq: f64 = prices.windows(2).map(|w| (w[1] / w[0]).ln().powi(2)).sum();
        (prices.len() >= 2).then(|| sum_sq.sqrt())
    };

    let dev = meta.and_then(|m| m.deployer.as_deref());
    let (mut dev_sold, mut dev_bought) = (0.0, 0.0);
    if let Some(dev) = dev {
        for (_, tr) in known.iter().filter(|(_, tr)| tr.wallet == dev) {
            match tr.side {
                Side::Buy => dev_bought += tr.size_sol,
                Side::Sell => dev_sold += tr.size_sol,
            }
        }
    }

    let kol_known = &kol[..kol.partition_point(|k| k.recv_ms <= t)];
    let kol_buy: f64 = kol_known.iter().filter(|k| k.is_buy).map(|k| k.sol).sum();
    let kol_sell: f64 = kol_known.iter().filter(|k| !k.is_buy).map(|k| k.sol).sum();
    let kol_buyers = kol_known.iter().filter(|k| k.is_buy).map(|k| k.maker.as_str()).collect::<HashSet<_>>().len();

    // Longest silence in the last 5 minutes, the current one up to `t`
    // included: how close this pair has come to the 10 s `StaleMark` freeze.
    // A silence already running when the window opens counts from its edge.
    let max_gap_5m = first.map(|first| {
        let lo = t - 5 * MIN_MS;
        let from = known.partition_point(|(recv, _)| *recv < lo);
        let mut prev = if from > 0 { lo } else { first };
        let mut gap = 0;
        for (r, _) in &known[from..] {
            gap = gap.max(r - prev);
            prev = *r;
        }
        gap.max(t - prev)
    });

    let age_ms = first.map(|f| t - f);
    let numeric = vec![
        ("age_min", age_ms.map(|a| a as f64 / MIN_MS as f64)),
        ("pool_sol", last.map(|(_, tr)| tr.pool_sol_reserve)),
        ("mark_age_s", last.map(|(r, _)| (t - r) as f64 / 1000.0)),
        ("max_gap_5m_s", max_gap_5m.map(|g| g as f64 / 1000.0)),
        ("trades_1m", Some(w1.len() as f64)),
        ("volume_1m_sol", Some(vol(w1))),
        ("volume_5m_sol", Some(vol(w5))),
        ("volume_ratio_5m", age_ms.filter(|a| *a >= 10 * MIN_MS).and_then(|_| ratio(vol(w5), vol(prior5)))),
        ("buy_share_1m", ratio(buy_vol(w1), vol(w1))),
        ("buy_share_5m", ratio(buy_vol(w5), vol(w5))),
        ("net_flow_5m_sol", Some(2.0 * buy_vol(w5) - vol(w5))),
        ("unique_buyers_5m", Some(by_buyer.len() as f64)),
        ("unique_sellers_5m", Some(sellers.len() as f64)),
        ("top_buyer_share_5m", ratio(top_buyer, buy_vol(w5))),
        ("return_1m", price.zip(price_at_or_before(MIN_MS)).and_then(|(p, q)| ratio(p, q)).map(|r| r - 1.0)),
        ("return_5m", price.zip(price_at_or_before(5 * MIN_MS)).and_then(|(p, q)| ratio(p, q)).map(|r| r - 1.0)),
        ("from_high", price.and_then(|p| ratio(p, running_high)).map(|r| r - 1.0)),
        ("realized_vol_5m", rv5),
        // Flow, from the pair's bucketed book (`crate::tape::flow`). The three
        // sorting axes: is buying building, is the flow one-sided, and do the
        // prints explain the pool's reserve.
        ("buy_accel", tape.flow.buy_flow_acceleration(t, FLOW_WINDOW_MS, FAST_HALFLIFE_MS, SLOW_HALFLIFE_MS)),
        ("toxicity_vclock", tape.flow.volume_clock_toxicity(t, FLOW_WINDOW_MS, TOXICITY_BUCKET_SOL)),
        ("reserve_flow_gap", tape.flow.reserve_flow_gap(t, FLOW_WINDOW_MS)),
        // Who is holding, from the tape's own prints (`crate::tape::holders`).
        // A lower bound: only supply that traded while the bot was watching.
        ("top_holder_dump", Some(holders.top_holder_dump)),
        ("top5_dump", Some(holders.top5_dump)),
        ("launch_bundle_share", Some(holders.launch_bundle_share)),
        ("holder_wallets", Some(holders.holders as f64)),
        ("dev_sold_sol", dev.map(|_| dev_sold)),
        ("dev_net_sol", dev.map(|_| dev_bought - dev_sold)),
        ("kol_buy_sol", Some(kol_buy)),
        ("kol_net_sol", Some(kol_buy - kol_sell)),
        ("kol_buyers", Some(kol_buyers as f64)),
        ("lp_burned_pct", meta.and_then(|m| m.lp_burned_pct)),
        ("initial_liquidity_sol", meta.and_then(|m| m.initial_liquidity_sol)),
    ];
    let yes_no = |b: bool| if b { "yes" } else { "no" }.to_string();
    let categorical = vec![
        ("protocol", meta.map_or("unknown".into(), |m| m.protocol.clone())),
        ("has_socials", meta.map_or("unknown".into(), |m| yes_no(m.has_socials))),
        ("dev_has_sold", if dev.is_some() { yes_no(dev_sold > 0.0) } else { "unknown".into() }),
        ("kol_has_bought", yes_no(kol_buy > 0.0)),
    ];
    Features { numeric, categorical }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tape::decode::Trade;
    use serde_json::json;

    const T0: i64 = 1_789_953_000_000;

    fn print(recv: i64, wallet: &str, side: Side, price: f64, size: f64) -> (i64, Trade) {
        (
            recv,
            Trade {
                signature: format!("s{recv}{wallet}"),
                wallet: wallet.into(),
                ts_ms: recv,
                side,
                price_sol: price,
                price_usd: price * 112.0,
                size_sol: size,
                size_usd: size * 112.0,
                tokens: size / price,
                pool_sol_reserve: 50.0,
                pool_token_reserve: 50.0 / price,
                venue_id: 1,
                priority_fee_sol: 0.0,
                unknown_11: 0.0,
            },
        )
    }

    fn tape(trades: Vec<(i64, Trade)>) -> PairTape {
        PairTape { pair_address: "P".into(), trades, lp_burned_pct: Some(100.0), ..Default::default() }
    }

    fn meta() -> PairMeta {
        PairMeta { deployer: Some("DEV".into()), protocol: "Pump V1".into(), has_socials: true, lp_burned_pct: Some(100.0), initial_liquidity_sol: Some(30.0) }
    }

    /// The property that matters most: nothing that arrived after `t` may
    /// move any feature at `t`.
    #[test]
    fn features_at_t_ignore_everything_that_arrived_later() {
        let base = vec![
            print(T0, "A", Side::Buy, 1.0e-6, 1.0),
            print(T0 + 30_000, "B", Side::Sell, 0.9e-6, 0.5),
        ];
        let mut later = base.clone();
        later.push(print(T0 + 90_000, "DEV", Side::Sell, 5.0e-6, 9.0));
        let kol_later = [KolTrade { recv_ms: T0 + 90_000, is_buy: true, sol: 5.0, maker: "K".into() }];
        let at = T0 + 60_000;
        assert_eq!(compute(&tape(base), Some(&meta()), &[], at), compute(&tape(later), Some(&meta()), &kol_later, at));
    }

    #[test]
    fn order_flow_and_dev_and_kol_signals() {
        let t = T0 + 10 * 60_000;
        let trades = vec![
            print(T0, "DEV", Side::Buy, 1.0e-6, 2.0),
            print(t - 4 * 60_000, "A", Side::Buy, 1.0e-6, 3.0),
            print(t - 3 * 60_000, "B", Side::Buy, 1.1e-6, 1.0),
            print(t - 2 * 60_000, "DEV", Side::Sell, 1.2e-6, 1.5),
            print(t - 30_000, "C", Side::Sell, 1.1e-6, 1.0),
        ];
        let kol = [
            KolTrade { recv_ms: t - 60_000, is_buy: true, sol: 2.0, maker: "K1".into() },
            KolTrade { recv_ms: t - 50_000, is_buy: true, sol: 1.0, maker: "K2".into() },
            KolTrade { recv_ms: t - 40_000, is_buy: false, sol: 0.5, maker: "K1".into() },
        ];
        let f = compute(&tape(trades), Some(&meta()), &kol, t);
        assert_eq!(f.get("buy_share_5m"), Some(4.0 / 6.5));
        assert_eq!(f.get("net_flow_5m_sol"), Some(4.0 - 2.5));
        assert_eq!(f.get("unique_buyers_5m"), Some(2.0));
        assert_eq!(f.get("top_buyer_share_5m"), Some(0.75));
        assert_eq!(f.get("dev_sold_sol"), Some(1.5));
        assert_eq!(f.get("dev_net_sol"), Some(0.5));
        assert_eq!(f.category("dev_has_sold"), Some("yes"));
        assert_eq!(f.get("kol_buy_sol"), Some(3.0));
        assert_eq!(f.get("kol_net_sol"), Some(2.5));
        assert_eq!(f.get("kol_buyers"), Some(2.0));
        assert!((f.get("from_high").unwrap() - (1.1 / 1.2 - 1.0)).abs() < 1e-12);
        assert_eq!(f.get("mark_age_s"), Some(30.0));
        assert_eq!(f.category("protocol"), Some("Pump V1"));
    }

    #[test]
    fn max_gap_counts_the_current_silence_and_ignores_gaps_older_than_five_minutes() {
        let t = T0 + 10 * 60_000;
        let trades = vec![
            print(T0, "A", Side::Buy, 1e-6, 1.0),
            print(T0 + 60_000, "A", Side::Buy, 1e-6, 1.0), // a 60 s gap, 9 minutes before t
            print(t - 200_000, "B", Side::Buy, 1e-6, 1.0),
            print(t - 188_000, "C", Side::Buy, 1e-6, 1.0), // 12 s
            print(t - 3_000, "D", Side::Buy, 1e-6, 1.0),
        ];
        let f = compute(&tape(trades.clone()), None, &[], t);
        assert_eq!(f.get("max_gap_5m_s"), Some(185.0), "t-188 s to t-3 s is the longest inside the window");
        let quiet = compute(&tape(trades), None, &[], t + 190_000);
        assert_eq!(quiet.get("max_gap_5m_s"), Some(193.0), "the silence since the last print counts");
    }

    #[test]
    fn a_pair_younger_than_ten_minutes_has_no_volume_ratio() {
        let t = T0 + 6 * 60_000;
        let trades = vec![print(T0, "A", Side::Buy, 1e-6, 1.0), print(t - 1_000, "B", Side::Buy, 1e-6, 1.0)];
        assert_eq!(compute(&tape(trades), None, &[], t).get("volume_ratio_5m"), None);
    }

    #[test]
    fn without_a_known_deployer_dev_signals_are_missing_not_zero() {
        let trades = vec![print(T0, "A", Side::Sell, 1e-6, 1.0)];
        let f = compute(&tape(trades), None, &[], T0 + 1_000);
        assert_eq!(f.get("dev_sold_sol"), None);
        assert_eq!(f.category("dev_has_sold"), Some("unknown"));
    }

    #[test]
    fn new_pairs_and_kol_frames_parse() {
        let np = json!({"pair_address":"P1","deployer_address":"D","protocol":"LaunchLab","twitter":null,"telegram":"t.me/x","website":"","lp_burned":100,"initial_liquidity_sol":84.99});
        let (pair, m) = PairMeta::from_new_pairs(&np).unwrap();
        assert_eq!(pair, "P1");
        assert_eq!(m.deployer.as_deref(), Some("D"));
        assert!(m.has_socials, "telegram counts; an empty website does not");
        assert_eq!(m.lp_burned_pct, Some(100.0));

        let k = json!({"pair_address":"P1","type":"sell","total_sol":0.5,"maker_address":"K"});
        let (pair, kt) = KolTrade::from_frame(T0, &k).unwrap();
        assert_eq!((pair.as_str(), kt.is_buy, kt.sol), ("P1", false, 0.5));
    }
}
