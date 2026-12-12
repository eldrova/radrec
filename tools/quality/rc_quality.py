#!/usr/bin/env python3
r"""Measurements for choosing the three quality levels (test tool, not part of the product).

The levels in crates/rc-app/src/engine/quality.rs are AV1 q indexes for intra, inter and B
frames. They are chosen from a table this tool produces from one minute of real gameplay:

  python tools\quality\rc_quality.py build
      Builds what the other commands run, into target\quality (so the application's own build
      in target\release is left alone): RecordAndClip.exe with the diagnostics feature and the
      amf_encode and nv12_dump examples. Not while a game runs.

  python tools\quality\rc_quality.py capture [--seconds 60] [--delay 10] [--q-index 8]
      WHILE PLAYING. Records the primary monitor with the application's own engine (its
      headless mode: the same capture, conversion, encoder settings, replay buffer and
      recording writer; this tool has no capture path of its own) but with one very low q
      index for all frame types: the reference ("mezzanine"). Waits --delay seconds first, so
      there is time to get back into the game. Nothing is shown and no sound is made; the
      result is out\quality\ref-<time>\recordings\<game or Desktop>\*.mp4 and a verdict on the console
      (REFERENCE OK, or SUSPECT with the reason: dropped frames, a picture that stood still).
      The application itself must not be running (quit it from the tray first).

  python tools\quality\rc_quality.py analyze [REFERENCE] [--frames N]
      LATER, with no game running. Decodes the reference (the newest capture when none is
      named) and encodes it again with the project's encoder at a grid of q-index triples
      with the application's settings, then measures every encode against the reference:
      bitrate, VMAF (mean, 1st percentile, minimum), PSNR and the encoder's speed. Writes
      out\quality\analysis-<reference>\results.csv and summary.txt; the summary ends with the
      rule for picking the levels and what the rule gives for this table. Can be interrupted
      and started again: finished grid points are kept.

  python tools\quality\rc_quality.py summary [FOLDER]
      Writes summary.txt again from an analysis's results.csv (the newest when none is named),
      without measuring anything: after changing the rule's constants at the top of this file.

  python tools\quality\rc_quality.py dump --out FILE.nv12 [--seconds 5] [--monitor NAME]
  python tools\quality\rc_quality.py refcheck FILE.nv12 [--q-index 4,8,16]
      How much the reference loses, measured on a few seconds of uncompressed capture: the
      raw frames are encoded like a reference, and a few grid points are measured both
      against the raw frames (the truth) and, from the decoded reference, against the
      reference (what `analyze` sees).

Raw video (330 MB per second) is piped from the decoder to the encoder, never stored; the
encodes of the grid are deleted as soon as they are measured (--keep keeps them).

The arithmetic (table, spacing verdicts, level rule, event reading) has tests that need no
encoder: python tools\quality\test_rc_quality.py

Pure Python plus ffmpeg/ffprobe with libvmaf (looked up in --ffmpeg-dir, FFMPEG_DIR, PATH,
then WinGet's package folder).
"""

import argparse
import csv
import glob
import json
import math
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
OUT = ROOT / "out" / "quality"
TARGET = ROOT / "target" / "quality"
APP = TARGET / "release" / "RecordAndClip.exe"
AMF_ENCODE = TARGET / "release" / "examples" / "amf_encode.exe"
NV12_DUMP = TARGET / "release" / "examples" / "nv12_dump.exe"

WIDTH, HEIGHT, FPS = 2560, 1440, 60
FRAME_BYTES = WIDTH * HEIGHT * 3 // 2

# What crates/rc-app/src/engine/quality.rs sets on top of Av1EncoderConfig::default(), as
# amf_encode options. `analyze` checks the configuration amf_encode prints against CONFIG_MUST.
SHIPPING_FLAGS = ["--preset", "quality", "--bframes", "2", "--gop", "120"]
CONFIG_MUST = [
    "width: 2560, height: 1440", "frame_rate: FrameRate { num: 60, den: 1 }", "gop_length: 120",
    "usage: Transcoding", "quality_preset: Quality",
    "b_frames: BFrames { pattern: 2, max_consecutive: None, adaptive_mini_gop: false }",
    "pre_analysis: None", "aq_mode: None",
]

# The reference: one q index for every frame type, far below any level worth shipping.
REFERENCE_Q = 8

# The grid. Inter q indexes of the curve, and how far intra lies below and B above inter.
CURVE_Q_INTER = "40:168:8"
BASE_SPACING = (16, 16)
ALT_SPACINGS = [(0, 0), (8, 8), (16, 0), (0, 16), (16, 32), (32, 32)]
SPACING_ANCHORS = [64, 96, 128]

# The rule (see RULE below). Per level: least mean VMAF and least 1st-percentile VMAF.
LEVEL_TARGETS = [("High", 95.0, 90.0), ("Medium", 91.0, 84.0), ("Low", 86.0, 76.0)]
FLAT_POINTS_PER_DOUBLING = 2.0   # below this the curve has bent: more bits buy almost nothing
MIN_LEVEL_RATIO = 1.4            # neighbouring levels differ at least this much in bitrate
SPACING_MIN_GAIN = 0.03          # a spacing must save this share of the bitrate to replace 16/16
SPEED_FLOOR_FPS = 120.0          # twice real time, unpaced, with nothing else on the GPU

RULE = f"""\
How to pick the levels from this table
  VMAF here is vmaf_v0.6.1 at native 2560x1440 against the reference capture.
  1. Spacing. For every other spacing, at each anchor, compare its bitrate with the bitrate the
     16/16 curve needs for the same mean VMAF, and likewise for the same 1st-percentile VMAF.
     A spacing replaces 16/16 only if it saves at least {SPACING_MIN_GAIN:.0%} at equal mean VMAF at every
     anchor and is not more expensive at equal 1st-percentile VMAF at any anchor. Of several, the
     one with the largest average saving. Otherwise keep 16/16 (simplicity). When another
     spacing wins, `analyze` measures its whole curve too and the levels come from that curve.
  2. Levels. On the curve of the chosen spacing, each level is the cheapest point (highest q)
     that reaches both of its targets:
{chr(10).join(f"       {name:<7} mean VMAF >= {mean:.0f} and 1st-percentile VMAF >= {p1:.0f}" for name, mean, p1 in LEVEL_TARGETS)}
  3. Bend. A level must not sit where the curve has gone flat: while the grid step up to its
     point gains fewer than {FLAT_POINTS_PER_DOUBLING:.0f} points of mean VMAF per doubling of the bitrate, take the
     next cheaper point instead, even under the targets (the result says when).
  4. Separation. From Low upwards, a level must cost at least {MIN_LEVEL_RATIO}x the level below it; if
     it does not, take more expensive points until it does, but never onto the flat part (the
     two levels then stay close, and the result says so).
  5. Speed. Every chosen point must encode at {SPEED_FLOOR_FPS:.0f} fps or more here (twice real time with an
     idle GPU); a slower one is not usable while a game runs, take the next cheaper point.
  If no point reaches the High targets, the grid must be extended (--q-inter with a lower
  start) before anything is chosen. The targets are the constants LEVEL_TARGETS at the top of
  tools/quality/rc_quality.py.
"""


# ----- helpers -----------------------------------------------------------------------------


def tool(name, ffmpeg_dir):
    candidates = []
    if ffmpeg_dir:
        candidates.append(os.path.join(ffmpeg_dir, name + ".exe"))
    if os.environ.get("FFMPEG_DIR"):
        candidates.append(os.path.join(os.environ["FFMPEG_DIR"], name + ".exe"))
    found = shutil.which(name)
    if found:
        candidates.append(found)
    local = os.environ.get("LOCALAPPDATA", "")
    candidates += glob.glob(
        os.path.join(local, "Microsoft", "WinGet", "Packages", "Gyan.FFmpeg*", "*", "bin", name + ".exe")
    )
    for candidate in candidates:
        if os.path.isfile(candidate):
            return candidate
    sys.exit(f"{name} not found; pass --ffmpeg-dir")


def say(text=""):
    print(text, flush=True)


def need(path):
    if not path.is_file():
        sys.exit(f"{path} is missing: run `python tools\\quality\\rc_quality.py build` first "
                 "(not while a game runs)")


def app_instances():
    """Process ids of every running RecordAndClip.exe."""
    out = subprocess.run(["tasklist", "/FI", "IMAGENAME eq RecordAndClip.exe", "/FO", "CSV", "/NH"],
                         capture_output=True, text=True, check=False).stdout
    return [int(row[1]) for row in csv.reader(out.splitlines())
            if len(row) > 1 and row[0].lower() == "recordandclip.exe" and row[1].isdigit()]


def wait_for_free_encoder():
    """The encoder is measured alone: wait while the application (or a capture) runs."""
    told = 0.0
    while app_instances():
        if time.monotonic() - told > 120:
            say("  RecordAndClip.exe is running: waiting until it has been quit "
                "(its replay buffer uses the encoder all the time)")
            told = time.monotonic()
        time.sleep(15)


def clean_environment(monitor):
    """The environment without the diagnostics overrides, except the monitor asked for."""
    env = {k: v for k, v in os.environ.items() if not k.upper().startswith("RC_")}
    if monitor:
        env["RC_CAPTURE_MONITOR"] = monitor
    return env


class Source:
    """A video the tools read: raw NV12 (.nv12) or anything ffmpeg decodes."""

    def __init__(self, path):
        self.path = Path(path)
        self.raw = self.path.suffix.lower() == ".nv12"

    def input_args(self):
        if self.raw:
            return ["-f", "rawvideo", "-pixel_format", "nv12", "-video_size", f"{WIDTH}x{HEIGHT}",
                    "-framerate", str(FPS), "-i", str(self.path)]
        return ["-i", str(self.path)]

    def frames(self, ffprobe):
        if self.raw:
            return self.path.stat().st_size // FRAME_BYTES
        out = subprocess.run(
            [ffprobe, "-v", "error", "-select_streams", "v:0", "-count_packets", "-show_entries",
             "stream=codec_name,width,height,nb_read_packets", "-of", "json", str(self.path)],
            capture_output=True, text=True, check=False)
        if out.returncode != 0:
            sys.exit(f"{self.path}: {out.stderr.strip()}")
        stream = json.loads(out.stdout)["streams"][0]
        if (stream["width"], stream["height"]) != (WIDTH, HEIGHT):
            sys.exit(f"{self.path}: {stream['width']}x{stream['height']}, not {WIDTH}x{HEIGHT}")
        return int(stream["nb_read_packets"])


def amf_encode(ffmpeg, source, q, frames, out=None, start=0, speed_frames=0):
    """Pipes `frames` decoded frames of `source` from frame `start` into amf_encode.

    With `out`, writes the encode there. With `speed_frames`, the frames are loaded into GPU
    textures first and that many are encoded from them as fast as the encoder goes (no file).
    Returns what amf_encode reported.
    """
    decode = [ffmpeg, "-v", "error", "-nostdin"]
    if start:
        decode += ["-ss", f"{start / FPS:.6f}"]
    decode += source.input_args() + ["-map", "0:v:0", "-frames:v", str(frames), "-fps_mode",
                                     "passthrough", "-pix_fmt", "nv12", "-f", "rawvideo", "-"]
    encode = [str(AMF_ENCODE), "--input", "-", *SHIPPING_FLAGS, "--rc", "cqp:%d:%d:%d" % q]
    if speed_frames:
        encode += ["--preload", str(frames), "--frames", str(speed_frames), "--no-output"]
    else:
        encode += ["--out", str(out)]
    decoder = subprocess.Popen(decode, stdout=subprocess.PIPE)
    encoder = subprocess.Popen(encode, stdin=decoder.stdout, stdout=subprocess.PIPE,
                               stderr=subprocess.STDOUT, text=True, errors="replace")
    decoder.stdout.close()
    text = encoder.communicate()[0]
    decoder.wait()
    if encoder.returncode != 0:
        sys.exit(f"amf_encode failed at q {q}:\n{text}")

    def find(pattern, kind=float):
        match = re.search(pattern, text)
        return kind(match.group(1)) if match else None

    report = {
        "text": text,
        "accepted": find(r"frames: (\d+) accepted", int),
        "packets": find(r"dropped as overloaded, (\d+) packets", int),
        "fps": find(r"speed: ([\d.]+) fps while submitting"),
        "bytes": find(r"bitrate: [\d.]+ Mbit/s \((\d+) bytes", int),
        "cadence_ok": "key frame cadence: OK" in text,
        "timestamp_errors": find(r"timestamps: (\d+) errors", int),
    }
    config = find(r"config: (.*)", str) or ""
    wanted = CONFIG_MUST + ["rate_control: Cqp { q_intra: %d, q_inter: %d, q_inter_b: %d }" % q]
    missing = [part for part in wanted if part not in config]
    if missing:
        sys.exit(f"amf_encode did not run with the application's settings; missing {missing} in\n{config}")
    if not speed_frames and (report["packets"] != frames or not report["cadence_ok"]
                             or report["timestamp_errors"]):
        sys.exit(f"amf_encode at q {q}: {report['packets']} packets for {frames} frames, or a "
                 f"broken stream:\n{text}")
    return report


def vmaf(ffmpeg, distorted, reference, frames, work, tag, subsample=1):
    """Per-frame VMAF and PSNR of the first `frames` frames, frame i against frame i."""
    log = f"vmaf_{tag}.json"
    # Both sides get the same colour tags before anything else: raw frames carry none, and
    # ffmpeg would otherwise "convert" them to the other side's BT.709 through RGB (measured:
    # that alone costs 20 dB of PSNR). The frame counter replaces the timestamps, so frame i
    # meets frame i whatever the containers say.
    same = (f"trim=end_frame={frames},setpts=N/({FPS}*TB),setparams=range=tv:colorspace=bt709"
            ":color_primaries=bt709:color_trc=bt709,format=yuv420p")
    graph = (
        f"[0:v]{same}[d];"
        f"[1:v]{same}[r];"
        f"[d][r]libvmaf=log_fmt=json:log_path={log}:n_threads={os.cpu_count() or 8}"
        f":n_subsample={subsample}:feature=name=psnr:shortest=1:repeatlast=0"
    )
    command = ([ffmpeg, "-v", "error", "-nostdin"] + distorted.input_args() + reference.input_args()
               + ["-lavfi", graph, "-an", "-f", "null", "-"])
    # The log path is relative to the working folder: a drive letter's colon would need
    # escaping inside the filter graph.
    done = subprocess.run(command, cwd=work, capture_output=True, text=True, check=False)
    if done.returncode != 0:
        sys.exit(f"libvmaf failed for {distorted.path}:\n{done.stderr}")
    with open(work / log, encoding="utf-8") as file:
        data = json.load(file)
    scores = [frame["metrics"]["vmaf"] for frame in data["frames"]]
    psnr = [frame["metrics"]["psnr_y"] for frame in data["frames"]]
    expected = len(range(0, frames, subsample))
    if len(scores) != expected:
        sys.exit(f"libvmaf compared {len(scores)} frames of {distorted.path}, expected {expected}")
    ordered = sorted(scores)
    return {
        "log": work / log,
        "mean": sum(scores) / len(scores),
        "p1": ordered[max(0, math.ceil(len(ordered) * 0.01) - 1)],
        "min": ordered[0],
        "psnr_y": sum(psnr) / len(psnr),
    }


def mbps(size, frames):
    return size * 8 * FPS / frames / 1e6


# ----- build -------------------------------------------------------------------------------


def cargo(*arguments):
    env = dict(os.environ)
    env["PATH"] = os.path.join(os.path.expanduser("~"), ".cargo", "bin") + os.pathsep + env["PATH"]
    # Windows looks the program up in this process's PATH, not in the one passed on.
    program = shutil.which("cargo", path=env["PATH"])
    if not program:
        sys.exit("cargo not found (expected in %USERPROFILE%\\.cargo\\bin)")
    command = [program, "build", "--release", "--target-dir", str(TARGET), *arguments]
    say("  cargo " + " ".join(command[1:]))
    if subprocess.run(command, cwd=ROOT, env=env, check=False).returncode != 0:
        sys.exit("the build failed")


def build(_args):
    cargo("-p", "rc-app", "--features", "diagnostics")
    cargo("-p", "rc-amf", "--example", "amf_encode")
    cargo("-p", "rc-capture", "--features", "diagnostics", "--example", "nv12_dump")
    say(f"built {APP}\n      {AMF_ENCODE}\n      {NV12_DUMP}")
    return 0


# ----- capture -----------------------------------------------------------------------------


def parse_q(text):
    parts = [int(part) for part in text.split(",")]
    if len(parts) == 1:
        parts *= 3
    if len(parts) != 3 or not all(1 <= part <= 255 for part in parts):
        raise argparse.ArgumentTypeError("a q index is N or INTRA,INTER,B, each 1..255")
    return tuple(parts)


def fields(line):
    return dict(re.findall(r"(\w+)=(\S+)", line))


STILL_SHARE = 0.5  # a reference in which this share of the frames are repeats is not gameplay


def read_events(events):
    """What a capture's events.txt says: the recording's path (None if there is none), the
    problems, the share of repeated frames while it recorded, and the last statistics."""
    problems = [line for line in events if line.startswith("BAD") or " error " in line]
    finished = [line for line in events if re.match(r"EVENT \S+ \S+ recording duration_ms=", line)]
    path = Path(finished[0].split(" path=", 1)[1]) if finished else None
    # What the engine counted while the recording ran: the statistics lines between the two
    # `rec` commands.
    toggles = [float(fields(line)["t"]) for line in events if re.match(r"CMD \S+ \S+ rec$", line)]
    samples = [fields(line) for line in events if line.startswith("STATS")]
    inside = [s for s in samples if len(toggles) == 2 and toggles[0] <= float(s["t"]) <= toggles[1] + 1]
    last = samples[-1] if samples else {}
    for name in ("overloaded", "skipped_late", "video_gaps", "rebuilds", "lost_packets",
                 "pool_exhausted", "session_restarts", "device_losses", "replay_breaks"):
        if int(last.get(name, 0)) != 0:
            problems.append(f"{name}={last[name]}")
    repeated = None
    if len(inside) >= 2:
        slots = int(inside[-1]["slots"]) - int(inside[0]["slots"])
        repeated = (int(inside[-1]["repeated"]) - int(inside[0]["repeated"])) / max(slots, 1)
        if repeated >= STILL_SHARE:
            problems.append(f"the picture stood still in {repeated:.0%} of the frames: the capture "
                            "got no new pictures (a frozen capture, a paused or minimised game)")
    return path, problems, repeated, last


def capture(args):
    need(APP)
    ffprobe = tool("ffprobe", args.ffmpeg_dir)
    running = app_instances()
    if running:
        sys.exit(f"RecordAndClip.exe is running (pid {running}). Quit it first (tray icon, or "
                 "RecordAndClip.exe --quit): two recorders would share the encoder and cost the "
                 "game twice.")
    newer = [path for path in (ROOT / "crates").glob("*/src/**/*.rs")
             if path.stat().st_mtime > APP.stat().st_mtime]
    if newer:
        say(f"note: {len(newer)} source files are newer than {APP.name}; `build` (not during a "
            "game) brings the capture pipeline up to date")
    directory = OUT / time.strftime("ref-%Y%m%d-%H%M%S")
    directory.mkdir(parents=True)
    free = shutil.disk_usage(directory).free
    if free < args.seconds * 150e6:
        sys.exit(f"only {free / 1e9:.0f} GB free on {directory.anchor}")
    script = f"wait {args.delay}; rec; wait {args.seconds}; rec; wait 2; quit"
    command = [str(APP), "--headless", "--out", str(directory), "--replay", "5", "--quality", "high",
               "--q-index", "%d,%d,%d" % args.q_index, "--stats-every", "5", "--script", script]
    if args.feedback:
        command.append("--feedback")
    target = args.monitor or "the primary monitor"
    say(f"reference capture of {target}: {args.seconds} s at q index {args.q_index}, "
        f"starting in {args.delay} s")
    process = subprocess.Popen(command, env=clean_environment(args.monitor),
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    started = time.monotonic()
    recording = False
    while process.poll() is None:
        elapsed = time.monotonic() - started
        if not recording and elapsed >= args.delay:
            recording = True
            say("recording")
        elif recording and elapsed < args.delay + args.seconds and int(elapsed) % 10 == 0:
            say(f"  {args.delay + args.seconds - elapsed:.0f} s left")
        time.sleep(1)

    events = (directory / "events.txt").read_text(encoding="utf-8", errors="replace").splitlines()
    path, problems, repeated, last = read_events(events)
    if process.returncode != 0 or path is None:
        say("\n".join(events[-15:]))
        sys.exit(f"the capture failed (exit code {process.returncode}); see {directory}")
    frames = Source(path).frames(ffprobe)
    size = path.stat().st_size
    if abs(frames - args.seconds * FPS) > FPS:
        problems.append(f"{frames} frames for {args.seconds} s")
    info = {
        "reference": str(path), "q_index": list(args.q_index), "seconds": args.seconds,
        "frames": frames, "bytes": size, "mbps": mbps(size, frames),
        "monitor": args.monitor or "primary", "repeated_share": repeated, "problems": problems,
        "input_full": int(last.get("input_full", 0)), "delayed": int(last.get("delayed", 0)),
        "max_late_us": int(last.get("max_late_us", 0)),
    }
    (directory / "reference.json").write_text(json.dumps(info, indent=2), encoding="utf-8")
    say(f"{path}")
    say(f"  {frames} frames ({frames / FPS:.1f} s), {size / 1e6:.0f} MB, {info['mbps']:.0f} Mbit/s; "
        f"encoder input full {info['input_full']} times, {info['delayed']} frames delayed, "
        f"latest slot {info['max_late_us'] / 1000:.1f} ms late")
    if repeated is not None:
        say(f"  {repeated:.1%} of the frames repeat the previous one"
            + (" (the picture changed less often than 60 times a second: a game below 60 fps, "
               "a menu, a pause)" if repeated > 0.02 else ""))
    if problems:
        say("  REFERENCE SUSPECT: " + "; ".join(problems))
        return 1
    say("  REFERENCE OK. Next, with no game running: python tools\\quality\\rc_quality.py analyze")
    return 0


# ----- analyze -----------------------------------------------------------------------------


def parse_range(text):
    if ":" in text:
        start, stop, step = (int(part) for part in text.split(":"))
        return list(range(start, stop + 1, step))
    return [int(part) for part in text.split(",")]


def parse_spacing(text):
    intra, b = (int(part) for part in text.split(","))
    return (intra, b)


def triple(q_inter, spacing):
    clamp = lambda q: min(255, max(1, q))
    return (clamp(q_inter - spacing[0]), q_inter, clamp(q_inter + spacing[1]))


COLUMNS = ["spacing", "q_intra", "q_inter", "q_b", "frames", "mbps", "gb_per_hour", "vmaf_mean",
           "vmaf_p1", "vmaf_min", "psnr_y", "encode_fps", "piped_fps"]


def load_rows(path):
    if not path.is_file():
        return []
    with open(path, newline="", encoding="utf-8") as file:
        rows = list(csv.DictReader(file))
    for row in rows:
        for name in COLUMNS[1:5]:
            row[name] = int(row[name])
        for name in COLUMNS[5:]:
            row[name] = float(row[name]) if row[name] else None
    return rows


def save_rows(path, rows):
    rows.sort(key=lambda row: (row["spacing"] != spacing_name(BASE_SPACING), row["spacing"], row["q_inter"]))
    with open(path, "w", newline="", encoding="utf-8") as file:
        writer = csv.DictWriter(file, COLUMNS)
        writer.writeheader()
        for row in rows:
            writer.writerow({name: ("" if row[name] is None else
                                    f"{row[name]:.3f}" if isinstance(row[name], float) else row[name])
                             for name in COLUMNS})


def spacing_name(spacing):
    return f"{spacing[0]}/{spacing[1]}"


def curve_of(rows, spacing):
    """The rows of one spacing, best quality (lowest q) first."""
    return sorted((row for row in rows if row["spacing"] == spacing_name(spacing)),
                  key=lambda row: row["q_inter"])


def rate_at(curve, metric, value):
    """The bitrate at which a curve reaches `value` of a metric (log-linear between points)."""
    points = sorted(((row[metric], math.log(row["mbps"])) for row in curve))
    for (low, low_rate), (high, high_rate) in zip(points, points[1:]):
        if low <= value <= high and high > low:
            return math.exp(low_rate + (high_rate - low_rate) * (value - low) / (high - low))
    return None


def measure(tools, source, frames, q, spacing, work, args):
    ffmpeg, _ = tools
    wait_for_free_encoder()
    tag = "%d_%d_%d" % q
    encode_path = work / f"q_{tag}.ivf"
    started = time.monotonic()
    piped = amf_encode(ffmpeg, source, q, frames, out=encode_path)
    (work / f"amf_encode_{tag}.txt").write_text(piped["text"], encoding="utf-8")
    speed = None
    if not args.no_speed:
        sample = min(120, frames)
        speed = amf_encode(ffmpeg, source, q, sample, start=max(0, (frames - sample) // 2),
                           speed_frames=600)["fps"]
    score = vmaf(ffmpeg, Source(encode_path), source, frames, work, tag, args.vmaf_subsample)
    rate = mbps(piped["bytes"], frames)
    if not args.keep:
        encode_path.unlink()
        score["log"].unlink()
    say(f"  {spacing_name(spacing):>5}  q {q[0]:>3} {q[1]:>3} {q[2]:>3}  {rate:8.2f} Mbit/s  "
        f"VMAF {score['mean']:6.2f} mean {score['p1']:6.2f} p1 {score['min']:6.2f} min  "
        f"{speed or 0:5.0f} fps  ({time.monotonic() - started:.0f} s)")
    return {
        "spacing": spacing_name(spacing), "q_intra": q[0], "q_inter": q[1], "q_b": q[2],
        "frames": frames, "mbps": rate, "gb_per_hour": rate * 3600 / 8 / 1000,
        "vmaf_mean": score["mean"], "vmaf_p1": score["p1"], "vmaf_min": score["min"],
        "psnr_y": score["psnr_y"], "encode_fps": speed, "piped_fps": piped["fps"],
    }


def table(rows):
    lines = ["  spacing   q intra/inter/B   Mbit/s    GB/h   VMAF mean     p1    min  PSNR-Y  enc fps"]
    for row in rows:
        lines.append(
            f"  {row['spacing']:>7}   {row['q_intra']:>5} {row['q_inter']:>5} {row['q_b']:>3}  "
            f"{row['mbps']:7.2f}  {row['gb_per_hour']:6.2f}      {row['vmaf_mean']:6.2f} "
            f"{row['vmaf_p1']:6.2f} {row['vmaf_min']:6.2f}  {row['psnr_y']:6.2f}  "
            + (f"{row['encode_fps']:7.0f}" if row["encode_fps"] else "      -"))
    return lines


def judge_spacings(rows):
    """Per alternative spacing: its bitrate against the base curve at equal quality."""
    base = curve_of(rows, BASE_SPACING)
    verdicts = []
    for spacing in sorted({row["spacing"] for row in rows} - {spacing_name(BASE_SPACING)}):
        points = [row for row in rows if row["spacing"] == spacing and row["q_inter"] in SPACING_ANCHORS]
        deltas = []
        for row in sorted(points, key=lambda row: row["q_inter"]):
            at_mean = rate_at(base, "vmaf_mean", row["vmaf_mean"])
            at_p1 = rate_at(base, "vmaf_p1", row["vmaf_p1"])
            deltas.append((row["q_inter"],
                           row["mbps"] / at_mean - 1 if at_mean else None,
                           row["mbps"] / at_p1 - 1 if at_p1 else None))
        known = [d for d in deltas if d[1] is not None and d[2] is not None]
        wins = (len(known) == len(SPACING_ANCHORS)
                and all(d[1] <= -SPACING_MIN_GAIN and d[2] <= 0 for d in known))
        average = sum(d[1] for d in known) / len(known) if known else None
        verdicts.append({"spacing": spacing, "deltas": deltas, "wins": wins, "average": average})
    return verdicts


def choose_levels(curve):
    """Applies steps 2 to 5 of RULE to a curve. Returns `(name, row or None, notes)` per level,
    in the order of LEVEL_TARGETS; `row["gain"]` is the gain on the way up to the chosen point."""
    cheap_first = [dict(row) for row in sorted(curve, key=lambda row: row["mbps"])]
    last = len(cheap_first) - 1

    def gain(index):
        """Points of mean VMAF per doubling of the bitrate over the grid step up to this point."""
        below, here = cheap_first[max(0, index - 1)], cheap_first[index]
        if below is here or here["mbps"] <= below["mbps"]:
            return None
        return (here["vmaf_mean"] - below["vmaf_mean"]) / math.log2(here["mbps"] / below["mbps"])

    def flat(index):
        return gain(index) is not None and gain(index) < FLAT_POINTS_PER_DOUBLING

    def slow(index):
        speed = cheap_first[index]["encode_fps"]
        return bool(speed) and speed < SPEED_FLOOR_FPS

    chosen = {}
    below = None  # (index, name) of the level under the one being chosen
    for name, mean, p1 in reversed(LEVEL_TARGETS):
        def reaches(index):
            return cheap_first[index]["vmaf_mean"] >= mean and cheap_first[index]["vmaf_p1"] >= p1

        index = next((i for i in range(len(cheap_first)) if reaches(i)), None)
        if index is None:
            chosen[name] = (None, [f"no point reaches mean >= {mean:.0f} and p1 >= {p1:.0f}: extend "
                                   "the grid to lower q indexes; nothing is chosen"])
            continue
        notes = []
        if index == 0:
            notes.append("the cheapest point measured: a grid extended to higher q indexes may hold "
                         "a cheaper one that reaches the targets")
        # Bend: off the flat part, but not down onto the level below.
        start = index
        while index > 0 and flat(index) and (below is None or index - 1 > below[0]):
            index -= 1
        if index != start:
            notes.append("moved down, the curve is flat above"
                         + ("" if reaches(index) else "; UNDER ITS TARGETS"))
        # Separation: up, but not onto the flat part.
        start = index
        while below and cheap_first[index]["mbps"] < MIN_LEVEL_RATIO * cheap_first[below[0]]["mbps"]:
            if index == last:
                notes.append(f"the grid ends before a point {MIN_LEVEL_RATIO}x above {below[1]}")
                break
            if flat(index + 1):
                notes.append(f"stays closer than {MIN_LEVEL_RATIO}x to {below[1]}: the curve is flat above")
                break
            index += 1
        if index != start:
            notes.append(f"moved up to cost {MIN_LEVEL_RATIO}x {below[1]}")
        # Speed.
        start = index
        while index > 0 and slow(index):
            index -= 1
        if index != start or slow(index):
            notes.append(f"encoder under {SPEED_FLOOR_FPS:.0f} fps"
                         + (", moved down" if index != start else " even at the cheapest point")
                         + ("" if reaches(index) else "; UNDER ITS TARGETS"))
        cheap_first[index]["gain"] = gain(index)
        chosen[name] = (cheap_first[index], notes)
        below = (index, name)
    return [(name, *chosen[name]) for name, _, _ in LEVEL_TARGETS]


def pick_levels(curve):
    """The levels of `choose_levels` as text lines."""
    lines = []
    for name, row, notes in choose_levels(curve):
        if row is None:
            lines.append(f"  {name:<7} " + "; ".join(notes))
            continue
        gain = "" if row["gain"] is None else f", {row['gain']:.1f} points per doubling"
        lines.append(
            f"  {name:<7} ({row['q_intra']}, {row['q_inter']}, {row['q_b']})  {row['mbps']:.1f} Mbit/s, "
            f"{row['gb_per_hour']:.1f} GB/h, VMAF {row['vmaf_mean']:.1f} mean / {row['vmaf_p1']:.1f} p1"
            + gain + ("; " + "; ".join(notes) if notes else ""))
    return lines


def summarize(rows, meta):
    lines = [
        "Quality table",
        f"  reference: {meta['reference']}",
        f"  {meta['frames']} frames ({meta['frames'] / FPS:.1f} s); encoder: amf_encode "
        + " ".join(SHIPPING_FLAGS) + " --rc cqp:INTRA:INTER:B",
    ]
    info = meta.get("capture")
    if info:
        lines.append(f"  reference capture: q index {info['q_index']}, {info['mbps']:.0f} Mbit/s, monitor "
                     f"{info['monitor']}" + (f", PROBLEMS: {info['problems']}" if info["problems"] else ""))
    if meta.get("vmaf_subsample", 1) != 1:
        lines.append(f"  VMAF on every {meta['vmaf_subsample']}th frame only")
    frozen = meta.get("frozen_seconds")
    if frozen is not None:
        lines.append(f"  the picture stands still for {frozen:.1f} s of the reference"
                     + ("" if frozen <= STILL_SHARE * meta["frames"] / FPS else
                        ": NOT A RECORDING OF GAMEPLAY (a frozen capture, a menu); do not use this table"))
    lines.append("")
    base = curve_of(rows, BASE_SPACING)
    lines.append(f"Curve, spacing {spacing_name(BASE_SPACING)} (intra = inter - {BASE_SPACING[0]}, "
                 f"B = inter + {BASE_SPACING[1]})")
    lines += table(base)
    lines.append("")

    verdicts = judge_spacings(rows)
    winner = None
    if verdicts:
        lines.append("Other spacings: bitrate against the curve above at equal VMAF (negative is cheaper)")
        lines.append("  spacing  " + "".join(f"   q {anchor:>3}: mean     p1" for anchor in SPACING_ANCHORS)
                     + "   average  replaces 16/16")
        for verdict in verdicts:
            by_anchor = {delta[0]: delta[1:] for delta in verdict["deltas"]}
            cells = "".join(
                "            " + "".join(f"{value:+7.1%}" if value is not None else "    n/a"
                                         for value in by_anchor.get(anchor, (None, None)))
                for anchor in SPACING_ANCHORS)
            average = f"{verdict['average']:+8.1%}" if verdict["average"] is not None else "     n/a"
            lines.append(f"  {verdict['spacing']:>7}{cells}  {average}  {'yes' if verdict['wins'] else 'no'}")
        winners = [verdict for verdict in verdicts if verdict["wins"]]
        if winners:
            winner = min(winners, key=lambda verdict: verdict["average"])["spacing"]
        lines.append("")
        lines += table([row for row in rows if row["spacing"] != spacing_name(BASE_SPACING)])
        lines.append("")

    lines.append(RULE)
    chosen_spacing = winner or spacing_name(BASE_SPACING)
    chosen_curve = sorted((row for row in rows if row["spacing"] == chosen_spacing),
                          key=lambda row: row["q_inter"])
    lines.append(f"The rule applied to this table: spacing {chosen_spacing}"
                 + ("" if winner else " (no other spacing qualifies)"))
    if winner and len(chosen_curve) < len(base):
        lines.append(f"  the curve of spacing {winner} is not measured yet: run analyze again without --no-follow")
    else:
        lines += pick_levels(chosen_curve)
    if info and info["monitor"] != "primary":
        lines.append("  THIS REFERENCE IS NOT GAMEPLAY (captured from another monitor for a functional "
                     "check): the numbers above must not go into quality.rs.")
    lines.append("")
    lines.append(
        "Reading the numbers\n"
        "  * VMAF is measured against the reference capture, which is itself an encode (q index "
        f"{REFERENCE_Q} for all\n    frame types unless the capture said otherwise). `refcheck` "
        "measures what that costs on raw frames; on\n    the synthetic scene it was run on, a q-8 "
        "reference had 55 dB PSNR-Y against the raw frames, and grid\n    points measured from it came "
        "out 1 % lower in bitrate and within 0.15 VMAF of the truth.\n"
        "  * vmaf_v0.6.1 models a viewer at three picture heights. At a desk one sits closer (1.5 to 2 "
        "heights),\n    where artifacts are easier to see than the score says: read the targets as "
        "lower bounds.\n"
        "  * p1 is the 1st percentile over the frames (the worst 1 %), min the single worst frame.\n"
        "  * enc fps is the encoder alone and unpaced: 600 frames encoded from 120 frames of the middle "
        "of the\n    reference held in GPU memory, with nothing else on the GPU. A game leaves it less."
    )
    return "\n".join(lines) + "\n"


def frozen_seconds(ffmpeg, source, frames):
    """Seconds of the reference in which the picture does not change (stretches of half a
    second or more). A capture that froze, or a menu, is no basis for a quality table."""
    command = ([ffmpeg, "-hide_banner", "-nostdin"] + source.input_args()
               + ["-map", "0:v:0", "-frames:v", str(frames), "-vf", "freezedetect=n=0.001:d=0.5",
                  "-f", "null", "-"])
    done = subprocess.run(command, capture_output=True, text=True, errors="replace", check=False)
    if done.returncode != 0:
        sys.exit(f"could not decode {source.path}:\n{done.stderr[-2000:]}")
    return parse_freezes(done.stderr, frames / FPS)


def parse_freezes(log, duration):
    """The total of freezedetect's stretches; one still open at the end runs to `duration`."""
    starts = [float(value) for value in re.findall(r"freeze_start: ([\d.]+)", log)]
    lengths = [float(value) for value in re.findall(r"freeze_duration: ([\d.]+)", log)]
    total = sum(lengths)
    if len(starts) > len(lengths):
        total += max(0.0, duration - starts[-1])
    return total


def newest_reference():
    """The recording of the newest capture that is still there."""
    for info in sorted(OUT.glob("ref-*/reference.json"), reverse=True):
        path = Path(json.loads(info.read_text(encoding="utf-8"))["reference"])
        if path.is_file():
            return path
    sys.exit(f"no reference capture under {OUT}; name a file or run `capture` first")


def analyze(args):
    need(AMF_ENCODE)
    tools = (tool("ffmpeg", args.ffmpeg_dir), tool("ffprobe", args.ffmpeg_dir))
    path = Path(args.reference).resolve() if args.reference else newest_reference()
    source = Source(path)
    frames = source.frames(tools[1])
    if args.frames:
        frames = min(frames, args.frames)
    info_path = path.parent.parent / "reference.json"
    info = json.loads(info_path.read_text(encoding="utf-8")) if info_path.is_file() else None
    name = path.parent.parent.name if info else path.stem
    work = Path(args.out).resolve() if args.out else OUT / f"analysis-{name}"
    work.mkdir(parents=True, exist_ok=True)
    meta = {"reference": str(path), "frames": frames, "capture": info,
            "vmaf_subsample": args.vmaf_subsample}
    results, meta_path = work / "results.csv", work / "meta.json"
    rows = []
    if meta_path.is_file() and not args.fresh:
        # Points an earlier run measured are kept when it measured the same thing.
        before = json.loads(meta_path.read_text(encoding="utf-8"))
        if all(before.get(key) == meta[key] for key in ("reference", "frames", "vmaf_subsample")):
            rows = load_rows(results)
    meta["frozen_seconds"] = frozen_seconds(tools[0], source, frames)
    meta_path.write_text(json.dumps(meta, indent=2), encoding="utf-8")

    curve = parse_range(args.q_inter)
    plan = [(q, BASE_SPACING) for q in curve]
    plan += [(q, spacing) for spacing in args.spacing for q in SPACING_ANCHORS]
    say(f"reference {path}\n  {frames} frames, {len(plan)} grid points, results in {work}")
    if meta["frozen_seconds"] > STILL_SHARE * frames / FPS:
        say(f"  WARNING: the picture stands still for {meta['frozen_seconds']:.0f} s of it: "
            "this is not a recording of gameplay")
    if rows:
        say(f"  {len(rows)} points already measured are kept (--fresh measures them again)")

    def run(points):
        for q_inter, spacing in points:
            q = triple(q_inter, spacing)
            if any((row["q_intra"], row["q_inter"], row["q_b"]) == q for row in rows):
                continue
            rows.append(measure(tools, source, frames, q, spacing, work, args))
            save_rows(results, rows)
            (work / "summary.txt").write_text(summarize(rows, meta), encoding="utf-8")

    run(plan)
    # A spacing that beats the base spacing gets its whole curve, so the levels can be read
    # from it.
    winners = [verdict for verdict in judge_spacings(rows) if verdict["wins"]]
    if winners and not args.no_follow:
        best = min(winners, key=lambda verdict: verdict["average"])["spacing"]
        say(f"spacing {best} beats {spacing_name(BASE_SPACING)}: measuring its curve")
        run([(q, parse_spacing(best.replace("/", ","))) for q in curve])
    save_rows(results, rows)
    summary = summarize(rows, meta)
    (work / "summary.txt").write_text(summary, encoding="utf-8")
    say()
    say(summary)
    say(f"written: {results}\n         {work / 'summary.txt'}")
    return 0


def summary(args):
    """Writes summary.txt again from results.csv: after a change to the rule's constants."""
    work = Path(args.folder).resolve() if args.folder else max(
        (path.parent for path in OUT.glob("analysis-*/results.csv")), default=None,
        key=lambda path: (path / "results.csv").stat().st_mtime)
    if work is None or not (work / "results.csv").is_file():
        sys.exit(f"no results.csv under {OUT}; name the analysis folder")
    meta = json.loads((work / "meta.json").read_text(encoding="utf-8"))
    text = summarize(load_rows(work / "results.csv"), meta)
    (work / "summary.txt").write_text(text, encoding="utf-8")
    say(text)
    say(f"written: {work / 'summary.txt'}")
    return 0


# ----- dump and refcheck -------------------------------------------------------------------


def dump(args):
    need(NV12_DUMP)
    running = app_instances()
    if running:
        sys.exit(f"RecordAndClip.exe is running (pid {running}); quit it first")
    out = Path(args.out).resolve()
    command = [str(NV12_DUMP), "--out", str(out), "--seconds", str(args.seconds)]
    return subprocess.run(command, env=clean_environment(args.monitor), check=False).returncode


REFCHECK_PROBES = [(56, 72, 88), (80, 96, 112), (104, 120, 136)]


def refcheck(args):
    need(AMF_ENCODE)
    ffmpeg, ffprobe = tool("ffmpeg", args.ffmpeg_dir), tool("ffprobe", args.ffmpeg_dir)
    raw = Source(Path(args.raw).resolve())
    if not raw.raw:
        sys.exit("refcheck needs raw frames (.nv12), see `dump`")
    frames = raw.frames(ffprobe)
    work = OUT / f"refcheck-{raw.path.stem}"
    work.mkdir(parents=True, exist_ok=True)
    sample = min(120, frames)
    lines = [f"Reference check on {raw.path} ({frames} raw frames, {frames / FPS:.1f} s)", ""]

    def emit(text=""):
        lines.append(text)
        say(text)

    say(lines[0])
    wait_for_free_encoder()
    truth = {}
    emit("Grid points measured against the raw frames (the truth)")
    for q in REFCHECK_PROBES:
        path = work / ("truth_%d_%d_%d.ivf" % q)
        size = amf_encode(ffmpeg, raw, q, frames, out=path)["bytes"]
        truth[q] = (mbps(size, frames), vmaf(ffmpeg, Source(path), raw, frames, work, "truth"))
        path.unlink()
        emit(f"  q {q}: {truth[q][0]:7.2f} Mbit/s  VMAF {truth[q][1]['mean']:6.2f} mean "
             f"{truth[q][1]['p1']:6.2f} p1 {truth[q][1]['min']:6.2f} min  PSNR-Y {truth[q][1]['psnr_y']:.2f}")
    for q_ref in args.q_index:
        wait_for_free_encoder()
        reference = work / ("reference_q%d_%d_%d.ivf" % q_ref)
        size = amf_encode(ffmpeg, raw, q_ref, frames, out=reference)["bytes"]
        speed = amf_encode(ffmpeg, raw, q_ref, sample, start=(frames - sample) // 2, speed_frames=600)["fps"]
        loss = vmaf(ffmpeg, Source(reference), raw, frames, work, "reference")
        emit()
        emit(f"Reference at q index {q_ref}: {mbps(size, frames):.1f} Mbit/s "
             f"({mbps(size, frames) * 0.45:.0f} GB/h), encoder {speed:.0f} fps unpaced")
        emit(f"  against the raw frames: VMAF {loss['mean']:.2f} mean {loss['p1']:.2f} p1 "
             f"{loss['min']:.2f} min, PSNR-Y {loss['psnr_y']:.2f} dB")
        emit("  grid points encoded from the decoded reference and measured against it, "
             "and the difference to the truth")
        for q in REFCHECK_PROBES:
            path = work / ("seen_%d_%d_%d.ivf" % q)
            size = amf_encode(ffmpeg, Source(reference), q, frames, out=path)["bytes"]
            seen = vmaf(ffmpeg, Source(path), Source(reference), frames, work, "seen")
            path.unlink()
            rate, real = mbps(size, frames), truth[q]
            emit(f"  q {q}: {rate:7.2f} Mbit/s ({rate / real[0] - 1:+.1%})  "
                 f"VMAF mean {seen['mean']:6.2f} ({seen['mean'] - real[1]['mean']:+.2f})  "
                 f"p1 {seen['p1']:6.2f} ({seen['p1'] - real[1]['p1']:+.2f})  "
                 f"min {seen['min']:6.2f} ({seen['min'] - real[1]['min']:+.2f})")
        reference.unlink()
    for log in work.glob("vmaf_*.json"):
        log.unlink()
    (work / "refcheck.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")
    say(f"written: {work / 'refcheck.txt'}")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--ffmpeg-dir")
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("build")
    p.set_defaults(run=build)
    p = sub.add_parser("capture")
    p.add_argument("--seconds", type=int, default=60)
    p.add_argument("--delay", type=int, default=10, help="seconds before the recording starts")
    p.add_argument("--q-index", type=parse_q, default=(REFERENCE_Q,) * 3)
    p.add_argument("--monitor", help=r"capture this monitor instead of the primary (tests: \\.\DISPLAY2)")
    p.add_argument("--feedback", action="store_true", help="the application's start and stop cues")
    p.set_defaults(run=capture)
    p = sub.add_parser("analyze")
    p.add_argument("reference", nargs="?", help="a reference recording (default: the newest capture)")
    p.add_argument("--frames", type=int, help="use only the first N frames")
    p.add_argument("--q-inter", default=CURVE_Q_INTER, help="START:STOP:STEP or a list (default %(default)s)")
    p.add_argument("--spacing", type=parse_spacing, action="append",
                   help="another spacing INTRA,B to try at the anchors (default: a built-in set)")
    p.add_argument("--no-spacings", action="store_true", help="measure the curve only")
    p.add_argument("--no-follow", action="store_true", help="do not measure the curve of a winning spacing")
    p.add_argument("--no-speed", action="store_true", help="skip the encoder speed runs")
    p.add_argument("--vmaf-subsample", type=int, default=1, help="VMAF on every Nth frame (not a multiple of 3)")
    p.add_argument("--keep", action="store_true", help="keep the encodes and the per-frame VMAF logs")
    p.add_argument("--fresh", action="store_true", help="measure again what an earlier run measured")
    p.add_argument("--out", help="folder for the results")
    p.set_defaults(run=analyze)
    p = sub.add_parser("summary")
    p.add_argument("folder", nargs="?", help="an analysis folder (default: the newest)")
    p.set_defaults(run=summary)
    p = sub.add_parser("dump")
    p.add_argument("--out", required=True)
    p.add_argument("--seconds", type=int, default=5)
    p.add_argument("--monitor", help=r"capture this monitor instead of the primary (tests: \\.\DISPLAY2)")
    p.set_defaults(run=dump)
    p = sub.add_parser("refcheck")
    p.add_argument("raw", help="raw NV12 frames from `dump`")
    p.add_argument("--q-index", type=lambda text: [parse_q(part) for part in text.split(",")],
                   default=[(REFERENCE_Q,) * 3], help="reference q indexes to check, e.g. 4,8,16")
    p.set_defaults(run=refcheck)
    args = parser.parse_args()
    if args.command == "analyze":
        args.spacing = [] if args.no_spacings else (args.spacing or ALT_SPACINGS)
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    sys.exit(args.run(args))


if __name__ == "__main__":
    main()
