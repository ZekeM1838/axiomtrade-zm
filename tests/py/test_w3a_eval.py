"""Tests for scripts/w3a_eval.py's verdict logic.

The evaluator decides whether the roadmap continues or closes, and until now
nothing tested it. These tests exercise the module against synthetic,
in-memory data only — never data/journal.sqlite, never the running recorder.

Run with: python3 -m unittest discover tests/py

The module lives in scripts/, which is not a package, so it is loaded by
file path with importlib rather than imported normally.
"""
import contextlib
import importlib.util
import io
import json
import os
import pathlib
import random
import sqlite3
import statistics
import sys
import tempfile
import unittest
from unittest import mock

REPO_ROOT = pathlib.Path(__file__).resolve().parents[2]
MODULE_PATH = REPO_ROOT / "scripts" / "w3a_eval.py"


def _load_module():
    spec = importlib.util.spec_from_file_location("w3a_eval", MODULE_PATH)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


w3a = _load_module()

# The pre-registered floor at the rule's own worked example (1.0 SOL clip,
# 2x fees-only): median must be > 7.0%. Re-derived from the module's own
# constants rather than hardcoded, so a change to ROUND_TRIP shows up here
# as a changed floor rather than a silently wrong test.
FLOOR = w3a.PREREG_FLOOR_MULT * w3a.ROUND_TRIP[w3a.PREREG_CLIP]


def make_row(pair, t0, val, val_lp=None):
    """A minimal row as prereg_verdict consumes it: pair, entry time, and the
    two survivorship-treatment return values at the pre-registered horizon.
    """
    h = w3a.PREREG_HORIZON
    return {"pair": pair, "t0": t0, h: val, f"{h}_lp": val if val_lp is None else val_lp}


def make_period(prefix, t0, val, n=30, n_clusters=10, val_lp=None):
    """n rows spread evenly over n_clusters distinct clusters, all sharing
    one t0 (so they land in the same train/held period) and one return value
    (so the period's median is exactly that value, deterministically).
    """
    rows, clus = [], {}
    for i in range(n):
        pair = f"{prefix}{i}"
        rows.append(make_row(pair, t0, val, val_lp))
        clus[pair] = i % n_clusters
    return rows, clus


class PreregVerdictTests(unittest.TestCase):
    """Item 1: prereg_verdict on hand-built rows."""

    TRAIN_T0 = 500
    HELD_T0 = 1500
    SPLIT_MS = 1000

    def test_a_pass_when_both_periods_and_treatments_clear(self):
        train_rows, train_clus = make_period("tr", self.TRAIN_T0, 0.15)
        held_rows, held_clus = make_period("ho", self.HELD_T0, 0.20)
        blind = train_rows + held_rows
        clus = {**train_clus, **held_clus}

        verdict, ready = w3a.prereg_verdict(blind, self.SPLIT_MS, clus)

        self.assertTrue(ready)
        self.assertEqual(verdict, "PASS")

    def test_b_fail_when_held_out_median_just_under_floor(self):
        self.assertAlmostEqual(FLOOR, 0.07, places=6)
        train_rows, train_clus = make_period("tr", self.TRAIN_T0, 0.15)
        held_rows, held_clus = make_period("ho", self.HELD_T0, 0.069)  # < 7.0%
        blind = train_rows + held_rows
        clus = {**train_clus, **held_clus}

        verdict, ready = w3a.prereg_verdict(blind, self.SPLIT_MS, clus)

        self.assertTrue(ready)
        self.assertTrue(verdict.startswith("FAIL"), verdict)

    def test_c_fail_when_medians_clear_but_ci_includes_zero(self):
        """High spread across few (but sample-size-sufficient) clusters:
        the point-estimate median clears the floor comfortably, but a
        cluster bootstrap on only 10 clusters, 4 of which are strongly
        negative, cannot exclude zero. Condition 1 passes; condition 3 must
        not.
        """
        def wide_period(prefix, t0):
            rows, clus = [], {}
            for i in range(10):
                val = 0.50 if i < 6 else -0.40
                for j in range(3):
                    pair = f"{prefix}{i}_{j}"
                    rows.append(make_row(pair, t0, val))
                    clus[pair] = i
            return rows, clus

        train_rows, train_clus = wide_period("tr", self.TRAIN_T0)
        held_rows, held_clus = wide_period("ho", self.HELD_T0)
        blind = train_rows + held_rows
        clus = {**train_clus, **held_clus}

        # Confirm the premise directly: median clears, CI does not exclude 0.
        train_vals = [r[w3a.PREREG_HORIZON] for r in train_rows]
        train_ck = [clus[r["pair"]] for r in train_rows]
        ci = w3a.cluster_bootstrap_median_ci(train_vals, train_ck)
        self.assertGreater(ci["median"], FLOOR)
        self.assertLessEqual(ci["ci_lo"], 0.0)

        verdict, ready = w3a.prereg_verdict(blind, self.SPLIT_MS, clus)

        self.assertTrue(ready)
        self.assertTrue(verdict.startswith("FAIL"), verdict)

    def test_d_fail_when_only_the_last_print_treatment_fails(self):
        """Both treatments see the same rows (so n/clusters match), but the
        'scored at last print' values fail the held-out floor while the
        'uncovered dropped' values pass everywhere. Amendment 2(c) requires
        both treatments to pass; this must FAIL, not PASS.
        """
        train_rows, train_clus = make_period(
            "tr", self.TRAIN_T0, val=0.15, val_lp=0.15,
        )
        held_rows, held_clus = make_period(
            "ho", self.HELD_T0, val=0.20, val_lp=0.03,  # lp variant fails held
        )
        blind = train_rows + held_rows
        clus = {**train_clus, **held_clus}

        verdict, ready = w3a.prereg_verdict(blind, self.SPLIT_MS, clus)

        self.assertTrue(ready)
        self.assertTrue(verdict.startswith("FAIL"), verdict)

    def test_e_not_yet_decidable_with_n29_in_one_period(self):
        train_rows, train_clus = make_period("tr", self.TRAIN_T0, 0.15, n=29, n_clusters=10)
        held_rows, held_clus = make_period("ho", self.HELD_T0, 0.20, n=30, n_clusters=10)
        blind = train_rows + held_rows
        clus = {**train_clus, **held_clus}

        verdict, ready = w3a.prereg_verdict(blind, self.SPLIT_MS, clus)

        self.assertFalse(ready)
        self.assertTrue(verdict.startswith("NOT YET DECIDABLE"), verdict)

    def test_e_not_yet_decidable_with_9_clusters(self):
        train_rows, train_clus = make_period("tr", self.TRAIN_T0, 0.15, n=30, n_clusters=9)
        held_rows, held_clus = make_period("ho", self.HELD_T0, 0.20, n=30, n_clusters=10)
        blind = train_rows + held_rows
        clus = {**train_clus, **held_clus}

        verdict, ready = w3a.prereg_verdict(blind, self.SPLIT_MS, clus)

        self.assertFalse(ready)
        self.assertTrue(verdict.startswith("NOT YET DECIDABLE"), verdict)

    def test_f_covered_cohort_can_never_cause_a_pass(self):
        """prereg_verdict has no notion of 'cohort' at all — it trusts
        whatever list it is handed. The guarantee that the covered 1s+
        cohort can never drive a PASS is therefore entirely in main()'s call
        site, which must filter to 'blind <1s' before calling prereg_verdict.

        Two things are checked: (1) covered-cohort data that would, on its
        own, clear every condition and PASS if fed directly to
        prereg_verdict; and (2) main()'s source only ever calls
        prereg_verdict with the blind-filtered list, never with the
        unfiltered rows or the covered subset — so case (1) never reaches
        the function in practice.
        """
        train_rows, train_clus = make_period("cov_tr", self.TRAIN_T0, 0.30)
        held_rows, held_clus = make_period("cov_ho", self.HELD_T0, 0.30)
        covered_rows = train_rows + held_rows
        clus = {**train_clus, **held_clus}
        for r in covered_rows:
            r["cohort"] = "covered 1s+"

        # (1) In isolation this data passes -- it is genuinely PASS-worthy,
        # so the guarantee has to come from filtering it out, not from the
        # data being weak.
        verdict, ready = w3a.prereg_verdict(covered_rows, self.SPLIT_MS, clus)
        self.assertEqual((ready, verdict), (True, "PASS"))

        # (1b) The exact filter main() applies before calling prereg_verdict
        # excludes it.
        rows = covered_rows
        blind = [r for r in rows if r["cohort"] == "blind <1s"]
        self.assertEqual(blind, [])

        # (2) main()'s source never passes anything but the blind-filtered
        # list to prereg_verdict.
        source = MODULE_PATH.read_text()
        self.assertIn("blind = [r for r in rows if r[\"cohort\"] == \"blind <1s\"]", source)
        self.assertIn("prereg_verdict(blind, split_ms, clus, covered_ms(conn, args.since))", source)
        self.assertNotRegex(
            source, r"prereg_verdict\(\s*(rows|covered)\s*,",
            "main() must never call prereg_verdict with anything but the blind cohort",
        )

    def test_stopping_rule_fails_an_undecidable_sample_at_24h_covered(self):
        """AMENDMENT 2(d): condition 2 still unmet after 24 hours of covered
        recording is a FAIL. (Found missing by this suite's first version.)
        """
        train_rows, train_clus = make_period("tr", self.TRAIN_T0, 0.15, n=29)
        held_rows, held_clus = make_period("ho", self.HELD_T0, 0.20)
        blind = train_rows + held_rows
        clus = {**train_clus, **held_clus}
        day = w3a.PREREG_MAX_COVERED_MS
        self.assertEqual(day, 24 * 3600 * 1000)

        verdict, ready = w3a.prereg_verdict(blind, self.SPLIT_MS, clus, day - 1)
        self.assertFalse(ready)
        self.assertTrue(verdict.startswith("NOT YET DECIDABLE"), verdict)

        verdict, ready = w3a.prereg_verdict(blind, self.SPLIT_MS, clus, day)
        self.assertTrue(ready)
        self.assertTrue(verdict.startswith("FAIL"), verdict)
        self.assertIn("stopping rule", verdict)

    def test_stopping_rule_never_overrides_a_decidable_sample(self):
        """Past 24h, a sample that meets condition 2 is judged on the data."""
        train_rows, train_clus = make_period("tr", self.TRAIN_T0, 0.15)
        held_rows, held_clus = make_period("ho", self.HELD_T0, 0.20)
        clus = {**train_clus, **held_clus}
        verdict, ready = w3a.prereg_verdict(
            train_rows + held_rows, self.SPLIT_MS, clus, 2 * w3a.PREREG_MAX_COVERED_MS)
        self.assertEqual((ready, verdict), (True, "PASS"))


class ClusterBootstrapMedianCiTests(unittest.TestCase):
    """Item 2: cluster_bootstrap_median_ci."""

    def test_deterministic_under_its_seed(self):
        values = [0.1, 0.2, -0.05, 0.3, 0.15, -0.1, 0.25, 0.05, 0.4, -0.2]
        clusters = [0, 0, 1, 1, 2, 2, 3, 3, 4, 4]

        first = w3a.cluster_bootstrap_median_ci(values, clusters, seed=7)
        second = w3a.cluster_bootstrap_median_ci(values, clusters, seed=7)

        self.assertEqual(first, second)

    def test_resamples_whole_clusters_not_rows(self):
        """Three clusters, each internally uniform but wildly different from
        each other. Row-level resampling would treat the 60 values as i.i.d.
        draws from a fixed 3-point distribution and converge to a razor-thin
        CI; resampling whole clusters has only 3 atoms to draw from and must
        produce a far wider one. This is the module's own stated reason for
        clustering (see its docstring) — verified, not assumed.
        """
        values, clusters = [], []
        for cid, v in enumerate([0.05, 0.50, -0.30]):
            for _ in range(20):
                values.append(v)
                clusters.append(cid)

        cluster_result = w3a.cluster_bootstrap_median_ci(values, clusters, seed=0)
        cluster_width = cluster_result["ci_hi"] - cluster_result["ci_lo"]

        # Local, naive i.i.d. row-level bootstrap for comparison. This is
        # deliberately NOT a call into the module -- it is the alternative
        # the module's clustering exists to avoid.
        rng = random.Random(0)
        n = len(values)
        medians = []
        for _ in range(10_000):
            sample = [values[rng.randrange(n)] for _ in range(n)]
            medians.append(statistics.median(sample))
        medians.sort()
        row_lo = medians[int(0.025 * 10_000)]
        row_hi = medians[int(0.975 * 10_000) - 1]
        row_width = row_hi - row_lo

        self.assertGreater(
            cluster_width, row_width * 10,
            f"cluster CI width {cluster_width} should be far wider than "
            f"the naive row-level width {row_width}",
        )

    def test_excludes_zero_true_when_all_clearly_positive(self):
        values = [0.10 + 0.001 * i for i in range(30)]
        clusters = [i % 10 for i in range(30)]

        result = w3a.cluster_bootstrap_median_ci(values, clusters, seed=0)

        self.assertTrue(result["excludes_zero"])
        self.assertGreater(result["ci_lo"], 0.0)

    def test_excludes_zero_true_when_all_clearly_negative(self):
        values = [-0.10 - 0.001 * i for i in range(30)]
        clusters = [i % 10 for i in range(30)]

        result = w3a.cluster_bootstrap_median_ci(values, clusters, seed=0)

        self.assertTrue(result["excludes_zero"])
        self.assertLess(result["ci_hi"], 0.0)

    def test_excludes_zero_false_when_straddling(self):
        values, clusters = [], []
        for cid, v in enumerate([2.0, -2.0, 0.01, -0.01]):
            for _ in range(10):
                values.append(v)
                clusters.append(cid)

        result = w3a.cluster_bootstrap_median_ci(values, clusters, seed=0)

        self.assertFalse(result["excludes_zero"])
        self.assertLessEqual(result["ci_lo"], 0.0)
        self.assertGreaterEqual(result["ci_hi"], 0.0)


class CoveredSplitTests(unittest.TestCase):
    """Item 3: covered_split on a synthetic tape_frames table with one gap."""

    def _connect(self):
        conn = sqlite3.connect(":memory:")
        conn.execute("CREATE TABLE tape_frames (recv_ms INTEGER)")
        return conn

    def test_split_lands_at_70pct_of_covered_time_not_wallclock(self):
        conn = self._connect()
        # Session 1: [0, 100000], dense (1s spacing). Session 2: [120000,
        # 220000], same. Gap of 20000ms (> MIN_GAP_MS) between them.
        rows = [(t,) for t in range(0, 100_001, 1_000)]
        rows += [(t,) for t in range(120_000, 220_001, 1_000)]
        conn.executemany("INSERT INTO tape_frames VALUES (?)", rows)
        conn.commit()

        # covered = 100000 + 100000 = 200000; target = 0.70 * 200000 =
        # 140000; session 1 supplies 100000 of it, so the remaining 40000
        # lands 40000ms into session 2: 120000 + 40000 = 160000.
        split = w3a.covered_split(conn, since_ms=0)
        self.assertEqual(split, 160_000)

        # A wall-clock 70% split over the same [0, 220000] span would be
        # 154000 -- a different instant, confirming covered time (not
        # wall-clock time) drives the split.
        wallclock_70pct = 0.70 * 220_000
        self.assertNotEqual(split, wallclock_70pct)

    def test_span_starts_at_first_row_not_since_ms(self):
        """The dead time between an arbitrary --since cutoff and the first
        real frame must not be counted as covered (or as a gap)."""
        conn = self._connect()
        rows = [(t,) for t in range(0, 100_001, 1_000)]
        rows += [(t,) for t in range(120_000, 220_001, 1_000)]
        conn.executemany("INSERT INTO tape_frames VALUES (?)", rows)
        conn.commit()

        split_since_zero = w3a.covered_split(conn, since_ms=0)
        split_since_far_past = w3a.covered_split(conn, since_ms=-999_999)

        self.assertEqual(split_since_zero, split_since_far_past)


class MainExitCodeTests(unittest.TestCase):
    """Item 4: main()'s --min-n exit code, on a minimal synthetic journal.

    Builds one journal covering 20 migrated pairs, laid out as a single
    gap-free tape so covered_split's 70% split is exact arithmetic: 14
    pairs (7 fifteen-minute clusters between them) fall before the split,
    6 pairs (2 clusters) fall after -- i.e. real n/n_clusters of 14/7 and
    6/2. That is short of the real PREREG_MIN_N=30 / PREREG_MIN_CLUSTERS=10
    (so the unmodified module reports "not yet decidable"), but comfortably
    clears a patched-down threshold (so the same dataset reports "ready"
    once the module's own constants are lowered for the test). Patching the
    module's constants -- not scripts/w3a_eval.py itself -- keeps the
    dataset small without touching the file under test.
    """

    OFFSET = 1_000_000
    WINDOW_MS = 260_000
    STEP_MS = 5_000
    TRAIN_PAIRS = 14
    HELD_PAIRS = 6

    def _build_journal(self, path):
        conn = sqlite3.connect(path)
        conn.execute(
            "CREATE TABLE tape_frames "
            "(room_kind TEXT, recv_ms INTEGER, pair_address TEXT, content TEXT)"
        )
        n_prints = self.WINDOW_MS // self.STEP_MS + 1
        insert = []
        total_pairs = self.TRAIN_PAIRS + self.HELD_PAIRS
        for i in range(total_pairs):
            mig_ms = self.OFFSET + i * self.WINDOW_MS
            to_pair = f"pair{i}"
            from_pair = f"origin{i}"
            insert.append((
                "migrations", mig_ms, None,
                json.dumps({"content": {"to": to_pair, "from": from_pair}}),
            ))
            insert.append((
                "new_pairs", mig_ms, None,
                json.dumps({"content": {
                    "pair_address": to_pair, "protocol": "Pump AMM",
                    "supply": 1_000_000_000,
                }}),
            ))
            # Origin pair "launches" 500ms before migration: lead_ms=500 <
            # 1000, so cohort_of classifies every pair as "blind <1s".
            insert.append((
                "new_pairs", mig_ms - 500, None,
                json.dumps({"content": {
                    "pair_address": from_pair, "protocol": "Pump AMM",
                    "supply": 1_000_000_000,
                }}),
            ))
            # Constant price throughout: return is exactly 0.0 for every
            # row. This test is about the readiness gate (sample size and
            # cluster count), not about the verdict's PASS/FAIL outcome.
            for k in range(n_prints):
                t = mig_ms + k * self.STEP_MS
                content = [0, 0, 0, 0, 0, 0, 0, 0, 0, 30.0, 100_000_000.0]
                insert.append(("trade", t, to_pair, json.dumps({"content": content})))
        conn.executemany(
            "INSERT INTO tape_frames (room_kind, recv_ms, pair_address, content) "
            "VALUES (?, ?, ?, ?)",
            insert,
        )
        conn.commit()
        conn.close()

    def test_exit_1_while_prereg_conditions_unmet(self):
        fd, path = tempfile.mkstemp(suffix=".sqlite")
        os.close(fd)
        try:
            self._build_journal(path)
            # Real thresholds (PREREG_MIN_N=30, PREREG_MIN_CLUSTERS=10):
            # this dataset's 14/6 rows per period is short.
            with mock.patch.object(sys, "argv", ["w3a_eval.py", "--journal", path, "--min-n", "1"]):
                with contextlib.redirect_stdout(io.StringIO()):
                    rc = w3a.main()
            self.assertEqual(rc, 1)
        finally:
            os.unlink(path)

    def test_exit_0_once_prereg_conditions_are_met(self):
        fd, path = tempfile.mkstemp(suffix=".sqlite")
        os.close(fd)
        try:
            self._build_journal(path)
            # Same dataset; thresholds patched down to what it actually
            # provides (n>=2, clusters>=2 in both periods, both treatments).
            with mock.patch.object(sys, "argv", ["w3a_eval.py", "--journal", path, "--min-n", "1"]):
                with mock.patch.object(w3a, "PREREG_MIN_N", 2), \
                     mock.patch.object(w3a, "PREREG_MIN_CLUSTERS", 2):
                    with contextlib.redirect_stdout(io.StringIO()):
                        rc = w3a.main()
            self.assertEqual(rc, 0)
        finally:
            os.unlink(path)

    def test_exit_0_when_the_stopping_rule_fires(self):
        """A stopping-rule FAIL is a decided verdict, so the watcher must stop.
        The dataset is short on condition 2 under the real thresholds; only the
        24h limit is patched down, to less than the tape's covered time.
        """
        fd, path = tempfile.mkstemp(suffix=".sqlite")
        os.close(fd)
        try:
            self._build_journal(path)
            out = io.StringIO()
            with mock.patch.object(sys, "argv", ["w3a_eval.py", "--journal", path, "--min-n", "100",
                                                 "--min-clusters", "10"]):
                with mock.patch.object(w3a, "PREREG_MAX_COVERED_MS", 1):
                    with contextlib.redirect_stdout(out):
                        rc = w3a.main()
            self.assertEqual(rc, 0)
            self.assertIn("stopping rule", out.getvalue())
        finally:
            os.unlink(path)


if __name__ == "__main__":
    unittest.main()
