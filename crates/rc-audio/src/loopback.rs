//! WASAPI loopback capture: Application Loopback (`VAD\Process_Loopback`)
//! for a process tree, and classic loopback of the default render endpoint.

use std::mem::ManuallyDrop;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::Win32::Foundation::{HANDLE, PROPERTYKEY};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, DEVICE_STATE, EDataFlow, ERole,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient, IMMDevice,
    IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
    PROCESS_LOOPBACK_MODE, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{BLOB, CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{HRESULT, IUnknown, Interface, Owned, PCWSTR, Ref, implement};

use crate::error::{Context, Error};
use crate::sys::{WakeSignal, create_event, qpc_now_ticks};

/// Which processes a loopback client hears.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopbackMode {
    /// Only the target process and its descendants.
    IncludeTree,
    /// Everything except the target process and its descendants.
    ExcludeTree,
}

impl LoopbackMode {
    fn raw(self) -> PROCESS_LOOPBACK_MODE {
        match self {
            LoopbackMode::IncludeTree => PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            LoopbackMode::ExcludeTree => PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
        }
    }
}

/// Capture format: float32 stereo at 48 kHz. Process-loopback clients do
/// not implement `GetMixFormat`, so we pick it; `AUTOCONVERTPCM` makes the
/// engine convert to it.
const CHANNELS: u16 = 2;
const BYTES_PER_FRAME: u16 = 8;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// Requested buffer: 500 ms. The capture thread polls at least every 10 ms,
/// so this is pure headroom against scheduling stalls.
const BUFFER_HNS: i64 = 5_000_000;
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(5);

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Completion {
    done: Mutex<Option<SyncSender<()>>>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for Completion_Impl {
    fn ActivateCompleted(
        &self,
        _operation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        if let Ok(mut guard) = self.done.lock()
            && let Some(tx) = guard.take()
            && tx.send(()).is_err()
        {
            // The activating thread gave up (timeout) and dropped the receiver.
            tracing::debug!("activation completed after the waiter left");
        }
        Ok(())
    }
}

/// Activates a process-loopback `IAudioClient` and waits for completion.
fn activate(pid: u32, mode: LoopbackMode) -> Result<IAudioClient, Error> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: mode.raw(),
            },
        },
    };
    let blob = BLOB {
        cbSize: u32::try_from(size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>()).unwrap_or(0),
        pBlobData: (&raw mut params).cast::<u8>(),
    };
    // `PROPVARIANT`'s Drop calls PropVariantClear, which would CoTaskMemFree
    // the blob pointer (our stack). The blob is borrowed, so never drop it.
    let prop = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 { blob },
            }),
        },
    });

    let (tx, rx) = sync_channel(1);
    let handler: IActivateAudioInterfaceCompletionHandler = Completion {
        done: Mutex::new(Some(tx)),
    }
    .into();
    // SAFETY: `prop` is a VT_BLOB PROPVARIANT whose blob points at `params`;
    // both outlive the call (the API copies the activation parameters before
    // returning). The PROPVARIANT owns no heap memory and is wrapped in
    // ManuallyDrop so PropVariantClear never frees the borrowed blob. The
    // handler is an agile COM object
    // (windows-rs `#[implement]` adds IAgileObject and the free-threaded
    // marshaler by default), as the API requires.
    let op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&raw const *prop),
            &handler,
        )
    }
    .ctx("ActivateAudioInterfaceAsync")?;
    rx.recv_timeout(ACTIVATION_TIMEOUT)
        .map_err(|_| Error::ActivationTimeout)?;

    let mut hr = HRESULT(0);
    let mut unknown: Option<IUnknown> = None;
    // SAFETY: both out-pointers are live locals; the operation has completed
    // (the handler fired), so the result is available.
    unsafe { op.GetActivateResult(&mut hr, &mut unknown) }.ctx("GetActivateResult")?;
    hr.ok().ctx("process loopback activation")?;
    let unknown = unknown.ok_or(Error::Windows {
        context: "process loopback activation returned no interface",
        source: windows::core::Error::empty(),
    })?;
    unknown.cast::<IAudioClient>().ctx("cast to IAudioClient")
}

/// One packet read from the capture client.
#[derive(Debug, Clone, Copy)]
pub struct CapturedPacket<'a> {
    /// Interleaved stereo floats, or `None` if the engine flagged the
    /// packet silent.
    pub samples: Option<&'a [f32]>,
    pub frames: u32,
    /// Device position of the first frame, in frames.
    pub device_position: u64,
    /// QPC time of the first frame (100 ns), as reported by `GetBuffer`.
    pub qpc_position: u64,
    /// QPC time (100 ns) when we read the packet.
    pub read_qpc: i64,
    pub discontinuity: bool,
    pub timestamp_error: bool,
}

/// What a loopback client captures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureTarget {
    /// Application Loopback on a process tree.
    Process { pid: u32, mode: LoopbackMode },
    /// Classic loopback of the default render endpoint (console role): the
    /// final mix of everything playing on it.
    DefaultRenderEndpoint,
}

/// The id of the current default render endpoint (console role).
pub fn default_render_device_id() -> Result<String, Error> {
    let (_, id) = default_render_device()?;
    Ok(id)
}

fn default_render_device() -> Result<(IMMDevice, String), Error> {
    // SAFETY: plain COM calls; COM is initialised on the calling thread
    // (documented requirement of every capture function). The id string is
    // copied and then freed exactly once with CoTaskMemFree.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ctx("MMDeviceEnumerator")?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .ctx("GetDefaultAudioEndpoint")?;
        let raw = device.GetId().ctx("IMMDevice::GetId")?;
        let id = raw.to_string().unwrap_or_default();
        CoTaskMemFree(Some(raw.0.cast_const().cast()));
        Ok((device, id))
    }
}

#[implement(IMMNotificationClient)]
struct EndpointListener {
    signal: Arc<WakeSignal>,
}

impl IMMNotificationClient_Impl for EndpointListener_Impl {
    fn OnDeviceStateChanged(
        &self,
        _id: &PCWSTR,
        _state: DEVICE_STATE,
    ) -> windows::core::Result<()> {
        // A device was plugged in, enabled or removed: the default may have
        // appeared or gone.
        self.signal.raise();
        Ok(())
    }

    fn OnDeviceAdded(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        self.signal.raise();
        Ok(())
    }

    fn OnDeviceRemoved(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        self.signal.raise();
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _id: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eRender && role == eConsole {
            self.signal.raise();
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _id: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

/// Tells the capture thread at once when the default render endpoint may
/// have changed, instead of it finding out by polling.
///
/// The system calls the listener on one of its own threads; the listener
/// only raises a [`WakeSignal`], which the capture thread waits on. COM must
/// be initialised on the thread that creates and drops the watch.
#[derive(Debug)]
pub struct DefaultDeviceWatch {
    enumerator: IMMDeviceEnumerator,
    listener: IMMNotificationClient,
    signal: Arc<WakeSignal>,
}

impl DefaultDeviceWatch {
    pub fn new() -> Result<Self, Error> {
        let signal = Arc::new(WakeSignal::new()?);
        let listener: IMMNotificationClient = EndpointListener {
            signal: Arc::clone(&signal),
        }
        .into();
        // SAFETY: plain COM calls; COM is initialised on this thread
        // (documented requirement). The enumerator holds its own reference
        // to the listener until it is unregistered in Drop.
        let enumerator = unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .ctx("MMDeviceEnumerator")?;
            enumerator
                .RegisterEndpointNotificationCallback(&listener)
                .ctx("RegisterEndpointNotificationCallback")?;
            enumerator
        };
        Ok(Self {
            enumerator,
            listener,
            signal,
        })
    }

    /// Signalled when the default render endpoint may have changed.
    #[must_use]
    pub fn event(&self) -> HANDLE {
        self.signal.event()
    }

    /// Whether a change was reported since the last call.
    #[must_use]
    pub fn take_changed(&self) -> bool {
        self.signal.take()
    }
}

impl Drop for DefaultDeviceWatch {
    fn drop(&mut self) {
        // SAFETY: unregisters the listener registered in `new`; after this
        // returns the system makes no further calls into it.
        let result = unsafe {
            self.enumerator
                .UnregisterEndpointNotificationCallback(&self.listener)
        };
        if let Err(e) = result {
            tracing::warn!("UnregisterEndpointNotificationCallback failed: {e}");
        }
    }
}

/// A running loopback capture client. COM must be initialised on the
/// thread that creates and uses it.
#[derive(Debug)]
pub struct LoopbackCapture {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: Owned<HANDLE>,
    target: CaptureTarget,
    device_id: Option<String>,
}

/// A loopback capture client that is set up but not yet running.
///
/// The moment a process-loopback capture is started decides where its
/// 10 ms packet clock ticks relative to the audio engine's, and with that
/// where its audio sits relative to its timestamps (see the pipeline's
/// slot module). Setting up takes a few milliseconds of varying length;
/// [`PreparedCapture::start`] does not, so the caller can choose the
/// moment.
#[derive(Debug)]
pub struct PreparedCapture(LoopbackCapture);

impl PreparedCapture {
    /// Starts the capture.
    pub fn start(self) -> Result<LoopbackCapture, Error> {
        // SAFETY: plain COM call on an initialised client.
        unsafe { self.0.client.Start() }.ctx("IAudioClient::Start")?;
        tracing::debug!(target = ?self.0.target, "loopback capture started");
        Ok(self.0)
    }
}

impl LoopbackCapture {
    /// Activates, initialises and starts a capture of `target`.
    pub fn start(target: CaptureTarget) -> Result<Self, Error> {
        Self::prepare(target)?.start()
    }

    /// Activates and initialises a capture of `target` without starting
    /// it.
    pub fn prepare(target: CaptureTarget) -> Result<PreparedCapture, Error> {
        let (client, device_id) = match &target {
            CaptureTarget::Process { pid, mode } => (activate(*pid, *mode)?, None),
            CaptureTarget::DefaultRenderEndpoint => {
                let (device, id) = default_render_device()?;
                // SAFETY: plain COM activation on a valid device.
                let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
                    .ctx("IMMDevice::Activate(IAudioClient)")?;
                (client, Some(id))
            }
        };
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
            nChannels: CHANNELS,
            nSamplesPerSec: rc_core::AUDIO_SAMPLE_RATE,
            nAvgBytesPerSec: rc_core::AUDIO_SAMPLE_RATE * u32::from(BYTES_PER_FRAME),
            nBlockAlign: BYTES_PER_FRAME,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
            | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        // SAFETY: `format` is a valid WAVEFORMATEX that outlives the call.
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                BUFFER_HNS,
                0,
                &raw const format,
                None,
            )
        }
        .ctx("IAudioClient::Initialize (loopback)")?;
        let event = create_event()?;
        // SAFETY: the event handle stays valid while `self` (which owns it)
        // lives, and the client is stopped before the handle is closed
        // (field drop order: client is dropped after Stop in Drop).
        unsafe { client.SetEventHandle(*event) }.ctx("SetEventHandle")?;
        let capture: IAudioCaptureClient =
            // SAFETY: the client was initialised above; GetService returns an
            // owned interface pointer.
            unsafe { client.GetService() }.ctx("GetService(IAudioCaptureClient)")?;
        Ok(PreparedCapture(Self {
            client,
            capture,
            event,
            target,
            device_id,
        }))
    }

    /// The event the engine signals when data is ready.
    #[must_use]
    pub fn event(&self) -> HANDLE {
        *self.event
    }

    #[must_use]
    pub fn target(&self) -> &CaptureTarget {
        &self.target
    }

    /// The endpoint id, for [`CaptureTarget::DefaultRenderEndpoint`].
    #[must_use]
    pub fn device_id(&self) -> Option<&str> {
        self.device_id.as_deref()
    }

    /// Reads every available packet, calling `f` for each.
    pub fn drain(&mut self, mut f: impl FnMut(&CapturedPacket<'_>)) -> Result<(), Error> {
        loop {
            // SAFETY: plain COM call on a started client.
            let next = unsafe { self.capture.GetNextPacketSize() }.ctx("GetNextPacketSize")?;
            if next == 0 {
                return Ok(());
            }
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut device_position = 0u64;
            let mut qpc_position = 0u64;
            // SAFETY: all out-pointers are live locals.
            unsafe {
                self.capture.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut flags,
                    Some(&mut device_position),
                    Some(&mut qpc_position),
                )
            }
            .ctx("IAudioCaptureClient::GetBuffer")?;
            let read_qpc = qpc_now_ticks();
            let silent = flags & u32::try_from(AUDCLNT_BUFFERFLAGS_SILENT.0).unwrap_or(0) != 0;
            let len = usize::try_from(frames).unwrap_or(0) * usize::from(CHANNELS);
            let samples = if silent || frames == 0 {
                None
            } else if data.is_null() || !data.cast::<f32>().is_aligned() {
                // Release what we took before reporting the problem.
                // SAFETY: matches the successful GetBuffer above.
                unsafe { self.capture.ReleaseBuffer(frames) }.ctx("ReleaseBuffer")?;
                return Err(Error::BadCaptureBuffer);
            } else {
                // SAFETY: GetBuffer returned a buffer of `frames` frames in
                // the format we initialised with (2 x f32 per frame); it is
                // non-null, f32-aligned (checked above) and stays valid and
                // unaliased until ReleaseBuffer below. The slice does not
                // escape the callback.
                Some(unsafe { std::slice::from_raw_parts(data.cast::<f32>(), len) })
            };
            let packet = CapturedPacket {
                samples,
                frames,
                device_position,
                qpc_position,
                read_qpc,
                discontinuity: flags
                    & u32::try_from(AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0).unwrap_or(0)
                    != 0,
                timestamp_error: flags
                    & u32::try_from(AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0).unwrap_or(0)
                    != 0,
            };
            f(&packet);
            // SAFETY: matches the successful GetBuffer above; `samples` is
            // no longer borrowed.
            unsafe { self.capture.ReleaseBuffer(frames) }.ctx("ReleaseBuffer")?;
        }
    }
}

impl Drop for LoopbackCapture {
    fn drop(&mut self) {
        // SAFETY: plain COM call; stopping an already-stopped or invalidated
        // client just returns an error, which we ignore.
        let _ = unsafe { self.client.Stop() };
    }
}
