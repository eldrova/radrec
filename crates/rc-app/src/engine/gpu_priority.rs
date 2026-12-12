//! Best-effort GPU scheduling priority for the recorder.
//!
//! When a game saturates the GPU, the scheduler serves the recorder's small jobs (one colour
//! conversion per frame, and the encoder's) late, which shows up as stutter in the recording
//! while the game itself runs fine. Two standard mitigations, both optional:
//!
//! * `IDXGIDevice::SetGPUThreadPriority(7)` raises this device's work within the process's
//!   scheduling class.
//! * `D3DKMTSetProcessSchedulingPriorityClass` raises the process's class. `HIGH` is tried
//!   first, then `ABOVE_NORMAL`; Windows may refuse either without elevation. The real-time
//!   class is never used: it can starve the game and the compositor.
//!
//! Neither is required; the outcome of each is logged so a stuttering recording can be traced
//! back to a refused request.
#![expect(unsafe_code, reason = "DXGI and gdi32 (D3DKMT) FFI")]

use std::sync::OnceLock;

use rc_capture::GraphicsDevice;
use windows::Win32::Foundation::{HANDLE, NTSTATUS};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::{Interface, s, w};

/// Highest value `SetGPUThreadPriority` accepts.
const DEVICE_PRIORITY: i32 = 7;

/// `D3DKMT_SCHEDULINGPRIORITYCLASS` (d3dkmthk.h).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedulingClass {
    Idle,
    BelowNormal,
    Normal,
    AboveNormal,
    High,
    Realtime,
}

impl SchedulingClass {
    const fn raw(self) -> i32 {
        match self {
            Self::Idle => 0,
            Self::BelowNormal => 1,
            Self::Normal => 2,
            Self::AboveNormal => 3,
            Self::High => 4,
            Self::Realtime => 5,
        }
    }

    const fn from_raw(raw: i32) -> Option<Self> {
        Some(match raw {
            0 => Self::Idle,
            1 => Self::BelowNormal,
            2 => Self::Normal,
            3 => Self::AboveNormal,
            4 => Self::High,
            5 => Self::Realtime,
            _ => return None,
        })
    }
}

/// What the two requests achieved, for the log and the diagnostics output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    /// The device's GPU thread priority after the request, if it could be read.
    pub device_priority: Option<i32>,
    /// The process's GPU scheduling class after the requests, if it could be read.
    pub process_class: Option<SchedulingClass>,
}

// ohmyrust:allow UNDOCUMENTED_UNSAFE reason="a function pointer type, not an unsafe block; the call through it has its own SAFETY comment"
type SetClassFn = unsafe extern "system" fn(HANDLE, i32) -> NTSTATUS;
// ohmyrust:allow UNDOCUMENTED_UNSAFE reason="a function pointer type, not an unsafe block; the call through it has its own SAFETY comment"
type GetClassFn = unsafe extern "system" fn(HANDLE, *mut i32) -> NTSTATUS;
/// What `GetProcAddress` returns before the real signature is known.
// ohmyrust:allow UNDOCUMENTED_UNSAFE reason="a function pointer type, not an unsafe block; it is never called, only converted"
type RawExport = unsafe extern "system" fn() -> isize;

fn gdi32_export(name: windows::core::PCSTR) -> Option<RawExport> {
    // SAFETY: both names are NUL-terminated literals; gdi32 is a system DLL that stays loaded
    // for the life of the process once loaded.
    unsafe {
        let module = GetModuleHandleW(w!("gdi32.dll"))
            .or_else(|_| LoadLibraryW(w!("gdi32.dll")))
            .ok()?;
        GetProcAddress(module, name)
    }
}

/// Raises the process's GPU scheduling class. Done once per process.
fn raise_process_class() -> Option<SchedulingClass> {
    static RESULT: OnceLock<Option<SchedulingClass>> = OnceLock::new();
    *RESULT.get_or_init(|| {
        let set = gdi32_export(s!("D3DKMTSetProcessSchedulingPriorityClass"));
        let get = gdi32_export(s!("D3DKMTGetProcessSchedulingPriorityClass"));
        let (Some(set), Some(get)) = (set, get) else {
            tracing::warn!("GPU scheduling class: gdi32 does not export the D3DKMT calls");
            return None;
        };
        // Rust has no other conversion between function pointer types than `transmute`.
        // SAFETY: `set` comes from `GetProcAddress` on D3DKMTSetProcessSchedulingPriorityClass,
        // which has had the signature `SetClassFn` (d3dkmthk.h) since Windows Vista.
        // ohmyrust:allow TRANSMUTE_USAGE reason="a function pointer from GetProcAddress can only be given its documented signature by transmute"
        let set = unsafe { std::mem::transmute::<RawExport, SetClassFn>(set) };
        // SAFETY: `get` comes from `GetProcAddress` on D3DKMTGetProcessSchedulingPriorityClass,
        // which has had the signature `GetClassFn` (d3dkmthk.h) since Windows Vista.
        // ohmyrust:allow TRANSMUTE_USAGE reason="a function pointer from GetProcAddress can only be given its documented signature by transmute"
        let get = unsafe { std::mem::transmute::<RawExport, GetClassFn>(get) };
        // SAFETY: the pseudo-handle is always valid for the calling process.
        let process = unsafe { GetCurrentProcess() };
        for class in [SchedulingClass::High, SchedulingClass::AboveNormal] {
            // SAFETY: `set` is the documented export, called with a valid process handle and a
            // value of its enum.
            let status = unsafe { set(process, class.raw()) };
            if status.is_ok() {
                tracing::info!(?class, "GPU scheduling class raised");
                break;
            }
            tracing::info!(
                ?class,
                status = format_args!("{:#010x}", status.0),
                "GPU scheduling class refused (needs elevation?)"
            );
        }
        let mut raw = -1i32;
        // SAFETY: `get` is the documented export; `raw` is a live local.
        let status = unsafe { get(process, &raw mut raw) };
        let class = status
            .is_ok()
            .then(|| SchedulingClass::from_raw(raw))
            .flatten();
        tracing::info!(?class, "GPU scheduling class in effect");
        class
    })
}

/// Applies both mitigations for a newly created device and reports what took effect.
pub fn apply(graphics: &GraphicsDevice) -> Outcome {
    let process_class = raise_process_class();
    let device_priority = match graphics.device().cast::<IDXGIDevice>() {
        Ok(dxgi) => {
            // SAFETY: plain COM calls on a live interface.
            let set = unsafe { dxgi.SetGPUThreadPriority(DEVICE_PRIORITY) };
            // SAFETY: `dxgi` is a live interface obtained from the device above; the call
            // takes no pointers.
            let now = unsafe { dxgi.GetGPUThreadPriority() }.ok();
            match set {
                Ok(()) => tracing::info!(priority = ?now, "GPU thread priority raised"),
                Err(error) => {
                    tracing::warn!(%error, priority = ?now, "GPU thread priority could not be raised");
                }
            }
            now
        }
        Err(error) => {
            tracing::warn!(%error, "the Direct3D device has no IDXGIDevice interface");
            None
        }
    };
    Outcome {
        device_priority,
        process_class,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduling_classes_round_trip() {
        for class in [
            SchedulingClass::Idle,
            SchedulingClass::BelowNormal,
            SchedulingClass::Normal,
            SchedulingClass::AboveNormal,
            SchedulingClass::High,
            SchedulingClass::Realtime,
        ] {
            assert_eq!(SchedulingClass::from_raw(class.raw()), Some(class));
        }
        assert_eq!(SchedulingClass::from_raw(6), None);
        assert_eq!(SchedulingClass::from_raw(-1), None);
    }
}
