#!/usr/bin/env python3
r"""Tests of the arithmetic in rc_quality.py: nothing here captures, encodes or runs ffmpeg.

  python tools\quality\test_rc_quality.py
"""

import argparse
import math
import sys
import tempfile
import unittest
from pathlib import Path

sys.dont_write_bytecode = True  # no __pycache__ next to the tools
sys.path.insert(0, str(Path(__file__).resolve().parent))
import rc_quality as q  # noqa: E402  (the path is set up above)


def row(q_inter, mbps, mean, p1=None, spacing=q.BASE_SPACING, fps=180.0):
    intra, inter, b = q.triple(q_inter, spacing)
    return {
        "spacing": q.spacing_name(spacing), "q_intra": intra, "q_inter": inter, "q_b": b,
        "frames": 3600, "mbps": mbps, "gb_per_hour": mbps * 0.45, "vmaf_mean": mean,
        "vmaf_p1": mean - 5.0 if p1 is None else p1, "vmaf_min": mean - 8.0, "psnr_y": 40.0,
        "encode_fps": fps, "piped_fps": 150.0,
    }


def straight_curve(points_per_doubling=6.0, top=99.0, top_mbps=64.0):
    """A curve that loses the same VMAF with every halving of the bitrate: q 40, 48, .. 168,
    each step 0.8 times the bitrate of the one before."""
    curve = []
    for step, q_inter in enumerate(range(40, 169, 8)):
        mbps = top_mbps * 0.8 ** step
        curve.append(row(q_inter, mbps, top - points_per_doubling * math.log2(top_mbps / mbps)))
    return curve


def levels(curve):
    return {name: (chosen, notes) for name, chosen, notes in q.choose_levels(curve)}


class Parsing(unittest.TestCase):
    def test_q_indexes(self):
        self.assertEqual(q.parse_q("8"), (8, 8, 8))
        self.assertEqual(q.parse_q("4,8,12"), (4, 8, 12))
        for bad in ("0", "256", "8,8", "1,2,3,4"):
            with self.assertRaises(argparse.ArgumentTypeError, msg=bad):
                q.parse_q(bad)

    def test_grid(self):
        self.assertEqual(q.parse_range("40:56:8"), [40, 48, 56])
        self.assertEqual(q.parse_range("64,96"), [64, 96])
        self.assertEqual(q.parse_spacing("16,32"), (16, 32))
        self.assertEqual(q.triple(96, (16, 16)), (80, 96, 112))
        self.assertEqual(q.triple(8, (16, 16)), (1, 8, 24))
        self.assertEqual(q.triple(250, (0, 16)), (250, 250, 255))

    def test_event_fields(self):
        line = "STATS t=12.003 qpc=99 cpu_ms=120 slots=600 repeated=3 replay=Running overloaded=0"
        got = q.fields(line)
        self.assertEqual((got["t"], got["slots"], got["repeated"], got["replay"]),
                         ("12.003", "600", "3", "Running"))

    def test_bitrate(self):
        # 60 frames of 1 MB each are one second: 8 Mbit/s per megabyte.
        self.assertAlmostEqual(q.mbps(60 * 1_000_000, 60 * 60), 8.0)

    def test_the_default_grid_is_valid(self):
        for q_inter in q.parse_range(q.CURVE_Q_INTER) + q.SPACING_ANCHORS:
            for spacing in [q.BASE_SPACING] + q.ALT_SPACINGS:
                intra, inter, b = q.triple(q_inter, spacing)
                self.assertTrue(1 <= intra <= inter <= b <= 255)
        self.assertEqual(len({q.spacing_name(s) for s in [q.BASE_SPACING] + q.ALT_SPACINGS}),
                         1 + len(q.ALT_SPACINGS))
        for anchor in q.SPACING_ANCHORS:
            self.assertIn(anchor, q.parse_range(q.CURVE_Q_INTER))


def stats(t, slots, repeated, **more):
    counters = {"overloaded": 0, "skipped_late": 0, "video_gaps": 0, "rebuilds": 0, "lost_packets": 0,
                "input_full": 0, "delayed": 0, "max_late_us": 1415, **more}
    tail = " ".join(f"{name}={value}" for name, value in counters.items())
    return f"STATS t={t:.3f} qpc=1 cpu_ms=5 replay=Running slots={slots} repeated={repeated} {tail}"


def events(samples, recording=True):
    lines = ["START t=0.000 qpc=1 pid=1", "Q t=0.000 qpc=1 intra,inter,b=(8, 8, 8)", "CMD t=0.001 qpc=1 wait 5",
             "CMD t=5.003 qpc=1 rec", "CMD t=5.003 qpc=1 wait 25"]
    lines += samples
    lines += ["CMD t=30.003 qpc=1 rec"]
    if recording:
        lines.append(r"EVENT t=30.228 qpc=1 recording duration_ms=25016 path=D:\out\ref\recordings\A game 03-51.mp4")
    return lines + ["CMD t=32.003 qpc=1 quit", stats(32.0, 1904, 0), "END t=32.081 qpc=1 "]


class CaptureEvents(unittest.TestCase):
    def test_a_clean_capture(self):
        path, problems, repeated, last = q.read_events(
            events([stats(5.001, 224, 0), stats(10.0, 524, 0), stats(30.0, 1724, 12)]))
        self.assertEqual(path, Path(r"D:\out\ref\recordings\A game 03-51.mp4"))
        self.assertEqual(problems, [])
        # The sample just before the first `rec` does not count: 12 repeats in 1200 slots.
        self.assertAlmostEqual(repeated, 0.01)
        self.assertEqual(last["max_late_us"], "1415")

    def test_a_still_picture_is_a_problem(self):
        _, problems, repeated, _ = q.read_events(events([stats(10.0, 524, 500), stats(30.0, 1724, 1690)]))
        self.assertGreater(repeated, 0.9)
        self.assertTrue(any("stood still" in problem for problem in problems), problems)

    def test_dropped_frames_and_errors_are_problems(self):
        lines = events([stats(10.0, 524, 0), stats(30.0, 1724, 0)])
        lines[-2] = stats(32.0, 1904, 0, overloaded=3, video_gaps=1)
        lines.insert(8, "EVENT t=12.000 qpc=1 error severity=Warning the disk is too slow")
        _, problems, _, _ = q.read_events(lines)
        self.assertIn("overloaded=3", problems)
        self.assertIn("video_gaps=1", problems)
        self.assertTrue(any("disk is too slow" in problem for problem in problems))

    def test_no_recording(self):
        path, _, repeated, _ = q.read_events(events([], recording=False))
        self.assertIsNone(path)
        self.assertIsNone(repeated)

    def test_freezes(self):
        log = ("[freezedetect @ 1] lavfi.freezedetect.freeze_start: 2.5\n"
               "[freezedetect @ 1] lavfi.freezedetect.freeze_duration: 1.5\n"
               "[freezedetect @ 1] lavfi.freezedetect.freeze_end: 4\n"
               "[freezedetect @ 1] lavfi.freezedetect.freeze_start: 50\n")
        self.assertAlmostEqual(q.parse_freezes(log, 60.0), 11.5)
        self.assertEqual(q.parse_freezes("frame= 3600 fps=900", 60.0), 0.0)


class Tables(unittest.TestCase):
    def test_rows_survive_the_csv(self):
        rows = straight_curve() + [row(96, 10.0, 95.0, spacing=(0, 0), fps=None)]
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "results.csv"
            q.save_rows(path, rows)
            back = q.load_rows(path)
        self.assertEqual(len(back), len(rows))
        self.assertEqual(back[0]["spacing"], "16/16")
        self.assertEqual(back[-1]["spacing"], "0/0")
        self.assertIsNone(back[-1]["encode_fps"])
        self.assertAlmostEqual(back[0]["mbps"], 64.0, places=3)
        self.assertIsInstance(back[0]["q_inter"], int)

    def test_rate_at_interpolates_on_the_log_of_the_bitrate(self):
        curve = [row(40, 16.0, 98.0), row(48, 8.0, 92.0), row(56, 4.0, 86.0)]
        self.assertAlmostEqual(q.rate_at(curve, "vmaf_mean", 92.0), 8.0)
        self.assertAlmostEqual(q.rate_at(curve, "vmaf_mean", 95.0), math.sqrt(16.0 * 8.0))
        self.assertIsNone(q.rate_at(curve, "vmaf_mean", 99.0))
        self.assertIsNone(q.rate_at(curve, "vmaf_mean", 80.0))


class Spacings(unittest.TestCase):
    def setUp(self):
        self.base = straight_curve()

    def shifted(self, spacing, factors):
        """The base curve's anchors under another spacing: the same quality at `factor` times
        the bitrate."""
        rows = []
        for anchor, factor in zip(q.SPACING_ANCHORS, factors):
            twin = next(r for r in self.base if r["q_inter"] == anchor)
            rows.append(row(anchor, twin["mbps"] * factor, twin["vmaf_mean"], spacing=spacing))
        return rows

    def verdict(self, rows, spacing):
        return next(v for v in q.judge_spacings(self.base + rows) if v["spacing"] == q.spacing_name(spacing))

    def test_a_spacing_that_saves_everywhere_wins(self):
        verdict = self.verdict(self.shifted((16, 32), (0.93, 0.94, 0.95)), (16, 32))
        self.assertTrue(verdict["wins"])
        self.assertAlmostEqual(verdict["average"], -0.06, places=3)
        for (anchor, at_mean, at_p1), factor in zip(verdict["deltas"], (0.93, 0.94, 0.95)):
            self.assertAlmostEqual(at_mean, factor - 1, places=6)
            self.assertAlmostEqual(at_p1, factor - 1, places=6)

    def test_a_small_or_partial_saving_does_not(self):
        self.assertFalse(self.verdict(self.shifted((8, 8), (0.98, 0.98, 0.98)), (8, 8))["wins"])
        self.assertFalse(self.verdict(self.shifted((8, 8), (0.90, 0.90, 1.02)), (8, 8))["wins"])
        # Two of three anchors measured: no verdict yet.
        self.assertFalse(self.verdict(self.shifted((0, 0), (0.90, 0.90)), (0, 0))["wins"])

    def test_worse_worst_frames_veto(self):
        rows = self.shifted((32, 32), (0.90, 0.90, 0.90))
        rows[1]["vmaf_p1"] -= 3.0  # cheaper on average, but the worst frames pay for it
        self.assertFalse(self.verdict(rows, (32, 32))["wins"])

    def test_the_summary_follows_the_winner(self):
        winner = self.shifted((16, 32), (0.9, 0.9, 0.9))
        meta = {"reference": "x.mp4", "frames": 3600, "capture": None, "vmaf_subsample": 1}
        text = q.summarize(self.base + winner, meta)
        self.assertIn("spacing 16/32", text)
        self.assertIn("is not measured yet", text)
        # With the winner's whole curve measured, the levels come from it.
        whole = [row(r["q_inter"], r["mbps"] * 0.9, r["vmaf_mean"], spacing=(16, 32)) for r in self.base]
        text = q.summarize(self.base + whole, meta)
        self.assertNotIn("is not measured yet", text)
        chosen = text.split("The rule applied to this table: spacing 16/32")[1]
        self.assertRegex(chosen, r"High\s+\(\d+, \d+, \d+\)")


class Levels(unittest.TestCase):
    def test_each_level_is_the_cheapest_point_that_reaches_its_targets(self):
        curve = straight_curve()
        got = levels(curve)
        for name, mean, p1 in q.LEVEL_TARGETS:
            chosen, notes = got[name]
            self.assertGreaterEqual(chosen["vmaf_mean"], mean)
            self.assertGreaterEqual(chosen["vmaf_p1"], p1)
            cheaper = [r for r in curve if r["mbps"] < chosen["mbps"]]
            self.assertFalse(any(r["vmaf_mean"] >= mean and r["vmaf_p1"] >= p1 for r in cheaper), name)
            self.assertEqual(notes, [])
            self.assertAlmostEqual(chosen["gain"], 6.0)
        self.assertGreater(got["High"][0]["mbps"], got["Medium"][0]["mbps"])
        self.assertGreater(got["Medium"][0]["mbps"], got["Low"][0]["mbps"])

    def test_the_worst_frames_count(self):
        curve = straight_curve()
        for r in curve:
            r["vmaf_p1"] = r["vmaf_mean"] - 12.0  # High needs mean 102 for p1 90: out of reach
        chosen, notes = levels(curve)["High"]
        self.assertIsNone(chosen)
        self.assertIn("extend the grid to lower q indexes", notes[0])
        self.assertIsNotNone(levels(curve)["Medium"][0])

    def test_levels_move_up_to_stay_apart(self):
        # A steep curve: the targets are one grid step apart, less than 1.4x in bitrate. (Its
        # top is far above any real score, so that there is room to move up.)
        got = levels(straight_curve(points_per_doubling=20.0, top=125.0))
        high, medium, low = (got[name][0] for name in ("High", "Medium", "Low"))
        self.assertGreaterEqual(medium["mbps"], q.MIN_LEVEL_RATIO * low["mbps"])
        self.assertGreaterEqual(high["mbps"], q.MIN_LEVEL_RATIO * medium["mbps"])
        self.assertIn("moved up to cost 1.4x Low", got["Medium"][1])
        # Moving up never costs a level its targets.
        self.assertGreaterEqual(medium["vmaf_mean"], 91.0)

    def test_a_level_leaves_the_flat_part(self):
        # Steep up to 94.4 at 8 Mbit/s, then 0.5 points per doubling: High's 95 lies on the flat.
        curve = []
        for step, q_inter in enumerate(range(40, 169, 8)):
            mbps = 64.0 * 0.8 ** step
            mean = 94.4 - 12.0 * math.log2(8.0 / mbps) if mbps <= 8.0 else 94.4 + 0.5 * math.log2(mbps / 8.0)
            curve.append(row(q_inter, mbps, mean, p1=mean - 2.0))
        chosen, notes = levels(curve)["High"]
        self.assertLess(chosen["vmaf_mean"], 95.0)
        self.assertTrue(any("UNDER ITS TARGETS" in note for note in notes), notes)
        self.assertTrue(any("stays closer than 1.4x to Medium" in note for note in notes), notes)
        # Medium moved up to the first point past the bend to stay apart from Low, and High
        # comes down the flat part only as far as the point above Medium.
        medium = levels(curve)["Medium"][0]
        self.assertAlmostEqual(medium["mbps"], 64.0 * 0.8 ** 9)
        self.assertAlmostEqual(chosen["mbps"], 64.0 * 0.8 ** 8)

    def test_a_slow_point_is_not_chosen(self):
        curve = straight_curve()
        fast = levels(curve)["High"][0]
        for r in curve:
            if r["mbps"] >= fast["mbps"]:
                r["encode_fps"] = 90.0
        chosen, notes = levels(curve)["High"]
        self.assertLess(chosen["mbps"], fast["mbps"])
        self.assertTrue(any("moved down" in note and "UNDER ITS TARGETS" in note for note in notes), notes)

    def test_the_edge_of_the_grid_is_said(self):
        curve = [r for r in straight_curve() if r["vmaf_mean"] >= 90.0]  # Low's target is far below
        chosen, notes = levels(curve)["Low"]
        self.assertEqual(chosen["q_inter"], max(r["q_inter"] for r in curve))
        self.assertIn("cheapest point measured", notes[0])


class Summary(unittest.TestCase):
    def test_a_capture_of_another_monitor_is_marked(self):
        capture = {"q_index": [8, 8, 8], "mbps": 59.0, "monitor": "\\\\.\\DISPLAY2", "problems": []}
        meta = {"reference": "x.mp4", "frames": 1500, "capture": capture, "vmaf_subsample": 1}
        text = q.summarize(straight_curve(), meta)
        self.assertIn("NOT GAMEPLAY", text)
        self.assertIn("How to pick the levels", text)
        meta["capture"] = dict(capture, monitor="primary")
        self.assertNotIn("NOT GAMEPLAY", q.summarize(straight_curve(), meta))

    def test_a_table_without_speed_or_spacings(self):
        rows = straight_curve()
        for r in rows:
            r["encode_fps"] = None
        meta = {"reference": "x.nv12", "frames": 300, "capture": None, "vmaf_subsample": 2}
        text = q.summarize(rows, meta)
        self.assertIn("every 2th frame", text)
        self.assertNotIn("stands still", text)
        self.assertIn("stands still for 0.4 s", q.summarize(rows, dict(meta, frozen_seconds=0.4)))
        self.assertIn("NOT A RECORDING OF GAMEPLAY", q.summarize(rows, dict(meta, frozen_seconds=4.0)))
        self.assertNotIn("Other spacings", text)
        self.assertIn("no other spacing qualifies", text)


if __name__ == "__main__":
    unittest.main()
