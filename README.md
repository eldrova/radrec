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
  (574 Mbit/s, more than RAW now uses) with a full 4 GB replay buffer and a recording on top:
  about 1 % whatever the level, with no frame skipped by the encoder.
- **Best picture for the smallest file at 1440p60.** AV1 at constant quality instead of constant
  bitrate: easy scenes cost almost nothing, hard scenes get the bits they need. The recommended
  level averages about **12.5 Mbit/s (48 MB per 30-second clip) at VMAF 92**. For the picture
  first there are Ultra (VMAF 99), Extreme (99.7) and RAW (99.97).
- **Almost no CPU.** About 3 % of one CPU core while recording a moving picture, about 1.5 % on a
  still screen, and about 130 MB of memory besides the replay buffer.
- **Safe with anti-cheat.** The screen is captured through Windows' own capture interface. No DLL
  injection, no hooks into the game, no administrator rights.
- **A lossless editor is built in.** Cut a clip to the part you want without exporting: nothing
  is re-encoded, so the result has exactly the quality of the original and is saved at once. See
  [RadREC Editor](#radrec-editor).
- **Game sound only.** While a game runs, only that game's sound is recorded, not your music,
  browser or voice chat. Without a game, all system sound is. The switch happens live.

All numbers were measured on one machine: Radeon RX 9070 XT, Ryzen 7 9800X3D, Windows 11,
Adrenalin 26.8.1. Bitrates and quality come from Cyberpunk 2077's built-in benchmark; fast games
such as racing titles need about twice the bitrate for the same quality level.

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
  opens the editor, the latest clip, the videos folder, the screenshots folder and the settings.
- **No microphone, no webcam, no streaming.** RadREC records the game and its sound.

| Quality | Average bitrate | 30-second clip | VMAF |
|---|---|---|---|
| Low | about 9 Mbit/s | 34 MB | 88.3 |
| Medium (default) | about 12.5 Mbit/s | 48 MB | 92.3 |
| High | about 21 Mbit/s | 78 MB | 96.6 |
| Ultra | about 38 Mbit/s | 142 MB | 99.1 |
| Extreme | about 70 Mbit/s | 263 MB | 99.7 |
| RAW | about 210 Mbit/s | 790 MB | 99.97 |

VMAF against a near-lossless reference of the same benchmark; RAW against the uncompressed
frames. Extreme and RAW are for short, picture-first clips: at RAW one minute is about 1.6 GB, and
the settings warn about the size and about what fits in the replay buffer's memory limit. RAW
stops at the highest bit rate that still plays back at 60 fps in ordinary players.

## RadREC Editor

<p align="center">
  <img src="docs/editor.png" width="760" alt="RadREC Editor">
</p>

The editor does one job: it cuts a clip or recording down to the part you want, **without
exporting**. Other editors decode the video and compress it again, which takes time and loses
quality every time. RadREC Editor copies the selected part of the file as it is. The result is
bit for bit the same picture and sound as the original, and saving is a file copy, not an export.

How the cut points work:

- **The start can be placed on any full second.** Compressed video is a chain: most frames only
  describe what changed since the frame before, and only a key frame can be decoded on its own. A
  file that is not re-encoded must therefore begin with a key frame. RadREC writes a key frame
  exactly once a second, so the start of a cut snaps to one-second steps, at most half a second
  from where you point.
- **The end can be any frame.** Nothing after the end is needed, so the cut ends exactly where
  you put it.

The selection is saved as a new clip; the original file is never changed. The editor opens files
made by RadREC.

| Key | Action |
|---|---|
| `Space` | Play or pause |
| `R` / `T` | Go to the start / end of the selection |
| `Z` | Start the selection here (nearest key frame) |
| `C` | End the selection here |
| `Left` / `Right` | One frame back or forward |
| `Home` / `End` | Start or end of the selection |
| `Ctrl+S` | Save the selection as a new clip |
| `Ctrl+L` | Open the latest clip |
| `Ctrl+O` | Play the last saved clip in the default player |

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
| `rc-amf` | Hand-written FFI to AMF and the AV1 encoder wrapper |
| `rc-capture` | D3D11 device, monitor capture, 60 fps pacing, BGRA to NV12 |
| `rc-audio` | Process loopback capture (game or system), mixer, AAC encoder |
| `rc-detect` | Game detection |
| `rc-mux` | MP4 writers |
| `rc-replay` | In-memory replay buffer and clip extraction |
| `rc-app` | The application: tray, hotkeys, settings, editor, pipeline wiring |

## Notes

RadREC is an independent project. It is not affiliated with, sponsored by or endorsed by AMD.
AMD, Radeon and the AMD logo are trademarks of Advanced Micro Devices, Inc. The AMF SDK headers in
`third_party/amf` are AMD's and are included under their own licence (`third_party/amf/LICENSE.txt`).
