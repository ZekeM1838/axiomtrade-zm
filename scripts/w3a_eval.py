#!/usr/bin/env python3
"""W3A evaluation: forward return from the migration instant.

Self-contained. Reads data/journal.sqlite directly so it can be triggered
automatically once enough clean tape exists.

  python3 scripts/w3a_eval.py --since 1790105842879

WHY THE FILTERS BELOW ARE NOT OPTIONAL
--------------------------------------
The first unfiltered pass on this data reported a 5-minute mean of +43.7%
(training) and +191.1% (held out) and appeared to clear the fee floor at
every clip size. It was an artifact:

  - the top return, +5522%, entered a pool holding 0.023 SOL;
  - the second, +1868%, entered 0.202 SOL;
  - 15 of 108 entries were into sub-1-SOL pools, mean +445%;
  - removing ONE sample moved the mean from +87.4% to +36.6%;
  - ~36 entries priced near 1.9e+06 SOL/token, a units anomaly in
    pool_token_reserve, not a price.

After filtering, 84 of 155 samples were unusable and every cell failed.
So: MEDIAN IS THE HEADLINE. The mean is reported beside it only to show how
far the tail drags it, and is never the basis for a decision.

WHY --since MATTERS
-------------------
Tape recorded before the migration-priority routing landed is biased: only
15% of migrations kept a recorder slot long enough to print, and the ones
that did are not a random sample of migrations. Pass the cutover timestamp
so old and new tape are never mixed.
"""
import argparse
import bisect
import json
import random
import sqlite3
import statistics as st
from collections import Counter, defaultdict

# --- Locked filters. Changing these invalidates comparison with prior runs. ---

#: Entry pool depth. Matches the gate's own `min_liquidity_sol`. Below this a
#: 1 SOL clip cannot fill without dominating the pool, so the "return" is not
#: something anyone could have taken.
MIN_POOL_SOL = 20.0

#: PRIMARY units check. A pool's token reserve as a fraction of the token's
#: own `supply` (from new_pairs). Real pools held 2%-80% of supply; the
#: anomalous ones held 3.6e-14 to 6.6e-14 of it. That is a twelve-order-of-
#: magnitude gap with no borderline case, so this threshold sits with six
#: orders of margin on either side rather than being tuned between points.
#:
#: Not a fixed decode bug: supply/reserve on the bad rows ranges 1.5e13 to
#: 2.8e13, not one constant, so it is pair-specific degenerate reserve reads
#: rather than a consistent scaling error. Filtering is root-cause-agnostic
#: and catches it whatever is producing it.
MIN_IMPLIED_SUPPLY_FRACTION = 1e-6

#: SECONDARY, kept for defence in depth. Redundant with the supply check on
#: current data (they agree on 136/136). If this ever fires on a pair the
#: supply check PASSED, something new is happening and the run says so.
MAX_PRICE_SOL = 1e-3

#: Venues whose reserve path survives a k = S*T invariant check. Meteora AMM V2
#: is 72% of migrations and is excluded: 27% of its windows show k decreasing,
#: and TODOS #9 measured 21% price agreement on it.
OK_PROTOCOLS = ("Pump AMM", "Raydium CPMM", "Raydium V4")

#: Earliest a real order could fill after the migration frame.
LATENCY_MS = 2000

#: An entry must be near the migration or we are not testing the event.
MAX_ENTRY_LAG_MS = 120_000

#: Fraction of the horizon that must actually be covered by prints.
MIN_COVERAGE = 0.8

HORIZONS_MIN = (5, 15, 30)

#: Width of a time-window cluster for the bootstrap.
#:
#: Returns are not independent draws: Pump AMM seeds every migration from an
#: identical initial reserve ratio, and migrations close in time share a market
#: minute. Measured on pre-patch tape, mean within-burst stdev of 5-min returns
#: was 29.1pp against 81.5pp overall, so the correlation is real.
#:
#: Clustering by TOKEN is a no-op here: evaluate() emits one row per token, so
#: every cluster has size 1 and the bootstrap reduces to i.i.d. resampling
#: (verified identical to the last decimal).
#:
#: Chaining by inter-migration gap DEGENERATES on clean tape. Post-patch the
#: median gap between migrations is 58 s, so a 5-minute chain rule collapsed 30
#: rows into ONE cluster. Fixed windows do not have that failure mode: cluster
#: count grows with elapsed time rather than collapsing as capture improves.
CLUSTER_WINDOW_MS = 15 * 60_000

#: Fees-only round trip by clip, from src/cost. A floor, not the whole cost:
#: impact, latency and the AMM's own LP fee are extra.
ROUND_TRIP = {0.25: 0.084, 1.0: 0.035, 5.0: 0.023}


# --- The pre-registered decision rule (docs/designs/post-phase0-plan.md). ---
# Implemented literally here so the verdict is computed, not read off a table.

#: Population and horizon the rule names. Nothing else can pass.
PREREG_COHORT = "blind <1s"
PREREG_HORIZON = 5
#: Condition 1: median must clear TWICE the fees-only floor, at the 1.0 SOL clip
#: the rule's own worked example uses (2 x 3.5% = 7.0%), in BOTH periods.
PREREG_CLIP = 1.0
PREREG_FLOOR_MULT = 2.0
#: Condition 2: per period, after filtering.
PREREG_MIN_N = 30
PREREG_MIN_CLUSTERS = 10
#: Amendment 2(d) stopping rule: condition 2 still unmet after this much COVERED
#: recording since the cutover is a FAIL, not an invitation to keep going.
PREREG_MAX_COVERED_MS = 24 * 3600 * 1000


#: Silence longer than this is the recorder being down, not a quiet market.
#: Same threshold trader.rs passes to Journal::coverage_gaps.
MIN_GAP_MS = 10_000


def recorded_sessions(conn, since_ms):
    """Contiguous recorded spans since `since_ms`, split at gaps >= MIN_GAP_MS."""
    span = conn.execute(
        "SELECT MIN(recv_ms), MAX(recv_ms) FROM tape_frames WHERE recv_ms >= ?", (since_ms,)
    ).fetchone()
    if span[0] is None:
        return []
    gaps = conn.execute(
        """
        SELECT prev, recv_ms FROM (
            SELECT recv_ms, LAG(recv_ms) OVER (ORDER BY recv_ms) AS prev
            FROM tape_frames WHERE recv_ms >= ?
        ) WHERE prev IS NOT NULL AND recv_ms - prev >= ?
        ORDER BY prev
        """,
        (since_ms, MIN_GAP_MS),
    ).fetchall()
    sessions, start = [], span[0]
    for before, after in gaps:
        if before >= start:
            sessions.append((start, before))
        start = after
    if span[1] >= start:
        sessions.append((start, span[1]))
    return sessions


def covered_ms(conn, since_ms):
    """Recorded (not wall-clock) time since the cutover: the stopping rule's clock."""
    return sum(e - s for s, e in recorded_sessions(conn, since_ms))


def covered_split(conn, since_ms, fraction=0.70):
    """Instant by which `fraction` of RECORDED time has elapsed.

    Recorded, not wall clock: the tape is fragmented and dead time between
    sessions must not count as a period.

    Exact port of Coverage::from_gaps + time_at_fraction (src/tape/sim.rs).
    An earlier version counted distinct minute buckets, which gave a partial
    minute at a session edge the same weight as a full one. Measured drift
    against the Rust: -362 s over 893 covered minutes across 40 sessions,
    roughly -0.5 to -0.7% of covered time, scaling with session count and able
    to flip sign when few sessions are in scope. Negligible today (2 post-patch
    sessions, 1.7 s) but it compounds with every reconnect, so it is fixed
    before it is deciding anything rather than after.

    The span must start at MIN(recv_ms) of the FILTERED rows, never at
    `since_ms`: starting at the cutoff would count the dead time between an
    arbitrary timestamp and the first real frame as covered. There is no Rust
    equivalent to copy here — trader.rs builds Coverage over the whole journal
    and has no --since concept at all.
    """
    sessions = recorded_sessions(conn, since_ms)
    if not sessions:
        return since_ms
    covered = sum(e - s for s, e in sessions)
    if covered == 0:
        return since_ms
    target = round(covered * min(max(fraction, 0.0), 1.0))
    acc = 0
    for s, e in sessions:
        if acc + (e - s) >= target:
            return s + (target - acc)
        acc += e - s
    return sessions[-1][1]


def time_window_clusters(rows, mig, window_ms=CLUSTER_WINDOW_MS):
    """pair -> cluster id, by fixed wall-clock window of the migration instant."""
    return {r["pair"]: mig[r["pair"]] // window_ms for r in rows}


def cluster_bootstrap_median_ci(values, cluster_keys, n_boot=10_000, alpha=0.05, seed=0):
    """Percentile bootstrap CI for the MEDIAN, resampling whole CLUSTERS.

    Resampling rows would treat correlated observations as independent and
    overstate precision on a thin sample, which is how a thin sample
    manufactures a confident-looking interval.

    Reports `n_clusters` beside `n_obs` because a cluster bootstrap's precision
    is governed by cluster COUNT, not row count. A cell with 25 rows in 7
    clusters carries roughly 7 observations' worth of information, and that
    must be visible in the output rather than left to be inferred.
    """
    by_cluster = defaultdict(list)
    for v, k in zip(values, cluster_keys):
        by_cluster[k].append(v)
    clusters = list(by_cluster.values())
    n_clusters, n_obs = len(clusters), len(values)
    if n_clusters == 0:
        return None
    rng = random.Random(seed)
    medians = []
    for _ in range(n_boot):
        sample = []
        for _ in range(n_clusters):
            sample.extend(clusters[rng.randrange(n_clusters)])
        medians.append(st.median(sample))
    medians.sort()
    lo = medians[int((alpha / 2) * n_boot)]
    hi = medians[int((1 - alpha / 2) * n_boot) - 1]
    return {
        "median": st.median(values), "ci_lo": lo, "ci_hi": hi,
        "n_obs": n_obs, "n_clusters": n_clusters,
        "excludes_zero": (lo > 0) or (hi < 0),
    }


def load(conn, since_ms):
    mig, origin = {}, {}
    for row in conn.execute(
        "SELECT content, recv_ms FROM tape_frames WHERE room_kind='migrations' AND recv_ms >= ?",
        (since_ms,),
    ):
        c = json.loads(row[0]).get("content") or {}
        to, frm = c.get("to"), c.get("from")
        if to and to not in mig:
            mig[to] = row[1]
            origin[to] = frm

    proto, launch, supply = {}, {}, {}
    for recv, content in conn.execute(
        "SELECT recv_ms, content FROM tape_frames WHERE room_kind='new_pairs' AND recv_ms >= ?",
        (since_ms,),
    ):
        c = json.loads(content).get("content") or {}
        p = c.get("pair_address")
        if p and p not in proto:
            proto[p] = c.get("protocol") or "?"
            launch[p] = recv
            supply[p] = c.get("supply")

    wanted = {p for p in mig if proto.get(p) in OK_PROTOCOLS}
    series = defaultdict(list)
    if not wanted:
        return mig, proto, series, origin, launch, supply
    for pair, recv, content in conn.execute(
        "SELECT pair_address, recv_ms, content FROM tape_frames "
        "WHERE room_kind='trade' AND recv_ms >= ? AND pair_address IS NOT NULL",
        (since_ms,),
    ):
        if pair not in wanted:
            continue
        row = json.loads(content).get("content")
        if not isinstance(row, list) or len(row) < 11:
            continue
        side, ps, pt = row[3], row[9], row[10]
        if side not in (0, 1) or not ps or not pt or ps <= 0 or pt <= 0:
            continue
        series[pair].append((recv, ps / pt, ps, pt))
    return mig, proto, series, origin, launch, supply


def cohort_of(pair, mig, origin, launch):
    """Split on whether the `from` pair's curve history is even obtainable.

    50.4% of migrations (1665 of 3301) fire within ONE SECOND of their own
    pair's launch. A subscribe-then-listen recorder cannot capture those:
    receive new_pairs, call admit(), send join, server processes, trades flow
    back — that round trip exceeds 1 s. Measured pre-migration coverage on that
    cohort is 1.9%, against 18-21% for everything slower.

    This matters because `dev_has_sold` is computed from the `from` pair's
    curve-phase prints and is the strongest sign-consistent feature we have
    (+12-15 points in both periods). On the sub-1s cohort it is not merely
    noisy, it is UNAVAILABLE. Reporting the two together would blend a
    filterable population with an unfilterable one and hide which is which.
    """
    frm = origin.get(pair)
    if not frm or frm not in launch:
        return "unknown"
    lead_ms = mig[pair] - launch[frm]
    return "blind <1s" if lead_ms < 1000 else "covered 1s+"


def evaluate(series, mig, split_ms, origin, launch, supply):
    rows, dropped = [], defaultdict(int)
    for pair, pts in series.items():
        if len(pts) < 10:
            dropped["too few prints"] += 1
            continue
        pts.sort()
        times = [p[0] for p in pts]
        i = bisect.bisect_left(times, mig[pair] + LATENCY_MS)
        if i >= len(pts):
            dropped["no print after migration"] += 1
            continue
        entry_ms, entry_px, entry_pool, entry_pt = pts[i]
        if entry_ms - mig[pair] > MAX_ENTRY_LAG_MS:
            dropped["entry too late"] += 1
            continue
        if entry_pool < MIN_POOL_SOL:
            dropped["pool too thin (untradeable)"] += 1
            continue
        # PRIMARY: does the pool hold a plausible fraction of the supply?
        tok_supply = supply.get(pair)
        if not tok_supply:
            dropped["no supply metadata"] += 1
            continue
        implied = entry_pt / tok_supply
        if implied < MIN_IMPLIED_SUPPLY_FRACTION:
            dropped["units anomaly (pool holds ~0 of supply)"] += 1
            continue
        # SECONDARY. Redundant today; if it ever fires after the supply check
        # passed, the data has changed and that must not pass silently.
        if entry_px > MAX_PRICE_SOL:
            dropped["!! price anomaly the SUPPLY CHECK MISSED — investigate"] += 1
            continue
        rec = {
            "pair": pair,
            "t0": entry_ms,
            "pool": entry_pool,
            "cohort": cohort_of(pair, mig, origin, launch),
        }
        for h in HORIZONS_MIN:
            j = bisect.bisect_right(times, entry_ms + h * 60_000) - 1
            covered = j > i and times[j] >= entry_ms + h * 60_000 * MIN_COVERAGE
            rec[h] = pts[j][1] / entry_px - 1.0 if covered else None
            # Survivorship-removed variant: a pair that stopped printing is
            # scored at its last print instead of dropped. Dropping conditions
            # on the pair still trading, which flatters returns.
            rec[f"{h}_lp"] = pts[max(j, i)][1] / entry_px - 1.0
        rows.append(rec)
    return rows, dropped


def prereg_verdict(blind, split_ms, clus, covered=None):
    """The pre-registered rule, condition by condition. Returns (verdict, ready).

    `ready` is False while condition 2 (sample size and cluster count per
    period) is unmet: that is a reason to keep recording, not a result. Once it
    is met, every other condition is binding and anything short of all of them
    is FAIL.

    `covered` is recorded time since the cutover in ms. When condition 2 is
    still unmet at PREREG_MAX_COVERED_MS, the stopping rule makes it a FAIL.

    Tightening applied on top of the rule as written (amendment 2): conditions
    1, 3 and 4 must hold under BOTH survivorship treatments, dropped-if-uncovered
    and scored-at-last-print.
    """
    floor = PREREG_FLOOR_MULT * ROUND_TRIP[PREREG_CLIP]
    h = PREREG_HORIZON
    print(f"\n  === PRE-REGISTERED RULE: {PREREG_COHORT}, {h} min, median > "
          f"{floor*100:.1f}% ({PREREG_FLOOR_MULT:g}x fees-only @ {PREREG_CLIP} SOL) ===")
    ready, passed = True, True
    for key, treat in ((h, "uncovered dropped"), (f"{h}_lp", "scored at last print")):
        for pname, sel in (("train", lambda r: r["t0"] < split_ms),
                           ("held", lambda r: r["t0"] >= split_ms)):
            g = [r for r in blind if r.get(key) is not None and sel(r)]
            vals = [r[key] for r in g]
            n, nc = len(g), len({clus[r["pair"]] for r in g})
            c2 = n >= PREREG_MIN_N and nc >= PREREG_MIN_CLUSTERS
            ready &= c2
            if len(g) < 5:
                print(f"    {treat:<21} {pname:<6} n={n:<4} clusters={nc:<3} too few")
                passed = False
                continue
            med = st.median(vals)
            ci = cluster_bootstrap_median_ci(vals, [clus[r["pair"]] for r in g])
            c1 = med > floor           # also carries condition 4: sign in both periods
            c3 = ci["ci_lo"] > 0
            passed &= c1 and c2 and c3
            print(f"    {treat:<21} {pname:<6} n={n:<4} clusters={nc:<3} median {med*100:>+7.2f}%  "
                  f"CI [{ci['ci_lo']*100:>+7.2f}%, {ci['ci_hi']*100:>+7.2f}%]   "
                  f"c1 {'ok' if c1 else 'FAIL'}  c2 {'ok' if c2 else 'short'}  c3 {'ok' if c3 else 'FAIL'}")
    if not ready:
        if covered is not None and covered >= PREREG_MAX_COVERED_MS:
            return (f"FAIL — stopping rule: condition 2 unmet after "
                    f"{covered / 3_600_000:.1f}h covered recording"), True
        hrs = "" if covered is None else f", {covered / 3_600_000:.1f}h of 24h covered"
        return f"NOT YET DECIDABLE (condition 2 unmet: keep recording{hrs})", False
    return ("PASS" if passed else "FAIL — the roadmap closes per the pre-registration"), True


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--journal", default="data/journal.sqlite")
    ap.add_argument("--since", type=int, default=0,
                    help="epoch ms of the migration-priority cutover")
    ap.add_argument("--min-n", type=int, default=0,
                    help="exit 1 if the best-covered horizon has fewer clean samples")
    ap.add_argument("--min-clusters", type=int, default=0,
                    help="exit 1 unless the 5-min cells reach this many time-window "
                         "clusters in BOTH periods. Row count without elapsed time "
                         "buys no independent information.")
    args = ap.parse_args()

    conn = sqlite3.connect(f"file:{args.journal}?mode=ro", uri=True)
    split_ms = covered_split(conn, args.since)
    mig, proto, series, origin, launch, supply = load(conn, args.since)
    rows, dropped = evaluate(series, mig, split_ms, origin, launch, supply)

    print("W3A — FORWARD RETURN FROM THE MIGRATION INSTANT")
    print(f"  since            {args.since}  (0 = all tape, which MIXES pre-patch biased data)")
    print(f"  migrations       {len(mig)} seen, {len(series)} on {'/'.join(OK_PROTOCOLS)} with prints")
    print(f"  filters          pool >= {MIN_POOL_SOL:.0f} SOL, "
          f"pool/supply >= {MIN_IMPLIED_SUPPLY_FRACTION:g} (primary units check)")
    print(f"  clean sample     {len(rows)}")
    for why, n in sorted(dropped.items(), key=lambda x: -x[1]):
        print(f"    dropped {n:>4}  {why}")
    if not rows:
        print("\n  nothing clean yet.")
        return 1 if args.min_n else 0

    counts = Counter(r["cohort"] for r in rows)
    print(f"  cohorts          " + ", ".join(f"{k}: {v}" for k, v in sorted(counts.items())))

    def table(subset, label):
        """Returns {horizon: (train_median, held_median)} for subset."""
        print(f"\n  === {label} (n={len(subset)}) ===")
        print(f"  {'H':>4}{'n_tr':>6}{'tr MEDIAN':>12}{'n_ho':>6}{'ho MEDIAN':>12}"
              f"{'tr mean':>11}{'ho mean':>11}{'win%':>7}")
        print("  " + "-" * 69)
        out = {}
        for h in HORIZONS_MIN:
            tr = [r[h] for r in subset if r.get(h) is not None and r["t0"] < split_ms]
            ho = [r[h] for r in subset if r.get(h) is not None and r["t0"] >= split_ms]
            if len(tr) < 5 or len(ho) < 5:
                print(f"  {h:>4}{len(tr):>6}{'':>12}{len(ho):>6}   too few to split")
                continue
            allv = tr + ho
            win = 100 * sum(1 for x in allv if x > 0) / len(allv)
            out[h] = (st.median(tr), st.median(ho))
            print(f"  {h:>4}{len(tr):>6}{st.median(tr)*100:>11.2f}%{len(ho):>6}"
                  f"{st.median(ho)*100:>11.2f}%{st.mean(tr)*100:>10.2f}%"
                  f"{st.mean(ho)*100:>10.2f}%{win:>6.0f}%")
        return out

    def floor_check(medians, label):
        cleared = False
        if not medians:
            print(f"    {label}: no horizon had enough samples to judge")
            return False
        for h, (mt, mh) in sorted(medians.items()):
            for clip, rt in sorted(ROUND_TRIP.items()):
                ok = mt - rt > 0 and mh - rt > 0
                cleared |= ok
                print(f"    [{label}] {h:>2}min @ {clip:>4} SOL (floor {rt*100:>4.1f}%): "
                      f"train {(mt-rt)*100:>+8.2f}%  held {(mh-rt)*100:>+8.2f}%   "
                      f"{'CLEARS' if ok else 'no'}")
        return cleared

    # Segregated because the two cohorts are not the same strategy: one can be
    # filtered by dev_has_sold and the other structurally cannot.
    blind = [r for r in rows if r["cohort"] == "blind <1s"]
    covered = [r for r in rows if r["cohort"] == "covered 1s+"]
    m_all = table(rows, "ALL MIGRATIONS (blended — reported last, judged least)")
    m_blind = table(blind, "BLIND <1s COHORT — no curve history, dev_has_sold UNAVAILABLE")
    m_cov = table(covered, "COVERED 1s+ COHORT — curve history obtainable")

    best_n = len(rows)
    print("\n  MEDIAN net of the fees-only floor. Both periods must clear.")
    c1 = floor_check(m_cov, "covered 1s+")
    c2 = floor_check(m_blind, "blind <1s")
    c3 = floor_check(m_all, "blended")
    any_clear = c1 or c2 or c3

    # Depth banding. On pre-patch tape this separated the population harder
    # than the cohort split did: 60-120 SOL gave a 5-min median of -28.6%
    # (n=45) against +17.8% at 200+ SOL (n=19, only 11% negative). The two are
    # confounded — the 200+ band was 100% blind cohort — so both are printed
    # and neither is claimed as the cause.
    print("\n  === ENTRY POOL DEPTH (5 min, both periods pooled) ===")
    print(f"  {'band':<20}{'n':>5}{'median':>10}{'p25':>10}{'neg%':>8}{'blind%':>8}")
    r5 = [r for r in rows if r.get(5) is not None]
    for lo, hi in ((20, 60), (60, 120), (120, 200), (200, 10**9)):
        g = [r for r in r5 if lo <= r["pool"] < hi]
        name = f"{lo}-{hi} SOL" if hi < 10**8 else f"{lo}+ SOL"
        if len(g) < 4:
            print(f"  {name:<20}{len(g):>5}   too few")
            continue
        v = sorted(r[5] for r in g)
        blind_pct = 100 * sum(1 for r in g if r["cohort"] == "blind <1s") / len(g)
        print(f"  {name:<20}{len(g):>5}{st.median(v)*100:>9.1f}%{v[len(v)//4]*100:>9.1f}%"
              f"{100*sum(1 for x in v if x < 0)/len(v):>7.0f}%{blind_pct:>7.0f}%")

    print("\n  !! SURVIVORSHIP: a horizon is only scored when prints cover 80% of it,")
    print("     and PAIR_IDLE retires quiet pairs, so this conditions on the pair")
    print("     still trading minutes later. That flatters returns. Treat any")
    print("     positive band as a hypothesis to test, not a measured edge.")

    # Condition 3 of the pre-registered rule: a cluster bootstrap CI on the
    # MEDIAN that excludes zero, in both periods. n_clusters is printed beside
    # n_obs because it, not n_obs, governs precision.
    print("\n  === CLUSTER BOOTSTRAP CI (median, 15-min windows) ===")
    clus = time_window_clusters(rows, mig)
    boot_ok = {}
    for label, subset in (("blind <1s", blind), ("covered 1s+", covered)):
        for h in HORIZONS_MIN:
            for pname, sel in (("train", lambda r: r["t0"] < split_ms),
                               ("held", lambda r: r["t0"] >= split_ms)):
                g = [r for r in subset if r.get(h) is not None and sel(r)]
                if len(g) < 5:
                    continue
                res = cluster_bootstrap_median_ci([r[h] for r in g], [clus[r["pair"]] for r in g])
                boot_ok[(label, h, pname)] = res["excludes_zero"]
                print(f"    {label:<12} {h:>2}min {pname:<6} n_obs={res['n_obs']:<4} "
                      f"n_clusters={res['n_clusters']:<4} median {res['median']*100:>+7.2f}%  "
                      f"CI [{res['ci_lo']*100:>+7.2f}%, {res['ci_hi']*100:>+7.2f}%]  "
                      f"{'excludes 0' if res['excludes_zero'] else 'INCLUDES 0'}")
    print("    !! n_clusters, not n_obs, is the information content. Few clusters")
    print("       means a wide CI no matter how many rows were collected.")

    print(f"\n  EXPLORATORY: {'a cell clears in both periods' if any_clear else 'NOTHING CLEARS'}"
          "  (any cohort/horizon/clip at 1x floor; NOT the decision)")
    verdict, sample_ready = prereg_verdict(blind, split_ms, clus, covered_ms(conn, args.since))
    print(f"\n  PRE-REGISTERED VERDICT: {verdict}")
    if not c1 and m_cov:
        print("  The COVERED cohort is the best case: it is the only one where the")
        print("  dev_has_sold filter could even be applied. It failing is the stronger result.")
    print("  !! Median is the headline. The mean is shown only to expose the tail.")
    # The watcher's exit condition is the pre-registered one: exit 0 once the
    # rule has DECIDED (condition 2 met, or the 24h stopping rule fired).
    # The legacy row/cluster targets are subsumed by condition 2 and must not
    # hold a decided verdict open, or a stopping-rule FAIL would never land.
    if args.min_n and not sample_ready:
        print("  !! pre-registered sample conditions not yet met: keep recording.")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
