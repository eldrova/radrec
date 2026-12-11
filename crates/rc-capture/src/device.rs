//! The Direct3D 11 device shared by capture and the encoder.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt as _;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::{HMODULE, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1, IDXGIFactory1,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY, MONITORINFOEXW,
    MonitorFromPoint,
};
use windows::core::{BOOL, Interface};

use crate::{Context, Error, is_device_lost_code};

/// A Direct3D 11 device and its immediate context on the adapter that drives
/// the primary monitor.
///
/// Created with BGRA and video support and with multithread protection on, so
/// the capture thread and the encoder's threads may all use the immediate
/// context. Cloning is cheap (two reference counts) and every clone refers to
/// the same device.
#[derive(Debug, Clone)]
pub struct GraphicsDevice {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

impl GraphicsDevice {
    /// Creates the device on the adapter whose output is the primary monitor.
    ///
    /// # Errors
    ///
    /// [`Error::NoPrimaryAdapter`] when no adapter output matches the primary
    /// monitor (for example during a driver restart), or the failing DXGI /
    /// Direct3D call.
    pub fn new() -> Result<Self, Error> {
        let adapter = primary_adapter()?;
        let mut device = None;
        let mut context = None;
        // SAFETY: both out-pointers refer to live locals of the right type;
        // the feature level slice outlives the call.
        unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&raw mut device),
                None,
                Some(&raw mut context),
            )
        }
        .context("D3D11CreateDevice")?;
        let (Some(device), Some(context)) = (device, context) else {
            return Err(Error::Windows {
                context: "D3D11CreateDevice returned no device",
                source: windows::core::Error::empty(),
            });
        };
        let multithread: ID3D11Multithread = context
            .cast()
            .context("ID3D11DeviceContext as ID3D11Multithread")?;
        // SAFETY: plain COM call on a live interface. The return value is the
        // previous setting, which is of no interest.
        let _ = unsafe { multithread.SetMultithreadProtected(true) };
        Ok(Self { device, context })
    }

    /// The Direct3D 11 device.
    #[must_use]
    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    /// The immediate context. Multithread protection is on, so single calls
    /// are atomic; a caller that needs several calls to be atomic as a group
    /// must bracket them with `ID3D11Multithread::Enter`/`Leave`.
    #[must_use]
    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    /// `Err(Error::DeviceLost)` once the device has been removed or reset.
    ///
    /// # Errors
    ///
    /// [`Error::DeviceLost`] for a removed device, or the unexpected failure
    /// code of `GetDeviceRemovedReason`.
    pub fn check_alive(&self) -> Result<(), Error> {
        // SAFETY: plain COM call on a live interface.
        match unsafe { self.device.GetDeviceRemovedReason() } {
            Ok(()) => Ok(()),
            Err(error) if is_device_lost_code(error.code()) => Err(Error::DeviceLost),
            Err(source) => Err(Error::Windows {
                context: "ID3D11Device::GetDeviceRemovedReason",
                source,
            }),
        }
    }
}

/// Test override: a display device name (e.g. `\\.\DISPLAY2`) to capture
/// instead of the primary monitor.
const MONITOR_OVERRIDE: &str = "RC_CAPTURE_MONITOR";

/// The monitor to capture: the primary one (whose top-left corner is the
/// desktop origin), unless [`MONITOR_OVERRIDE`] names a monitor that exists.
pub(crate) fn primary_monitor() -> HMONITOR {
    /// The handle last logged, so the choice is logged when it changes and
    /// not on every health check.
    static LOGGED: AtomicUsize = AtomicUsize::new(0);
    let wanted = std::env::var_os(MONITOR_OVERRIDE);
    let named = wanted.as_deref().and_then(monitor_named);
    // SAFETY: no pointers are passed; with MONITOR_DEFAULTTOPRIMARY the call
    // always returns a monitor handle.
    let monitor = named
        .unwrap_or_else(|| unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) });
    if LOGGED.swap(monitor.0.addr(), Ordering::Relaxed) != monitor.0.addr() {
        match (&wanted, named) {
            (Some(name), Some(_)) => {
                tracing::warn!(monitor = ?name, "{MONITOR_OVERRIDE}: capturing this monitor instead of the primary");
            }
            (Some(name), None) => {
                tracing::warn!(monitor = ?name, "{MONITOR_OVERRIDE}: no such monitor; capturing the primary");
            }
            (None, _) => tracing::info!("capturing the primary monitor"),
        }
    }
    monitor
}

/// The monitor whose display device name is `name`, compared without case.
fn monitor_named(name: &OsStr) -> Option<HMONITOR> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _dc: HDC,
        _rect: *mut RECT,
        list: LPARAM,
    ) -> BOOL {
        // SAFETY: `list` is the address of the `Vec` passed to
        // `EnumDisplayMonitors` below, which outlives the enumeration and
        // is not touched by anything else while it runs.
        let monitors = unsafe { &mut *(list.0 as *mut Vec<HMONITOR>) };
        monitors.push(monitor);
        true.into()
    }
    let wanted: Vec<u16> = name.encode_wide().collect();
    let mut monitors: Vec<HMONITOR> = Vec::new();
    // SAFETY: the callback only runs during this call and receives the
    // address of `monitors`, which is live for the whole call.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&raw mut monitors as isize),
        )
    };
    monitors.into_iter().find(|&monitor| {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = u32::try_from(size_of::<MONITORINFOEXW>()).unwrap_or(0);
        // SAFETY: `info` is a live MONITORINFOEXW with its size set, which is
        // what the call may fill when given a pointer to its first member.
        let filled = unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast()) }.as_bool();
        let len = info
            .szDevice
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(info.szDevice.len());
        let device = info.szDevice.get(..len).unwrap_or_default();
        filled
            && String::from_utf16_lossy(device)
                .eq_ignore_ascii_case(&String::from_utf16_lossy(&wanted))
    })
}

fn primary_adapter() -> Result<IDXGIAdapter1, Error> {
    let monitor = primary_monitor();
    // SAFETY: plain factory creation; the result is an owned COM pointer.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.context("CreateDXGIFactory1")?;
    for adapter_index in 0.. {
        // SAFETY: plain COM call on a live interface.
        let adapter = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(adapter) => adapter,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(source) => {
                return Err(Error::Windows {
                    context: "IDXGIFactory1::EnumAdapters1",
                    source,
                });
            }
        };
        for output_index in 0.. {
            // SAFETY: plain COM call on a live interface.
            let Ok(output) = (unsafe { adapter.EnumOutputs(output_index) }) else {
                break;
            };
            // SAFETY: plain COM call on a live interface.
            let Ok(desc) = (unsafe { output.GetDesc() }) else {
                continue;
            };
            if desc.Monitor == monitor {
                return Ok(adapter);
            }
        }
    }
    Err(Error::NoPrimaryAdapter)
}
