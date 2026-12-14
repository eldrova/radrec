//! The AV1 encoder: textures in, `rc_core::Packet`s out.

pub(crate) mod drain;

use std::collections::VecDeque;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rc_core::{Packet, SyncPoint, Track, VideoCodec, VideoTrackConfig};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, ID3D11Device, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

use crate::config::{Av1EncoderConfig, Required, Setting};
use crate::error::{AmfResult, Error};
use crate::ffi::objects::{
    DeviceProtection, create_nv12_texture, device_removed_reason, protect_device, texture_desc,
};
use crate::ffi::observer::{SurfaceCounts, SurfaceTracker};
use crate::ffi::ptr::AmfPtr;
use crate::ffi::sys::{self, ComponentVtbl, ContextVtbl, DataVtbl, RawResult};
use crate::ffi::variant::PropertyValue;
use crate::obu::{SequenceHeaderStart, TemporalUnitInfo, sequence_header_obu};
use crate::props;
use crate::runtime::AmfRuntime;

/// Most packets [`Av1Encoder::submit`] will park while making room in the
/// encoder before it reports that the caller is not polling.
pub(crate) const MAX_PENDING_PACKETS: usize = 256;

/// How long [`Av1Encoder::finish`] waits without receiving a packet before
/// it declares the encoder stalled.
pub(crate) const FINISH_STALL_TIMEOUT: Duration = Duration::from_secs(3);

/// How long the encoder may refuse input while producing no output before
/// [`Av1Encoder::submit`] reports it as stalled instead of overloaded.
pub(crate) const STALL_TIMEOUT: Duration = Duration::from_secs(3);

/// Pause between attempts while the encoder has nothing to give or take.
pub(crate) const RETRY_INTERVAL: Duration = Duration::from_millis(1);

/// What kind of frame to encode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameType {
    /// Let the encoder decide (a key frame every GOP, inter frames between).
    Auto,
    /// Encode this frame as a key frame with a sequence header.
    ForceKey,
}

/// Counters kept by the encoder since it was created.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EncoderStats {
    /// Frames the encoder accepted.
    pub frames_submitted: u64,
    /// Packets handed out or queued for `poll`.
    pub packets_produced: u64,
    /// Packets that are sync points.
    pub key_frames_produced: u64,
    /// `SubmitInput` calls answered with `AMF_INPUT_FULL`.
    pub input_full_events: u64,
    /// Frames that met `AMF_INPUT_FULL` at least once but were accepted.
    pub frames_delayed: u64,
    /// Frames rejected with [`Error::Overloaded`].
    pub frames_overloaded: u64,
    /// Total time `submit` spent waiting on `AMF_INPUT_FULL`.
    pub input_full_wait: Duration,
    /// Packets where AMF's reported frame type and the bitstream disagreed
    /// about being a key frame. The bitstream wins.
    pub frame_type_mismatches: u64,
    /// Key-frame packets whose in-band sequence header differs from
    /// [`Av1Encoder::sequence_header`]. Expected to stay 0.
    pub sequence_header_mismatches: u64,
}

/// The AMF objects of one encoding session, AV1 or H.264. Both are `Some`
/// from creation until [`Session::close`].
/// Sets `settings` on a new encoder component. Returns the names of the optional ones this
/// runtime refused; a refused required one fails.
pub(crate) fn apply_settings(
    component: &AmfPtr<ComponentVtbl>,
    settings: Vec<Setting>,
) -> Result<Vec<&'static str>, Error> {
    let mut ignored = Vec::new();
    for setting in settings {
        match (
            component.set_property(setting.prop, &setting.value),
            setting.required,
        ) {
            (Ok(()), _) => {}
            (Err(error), Required::Yes) => return Err(error),
            (Err(error), Required::No) => {
                tracing::debug!(%error, "optional encoder setting ignored");
                ignored.push(setting.prop.name);
            }
        }
    }
    Ok(ignored)
}

pub(crate) struct Session {
    pub(crate) component: Option<AmfPtr<ComponentVtbl>>,
    pub(crate) context: Option<AmfPtr<ContextVtbl>>,
}

impl Session {
    pub(crate) fn component(&self) -> Result<&AmfPtr<ComponentVtbl>, Error> {
        self.component
            .as_ref()
            .ok_or(Error::Finished("the encoder component"))
    }

    pub(crate) fn context(&self) -> Result<&AmfPtr<ContextVtbl>, Error> {
        self.context
            .as_ref()
            .ok_or(Error::Finished("the encoder context"))
    }

    /// Tears the session down in the order AMF's samples use: flush,
    /// terminate and release the component, then terminate and release the
    /// context. AMF destroys the input surfaces it still holds somewhere in
    /// here. Does nothing the second time.
    pub(crate) fn close(&mut self) {
        if let Some(component) = self.component.take() {
            // Flush discards frames still queued, so Terminate does not have
            // to encode them first.
            let flush = component.flush();
            let terminate = component.terminate();
            if terminate != sys::AMF_OK {
                tracing::warn!(
                    flush = %AmfResult(flush),
                    terminate = %AmfResult(terminate),
                    "AMF encoder did not terminate cleanly"
                );
            }
        }
        if let Some(context) = self.context.take() {
            let terminate = context.terminate();
            if terminate != sys::AMF_OK {
                tracing::warn!(
                    result = %AmfResult(terminate),
                    "AMF context did not terminate cleanly"
                );
            }
        }
    }
}

impl Drop for Session {
    /// For a session that never became an encoder (creation failed half
    /// way). An encoder closes its session itself, in [`Av1Encoder`]'s
    /// `Drop`.
    fn drop(&mut self) {
        self.close();
    }
}

/// A hardware AV1 encoder session.
///
/// # Use
///
/// Call [`submit`](Self::submit) once per frame, then [`poll`](Self::poll)
/// until it returns `None`. The encoder is asynchronous: the packet for a
/// frame appears some calls after its `submit` (see the crate documentation
/// for measured delays). At the end call [`finish`](Self::finish) to get the
/// frames still inside. Dropping the encoder at any point is safe and
/// discards whatever it still holds.
///
/// The encoder is `Send` and must be used from one thread at a time.
///
/// # Keep-alive guards
///
/// Every guard passed to [`submit`](Self::submit) is dropped on the thread
/// that calls the encoder, never inside AMF: during the call in which AMF
/// lets go of the frame's texture or, if AMF does that on a thread of its
/// own, at the start of the next `submit`, `poll` or `finish`, and at the
/// latest when the encoder is dropped. A panic in a guard's `Drop` is
/// caught, logged as an error and otherwise ignored.
///
/// # Side effect on the device
///
/// [`new`](Self::new) turns on `ID3D11Multithread` protection for the
/// device, because AMF uses the device from its own threads.
pub struct Av1Encoder {
    // Teardown order is set by `Drop for Av1Encoder`, not by field order.
    session: Session,
    tracker: SurfaceTracker,
    /// Asked for its removed reason when a call fails.
    device: ID3D11Device,
    config: Av1EncoderConfig,
    sequence_header: Arc<[u8]>,
    pending: VecDeque<Packet>,
    ignored_settings: Vec<&'static str>,
    last_submitted: Option<u64>,
    last_produced: Option<u64>,
    frame_duration_100ns: i64,
    finished: bool,
    end_of_stream: bool,
    /// When the encoder last showed it is alive: produced a packet, or took
    /// a frame while it held none.
    progress_at: Instant,
    stats: EncoderStats,
}

impl Av1Encoder {
    /// Creates and initialises an encoder on `device`.
    ///
    /// Fails with [`Error::InvalidConfig`] before touching AMF if the
    /// configuration is inconsistent, with [`Error::Property`] if the
    /// driver rejects a setting the configuration asks for, and with
    /// [`Error::DeviceLost`] if creation fails because `device` has been
    /// removed.
    ///
    /// This encodes one blank frame on a throwaway session first, to learn
    /// the sequence header the stream will carry: the `Av1ExtraData` AMF
    /// offers after `Init` is a shorter header without timing information
    /// and colour description, not the one it then writes in front of every
    /// key frame.
    pub fn new(
        runtime: &AmfRuntime,
        device: &ID3D11Device,
        config: &Av1EncoderConfig,
    ) -> Result<Self, Error> {
        config.validate()?;
        Self::create(runtime, device, config)
            .map_err(|error| error.or_device_lost(|| device_removed_reason(device)))
    }

    fn create(
        runtime: &AmfRuntime,
        device: &ID3D11Device,
        config: &Av1EncoderConfig,
    ) -> Result<Self, Error> {
        if protect_device(device)? == DeviceProtection::TurnedOn {
            tracing::debug!("enabled ID3D11Multithread protection on the encoder's device");
        }

        let sequence_header = Self::learn_sequence_header(runtime, device, config)?;
        let encoder = Self::open(runtime, device, config, sequence_header)?;
        tracing::info!(
            width = config.width,
            height = config.height,
            sequence_header_bytes = encoder.sequence_header.len(),
            "AV1 encoder initialised"
        );
        Ok(encoder)
    }

    /// Encodes one blank frame with `config` on a session of its own and
    /// returns the sequence header OBU of the resulting key frame.
    fn learn_sequence_header(
        runtime: &AmfRuntime,
        device: &ID3D11Device,
        config: &Av1EncoderConfig,
    ) -> Result<Arc<[u8]>, Error> {
        // An empty header: the probe has nothing to compare its output to.
        let mut probe = Self::open(runtime, device, config, Arc::from([]))?;
        let texture = create_nv12_texture(device, config.width, config.height)?;
        probe.submit(&texture, 0, FrameType::Auto, Box::new(()))?;
        let packets = probe.finish()?;
        let first = packets.first().ok_or(Error::UnexpectedOutput(
            "the probe frame produced no packet",
        ))?;
        let header = sequence_header_obu(&first.data)?.ok_or(Error::UnexpectedOutput(
            "the first packet carries no sequence header",
        ))?;
        // The frame-header reader in `obu` assumes a normal (not reduced
        // still picture) sequence header; confirm it once.
        if SequenceHeaderStart::parse(header)?.reduced_still_picture_header {
            return Err(Error::UnexpectedOutput(
                "encoder produced a reduced still-picture sequence header",
            ));
        }
        Ok(Arc::from(header))
    }

    /// Creates the AMF context and component and initialises them.
    /// `sequence_header` is what key-frame packets are checked against;
    /// empty skips the check.
    fn open(
        runtime: &AmfRuntime,
        device: &ID3D11Device,
        config: &Av1EncoderConfig,
        sequence_header: Arc<[u8]>,
    ) -> Result<Self, Error> {
        let mut session = Session {
            component: None,
            context: Some(runtime.create_context(device)?),
        };
        let component = runtime.create_av1_encoder(session.context()?)?;
        let component = session.component.insert(component);

        let ignored_settings = apply_settings(component, config.settings())?;

        let dimension = |value: u32| {
            i32::try_from(value).map_err(|_| Error::InvalidConfig("dimension out of range"))
        };
        component.init(
            sys::AMF_SURFACE_NV12,
            dimension(config.width)?,
            dimension(config.height)?,
        )?;

        Ok(Self {
            session,
            tracker: SurfaceTracker::default(),
            device: device.clone(),
            config: config.clone(),
            sequence_header,
            pending: VecDeque::with_capacity(16),
            ignored_settings,
            last_submitted: None,
            last_produced: None,
            frame_duration_100ns: config.frame_duration_100ns(),
            finished: false,
            end_of_stream: false,
            progress_at: Instant::now(),
            stats: EncoderStats::default(),
        })
    }

    /// The configuration the encoder was created with.
    #[must_use]
    pub fn config(&self) -> &Av1EncoderConfig {
        &self.config
    }

    /// The AV1 sequence header OBU of this stream, with its OBU header and
    /// size field: byte for byte what every key-frame packet carries after
    /// its temporal delimiter.
    #[must_use]
    pub fn sequence_header(&self) -> Arc<[u8]> {
        Arc::clone(&self.sequence_header)
    }

    /// The track description a muxer needs for this encoder's output.
    #[must_use]
    pub fn video_track_config(&self) -> VideoTrackConfig {
        VideoTrackConfig {
            width: self.config.width,
            height: self.config.height,
            timescale: self.config.timescale(),
            frame_duration: self.config.frame_duration(),
            codec: VideoCodec::Av1 {
                sequence_header: self.sequence_header(),
            },
            color: self.config.color,
        }
    }

    /// Counters since creation.
    #[must_use]
    pub fn stats(&self) -> EncoderStats {
        self.stats
    }

    /// How many input surfaces AMF has taken and given back. The difference
    /// is the number of textures it holds right now. Their keep-alive guards
    /// are dropped on the calling thread: see [`Av1Encoder`].
    #[must_use]
    pub fn surface_counts(&self) -> SurfaceCounts {
        self.tracker.counts()
    }

    /// Optional settings the installed runtime did not accept. None of them
    /// is something the configuration explicitly asked for; those fail
    /// [`new`](Self::new) instead.
    #[must_use]
    pub fn ignored_settings(&self) -> &[&'static str] {
        &self.ignored_settings
    }

    /// Every property of the initialised encoder with its effective value,
    /// for logging what a run actually used.
    pub fn effective_properties(&self) -> Result<Vec<(String, PropertyValue)>, Error> {
        Ok(self.session.component()?.properties())
    }

    /// The `Av1ExtraData` property as AMF reports it right now, for
    /// diagnostics. It is a sequence header without timing information and
    /// colour description, so it is *not* what the stream carries; use
    /// [`sequence_header`](Self::sequence_header) for muxing.
    pub fn amf_extra_data(&self) -> Result<Vec<u8>, Error> {
        Ok(self
            .session
            .component()?
            .get_property(props::AV1_EXTRA_DATA)
            .map_err(|result| Error::amf("GetProperty(Av1ExtraData)", result))?
            .interface()
            .ok_or(Error::UnexpectedOutput("Av1ExtraData holds no buffer"))?
            .to_buffer()?
            .bytes()?
            .to_vec())
    }

    /// Submits one frame.
    ///
    /// `texture` must be an NV12 texture of the configured size on the
    /// encoder's device, not an array slice, and (when pre-analysis is on)
    /// created with `D3D11_BIND_SHADER_RESOURCE`. AMF reads it after this
    /// call returns, so its contents must not change until `keep_alive` is
    /// dropped.
    ///
    /// `keep_alive` is dropped once AMF has released the texture, always on
    /// the thread calling this encoder and never inside an AMF call (see
    /// [`Av1Encoder`]). If the frame was never handed to AMF, or AMF refused
    /// it ([`Error::Overloaded`]), the guard is dropped before this function
    /// returns. If `SubmitInput` itself fails, AMF may have kept a reference
    /// to the texture; the guard is then dropped when AMF lets go, at the
    /// latest when the encoder is dropped, which that error calls for anyway.
    ///
    /// The same texture may be submitted again for later frame indexes while
    /// earlier submissions are still inside the encoder: every call wraps it
    /// in its own AMF surface with its own guard.
    ///
    /// `frame_index` must be greater than that of the previous accepted
    /// frame. The packet for this frame gets `pts = frame_index * duration`.
    ///
    /// # Errors
    ///
    /// [`Error::Overloaded`] if the encoder kept answering `AMF_INPUT_FULL`
    /// for [`Av1EncoderConfig::input_full_timeout`]: the frame was not taken,
    /// the encoder is still usable and the same or a later frame index may be
    /// submitted next. Any other error means the encoder should be dropped;
    /// [`Error::DeviceLost`] means the device must be rebuilt as well.
    pub fn submit(
        &mut self,
        texture: &ID3D11Texture2D,
        frame_index: u64,
        frame_type: FrameType,
        keep_alive: Box<dyn Send>,
    ) -> Result<(), Error> {
        self.tracker.release_parked();
        let result = self.submit_frame(texture, frame_index, frame_type, keep_alive);
        // A frame AMF did not take has given its surface back by now, which
        // parked its guard: release it before reporting the failure.
        self.tracker.release_parked();
        result.map_err(|error| self.diagnose(error))
    }

    /// Checks that frame `frame_index` in `texture` may be submitted now.
    fn check_submission(&self, texture: &ID3D11Texture2D, frame_index: u64) -> Result<i64, Error> {
        if self.finished {
            return Err(Error::Finished("submit"));
        }
        if let Some(previous) = self.last_submitted
            && frame_index <= previous
        {
            return Err(Error::FrameIndexNotIncreasing {
                previous,
                got: frame_index,
            });
        }
        self.check_texture(texture)?;
        i64::try_from(frame_index).map_err(|_| Error::InvalidTexture("frame index exceeds i64"))
    }

    fn submit_frame(
        &mut self,
        texture: &ID3D11Texture2D,
        frame_index: u64,
        frame_type: FrameType,
        keep_alive: Box<dyn Send>,
    ) -> Result<(), Error> {
        let checked = self
            .check_submission(texture, frame_index)
            .and_then(|index| Ok((index, self.session.context()?)));
        let (index, context) = match checked {
            Ok(checked) => checked,
            Err(error) => {
                self.tracker.discard(keep_alive);
                return Err(error);
            }
        };

        // From here on `keep_alive` belongs to the surface: when AMF
        // destroys the surface (which dropping it on any error path below
        // makes it do) the guard is parked for `submit` to release.
        let surface = self.tracker.wrap(context, texture, keep_alive)?;
        surface.set_pts(self.config.pts_100ns(frame_index));
        surface.set_duration(self.frame_duration_100ns);
        surface.set_property(props::FRAME_INDEX, &PropertyValue::Int64(index))?;
        if frame_type == FrameType::ForceKey {
            surface.set_property(
                props::AV1_FORCE_FRAME_TYPE,
                &PropertyValue::Int64(props::AV1_FORCE_FRAME_TYPE_KEY),
            )?;
        }

        // Timed from before the first attempt: with pre-analysis in a failed
        // state `SubmitInput` itself can block for about two seconds, and
        // such a call must count against the timeout.
        let started = Instant::now();
        let mut input_was_full = false;
        loop {
            let result = self.session.component()?.submit_input(&surface);
            match result {
                sys::AMF_OK | sys::AMF_NEED_MORE_INPUT => break,
                sys::AMF_INPUT_FULL => {
                    self.stats.input_full_events += 1;
                    input_was_full = true;
                    // The encoder frees an input slot when output is taken
                    // from it, so pull one packet and try again at once.
                    if self.pending.len() >= MAX_PENDING_PACKETS {
                        return Err(Error::OutputBacklog {
                            pending: self.pending.len(),
                        });
                    }
                    if self.pull_output()? {
                        continue;
                    }
                    let waited = started.elapsed();
                    if waited >= self.config.input_full_timeout {
                        self.stats.input_full_wait += waited;
                        let silent_for = self.progress_at.elapsed();
                        if silent_for >= STALL_TIMEOUT {
                            return Err(Error::Stalled {
                                silent_for,
                                frames_inside: self.frames_inside(),
                            });
                        }
                        self.stats.frames_overloaded += 1;
                        return Err(Error::Overloaded {
                            frame_index,
                            waited,
                        });
                    }
                    thread::sleep(RETRY_INTERVAL);
                }
                other => return Err(Error::amf("AMFComponent::SubmitInput", other)),
            }
        }
        if input_was_full {
            self.stats.frames_delayed += 1;
            self.stats.input_full_wait += started.elapsed();
        }
        if self.frames_inside() == 0 {
            self.progress_at = Instant::now();
        }
        self.last_submitted = Some(frame_index);
        self.stats.frames_submitted += 1;
        Ok(())
    }

    /// Returns the next encoded packet if one is ready. Never blocks.
    ///
    /// Each packet is one AV1 temporal unit; see the crate documentation for
    /// the exact byte layout.
    ///
    /// After a failed [`finish`](Self::finish) this still returns, one by
    /// one, the packets that had been received before the failure.
    pub fn poll(&mut self) -> Result<Option<Packet>, Error> {
        self.tracker.release_parked();
        if self.pending.is_empty() && !self.end_of_stream {
            self.pull_output().map_err(|error| self.diagnose(error))?;
        }
        Ok(self.pending.pop_front())
    }

    /// Ends the stream: tells the encoder no more input is coming and returns
    /// every packet still inside it, in order. Afterwards only dropping the
    /// encoder is useful.
    ///
    /// Blocks until the encoder has emitted its last frame, which takes as
    /// long as encoding the frames still queued (a few frames' worth; with
    /// lookahead, the lookahead depth). Fails with [`Error::DrainTimeout`]
    /// if the encoder stops producing output before reaching the end.
    ///
    /// No packet is lost when this fails: the ones received up to then stay
    /// queued, so call [`poll`](Self::poll) until it returns `None` or an
    /// error to collect them.
    pub fn finish(&mut self) -> Result<Vec<Packet>, Error> {
        if self.finished {
            return Err(Error::Finished("finish"));
        }
        self.finished = true;
        self.tracker.release_parked();
        drain::finish(self, FINISH_STALL_TIMEOUT).map_err(|error| self.diagnose(error))
    }

    /// Reports a failure as [`Error::DeviceLost`] if the device turns out
    /// to have been removed.
    fn diagnose(&self, error: Error) -> Error {
        error.or_device_lost(|| device_removed_reason(&self.device))
    }

    /// Frames accepted whose packets have not come out of AMF yet.
    fn frames_inside(&self) -> u64 {
        self.stats
            .frames_submitted
            .saturating_sub(self.stats.packets_produced)
    }

    fn check_texture(&self, texture: &ID3D11Texture2D) -> Result<(), Error> {
        let desc = texture_desc(texture);
        if desc.Format != DXGI_FORMAT_NV12 {
            return Err(Error::InvalidTexture("format is not NV12"));
        }
        if desc.Width != self.config.width || desc.Height != self.config.height {
            return Err(Error::InvalidTexture(
                "size differs from the configured size",
            ));
        }
        if desc.ArraySize != 1 {
            // AMF issue #631: array slices stall the encoder silently.
            return Err(Error::InvalidTexture("texture arrays are not supported"));
        }
        if desc.SampleDesc.Count != 1 {
            return Err(Error::InvalidTexture(
                "multisampled textures are not supported",
            ));
        }
        let shader_resource = D3D11_BIND_SHADER_RESOURCE.0.cast_unsigned();
        if self.config.pre_analysis.is_some() && desc.BindFlags & shader_resource == 0 {
            // AMF issue #631: pre-analysis samples the input; without this
            // flag the encoder stalls silently instead of failing.
            return Err(Error::InvalidTexture(
                "pre-analysis needs D3D11_BIND_SHADER_RESOURCE on input textures",
            ));
        }
        Ok(())
    }

    /// Asks the encoder for one output buffer and queues it as a packet.
    /// Returns whether a packet was queued.
    fn pull_output(&mut self) -> Result<bool, Error> {
        let (result, data) = self.session.component()?.query_output();
        // AMF lets go of a frame's input surface as it hands over the
        // frame's packet (measured), so this is where most guards come back.
        self.tracker.release_parked();
        match result {
            sys::AMF_OK | sys::AMF_REPEAT | sys::AMF_NEED_MORE_INPUT => {}
            sys::AMF_EOF => self.end_of_stream = true,
            other => return Err(Error::amf("AMFComponent::QueryOutput", other)),
        }
        let Some(data) = data else {
            return Ok(false);
        };
        let packet = self.packet_from(&data)?;
        self.pending.push_back(packet);
        Ok(true)
    }

    fn packet_from(&mut self, data: &AmfPtr<DataVtbl>) -> Result<Packet, Error> {
        let buffer = data.to_buffer()?;
        let bytes = buffer.bytes()?;

        let frame_index = match buffer.property_value(props::FRAME_INDEX) {
            Some(PropertyValue::Int64(index)) => u64::try_from(index).ok(),
            _ => None,
        }
        .ok_or(Error::UnexpectedOutput(
            "output buffer does not carry the frame index of its input",
        ))?;
        if let Some(previous) = self.last_produced
            && frame_index <= previous
        {
            return Err(Error::UnexpectedOutput(
                "encoder output is not in presentation order",
            ));
        }
        self.last_produced = Some(frame_index);

        let info = TemporalUnitInfo::inspect(bytes)?;
        if !info.is_one_temporal_unit() {
            return Err(Error::UnexpectedOutput(
                "output buffer is not exactly one temporal unit",
            ));
        }
        let key = info.is_random_access_point();
        if key
            && !self.sequence_header.is_empty()
            && sequence_header_obu(bytes)? != Some(&*self.sequence_header)
        {
            if self.stats.sequence_header_mismatches == 0 {
                tracing::warn!("in-band sequence header differs from the one announced");
            }
            self.stats.sequence_header_mismatches += 1;
        }
        let amf_says_key = buffer.property_value(props::AV1_OUTPUT_FRAME_TYPE)
            == Some(PropertyValue::Int64(props::AV1_OUTPUT_FRAME_TYPE_KEY));
        if key != amf_says_key {
            self.stats.frame_type_mismatches += 1;
        }

        let duration = self.config.frame_duration();
        let pts = i64::try_from(u128::from(frame_index) * u128::from(duration))
            .map_err(|_| Error::UnexpectedOutput("timestamp overflows i64"))?;
        self.stats.packets_produced += 1;
        self.progress_at = Instant::now();
        if key {
            self.stats.key_frames_produced += 1;
        }
        Ok(Packet {
            track: Track::Video,
            pts,
            dts: pts,
            duration,
            sync: if key { SyncPoint::Yes } else { SyncPoint::No },
            data: Arc::from(bytes),
        })
    }
}

impl drain::Drain for Av1Encoder {
    fn request_drain(&mut self) -> Result<RawResult, Error> {
        Ok(self.session.component()?.drain())
    }

    fn pull_output(&mut self) -> Result<bool, Error> {
        Av1Encoder::pull_output(self)
    }

    /// `AMF_EOF` normally says so, but with pre-analysis on an encoder that
    /// holds no frames never reports it, so an empty encoder is drained too.
    fn is_drained(&self) -> bool {
        self.end_of_stream || self.frames_inside() == 0
    }

    fn pending(&mut self) -> &mut VecDeque<Packet> {
        &mut self.pending
    }
}

impl Drop for Av1Encoder {
    /// Tears the encoder down in a fixed order, so that every keep-alive
    /// guard is released on this thread before the encoder is gone.
    fn drop(&mut self) {
        // 1. Guards of surfaces AMF has already destroyed.
        self.tracker.release_parked();
        // 2. Terminate the component, then the context. AMF destroys the
        //    surfaces it still holds inside these calls, which parks their
        //    guards.
        self.session.close();
        // 3. Release those guards and stop collecting.
        let surfaces = self.tracker.close();
        if surfaces.outstanding() > 0 {
            // Each such surface keeps its texture (a slot of the caller's
            // pool) referenced. The guard is still released if AMF ever
            // lets go, on a thread of its own (see `ffi::observer`).
            tracing::warn!(
                outstanding = surfaces.outstanding(),
                wrapped = surfaces.wrapped,
                frames_submitted = self.stats.frames_submitted,
                packets_produced = self.stats.packets_produced,
                "AMF still holds input surfaces after the encoder was terminated; \
                 their textures stay referenced"
            );
        }
    }
}

impl core::fmt::Debug for Av1Encoder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Av1Encoder")
            .field("config", &self.config)
            .field("stats", &self.stats)
            .field("surfaces", &self.tracker.counts())
            .field("guard_panics", &self.tracker.guard_panics())
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pipeline moves the encoder to its own thread.
    #[test]
    fn encoder_is_send() {
        fn assert_send<T: Send>() {}
        assert_send::<Av1Encoder>();
    }
}
