"""python3 -m unittest discover -s rust/bench"""

import contextlib
import csv
import io
import json
import math
import pathlib
import random
import subprocess
import tempfile
import tomllib
import unittest

import compare
import containers
import summary
import verdicts
from verdicts import BETTER, SAME, UNKNOWN, WORSE

DATA = tomllib.loads((containers.BENCH / "budget.toml").read_text())
# As for a base that has every loss that was accepted.
BUDGET = verdicts.Budget.read(DATA, lambda commit: True)


def runs(metric, cell, base, candidate):
    """The numbers of one cell as compare.collect gives them."""
    return {metric: {cell: {"base": dict(enumerate(base)), "candidate": dict(enumerate(candidate))}}}


def row(metric, base, candidate, budget=BUDGET, cell="short@1"):
    return verdicts.rows(runs(metric, cell, base, candidate), budget)[0]


def raw(ok=50, wall=5.0, **changes):
    """What `overhead-load pod` prints, and when the container started."""
    phase = {"ok": ok, "errors": {}, "first_error": None, "wall_s": wall, "per_second": ok / wall, "latency_ms": {"p50": 90.0, "p95": 120.0}}
    data = {
        "started_unix_s": 100.0, "ready_unix_s": 100.2, "first_unix_s": 100.3, "first": phase | {"ok": 1}, "warmup": None, "measured": phase,
        "container": {"cpu_us": 5_000_000, "throttled_us": 0, "memory_peak": 100_000_000, "oom_kills": 0},
        "server": {"cpu_ns": 50_000_000, "peak_rss": 15_000_000}, "generator_cpu_s": 0.1, "machine_cpu_s": 5.2,
    }
    return data | changes


class Interval(unittest.TestCase):
    def test_critical_values_match_the_published_table(self):
        # Two-sided 1% critical values of the signed-rank statistic: 0 for 8 pairs, 3 for 10, 37 for 20.
        for n, critical in ((8, 0), (10, 3), (20, 37)):
            counts = verdicts.signed_rank_counts(n)
            self.assertEqual(sum(counts), 2**n)
            self.assertLessEqual(sum(counts[: critical + 1]) / 2**n, 0.005)
            self.assertGreater(sum(counts[: critical + 2]) / 2**n, 0.005)

    def test_nine_pairs_are_the_fewest_for_a_verdict(self):
        self.assertEqual(verdicts.interval([0.1] * 8)[1:], (-math.inf, math.inf))
        self.assertEqual(verdicts.interval([0.1] * 9), (0.1, 0.1, 0.1))

    def test_one_wild_pair_moves_the_estimate_little(self):
        self.assertAlmostEqual(verdicts.interval([0.01] * 9 + [3.0])[0], 0.01)

    def test_it_covers_the_truth_as_often_as_it_says(self):
        source, missed, tries = random.Random(7), 0, 4000
        for _ in range(tries):
            _, low, high = verdicts.interval([0.05 + source.gauss(0, 0.03) for _ in range(10)])
            missed += not low <= 0.05 <= high
        self.assertLess(missed / tries, 0.008)
        self.assertGreater(missed / tries, 0.001)


class Verdict(unittest.TestCase):
    BASE = [100, 104, 98, 101, 97, 103, 99, 102, 100, 105]

    def test_lower_is_worse_for_what_should_be_high(self):
        lower = [value * 0.9 for value in self.BASE]
        self.assertEqual(row("pdfs_s", self.BASE, lower).verdict, WORSE)
        self.assertEqual(row("cpu_ms", self.BASE, lower).verdict, BETTER)

    def test_drift_that_hits_both_of_a_pair_cancels(self):
        drifting = [value * (1 + index) for index, value in enumerate(self.BASE)]
        judged = row("cpu_ms", drifting, [value * 1.05 for value in drifting])
        self.assertEqual(judged.verdict, WORSE)
        self.assertAlmostEqual(judged.change, 0.05)

    def test_noise_is_no_difference(self):
        self.assertEqual(row("cpu_ms", self.BASE, self.BASE[::-1]).verdict, SAME)

    def test_few_blocks_give_no_verdict(self):
        judged = row("cpu_ms", [100] * 3, [200] * 3)
        self.assertEqual((judged.verdict, judged.over), (UNKNOWN, False))

    def test_counts_need_no_repeats(self):
        self.assertEqual(row("instructions", [1000], [1004]).verdict, SAME)
        self.assertEqual(row("instructions", [1000], [1010]).verdict, WORSE)
        self.assertEqual(row("binary_mb", [9.0], [8.9]).verdict, BETTER)

    def test_only_pairs_count(self):
        values = {"cpu_ms": {"short@1": {"base": dict.fromkeys(range(12), 100.0), "candidate": dict.fromkeys(range(2, 14), 100.0)}}}
        self.assertEqual(verdicts.rows(values, BUDGET)[0].pairs, 10)

    def test_scenarios_count_alike_together(self):
        # 10% worse and 10% better in different scenarios is no change overall, however different their size.
        values = runs("cpu_ms", "short@1", [10] * 10, [11] * 10)
        values["cpu_ms"] |= runs("cpu_ms", "long@1", [1100] * 10, [1000] * 10)["cpu_ms"]
        whole, *alone = verdicts.rows(values, BUDGET)
        self.assertAlmostEqual(whole.change, 0)
        self.assertEqual([one.verdict for one in alone], [WORSE, BETTER])

    def test_a_scenario_that_one_side_failed_is_left_out(self):
        values = {"cpu_ms": {"short@1": {"base": {0: 1.0}}}}
        self.assertEqual(verdicts.rows(values, BUDGET), [])


class Budget(unittest.TestCase):
    def test_every_metric_has_an_allowance_in_its_group(self):
        for group, decides in (("allowed", True), ("explains", False)):
            self.assertEqual(set(DATA[group]), {name for name, about in verdicts.METRICS.items() if about.decides == decides})
        self.assertLessEqual(set(DATA["stop"]), set(verdicts.METRICS))
        for stop in DATA["stop"].values():
            self.assertLessEqual(set(stop) if isinstance(stop, dict) else set(), set(compare.SCENARIOS))
        for one in DATA["accepted"]:
            self.assertIn(one["metric"], DATA["allowed"] | DATA["explains"])
            self.assertIn(one["scenario"], compare.SCENARIOS)
            self.assertTrue(one["reason"])

    def test_the_whole_interval_must_be_beyond_it(self):
        budget = verdicts.Budget({"cpu_ms": 0.02, "pdfs_s": 0.02})
        self.assertFalse(row("cpu_ms", [100] * 10, [101.9] * 10, budget).fails)
        self.assertTrue(row("cpu_ms", [100] * 10, [102.1] * 10, budget).fails)
        # Worse for certain, but perhaps by less than is allowed.
        spread = row("cpu_ms", [100] * 10, [101, 105, 101, 105, 101, 105, 101, 105, 101, 105], budget)
        self.assertEqual((spread.verdict, spread.over), (WORSE, False))
        self.assertTrue(row("pdfs_s", [100] * 10, [97] * 10, budget).fails)
        self.assertFalse(row("pdfs_s", [100] * 10, [120] * 10, budget).fails)

    def test_what_only_explains_warns_until_its_stop(self):
        budget = verdicts.Budget({"instructions": 0.02}, {"instructions": {"short": 3.0}})
        for before, now, over, fails in ((1.0, 1.0, False, False), (1.0, 2.9, True, False), (2.9, 3.1, True, True), (3.2, 3.1, False, True)):
            judged = row("instructions", [before], [now], budget, "short")
            self.assertEqual((judged.over, judged.fails), (over, fails), (before, now))
        self.assertFalse(row("instructions", [30.0], [40.0], budget, "long").fails)

    def test_a_stop_is_for_one_scenario_and_not_for_a_mean(self):
        values = {"instructions": {cell: {"base": {0: 1.0}, "candidate": {0: now}} for cell, now in (("short", 3.5), ("long", 1.0))}}
        whole, short, long = verdicts.rows(values, verdicts.Budget({"instructions": 0.02}, {"instructions": {"short": 3.0, "long": 90.0}}))
        self.assertEqual([one.stopped for one in (whole, short, long)], [False, True, False])

    def test_an_accepted_loss_is_forgiven_once_and_no_more_than_that(self):
        data = {"allowed": {"cpu_ms": 0.02}, "explains": {}, "stop": {}, "accepted": [
            {"metric": "cpu_ms", "scenario": "scripted", "allowed": 0.10, "since": "abc", "reason": "It waits."},
        ]}
        before = verdicts.Budget.read(data, lambda commit: False)
        after = verdicts.Budget.read(data, lambda commit: commit == "abc")
        loss = ("cpu_ms", [100] * 10, [108] * 10)
        self.assertFalse(row(*loss, before, "scripted@1").fails)
        self.assertEqual(row(*loss, before, "scripted@1").accepted, "It waits.")
        self.assertTrue(row("cpu_ms", [100] * 10, [111] * 10, before, "scripted@1").fails)
        self.assertTrue(row(*loss, after, "scripted@1").fails)
        self.assertTrue(row(*loss, before, "short@1").fails)
        # Its share of all scenarios together, and not one for each of the others.
        values = runs("cpu_ms", "scripted@1", [100] * 10, [108] * 10)
        values["cpu_ms"] |= runs("cpu_ms", "short@1", [100] * 10, [100] * 10)["cpu_ms"]
        whole = verdicts.rows(values, before)[0]
        self.assertAlmostEqual(whole.allowed, math.sqrt(1.10 * 1.02) - 1)
        self.assertFalse(whole.fails)
        self.assertTrue(verdicts.rows(values, after)[0].fails)


class Summary(unittest.TestCase):
    def setUp(self):
        values = runs("cpu_ms", "short@1", [100] * 10, [120] * 10)
        values |= runs("pdfs_s", "short@1", [10] * 10, [12] * 10)
        values |= runs("p50_ms", "short@1", [10, 11] * 5, [11, 10] * 5)
        values |= runs("server_mb", "short@1", [10] * 10, [12] * 10)
        values |= runs("server_cpu_ms", "short@1", [10] * 10, [8] * 10)
        self.rows = verdicts.rows(values, BUDGET)
        # Everything that users notice is fine.
        self.fine = [one for one in self.rows if one.metric != "cpu_ms"]

    def test_text_has_what_users_notice_first_and_leads_with_what_got_worse(self):
        lines = summary.text("a against b", self.rows, {}, {}, []).splitlines()
        self.assertEqual(lines[0], "FAIL: for users 1 over budget, 1 worse, 1 better, 1 not distinguished; 1 warning from inside the server")
        order = [next(index for index, line in enumerate(lines) if text in line) for text in (
            "What users notice", "CPU per PDF", "PDFs per second", "Latency, median", "What explains it", "Server memory", "Server CPU",
        )]
        self.assertEqual(order, sorted(order))
        self.assertRegex(lines[order[1]], r"OVER BUDGET +CPU per PDF +100\.0 +120\.0 ms +\+20\.0% .*allowed 2%")
        # What could still hide in an undecided number is what its reader wants to know.
        self.assertRegex(lines[order[3]], r"not distinguished +Latency, median .*at most 10\.0% worse")
        self.assertRegex(lines[order[5]], r"OVER, WARNS +Server memory, peak .*allowed 5%")

    def test_a_loss_inside_the_server_warns_and_does_not_fail(self):
        text = summary.text("", self.fine, {}, {}, [])
        self.assertTrue(text.startswith("OK: for users 0 worse, 1 better, 1 not distinguished; 1 warning"), text)

    def test_a_number_beyond_its_stop_fails_and_says_so(self):
        beyond = verdicts.rows(runs("server_mb", "short@1", [80] * 10, [80] * 10), BUDGET)
        text = summary.text("", [*self.fine, *beyond], {}, {}, [])
        self.assertTrue(text.startswith("FAIL: 1 beyond the stop; "), text)
        self.assertRegex(text, r"BEYOND STOP +Server memory, peak .*no version may pass 75\.00")

    def test_a_single_scenario_over_budget_leads_too(self):
        values = runs("cpu_ms", "short@1", [100] * 10, [120] * 10)
        values["cpu_ms"] |= runs("cpu_ms", "long@1", [120] * 10, [100] * 10)["cpu_ms"]
        text = summary.text("", verdicts.rows(values, BUDGET), {}, {}, [])
        self.assertTrue(text.startswith("FAIL: for users 1 over budget"))
        self.assertRegex(text, r"OVER BUDGET +CPU per PDF, short@1")
        self.assertRegex(text, r"In one scenario only.*\n  better +CPU per PDF, long@1")

    def test_an_accepted_loss_is_shown_with_its_reason(self):
        budget = verdicts.Budget({"cpu_ms": 0.02}, {}, ({"metric": "cpu_ms", "scenario": "scripted", "allowed": 0.10, "since": "abc", "reason": "It waits."},))
        text = summary.text("", verdicts.rows(runs("cpu_ms", "scripted@1", [100] * 10, [108] * 10), budget), {}, {}, [])
        self.assertTrue(text.startswith("OK: for users 1 worse"))
        self.assertRegex(text, r"WORSE +CPU per PDF .*accepted: It waits\.")

    def test_failures_come_first_and_fail(self):
        text = summary.text("", self.fine, {"candidate": 3}, {"candidate": "load short@1: http_500"}, [])
        self.assertTrue(text.startswith("FAIL: 3 runs FAILED"))
        self.assertIn("http_500", text)
        self.assertTrue(summary.text("", self.fine, {"base": 1}, {"base": "gone"}, []).startswith("OK: 1 runs FAILED; "))

    def test_too_much_noise_is_not_called_ok(self):
        noisy = verdicts.rows(runs("cpu_ms", "short@1", [100, 150] * 5, [150, 100] * 5), BUDGET)
        text = summary.text("", noisy, {}, {}, [])
        self.assertTrue(text.startswith("UNCLEAR: "))
        self.assertIn("could be 50% worse", text)
        self.assertTrue(summary.text("", [], {}, {}, []).startswith("UNCLEAR: nothing that users notice"))

    def test_markdown_has_a_table_for_each_group(self):
        text = summary.markdown("a against b", self.rows, {}, {}, ["Noisy."])
        self.assertTrue(text.startswith("## FAIL: for users 1 over budget"))
        users, causes = text.split("### What users notice")[1].split("### What explains it")
        self.assertIn("| **OVER BUDGET** | CPU per PDF | 100.0 | 120.0 ms | +20.0% |", users)
        self.assertIn("| **OVER, WARNS** | Server memory, peak |", causes)
        self.assertIn("> Noisy.", text)
        tables = [line.count("|") for line in text.splitlines() if line.startswith("|")]
        self.assertEqual(set(tables), {7})

    def test_numbers_keep_four_digits(self):
        self.assertEqual([summary.digits(value) for value in (0, 0.012345, 1.23456, 123.456, 12345.6)], ["0", "0.01235", "1.235", "123.5", "12,346"])


class Results(unittest.TestCase):
    def test_the_numbers_of_one_life(self):
        found = compare.numbers("load", raw())
        self.assertEqual({name: round(value, 6) for name, value in found.items()}, {
            "cpu_ms": 100, "pdfs_s": 10, "p50_ms": 90, "p95_ms": 120, "container_mb": 100, "server_mb": 15, "server_cpu_ms": 1,
            "ready_ms": 200, "first_ms": 300,
        })
        self.assertNotIn("p95_ms", compare.numbers("load", raw(ok=10)))

    def test_every_metric_is_measured(self):
        found = compare.numbers("load", raw()) | compare.numbers("size", {"binary": 1, "image": 1, "image_gzip": 1})
        found |= compare.numbers("counts", {"instructions": 1, "allocated_bytes": 1, "allocations": 1})
        self.assertEqual(set(found), set(verdicts.METRICS))

    def test_a_failed_request_fails_the_run(self):
        self.assertIsNone(compare.failure("load", raw()))
        broken = raw()["measured"] | {"errors": {"http_503": 2}, "first_error": "http_503: busy"}
        self.assertEqual(compare.failure("load", raw(measured=broken)), "2 requests failed: http_503: busy")
        killed = raw()["container"] | {"oom_kills": 1}
        self.assertIn("killed for memory", compare.failure("load", raw(container=killed)))
        self.assertEqual(compare.failure("counts", {"failed": "docker run\nboom\n"}), "boom")

    def test_failed_runs_are_counted_and_left_out(self):
        with tempfile.TemporaryDirectory() as directory:
            directory = pathlib.Path(directory)
            for block in range(3):
                (directory / f"load__short@1__base__{block}.json").write_text(json.dumps(raw()))
                (directory / f"load__short@1__candidate__{block}.json").write_text(json.dumps(raw() if block else {"failed": "gone"}))
            values, failures, reasons = compare.collect(directory)
        self.assertEqual(values["cpu_ms"]["short@1"], {"base": {0: 100, 1: 100, 2: 100}, "candidate": {1: 100, 2: 100}})
        self.assertEqual((failures, reasons), ({"candidate": 1}, {"candidate": "load short@1: gone"}))

    def test_something_else_on_the_machine_is_noticed(self):
        with tempfile.TemporaryDirectory() as directory:
            directory = pathlib.Path(directory)
            (directory / "load__short@1__base__0.json").write_text(json.dumps(raw()))
            self.assertEqual(compare.disturbances(directory, [{"slowdown": [1.0, 1.1]}]), [])
            (directory / "load__short@1__base__0.json").write_text(json.dumps(raw(machine_cpu_s=15.1)))
            self.assertEqual(compare.disturbances(directory, [{"slowdown": [1.0, 1.9]}]), [
                "Mostly idle cores were 1.9 times slower than busy ones.", "Something else used 2.0 CPUs while this was measured.",
            ])


class History(unittest.TestCase):
    def test_one_line_per_number_and_none_for_what_depends_on_the_machine(self):
        head = compare.git("rev-parse", "HEAD")
        with tempfile.TemporaryDirectory() as directory:
            directory = pathlib.Path(directory)
            session = {"revisions": {"base": head, "candidate": None}, "architecture": "arm64", "tools": "t"}
            (directory / "session-1.json").write_text(json.dumps(session))
            for side in verdicts.SIDES:
                (directory / f"size__image__{side}__0.json").write_text(json.dumps({"binary": 9_000_000, "image": 7e8, "image_gzip": 2e8}))
                (directory / f"load__short@1__{side}__0.json").write_text(json.dumps(raw()))
            history = directory / "history.csv"
            with contextlib.redirect_stderr(io.StringIO()) as said:
                compare.record(directory, history)
                compare.record(directory, history)
            lines = list(csv.DictReader(io.StringIO(history.read_text())))
        self.assertIn("candidate is no commit", said.getvalue())
        self.assertEqual([(line["metric"], line["value"]) for line in lines], [("binary_mb", "9"), ("image_mb", "700"), ("image_gzip_mb", "200")])
        self.assertEqual({line["revision"] for line in lines}, {head[:12]})


class Base(unittest.TestCase):
    """The version to compare with, in repositories made for it."""

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.path = pathlib.Path(directory.name)
        self.git("init", "--quiet", "--initial-branch=main")
        self.commit("README")
        self.git("switch", "--quiet", "--create", "work")

    def git(self, *arguments):
        identity = ["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"]
        subprocess.run(["git", "-C", self.path, *identity, *arguments], check=True, capture_output=True)

    def commit(self, name, tag=None):
        path = self.path / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f"{name} {tag}")
        self.git("add", ".")
        self.git("commit", "--quiet", "--message", name)
        if tag:
            self.git("tag", tag)

    def base(self, candidate="worktree"):
        return compare.default_base(candidate, self.path)

    def test_the_newest_round_by_number(self):
        for number in (1, 2, 10):
            self.commit("rust/crates/a.rs", f"rust-round-{number}")
        self.commit("rust/crates/b.rs")
        self.assertEqual(self.base(), "rust-round-10")

    def test_a_round_itself_is_compared_with_the_one_before(self):
        self.commit("rust/crates/a.rs", "rust-round-1")
        self.assertEqual(self.base(), "rust-round-1")  # There is none before the first.
        self.commit("rust/crates/b.rs", "rust-round-2")
        self.assertEqual(self.base(), "rust-round-1")
        self.assertEqual(self.base("rust-round-2"), "rust-round-1")
        (self.path / "rust/crates/b.rs").write_text("changed")
        self.assertEqual(self.base(), "rust-round-2")

    def test_a_round_on_another_branch_does_not_count(self):
        self.commit("rust/crates/a.rs", "rust-round-1")
        self.git("switch", "--quiet", "--create", "other")
        self.commit("rust/crates/b.rs", "rust-round-2")
        self.git("switch", "--quiet", "work")
        self.commit("rust/crates/c.rs")
        self.assertEqual(self.base(), "rust-round-1")

    def test_a_base_has_what_was_committed_before_it(self):
        self.commit("rust/crates/a.rs", "rust-round-1")
        self.commit("rust/crates/b.rs", "rust-round-2")
        self.assertTrue(compare.contains("rust-round-2", "rust-round-1", self.path))
        self.assertTrue(compare.contains("rust-round-1", "rust-round-1", self.path))
        self.assertFalse(compare.contains("rust-round-1", "rust-round-2", self.path))
        self.assertFalse(compare.contains(None, "rust-round-1", self.path))
        self.assertTrue(compare.contains("rust-round-1", "0123456789ab", self.path))  # rebased away

    def test_without_rounds_it_is_where_main_was_left(self):
        with self.assertRaisesRegex(SystemExit, "main has no Rust server"):
            self.base()
        self.git("switch", "--quiet", "main")
        self.commit("rust/Dockerfile")
        fork = compare.git("rev-parse", "HEAD", repository=self.path)
        self.git("switch", "--quiet", "--create", "later")
        self.commit("rust/crates/a.rs")
        self.assertEqual(self.base(), fork)
        with self.assertRaisesRegex(SystemExit, "not a Git revision"):
            self.base("some:image")


class Choice(unittest.TestCase):
    def test_sets_name_known_cells(self):
        self.assertLessEqual(set(compare.SETS["quick"]), set(compare.SETS["full"]))
        self.assertEqual(len(compare.SETS["full"]), 12)


if __name__ == "__main__":
    unittest.main()
