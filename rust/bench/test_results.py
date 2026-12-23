"""python3 -m unittest discover -s rust/bench"""

import hashlib
import io
import unittest
import zlib

import containers
import results
import run


class Order(unittest.TestCase):
    def test_blocks_mirror_and_rotate(self):
        names = ["a", "b", "c"]
        orders = ["".join(results.rotate(names, n)) for n in range(6)]
        self.assertEqual(orders, ["abc", "cba", "bca", "acb", "cab", "bac"])

    def test_every_variant_takes_every_place_equally_often(self):
        names = ["a", "b", "c", "d"]
        orders = [results.rotate(names, n) for n in range(8)]
        for name in names:
            places = sorted(order.index(name) for order in orders)
            self.assertEqual(places, [0, 0, 1, 1, 2, 2, 3, 3])

    def test_a_cell_sees_a_new_order_in_each_repeat(self):
        blocks = list(run.blocks(["x", "y"], ["a", "b", "c"], 4))
        self.assertEqual([(cell, repeat) for cell, repeat, _ in blocks[:4]],
                         [("x", 0), ("y", 0), ("x", 1), ("y", 1)])
        for cell in "xy":
            orders = [tuple(order) for c, _, order in blocks if c == cell]
            self.assertEqual(len(set(orders)), 4, orders)


class Verdict(unittest.TestCase):
    def test_a_clear_difference_is_a_ratio(self):
        verdict = results.compare([10, 11, 12, 11, 10], [5, 5, 6, 5, 5], 0.02)
        self.assertEqual(verdict[0], "×0.45")
        self.assertTrue(verdict[2])

    def test_mixed_runs_are_no_difference(self):
        base, other = [10, 11, 12, 13, 14], [10.5, 11.5, 12.5, 13.5, 14.5]
        self.assertEqual(results.compare(base, other, 0.0)[0], results.NO_DIFFERENCE)

    def test_five_runs_must_separate_completely(self):
        base = [10, 10, 10, 10, 13]
        self.assertTrue(results.compare(base, [14] * 5, 0.05)[2])
        self.assertFalse(results.compare(base, [12, 14, 14, 14, 14], 0.05)[2])

    def test_one_slow_run_hides_nothing_when_there_are_many(self):
        self.assertTrue(results.compare([10] * 19 + [30], [5] * 19 + [30], 0.05)[2])

    def test_rank_probabilities_match_the_published_table(self):
        # Two-sided 5% critical values of U: 2 for 5 against 5, 23 for 10 against 10.
        for n, critical in ((5, 2), (10, 23)):
            counts, orders = results.rank_counts(n, n), results.math.comb(2 * n, n)
            self.assertEqual(sum(counts), orders)
            self.assertLessEqual(2 * sum(counts[: critical + 1]) / orders, 0.05)
            self.assertGreater(2 * sum(counts[: critical + 2]) / orders, 0.05)
        self.assertAlmostEqual(results.rank_probability([1, 2, 3, 4, 5], [6, 7, 8, 9, 10]), 2 / 252)

    def test_a_difference_below_the_noise_floor_is_none(self):
        base, other = [100, 100, 100, 100, 101], [103, 103, 103, 103, 104]
        self.assertTrue(results.compare(base, other, 0.01)[2])
        self.assertEqual(results.compare(base, other, 0.05)[0], results.NO_DIFFERENCE)

    def test_identical_values_are_no_difference(self):
        self.assertEqual(results.compare([7] * 5, [7] * 5, 0.0)[0], results.NO_DIFFERENCE)

    def test_few_runs_or_no_control_are_not_judged(self):
        self.assertEqual(results.compare([1] * 4, [9] * 5, 0.0)[0], "too few runs")
        self.assertEqual(results.compare([1] * 5, [9] * 5, None)[0], "no control")
        self.assertEqual(results.compare([], [9] * 5, 0.0)[0], "no baseline")

    def test_the_share_of_lower_runs(self):
        self.assertEqual(results.share_lower([3, 4], [1, 2]), 1)
        self.assertEqual(results.share_lower([1, 2], [1, 2]), 0.5)
        self.assertEqual(results.share_lower([1, 2], [3, 4]), 0)

    def test_the_floor_is_the_larger_of_the_cell_and_the_typical_cell(self):
        spread = results.control_spread({
            "lucky": {"atli": [100], "atli-b": [100]},
            "usual": {"atli": [100], "atli-b": [97]},
            "noisy": {"atli": [100], "atli-b": [110]},
            "alone": {"atli": [100]},
        })
        self.assertEqual(results.noise_floor(spread, "lucky"), 0.03)
        self.assertEqual(results.noise_floor(spread, "noisy"), 0.10)
        self.assertEqual(results.noise_floor(spread, "alone"), 0.03)
        self.assertIsNone(results.noise_floor({}, "alone"))


class Table(unittest.TestCase):
    def rows(self, **values):
        return [
            {"cell": "c", "variant": name, "values": {"ms": value}, "invalid": None}
            for name, numbers in values.items()
            for value in numbers
        ]

    def test_reports_ratios_and_no_difference(self):
        rows = self.rows(atli=[10, 10, 10, 10, 11], atli_b=[], rust=[5, 5, 5, 5, 6])
        rows += [{**row, "variant": "atli-b"} for row in self.rows(x=[10, 10, 10, 11, 11])]
        lines, table = results.tabulate("s", [("ms", "Latency", "ms")], rows, ["atli", "atli-b", "rust"])
        text = "\n".join(lines)
        self.assertIn("5.00 (5.00–6.00)<br>×0.50", text)
        self.assertIn(f"10.0 (10.0–11.0)<br>{results.NO_DIFFERENCE}", text)
        self.assertIn("in 0 of 1 comparisons", text)
        self.assertEqual([row["variant"] for row in table], ["atli", "atli-b", "rust"])

    def test_a_discarded_run_discards_the_variant_and_says_why(self):
        rows = self.rows(atli=[10] * 5, rust=[5] * 5)
        rows[-1]["invalid"] = "stub busy"
        text = "\n".join(results.tabulate("s", [("ms", "L", "ms")], rows, ["atli", "rust"])[0])
        self.assertIn("discarded: stub busy", text)
        self.assertNotIn("×0.50", text)

    def test_a_cell_in_which_everything_failed_is_still_a_row(self):
        rows = self.rows(atli=[10] * 5, rust=[5] * 5)
        rows += [{"cell": "dead", "variant": name, "values": {}, "invalid": "all failed"} for name in ("atli", "rust")]
        text = "\n".join(results.tabulate("s", [("ms", "L", "ms")], rows, ["atli", "rust"])[0])
        self.assertEqual(text.count("discarded: all failed"), 2)



class Saturation(unittest.TestCase):
    def record(self, **changes):
        phase = {"wall_s": 10.0, "ok": 100, "requests": 100, "errors": {}}
        record = {
            "measured": phase,
            "browser": {"cpu_s": 2.0, "replaced": False},
            "generator": {"cpu_s": 3.0},
            "problems": "",
        }
        for path, value in changes.items():
            part, _, key = path.partition("__")
            if key:
                record[part][key] = value
            else:
                record[part] = value
        return record

    def test_a_quiet_run_is_valid(self):
        self.assertIsNone(run.overhead_defect(self.record(), 16, 4))

    def test_the_stub_saturates_one_cpu(self):
        self.assertIn("stub", run.overhead_defect(self.record(browser__cpu_s=7.5), 16, 4))

    def test_the_generator_saturates_a_cpu_for_each_client(self):
        self.assertIsNone(run.overhead_defect(self.record(generator__cpu_s=20.0), 16, 4))
        self.assertIn("generator", run.overhead_defect(self.record(generator__cpu_s=29.0), 16, 4))
        self.assertIn("generator", run.overhead_defect(self.record(generator__cpu_s=7.5), 1, 4))

    def test_errors_and_surprises_discard_a_run(self):
        for change in (
            {"measured__errors": {"http_500": 1}},
            {"measured__ok": 0},
            {"browser__replaced": True},
            {"problems": "unknown method X.y"},
        ):
            self.assertIsNotNone(run.overhead_defect(self.record(**change), 16, 4), change)


class Pieces(unittest.TestCase):
    def test_cpu_sets_do_not_overlap(self):
        for count in (4, 5, 6, 8, 10, 32):
            plan = run.cpu_plan(count)
            sets = [run.expand(cpus) for cpus in plan.values()]
            self.assertEqual(sum(map(len, sets)), len(set().union(*sets)))
            self.assertLess(max(set().union(*sets)), count)
        with self.assertRaises(SystemExit):
            run.cpu_plan(3)

    def test_layers_are_known_by_their_contents(self):
        content = b"layer" * 1000
        for stored in (content, zlib.compress(content, wbits=31)):
            target = io.BytesIO()
            self.assertEqual(containers.unpack_layer(io.BytesIO(stored), target), hashlib.sha256(content).hexdigest())
            self.assertEqual(target.getvalue(), content)

    def test_a_container_that_is_too_small_says_why(self):
        good = {"requests": 5, "succeeded": 5, "warmupFailures": 0, "oomKills": 0}
        self.assertIsNone(run.fit_problem(good))
        self.assertIn("killed", run.fit_problem({**good, "oomKills": 2}))
        self.assertEqual(run.fit_problem({**good, "succeeded": 3, "warmupFailures": 1}), "3 failed")
        self.assertEqual(run.fit_problem({**good, "failure": "not healthy"}), "not healthy")
        self.assertIsNotNone(run.fit_problem({**good, "requests": 0, "succeeded": 0}))

    def test_pinning_goes_between_init_and_the_server(self):
        self.assertEqual(
            run.pinned(["/usr/bin/tini", "--", "./server", "--x"], "0-1"),
            ("/usr/bin/tini", ["--", "taskset", "-c", "0-1", "./server", "--x"]),
        )
        with self.assertRaises(SystemExit):
            run.pinned(["./server"], "0-1")

    def test_image_urls_are_measured_as_the_browser_repeats_them(self):
        html = '<img src="data:image/png;base64,AAAA"><img src=\'data:image/png;base64,BB==\'>'
        self.assertEqual(run.image_urls(html), [26, 26])

    def test_cells_match_in_full_before_in_part(self):
        names = ["pdf8M-c1", "pdf8M-c16", "pdf1M-c16"]
        self.assertEqual(run.choose(names, "pdf8M-c1"), ["pdf8M-c1"])
        self.assertEqual(run.choose(names, "c16,pdf8M-c1"), names)
        self.assertEqual(run.choose(names, None), names)

    def test_docker_times(self):
        self.assertAlmostEqual(run.unix_time("2026-12-22T10:00:00.123456789Z"),
                               run.unix_time("2026-12-22T06:00:00.123456-04:00"), places=5)

    def test_trace_compares_what_each_page_was_sent(self):
        def line(kind, body):
            return f"    1.000 {kind} {len(body):>8} {body}\n"
        log = (
            line("->", '{"id":1,"method":"Target.createBrowserContext","params":{}}')
            + line("->", '{"id":2,"method":"IO.read","sessionId":"A","params":{}}')
            + line("->", '{"id":3,"method":"IO.read","sessionId":"A","params":{}}')
            + line("<-", '{"id":2,"result":{},"sessionId":"A"}')
            + line("->", '{"id":4,"method":"IO.close","sessionId":"A","params":{}}')
        )
        trace = run.read_trace(log)
        self.assertEqual(trace["pages"], [["IO.read", "IO.close"]])
        self.assertEqual(trace["browser"], ["Target.createBrowserContext"])


if __name__ == "__main__":
    unittest.main()
