//! The H.264 encoder: textures in, `rc_core::Packet`s holding Annex B access
//! units out.
//!
//! It exists for one job: a copy of a finished file for a service that does
//! not take AV1. The recorder never creates it. It is used like
//! [`Av1Encoder`](crate::Av1Encoder) (`submit`, `poll`, `finish`), with the
//! same keep-alive guards and the same overload rule, and it shares that
//! encoder's session, surface tracking and end-of-stream loop.
//!
//! No B-frames are asked for, so packets come out in presentation order with
//! `pts == dts`. Every IDR picture carries its SPS and PPS in-band (header
//! insertion spacing equals the IDR period); a muxer takes them from the
//! first packet.
//!
//! The input may be larger than the encoded picture
//! ([`H264EncoderConfig::scale_from`]): AMF's video converter then scales
//! each frame on the graphics card (bicubic) before it is encoded. The
//! colours are not converted.

mod config;

use std::collections::VecDeque;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rc_core::{Packet, SyncPoint, Track};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

use crate::encoder::drain::{self, Drain};
use crate::encoder::{
    EncoderStats, FINISH_STALL_TIMEOUT, MAX_PENDING_PACKETS, RETRY_INTERVAL, STALL_TIMEOUT,
    Session, apply_settings,
};
use crate::error::Error;
use crate::ffi::objects::{DeviceProtection, device_removed_reason, protect_device, texture_desc};
use crate::ffi::observer::{SurfaceCounts, SurfaceTracker};
use crate::ffi::ptr::AmfPtr;
use crate::ffi::sys::{self, ComponentVtbl, DataVtbl, RawResult, SurfaceVtbl};
use crate::ffi::variant::PropertyValue;
use crate::props;
use crate::runtime::AmfRuntime;

pub use config::H264EncoderConfig;

/// NAL unit type of a coded slice of an IDR picture.
const NAL_IDR_SLICE: u8 = 5;

/// How long the scaler may take for one frame. It answers at once; this only
/// keeps a broken driver from hanging the caller.
const SCALE_TIMEOUT: Duration = Duration::from_secs(2);

/// A frame on its way into the encoder: the caller's texture, or the
/// scaler's picture of it.
enum Input {
    Surface(AmfPtr<SurfaceVtbl>),
    Scaled(AmfPtr<DataVtbl>),
}

/// Whether an Annex B access unit holds a slice of an IDR picture.
fn has_idr_slice(unit: &[u8]) -> bool {
    unit.windows(4)
        .any(|w| matches!(w, [0, 0, 1, header] if header & 0x1F == NAL_IDR_SLICE))
}

/// A hardware H.264 encoder session. See the module documentation and
/// [`Av1Encoder`](crate::Av1Encoder), whose rules for input textures,
/// keep-alive guards and the device apply unchanged.
pub struct H264Encoder {
    // Teardown order is set by `Drop for H264Encoder`, not by field order.
    session: Session,
    /// AMF's video converter, when the input is scaled. On the session's
    /// context, so it is terminated before the session is closed.
    scaler: Option<AmfPtr<ComponentVtbl>>,
    tracker: SurfaceTracker,
    /// Asked for its removed reason when a call fails.
    device: ID3D11Device,
    config: H264EncoderConfig,
    pending: VecDeque<Packet>,
    ignored_settings: Vec<&'static str>,
    last_submitted: Option<u64>,
    last_produced: Option<u64>,
    finished: bool,
    end_of_stream: bool,
    /// When the encoder last showed it is alive: produced a packet, or took
    /// a frame while it held none.
    progress_at: Instant,
    stats: EncoderStats,
}

impl H264Encoder {
    /// Creates and initialises an encoder on `device`.
    ///
    /// Fails with [`Error::InvalidConfig`] before touching AMF if the
    /// configuration is inconsistent, with [`Error::Property`] if the driver
    /// rejects a setting the configuration asks for, and with
    /// [`Error::DeviceLost`] if creation fails because `device` has been
    /// removed. Turns on `ID3D11Multithread` protection for the device.
    pub fn new(
        runtime: &AmfRuntime,
        device: &ID3D11Device,
        config: &H264EncoderConfig,
    ) -> Result<Self, Error> {
        config.validate()?;
        Self::open(runtime, device, config)
            .map_err(|error| error.or_device_lost(|| device_removed_reason(device)))
    }

    fn open(
        runtime: &AmfRuntime,
        device: &ID3D11Device,
        config: &H264EncoderConfig,
    ) -> Result<Self, Error> {
        if protect_device(device)? == DeviceProtection::TurnedOn {
            tracing::debug!("enabled ID3D11Multithread protection on the encoder's device");
        }
        let mut session = Session {
            component: None,
            context: Some(runtime.create_context(device)?),
        };
        let component = runtime.create_h264_encoder(session.context()?)?;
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
        let scaler = match config.scaling() {
            Some((width, height)) => {
                let scaler = runtime.create_video_converter(session.context()?)?;
                let int = |value: i32| PropertyValue::Int64(i64::from(value));
                scaler.set_property(props::CONVERTER_MEMORY_TYPE, &int(sys::AMF_MEMORY_DX11))?;
                scaler.set_property(props::CONVERTER_OUTPUT_FORMAT, &int(sys::AMF_SURFACE_NV12))?;
                scaler.set_property(
                    props::CONVERTER_OUTPUT_SIZE,
                    &PropertyValue::Size {
                        width: dimension(config.width)?,
                        height: dimension(config.height)?,
                    },
                )?;
                scaler.set_property(
                    props::CONVERTER_SCALE,
                    &PropertyValue::Int64(props::CONVERTER_SCALE_BICUBIC),
                )?;
                scaler.init(sys::AMF_SURFACE_NV12, dimension(width)?, dimension(height)?)?;
                Some(scaler)
            }
            None => None,
        };
        tracing::info!(
            width = config.width,
            height = config.height,
            scale_from = ?config.scaling(),
            target_bitrate = config.target_bitrate,
            "H.264 encoder initialised"
        );
        Ok(Self {
            session,
            scaler,
            tracker: SurfaceTracker::default(),
            device: device.clone(),
            config: config.clone(),
            pending: VecDeque::with_capacity(16),
            ignored_settings,
            last_submitted: None,
            last_produced: None,
            finished: false,
            end_of_stream: false,
            progress_at: Instant::now(),
            stats: EncoderStats::default(),
        })
    }

    /// The configuration the encoder was created with.
    #[must_use]
    pub fn config(&self) -> &H264EncoderConfig {
        &self.config
    }

    /// Counters since creation. The two mismatch counters stay 0 except
    /// `frame_type_mismatches`, which counts packets where AMF's reported
    /// type and the bitstream disagreed about being an IDR picture.
    #[must_use]
    pub fn stats(&self) -> EncoderStats {
        self.stats
    }

    /// How many input surfaces AMF has taken and given back.
    #[must_use]
    pub fn surface_counts(&self) -> SurfaceCounts {
        self.tracker.counts()
    }

    /// Optional settings the installed runtime did not accept.
    #[must_use]
    pub fn ignored_settings(&self) -> &[&'static str] {
        &self.ignored_settings
    }

    /// Every property of the initialised encoder with its effective value,
    /// for logging what a run actually used.
    pub fn effective_properties(&self) -> Result<Vec<(String, PropertyValue)>, Error> {
        Ok(self.session.component()?.properties())
    }

    /// Submits one frame: an NV12 texture of the configured input size
    /// ([`H264EncoderConfig::input_size`]) on the encoder's device, not an
    /// array slice. AMF reads it after this call
    /// returns, so its contents must not change until `keep_alive` is
    /// dropped, which happens on the calling thread once AMF has released
    /// the texture.
    ///
    /// `frame_index` must be greater than that of the previous accepted
    /// frame. The packet for this frame gets `pts = frame_index * duration`.
    ///
    /// # Errors
    ///
    /// [`Error::Overloaded`] if the encoder kept answering `AMF_INPUT_FULL`
    /// for [`H264EncoderConfig::input_full_timeout`]: the frame was not
    /// taken, the encoder is still usable and the same frame index may be
    /// submitted again. Any other error means the encoder should be dropped.
    pub fn submit(
        &mut self,
        texture: &ID3D11Texture2D,
        frame_index: u64,
        keep_alive: Box<dyn Send>,
    ) -> Result<(), Error> {
        self.tracker.release_parked();
        let result = self.submit_frame(texture, frame_index, keep_alive);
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
        let desc = texture_desc(texture);
        if desc.Format != DXGI_FORMAT_NV12 {
            return Err(Error::InvalidTexture("format is not NV12"));
        }
        if (desc.Width, desc.Height) != self.config.input_size() {
            return Err(Error::InvalidTexture(
                "size differs from the configured input size",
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
        i64::try_from(frame_index).map_err(|_| Error::InvalidTexture("frame index exceeds i64"))
    }

    fn submit_frame(
        &mut self,
        texture: &ID3D11Texture2D,
        frame_index: u64,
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
        surface.set_duration(self.config.pts_100ns(1));
        surface.set_property(props::FRAME_INDEX, &PropertyValue::Int64(index))?;
        let input = match &self.scaler {
            Some(scaler) => {
                let scaled = Self::scale(scaler, &surface)?;
                // The scaler's picture stands for the texture from here on.
                scaled.set_pts(self.config.pts_100ns(frame_index));
                scaled.set_duration(self.config.pts_100ns(1));
                scaled.set_property(props::FRAME_INDEX, &PropertyValue::Int64(index))?;
                Input::Scaled(scaled)
            }
            None => Input::Surface(surface),
        };

        let started = Instant::now();
        let mut input_was_full = false;
        loop {
            let component = self.session.component()?;
            let result = match &input {
                Input::Surface(surface) => component.submit_input(surface),
                Input::Scaled(data) => component.submit_data(data),
            };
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

    /// One frame through the scaler: the picture of `surface` at the encoded
    /// size, in a texture AMF owns.
    fn scale(
        scaler: &AmfPtr<ComponentVtbl>,
        surface: &AmfPtr<SurfaceVtbl>,
    ) -> Result<AmfPtr<DataVtbl>, Error> {
        match scaler.submit_input(surface) {
            sys::AMF_OK => {}
            other => return Err(Error::amf("AMFVideoConverter::SubmitInput", other)),
        }
        let started = Instant::now();
        loop {
            match scaler.query_output() {
                (sys::AMF_OK | sys::AMF_REPEAT, Some(data)) => return Ok(data),
                (sys::AMF_OK | sys::AMF_REPEAT | sys::AMF_NEED_MORE_INPUT, None) => {}
                (other, _) => return Err(Error::amf("AMFVideoConverter::QueryOutput", other)),
            }
            if started.elapsed() >= SCALE_TIMEOUT {
                return Err(Error::UnexpectedOutput(
                    "the scaler gave no picture for a frame",
                ));
            }
            thread::sleep(RETRY_INTERVAL);
        }
    }

    /// Returns the next encoded packet if one is ready. Never blocks.
    ///
    /// Each packet is one access unit in Annex B format (start codes). The
    /// packet of an IDR picture starts with its SPS and PPS and is a sync
    /// point.
    pub fn poll(&mut self) -> Result<Option<Packet>, Error> {
        self.tracker.release_parked();
        if self.pending.is_empty() && !self.end_of_stream {
            self.pull_output().map_err(|error| self.diagnose(error))?;
        }
        Ok(self.pending.pop_front())
    }

    /// Ends the stream and returns every packet still inside the encoder, in
    /// order. No packet is lost when this fails: the ones received up to then
    /// stay queued for [`poll`](Self::poll).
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

    /// Asks the encoder for one output buffer and queues it as a packet.
    /// Returns whether a packet was queued.
    fn pull_output(&mut self) -> Result<bool, Error> {
        let (result, data) = self.session.component()?.query_output();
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

        let key = has_idr_slice(bytes);
        let amf_says_key = buffer.property_value(props::H264_OUTPUT_DATA_TYPE)
            == Some(PropertyValue::Int64(props::h264::OUTPUT_DATA_TYPE_IDR));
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

impl Drain for H264Encoder {
    fn request_drain(&mut self) -> Result<RawResult, Error> {
        Ok(self.session.component()?.drain())
    }

    fn pull_output(&mut self) -> Result<bool, Error> {
        H264Encoder::pull_output(self)
    }

    fn is_drained(&self) -> bool {
        self.end_of_stream || self.frames_inside() == 0
    }

    fn pending(&mut self) -> &mut VecDeque<Packet> {
        &mut self.pending
    }
}

impl Drop for H264Encoder {
    /// Tears the encoder down in a fixed order, so that every keep-alive
    /// guard is released on this thread before the encoder is gone.
    fn drop(&mut self) {
        self.tracker.release_parked();
        if let Some(scaler) = self.scaler.take() {
            // Gives back the input surface it may still hold.
            let terminate = scaler.terminate();
            if terminate != sys::AMF_OK {
                tracing::warn!(result = terminate, "AMF scaler did not terminate cleanly");
            }
        }
        self.session.close();
        let surfaces = self.tracker.close();
        if surfaces.outstanding() > 0 {
            tracing::warn!(
                outstanding = surfaces.outstanding(),
                wrapped = surfaces.wrapped,
                "AMF still holds input surfaces after the H.264 encoder was terminated; \
                 their textures stay referenced"
            );
        }
    }
}

impl core::fmt::Debug for H264Encoder {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("H264Encoder")
            .field("config", &self.config)
            .field("stats", &self.stats)
            .field("surfaces", &self.tracker.counts())
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;
