//! AMD AMF runtime bindings and the AV1 hardware encoder wrapper.
//!
//! (A second, small wrapper, [`H264Encoder`], makes H.264 for copies meant
//! for services that take no AV1. The recorder never creates it; everything
//! below is about AV1.)
//!
//! NV12 Direct3D 11 textures go in, [`rc_core::Packet`]s holding AV1 come
//! out. The crate loads `amfrt64.dll` at run time (it ships with the Radeon
//! driver) and talks to it through hand-written bindings of AMF's C ABI.
//!
//! ```text
//! let runtime = AmfRuntime::load()?;
//! let mut encoder = Av1Encoder::new(&runtime, &device, &Av1EncoderConfig::default())?;
//! let track = encoder.video_track_config();          // for the muxer
//! loop {
//!     match encoder.submit(&texture, frame_index, FrameType::Auto, keep_alive) {
//!         Ok(()) => {}
//!         Err(error) if error.is_overloaded() => { /* frame dropped, carry on */ }
//!         Err(error) => return Err(error),            // encoder is broken
//!     }
//!     while let Some(packet) = encoder.poll()? { /* mux */ }
//! }
//! match encoder.finish() {
//!     Ok(packets) => { /* mux */ }
//!     // What was received before the failure is still there.
//!     Err(_) => while let Ok(Some(packet)) = encoder.poll() { /* mux */ }
//! }
//! ```
//!
//! An error for which [`Error::is_device_lost`] is true means the Direct3D
//! device is gone as well: rebuild it before creating the next encoder.
//!
//! Everything below marked *measured* was observed on a Radeon RX 9070 XT
//! (AMF runtime 1.5.2, 2560x1440 at 60 fps, 8-bit) with the `amf_encode`
//! example; other drivers and GPUs may differ, and the encoder checks the
//! properties it relies on at run time.
//!
//! # What a packet contains (measured)
//!
//! Every packet is exactly one AV1 temporal unit in the low-overhead
//! bitstream format (the format MP4 `av01` samples and IVF frames use):
//!
//! * It starts with a temporal delimiter OBU (`12 00`). MP4 muxers usually
//!   strip it; decoders accept it either way.
//! * Every OBU has `obu_has_size_field = 1`. There is no Annex B length
//!   prefix and no start code.
//! * A key-frame packet is `TD, SEQUENCE_HEADER, FRAME`. The sequence header
//!   is in-band on every key frame (scheduled, forced or inserted on a scene
//!   change) and on no other packet, and it is byte for byte
//!   [`Av1Encoder::sequence_header`]. Its size field is a two-byte LEB128
//!   (`0a 98 00` + 24 bytes), which is legal but not minimal.
//! * An inter-frame packet is `TD, FRAME`.
//! * With B-frames a packet may hold more than one frame: `TD, FRAME(hidden),
//!   FRAME(shown)` when a forward reference is coded ahead of the frame it is
//!   shown after, and `TD, FRAME_HEADER(show_existing_frame)` (7 bytes) when
//!   that reference is finally shown. Packets still come out in presentation
//!   order, one shown frame each, so `pts == dts` always and no reordering is
//!   visible to the muxer.
//! * `sync` is [`rc_core::SyncPoint::Yes`] only if the packet starts with a
//!   shown key frame and carries the sequence header, judged from the bytes
//!   and cross-checked against AMF's `Av1OutputFrameType`.
//!
//! The sequence header signals the configured colour description and a
//! fixed frame rate. `Av1ExtraData`, which AMF offers as the stream's header
//! straight after `Init`, is *not* that header: it lacks the timing and
//! colour fields until the first frame has been encoded. That is why
//! [`Av1Encoder::new`] encodes one blank frame on a throwaway session.
//!
//! # Key frames (measured)
//!
//! A key frame is produced every `gop_length` encoded frames. A forced key
//! frame lands exactly on the frame it was requested for, in every mode, and
//! restarts the GOP count. With pre-analysis on, scene change detection
//! (default on, see [`PreAnalysis::scene_change_detection`]) inserts a key
//! frame at a cut and also restarts the count. A frame rejected as
//! overloaded is not counted.
//!
//! # Output delay (measured, Quality preset, paced at 60 fps)
//!
//! Frames submitted after frame *n* before the packet for *n* can be polled;
//! AMF holds that many input textures plus one, and as many keep-alive
//! guards are alive:
//!
//! | Mode | Delay in frames | Milliseconds |
//! |---|---|---|
//! | default (no pre-analysis, no B-frames) | 0 | 5 to 8 |
//! | 2 B-frames | 1 to 4 | 33 to 75 |
//! | pre-analysis, no lookahead | 1 | 24 to 35 |
//! | pre-analysis, lookahead 8 | 8 | 141 to 149 |
//! | lookahead 8, 2 B-frames, adaptive mini-GOP | 9 to 12 | 157 to 211 |
//! | lookahead 30, 3 B-frames | 31 to 35 | 526 to 585 |
//!
//! When the caller submits faster than the encoder works, AMF's input queue
//! of 16 frames fills as well, so AMF holds the delay above plus 17 textures
//! in the worst case.
//!
//! A guard outlives AMF's hold on its texture only until the encoder's next
//! call (see "Input textures"). *Measured*, AMF releases a texture inside
//! the `poll` that returns its packet, so the guard is dropped in that same
//! call and the numbers above are also the numbers of guards. Were AMF to
//! release on a thread of its own, the guards it released since the
//! encoder's last call would still be alive. Their number never exceeds
//! what AMF held at that call plus the frame being submitted: delay + 2
//! guards in normal running and delay + 18 when overloaded. That is also
//! the most textures a capture pool has in use, the one being filled for
//! the next frame included (it is the one about to be submitted).
//!
//! # Speed (measured, as fast as possible)
//!
//! The Quality preset runs at about 180 fps, three times real time, with or
//! without B-frames and pre-analysis; Balanced reaches 495 fps and Speed
//! 570 fps. The High Quality preset reaches only 58 fps, which is below real
//! time, as is anything combined with it. High-quality VBR drops Quality to
//! 105 fps and temporal plus perceptual AQ to 143 fps. All sessions on the
//! GPU share the one hardware encoder, so another recorder running at the
//! same time takes its share out of these figures.
//!
//! Without pre-analysis the work is done by the video codec engine alone.
//! Pre-analysis adds load on the 3D engine (8 to 11 % of an otherwise idle
//! GPU), which is the engine a game renders on.
//!
//! # When the encoder cannot keep up
//!
//! [`Av1Encoder::submit`] never waits unboundedly. On `AMF_INPUT_FULL` it
//! moves finished packets into an internal queue (returned by later
//! [`poll`](Av1Encoder::poll) calls) and retries for at most
//! [`Av1EncoderConfig::input_full_timeout`], then fails with
//! [`Error::Overloaded`]: the frame is dropped, its guard released before
//! `submit` returns, and the encoder stays usable (*measured*: the High Quality preset paced at 60 fps
//! drops about 4 % of frames this way and keeps running). If input is
//! refused while no packet has come out for three seconds the error is
//! [`Error::Stalled`] instead, which like every other error means the
//! encoder must be torn down.
//!
//! # Input textures
//!
//! NV12, the configured size, not an array slice, on the encoder's device.
//! With pre-analysis they also need `D3D11_BIND_SHADER_RESOURCE`; `submit`
//! checks all of this, because (*measured*) a texture without that flag
//! makes pre-analysis fail on an AMF thread while `SubmitInput` blocks for
//! two seconds per frame and no output ever appears.
//!
//! The encoder does not copy the texture. AMF reads it some time after
//! `submit` returns, so its contents must stay untouched until the
//! `keep_alive` guard passed with it is dropped. AMF says when it is done
//! with a texture by destroying the surface that wraps it; *measured*, that
//! is when the frame's packet is handed over (see the delay table), never
//! earlier, and inside the encoder's own `poll`, `finish` or drop.
//!
//! The guard is never dropped from inside AMF. AMF's notification only
//! parks it, and the encoder drops parked guards on the thread that calls
//! it: right after each of its own AMF calls, at the start of `submit`,
//! `poll` and `finish`, and when it is dropped. A guard's `Drop` therefore
//! runs on the caller's thread with no AMF or encoder lock held and may
//! block or take the caller's locks. If it panics, the panic is caught and
//! logged as an error; it does not reach AMF or the caller.
//!
//! The same texture may be submitted for several consecutive frame indexes
//! (a repeated frame). Each call wraps it in a new AMF surface with its own
//! guard and frame index, the texture is simply referenced more than once,
//! and it must stay untouched until *all* its guards are gone; a guard that
//! holds an `Arc` of the pool slot does exactly that. *Measured*: repeats
//! encode to 50 to 120 byte packets.
//!
//! # Ending
//!
//! [`Av1Encoder::finish`] drains: it returns the packets of every frame
//! still inside (*measured* 10 to 170 ms). If it fails (the encoder stops
//! giving output for three seconds, or an AMF call fails) the packets it
//! had received are kept and [`Av1Encoder::poll`] returns them.
//!
//! Dropping the encoder without finishing, at any point, flushes and
//! terminates it (*measured* at most 112 ms) and releases every guard, on
//! the dropping thread. With pre-analysis one input surface stays referenced
//! by AMF after `finish` until the encoder is dropped. If AMF still holds a
//! surface once the encoder is terminated (not seen in any test) a warning
//! is logged, because each one keeps a texture of the caller's pool
//! referenced; its guard is released on a helper thread if AMF lets go
//! later.
//!
//! # Side effects
//!
//! Creating an encoder turns on `ID3D11Multithread` protection for the
//! device (AMF does so itself in `InitDX11`), because AMF uses the immediate
//! context from its own threads. Code that shares the device and issues
//! multi-call sequences on the immediate context should bracket them with
//! `ID3D11Multithread::Enter` / `Leave`. With pre-analysis on, the runtime
//! loads ONNX Runtime into the process (about 350 MiB of private memory
//! that stays for the life of the process) and writes its start-up log
//! lines to the process's standard output.
#![expect(
    unsafe_code,
    reason = "this crate is the FFI boundary to amfrt64.dll; unsafe is confined to the `ffi` and `runtime` modules"
)]

mod caps;
mod config;
mod encoder;
mod error;
mod ffi;
mod h264;
pub mod obu;
mod props;
mod runtime;

pub use caps::{Acceleration, Av1Capabilities, IoCapabilities};
pub use config::{
    AqMode, Av1EncoderConfig, BFrames, CaqStrength, FrameRate, HeaderInsertion, LatencyMode,
    PerceptualAq, PreAnalysis, QualityPreset, RateControl, TemporalAq, Usage,
};
pub use encoder::{Av1Encoder, EncoderStats, FrameType};
pub use error::{AmfResult, Error};
pub use ffi::objects::PropertyDescription;
pub use ffi::observer::SurfaceCounts;
pub use ffi::variant::PropertyValue;
pub use h264::{H264Encoder, H264EncoderConfig};
pub use runtime::{AmfRuntime, AmfVersion, TraceLevel};
