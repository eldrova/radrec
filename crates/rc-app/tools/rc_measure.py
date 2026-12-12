#!/usr/bin/env python3
"""Measurements on files written by the engine (test tool, not part of the product).

Pure Python plus ffmpeg/ffprobe (looked up in --ffmpeg-dir, FFMPEG_DIR, PATH, then WinGet's
package folder).

  rc_measure.py check FILE...
      Stream facts, decode errors, exact frame rate and gaps of every file.

  rc_measure.py sync --source SOURCE.txt --log headless.log [--events events.txt] FILE...
      Lip sync, measured end to end. SOURCE.txt is the output of the `av_source` example,
      which flashes a window and plays a click at the same instant and prints when both
      happened on the QueryPerformanceCounter clock. For every flash/click pair found in a
      file this prints, in milliseconds:
        video = where the flash is in the file - where the clock says it should be
        audio = the same for the click
        sync  = video - audio  (positive: the picture is late relative to the sound)
      With --events, also where each clip ends relative to its key press.
      When the recorder captured another monitor than the primary (RC_CAPTURE_MONITOR), give
      that monitor's position and the scale to 2560x1440: --capture-origin 2560,0
      --capture-scale 1.25.

  rc_measure.py luma --rect X,Y,W,H FILE
      Mean brightness of a region per frame: min, max and the largest frame-to-frame step.

  rc_measure.py tone --freq HZ [--freq HZ ...] [--series SECONDS] FILE
      Level of the given frequencies in the audio (peak 43 ms window, dBFS); with --series,
      also the peak level in every interval of that length, and the overall level.
"""

import argparse
import array
import glob
import json
import math
import os
import re
import shutil
import statistics
import subprocess
import sys

VIDEO_TIMESCALE = 60000
RATE = 48000
FRAME_MS = 1000.0 / 60.0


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


def run(args):
    return subprocess.run(args, capture_output=True, check=False)


def probe(ffprobe, path):
    out = run([ffprobe, "-v", "error", "-show_streams", "-show_format", "-of", "json", path])
    if out.returncode != 0:
        raise RuntimeError(out.stderr.decode("utf-8", "replace"))
    return json.loads(out.stdout)


def packet_times(ffprobe, path, stream):
    """(pts, duration) of every packet of a stream, in stream time-base units, sorted by pts."""
    out = run(
        [ffprobe, "-v", "error", "-select_streams", stream, "-show_entries",
         "packet=pts,duration", "-of", "csv=p=0", path]
    )
    rows = []
    for line in out.stdout.decode().split():
        parts = line.split(",")
        if parts[0] not in ("", "N/A"):
            rows.append((int(parts[0]), int(parts[1]) if len(parts) > 1 and parts[1].isdigit() else 0))
    rows.sort()
    return rows


def stats(values):
    if not values:
        return "n=0"
    sd = statistics.pstdev(values) if len(values) > 1 else 0.0
    return (f"n={len(values)} mean={statistics.fmean(values):+.2f} "
            f"median={statistics.median(values):+.2f} sd={sd:.2f} "
            f"min={min(values):+.2f} max={max(values):+.2f}")


# ----- check -------------------------------------------------------------------------------


def check(args):
    ffprobe, ffmpeg = tool("ffprobe", args.ffmpeg_dir), tool("ffmpeg", args.ffmpeg_dir)
    bad = 0
    for path in args.files:
        if "*" in path and not os.path.exists(path):
            continue  # a shell pattern that matched nothing
        problems = []
        try:
            info = probe(ffprobe, path)
        except RuntimeError as error:
            print(f"{path}\n  UNREADABLE: {str(error).strip()}")
            bad += 1
            continue
        video = [s for s in info["streams"] if s["codec_type"] == "video"]
        audio = [s for s in info["streams"] if s["codec_type"] == "audio"]
        line = [f"format={float(info['format']['duration']):.3f}s"]
        if len(video) != 1:
            problems.append(f"{len(video)} video streams")
        for v in video:
            scale = int(v["time_base"].split("/")[1])
            packets = packet_times(ffprobe, path, "v:0")
            deltas = [b[0] - a[0] for a, b in zip(packets, packets[1:])]
            frame = scale // 60
            gaps = [d for d in deltas if d != frame]
            span = (packets[-1][0] - packets[0][0] + frame) / scale if packets else 0.0
            line.append(
                f"video={v['codec_name']} {v['width']}x{v['height']} {v.get('pix_fmt')} "
                f"r={v['r_frame_rate']} avg={v['avg_frame_rate']} frames={len(packets)} "
                f"span={span:.3f}s gaps={len(gaps)}"
                + (f" (largest {max(gaps) / scale * 1000:.1f} ms)" if gaps else "")
                + f" colour={v.get('color_range')}/{v.get('color_space')}/"
                f"{v.get('color_transfer')}/{v.get('color_primaries')}"
            )
            if v["codec_name"] != "av1" or (v["width"], v["height"]) != (2560, 1440):
                problems.append("not 2560x1440 AV1")
            if v["r_frame_rate"] != "60/1":
                problems.append(f"frame rate {v['r_frame_rate']}")
            if (v.get("color_range"), v.get("color_space"), v.get("color_transfer"),
                    v.get("color_primaries")) != ("tv", "bt709", "bt709", "bt709"):
                problems.append("colour tags")
            if packets and packets[0][0] != 0:
                problems.append(f"video starts at {packets[0][0]}")
        for a in audio:
            packets = packet_times(ffprobe, path, "a:0")
            holes = sum(1 for x, y in zip(packets, packets[1:]) if y[0] - x[0] != 1024)
            span = (packets[-1][0] - packets[0][0] + 1024) / RATE if packets else 0.0
            line.append(
                f"audio={a['codec_name']} {a['sample_rate']} Hz {a['channels']} ch "
                f"packets={len(packets)} span={span:.3f}s holes={holes}"
            )
            if a["codec_name"] != "aac" or a["sample_rate"] != "48000" or a["channels"] != 2:
                problems.append("not 48 kHz stereo AAC")
            if holes:
                problems.append(f"{holes} audio holes")
        if not audio:
            line.append("audio=none")
        decode = run([ffmpeg, "-v", "error", "-i", path, "-f", "null", "-"])
        errors = decode.stderr.decode("utf-8", "replace").strip()
        if decode.returncode != 0 or errors:
            problems.append("decode: " + (errors.splitlines()[0] if errors else "failed"))
        print(path)
        print("  " + "\n  ".join(line))
        print("  " + ("OK" if not problems else "PROBLEMS: " + "; ".join(problems)))
        bad += bool(problems)
    return 1 if bad else 0


# ----- sync --------------------------------------------------------------------------------


def parse_source(path):
    """The av_source log: window rectangle, click and flash times by index."""
    rect, clicks, flashes = None, {}, {}
    with open(path, encoding="utf-8", errors="replace") as source:
        for line in source:
            fields = dict(re.findall(r"(\w+)=(-?\d+)", line))
            if line.startswith("WINDOW"):
                rect = tuple(int(fields[k]) for k in "xywh")
            elif line.startswith("CLICK"):
                clicks[int(fields["n"])] = int(fields["qpc"])
            elif line.startswith("FLASH"):
                flashes[int(fields["n"])] = (int(fields["paint_qpc"]), int(fields["composed_qpc"]))
    if rect is None:
        sys.exit(f"{path}: no WINDOW line")
    return rect, clicks, flashes


def parse_log(path):
    """From the engine log: per output file name, the timeline and the first video timestamp."""
    files = {}
    timeline = None
    recordings = {}
    with open(path, encoding="utf-8", errors="replace") as log:
        for line in log:
            line = line.rstrip("\n")
            if "engine timeline" in line:
                m = re.search(r"epoch_qpc=(-?\d+) lag_ticks=(-?\d+)", line)
                timeline = (int(m.group(1)), int(m.group(2)))
            elif "clip saved" in line:
                m = re.search(r"first_video_pts=(?:Some\()?(-?\d+)\)? last_video_pts=(-?\d+) path=(.*)$", line)
                if m:
                    files[os.path.basename(m.group(3))] = dict(
                        timeline=timeline, first=int(m.group(1)), cut=int(m.group(2)), kind="clip")
            elif "recording started" in line:
                m = re.search(r"id=(\d+)(?: \w+=\S+)* path=(.*)$", line)
                if m:
                    recordings[int(m.group(1))] = os.path.basename(m.group(2))
            elif "recording: first frame written" in line:
                m = re.search(r"id=(\d+) first_video_pts=(-?\d+)", line)
                if m and int(m.group(1)) in recordings:
                    files[recordings[int(m.group(1))]] = dict(
                        timeline=timeline, first=int(m.group(2)), cut=None, kind="recording")
    return files


def parse_events(path):
    """Key press time of every clip, by file name (clips finish in the order they were asked)."""
    presses, saved = [], []
    with open(path, encoding="utf-8", errors="replace") as events:
        for line in events:
            m = re.match(r"CMD t=\S+ qpc=(\d+) clip\s*$", line)
            if m:
                presses.append(int(m.group(1)))
            m = re.match(r"EVENT t=\S+ qpc=\d+ clip duration_ms=\d+ path=(.*)$", line.rstrip("\n"))
            if m:
                saved.append(os.path.basename(m.group(1)))
    return dict(zip(saved, presses))


def region_luma(ffmpeg, path, rect, inset=8):
    x, y, w, h = rect
    crop = f"crop={w - 2 * inset}:{h - 2 * inset}:{x + inset}:{y + inset},scale=1:1:flags=area,format=gray"
    out = run([ffmpeg, "-v", "error", "-i", path, "-map", "0:v:0", "-vf", crop,
               "-fps_mode", "passthrough", "-f", "rawvideo", "-"])
    if out.returncode != 0:
        raise RuntimeError(out.stderr.decode("utf-8", "replace"))
    return out.stdout


def decode_audio(ffmpeg, path):
    out = run([ffmpeg, "-v", "error", "-i", path, "-map", "0:a:0", "-ac", "1", "-ar", str(RATE),
               "-af", "aresample=async=1:first_pts=0", "-f", "s16le", "-"])
    if out.returncode != 0:
        raise RuntimeError(out.stderr.decode("utf-8", "replace"))
    samples = array.array("h")
    samples.frombytes(out.stdout[: len(out.stdout) // 2 * 2])
    return samples


def find_click(samples, expected_s, window_s=0.03):
    """Time of the impulse near `expected_s`.

    Other programs may be making sounds while a test runs, so when several impulses of
    similar height are in the window, the one nearest to the expected time is taken.
    """
    lo = max(0, int((expected_s - window_s) * RATE))
    hi = min(len(samples), int((expected_s + window_s) * RATE))
    if hi - lo < RATE // 100:
        return None
    window = [abs(v) for v in samples[lo:hi]]
    peak = max(window)
    floor = statistics.median(window)
    if peak < 200 or peak < 6 * max(floor, 1):
        return None
    expected = expected_s * RATE - lo
    nearest = min((i for i, v in enumerate(window) if v >= 0.6 * peak),
                  key=lambda i: abs(i - expected))
    # The top of that impulse, not its first sample over the bar.
    top = max(range(max(nearest - 24, 0), min(nearest + 24, len(window))), key=window.__getitem__)
    return (lo + top) / RATE


def sync(args):
    ffprobe, ffmpeg = tool("ffprobe", args.ffmpeg_dir), tool("ffmpeg", args.ffmpeg_dir)
    rect, clicks, flashes = parse_source(args.source)
    ox, oy = (int(v) for v in args.capture_origin.split(","))
    rect = tuple(int(round(v * args.capture_scale))
                 for v in (rect[0] - ox, rect[1] - oy, rect[2], rect[3]))
    log = parse_log(args.log)
    presses = parse_events(args.events) if args.events else {}
    status = 0
    for path in args.files:
        name = os.path.basename(path)
        meta = log.get(name)
        if meta is None or meta["timeline"] is None:
            print(f"{path}\n  not found in {args.log}")
            status = 1
            continue
        epoch, lag = meta["timeline"]
        origin = meta["first"] / VIDEO_TIMESCALE

        def file_time(qpc):
            return (qpc - epoch + lag) / 1e7 - origin

        video_packets = packet_times(ffprobe, path, "v:0")
        scale = int(probe(ffprobe, path)["streams"][0]["time_base"].split("/")[1])
        pts = [p[0] / scale for p in video_packets]
        luma = region_luma(ffmpeg, path, rect)
        if len(luma) != len(pts):
            print(f"{path}\n  {len(luma)} decoded frames but {len(pts)} packets")
            status = 1
            continue
        threshold = (min(luma) + max(luma)) / 2
        onsets = [pts[i] for i in range(1, len(luma)) if luma[i] >= threshold > luma[i - 1]]
        samples = decode_audio(ffmpeg, path)
        duration = pts[-1] + 1 / 60 if pts else 0.0

        rows = []
        for n in sorted(set(clicks) & set(flashes)):
            flash_at, click_at = file_time(flashes[n][1]), file_time(clicks[n])
            if not (0.2 < flash_at < duration - 0.3 and 0.2 < click_at < duration - 0.3):
                continue
            seen = [t for t in onsets if flash_at - 0.05 <= t <= flash_at + 0.12]
            heard = find_click(samples, click_at)
            if not seen or heard is None:
                rows.append((n, flash_at, None, "no flash" if not seen else "no click"))
                continue
            rows.append((n, flash_at, (seen[0] - flash_at) * 1e3, (heard - click_at) * 1e3))

        found = [r for r in rows if r[2] is not None]
        print(path)
        print(f"  {meta['kind']}, {duration:.2f} s, luma {min(luma)}..{max(luma)}, "
              f"{len(onsets)} flashes in the picture, {len(found)}/{len(rows)} pairs measured")
        if len(found) != len(rows):
            missing = [f"{r[0]} ({r[3]})" for r in rows if r[2] is None]
            print(f"  MISSING pairs: {', '.join(missing[:20])}")
            status = 1

        def report(label, part):
            video, audio = [r[2] for r in part], [r[3] for r in part]
            both = [v - a for v, a in zip(video, audio)]
            print(f"  {label}")
            print(f"    video ms: {stats(video)}")
            print(f"    audio ms: {stats(audio)}")
            print(f"    sync  ms: {stats(both)}")

        if found:
            report("all", found)
            if duration > 240:
                report("first 60 s", [r for r in found if r[1] < 60])
                report("last 60 s", [r for r in found if r[1] > duration - 60])
        if args.verbose:
            for n, at, video, audio in rows:
                if video is None:
                    print(f"    n={n} t={at:.3f} missing")
                else:
                    print(f"    n={n} t={at:.3f} video={video:+.2f} audio={audio:+.2f} "
                          f"sync={video - audio:+.2f}")

        if name in presses:
            press = file_time(presses[name])
            audio_end = len(samples) / RATE
            print(f"  clip end: key press at {press:.4f} s; last frame starts "
                  f"{(press - pts[-1]) * 1e3:+.2f} ms before it (expected 0..{FRAME_MS:.1f}); "
                  f"video ends {(duration - press) * 1e3:+.2f} ms after it, "
                  f"audio ends {(audio_end - press) * 1e3:+.2f} ms after it")
            late = [t for t in onsets if t > press]
            if late:
                print(f"  PROBLEM: {len(late)} flashes after the key press are in the clip")
                status = 1
    return status


# ----- luma --------------------------------------------------------------------------------


def luma(args):
    ffmpeg = tool("ffmpeg", args.ffmpeg_dir)
    rect = tuple(int(v) for v in args.rect.split(","))
    for path in args.files:
        values = region_luma(ffmpeg, path, rect, inset=0)
        steps = [abs(b - a) for a, b in zip(values, values[1:])]
        biggest = max(steps) if steps else 0
        at = steps.index(biggest) + 1 if steps else 0
        print(f"{path}\n  frames={len(values)} min={min(values)} max={max(values)} "
              f"largest_step={biggest} at frame {at} ({at / 60:.3f} s)")
        if args.verbose:
            print("  " + " ".join(str(v) for v in values))
    return 0


# ----- tone --------------------------------------------------------------------------------


def goertzel(window, freq):
    """Amplitude (0..32768) of `freq` in `window`."""
    w = 2 * math.pi * freq / RATE
    coeff = 2 * math.cos(w)
    s1 = s2 = 0.0
    for value in window:
        s1, s2 = value + coeff * s1 - s2, s1
    power = s1 * s1 + s2 * s2 - coeff * s1 * s2
    return 2 * math.sqrt(max(power, 0.0)) / len(window)


def tone(args):
    ffmpeg = tool("ffmpeg", args.ffmpeg_dir)
    size, hop = 2048, 1024
    for path in args.files:
        samples = decode_audio(ffmpeg, path)
        print(f"{path}\n  {len(samples) / RATE:.2f} s of audio")
        def db(level):
            return 20 * math.log10(max(level, 1e-3) / 32768)

        for freq in args.freq:
            levels = [(start, goertzel(samples[start:start + size], freq))
                      for start in range(0, max(len(samples) - size, 0), hop)]
            best_at, best = max(levels, key=lambda item: item[1], default=(0, 0.0))
            print(f"  {freq:8.1f} Hz: peak {db(best):6.1f} dBFS at {best_at / RATE:.2f} s")
            if args.series:
                step = int(args.series * RATE)
                row = []
                for begin in range(0, len(samples), step):
                    part = [level for start, level in levels if begin <= start < begin + step]
                    row.append(f"{db(max(part, default=0.0)):.0f}")
                print("    per interval: " + " ".join(row))
        if args.series:
            step = int(args.series * RATE)
            row = []
            for begin in range(0, len(samples), step):
                part = samples[begin:begin + step]
                rms = math.sqrt(sum(v * v for v in part) / max(len(part), 1))
                row.append(f"{db(rms):.0f}")
            print("  overall RMS per interval: " + " ".join(row))
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--ffmpeg-dir")
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("check")
    p.add_argument("files", nargs="+")
    p.set_defaults(run=check)
    p = sub.add_parser("sync")
    p.add_argument("--source", required=True)
    p.add_argument("--log", required=True)
    p.add_argument("--events")
    p.add_argument("--capture-origin", default="0,0")
    p.add_argument("--capture-scale", type=float, default=1.0)
    p.add_argument("--verbose", action="store_true")
    p.add_argument("files", nargs="+")
    p.set_defaults(run=sync)
    p = sub.add_parser("luma")
    p.add_argument("--rect", required=True)
    p.add_argument("--verbose", action="store_true")
    p.add_argument("files", nargs="+")
    p.set_defaults(run=luma)
    p = sub.add_parser("tone")
    p.add_argument("--freq", type=float, action="append", required=True)
    p.add_argument("--series", type=float)
    p.add_argument("files", nargs="+")
    p.set_defaults(run=tone)
    args = parser.parse_args()
    sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    sys.exit(args.run(args))


if __name__ == "__main__":
    main()
