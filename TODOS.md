# TODOS

Deferred work from the `/plan-ceo-review` of 2026-09-20. Every item here was explicitly
deferred during that session, not forgotten. Each carries the trigger that makes it worth
building.

Design doc: `docs/designs/axiom-strategy-layer.md`

---

## 1. Multi-variant allocation ("the 10x")

**What:** Run several strategy variants concurrently at small size, each carrying its own
measured expectancy, and shift position size toward the variants that are actually winning.

**Why:** Turns "discover what wins" from a spreadsheet exercise gated on your attention
into something the bot does continuously. This is the most ambitious version of the stated
goal.

**Trigger — all three, or it stays deferred:**
- >= 50 completed round trips
- criterion 6's median transfer gap **not materially negative**
- expectancy **positive net of measured round-trip cost**

**Why not now:** each variant gets a fraction of an already-tiny trade count, and memecoin
returns are skewed enough that a variant can look like a winner because it caught one lucky
token. Allocating real capital on that is worse than one rule set honestly measured.

**Effort:** human ~2-3 wks / CC ~1-2 days · **Priority:** P2 · **Depends on:** T28

---

## 2. Full-tape indexing and counterfactual fill simulation

**What:** Reconstruct the fill-by-fill tape across Pump.fun / PumpSwap / Raydium; build
t=0 wallet-graph features at scale (deployer history, funding-source graph, sniper
clustering); simulate what price you *would* have received at size X.

**Why:** Your own trade count caps learning at a few hundred a month. The chain carries
millions of labelled examples, free.

**Trigger:** the transfer test has completed and criterion 6 has been reported, **plus** a
separate decision to commit the $200-500/mo archival RPC spend.

**Context:** proposed by the cross-model review during office hours. Absorbed as a
direction, scope-gated because it is a larger product than the execution path it serves.
Candidate tooling: `sevenlabs-hq/carbon`, `rpcpool/yellowstone-grpc`.

**Effort:** human ~4-6 wks / CC ~2-3 days · **Priority:** P3 · **Depends on:** #1's trigger

---

## 3. WebSocket keyed subscription registry

**What:** `SubscriptionType` (`src/websocket/messages.rs:34-42`) is a coarse enum storing
no token address, so `reconnect()` (`src/websocket/client.rs:454-481`) has empty restore
arms for `PriceAlerts` and `Portfolio` and **cannot** restore per-token price rooms even in
principle. Fix requires a registry keyed by room identifier.

**Why not now:** v1 takes the mark from REST polling, not WS price rooms, so this is not on
any live path. Discovery (`new_pairs`) does survive reconnect because it restores under
`MarketData`.

**Trigger:** any move to WS-sourced marks, or any use of per-token price rooms.

**Effort:** human ~2-3 days / CC ~1-2h · **Priority:** P3

---

## 4. Fee decomposition and pool-reserve decoding

**What:** Split `total_fee` into base vs priority vs Jito tip (needs ComputeBudget
instruction decoding plus consumed units); capture pool reserves before and after each fill
(needs per-DEX account decoding across pump.fun, Raydium, Meteora).

**Why not now:** neither is needed to answer "what did this trade cost me" — `total_fee`
plus the lamports delta already answers that. This is the carbon-scale work the design
defers.

**Trigger:** wanting to attribute cost between fee types, or needing reserves for the
counterfactual simulator (#2).

**Effort:** human ~1-2 wks / CC ~1 day · **Priority:** P3

---

## 5. Unattended / overnight operation

**What:** Everything needed to leave the bot running while you sleep: an external watcher
that survives the process dying, an alert channel that reaches a closed laptop, and an
execution path that does not depend on a desktop browser session.

**Why not now:** v1 is attended-only by decision. Browser execution needs a logged-in
Chrome and terminal alerting needs someone watching the terminal — both assume you are
there.

**Trigger:** wanting to trade overnight. **Reopens failure mode 8**, which is currently an
accepted ceiling rather than a solved problem: today nothing automatic sells a position if
the process dies.

**Context:** the separate watchdog binary was designed and then cut once attended-only was
settled. Its design is in the review history if this is revived.

**Effort:** human ~1-2 wks / CC ~1 day · **Priority:** P3

---

## 6. OS keychain credential storage

**What:** Move the Axiom email/password, the OTP inbox password, the session token file and
the Chrome profile reference into the OS keychain.

**Why not now:** 0600 permissions were chosen instead — logged as accepted shortcut
`dec-6ab520b5`.

**Ceiling being accepted:** any process running as you can read all four, which together
permit full account takeover including withdrawal.

**Trigger:** the machine becomes shared or multi-user; the profile directory could reach
cloud sync or backups; or the account grows past what a single file read may cost.

**Effort:** human ~1 day / CC ~1-2h · **Priority:** P2

---

## 7. Decide the fate of `src/client/enhanced_client.rs`

**What:** After T30 moves rate limiting and retry into `make_authenticated_request`,
`enhanced_client.rs` (222 lines) has no callers. Decide whether to delete it or find it a
purpose.

**Why it is not just clutter:** the file composes `RateLimiter` and `retry_with_config`
(`:118` and `:124`) and is named as though it is the correct path for every request. It
will not be. A future reader adding an endpoint would reasonably route through it and get
**double rate limiting and double retry** — and double retry on the order endpoint is the
duplicate-position bug wearing a different hat.

**Current state:** it is the *only* consumer of `utils/rate_limiter.rs` and
`utils/retry.rs` today, which is exactly why the eng review flagged the rewiring as having
no implementing task. After T30 both utils are consumed by the auth helper instead.

**Trigger:** once T1's contract capture is complete and T30 has landed. The capture may
reveal a use for a separate wrapper (for example if the relay path needs different retry
semantics from the REST path), so deleting it today would be premature.

**Where to start:** `grep -rn "EnhancedClient" src/ examples/` — if that returns nothing
outside the file itself, delete it and drop the `[[example]]` entries that reference it.

**Effort:** human ~1h / CC ~10min · **Priority:** P3 · **Depends on:** T30

---

## 8. Surfaced but never presented for decision

Raised during the expansion scan, held back as lower priority. Available on request.

- **`--replay <date>` mode** — feed recorded market data back through the strategy so a rule
  change can be evaluated against days you have already lived through. Pairs naturally with
  the decision trace.
- **Per-position cost-basis receipt** — a one-screen summary per closed position with
  Solscan links, so any number the bot claims can be clicked through and verified.

---

## 9. A mark-confirmation source for `StaleMark`

**What:** Wire `MarkMonitor::on_confirm_ok` to an independent source of a pair's current
price, so a quiet-but-healthy pair is not force-exited after 10 s without a print.

**Why:** On a constant-product pool the price only moves on a trade, so a quiet pair's last
print is still correct. With nothing wired, `StaleMark` exits on silence alone, and each
false positive costs a full round trip (8.4%+ at the 0.25 clip). The rule is faithful to the
design and fails safe; the question is how much it costs.

**Candidates:** `/pair-info-essential-batched`, if it carries a price (unverified); pool
reserves read over RPC (needs the per-DEX decoding in #4).

**Trigger:** `trader replay` on recorded tape reports the 10 s rule firing more than about
once per held hour. Below that, the forced exits are rare enough to leave the rule as it is.

**TRIGGERED 2026-09-21:** the first recorded tape measured ~38 firings per held hour across
all pairs. This is now a blocker before any live trading. Pool events (side code 3,
liquidity removed) are decoded now, which covers the rug case a confirmation source was
partly meant to catch.

**SOURCE VERIFIED 2026-09-21:** `/pair-info-essential-batched` carries a price. Contract, read
from the web app's own bundle and confirmed with one request from the signed-in tab:
`POST https://api.axiom.trade/pair-info-essential-batched`, body `{"pairAddresses": [...]}`
(the app batches 50), cookie auth. Response: an object keyed by pair address, each
`{tokenImage, tokenTicker, tokenDecimals, supply, currentPriceSol}`. HTTP 200, 1.6 s round trip
for 3 pairs. `supply` also gives market cap, which the tape's prints lack.
**FRESHNESS MEASURED 2026-09-21** (240 polls, one per 3 s over 12 min, 50 pairs per request,
11,568 answers on 141 pairs, against the recorder's own `t:` prints; 0 errors, no rate limiting,
median round trip 86 ms, max 871 ms):

`currentPriceSol` is the pool's spot price from reserves — it equals `[9]/[10]` of the pair's
last print exactly, at full precision, where print `[4]` is rounded to 5 significant figures.
Compare on `[9]/[10]`, not on `[4]`.

How often it equals the newest print the recorder had, by protocol:

| protocol | n | agrees | lags a newer print | different basis | no price |
|---|---|---|---|---|---|
| Pump V1 | 5651 | 94% | 4% | 0% | 2% |
| LaunchLab | 2559 | 90% | 6% | 4% | 0% |
| Pump AMM | 1056 | 78% | 9% | 11% | 0% |
| Raydium V4 | 222 | 100% | 0% | 0% | 0% |
| Raydium CPMM | 271 | 54% | 26% | 18% | 0% |
| Meteora AMM V2 | 1629 | 21% | 12% | 66% | 0% |
| Virtual Curve | 525 | 0% | 2% | 50% | 48% |

Pump V1 and LaunchLab are where essentially every gate entry lands. On pairs quiet for 10 s+ —
exactly the case `StaleMark` force-exits — 83% of all answers agreed with the last print.

**Limits.** It is not always fresher than the socket: when it lags, the median lag is 3.1 s but
p90 is 122 s, and a few pairs lag permanently (one Pump V1 pair was 60 s behind on all 60 polls).
Some pairs return no price at all. So **confirm only on agreement**: if the returned price equals
our last print's reserve spot, refresh the mark; on any disagreement, missing price or error,
confirm nothing and let `StaleMark` act as it does today. A disagreement is never a new mark.

**BROWSER-ONLY ROUTE (measured 2026-09-21).** This endpoint answers only a real browser
session. With the same cookie jar and the byte-for-byte header set Chrome sends (captured over
CDP: accept, accept-language, sec-fetch-*, sec-ch-ua*, origin, referer, UA, HTTP/2), `reqwest`,
`curl` and `bun` each got **HTTP 404**, while the page itself got 200. Not auth, not the path:
the same three clients with the same cookies get 200 from the auth-gated `/user-data`. So the
recorder polls it **through the bot's Chrome window over CDP** (`Runtime.evaluate` in the
axiom.trade tab), which is the window it already depends on for its session. `trader doctor`
now probes this and warns when it is unreachable. Anything else that wants Axiom data should
expect the same: test the route from a non-browser client before designing around it.

**Next, to measure what the rule is worth rather than assume it:** have the recorder poll this
endpoint every ~3 s for its active pairs and write the answers as their own frames, then let the
sim's stale rule consult them. That turns TODOS #9 into a number the sweep can read.
Another candidate seen in the app's traffic, not yet read: `POST /wo/pool-state` (reserves).

---

## 9b. KOL / smart money is a filter, never a trigger

**DECIDED 2026-09-21 (operator), on 1,924 KOL buys across 327 pairs.** Copy-trading a
smart-money buy is not an entry trigger and is not to be built as one. `trader kol` times
entries from the KOL's own print, and every timing loses out of sample: front-run bound
-16.0%, same block -16.3%, at the signal -18.0%, +2 s -24.6%, +4 s -27.2%, decaying
monotonically with delay.

**Why no execution work fixes it:** the information itself is worth about +2% gross. The
impossible front-run reaches +2.2% before costs and the same-block fill +1.6%, against 8.4%
fees and ~15% total friction. At the signal, gross is already negative (-0.2%). There is no
latency to win back either — the `smart_money` frame lands within ~20 ms of the KOL's print,
and the price runs a mean +4.1% in the 2 s before a follower can fill.

Forward price from a follower fill is flat in training (-0.8% at 10 s to +1.7% at 300 s) and
-3.5% to **-20.8%** held out (median -45.1%, 74% down): the sign flip got worse with more data.

**What is still allowed:** KOL presence as a baseline filter — a marker that a pool is alive —
since `kol_buy_sol` / `kol_net_sol` keep consistent positive spreads in the 60 s-grid study.
The least-bad cell is the FIRST KOL buy on a pair, same block: -8.7%, 37% win, n=281. Still
negative. Filter, not trigger.

## 9c. Volume-clock toxicity: the thesis inverted

**MEASURED 2026-09-21.** Heavily buy-skewed flow is the WORST cell, not the best: above +0.42
one-sidedness, -25.0% training and -33.5% held out, against -14.6% / -15.4% for sell-skewed
flow. Consistent in both periods (-10.3 then -18.2 points of spread). Buying into one-sided
buying is being the last buyer while informed flow exits; `trades_1m` agrees (-17.5 then
-32.3). Any future "momentum" or "FOMO" entry design starts from this result.

`buy_accel` and `reserve_flow_gap` both flip sign out of sample and are not entry signals.
Keep `reserve_flow_gap` as the data-integrity check it was built to be.

## 9d. Fading the decay: real as a price move, unavailable as a trade

**MEASURED 2026-09-21** on 4,371 sampled entries (forward price only, no costs, no exit
rules). The short side of our own entry instants:

| horizon | short mean, training | short mean, held out | win | token doubles |
|---|---|---|---|---|
| 30 s | -1.7% | +3.4% | 47% | 0.5% |
| 60 s | -0.8% | +4.1% | 50% | 1.4% |
| 120 s | -0.5% | +7.8% | 58% | 2.6% |
| 300 s | **+7.0%** | **+15.7%** | 65% | 4.7% |

This is the first quantity measured on this tape that is positive in BOTH periods. It still
does not clear the ~15% friction floor in training, and only matches it held out, before any
borrow or funding cost — and ~5% of these tokens double inside five minutes, where a short
loses more than its stake.

**The blocker is the venue, not the signal.** These are mints minutes old:
- Jupiter Perps is an LP-pool model capped at five markets (BTC, ETH, SOL, plus stables).
- Drift lists 30+ established alt and memecoin markets, none of them a mint from this hour.
- Spot shorting needs the token in hand, and the only way to hold it is to buy it, which is
  the long this tape says loses.
- **One-sided LP provisioning is backwards for this thesis**: on a constant-product pool an LP
  accumulates the falling asset. It pays fees while ending up long the token that collapsed —
  it wins only if price returns to the range, which is exactly what the decay says it does not.
- Hedging with a correlated major does not work: a -45% idiosyncratic collapse has almost no
  correlation with SOL.

**Revisit if** a venue ever lists new mints for shorting, or a borrow market appears. The edge
is already quantified above, so that becomes an execution question rather than a research one.

## 10. The execution relay's browser: the bot's own Chrome window

**What:** The design's order path (Phase 1 step 8) drives a logged-in Chrome over CDP
(`CHROME_USER_DATA_DIR`, SingletonLock checks in `doctor`). The operator trades in Safari and
signs in with Google.

**Why it matters:** Safari automation (`safaridriver`) runs in isolated sessions that do not
share the everyday login, and Google sign-in inside an automated window is often refused. The
likely answer is a dedicated Chrome profile logged into Axiom once, used only by the relay,
which also keeps the relay from sharing (and killing) the operator's single-use refresh token.

**DECIDED 2026-09-20 (operator):** the bot's own Chrome window, dedicated profile at
`~/.axiom-bot/chrome-profile`, launched with remote debugging on port 9333. The operator signs
in with Google there once. Today it supplies the session (`src/browser/chrome.rs`, the
recorder's default `AXIOM_LOGIN=chrome`); the execution relay will drive the same window.
Supersedes dec-716d747c (relay on the everyday user-data-dir), which Chrome 136+ makes
unworkable anyway: it ignores `--remote-debugging-port` on the default profile.

**Still open:** whether Google keeps that sign-in alive indefinitely in a debugging-enabled
profile, and how the relay places orders through it. Settle before execution code.

**Measured on the way here (2026-09-20):** Axiom's edge drops requests with lowercase header
names (socket: 444; identical headers Title-Cased: 101), and a genuine but already-used refresh
token gets HTTP 418 while a forged one gets 401. Both are handled in code now.

---

## 11. Debug-port on/off switch and a password gate

**What (operator request, 2026-09-20):** two controls for the bot's Chrome window:
- **Turn the debugging port on and off**, so it is only open while the bot actually needs it.
  Chrome cannot close the port on a running window, so "off" means relaunching the window
  without `--remote-debugging-port`. The Google sign-in survives, because it lives in the
  profile, not the port.
- **Enter a password** before the port opens or the bot can use the session. Confirm the exact
  meaning when this is picked up: a passphrase that unlocks the bot at start, or one that
  guards the port itself. Chrome's port has no authentication of its own, so the gate has to
  live in `trader`/`recorder`. Likely pairs with #6 (keychain), e.g. a passphrase that unlocks
  stored secrets.

**Why:** the port is a credential. While it is open, any local process can drive that window,
Axiom session included (see `src/browser/chrome.rs`).

**Trigger:** after the rest of the plan's build order is finished, per the operator. Backlog
until then.

---

## Pre-existing repo defects not on the v1 path

Recorded so they are not rediscovered. None was on the v1 path because v1 does not call
these paths. Fixed on branch `fix/preexisting-defects` (worktree `../axiomtrade-defects`,
employee trading-37, reviewed and merged by the manager); commit hashes below are on that
branch, rebased onto `phase0-strategy-layer`.

- **FIXED, already on this branch before the cleanup pass (verified, not re-fixed).**
  `cargo test` was RED out of the box: `utils::user_agents::tests::test_mobile_detection`
  failed on the pristine upstream tree (commit `a01e543`) because `parse_browser_info`
  matched `"Mac OS X"` before `"iPhone"`/`"iPad"`/`"iPod"`. Already fixed by the time this
  branch was cut (`utils/user_agents.rs:156`, ordering corrected with a comment). Recorded
  as the test-count baseline: 344 passing before this cleanup's own additions.
- **FIXED, already on this branch before the cleanup pass (verified, not re-fixed).**
  Ignored `Result` in key derivation, `utils/p256_crypto.rs:55`. Already carries
  `.expect("pbkdf2 into a fixed 32-byte array cannot fail on output length")`.
- **FIXED (cd34fc9).** `validate_token_mint` was duplicated byte-for-byte in
  `trading.rs:402` and `market_data.rs:569`. Extracted to
  `utils::validation::validate_token_mint(&str) -> Result<(), String>`; both clients map the
  string into their own error type. 5 new unit tests.
- **FIXED (535d45e).** `examples/advanced/automated_trading_bot.rs:556` returned a
  hardcoded `total_pnl: 25.50, win_rate: 0.65`; `high_frequency_trading.rs:608` returned
  `executed: true, fill_quantity: 50.0, realized_pnl: 0.25` unconditionally. Both now derive
  from data the run actually produced (accumulated trade count/P&L, the signal's own
  requested size) instead of inventing numbers; metrics with no real basis became
  `Option<f64>`, printing "not tracked in this example" instead of a figure.
- **FIXED (9be11ea).** `get_token_info` and `get_token_analysis` parsed the same
  `/token-analysis?tokenTicker=` endpoint into two structurally incompatible types.
  Evidence (no live calls): `TokenInfo`'s shape matches `/clipboard-pair-info` (which
  `get_token_info_by_address` already calls correctly with that type); `TokenAnalysis`'s
  shape matches `strategy/gate.rs`'s measured `/token-analysis-v2` creator-analysis fields.
  `get_token_info` was therefore the wrong parse. It is now `#[deprecated]` and returns an
  explicit error naming `get_token_info_by_address`/`get_token_analysis` instead; it had no
  callers to update. `get_token_analysis` gained a doc note that the ticker-driven endpoint
  was separately measured as unreliable (a wrong ticker changed the response by one byte) —
  prefer pairAddress-driven `/token-analysis-v2` where the pair address is already known.
- **FIXED (9be11ea).** `get_trending_tokens`/`TrendingToken`: `price_change_24h` actually
  read `marketCapPercentChange` (renamed `market_cap_change_24h_pct`); `price_change_7d`
  was hardcoded `0.0` with no backing field (removed); `volume_24h`/`market_cap` read
  SOL-denominated fields with no unit in the name (renamed `volume_24h_sol`/
  `market_cap_sol`); `holders` cast `top10Holders`, a 0-100 concentration percentage, to
  `u64` (renamed `top10_holder_pct: f64`, no cast). `examples/market_data/trending_tokens.rs`
  updated to match; holder-count thresholds became concentration thresholds with the
  polarity flipped (high concentration is the risk, not low).
- **FIXED (9be11ea).** `get_market_stats`/`MarketStats`: `active_traders_24h`,
  `total_transactions_24h` and `new_tokens_24h` were all `array.len()` of the trending page.
  Removed — no field in `/meme-trending` backs any of them. The two real sums are kept,
  renamed `trending_volume_24h_sol`/`trending_market_cap_sol` with a doc comment stating
  they cover the trending page only, not the whole market (no whole-market endpoint exists).
- **FIXED (77b1e12).** `get_trading_limits` made no network call and returned five
  hardcoded constants as if they were live limits. No endpoint for this is documented or
  referenced anywhere in the repo. Now returns an explicit error instead of a guess;
  `examples/trading/simple_trade.rs` (its only caller) already handled the `Err` path and
  now says limits are unknown rather than implying a transient failure.
- **STILL OPEN (901f682 documents it; behavior unchanged).** `get_portfolio_summary` sends
  hardcoded `totalSolBalance: 0` and an empty `tokenAddressToAmountMap`
  (`src/api/portfolio.rs`, with the author's own TODO) regardless of the wallets' actual
  holdings. Unknown whether `/portfolio-v5` trusts these client-supplied numbers or derives
  them server-side — not checked against the live endpoint. Fixing it for real needs two
  more endpoint integrations (`/batched-sol-balance`, `/batched-wallet-token-accounts`),
  out of scope for this cleanup. A prominent doc comment now names the hazard on the
  function itself. **Trigger:** before any code path uses portfolio numbers for sizing or
  risk. Owner: manager (trading-63 at time of writing).
