# RadREC (repository: radrec)

Start here: `HANDOFF.md` (local, not in git) for the current state and next steps.

A minimal Windows 11 screen recorder with an always-on replay buffer, written in Rust for one specific machine. It is not a general-purpose tool and must not grow into one.

## Fixed target

- GPU: AMD Radeon RX 9070 XT (RDNA 4, VCN 5.0), driver Adrenalin 26.8.1, AMF runtime `amfrt64.dll`
- CPU: Ryzen 7 9800X3D, 64 GB RAM, Windows 11 build 26300
- Primary monitor (`\\.\DISPLAY1`): 2560x1440, 320 Hz, VRR, at (0,0). This is the one that is recorded. HDR is never used.
- A second monitor (`\\.\DISPLAY2`) sits to the right at x=2560..4607, y=0..1151 (2048x1152).

## Testing on this machine

The user works on the primary monitor while agents test. Every window a test opens goes on the second monitor: nothing fullscreen, topmost or focus-stealing on the primary. Show test windows without activating them unless the test needs a foreground window, and keep tests that need foreground or synthetic key presses short. Tests that need their own window to appear in the captured picture capture the second monitor by setting `RC_CAPTURE_MONITOR=\\.\DISPLAY2`. Test sounds stay quiet and short.
- Output is always 2560x1440, constant 60 fps, AV1 8-bit 4:2:0, BT.709 limited range, plus one stereo AAC-LC 48 kHz track.
- No microphone capture, ever.
- Priorities, in order: cost the running game as little frame rate as possible; best quality per bit; simplicity.

## Behaviour

- Tray application. Replay buffer is on whenever the app runs; a hotkey saves the last N seconds (N is a setting). Another hotkey starts/stops a normal recording.
- Audio: if a game is running, record only that game's audio. Otherwise record all system audio. The switch happens live without interrupting the replay buffer.
- Video: Windows.Graphics.Capture of the monitor. No DLL injection or hooks into games (anti-cheat safety).

## Crates

| Crate | Role |
|---|---|
| `rc-core` | Shared packet/track types and the timeline contract. Read its crate docs first. |
| `rc-amf` | Hand-written FFI to AMF, the AV1 encoder wrapper, and the H.264 encoder of the compressor's copy for X |
| `rc-capture` | D3D11 device, monitor capture, 60 fps pacing, BGRA to NV12 |
| `rc-audio` | Process loopback capture (game / system), mixer, AAC encoder |
| `rc-detect` | Game detection |
| `rc-mux` | MP4 writers |
| `rc-replay` | In-memory replay buffer and clip extraction |
| `rc-app` | The binary: tray, hotkeys, settings, pipeline wiring |

AMF SDK headers (v1.5.3) are vendored for reference in `third_party/amf/include`.

## Commands

`cargo` is not on PATH in fresh shells. In PowerShell start with:

```powershell
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
```

- Check one crate: `cargo clippy -p <crate> --all-targets -- -D warnings`
- Test one crate: `cargo test -p <crate>`
- Format: `cargo fmt -p <crate>`
- Static audit: `ohmyrust audit --cwd . --json` (never run `ohmyrust install`, `ohmyrust mcp` or `ohmyrust fix --apply`). It also scans `out\` and `target\`; only findings under `crates/` count.
- Test hooks exist only with `--features rc-app/diagnostics` (from the workspace root) or `-p rc-app --features diagnostics`: the `--headless` mode, the stub engine (`RC_ENGINE=stub`), fault injection, the windowless compressor (`--compress --run SRC DST [recommended|smallest|x|x1440|x720]`, result in `DST.txt`; `x`, `x1440` and `x720` make the H.264 copies for X Premium, for X Premium at 1440p and for other X accounts), and the environment overrides `RC_DATA_DIR`, `RC_CAPTURE_MONITOR`, `RC_NOTICE_AT`, `RC_SETTINGS_AT`, `RC_EDITOR_AT`, `RC_COMPRESS_AT`, `RC_FEEDBACK` (compressor tests also: `RC_COMPRESS_START=<level, x, x1440 or x720>`, `RC_COMPRESS_CANCEL_AT=<fraction>`, `RC_COMPRESS_Q=i,p,b`, `RC_COMPRESS_FPS=<n, 0 = unpaced>`). The default build has none of them; only `RC_LOG` works there. Check and test `rc-app` in both configurations.
- Long tests that the normal run skips: `cargo test -p rc-mux --release -- --ignored large thirty` (two 4.4 GB files, a thirty-hour timeline; about two minutes).
- FFmpeg/ffprobe (verification only, never a dependency of the app): `C:\Users\Home\AppData\Local\Microsoft\WinGet\Packages\Gyan.FFmpeg_Microsoft.Winget.Source_8wekyb3d8bbwe\ffmpeg-9.1-full_build\bin\`
- Test output (recordings, dumps) goes in `out\` at the repo root, which is git-ignored.
- Setup program (Inno Setup 6, installed per user): `& "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe" installer\radrec.iss` after a release build; writes `out\release\RadREC-Setup-<version>.exe` (version read from the exe), the file attached to a GitHub release.

## Code rules

These come from the ohmyrust skill and are enforced by the workspace lints.

- No `.unwrap()`, `.expect()`, `panic!` or unchecked indexing outside tests. Propagate errors with `?`.
- Library crates expose one `Error` enum built with `thiserror`. Only `rc-app` may use `anyhow`.
- Every `unsafe` block has a `// SAFETY:` comment stating the invariant that makes it sound. FFI-heavy crates opt in with `#![expect(unsafe_code, reason = "...")]` at the crate root.
- Suppress a lint only with `#[expect(..., reason = "...")]`, never a bare `#[allow]`.
- No `bool` function parameters; use a two-variant enum.
- No silent lossy `as` casts; use `TryFrom`/`try_into` or justify with `#[expect]`.
- Log with `tracing`, never `println!` in library code.
- No async runtime. This is a threaded real-time pipeline; use plain threads and channels.
- Hot paths (per-frame, per-audio-packet) must not allocate per call where a reusable buffer works, and must never block on disk I/O.
- COM/WinRT objects are released by `windows` crate smart pointers; do not hand-roll `Release`.

## When several agents work at once

- Edit only your own crate directory. Do not edit the root `Cargo.toml`, `rc-core`, or another crate; report what you need changed instead.
- Add dependencies in your crate's `Cargo.toml`. Use `windows = { workspace = true, features = [...] }` so every crate shares one `windows` version.
- Build with `-p <your crate>`; other crates may be mid-edit. The build directory is shared, so "Blocking waiting for file lock" is normal.
- Do not commit. The orchestrator commits.
