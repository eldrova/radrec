//! The Direct3D 11 device shared by capture and the encoder.

use std::sync::OnceLock;

use windows::Win32::Foundation::{FALSE, HMODULE, LPARAM, POINT, RECT, TRUE};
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
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MONITORINFOEXW, MonitorFromPoint,
};
use windows::core::{BOOL, Interface};

use crate::{Context, Error, is_device_lost_code};

/// A Direct3D 11 device and its immediate context on the adapter that drives
/// the captured monitor (the primary one; see [`MONITOR_OVERRIDE`]).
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
    /// Creates the device on the adapter whose output is the captured
    /// monitor.
    ///
    /// # Errors
    ///
    /// [`Error::NoPrimaryAdapter`] when no adapter output matches that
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

/// Environment variable that makes this crate capture another monitor than
/// the primary one. It holds a display device name such as `\\.\DISPLAY2`.
/// For tests on a machine whose primary monitor is in use; the recorder
/// itself always captures the primary monitor.
///
/// The variable is only read when the crate is built with the `diagnostics`
/// feature (or for its own unit tests). Without it the primary monitor is
/// captured whatever the environment says.
pub const MONITOR_OVERRIDE: &str = "RC_CAPTURE_MONITOR";

/// The display [`MONITOR_OVERRIDE`] names, read once. Always `None` in a
/// build without the test hook.
fn monitor_override() -> Option<&'static str> {
    #[cfg(any(test, feature = "diagnostics"))]
    {
        static OVERRIDE: OnceLock<Option<String>> = OnceLock::new();
        OVERRIDE
            .get_or_init(|| {
                let name = std::env::var(MONITOR_OVERRIDE).ok()?;
                let name = name.trim();
                (!name.is_empty()).then(|| name.to_owned())
            })
            .as_deref()
    }
    #[cfg(not(any(test, feature = "diagnostics")))]
    {
        None
    }
}

/// The monitor this crate captures: the one [`MONITOR_OVERRIDE`] names when
/// the test hook is built in, the variable is set and that display is
/// attached; otherwise the primary monitor. The only place the target
/// monitor is decided.
pub(crate) fn target_monitor() -> HMONITOR {
    if let Some(name) = monitor_override() {
        if let Some(monitor) = find_monitor(name) {
            return monitor;
        }
        static WARNED: OnceLock<()> = OnceLock::new();
        WARNED.get_or_init(|| {
            tracing::warn!(
                wanted = %name,
                "{MONITOR_OVERRIDE} names no attached display; capturing the primary monitor"
            );
        });
    }
    primary_monitor()
}

/// The monitor capture records, as [`target_monitor`] decides it, for
/// callers that need to know where on the desktop the captured picture is.
#[must_use]
pub fn captured_monitor() -> HMONITOR {
    target_monitor()
}

/// The primary monitor: the one whose top-left corner is the desktop origin.
fn primary_monitor() -> HMONITOR {
    // SAFETY: no pointers are passed; with MONITOR_DEFAULTTOPRIMARY the call
    // always returns a monitor handle.
    unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }
}

/// The display device name of a monitor (`\\.\DISPLAY1`), or an empty
/// string when the handle is no longer valid.
pub(crate) fn monitor_name(monitor: HMONITOR) -> String {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = u32::try_from(size_of::<MONITORINFOEXW>()).unwrap_or(0);
    // SAFETY: `info` is a live MONITORINFOEXW whose first field is the
    // MONITORINFO the call writes through, and `cbSize` tells the system the
    // larger structure is there. An invalid handle only makes the call fail.
    let known = unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast::<MONITORINFO>()) };
    if !known.as_bool() {
        return String::new();
    }
    let length = info
        .szDevice
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(info.szDevice.len());
    String::from_utf16_lossy(info.szDevice.get(..length).unwrap_or_default())
}

/// The attached monitor with the given display device name.
fn find_monitor(name: &str) -> Option<HMONITOR> {
    struct Search<'a> {
        name: &'a str,
        found: Option<HMONITOR>,
    }

    // SAFETY: the contract of this callback is that `data` holds the address
    // of a live `Search` nobody else is using. Its only caller is
    // `EnumDisplayMonitors` below, which is given exactly that.
    unsafe extern "system" fn visit(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let search = std::ptr::with_exposed_provenance_mut::<Search>(data.0.cast_unsigned());
        // SAFETY: `data` is the address of the `Search` that `find_monitor`
        // passed to `EnumDisplayMonitors`, which calls back on the same
        // thread before it returns, so the value is alive and not otherwise
        // borrowed.
        let search = unsafe { &mut *search };
        if monitor_name(monitor).eq_ignore_ascii_case(search.name) {
            search.found = Some(monitor);
            return FALSE;
        }
        TRUE
    }

    let mut search = Search { name, found: None };
    let data = LPARAM((&raw mut search).expose_provenance().cast_signed());
    // SAFETY: `visit` matches the callback signature and only dereferences
    // `data`, which points at `search` for the whole (synchronous) call. The
    // result is not checked: stopping the enumeration early reports failure.
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(visit), data) };
    search.found
}

fn primary_adapter() -> Result<IDXGIAdapter1, Error> {
    let monitor = target_monitor();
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
