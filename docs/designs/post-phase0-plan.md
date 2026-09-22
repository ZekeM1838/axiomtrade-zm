# Post-Phase-0 Plan

**Status:** active. Supersedes the Next Steps section of `axiom-strategy-layer.md` for
everything after the Phase 0 gate.

**Trigger:** the Phase 0 gate returned No-Go on 2026-09-22 (`dec-e27beae1`). The
micro-scalp rule set is retired. This plan covers the three workstreams that follow:
one last exclusion test before the tape is scrapped, the ground-truth infrastructure
that was never built, and two replacement hypotheses.

**Owners:** Operator (decisions, manual trades, spend approval, venue checks) and CC
(code, analysis runs). Effort is given on both scales, per the design doc convention.

---

## The finding this plan is built on

The sweep over 864 variants produced a result with no ambiguity in it:

| clip | best training mean | fees-only round trip | implied gross edge |
|---|---|---|---|
| 0.25 SOL | -7.5% | 8.4% | +0.9% |
| 0.50 SOL | -5.2% | 5.4% | +0.2% |
| 1.00 SOL | -3.4% | 3.5% | +0.1% |

The P&L line is the fee line, negated. Across three clip sizes the best achievable
result tracks what it costs to trade, to within a percentage point. Gross of friction
the entry rule produces approximately nothing.

Supporting numbers, default parameters, `n = 33`: mean -12.32% per trade, sd 16.91,
95% CI `[-18.09%, -6.55%]`. The interval excludes zero, so this is a confident negative
rather than an underpowered null. Total friction charged was 14.3% of notional at the
0.25 clip, of which fees were 60%.

**Why no clip size rescues it.** The platform rate floor is 1.9% (both legs pay 0.95%),
impact grows with size, and gross edge is ~0. There is no clip at which ~0 exceeds the
floor.

**Why more tape does not rescue it.** At the measured dispersion, a +5% true edge needs
44 trades to separate from zero and a +2% edge needs 275. The measured gross edge is
+0.1% to +0.9%. The gap is not precision, it is signal.

---

## Workstream 1: Final Exclusion Test

**Objective.** Determine whether filtering insider-heavy and bad-creator tokens lifts
gross edge above the friction floor, or whether it starves the strategy of volume.
Then close the book on this rule set either way.

### Correction to the brief: concentration filtering is already on

`Gate::short_gate()` carries nine predicates, not eight, and
`HolderConcentration` ([gate.rs:738](../../src/strategy/gate.rs#L738)) was **active and
Strict** throughout the sweep. It reconstructs holder positions from the tape's own
prints via [holders.rs](../../src/tape/holders.rs), scoring not "what share does the top
wallet hold" but "what would their exit do to the price", which is the right form. It
needs no external data and it was already applied to the -12.3% result.

Two predicates ran permissive, and they are not equivalent:

- **`concentration`** ([gate.rs:634](../../src/strategy/gate.rs#L634)) is the legacy
  `top10Holders` bundle proxy. It is superseded by `holder_concentration` and its data
  source does not exist per-mint. This is a deletion candidate, not a sourcing task.
- **`creator_risk`** ([gate.rs:610](../../src/strategy/gate.rs#L610)) is the genuine
  blind spot. It wants `creator_rug_count` and `creator_risk_level`.

So the exclusion test is narrower than it looked: one predicate, not two.

### The data already exists in the tape

`/token-analysis` is not needed and should not be pursued. It is ticker-keyed, memecoin
tickers are deliberately duplicated, and a ticker-keyed answer returns a different
token's creator, which is worse than no signal.

The tape carries creator identity directly, but **not in the `topdev` room**. An earlier
draft of this plan named `td:<pair>` as the source. That was wrong, and
[features.rs:15](../../src/learn/features.rs#L15) says why: *"`td:<pair>` is recorded but
NOT used: its rows carry dates months before the token launched, and what they describe
is unverified."*

The real source is `new_pairs.deployer_address`, already parsed into
`PairMeta::deployer` ([features.rs:29](../../src/learn/features.rs#L29)). Joined against
liquidity-removal events (side code 3, index `[3]` of the `t:<pair>` row, already
decoded), that computes per deployer how many prior launches died. That is
`creator_rug_count`, built offline from data on disk.

**No API pull. No archival RPC. No spend.**

### Methodology: do not test this on the 33 trades

Thirty-three trades cannot evaluate a filter. Remove half and 16 remain, against a
sd of 16.9. Any filter will look like whatever the two or three biggest trades did.

Test it as a **feature over the study population** instead, which is the instrument the
project already uses and the one that produced the KOL and toxicity findings. `trader
study` samples thousands of gate-eligible instants and scores features against forward
outcomes, split into training and held-out periods. The existing bar applies unchanged:
**a feature earns predicate status only if its sign holds in both periods.** That bar is
what rejected `buy_accel` and `reserve_flow_gap`, and it is what this test is for.

### Tasks

| # | Task | Owner | Effort (human / CC) | Depends on |
|---|---|---|---|---|
| W1.1 | Run `trader study` on the 25h tape. The holder features (`top_holder_dump`, `top5_dump`, `launch_bundle_share`, `holder_wallets`) and dev features (`dev_sold_sol`, `dev_net_sol`) are already wired; the old `study.csv` predates them. | CC | 0 / ~40 min | none |
| W1.2 | Build a point-in-time `creator_rug_count` feature: index `topdev` deployer to pairs, join to liquidity-removal and migration outcomes, count prior failures **as of each decision instant** with no lookahead. | CC | ~2-3 d / ~3-4 h | W1.1 |
| W1.3 | Study the new feature: does it separate outcomes, sign-consistent in both periods? | CC | 0 / ~40 min | W1.2 |
| W1.4 | **Only if W1.3 passes both periods:** wire `CreatorRisk` to it and re-run the sweep with all nine predicates Strict. | CC | ~1 d / ~1 h + 35 min run | W1.3 |

The no-lookahead requirement in W1.2 is the whole test. A rug count computed from the
full tape and applied retroactively will look predictive and mean nothing.

### Success criteria

- **Pass:** best training variant positive, its held-out result positive, with held-out
  `n >= 30`. The tool's default `--min-holdout 5` is too permissive at this dispersion;
  override it.
- **The real bar:** gross per-trade edge must exceed the friction floor at some clip,
  which means >3.5% at 1.0 SOL. Currently +0.1%.

### Kill criteria, and the honest prior

Declare the rule set dead and stop if any of these hold:

- the filter leaves fewer than 20 held-out trades per variant (starved);
- gross edge stays below 3.5% at the 1.0 clip (no lift);
- `creator_rug_count` flips sign between periods (not a signal).

**Budget this as a kill test, not a rescue attempt.** Holder concentration is already
filtering and gross edge is still ~0. One more predicate closing a 3.4-point gap is
unlikely. The value here is a clean, defensible close, so the hypothesis is not
relitigated in six weeks.

**Timeline: 3-4 human days / ~6 CC hours.**

### RESULT — W1 COMPLETE, 2026-09-22. `creator_risk` is dead.

Ran in ~2 CC hours rather than 6, because every input was already on disk. Population:
**10,118 gate-eligible instants on 2,249 pairs**, 307x the 33 executed trades. Baseline
reproduced the study exactly (train -25.75% n=6832, held -28.26% n=3286), which validates
the join and the split instant (2026-09-22 01:01:50 UTC).

Feasibility was real: 13,326 distinct deployers over 38,828 launches, 4,500 of them
repeat deployers, 77% of pairs from a dev with in-window history, one dev with 777
launches. 666 pairs had liquidity pulled. So the feature exists and was computed
point-in-time, counting only launches and rugs known strictly before each decision
instant.

**The design's rule, `reject if creator_rug_count >= 2`:**

| population | train | held out | n (train/held) |
|---|---|---|---|
| rejected (2+ prior rugs) | -43.97% | -33.07% | 270 / 440 |
| survivors (tradeable set) | -25.00% | -27.52% | 6562 / 2846 |
| baseline, no filter | -25.75% | -28.26% | 6832 / 3286 |

**The rule buys +0.75 points training and +0.74 points held out, and costs 7.0% of
candidates.** The rejected population is genuinely worse, so the signal is real in
direction, but it is too rare to matter in aggregate.

Answering the brief's question directly: filtering neither shifts the gross edge enough
to matter nor starves the strategy. **It is inert.**

Prior-launch count carries no coherent reputation story either. The dev's *first* launch
is the best bucket (-19.29% / -21.39%), 1-2 priors is the worst (-36.37% / -47.56%), and
the 10-49 and 50+ buckets flip sign between periods (+8.74 and -7.16). The rug buckets
flip harder still (1 prior rug: -44.99% train, -13.98% held, delta +31.01 on n=110/215).

**Best achievable cell in the whole exercise:** `creator_rug_count < 2` AND
`dev_has_sold` gives -17.72% train / -18.33% held (n=2350/1064), sign-consistent,
delta -0.61. Still 18 points underwater against a ~14.3% friction floor, so **gross edge
is about -3.4%. Negative, not merely insufficient.**

The study's own sweep over ~125 cells agrees: **"PROFITABLE AFTER ALL COSTS IN BOTH
PERIODS (30+ samples each): none."**

**Kill criteria fired:** no lift past the friction floor, and sign flips between periods
in the rug buckets. **W1.4 is cancelled** — `CreatorRisk` will not be wired to this
feature and the sweep will not be re-run. The permissive setting in the original sweep
cost approximately 0.75 points, so the Phase 0 No-Go stands unchanged.

**Side finding, sign-consistent and worth keeping.** `dev_has_sold` is the strongest
single feature in the study: yes gives -17.7% / -18.3%, no gives -30.0% / -33.0%. A dev
who has *already* sold is 12-15 points safer, in both periods, on large n. That inverts
the intuition the `creator_risk` predicate was built on: the overhang that matters is the
sale that has not happened yet, not the dev's history. Carry this into W3A, where the
population is migrated tokens whose devs have mostly already exited.

---

## Workstream 2: Ground Truth and Ghost Infrastructure

**Objective.** Stop taking fill data from Axiom's own responses, and revalidate the
most load-bearing constant in the system.

### Why this survives the No-Go

Every hypothesis is priced against the cost model, not just the retired one. `cost/mod.rs`
opens by saying so: *"This is the most load-bearing number in the system... Get this
wrong and every downstream conclusion is wrong in the same direction."*

That model was fitted on ten real fills pulled from
`POST /batched-transactions-from-user-v4`, verified two ways and validated against seven
held-out rows. Real work. But the provenance is **Axiom's own response**, which is
exactly what success criterion 2 exists to exclude: *"a FillRecord produced from chain
state, none of it taken from Axiom's response."*

`src/chain/` does not exist. The `fills`, `positions` and `decision_traces` tables are
empty. Phase 0.3 and 0.4 were never done.

### Tasks

| # | Task | Owner | Effort (human / CC) | Depends on |
|---|---|---|---|---|
| W2.0 | Approve paid RPC (~$50/mo shared endpoint) and supply trading wallet pubkey(s). No code in this repo discovers them. | Operator | ~30 min / 0 | none |
| W2.1 | `src/chain/rpc.rs`: thin `getTransaction` / `getSignaturesForAddress` client. | CC | ~2-3 d / ~2-3 h | W2.0 |
| W2.2 | `src/chain/fills.rs`: signature set to `FillRecord`, chain state only. | CC | ~3-4 d / ~3-4 h | W2.1 |
| W2.3 | T31 five-path fixture suite. | CC | ~1-2 d / ~1-2 h | W2.2 |
| W2.4 | Phase 0.4: place 3-5 small manual buys and sells in the browser. Read each with the fill reader. The numbers must match what the wallet actually did. | Operator + CC | ~1 h / ~1 h | W2.3 |
| W2.5 | **Cost model revalidation.** Re-fit from chain-read fills. Compare against the current constants (`platform_fixed 0.006005 SOL`, `rate 0.0095`). | CC | ~1 d / ~2 h | W2.4 |
| W2.6 | Deletion pass on ghost code: `enhanced_client.rs` (222 lines, no callers, composes double rate-limiting and double retry for anyone who wires it up), the legacy `Concentration` predicate, and the fabricated-data functions in the TODOS defects list. Fix the red `user_agents` test. | CC | ~1 d / ~1-2 h | none |

### Success criteria

- Criterion 2 satisfied: a `FillRecord` with no field sourced from an Axiom response.
- Criterion 3: `median(|measured - predicted|) <= 75 bps of notional` on the manual trades.
- `cargo test` green, including the `user_agents` mobile-detection fix.
- `grep -rn "EnhancedClient" src/ examples/` returns nothing outside deleted files.

### The trigger nobody wants but everybody needs

If the chain-derived cost model differs from the Axiom-derived one by more than 75 bps,
**every number measured so far moves, including this No-Go.** That reopens the Phase 0
sweep as a mandatory re-run, not an optional one. It is a low-probability outcome given
the two-way verification already done, but it is the reason W2.5 must complete before
any Workstream 3 number is trusted.

**Timeline: 1.5-2 human weeks / ~1-2 CC days.**

---

## Workstream 3: Hypothesis Pivot

**Objective.** Two hypotheses that bypass the fixed-cost floor structurally rather than
by tuning against it.

### W3.0 Prerequisite: recorder uptime

This gates everything below and should start immediately, because it costs wall-clock
time to demonstrate.

The 25-hour tape contained 14.3 hours of recording in **37 fragments**: one 8h44m
outage, 36 smaller gaps, mean session 23 minutes, and 17 sessions shorter than the
gate's own 10-minute lookback (contributing literally nothing). After the lookback
requirement, 10.0 hours were usable for entry decisions.

**A 15-to-30 minute horizon cannot be measured on 23-minute sessions.** Both hypotheses
below need forward windows that survive to their horizon.

| # | Task | Owner | Effort (human / CC) |
|---|---|---|---|
| W3.0 | Supervised recorder: external restart, crash logging, session-length reporting in the header. Partially reopens TODOS #5 (the watcher, not unattended trading). | CC | ~2-3 d / ~2-3 h |

**Success:** 72 hours of continuous recording at >=95% uptime with no session under
60 minutes.

### RESULT — W3.0 DIAGNOSED, 2026-09-22. The machine was asleep. There is no bug.

The recorder logs its own lifecycle into the journal as room `__recorder`, which settles
this from evidence rather than inference:

- **22 `connected` events = 22 separate process starts.** Fifteen cluster between 23:27
  and 01:56 UTC, matching the `--signal-mode` dev loop committed at 00:06 UTC.
- **12 `connection_lost` to `reconnected`, every one recovering in 2-3 seconds.**
  In-process socket recovery is working 12 for 12 and needs nothing.

The remaining multi-minute gaps were suspected to be an async block or thread contention
stalling the tick manager. **They were not.** macOS `pmset -g log` matches every one:

| tape gap (UTC) | local | power event |
|---|---|---|
| 07:17 - 16:01 (8h44m) | 00:17 - 09:01 | `00:20:02 Sleep — 'Clamshell Sleep'`; lid closed overnight |
| 06:15 - 06:33 (18m) | 23:15 - 23:33 | `23:15:48 Sleep`, `23:33:19 DarkWake` |
| 18:46 - 19:02 (16m) | 11:46 - 12:02 | `11:45:49 Sleep — 'Idle Sleep'`, `12:02:15 Wake — HID Activity` |

The recorder logged `connection_lost` at 23:33:19 local, **the same second as the
DarkWake**, and at 12:02:41 local, 26 seconds after the operator woke the machine.

**`STALE_AFTER` did not fail. `Instant` is monotonic and does not advance across system
sleep on macOS,** so `last_frame.elapsed()` correctly excludes slept time; on wake the
check has nothing to fire on, and the dead socket surfaces within ~30 s anyway. The code
at [recorder.rs:642](../../src/bin/recorder.rs#L642) is right. There is nothing to kill.

**Revised W3.0, almost entirely operational:**

| # | Task | Owner | Effort |
|---|---|---|---|
| W3.0a | Run the recorder under `caffeinate -is` (or `-d` with the lid open). This is the fix: it addresses every gap in the table above. | Operator | ~5 min |
| W3.0b | Run detached from the dev loop (tmux or launchd), no `--minutes`, so rebuilding the binary does not stop the tape. | Operator | ~20 min |
| W3.0c | Log a `slept` event when wall-clock (`SystemTime`) advances materially more than monotonic (`Instant`) across a tick, so future coverage analysis distinguishes "machine slept" from "recorder died" without needing `pmset`. | CC | ~30 min |

**Cancelled:** the external process watcher and crash-logging architecture. The recorder
does not crash, and building a supervisor for a laptop that was asleep would have been
pure overhead. W3.0c is the only code worth writing, and it is a diagnostic, not a fix.

### Hypothesis A: Migrated-token swing, sized up

**Thesis.** Friction is fixed-cost dominated, so amortize it over a bigger move on a
population deep enough to take size. Migrated tokens have survived the curve, carry real
liquidity, and live long enough for a 15-30 minute horizon.

**Why not simply hold the current population longer.** Because that was measured and it
is worse. TODOS 9d's forward table, negated for the long side, gives -7.0% training and
-15.7% held out at 300 s. On 60-second-old mints, longer horizons lose more. **The
population has to change, not the clock.**

**Population definition, already on disk.** The `migrations` room gives 3,389 events in
14.3 hours as explicit `{from, to}` pair addresses. The protocol table in TODOS #9 shows
where these land: Raydium V4, Pump AMM, Raydium CPMM.

**What makes the economics different.** Fees alone fall from 8.4% at 0.25 SOL to 3.5% at
1.0 SOL toward a 1.9% floor. Impact moves the other way and grows with depth, so the net
improvement must be measured at each clip rather than assumed. Deeper pools are what
make 1-5 SOL clips viable at all.

**Success:** forward return from the migration instant, net of size-aware cost at 1-5 SOL
clips, positive in **both** periods at one or more horizons, with `n >= 100`.
**Kill:** gross below 2x friction at the best clip.

**Effort:** CC ~4-6 h measurement on existing tape (partial, limited by session length),
full answer after W3.0. Human ~1 week.

### RESULT — W3A AS SPECIFIED IS DEAD, 2026-09-22. A narrower successor survives.

**The 15-30 minute swing thesis is closed.** On the cohort where the strategy's own
filter could even be applied, 15-minute medians run -80% to -91% in both periods. Two
alternative explanations were tested and both eliminated:

- **Entry timing is not the cause.** Sweeping the entry offset from 2 s to 300 s, a 150x
  range, leaves 5-minute medians in a -25% to -54% band and 15-minute medians in a -80%
  to -91% band. No monotonic improvement with delay, so this is not "buying the sniper
  pop". The price path agrees: the median runs +6.5% at 2 s rising to +25.1% at 120 s,
  flat-to-rising with no local top to wait out.
- **Survivorship is not the cause.** Scoring the pairs that fail `MIN_COVERAGE` at their
  last print instead of dropping them moves the covered cohort from -44.6% to **-47.7%**.
  The bias was flattering the result, not creating it.

**The population splits in two, and only one half is dead.**

| cohort | 5 min median (survivorship removed) | n | dev_has_sold |
|---|---|---|---|
| covered 1s+ | **-47.7%** | 48 | available |
| blind <1s | **+14.0%** | 49 | **structurally unavailable** |

The blind cohort is stable across the whole entry-offset sweep (+14% to +18% at every
offset from 2 s to 300 s) and wins 79% of the time. It clears the fees-only floor at
every clip, and at a 204.6 SOL median entry pool a 1-5 SOL clip is 0.5-2.4% of the pool,
so it is deployable in principle.

**The depth banding is not separate evidence.** The 200+ SOL band is 100% blind cohort:
the same population described a second way, not a second signal. It inherits every
caveat below rather than corroborating anything.

**What stops this being a finding.** Four things, and the first is the worst:

1. **Pump AMM seeds every migration from an identical fixed initial reserve ratio.**
   Eight distinct tokens migrating up to 39 hours apart share the migration-instant
   price 4.203835e-07 to seven significant figures. Returns are therefore **not
   independent across tokens**, so the effective sample size is materially smaller than
   n=49, and any mean is structurally inflated (it read ~350% at every offset tested).
2. `dev_has_sold`, the strongest sign-consistent feature in the project, cannot be
   applied to this cohort at all. Whatever the edge is, it cannot be filtered.
3. Fat tails in both directions on a thin train/holdout split.
4. Almost all of it is pre-patch tape, which is a biased sample of migrations.

**Status: W3A's stated thesis is closed. A successor hypothesis — a 5-minute hold on the
instant-migration cohort — is live and awaiting the clean priority-routed tape**, which
`scripts/w3a_watch.sh` evaluates automatically at n>=100. That run is the test; this is
not.

### PRE-REGISTERED DECISION RULE for the successor test

Written before the clean-tape result exists, because this project has twice come close
to rationalising an artifact into a finding and the only defence that works is fixing the
bar in advance.

**Population.** Blind <1s cohort, `--since` the migration-priority cutover, filters
exactly as committed in `scripts/w3a_eval.py`. No relaxing `MIN_POOL_SOL` or
`MIN_IMPLIED_SUPPLY_FRACTION` to reach a sample size.

**Horizon.** 5 minutes. It is the only one with support; 15 and 30 minutes are already
closed on the covered cohort and were never populated here.

**Statistic.** Median, in both periods separately. Never the mean: Pump AMM's fixed
initial reserve ratio makes every migration start from the same price, so the mean is
structurally inflated and non-independent across tokens.

**PASS requires all four:**

1. Median clears **twice** the fees-only floor in **both** periods. Twice, not once,
   because fees-only is a floor and not the cost: the Phase 0 sim measured 14.3% of
   total friction at a 0.25 SOL clip against an 8.4% fees-only figure, so unmodelled
   impact, latency and LP fee run roughly 70% on top. At a 1.0 SOL clip that means a
   median above ~7.0%.
2. `n >= 30` per period, counted **after** filtering, **and `n_clusters >= 10` per
   period**. See the amendment below.
3. A **cluster bootstrap CI excluding zero**, clustered by 15-minute time window.
   Plain resampling would overstate precision given the shared seed price.

#### AMENDMENT, same day, before any clean-tape result was seen

Two corrections, both of which make the bar **stricter**. Recording them because
amending a pre-registration is exactly how goalposts move, and the direction of the
change is the evidence that it is not what happened here.

**(a) Cluster by time window, not by token.** Clustering by token is a *no-op* on this
pipeline: `evaluate()` emits one row per token, so every cluster has size 1 and the
bootstrap silently reduces to plain i.i.d. resampling (verified identical to the last
decimal). The correlation from Pump AMM's shared seed price does not appear as
within-token replication; it appears across tokens sharing a market minute. Clustering
by 15-minute window is the structure that captures it, and it produces *wider* intervals
than the token version it replaces.

Gap-chaining was considered and rejected: post-patch the median gap between migrations
is 58 s, so a 5-minute chain rule collapsed 30 rows into **one** cluster. Fixed windows
grow their cluster count with elapsed time instead of collapsing as capture improves.

**(b) Row count is not the collection target. Elapsed time is.** A cluster bootstrap's
precision is governed by cluster count, not row count. The clean sample currently holds
30 rows in **3** clusters. Reaching n=100 in ~100 minutes would give roughly 7 clusters,
and a 7-cluster CI is wide enough that condition 3 could fail regardless of whether an
effect exists — the test would be unable to answer either way.

So the gate now requires `n_clusters >= 10` in **both** periods, which the arithmetic
prices honestly: the held-out period is 30% of covered time, so 10 clusters at 15 minutes
each needs ~150 minutes of held-out span and therefore **~8 hours of continuous
recording**, not the ~70 minutes the row-count target implied.

That is the real cost of answering this question properly, and it is worth stating
plainly rather than discovering it after a verdict has been read off an underpowered CI.
4. The sign holds in both periods. One period clearing while the other does not is a
   FAIL, on the same rule that closed `buy_accel` and `reserve_flow_gap`.

**Anything else is a FAIL and the roadmap closes terminally.**

#### AMENDMENT 2, 2026-09-22 ~22:30 UTC, before any row of the new sample was evaluated

Written by the manager session (trading-63). Every change either implements the rule as
written or tightens it.

**(a) The cutover moved to `1790111163776` (21:26 UTC), because capture was broken.** The run
from `1790105842879` filled all 40 migrated slots within ~45 minutes. After that it admitted
zero target-venue migrations (per 15-min bin: 18/18, 18/18, 20/9, 19/0, 9/0, 9/0), because
an idle timeout was the only exit and busy pools never idle. Its sample froze at 30 rows.
Commit 08dfaba adds a 35-minute age limit and resizes the reserve to 50 of 70. The 30
old rows are **discarded, not merged**: tape from two capture configurations must not mix.
Disclosure: while wiring (b) in, the evaluator was dry-run on that abandoned tape. It showed
blind <1s at 5 min with train +5.8% (n=15) and held −66.8% (n=5), undecidable on
condition 2. That tape plays no part in the decision.

**(b) The verdict is computed, not read off a table.** `prereg_verdict()` in
`scripts/w3a_eval.py` implements the rule literally:
- blind <1s cohort only, 5-minute horizon only;
- condition 1 at the 1.0 SOL clip this rule's own worked example uses, so median > 7.0%;
- condition 3 means the CI's lower bound is > 0, in **each** period;
- condition 4 follows from condition 1 holding in both periods.

The old `VERDICT` line (any cohort, horizon or clip at 1x the floor) is relabelled
EXPLORATORY and decides nothing.

**(c) Tightening: survivorship.** Conditions 1–4 must hold under **both** survivorship
treatments: uncovered horizons dropped (as committed), **and** uncovered pairs scored at
their last print. Dropping conditions on the pair still trading, which flatters the result.

**(d) The collection target is condition 2 itself.** The watcher keeps recording until
n ≥ 30 **and** ≥ 10 clusters hold in both periods under both treatments, not until 100 rows
in total. At the ~50% blind share and 30% held-out split, 100 total rows would have left
the held-out period near n=15. Sample size would then have failed the test for a
collection reason, not for anything the data showed. **Stopping rule:** if condition 2
is still unmet after 24 hours of covered recording since the cutover, the verdict is FAIL.

**Explicitly not evidence:** the mean at any horizon; the 200+ SOL depth band (it is the
same population re-described, not corroboration); a result that only appears after a
filter is loosened; and any cell whose n is reached by merging the two periods.

### Hypothesis B: LP fee capture, measured rather than assumed

**Thesis.** Stop paying the 14% as a taker. The fee is income to somebody.

**What this is not.** Naive one-sided LP into new mints is **already refuted** on this
tape. TODOS 9d: on a constant-product pool an LP accumulates the falling asset, paying
fees while ending up long the token that collapsed, and it wins only if price returns to
the range, which is exactly what the decay says does not happen. This hypothesis does
not propose doing that.

**What it is.** Measure where fee income actually exceeds impermanent loss, if anywhere,
and let the answer be no. This is a profiling exercise with a clean kill.

**Feasible today with zero new data.** Every `t:<pair>` print already carries
`pool_sol_reserve` and `pool_token_reserve` ([decode.rs](../../src/tape/decode.rs)), so
LP P&L is fully reconstructible after the fact: fee income from volume times fee rate
times pool share, impermanent loss from the reserve path. No RPC, no API, no spend.

**Success:** a sub-population (by protocol, initial liquidity, age band, or volume
profile) where fee income minus IL is positive in **both** periods, `n >= 100` pairs.
**Kill:** no sub-population clears zero. Record it in TODOS and close the direction.

**Effort:** CC ~4-6 h / human ~1 week. Runs on existing tape, so it is not blocked by W3.0.

### RESULT — W3B COMPLETE, 2026-09-22. Passive LP loses. Direction closed.

**Addressable population.** LP requires a real AMM; a bonding curve has no LP position
to take. Of 6,808 pairs with prints, only ~1,057 are on true AMMs: Pump AMM 452,
Meteora AMM V2 551, Raydium CPMM 52, Raydium V4 2. Pump V1 (3,679), LaunchLab (1,438)
and Virtual Curve (556) are curves and are not addressable at all.

**Method.** For a full-range CPMM, LP position value in SOL is `2*S`, so the LP-specific
term is `LP - HODL = 2*S1 - (S0 + T0*P1)` over the shared basis `2*S0`. Fee income needs
no assumed rate: it appears as growth in the invariant `k = S*T`. Windows containing a
liquidity add or remove (side 2/3) were excluded.

**The invariant diagnostic came first, and it disqualified two venues.** Absent deposits
`k` may only grow, and only by fees:

| protocol | windows | k<0 | median k growth | p90 |
|---|---|---|---|---|
| **Pump AMM** | 1,003 | **1%** | **+0.443%** | +3.10% |
| Meteora AMM V2 | 180 | 27% | +53.4% | +907% |
| Raydium CPMM | 262 | 66% | -21.0% | +65.9% |

Only Pump AMM behaves like a constant-product pool on this tape. Meteora AMM V2 and
Raydium CPMM reserve paths are unusable here (Meteora is a dynamic AMM with rebalancing
vaults, so `[9]`/`[10]` do not carry simple pool reserves). A first pass that skipped this
check reported a spurious "+47% Meteora edge" built entirely on that broken data.

**Result on the one trustworthy venue, Pump AMM:**

| horizon | train median | held median | n (train/held) |
|---|---|---|---|
| 5 min | **-0.192%** | **-0.236%** | 498 / 227 |
| 15 min | **-0.680%** | **-2.616%** | 136 / 59 |

**Negative in both periods at both horizons.** Fee income of about +0.45% per 5-minute
window does not cover impermanent loss of about -0.64%. It degrades with horizon. Means
are far worse than medians (-9% to -20%), because windows with large price moves produce
large IL.

`POSITIVE IN BOTH PERIODS: none.` The kill criterion fired.

And this understates it: `LP - HODL` is the LP-specific term only. HODL itself is deeply
negative on this population, so LPing is the worse side of an already-losing basket.

**Scope of the claim.** This closes passive full-range LP on Pump AMM, the venue holding
most of the addressable population. It does **not** test Meteora AMM V2 or Raydium CPMM,
whose reserve data this tape cannot support. Reopening either needs a different data
source (per-DEX account decoding, TODOS #4), which is not worth building on this result.

### Standing item, zero cost: the fade venue watch

TODOS 9d is the only quantity this project has measured that is **positive in both
periods** (+7.0% training, +15.7% held out at 300 s, short side). It is blocked solely
by venue: Jupiter Perps caps at five markets, Drift lists nothing minted this hour, spot
shorting requires holding the token, and one-sided LP is backwards for the thesis.

The research is done. If a venue ever lists new mints for shorting or a borrow market
appears, this becomes an execution question with the edge already quantified.

**Owner:** Operator. **Cadence:** quarterly, ~30 minutes. **Cost:** zero.

---

## Sequencing

```
W1  (exclusion test)      ####                          3-4 human days, gate 1
W2  (ground truth)        ########################      1.5-2 human weeks, gate 2
W3.0 (recorder uptime)    ###                           starts day 1, wall-clock bound
W3A (migrated swing)              ##########            after W2.5 + W3.0
W3B (LP profiling)            ##########                after W2.5, not blocked by W3.0
```

W1 runs first because it is cheap and it either kills or revives the retired rule set.
W2 runs in parallel because it is hypothesis-independent and gates every W3 number.
W3.0 starts on day one because uptime takes calendar time to prove. W3B can begin as
soon as W2.5 lands, since it needs no new recording.

### Decision gates

| Gate | Question | Expected | If unexpected |
|---|---|---|---|
| 1, end of W1 | Does creator filtering lift gross edge past the friction floor? | **No** | Rule set revives; re-run the full sweep with nine Strict predicates |
| 2, end of W2.5 | Does the chain-derived cost model match the Axiom-derived one within 75 bps? | **Yes** | Everything measured so far reopens, including this No-Go |
| 3, end of W3 | Does either hypothesis show a both-period positive net of measured cost? | unknown | If neither, stop building and reconsider whether this market is tradeable at retail size |

---

## Explicitly out of scope

Named so they are not quietly reintroduced.

- **No `--since` flag** for confirmation-era sweeps. Cancelled by the operator. The
  confirmation asymmetry was measured at 1.7 points against a 12-point deficit and does
  not change any verdict.
- **No execution or relay code.** Phase 1 stays closed. Nothing here places an order
  except the 3-5 manual browser trades in W2.4, which the operator places by hand.
- **No archival RPC spend** ($200-500/mo, TODOS #2). Everything in this plan runs on the
  existing tape plus one ~$50/mo live endpoint for W2.
- **No new gate predicates** until a feature clears both periods in a study.
- **No multi-variant allocation** (TODOS #1). Its trigger needs 50+ round trips and
  positive expectancy net of measured cost. Neither exists.
- **No `/token-analysis` integration.** Ticker-keyed, and a ticker-keyed creator answer
  is worse than no signal.

---

## Open questions for the operator

1. **W2.0 spend.** Approve the ~$50/mo RPC endpoint? W2 cannot start without it.
2. **W1 sequencing.** Run the exclusion test first, or skip straight to W3 given the
   honest prior? The test costs ~6 CC hours and buys a defensible close.
3. **W3 priority.** A and B are independent and B is not blocked by recorder uptime.
   Run both, or B first since it starts sooner?
