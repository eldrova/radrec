//! The Direct3D 11 device shared by capture and the encoder.

use windows::Win32::Foundation::{HMODULE, POINT};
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
use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};
use windows::core::Interface;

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

/// The primary monitor: the one whose top-left corner is the desktop origin.
pub(crate) fn primary_monitor() -> HMONITOR {
    // SAFETY: no pointers are passed; with MONITOR_DEFAULTTOPRIMARY the call
    // always returns a monitor handle.
    unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }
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
