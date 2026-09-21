//! Operator binary.
//!
//! - `doctor` verifies what must be true before any trading code may run,
//!   and refuses loudly when it is not.
//! - `replay` runs recorded tape through the entry gate. Read-only.
//! - `sim` paper-trades the recorded tape: gate entries, real exit engine,
//!   pessimistic fills. Training vs held-out period. Read-only.
//! - `sweep` runs a grid of rule variants and answers the Phase 0 gate. Read-only.
//! - `study` measures which signals separate winning entries from losing ones. Read-only.
//! - `expect` fits a measured `E[R]` on the training period and asks whether it
//!   clears each candidate's own `F_total` out of sample. Read-only.
//! - `kol` times entries on smart-money buys, from front-run to follower delay. Read-only.
//! - `kill [--flatten] [reason]` / `resume` set and clear the kill-switch
//!   sentinels.
//!
//! Nothing here places an order.

use axiomtrade_rs::cost::{lamports_to_sol, CostModel, MevPolicy};
use axiomtrade_rs::journal::{Journal, Origin, SCHEMA_VERSION};
use axiomtrade_rs::risk::kill::{KillState, KillSwitch};
use axiomtrade_rs::risk::rails::{utc_day, RiskParams};

const USAGE: &str =
    "usage: trader [doctor | replay | sim [--csv PATH] [--latency MS] [--lp-fee-pct P] [--adverse-pct P] [--mev never|exits|both] | sweep [--quick] [--csv PATH] [--top N] [--min-trades N] [--min-holdout N] [--threads N] | study [--csv PATH] [--no-stale] | expect [--signals N] | kol [--csv PATH] [--no-stale] | kill [--flatten] [reason] | resume]";

fn main() {
    // Never `dotenv().ok()`: a bad line silently drops every key after it.
    let env_problem = axiomtrade_rs::utils::env_loader::load_dotenv_strict().err();
    if let Some(p) = &env_problem {
        eprintln!("\n  !! {p}\n");
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("doctor");
    match cmd {
        "doctor" => doctor(env_problem),
        "replay" => replay_cmd(),
        "sim" => sim_cmd(&args[1..]),
        "sweep" => sweep_cmd(&args[1..]),
        "study" => study_cmd(&args[1..]),
        "expect" => expect_cmd(&args[1..]),
        "kol" => kol_cmd(&args[1..]),
        "kill" => kill_cmd(&args[1..]),
        "resume" => resume_cmd(),
        other => {
            eprintln!("unknown command: {other}");
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Engage the kill switch. `--flatten` exits every position at market, then
/// halts; plain `kill` stops new entries and keeps managing open ones.
fn kill_cmd(args: &[String]) {
    let flatten = args.iter().any(|a| a == "--flatten");
    let reason: Vec<&str> = args.iter().filter(|a| *a != "--flatten").map(String::as_str).collect();
    let reason = if reason.is_empty() { "operator".to_string() } else { reason.join(" ") };

    let k = KillSwitch::from_env();
    let (res, path, what) = if flatten {
        (k.engage_flatten(&reason, now_ms()), &k.flatten_path, "FLATTEN: exit everything at market, then halt")
    } else {
        (k.engage_halt(&reason, now_ms()), &k.halt_path, "HALT: no new entries, open positions still managed")
    };
    match res {
        Ok(()) => println!("kill switch engaged — {what}\n  sentinel {}\n  reason   {reason}", path.display()),
        Err(e) => {
            eprintln!("could not write {}: {e}", path.display());
            eprintln!("the kill switch is NOT engaged");
            std::process::exit(1);
        }
    }
}

fn resume_cmd() {
    let k = KillSwitch::from_env();
    let before = k.state();
    if let Err(e) = k.clear() {
        eprintln!("could not clear kill switch: {e}");
        std::process::exit(1);
    }
    match (before, k.state()) {
        (KillState::Run, _) => println!("kill switch was not engaged; nothing to clear"),
        (_, KillState::Run) => println!("kill switch cleared (was {before:?}). Entries may resume."),
        (_, still) => {
            eprintln!("kill switch still reads {still:?} after clearing — check permissions on the sentinel paths");
            std::process::exit(1);
        }
    }
}

/// Replay recorded tape through the short gate. Reads only; never trades.
fn replay_cmd() {
    use axiomtrade_rs::risk::liveness::LivenessParams;
    use axiomtrade_rs::strategy::gate::{Gate, GateContext, GateParams, UnavailablePolicy};
    use axiomtrade_rs::tape::replay::{build_pair_tapes, gap_profile, replay, StoredFrame};

    let risk = match RiskParams::from_env() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("risk parameters invalid: {e}");
            std::process::exit(1);
        }
    };

    let journal_path = env_or("JOURNAL_PATH", "./data/journal.sqlite");
    let journal = match Journal::open(&journal_path) {
        Ok(j) => j,
        Err(e) => {
            eprintln!("cannot open journal {journal_path}: {e}");
            std::process::exit(1);
        }
    };

    let rows = journal.read_trade_frames(None, None).unwrap_or_default();
    if rows.is_empty() {
        println!("no trade frames recorded yet.");
        println!("run the recorder first:  cargo run --bin recorder -- --minutes 30");
        return;
    }

    let frames: Vec<StoredFrame> = rows
        .into_iter()
        .map(|(room, recv_ms, content)| StoredFrame { room, recv_ms, content })
        .collect();
    let mut tapes = build_pair_tapes(&frames);

    // Launch facts live in `new_pairs`, not in the trade rooms. Without them
    // `liquidity_locked` is Unavailable on EVERY evaluation and rejects every
    // candidate, so a replay that skipped this reported "would-enter 0" and
    // blamed a gate rule for missing data.
    for (_, _, raw) in journal.read_frames_by_kind("new_pairs").unwrap_or_default() {
        let Some(content) = serde_json::from_str::<serde_json::Value>(&raw).ok().and_then(|v| v.get("content").cloned())
        else {
            continue;
        };
        if let Some((pair, meta)) = axiomtrade_rs::learn::features::PairMeta::from_new_pairs(&content) {
            if let Some(tape) = tapes.get_mut(&pair) {
                tape.lp_burned_pct = meta.lp_burned_pct;
            }
        }
    }
    let with_launch = tapes.values().filter(|t| t.lp_burned_pct.is_some()).count();

    // The trade tape carries no creator or holder data, so those predicates
    // are made permissive here — and the banner below says so, because a
    // replay that silently skipped two safety checks would overstate what it
    // tested.
    let gate = Gate::short_gate()
        .with_policy("creator_risk", UnavailablePolicy::Permissive)
        .with_policy("concentration", UnavailablePolicy::Permissive);

    let clip = risk.clip_lamports;

    let (decisions, s) = replay(&tapes, &gate, 5_000, |_, now| GateContext {
        cost: CostModel::default(),
        clip_lamports: clip,
        now_ms: now,
        params: GateParams::default(),
        mint_entries_ms: vec![],
        mint_last_exit_ms: None,
    });

    println!("replay — READ ONLY, simulates gate decisions, places no orders\n");
    if let Ok(Some((a, b))) = journal.tape_span() {
        println!("  tape span        {:.1} minutes", (b - a) as f64 / 60_000.0);
    }
    println!("  pairs            {}  ({with_launch} with launch data, the rest cannot pass liquidity_locked)", s.pairs);
    println!("  evaluations      {}  (every 5s per pair)", s.evaluations);
    // Ticks, then the opportunities behind them: the gate says yes for as long
    // as a window lasts, and one window is one trade, not one per tick.
    let mut by_pair: std::collections::BTreeMap<&str, Vec<i64>> = std::collections::BTreeMap::new();
    for d in decisions.iter().filter(|d| d.entered) {
        by_pair.entry(&d.pair_address).or_default().push(d.as_of_ms);
    }
    let windows: usize = by_pair
        .values()
        .map(|ts| 1 + ts.windows(2).filter(|w| w[1] - w[0] > 5 * 60_000).count())
        .sum();
    println!(
        "  would-enter      {} ticks — {windows} opportunity window(s) on {} pair(s), 5 min apart",
        s.entries,
        by_pair.len()
    );
    println!("  decode errors    {}", s.decode_errors);

    println!("\n  !! creator_risk and concentration have no source in the trade tape.");
    println!("     They ran PERMISSIVE: this replay did not test them.");

    println!("\n  first-blocker breakdown:");
    for (v, n) in &s.verdicts {
        println!("    {n:>7}  {v}");
    }
    println!("\n  every blocker (a rejection can have several):");
    for (p, n) in &s.blocker_counts {
        println!("    {n:>7}  {p}");
    }
    println!("\n  inactive (could not run):");
    for (p, n) in &s.inactive_counts {
        let pct = 100.0 * *n as f64 / s.evaluations.max(1) as f64;
        println!("    {n:>7}  {p:<14} {pct:>5.1}% of evaluations");
    }

    let entries: Vec<_> = decisions.iter().filter(|d| d.entered).collect();
    if !entries.is_empty() {
        println!("\n  first would-enter moments (up to 5):");
        for d in entries.iter().take(5) {
            println!("    {}  {}", d.as_of_ms, &d.pair_address[..d.pair_address.len().min(12)]);
        }
    }

    // How often would the StaleMark age rule fire on a healthy-but-quiet
    // pair? Each firing is a forced exit and a full round trip.
    let limit = LivenessParams::default().mark_max_age_ms;
    let g = gap_profile(&tapes, limit);
    let secs = |v: Option<i64>| v.map_or("-".to_string(), |ms| format!("{:.1}s", ms as f64 / 1000.0));
    println!("\n  gaps between prints (server clock, per pair)");
    println!("    gaps             {} across {} pairs", g.gaps, g.pairs);
    println!(
        "    p50 / p90 / p99  {} / {} / {}   max {}",
        secs(g.p50_ms),
        secs(g.p90_ms),
        secs(g.p99_ms),
        secs(g.max_ms)
    );
    println!(
        "    over {}s         {} gaps, in {} of {} pairs",
        limit / 1000,
        g.over_threshold,
        g.pairs_with_gap_over,
        g.pairs
    );
    if let Some(rate) = g.per_pair_hour() {
        println!("\n  !! StaleMark with no confirmation source exits after {}s without a print.", limit / 1000);
        println!("     On this tape that rule fires ~{rate:.1} times per hour a position is held.");
    }

    println!("\n  a would-enter is NOT a fill. Fill simulation and the transfer test come later.");
}

/// Paper-trade the recorded tape. Reads only; never trades, never writes the
/// journal. `--csv PATH` exports every simulated trade.
fn sim_cmd(args: &[String]) {
    use axiomtrade_rs::risk::liveness::LivenessParams;
    use axiomtrade_rs::strategy::exit::ExitParams;
    use axiomtrade_rs::strategy::gate::{Gate, GateParams, UnavailablePolicy};
    use axiomtrade_rs::tape::sim::{gate_policy, simulate_all, split_at, summarize, to_csv, SimConfig, SimParams, SimSummary};

    let flag = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let fail = |msg: String| -> ! {
        eprintln!("{msg}");
        std::process::exit(1)
    };
    let risk = RiskParams::from_env().unwrap_or_else(|e| fail(format!("risk parameters invalid: {e}")));
    let exit = ExitParams::from_env().unwrap_or_else(|e| fail(format!("exit parameters invalid: {e}")));
    let mut sim = sim_params_from_flags(args);

    let Some((tapes, span, cov)) = load_recorded_tape() else { return };

    let gate_params = GateParams {
        fill_latency_ms: sim.latency_ms,
        lp_fee_rate: sim.lp_fee_rate,
        adverse_vol_frac: sim.adverse_vol_frac,
        adverse_window_ms: sim.adverse_window_ms,
        ..GateParams::default()
    };
    // The gate's history: two volume windows, or the vol window if longer.
    sim.lookback_ms = (gate_params.volume_window_minutes * 2.0).max(gate_params.vol_window_minutes) as i64 * 60_000;

    let gate = Gate::short_gate()
        .with_policy("creator_risk", UnavailablePolicy::Permissive)
        .with_policy("concentration", UnavailablePolicy::Permissive);
    // `--mev never|exits|both`: the Jito tip is 0.004 SOL on a tipped leg,
    // 1.6% of a 0.25 SOL clip, and whether it buys anything is unmeasured.
    let mev = match flag("--mev").as_deref() {
        None | Some("exits") => MevPolicy::ExitsOnly,
        Some("never") => MevPolicy::Never,
        Some("both") => MevPolicy::BothSides,
        Some(other) => fail(format!("--mev {other:?}: expected never, exits or both")),
    };
    let cost = CostModel { mev_policy: mev, ..CostModel::default() };
    let cfg = SimConfig {
        clip_lamports: risk.clip_lamports,
        cost,
        risk: risk.clone(),
        exit,
        liveness: LivenessParams::default(),
        sim: sim.clone(),
    };

    let policy = || gate_policy(&gate, cost, risk.clip_lamports, gate_params.clone());
    let trades = simulate_all(&tapes, &mut policy(), &cfg, &cov);
    let no_stale_cfg = SimConfig { sim: SimParams { stale_exit_on_gap: false, ..sim.clone() }, ..cfg.clone() };
    let no_stale = simulate_all(&tapes, &mut policy(), &no_stale_cfg, &cov);
    // What the recorder's REST mark confirmations are worth (TODOS #9): the
    // same run with them ignored.
    let confirmations: usize = tapes.values().map(|t| t.confirmations.len()).sum();
    let confirmed_pairs = tapes.values().filter(|t| !t.confirmations.is_empty()).count();
    let no_confirm = (confirmations > 0).then(|| {
        let c = SimConfig { sim: SimParams { use_confirmations: false, ..sim.clone() }, ..cfg.clone() };
        simulate_all(&tapes, &mut policy(), &c, &cov)
    });

    // Split by RECORDED time, so dead time between runs is not a "period".
    const HOLDOUT: f64 = 0.30;
    let split = cov.time_at_fraction(1.0 - HOLDOUT);
    let (train, holdout) = split_at(&trades, split);
    let all: Vec<_> = trades.iter().collect();

    println!("sim — PAPER TRADES ON RECORDED TAPE. READ ONLY: no orders, no journal writes\n");
    println!(
        "  tape             {:.1} min recorded in {} session(s) over {:.1} min, {} pairs",
        cov.covered_ms() as f64 / 60_000.0,
        cov.sessions().len(),
        (span.1 - span.0) as f64 / 60_000.0,
        tapes.len()
    );
    println!("  split            training: first 70% of recorded time, held out: last 30%");
    println!(
        "  entries need     {} min of recorded history before the decision (gate lookback)",
        sim.lookback_ms / 60_000
    );
    println!(
        "  fills            pessimistic: {} ms latency, worse of decision/fill mark, own impact, measured fees",
        sim.latency_ms
    );
    println!("  clip             {} SOL", lamports_to_sol(risk.clip_lamports));
    println!("  mev policy       {}", match mev {
        MevPolicy::Never => "no Jito tip",
        MevPolicy::ExitsOnly => "Jito tip on exits only (0.004 SOL a sell)",
        MevPolicy::BothSides => "Jito tip on both legs",
    });
    println!(
        "  portfolio        max {} concurrent, daily loss cap {:.4} SOL — enforced across pairs by Rails",
        risk.max_concurrent,
        lamports_to_sol(risk.daily_loss_cap_lamports)
    );
    if sim.lp_fee_rate > 0.0 {
        println!("  AMM LP fee       {:.2}% per leg (assumed, unmeasured)", sim.lp_fee_rate * 100.0);
    }
    println!("  adverse          {}", adverse_line(&sim));

    let sol = |l: f64| l / 1e9;
    let show = |label: &str, s: &SimSummary| {
        println!("\n  {label}");
        if s.trades == 0 {
            println!("    no completed trades ({} cut short by recorder gaps)", s.cut_by_gap);
            return;
        }
        println!(
            "    trades {:>4}   wins {:>4} ({:.0}%)   (+{} cut short by recorder gaps, excluded)",
            s.trades,
            s.wins,
            100.0 * s.wins as f64 / s.trades as f64,
            s.cut_by_gap
        );
        println!(
            "    net total {:+.4} SOL   mean {:+.4} SOL ({:+.1}%)   median {:+.4} SOL",
            sol(s.net_total_lamports as f64),
            sol(s.mean_net_lamports),
            s.mean_net_pct * 100.0,
            sol(s.median_net_lamports)
        );
        println!(
            "    best {:+.4}   worst {:+.4}   mean hold {:.1} min",
            sol(s.best_lamports as f64),
            sol(s.worst_lamports as f64),
            s.mean_hold_ms / 60_000.0
        );
        println!(
            "    paid: fees {:.4}  own impact {:.4}  latency {:.4}  adverse {:.4} SOL",
            sol(s.fees_lamports as f64),
            sol(s.impact_lamports as f64),
            sol(s.latency_lamports as f64),
            sol(s.adverse_lamports as f64)
        );
        if s.confirmed_marks > 0 {
            println!("    stale exits prevented by a confirmed mark: {}", s.confirmed_marks);
        }
        let hits: Vec<String> = s
            .exit_hits
            .iter()
            .map(|(r, n)| format!("{r} {:.0}%", 100.0 * *n as f64 / s.trades as f64))
            .collect();
        println!("    exit targets hit: {}", hits.join(", "));
    };
    show("ALL", &summarize(&all));
    show("TRAINING (first 70%)", &summarize(&train));
    show("HELD OUT (last 30%) — the number that counts", &summarize(&holdout));

    let ns = summarize(&no_stale.iter().collect::<Vec<_>>());
    println!(
        "\n  without the StaleMark gap rule: {} trades, net {:+.4} SOL (mean {:+.1}%)",
        ns.trades,
        sol(ns.net_total_lamports as f64),
        ns.mean_net_pct * 100.0
    );
    println!("  (a hint at what a mark-confirmation source is worth, TODOS #9. Not like for like:");
    println!("   holding through silences cuts more trades at recorder gaps, and those are excluded)");

    match &no_confirm {
        Some(nc) => {
            let s = summarize(&nc.iter().collect::<Vec<_>>());
            println!(
                "\n  mark confirmations   {confirmations} REST prices on {confirmed_pairs} pair(s), used where they agree with the mark"
            );
            println!(
                "  ignoring them: {} trades, net {:+.4} SOL (mean {:+.1}%)",
                s.trades,
                sol(s.net_total_lamports as f64),
                s.mean_net_pct * 100.0
            );
        }
        None => println!(
            "\n  mark confirmations   none on this tape — record with a recorder that polls them (PRICE_POLL_MS)"
        ),
    }

    println!("\n  !! creator_risk and concentration ran PERMISSIVE: the tape has no data for them.");
    if sim.lp_fee_rate == 0.0 {
        println!("  !! The AMM's own LP fee is unmeasured and not charged (try --lp-fee-pct 0.5).");
    }
    println!("  !! Adverse selection is only a flat assumed penalty; competing for fills is not modelled.");
    println!("     A profitable simulation is necessary, not sufficient.");

    if let Some(path) = flag("--csv") {
        match std::fs::write(&path, to_csv(&trades)) {
            Ok(()) => println!("\n  wrote {} trades to {path}", trades.len()),
            Err(e) => fail(format!("could not write {path}: {e}")),
        }
    }
}

fn fail(msg: String) -> ! {
    eprintln!("{msg}");
    std::process::exit(1)
}

fn flag_value(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

/// The adverse-selection assumption, for a banner.
fn adverse_line(sim: &axiomtrade_rs::tape::sim::SimParams) -> String {
    if sim.adverse_vol_frac > 0.0 {
        format!(
            "a buy into a rise over {} s fills worse by {:.0}% of that window's realized vol (assumed)",
            sim.adverse_window_ms / 1000,
            sim.adverse_vol_frac * 100.0
        )
    } else {
        "off (--adverse-pct 0)".into()
    }
}

/// `--latency MS`, `--lp-fee-pct P` and `--adverse-pct P`, shared by `sim` and `sweep`.
fn sim_params_from_flags(args: &[String]) -> axiomtrade_rs::tape::sim::SimParams {
    let mut sim = axiomtrade_rs::tape::sim::SimParams::default();
    if let Some(ms) = flag_value(args, "--latency") {
        sim.latency_ms = ms.parse().unwrap_or_else(|_| fail(format!("--latency {ms:?} is not milliseconds")));
    }
    if let Some(pct) = flag_value(args, "--lp-fee-pct") {
        let v: f64 = pct.parse().unwrap_or_else(|_| fail(format!("--lp-fee-pct {pct:?} is not a percentage")));
        if !(0.0..=10.0).contains(&v) {
            fail(format!("--lp-fee-pct {v} is out of range (0-10)"));
        }
        sim.lp_fee_rate = v / 100.0;
    }
    if let Some(pct) = flag_value(args, "--adverse-pct") {
        let v: f64 = pct.parse().unwrap_or_else(|_| fail(format!("--adverse-pct {pct:?} is not a percentage")));
        if !(0.0..=100.0).contains(&v) {
            fail(format!("--adverse-pct {v} is out of range (0-100)"));
        }
        sim.adverse_vol_frac = v / 100.0;
    }
    let gate = axiomtrade_rs::strategy::gate::GateParams::default();
    // The gate's history: two volume windows, or the vol window if longer.
    sim.lookback_ms = (gate.volume_window_minutes * 2.0).max(gate.vol_window_minutes) as i64 * 60_000;
    sim
}

/// The recorded tape, decoded, with where the recorder was actually
/// receiving. `None` (after saying so) when nothing is recorded yet.
fn load_recorded_tape() -> Option<(
    std::collections::BTreeMap<String, axiomtrade_rs::tape::replay::PairTape>,
    (i64, i64),
    axiomtrade_rs::tape::sim::Coverage,
)> {
    use axiomtrade_rs::tape::replay::{build_pair_tapes, StoredFrame};
    let journal_path = env_or("JOURNAL_PATH", "./data/journal.sqlite");
    let journal = Journal::open(&journal_path).unwrap_or_else(|e| fail(format!("cannot open journal {journal_path}: {e}")));
    let rows = journal.read_trade_frames(None, None).unwrap_or_default();
    let (Ok(Some(span)), false) = (journal.tape_span(), rows.is_empty()) else {
        println!("no trade frames recorded yet.");
        println!("run the recorder first:  cargo run --bin recorder -- --minutes 30");
        return None;
    };
    let mut frames: Vec<StoredFrame> =
        rows.into_iter().map(|(room, recv_ms, content)| StoredFrame { room, recv_ms, content }).collect();
    // Mark confirmations are their own room kind, so they are not in the trade
    // frames: without this the tape carries no confirmations and the sim
    // silently reports it has none (TODOS #9).
    frames.extend(
        journal
            .read_frames_by_kind("pair_price")
            .unwrap_or_default()
            .into_iter()
            .map(|(room, recv_ms, content)| StoredFrame { room, recv_ms, content }),
    );
    // Nothing is simulated across a silence: 10 s with no frame from any room
    // is the recorder down, not a quiet market.
    let gaps = journal.coverage_gaps(10_000).unwrap_or_else(|e| fail(format!("cannot read coverage: {e}")));
    let mut tapes = build_pair_tapes(&frames);

    // Launch facts the gate reads (LP burned) come from `new_pairs`, not from
    // the trade rooms.
    for (_, _, raw) in journal.read_frames_by_kind("new_pairs").unwrap_or_default() {
        let Some(content) = serde_json::from_str::<serde_json::Value>(&raw).ok().and_then(|v| v.get("content").cloned())
        else {
            continue;
        };
        if let Some((pair, meta)) = axiomtrade_rs::learn::features::PairMeta::from_new_pairs(&content) {
            if let Some(tape) = tapes.get_mut(&pair) {
                tape.lp_burned_pct = meta.lp_burned_pct;
            }
        }
    }
    Some((tapes, span, axiomtrade_rs::tape::sim::Coverage::from_gaps(span, &gaps)))
}

/// Sweep rule variants over the recorded tape and answer the Phase 0 gate.
/// Reads only. Run it with `--release`: a debug build is ~10x slower.
fn sweep_cmd(args: &[String]) {
    use axiomtrade_rs::risk::liveness::LivenessParams;
    use axiomtrade_rs::strategy::exit::ExitParams;
    use axiomtrade_rs::strategy::gate::GateParams;
    use axiomtrade_rs::tape::sim::SimConfig;
    use axiomtrade_rs::tape::sweep::{phase0_verdict, rank_by_training, run_sweep, to_csv, Axes};

    let num = |name: &str, default: usize| -> usize {
        flag_value(args, name).map_or(default, |v| v.parse().unwrap_or_else(|_| fail(format!("{name} {v:?} is not a number"))))
    };
    let top = num("--top", 10);
    let min_train = num("--min-trades", 10);
    let min_holdout = num("--min-holdout", 5);
    // Leave a core for the recorder, which may be running.
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
    let threads = num("--threads", cores.saturating_sub(1).max(1));

    let risk = RiskParams::from_env().unwrap_or_else(|e| fail(format!("risk parameters invalid: {e}")));
    let exit = ExitParams::from_env().unwrap_or_else(|e| fail(format!("exit parameters invalid: {e}")));
    let sim = sim_params_from_flags(args);
    let Some((tapes, span, cov)) = load_recorded_tape() else { return };

    let axes = if args.iter().any(|a| a == "--quick") { Axes::quick() } else { Axes::standard() };
    let variants = axes.variants(&GateParams {
        fill_latency_ms: sim.latency_ms,
        lp_fee_rate: sim.lp_fee_rate,
        adverse_vol_frac: sim.adverse_vol_frac,
        adverse_window_ms: sim.adverse_window_ms,
        ..GateParams::default()
    }, &exit);
    let base = SimConfig {
        clip_lamports: risk.clip_lamports,
        cost: CostModel::default(),
        risk,
        exit,
        liveness: LivenessParams::default(),
        sim: sim.clone(),
    };
    let split = cov.time_at_fraction(0.70);

    println!("sweep — RULE VARIANTS ON RECORDED TAPE. READ ONLY: no orders, no journal writes\n");
    println!(
        "  tape             {:.1} min recorded in {} session(s) over {:.1} min, {} pairs",
        cov.covered_ms() as f64 / 60_000.0,
        cov.sessions().len(),
        (span.1 - span.0) as f64 / 60_000.0,
        tapes.len()
    );
    let gate_settings =
        axes.gate_multiple.len() * axes.volume_ratio_min.len() * axes.min_liquidity_sol.len() * axes.clip_sol.len();
    println!("  variants         {} ({gate_settings} gate settings), {threads} threads", variants.len());
    println!("  protocol         rank on the first 70% of recorded time; the verdict reads the best one's last 30%");
    println!("  fills            {} ms latency, worse-of-two marks, own impact, measured fees", sim.latency_ms);
    println!("  adverse          {}", adverse_line(&sim));
    if cfg!(debug_assertions) {
        println!("  !! debug build: slow. Use:  cargo run --release --bin trader -- sweep");
    }
    println!();

    let started = std::time::Instant::now();
    let results = run_sweep(&tapes, &cov, &variants, &base, split, threads, &|done, total| {
        eprint!("\r  gate settings    {done}/{total} done ({:.0}s)   ", started.elapsed().as_secs_f64());
    });
    eprintln!();

    let ranked = rank_by_training(&results, min_train);
    let pct = |x: f64| format!("{:+.1}%", x * 100.0);
    let sol = |l: f64| format!("{:+.4}", l / 1e9);
    println!("\n  top {} by TRAINING expectancy (min {min_train} training trades)", top.min(ranked.len()));
    println!("    {:>3}  {:>5} {:>8} {:>9}  {:>5} {:>8} {:>9}  rules", "#", "train", "mean", "total", "held", "mean", "total");
    for (i, r) in ranked.iter().take(top).enumerate() {
        println!(
            "    {:>3}  {:>5} {:>8} {:>9}  {:>5} {:>8} {:>9}  {}",
            i + 1,
            r.train.trades,
            pct(r.train.mean_net_pct),
            sol(r.train.net_total_lamports as f64),
            r.holdout.trades,
            if r.holdout.trades > 0 { pct(r.holdout.mean_net_pct) } else { "-".into() },
            sol(r.holdout.net_total_lamports as f64),
            r.variant.label()
        );
    }

    let v = phase0_verdict(&results, min_train, min_holdout);
    println!("\n  PHASE 0 GATE — does any setting clear cost on data it was not chosen on?");
    println!("    {} variants, {} with {min_train}+ training trades, {} positive in training, {} positive in both periods",
        v.variants, v.eligible, v.positive_in_training, v.positive_in_both);
    if let Some(c) = &v.chosen {
        println!("    chosen on training: {c}");
    }
    println!("    {}  {}", if v.passes { "PASS" } else { "NOT YET" }, v.reason);
    println!("\n  !! \"positive in both\" is context, not the verdict: picking the best held-out number");
    println!("     after the fact is the same luck the held-out period exists to catch.");
    println!("  !! creator_risk and concentration ran PERMISSIVE: the tape has no data for them.");
    println!("  !! Adverse selection is only a flat assumed penalty; competing for fills is not modelled.");
    println!("  !! Clip size is swept to measure the fixed-fee trade-off, not as advice to risk more.");

    if let Some(path) = flag_value(args, "--csv") {
        match std::fs::write(&path, to_csv(&results)) {
            Ok(()) => println!("\n  wrote {} variants to {path}", results.len()),
            Err(e) => fail(format!("could not write {path}: {e}")),
        }
    }
    println!("\n  finished in {:.0}s", started.elapsed().as_secs_f64());
}

/// Which signals, known at a moment, separate entries that would have made
/// money from ones that would not? Reads only. Run with `--release`.
/// Fit a measured `E[R]` and ask whether it clears friction out of sample.
///
/// The gate's rule is `E[R] > F_total`. This answers the only question that
/// makes the rule worth having: on entries the model never saw, does what it
/// admits actually pay? A "NOT YET" here is the honest answer for a tape this
/// size, and the bot standing down is the correct behaviour, not a failure.
fn expect_cmd(args: &[String]) {
    use axiomtrade_rs::learn::expectancy::{verdict, ExpectancyModel, ExpectancyParams};
    use axiomtrade_rs::learn::features::{KolTrade, PairMeta};
    use axiomtrade_rs::learn::study::{collect, StudyParams};
    use axiomtrade_rs::risk::liveness::LivenessParams;
    use axiomtrade_rs::strategy::exit::ExitParams;
    use axiomtrade_rs::strategy::gate::GateParams;
    use axiomtrade_rs::tape::sim::SimConfig;
    use std::collections::HashMap;

    let risk = RiskParams::from_env().unwrap_or_else(|e| fail(format!("risk parameters invalid: {e}")));
    let exit = ExitParams::from_env().unwrap_or_else(|e| fail(format!("exit parameters invalid: {e}")));
    let sim = sim_params_from_flags(args);
    let Some((tapes, _span, cov)) = load_recorded_tape() else { return };

    let journal_path = env_or("JOURNAL_PATH", "./data/journal.sqlite");
    let journal = Journal::open(&journal_path).unwrap_or_else(|e| fail(format!("cannot open journal {journal_path}: {e}")));
    let parse = |kind: &str| -> Vec<(i64, serde_json::Value)> {
        journal
            .read_frames_by_kind(kind)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(_, recv, raw)| {
                let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
                Some((recv, v.get("content")?.clone()))
            })
            .collect()
    };
    let metas: HashMap<String, PairMeta> =
        parse("new_pairs").iter().filter_map(|(_, c)| PairMeta::from_new_pairs(c)).collect();
    let mut kols: HashMap<String, Vec<KolTrade>> = HashMap::new();
    for (recv, c) in parse("smart_money") {
        if let Some((pair, k)) = KolTrade::from_frame(recv, &c) {
            kols.entry(pair).or_default().push(k);
        }
    }

    let clip = risk.clip_lamports;
    let cost = CostModel::default();
    let cfg = SimConfig {
        clip_lamports: clip,
        cost,
        risk,
        exit,
        liveness: LivenessParams::default(),
        sim: sim.clone(),
    };
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get()).saturating_sub(1).max(1);
    let samples = collect(&tapes, &metas, &kols, &cfg, &cov, &StudyParams::default(), threads);
    let split = cov.time_at_fraction(0.70);

    let mut params = ExpectancyParams::default();
    if let Some(n) = flag_value(args, "--signals").and_then(|v| v.parse().ok()) {
        params.signals = n;
    }
    let model = ExpectancyModel::fit(&samples, split, params.clone());

    // Each candidate's own F_total, the same terms the gate charges. The
    // adverse penalty uses the 5-minute vol the feature set carries, where the
    // fill model uses the last minute's: the nearest honest stand-in.
    let g = GateParams::default();
    let f_total = |s: &axiomtrade_rs::learn::study::Sample| -> Option<f64> {
        let pool = s.features.get("pool_sol")?;
        let adverse = g.adverse_vol_frac * s.features.get("realized_vol_5m").unwrap_or(0.0);
        cost.friction(clip, pool, g.lp_fee_rate, g.latency_cost_rate, adverse).map(|f| f.total())
    };
    let v = verdict(&model, &samples, split, f_total);

    println!("expect — MEASURED E[R] vs FRICTION. READ ONLY: no orders, no journal writes\n");
    println!("  samples   {} decision moments, {} in training", samples.len(), model.train_n);
    println!("  baseline  training gross {:+.1}% per entry before friction", model.baseline_gross * 100.0);
    println!("  signals   chosen on TRAINING spread alone:");
    for (name, spread) in &model.chosen_spreads {
        println!("    {name:<22} {:+.1} points between its top and bottom fifth", spread * 100.0);
    }
    if model.signals.is_empty() {
        println!("    none had {} samples at both ends — nothing to fit", params.min_end);
    }

    println!("\n  E[R] by cell (training entries behind each, shrunk toward the baseline):");
    println!("    {:<28} {:>6} {:>7} {:>10} {:>10}", "cell", "n", "pairs", "raw", "E[R]");
    for (key, c) in &model.cells {
        let label = model.signals.iter().zip(key).map(|(n, b)| format!("{n}={b}")).collect::<Vec<_>>().join(",");
        println!(
            "    {label:<28} {:>6} {:>7} {:>9.1}% {:>9.1}%",
            c.n,
            c.pairs,
            c.raw_gross * 100.0,
            c.expected_gross * 100.0
        );
    }

    println!("\n  HELD OUT — entries the model never saw:");
    println!("    candidates          {}", v.held_out_n);
    println!("    admitted (E[R] > F) {} on {} pair(s)", v.admitted, v.admitted_pairs);
    match (v.admitted_mean_net, v.admitted_win_rate) {
        (Some(net), Some(win)) => println!("    they actually netted {:+.1}% per entry, {:.0}% won", net * 100.0, win * 100.0),
        _ => println!("    nothing was admitted, so there is nothing to score"),
    }
    if let Some(net) = v.refused_mean_net {
        println!("    everything it refused {:+.1}% per entry", net * 100.0);
    }

    let passes = v.admitted >= 30 && v.admitted_mean_net.is_some_and(|n| n > 0.0);
    println!();
    if passes {
        println!("    PASS  the model admitted {} held-out entries and they paid. Wire it into the gate.", v.admitted);
    } else if v.admitted == 0 {
        println!("    NOT YET  no candidate's E[R] cleared its own friction. The bot standing down is");
        println!("             the correct behaviour on this tape, not a bug.");
    } else {
        println!("    NOT YET  {} admitted, netting {:+.1}%. Needs 30+ admitted and positive to be worth wiring.",
            v.admitted, v.admitted_mean_net.unwrap_or(0.0) * 100.0);
    }
    println!("\n  !! Samples a minute apart on one pair overlap: the effective sample size is well");
    println!("     below the count, and this tape has offered ~20 INDEPENDENT gate opportunities.");
    println!("  !! Two signals were chosen from ~30 on training spread: a lucky one is expected,");
    println!("     which is exactly what the held-out line above is for.");
}

fn study_cmd(args: &[String]) {
    use axiomtrade_rs::learn::features::{KolTrade, PairMeta};
    use axiomtrade_rs::learn::study::{
        baseline, categorical_report, collect, gate_eligible, interaction_report, numeric_report, to_csv, Cell, StudyParams,
    };
    use axiomtrade_rs::risk::liveness::LivenessParams;
    use axiomtrade_rs::strategy::exit::ExitParams;
    use axiomtrade_rs::strategy::gate::{Gate, GateParams, UnavailablePolicy};
    use axiomtrade_rs::tape::sim::SimConfig;
    use std::collections::HashMap;

    const MIN_N: usize = 30;
    const MIN_SPREAD: f64 = 0.03;

    let risk = RiskParams::from_env().unwrap_or_else(|e| fail(format!("risk parameters invalid: {e}")));
    let exit = ExitParams::from_env().unwrap_or_else(|e| fail(format!("exit parameters invalid: {e}")));
    let mut sim = sim_params_from_flags(args);
    if args.iter().any(|a| a == "--no-stale") {
        sim.stale_exit_on_gap = false;
    }
    let Some((tapes, span, cov)) = load_recorded_tape() else { return };

    let journal_path = env_or("JOURNAL_PATH", "./data/journal.sqlite");
    let journal = Journal::open(&journal_path).unwrap_or_else(|e| fail(format!("cannot open journal {journal_path}: {e}")));
    let parse = |kind: &str| -> Vec<(i64, serde_json::Value)> {
        journal
            .read_frames_by_kind(kind)
            .unwrap_or_else(|e| fail(format!("cannot read {kind}: {e}")))
            .into_iter()
            .filter_map(|(_, recv, raw)| {
                let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
                Some((recv, v.get("content")?.clone()))
            })
            .collect()
    };
    let metas: HashMap<String, PairMeta> =
        parse("new_pairs").iter().filter_map(|(_, c)| PairMeta::from_new_pairs(c)).collect();
    let mut kols: HashMap<String, Vec<KolTrade>> = HashMap::new();
    for (recv, c) in parse("smart_money") {
        if let Some((pair, k)) = KolTrade::from_frame(recv, &c) {
            kols.entry(pair).or_default().push(k);
        }
    }

    let cfg = SimConfig {
        clip_lamports: risk.clip_lamports,
        cost: CostModel::default(),
        risk,
        exit,
        liveness: LivenessParams::default(),
        sim: sim.clone(),
    };
    let params = StudyParams::default();
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get()).saturating_sub(1).max(1);
    let started = std::time::Instant::now();
    let samples = collect(&tapes, &metas, &kols, &cfg, &cov, &params, threads);
    let split = cov.time_at_fraction(0.70);
    let (bt, bh) = baseline(&samples, split);

    println!("study — WHICH SIGNALS SEPARATE WINNING ENTRIES? READ ONLY: no orders, no journal writes\n");
    println!(
        "  tape      {:.1} min recorded over {:.1} min, {} pairs ({} with launch data, {} with KOL trades)",
        cov.covered_ms() as f64 / 60_000.0,
        (span.1 - span.0) as f64 / 60_000.0,
        tapes.len(),
        metas.len(),
        kols.len()
    );
    println!(
        "  samples   {} decision moments on {} pairs: every {} s, only where the bot could enter",
        samples.len(),
        samples.iter().map(|s| s.pair.as_str()).collect::<std::collections::HashSet<_>>().len(),
        params.every_ms / 1000
    );
    println!("            (fresh mark, pool not pulled, recorder running for the signal lookback)");
    println!(
        "  outcome   one trade entered at that moment: {} SOL, default exits, {} ms delay, all costs, StaleMark {}",
        lamports_to_sol(cfg.clip_lamports),
        sim.latency_ms,
        if sim.stale_exit_on_gap { "on" } else { "OFF" }
    );
    let cell = |c: &Cell| {
        if c.n == 0 {
            "      -      ".to_string()
        } else {
            format!("{:+6.1}% {:>4.0}%w", c.mean_net_pct * 100.0, c.win_rate * 100.0)
        }
    };
    println!("  baseline  training {} (n={})   held out {} (n={})", cell(&bt), bt.n, cell(&bh), bh.n);
    println!("\n  Each signal cut into fifths on TRAINING data. Cells: mean net return per trade, win rate.");

    let names: Vec<&'static str> = samples.first().map_or(Vec::new(), |s| s.features.numeric.iter().map(|(n, _)| *n).collect());
    let mut consistent = Vec::new();
    let mut profitable = Vec::new();
    for name in &names {
        let r = numeric_report(&samples, name, split, 5);
        if r.buckets.len() < 2 {
            continue;
        }
        let fmt = |v: Option<f64>| v.map_or("  -  ".into(), |x| format!("{:+.1}", x * 100.0));
        println!("\n  {name}");
        let bounds: Vec<String> = r
            .buckets
            .iter()
            .map(|b| match b.up_to {
                Some(u) => format!("<= {}", short(u)),
                None => format!(">  {}", short(b.above.unwrap_or(0.0))),
            })
            .collect();
        println!("    range  {}", bounds.iter().map(|b| format!("{b:<15}")).collect::<String>());
        println!(
            "    train  {}  spread {}",
            r.buckets.iter().map(|b| format!("{:<15}", cell(&b.train))).collect::<String>(),
            fmt(r.train_spread)
        );
        println!(
            "    held   {}  spread {}",
            r.buckets.iter().map(|b| format!("{:<15}", cell(&b.holdout))).collect::<String>(),
            fmt(r.holdout_spread)
        );
        if r.consistent(MIN_SPREAD, MIN_N) {
            consistent.push(format!("{name} ({} then {} points)", fmt(r.train_spread), fmt(r.holdout_spread)));
        }
        for b in r.profitable_buckets(MIN_N) {
            profitable.push(format!(
                "{name} in ({}, {}]: training {}, held out {}",
                b.above.map_or("-inf".into(), short),
                b.up_to.map_or("+inf".into(), short),
                cell(&b.train),
                cell(&b.holdout)
            ));
        }
    }

    // The current gate, exactly as sim/sweep configure it (creator_risk and
    // concentration permissive: the tape has no data for them). Restricting
    // to what this gate would actually have admitted removes the confound
    // behind several single-variable "consistent" reads above — pools old or
    // healthy enough to show a signal are also the ones the gate's own
    // liquidity/volume/vol-cap checks already select for.
    let gate = Gate::short_gate()
        .with_policy("creator_risk", UnavailablePolicy::Permissive)
        .with_policy("concentration", UnavailablePolicy::Permissive)
        .without("reentry"); // re-entry needs this mint's own trade history, not a single instant
    let gate_params = GateParams {
        fill_latency_ms: sim.latency_ms,
        lp_fee_rate: sim.lp_fee_rate,
        adverse_vol_frac: sim.adverse_vol_frac,
        adverse_window_ms: sim.adverse_window_ms,
        ..GateParams::default()
    };
    let admitted = gate_eligible(&samples, &tapes, &gate, &gate_params, cfg.clip_lamports, cfg.cost);
    let (agt, agh) = baseline(&admitted, split);
    println!(
        "\n  GATE-ELIGIBLE BASELINE (what the bot would actually have admitted, {} of {} samples)",
        admitted.len(),
        samples.len()
    );
    println!("    training {} (n={})   held out {} (n={})", cell(&agt), agt.n, cell(&agh), agh.n);
    println!("    (single-variable spreads above are over EVERY fresh moment, not just these; a feature can look");
    println!("     consistent there purely because it correlates with what the gate already selects for.)");

    // A curated shortlist, not every pair of the ~25 signals: the single
    // feature already flagged as consistent above, checked pairwise against
    // realized volatility (the one continuous input the gate's own
    // ExpectedMove check already leans on), on the gate-eligible population.
    let interaction_candidates: Vec<&'static str> =
        ["age_min", "mark_age_s", "max_gap_5m_s", "dev_sold_sol", "dev_net_sol", "kol_buy_sol", "kol_net_sol", "kol_buyers"]
            .into_iter()
            .collect();
    println!("\n  TWO-FEATURE INTERACTIONS on the gate-eligible population (each split at its own training median)");
    println!("  ({} candidates x realized_vol_5m, {MIN_N}+ samples per quadrant, profitable after costs in both periods):", interaction_candidates.len());
    let mut interaction_hits = Vec::new();
    for &name in &interaction_candidates {
        if let Some(r) = interaction_report(&admitted, name, "realized_vol_5m", split) {
            for q in r.profitable_quadrants(MIN_N) {
                interaction_hits.push(format!(
                    "{} {} realized_vol_5m {} {:.3}: training {}, held out {}",
                    name,
                    if q.a_above { ">" } else { "<=" },
                    if q.b_above { ">" } else { "<=" },
                    r.b_median,
                    cell(&q.train),
                    cell(&q.holdout)
                ));
            }
        }
    }
    if interaction_hits.is_empty() {
        println!("    none");
    }
    for h in &interaction_hits {
        println!("    {h}");
    }
    println!("  !! A joint grid multiplies the single-variable comparisons again on an already gate-shrunk");
    println!("     sample. This is a sharper hypothesis than the marginal fifths, still not a rule until swept.");

    for cat in ["protocol", "has_socials", "dev_has_sold", "kol_has_bought"] {
        println!("\n  {cat}");
        for (k, (a, b)) in categorical_report(&samples, cat, split) {
            println!("    {:<16} train {} (n={:>5})   held {} (n={:>5})", k, cell(&a), a.n, cell(&b), b.n);
            if a.n >= MIN_N && b.n >= MIN_N && a.mean_net_pct > 0.0 && b.mean_net_pct > 0.0 {
                profitable.push(format!("{cat} = {k}: training {}, held out {}", cell(&a), cell(&b)));
            }
        }
    }

    println!("\n  SAME DIRECTION IN BOTH PERIODS (top fifth minus bottom, >= {:.0} points, {MIN_N}+ samples at each end):", MIN_SPREAD * 100.0);
    if consistent.is_empty() {
        println!("    none");
    }
    for c in &consistent {
        println!("    {c}");
    }
    println!("\n  PROFITABLE AFTER ALL COSTS IN BOTH PERIODS ({MIN_N}+ samples each):");
    if profitable.is_empty() {
        println!("    none");
    }
    for c in &profitable {
        println!("    {c}");
    }
    println!("\n  !! Samples a minute apart on one pair overlap and are correlated: the real sample size is");
    println!("     smaller than n. ~25 signals x 5 fifths means a lone good cell is expected by chance.");
    println!("  !! A pattern here is a hypothesis. It becomes a gate rule only if the sweep confirms it held out.");

    if let Some(path) = flag_value(args, "--csv") {
        match std::fs::write(&path, to_csv(&samples)) {
            Ok(()) => println!("\n  wrote {} samples to {path}", samples.len()),
            Err(e) => fail(format!("could not write {path}: {e}")),
        }
    }
    println!("\n  finished in {:.0}s", started.elapsed().as_secs_f64());
}

/// Compact number for a bucket boundary.
/// Smart-money event study: every KOL buy, entered from front-run through
/// follower delays, timed from the KOL's own print. Read-only.
fn kol_cmd(args: &[String]) {
    use axiomtrade_rs::learn::kol::{forward_stat, study, timing_stat, to_csv, EventOutcome, KolEvent, HORIZONS_MS};
    use axiomtrade_rs::strategy::exit::ExitParams;
    use axiomtrade_rs::tape::sim::SimConfig;

    const LATENCIES_MS: [i64; 5] = [0, 500, 1_000, 2_000, 4_000];
    let risk = RiskParams::from_env().unwrap_or_else(|e| fail(format!("risk parameters invalid: {e}")));
    let exit = ExitParams::from_env().unwrap_or_else(|e| fail(format!("exit parameters invalid: {e}")));
    let mut sim = sim_params_from_flags(args);
    if args.iter().any(|a| a == "--no-stale") {
        sim.stale_exit_on_gap = false;
    }
    // The default decision-to-fill delay; `--latency` moves the exits only.
    let follower_ms = axiomtrade_rs::tape::sim::SimParams::default().latency_ms;
    let Some((tapes, _span, cov)) = load_recorded_tape() else { return };

    let journal_path = env_or("JOURNAL_PATH", "./data/journal.sqlite");
    let journal = Journal::open(&journal_path).unwrap_or_else(|e| fail(format!("cannot open journal {journal_path}: {e}")));
    let events: Vec<KolEvent> = journal
        .read_frames_by_kind("smart_money")
        .unwrap_or_else(|e| fail(format!("cannot read smart_money: {e}")))
        .into_iter()
        .filter_map(|(_, recv, raw)| {
            let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
            KolEvent::from_frame(recv, v.get("content")?)
        })
        .collect();

    let cfg = SimConfig {
        clip_lamports: risk.clip_lamports,
        cost: CostModel::default(),
        risk,
        exit,
        liveness: axiomtrade_rs::risk::liveness::LivenessParams::default(),
        sim: sim.clone(),
    };
    let (out, att) = study(&tapes, &events, &cfg, &cov, &LATENCIES_MS, follower_ms);
    let split = cov.time_at_fraction(0.70);

    println!("kol — SMART-MONEY BUYS, TIMED FROM THE KOL'S OWN TRADE. READ ONLY: no orders, no journal writes\n");
    println!(
        "  kol buys  {} recorded: {} pair not on tape, {} KOL print not found, {} no print before it, {} a timing not fully recorded",
        att.kol_buys, att.no_tape, att.print_not_found, att.no_prior_print, att.a_timing_not_simulable
    );
    println!(
        "  kept      {} buys on {} pairs ({} first-on-pair). {} SOL clip, default exits filled {} ms after decision, all costs, StaleMark {}",
        att.kept,
        out.iter().map(|e| e.event.pair.as_str()).collect::<std::collections::HashSet<_>>().len(),
        out.iter().filter(|e| e.first_on_pair).count(),
        lamports_to_sol(cfg.clip_lamports),
        sim.latency_ms,
        if sim.stale_exit_on_gap { "on" } else { "OFF" }
    );
    println!("  round trip fees at this clip: {:.1}%", cfg.cost.round_trip_fraction(cfg.clip_lamports) * 100.0);

    let pct = |mut v: Vec<f64>, q: f64| -> f64 {
        if v.is_empty() {
            return f64::NAN;
        }
        v.sort_by(|a, b| a.total_cmp(b));
        v[((v.len() - 1) as f64 * q).round() as usize]
    };
    let lag = |f: &dyn Fn(&EventOutcome) -> Option<i64>| -> String {
        let v: Vec<f64> = out.iter().filter_map(f).map(|x| x as f64).collect();
        format!("p10 {:>6.0} ms   p50 {:>6.0} ms   p90 {:>6.0} ms", pct(v.clone(), 0.1), pct(v.clone(), 0.5), pct(v, 0.9))
    };
    println!("\n  TIMING");
    println!("    KOL print ts -> print on our trade feed    {}", lag(&|e| Some(e.kol_print_recv_ms - e.kol_ts_ms)));
    println!("    KOL print ts -> smart_money frame arrives  {}", lag(&|e| Some(e.event.recv_ms - e.kol_ts_ms)));
    println!("    created_at   -> smart_money frame arrives  {}", lag(&|e| e.event.created_ms.map(|c| e.event.recv_ms - c)));
    println!("    trade feed print -> smart_money frame      {}", lag(&|e| Some(e.event.recv_ms - e.kol_print_recv_ms)));
    let moves = |f: &dyn Fn(&EventOutcome) -> Option<f64>| -> String {
        let v: Vec<f64> = out.iter().filter_map(f).collect();
        let mean = v.iter().sum::<f64>() / v.len().max(1) as f64;
        format!("p10 {:+6.1}%   p50 {:+6.1}%   p90 {:+6.1}%   mean {:+6.1}%", pct(v.clone(), 0.1) * 100.0, pct(v.clone(), 0.5) * 100.0, pct(v, 0.9) * 100.0, mean * 100.0)
    };
    println!("    price: the KOL's own buy vs print before   {}", moves(&|e| e.kol_push));
    println!("    price: KOL's print -> follower fill +{follower_ms}  {}", moves(&|e| Some(e.move_to_follower_fill)));

    let all: Vec<&EventOutcome> = out.iter().collect();
    let train: Vec<&EventOutcome> = out.iter().filter(|e| e.event.recv_ms < split).collect();
    let hold: Vec<&EventOutcome> = out.iter().filter(|e| e.event.recv_ms >= split).collect();
    let first: Vec<&EventOutcome> = out.iter().filter(|e| e.first_on_pair).collect();
    let labels: Vec<String> = out.first().map_or(Vec::new(), |e| e.trades.iter().map(|(l, _)| l.clone()).collect());

    println!("\n  ENTRY TIMING — mean net per trade, win rate (n). Same events in every row; only the entry moves.");
    println!("    {:<14} {:<22} {:<22} {:<22} {:<22}", "", "all", "training", "held out", "first KOL buy on pair");
    for (i, label) in labels.iter().enumerate() {
        let c = |set: &[&EventOutcome]| {
            let s = timing_stat(set, i);
            format!("{:+6.1}% {:>3.0}%w ({:>4})", s.mean_net * 100.0, s.win_rate * 100.0, s.n)
        };
        println!("    {:<14} {:<22} {:<22} {:<22} {:<22}", label, c(&all), c(&train), c(&hold), c(&first));
    }
    println!("\n  WHERE IT GOES — all events, fraction of cost basis");
    println!("    {:<14} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8}", "", "net", "median", "gross", "fees", "impact", "delay");
    for (i, label) in labels.iter().enumerate() {
        let s = timing_stat(&all, i);
        println!(
            "    {:<14} {:>+7.1}% {:>+7.1}% {:>+7.1}% {:>7.1}% {:>7.1}% {:>7.1}%",
            label,
            s.mean_net * 100.0,
            s.median_net * 100.0,
            s.gross() * 100.0,
            s.fees * 100.0,
            s.impact * 100.0,
            s.delay * 100.0
        );
    }

    println!("\n  FORWARD PRICE from the follower's fill (+{follower_ms} ms), no costs, no exits");
    println!("    {:<8} {:<48} {:<48}", "", "training", "held out");
    for (h, ms) in HORIZONS_MS.iter().enumerate() {
        let c = |set: &[&EventOutcome]| match forward_stat(set, h) {
            Some((n, mean, med, neg, pulled)) => {
                format!("n {n:>4}  mean {:+6.1}%  med {:+6.1}%  down {:>3.0}%  pulled {:>2.0}%", mean * 100.0, med * 100.0, neg * 100.0, pulled * 100.0)
            }
            None => "-".into(),
        };
        println!("    +{:<6} {:<48} {:<48}", format!("{}s", ms / 1000), c(&train), c(&hold));
    }
    println!("\n  !! Buys on one pair seconds apart share a price path: the real sample size is nearer the pair count.");
    println!("  !! `before` is a front-run bound: no order sent after seeing the KOL's trade can get it.");

    if let Some(path) = flag_value(args, "--csv") {
        match std::fs::write(&path, to_csv(&out)) {
            Ok(()) => println!("\n  wrote {} events to {path}", out.len()),
            Err(e) => fail(format!("could not write {path}: {e}")),
        }
    }
}

fn short(v: f64) -> String {
    let a = v.abs();
    if a == 0.0 {
        "0".into()
    } else if a >= 100.0 {
        format!("{v:.0}")
    } else if a >= 1.0 {
        format!("{v:.2}")
    } else {
        format!("{v:.3}")
    }
}

fn doctor(env_problem: Option<String>) {
    let mut problems: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    // First, because every check below reads values that line may have hidden.
    problems.extend(env_problem);

    println!("axiom trader — preflight\n");

    // ── Journal ──────────────────────────────────────────────────────────────
    let journal_path = env_or("JOURNAL_PATH", "./data/journal.sqlite");
    let mut today_realized: Option<i64> = None;
    match Journal::open(&journal_path) {
        Ok(j) => {
            match j.schema_version() {
                Ok(v) => println!("  journal          ok    {journal_path} (schema v{v})"),
                Err(e) => problems.push(format!("journal schema unreadable: {e}")),
            }
            match j.realized_for_day(Origin::Real, utc_day(now_ms())) {
                Ok(r) => today_realized = Some(r),
                Err(e) => problems.push(format!("daily ledger unreadable: {e}")),
            }
        }
        Err(e) => problems.push(format!("journal: {e}")),
    }
    println!("  schema supported v{SCHEMA_VERSION}");

    // ── Kill switch ──────────────────────────────────────────────────────────
    let kill = KillSwitch::from_env();
    match kill.state() {
        KillState::Run => println!("  kill switch      clear {}", kill.halt_path.display()),
        state => warnings.push(format!(
            "kill switch engaged ({state:?}): {}\n       clear with: cargo run --bin trader -- resume",
            kill.reason().unwrap_or_default().lines().next().unwrap_or("")
        )),
    }

    // ── Credentials ──────────────────────────────────────────────────────────
    let set = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    for key in ["AXIOM_WALLET_ADDRESS", "AXIOM_USER_UUID"] {
        match set(key) {
            Some(v) => println!("  {key:<16} set   {}", redact(key, &v)),
            None => problems.push(format!("{key} is not set in .env")),
        }
    }

    // Login source. `chrome` (default): read from the bot's own Chrome window,
    // which renews itself. `cookies`: tokens pasted into .env. `password`:
    // opt-in, so a Google password left in AXIOM_PASSWORD is never hashed and
    // sent to Axiom.
    let login = match env_or("AXIOM_LOGIN", "chrome").as_str() {
        "browser" => "cookies".to_string(), // the old name
        other => other.to_string(),
    };
    let saved_session = std::path::Path::new(".axiom_tokens.json").exists();
    println!("  login            {login}");
    match login.as_str() {
        "chrome" => check_bot_chrome(&mut problems, &mut warnings),
        "cookies" => {
            for (key, cookie) in [("AXIOM_ACCESS_TOKEN", "auth-access-token"), ("AXIOM_REFRESH_TOKEN", "auth-refresh-token")] {
                match set(key) {
                    Some(v) => {
                        use axiomtrade_rs::auth::client::is_jwt;
                        let token = v.trim();
                        let life = token_life(token);
                        println!("  {key:<16} set   {}  ({life})", redact(key, &v));
                        if !is_jwt(token) {
                            warnings.push(format!(
                                "{key} does not decode as a token. Check it is the full Value of the \
                                 `{cookie}` cookie, with no quotes or spaces"
                            ));
                        }
                    }
                    None if saved_session => {}
                    None => problems.push(format!(
                        "{key} is not set. Copy the `{cookie}` cookie from a logged-in axiom.trade tab:\n       \
                         Safari → Develop → Show Web Inspector → Storage → Cookies → axiom.trade"
                    )),
                }
            }
        }
        "password" => {
            for key in ["AXIOM_EMAIL", "AXIOM_PASSWORD"] {
                match set(key) {
                    Some(v) => println!("  {key:<16} set   {}", redact(key, &v)),
                    None => problems.push(format!("{key} is not set in .env (AXIOM_LOGIN=password)")),
                }
            }
        }
        other => problems.push(format!("AXIOM_LOGIN={other:?}: expected chrome, cookies or password")),
    }
    if login != "password" && set("AXIOM_PASSWORD").is_some() {
        warnings.push(
            "AXIOM_PASSWORD is set but unused. If it is your Google password, delete it from \
             .env — Axiom never needs it"
                .into(),
        );
    }

    match std::env::var("SOLANA_RPC_URL") {
        Ok(v) if !v.trim().is_empty() => println!("  SOLANA_RPC_URL   set   {}", redact("SOLANA_RPC_URL", &v)),
        _ => warnings.push("SOLANA_RPC_URL is not set — chain reads will fail".into()),
    }

    // .env must not be world-readable. The credential decision (dec-6ab520b5)
    // accepted 0600 in place of keychain storage, so 0600 is load-bearing.
    check_env_permissions(&mut problems);

    // ── Risk parameters ──────────────────────────────────────────────────────
    //
    // A malformed value is a blocker, not a silent fallback to the default:
    // HARD_STOP_PCT=2O must not quietly run with whatever the default is.
    let risk = match RiskParams::from_env() {
        Ok(p) => p,
        Err(e) => {
            problems.push(format!("risk parameters: {e}"));
            RiskParams::default()
        }
    };
    let clip = risk.clip_lamports;
    let clip_sol = lamports_to_sol(clip);
    let model = CostModel::default();

    let budget = risk.stop_loss_budget_lamports(&model);
    println!("\n  risk rails");
    println!("    clip / max       {clip_sol} / {} SOL", lamports_to_sol(risk.max_position_lamports));
    println!("    concurrent       {}", risk.max_concurrent);
    println!(
        "    hard stop        -{:.0}% of avg cost  (a stopped trade costs ~{:.4} SOL incl. both legs' fees)",
        risk.hard_stop_fraction * 100.0,
        lamports_to_sol(budget)
    );
    println!(
        "    daily loss cap   {} SOL  (~{} stopped trades), resets 00:00 UTC",
        lamports_to_sol(risk.daily_loss_cap_lamports),
        risk.daily_loss_cap_lamports / budget.max(1)
    );
    if let Some(r) = today_realized {
        println!("    realized today   {:+.4} SOL (Real)", r as f64 / 1e9);
    }
    println!("    max hold         {} min", risk.max_hold_ms / 60_000);
    match axiomtrade_rs::strategy::exit::ExitParams::from_env() {
        Ok(x) => println!(
            "    exits            partial +{:.0}% sells {:.0}%, trail arms +{:.0}% and sits {:.0}% below the high",
            x.partial_trigger * 100.0,
            x.partial_fraction * 100.0,
            x.trail_activation * 100.0,
            x.trail_distance * 100.0
        ),
        Err(e) => problems.push(format!("exit parameters: {e}")),
    }
    let rt = model.round_trip_fraction(clip);
    let gate = model.gate_threshold_fraction(clip, 2.0);

    println!("\n  cost model (measured from real fills)");
    println!("    clip              {clip_sol} SOL");
    println!("    fees round trip   {:.2}%", rt * 100.0);
    println!("    fees-only gate    {:.2}% expected move", gate * 100.0);

    // Fees are flat; price impact is not. A single threshold is wrong in both
    // directions, so show the curve the gate will actually walk.
    println!("\n    + price impact by pool depth (constant product):");
    for depth in [20.0_f64, 50.0, 100.0, 250.0, 500.0] {
        match (
            model.round_trip_with_impact(clip, depth),
            model.gate_threshold_with_impact(clip, depth, 2.0),
        ) {
            (Some(total), Some(g)) => println!(
                "      {depth:>5.0} SOL pool   round trip {:>5.2}%   gate {:>5.2}%",
                total * 100.0,
                g * 100.0
            ),
            _ => println!("      {depth:>5.0} SOL pool   (degenerate)"),
        }
    }
    println!("      (excludes the AMM's own LP fee — not yet measured)");
    println!(
        "    buy leg           {:.6} SOL",
        lamports_to_sol(model.side_cost_lamports(clip, axiomtrade_rs::cost::Side::Buy))
    );
    println!(
        "    sell leg          {:.6} SOL  (MEV policy: {:?})",
        lamports_to_sol(model.side_cost_lamports(clip, axiomtrade_rs::cost::Side::Sell)),
        model.mev_policy
    );

    // A clip small enough to be unprofitable is a hard stop, not a warning.
    // At 0.05 SOL the round trip is 25.9%: the strategy cannot win at any win
    // rate, so refusing to start is the honest behaviour.
    if rt > 0.15 {
        problems.push(format!(
            "CLIP_SIZE_SOL={clip_sol} gives a {:.1}% round-trip cost.\n       \
             The token must move {:.0}% just to break even. This cannot profit at \
             any win rate.\n       \
             Measured fee is ~0.006 SOL FIXED per side, so cost is dominated by \
             clip size.\n       \
             Raise CLIP_SIZE_SOL (0.25 gives 8.4%) or do not trade.",
            rt * 100.0,
            rt * 100.0
        ));
    } else if rt > 0.09 {
        warnings.push(format!(
            "round-trip cost is {:.1}% — workable but thin. 0.25 SOL gives 8.4%.",
            rt * 100.0
        ));
    }

    if model.mev_policy == MevPolicy::Never {
        warnings.push("MEV policy is Never — exits are exposed to sandwiching".into());
    }

    // ── Verdict ──────────────────────────────────────────────────────────────
    println!();
    for w in &warnings {
        println!("  WARN  {w}");
    }
    if problems.is_empty() {
        println!("\n  PREFLIGHT OK — {} warning(s)", warnings.len());
    } else {
        println!();
        for p in &problems {
            println!("  BLOCK {p}");
        }
        println!("\n  PREFLIGHT FAILED — {} blocker(s). Not safe to trade.", problems.len());
        std::process::exit(1);
    }
}

/// Remaining life of an access token, or what kind of value it is.
fn token_life(token: &str) -> String {
    use axiomtrade_rs::auth::client::{is_jwt, jwt_expiry};
    match (is_jwt(token), jwt_expiry(token)) {
        (true, Some(e)) => {
            let mins = (e - chrono::Utc::now()).num_minutes();
            if mins >= 0 { format!("valid {mins} more min") } else { "expired".into() }
        }
        (true, None) => "token, no expiry claim".into(),
        (false, _) => "not a token".into(),
    }
}

/// The bot's own Chrome window: configured, running, signed in?
///
/// Read-only: it never launches Chrome. The recorder does that.
fn check_bot_chrome(problems: &mut Vec<String>, warnings: &mut Vec<String>) {
    use axiomtrade_rs::browser::chrome;
    let cfg = match chrome::ChromeConfig::from_env() {
        Ok(c) => c,
        Err(e) => return problems.push(e.to_string()),
    };
    if !cfg.binary.exists() {
        problems.push(format!("CHROME_BINARY not found: {}", cfg.binary.display()));
    }
    println!("  bot chrome       {}  (debug port {})", cfg.user_data_dir.display(), cfg.port);

    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => return warnings.push(format!("could not check the bot's Chrome: {e}")),
    };
    rt.block_on(async {
        match chrome::browser_ws_url(cfg.port).await {
            Some(ws) => match chrome::read_session(&ws).await {
                Ok(Some(s)) => {
                    println!("  axiom session    signed in  (access token {})", token_life(&s.access_token));
                    check_mark_confirmations(&cfg, warnings).await;
                }
                Ok(None) => warnings.push(
                    "the bot's Chrome window is open but not signed in to axiom.trade. Sign in there with Google"
                        .into(),
                ),
                Err(e) => warnings.push(format!("could not read the bot's Chrome session: {e}")),
            },
            None if chrome::profile_in_use(&cfg.user_data_dir) => problems.push(
                "a Chrome is running on the bot profile without its debugging port.\n       \
                 Quit it (Cmd+Q); the recorder reopens it correctly"
                    .into(),
            ),
            None => println!("  bot chrome       not running; the recorder opens it, sign in there once"),
        }
    });
}

/// Can the recorder still confirm a quiet pair's mark (TODOS #9)?
///
/// One read-only request for one pair, run in the bot's Chrome tab, because
/// Axiom answers that route only to a real browser session. A failure is a
/// warning, never a problem: confirmations are optional, and without them
/// `StaleMark` simply behaves as it always has.
async fn check_mark_confirmations(cfg: &axiomtrade_rs::browser::chrome::ChromeConfig, warnings: &mut Vec<String>) {
    use axiomtrade_rs::browser::chrome;
    use axiomtrade_rs::tape::price;

    // The newest pair the recorder saw trade: a hardcoded address stops being
    // a real test as soon as Axiom drops it.
    let probe = Journal::open(&env_or("JOURNAL_PATH", "./data/journal.sqlite"))
        .ok()
        .and_then(|j| j.latest_traded_pair().ok().flatten())
        .unwrap_or_else(|| "CBLgLg4rjkqqwXuZjR1WAqWet2vR68Vne32J2bFLpump".to_string());
    match chrome::axiom_page_ws(cfg.port).await {
        Ok(Some(page)) => {
            let began = std::time::Instant::now();
            match price::fetch_batch(&page, std::slice::from_ref(&probe)).await {
                // A price for the probe pair, or an empty answer for a pair
                // Axiom no longer tracks: either way the route answered.
                Ok(prices) => println!(
                    "  confirmations    reachable  ({} price(s) in {} ms)",
                    prices.len(),
                    began.elapsed().as_millis()
                ),
                Err(e) => warnings.push(format!("mark confirmations unavailable ({e}); the sim falls back to StaleMark")),
            }
        }
        Ok(None) => warnings.push("no axiom.trade tab in the bot's Chrome window: no mark confirmations".into()),
        Err(e) => warnings.push(format!("could not look for the axiom.trade tab: {e}")),
    }
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| default.into())
}

/// Never print a secret. Show enough to confirm the right value is loaded and
/// nothing more.
fn redact(key: &str, value: &str) -> String {
    let secret = key.contains("PASSWORD") || key.contains("KEY") || key.contains("TOKEN") || key.contains("RPC_URL");
    if secret {
        return format!("<{} chars redacted>", value.len());
    }
    if value.len() > 12 {
        format!("{}…{}", &value[..6], &value[value.len() - 4..])
    } else {
        value.to_string()
    }
}

#[cfg(unix)]
fn check_env_permissions(problems: &mut Vec<String>) {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(".env") {
        Ok(md) => {
            let mode = md.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                problems.push(format!(
                    ".env is mode {mode:04o} — group/other can read your credentials.\n       \
                     Fix: chmod 600 .env"
                ));
            } else {
                println!("  .env perms       ok    {mode:04o}");
            }
        }
        Err(_) => problems.push(".env not found — copy .env.example and fill it in".into()),
    }
}

#[cfg(not(unix))]
fn check_env_permissions(_problems: &mut Vec<String>) {}
