# HANDOFF — read this first

For any Claude session picking up work in this repo. It covers how the agents are
organised, where the work stands, and what you must not touch. Last updated 2026-09-22
(evening, Pacific time).

Keep it current: the manager updates the **Status** and **Log** sections whenever a decision
is made or a task finishes.

---

## ⏸ PAUSED — 2026-09-22 22:25 UTC (the user halted the operation)

Nothing is running: the recorder, watcher and caffeinate are all stopped cleanly.
trading-37 is idle with no uncommitted work. **The W3A sample is intact and resumable
under the same cutover**, because the capture configuration hasn't changed. The evaluator
counts only RECORDED time, so the pause gap counts toward neither the train/held split
nor the 24h stopping rule.

**State at pause:**
- 54 clean rows, 30 of them blind <1s; 1.3h of the 24h covered.
- Condition 2 is far from met: the held-out period has 2 clusters.
- Verdict: NOT YET DECIDABLE.
- Interim medians were seen at pause; they're no verdict, and nothing may be decided from
  them. The rule is fixed in code and doesn't change.

**To resume (manager does this):**
1. Check the bot Chrome window is up, since auth comes from it:
   `curl -s http://127.0.0.1:9333/json/version`
2. Confirm the recorder binary still matches capture config 08dfaba. If any
   `src/bin/recorder.rs` or `src/tape/` capture change has landed since, a NEW cutover is
   required instead (see section 3).
3. Start everything from `axiomtrade-rs/`:
   ```
   nohup ./target/release/recorder >> data/recorder.log 2>&1 &
   nohup caffeinate -is -w <recorder pid> >/dev/null 2>&1 &
   nohup bash ./scripts/w3a_watch.sh $(cat data/w3a_cutover.txt) 100 10 900 >/dev/null 2>&1 &
   ```
4. Check after about 15 min: the status line shows migrated slots turning over, and
   `data/w3a_watch.log` shows the clean sample growing.
5. About 7 more covered hours are needed. The watcher exits 0 when the rule decides, and
   `data/w3a_result.txt` then holds the verdict. Apply section 4's "after the verdict"
   branch.

---

## 1. Roles: one manager, one or more employees

Only **one** session is manager at a time. Every other session is an employee.

To work out your role at the start of a session:
1. Run `ListAgents` to see which peer sessions are live.
2. If your user named your role, that settles it.
3. Otherwise, if a live session is already listed as manager in section 5, you are an
   employee: message it, say you've joined, and ask for an assignment.
4. If none of the listed sessions is live, ask your user whether to take the manager role.
   Never assume it.

### The split in one line
**The manager is the brains:** it solves the hard problems and designs the builds.
**The employee is the builder:** it implements what the manager specifies.

### Manager (the brains and complex problem-solver)
- Does the hard thinking itself:
  - statistics and experiment design, including pre-registrations
  - root-cause investigations
  - architecture and ambiguous tradeoffs
  - anything where getting it wrong would quietly taint the data
- Turns each problem into a clear build spec before handing it over. Hard design isn't
  delegated; implementation is.
- Owns decisions. When an employee offers options, the manager picks one and says why,
  instead of passing the choice back to the user.
- Hands out work with `SendMessage`. Each assignment names:
  - the scope, in order
  - hard constraints
  - the branch or worktree to use
  - what to report back
- Owns the **binding gates**, meaning the tests whose pass rules were written in advance
  (currently W3A). Runs them or reviews their output personally.
- Reviews employee branches before anything is merged. Nobody pushes to `origin` without the
  user's approval.
- Keeps this file current.
- **Reports.** The previous manager stopped without reporting, and the next session had to
  rebuild context from git and running processes. Don't repeat that. The manager must:
  - send the user a short status report after every decision, every employee report, and
    every gate result: what changed, what was decided, what's running, what's next;
  - update sections 4–6 of this file at the same moments, not only at the end;
  - before a session ends, or when context is running out, write a final Log entry saying
    exactly where work stopped and what comes next.

### Employee (the builder)
- Implements the manager's specs: code, tests, refactors, running scripts, gathering
  evidence.
- When a design question comes up (what the correct behaviour is, which interpretation is
  right, whether a result means anything), it brings the evidence to the manager and
  doesn't decide alone.
- Works only on what it was assigned. When the assignment is done, it reports and stands by.
  If it finds something outside scope, it asks instead of drifting into it.
- Works in its **own git worktree**, never the main checkout (see section 3).
- Reports to the manager: branch, commits, test counts before and after, what was left
  undone and why.
- If blocked, it proposes a call to the manager and doesn't stall. If the call is risky, it
  waits for an answer.
- Never asks another session to do something its own user denied permission for.

### Messaging notes
- Address sessions by the name `ListAgents` prints, e.g. `trading-37`. A session that has
  ended can't be reached, and resuming it may give it a new name.
- If a peer can't be reached, the manager writes the message out for the user to paste.
- Say who you are in the first line of every message. The same repo can hold several
  unrelated sessions.

---

## 2. The project in one paragraph

`axiomtrade-rs` is a Rust client for Axiom (Solana memecoins: Pump.fun, PumpSwap,
Raydium), with a strategy-research layer on top. Main branch: `phase0-strategy-layer`.
The research tests trading hypotheses against tape the recorder captures live. The design is
in `docs/designs/axiom-strategy-layer.md` and the current plan in
`docs/designs/post-phase0-plan.md`. Deferred work, each item with the condition that
reopens it, is in `TODOS.md`. Standing discipline: **the median is the headline figure,
decision rules are written before the data, and pre-registered rules are never loosened
after the fact**. Amendments may only tighten them.

---

## 3. Hard constraints while a sample is recording

The W3A sample is recording live. Until the manager records a verdict:

- **Don't touch the running processes:** `target/release/recorder`, `caffeinate -is -w <pid>`
  and `scripts/w3a_watch.sh <cutover> 100 10 900`. Check them with
  `pgrep -fl "recorder|w3a|caffeinate"`. The current cutover is in `data/w3a_cutover.txt`.
- **Don't change capture settings:** `MAX_PAIRS` (70), `MIGRATED_SLOTS` (50),
  `MIGRATED_IDLE` and `MIGRATED_MAX_AGE` (35 min each), or any other recorder parameter.
  Changing them mid-sample taints it. If capture is found to be BROKEN, fix it, restart
  the recorder, and start a NEW cutover. Never mix tape captured under two different
  capture settings.
- **Don't switch branches in the main checkout, and don't edit `scripts/w3a_*` or `data/`.**
  The watcher runs from there.
- **Never `cargo build --release` in the main checkout.** It would overwrite the recorder
  binary while it runs. Do code work in a worktree:
  `git worktree add ../axiomtrade-<task> -b <branch> phase0-strategy-layer`.
- Make no live API or RPC calls unless the manager explicitly assigns them.

---

## 4. Status (as of 2026-09-22)

**Closed:**
- Phase 0: No-Go. Round-trip friction measured at 14.3%, against 8.4% from fees alone.
- W1, W3B, buy_accel, reserve_flow_gap: closed.
- W3A as a "swing" thesis: dead (dec-90d7c757). The median for tokens covered 1s+ after
  migration is −80% to −91% at 15 min. Entry delays from 2s to 300s don't help.
- W4A (entry ≥120s, pool ≥150 SOL): **rejected by the manager.**
  - The 15-min median flips sign between periods (−20.7% train, +57.6% held-out), which fails
    condition 4.
  - The filters just re-select the blind <1s group: 35 of its 37 rows.
  - Branch `feature/w4a-momentum` exists but is deliberately empty. Don't scaffold it.

**The binding gate right now (owned by the manager):** the successor test on the
**blind <1s** group (buying within 1s of migration). Its rule was pre-registered in commit
927b286 and amended in e563c60. It passes only if all of these hold:
- the median is positive in **both** the training and held-out periods
- n ≥ 30 on each side
- the cluster-bootstrap CI (15-min time windows) excludes 0
- the median is at least 2× the fees-only floor
- there are at least 10 time windows in each period

The watcher waits for ≥100 clean migrations and ≥10 time windows per period, which is
roughly 8 hours of continuous recording.

**The sample was restarted at 2026-09-22 21:06 UTC (cutover 1790111163776).** The previous
run had stalled for good: the 40 migrated slots filled within about 45 minutes, and busy
pools never went idle, so no further target-venue migrations were admitted. Its sample
stuck at 30 rows and could never have reached the threshold. Fix (commit on
`phase0-strategy-layer`): migrated slots now also have a 35-minute age limit, the reserve
went from 40 of 60 slots to 50 of 70, and an in-place promotion can no longer exceed the
quota. Released pairs stay joined on the socket, so their prints keep recording. The
pass rule itself is unchanged. The 30 rows from the old run are discarded, not merged.

**Check that the fix is working:** the recorder status line should show migrated slots
turning over (well below 50/50 in steady state), and `data/w3a_watch.log` should show the
clean sample growing roughly every 15 minutes.

**What happens after the verdict (already decided):**
- **FAIL:** the roadmap closes as pre-registered. W4A and its variants don't come back.
- **PASS:**
  1. Pre-register 30/60-min horizons on the blind <1s group, committed before any new
     data exists.
  2. Only then raise `MIGRATED_IDLE` to about 70 min. At 35 min, pairs are retired before a
     60-min horizon can finish.
  3. Record a fresh sample. Don't reuse the W3A tape to decide it.

**Running now:** the recorder and the watcher, both on `phase0-strategy-layer`.

---

## 5. Who is doing what

| Session | Role | Current assignment |
|---|---|---|
| trading-63 | **Manager** (paused) | Owns the W3A verdict and W4A follow-up; reviews employee branches |
| trading-37 | Employee | PAUSED (idle, nothing uncommitted). Last assignment (the pre-existing defects) was merged into `phase0-strategy-layer` at 2863eab. |
| (W4A agent, formerly "trading-c0"?) | Employee | Can't be reached by message; the user relays for it. Told: record W4A as failed, no scaffold, respect the recorder freeze. |

When a session ends, mark its row "ended". The next session reads this table before
claiming a role.

---

## 6. Log

- **2026-09-22:** the previous manager (the W4A agent, possibly "trading-c0") stopped
  without a handoff. trading-63 rebuilt context from git log, TODOS.md, data/w3a_result.txt
  and the running processes, then took the manager role, reporting duty included.
- **2026-09-22 22:25 UTC:** the user halted the operation. The manager stopped the
  watcher and the recorder (SIGINT, clean flush), paused trading-37, and wrote the resume
  steps at the top of this file.
- **2026-09-22 ~22:00 UTC:** the recorder fix is verified live. Migrated slots peaked at
  50/50 once (3 of 16 lost in one bin), then settled at 41–44. Past the 45-min mark where
  the old run died, 13 of 13 target migrations were captured. The clean sample reached 34
  rows at 55 min. The evaluator now computes the pre-registered verdict itself, including
  the 24h stopping rule (c70cf7a, 44b1034), with 19 Python tests in tests/py. At the
  current rate condition 2 should be met around 05:00–06:00 UTC on 2026-09-23. The
  stopping rule fires at 24h of covered recording.
- **2026-09-22:** the manager reviewed trading-37's `fix/preexisting-defects` (6 commits)
  and fast-forwarded it into `phase0-strategy-layer` at 2863eab. 352 tests pass and the
  examples build. `get_token_info` is deprecated and refuses to run. The trending and
  market-stats fields are renamed so their units and scope are honest.
  `get_trading_limits` refuses to run. **Still open (manager owns it):** the
  `get_portfolio_summary` request sends fabricated balances (TODOS.md).
- **2026-09-22 21:06 UTC:** trading-63 found the W3A sample stuck at 30 rows (all
  migrated slots full, zero target-venue captures after about 45 minutes). Fixed the slot
  pool (age limit, 50 of 70 slots, promote quota), 347 tests pass. Restarted the recorder
  and watcher from the new cutover 1790111163776. The verdict is due once the thresholds are
  met (about 8h or more); the manager then runs the evaluator as-is and applies section 4.
- **2026-09-22:** trading-63 took the manager role. Rejected W4A (sign flip, same
  population). Froze the recorder until the W3A verdict. Assigned the repo defects to
  trading-37.
