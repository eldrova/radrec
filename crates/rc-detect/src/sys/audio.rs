//! Which processes have audio sessions on the active render devices.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::{
    AudioSessionStateActive, AudioSessionStateExpired, DEVICE_STATE_ACTIVE, IAudioSessionControl2,
    IAudioSessionManager2, IMMDeviceEnumerator, MMDeviceEnumerator, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::core::Interface;

use crate::decide::AudioState;

/// How long cached session managers are reused before the device list is
/// read again (devices come and go rarely).
const DEVICE_REFRESH: Duration = Duration::from_secs(30);

/// Enumerates audio sessions. Must live on a thread with COM initialised.
#[derive(Debug)]
pub(crate) struct AudioSampler {
    enumerator: IMMDeviceEnumerator,
    managers: Vec<IAudioSessionManager2>,
    refreshed: Option<Instant>,
}

impl AudioSampler {
    pub(crate) fn new() -> Result<Self, windows::core::Error> {
        let enumerator: IMMDeviceEnumerator =
            // SAFETY: COM is initialised on this thread (the worker's
            // ComGuard) before any sampler is created.
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        Ok(Self {
            enumerator,
            managers: Vec::new(),
            refreshed: None,
        })
    }

    fn refresh_devices(&mut self) -> Result<(), windows::core::Error> {
        self.managers.clear();
        // SAFETY: a COM call on the live enumerator owned by `self`, on the
        // COM-initialised thread that created it.
        let devices = unsafe {
            self.enumerator
                .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?
        };
        // SAFETY: a COM call on the live collection returned just above.
        let count = unsafe { devices.GetCount()? };
        for i in 0..count {
            // SAFETY: `i` is below the collection's count.
            let device = unsafe { devices.Item(i)? };
            // SAFETY: activating a session manager takes no parameters.
            match unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) } {
                Ok(manager) => self.managers.push(manager),
                Err(e) => tracing::debug!(error = %e, "session manager activation failed"),
            }
        }
        self.refreshed = Some(Instant::now());
        Ok(())
    }

    /// Process id to session state (`Active` wins when a process has several
    /// sessions). System sounds (pid 0) and expired sessions are left out.
    pub(crate) fn sample(&mut self) -> Result<HashMap<u32, AudioState>, windows::core::Error> {
        if self.refreshed.is_none_or(|t| t.elapsed() > DEVICE_REFRESH) {
            self.refresh_devices()?;
        }
        let mut out = HashMap::new();
        let mut failed = None;
        for manager in &self.managers {
            if let Err(e) = Self::sample_manager(manager, &mut out) {
                failed = Some(e);
            }
        }
        if let Some(e) = failed {
            // A device probably went away; rebuild next time.
            self.refreshed = None;
            return Err(e);
        }
        Ok(out)
    }

    fn sample_manager(
        manager: &IAudioSessionManager2,
        out: &mut HashMap<u32, AudioState>,
    ) -> Result<(), windows::core::Error> {
        // SAFETY: plain COM calls on live interfaces; indices stay below the
        // enumerator's count.
        unsafe {
            let sessions = manager.GetSessionEnumerator()?;
            for i in 0..sessions.GetCount()? {
                let session = sessions.GetSession(i)?;
                let state = session.GetState()?;
                if state == AudioSessionStateExpired {
                    continue;
                }
                let Ok(control) = session.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                let Ok(pid) = control.GetProcessId() else {
                    continue;
                };
                if pid == 0 {
                    continue;
                }
                let state = if state == AudioSessionStateActive {
                    AudioState::Active
                } else {
                    AudioState::Inactive
                };
                let entry = out.entry(pid).or_insert(state);
                if state == AudioState::Active {
                    *entry = AudioState::Active;
                }
            }
        }
        Ok(())
    }
}
