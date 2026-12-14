<p align="center">
  <img src="crates/rc-app/assets/radrec.png" width="112" alt="RadREC logo">
</p>

<h1 align="center">RadREC</h1>

<p align="center">
  <b>Instant replay and screen recording built for one thing only:<br>
  AMD Radeon RX 9000 series · 1440p · 60 fps · AV1</b>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/AMD-Radeon%20RX%209000%20series-ED1C24?logo=amd&logoColor=white" alt="AMD Radeon RX 9000 series">
  <img src="https://img.shields.io/badge/Windows-11-0078D4?logo=windows11&logoColor=white" alt="Windows 11">
  <img src="https://img.shields.io/badge/Video-AV1%201440p60-C8102E" alt="AV1 1440p60">
  <img src="https://img.shields.io/badge/Made%20with-Rust-000000?logo=rust&logoColor=white" alt="Made with Rust">
  <a href="https://github.com/eldrova/radrec/releases/latest"><img src="https://img.shields.io/github/v/release/eldrova/radrec?color=C8102E&label=release" alt="Latest release"></a>
</p>

<p align="center">
  <a href="https://github.com/eldrova/radrec/releases/latest">
    <img src="https://img.shields.io/badge/Download-RadREC%20Setup-C8102E?style=for-the-badge&logo=windows11&logoColor=white" alt="Download the RadREC setup">
  </a>
</p>

> [!IMPORTANT]
> **RadREC works only on AMD Radeon RX 9000 series graphics cards.** It is not a general-purpose
> recorder and will not record on other AMD generations, NVIDIA or Intel. See
> [Supported hardware](#supported-hardware).

## Why RadREC

- **Built for one GPU family, so nothing is left to tune.** RadREC talks to the AV1 hardware
  encoder of the Radeon RX 9000 series directly, through AMD's own AMF interface, and uses AV1
  B-frames, which only this generation's media engine has. Every encoder setting is fixed and was
  chosen by measurement on an RX 9070 XT. There is no bitrate, preset or codec to get wrong.
- **Your game keeps its frame rate.** The video is compressed by the Radeon's dedicated media
  engine, a hardware block separate from the one that renders your game. RadREC never runs
  encoder analysis on the rendering side; the only work done there is one colour conversion per
  frame. Measured in the Cyberpunk 2077 benchmark (1440p, ray tracing, FSR 4 Quality, no frame
  cap) with the replay buffer running: **93.95 → 93.14 fps, under 1 %**. Repeated with every
  level: off 94.2 fps, Medium 93.2, Extreme 93.4, and 93.4 at the encoder's lowest-loss setting
  (574 Mbit/s, eight times what Extreme averages) with a full 4 GB replay buffer and a recording
  on top:
  about 1 % whatever the level, with no frame skipped by the encoder.
- **Best picture for the smallest file at 1440p60.** AV1 at constant quality instead of constant
  bitrate: easy scenes cost almost nothing, hard scenes get the bits they need. The recommended
  level averages about **12.5 Mbit/s (48 MB per 30-second clip) at VMAF 92**. For the picture
  first there are Ultra (VMAF 99) and Extreme (99.7).
- **Almost no CPU.** About 3 % of one CPU core while recording a moving picture, about 1.5 % on a
  still screen, and about 130 MB of memory besides the replay buffer.
- **Safe with anti-cheat.** The screen is captured through Windows' own capture interface. No DLL
  injection, no hooks into the game, no administrator rights.
- **A lossless editor is built in.** Cut a clip to the part you want, or keep several parts of a
  long video as one clip, without exporting: nothing is re-encoded, so the result has exactly
  the quality of the original and is saved at once. See [RadREC Editor](#radrec-editor).
- **A compressor is built in.** It makes a clip or recording smaller with almost no visible
  loss: a 252 MB clip recorded at Extreme became 178 MB at a VMAF of 99.5, or 132 MB at 99.2.
  See [RadREC Compressor](#radrec-compressor).
- **Game sound only.** While a game runs, only that game's sound is recorded, not your music,
  browser or voice chat. Without a game, all system sound is. The switch happens live.

All numbers were measured on one machine: Radeon RX 9070 XT, Ryzen 7 9800X3D, Windows 11,
Adrenalin 26.8.1. Bitrates and quality come from Cyberpunk 2077's built-in benchmark; fast games
such as racing titles can need up to four times the bitrate for the same quality level.

### How this differs from a general-purpose recorder

A general-purpose recorder has to run on every graphics card, so it ships cautious defaults and
leaves hundreds of settings to you. RadREC supports one GPU family and ships one configuration.
The AMD encoder itself is available to other programs too; what RadREC adds is the measured
tuning for 1440p60, a replay buffer that lives in memory as already-compressed video, automatic
game-only sound, and an editor that cuts its own files without re-encoding.

## Supported hardware

| Graphics card | Status |
|---|---|
| Radeon RX 9070 XT | Developed and tested on this card |
| Radeon RX 9070, RX 9070 GRE | The test card's closest relatives; expected to behave the same. Not tested |
| Radeon RX 9060 XT | Has an AV1 encoder. Not tested: RadREC needs AV1 B-frames, and recording will not start if the card does not offer them |
| Radeon RX 7000 series and older | Not supported (no AV1 B-frames; RX 6000 and older cannot encode AV1 at all) |
| NVIDIA, Intel | Not supported |

Also required:

- Windows 11 and a current AMD Adrenalin driver (tested with 26.8.1).
- The **primary monitor** is what gets recorded. The output is always 2560x1440 at 60 fps, so a
  2560x1440 primary monitor is recorded 1:1; other sizes are scaled to fit.
- SDR only. HDR is not supported.

## Install

1. Download `RadREC-Setup-<version>.exe` from the [latest release](https://github.com/eldrova/radrec/releases/latest)
   and run it. It installs for the current user and does not ask for administrator rights.
2. The installer is not code-signed, so Windows SmartScreen may show a warning: choose
   "More info", then "Run anyway".
3. On its first start RadREC shows a short welcome window: how clips, recordings and screenshots
   differ (each hotkey can be changed right there), whether it should start with Windows
   (recommended), and where your clips, recordings and screenshots go.
   The replay buffer is already on while it asks. After that RadREC lives in the notification
   area (system tray); click the tray icon to open the settings.

To remove it, use "Installed apps" in Windows Settings. The uninstaller removes the program, its
settings and its logs. Your clips, recordings and screenshots are never touched.

## What it does

<p align="center">
  <img src="docs/settings.png" width="420" alt="RadREC settings window">
</p>

- **Replay buffer**: always on while RadREC runs. Press the hotkey (default `Alt+F10`) and the
  last 15 seconds to 5 minutes (or a custom length) are saved as a clip. A memory limit (1 to
  16 GB, default 4 GB) caps the RAM it may use; the settings say when a clip length does not fit
  in it at the chosen quality.
- **Recording**: start and stop with a hotkey (default `Alt+F9`) or from the settings window,
  which counts down from 3 and gets out of the picture first. The replay buffer keeps running
  during a recording.
- **Screenshots**: a hotkey (default `Alt+F11`) saves the picture on screen as a lossless PNG at
  full resolution, copied from the frame RadREC already captures. Nothing extra runs until the
  key is pressed; the file is written on a low-priority thread. Screenshots go to their own
  folder (default `Pictures\RadREC Screenshots`), in `<game>\` or `Desktop`, or straight into
  the folder with the folder per game turned off.
- **Hotkeys you can change**: in the welcome window or the settings. A key another program
  already uses (for example Steam's screenshot key) gets a yellow warning but is allowed.
- **Files**: MP4 with AV1 video (2560x1440, 60 fps, 8-bit 4:2:0, BT.709) and one stereo AAC
  track at 48 kHz. Clips go to `Clips\<game>\`, recordings to `Recordings\<game>\`, and to
  `Desktop` when no game is running. With the folder per game turned off they go straight into
  `Clips\` and `Recordings\`.
- **Feedback that never ends up in the video**: a short sound in games and a small notice on the
  desktop when a clip is saved or a recording starts or stops. While recording, a reminder with
  the running time can appear every 15, 30 or 60 minutes. Notices are hidden from the capture.
  Pulling the sound volume to zero turns the sounds off.
- **Tray icon**: shows a green badge while a recording runs. Its menu saves a screenshot and
  opens the editor, the compressor, the latest clip in either, the videos folder, the
  screenshots folder and the settings.
- **No microphone, no webcam, no streaming.** RadREC records the game and its sound.

| Quality | Average bitrate | 30-second clip | VMAF |
|---|---|---|---|
| Low | about 9 Mbit/s | 34 MB | 88.3 |
| Medium (default) | about 12.5 Mbit/s | 48 MB | 92.3 |
| High | about 21 Mbit/s | 78 MB | 96.6 |
| Ultra | about 38 Mbit/s | 142 MB | 99.1 |
| Extreme | about 70 Mbit/s | 263 MB | 99.7 |

VMAF against a near-lossless reference of the same benchmark. The levels hold a quality, not a
bit rate: a fast game with fine detail needs several times the average. Ten seconds of a racing
game, encoded with Extreme's settings, came to 298 Mbit/s, about the most a software AV1 decoder
plays back at 60 fps (58 fps measured; hardware decoding 117). Extreme is for short,
picture-first clips, and the settings warn about its size. There is no level above it: one
existed for a day and made clips of 700 Mbit/s in that game, which froze in playback (35 fps in
a software decoder, 56 to 60 in hardware).

## RadREC Editor

<p align="center">
  <img src="docs/editor.png" width="760" alt="RadREC Editor">
</p>

The editor does one job: it cuts a clip or recording down to the part you want, or to several
parts joined into one clip, **without exporting**. Other editors decode the video and compress
it again, which takes time and loses quality every time. RadREC Editor copies the selected
parts of the file as they are. The result is bit for bit the same picture and sound as the
original, and saving is a file copy, not an export.

How the cut points work:

- **The start can be placed on any full second.** Compressed video is a chain: most frames only
  describe what changed since the frame before, and only a key frame can be decoded on its own. A
  file that is not re-encoded must therefore begin with a key frame. RadREC writes a key frame
  exactly once a second, so the start of a cut snaps to one-second steps, at most half a second
  from where you point.
- **The end can be any frame.** Nothing after the end is needed, so the cut ends exactly where
  you put it.
- **Several parts become one clip.** **Add part** (`A`) keeps another part of the video from
  the playhead on, five seconds long until you move its end; where the playhead is in a part
  already, the new one goes into the next free place. The left grip then puts a part anywhere
  that is free, also on the other side of another part, and the right grip sets its end.
  **Start here** behind the selected part starts a new one too, so `Z` and `C` alone pick one
  part after the other. A click selects a part, a click anywhere else (the picture, the
  timeline between the parts) selects none, `Delete` removes the selected one, and no part ever
  cuts into another. The new clip holds the parts one after the other, as many as you like.
- **A compressed copy has fewer places to start.** The compressor writes a key frame every five
  seconds, so in a compressed file a part starts on five-second steps, and the editor says so
  when it opens one. Cut the original clip, then compress.
- **Open latest** skips the copies for X, which are H.264 files the editor does not open. Every part starts on a key frame like a single cut. At
  each joint the sound is cut between two of its packets, so it stays within 11 milliseconds of
  the picture in every part, however many there are.
- **The recording date is kept.** The new clip carries the date and time its source was
  recorded, so a library that sorts by date keeps it next to the original.

What is kept is saved as a new clip; the original file is never changed. The editor opens files
made by RadREC.

| Key | Action |
|---|---|
| `Space` | Play or pause |
| `R` / `T` | Go to the start / end of the selected part |
| `Z` | Start a part here (nearest key frame); behind the selected part, a new one |
| `C` | End the part here |
| `A` | Keep another part from here on |
| `Delete` | Remove the selected part |
| `Left` / `Right` | One frame back or forward |
| `Home` / `End` | Start or end of the selected part |
| `Ctrl+S` | Save the kept parts as a new clip |
| `Ctrl+L` | Open the latest clip |
| `Ctrl+O` | Play the last saved clip in the default player |

## RadREC Compressor

<p align="center">
  <img src="docs/compressor.png" width="560" alt="RadREC Compressor">
</p>

The compressor makes a finished clip or recording smaller while keeping the picture almost
as it was. Record at Extreme so little is lost while you play, then compress what you want to
keep or share. It writes a new file next to the original, which is never changed.

| Level | 252 MB Extreme clip becomes | Smaller | VMAF (mean / worst 1 %) | PSNR |
|---|---|---|---|---|
| Recommended (default) | 178 MB | 29 % | 99.5 / 95.6 | 47.1 dB |
| Smallest | 132 MB | 47 % | 99.2 / 94.3 | 45.1 dB |

Measured on one clip: 30 seconds of an open-world driving game recorded at Extreme (66 Mbit/s),
each result compared with that clip. A file that would not get at least a tenth smaller is left
alone and nothing is saved. Larger files shrink more: a 1.81 GB clip of 293 Mbit/s, recorded by
an earlier version, became 411 MB at Recommended (VMAF 99.2) and 314 MB at Smallest (98.8).

General compression is for videos recorded at Extreme. A video recorded at a lower level has
nothing left to give without a loss that shows, so the compressor saves nothing for it. Tried on
real clips of a racing game: a High clip (272 MB) encoded again at Balanced's setting became
155 MB at a VMAF of 97.6 against the clip (worst 1 %: 91.0); a Balanced clip (97 MB) at its own
setting 79 MB at 98.7 (93.6). To get smaller files, record at a lower level instead.

- **Everything stays on the graphics card.** The video is decoded by the GPU and encoded again
  by the same AV1 hardware encoder the recorder uses, without a frame ever passing through main
  memory. The test clip took 52 seconds, about its own length.
- **Tuned for a finished file, not for a running game.** A key frame every five seconds instead
  of every second and pre-analysis with temporal adaptive quantisation, which the recorder
  leaves off because it costs the game frame rate, save about 7 % at equal quality.
- **Sound is copied bit for bit**, and every frame keeps its place in time.
- **It makes room for the recorder.** While RadREC's replay buffer or a recording runs, the
  compressor holds itself to 40 frames a second; measured that way the recorder lost no frame
  (unpaced it dropped 111 frames in 52 seconds). It still uses the graphics card, so run it when you are not
  in a game.
- **Trim first, then compress.** With a key frame every five seconds, the editor can start a
  cut of a compressed file only on five-second steps. The compressor reminds you before it
  starts, until you tick "Don't show this again".
- **No software encoder.** Measured on the same clip at equal quality, SVT-AV1 at preset 4
  needed 2 to 12 % fewer bits at half the speed, and at preset 2 a quarter fewer at an eighth
  of the speed. That did not justify a second encoder for an already very small loss.

Open it from the tray menu (**Open compressor**, **Compress last clip**) or from the settings
window. `Esc` cancels; a cancelled job leaves no file behind.

### Copies for X

X (Twitter) does not take AV1, and it compresses every upload again. Under **Compress For**,
next to **General** (the compressor above, the one for keeping a video and for YouTube), three
choices make a file to X's published limits instead of a smaller one: H.264 High at 60 fps
with the sound copied bit for bit.

| Compress For | For | Picture | Bit rate | Saved as | VMAF |
|---|---|---|---|---|---|
| X Premium | accounts with X Premium, which X plays at up to 1080p | at most 1920x1080 | about 18 Mbit/s | `name (x).mp4` | 98.7 |
| X Premium 1440p | the same accounts, to try 1440p on X | at most 2560x1440 | about 17 Mbit/s | `name (x 1440p).mp4` | 95.8 |
| X | all other accounts, which X plays at 720p | at most 1280x720 | about 12 Mbit/s | `name (x 720p).mp4` | 98.2 |

VMAF is the mean over a 30-second 1440p60 clip, against that clip scaled to the copy's size.
Each copy took 46 seconds beside the running recorder. A fast scene needs more than these bit
rates hold: two clips of a racing game came to 95.9 and 91.2 (1080p), 89.8 and 82.4 (1440p),
95.6 and 92.0 (720p). A copy can be made from a video of any quality level.

- **1440p for calm games, 1080p for fast ones.** X Premium keeps a 1440p upload at 1440p and
  60 fps, but re-encodes everything, and gives a fast clip the same bit rate at either size.
  Two clips were uploaded both ways in December 2026 and the files X plays back measured
  against the recordings, watched at 1440p. A calm clip (X: 8.1 Mbit/s at 1440p, 5.8 at 1080p)
  came out clearly better from the 1440p copy: VMAF 90.4 against 85.7. A racing clip (X: 10.7
  and 10.5 Mbit/s) was the same on average, 72.5 against 72.8, with worse worst moments from
  the 1440p copy (lowest percent of frames 50.0 against 54.1). Watched on a 1080p screen the
  two were level for the calm clip (92.4 and 92.3) and the 1080p copy a little ahead for the
  racing one (82.0 against 80.1). One upload of each: a sample, not a rule.
- **Under 25 Mbit/s**, the most X's help page says it takes. The copies are set to stay below
  it in every second; on four clips, calm and fast, the fullest second held 23.8 Mbit/s
  (1440p), 22.3 (1080p) and 15.7 (720p). The hardware encoder does not keep its limit exactly,
  so that is a measurement and not a guarantee.
- **Scaled and encoded on the graphics card**, by AMF's bicubic scaler and the Radeon's H.264
  hardware encoder.
- **No quality levels.** Recommended and Smallest belong to General; a copy for X is
  always made at the one setting above.
- **Only for X.** The copy is larger per pixel and less sharp than the AV1 file. The compressor
  says so before it starts, until you tick "Don't show this again": for keeping a video and
  for YouTube, use General.
- **The end of the line.** The editor and the compressor open only RadREC's AV1 files, so trim
  before you make the copy. Without Premium, X takes videos of up to 2 minutes 20 seconds; the
  compressor warns about a longer one.
- What X made of an X Premium copy from a Premium account in December 2026: it took the file
  and plays it as 1080p60 H.264 at about 10 Mbit/s, with every frame. X encodes every upload
  again, so what is seen there is below the copy: VMAF 81 against the original for a clip of a
  racing game whose copy had 94.

## How it works

```
Windows.Graphics.Capture (monitor) -> 60 fps pacing -> BGRA to NV12 on the GPU
    -> AMF AV1 encoder (Radeon media engine) -> replay buffer in RAM -> MP4
WASAPI process loopback (game or system) -> AAC-LC  ----------------^
```

- The encoder runs with the Quality preset, constant QP, two B-frames and a key frame every 60
  frames. In this mode the RX 9070 XT encodes 1440p at about 173 fps, almost three times real
  time, so recording never has to wait for the encoder.
- Pre-analysis is off on purpose: it would run on the engine the game renders on.
- The replay buffer holds compressed video in memory, not on disk: one minute at the default
  quality is about 95 MB. Saving a clip writes that memory to a file in a fraction of a second.
- Written in Rust with plain threads and channels, no async runtime. The per-frame path never
  waits for the disk.

## Known limits

- Only Radeon RX 9000 series cards, only the primary monitor, always 1440p60 SDR.
- Tested with DirectX 9, 11 and 12 games. Vulkan games are not tested yet. A few OpenGL games
  that cover the whole monitor bypass Windows' capture; RadREC warns when the picture stands
  still, and such games record fine in windowed mode.
- In exclusive full screen the on-screen notices cannot be seen; the sounds still play.

## Build from source

Requires the Rust toolchain (MSVC target) on Windows 11.

```powershell
cargo build --release -p rc-app            # target\release\RadREC.exe
ISCC.exe installer\radrec.iss              # out\release\RadREC-Setup-<version>.exe (Inno Setup 6)
```

| Crate | Role |
|---|---|
| `rc-core` | Shared packet and track types, the timeline contract |
| `rc-amf` | Hand-written FFI to AMF, the AV1 encoder wrapper, and the H.264 encoder of the compressor's copy for X |
| `rc-capture` | D3D11 device, monitor capture, 60 fps pacing, BGRA to NV12 |
| `rc-audio` | Process loopback capture (game or system), mixer, AAC encoder |
| `rc-detect` | Game detection |
| `rc-mux` | MP4 writers |
| `rc-replay` | In-memory replay buffer and clip extraction |
| `rc-app` | The application: tray, hotkeys, settings, editor, compressor, pipeline wiring |

## Notes

RadREC is an independent project. It is not affiliated with, sponsored by or endorsed by AMD.
AMD, Radeon and the AMD logo are trademarks of Advanced Micro Devices, Inc. The AMF SDK headers in
`third_party/amf` are AMD's and are included under their own licence (`third_party/amf/LICENSE.txt`).
