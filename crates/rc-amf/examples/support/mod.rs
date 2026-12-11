//! Shared by the examples: a Direct3D 11 device on the AMD adapter and
//! process / GPU memory readings.

use std::error::Error;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO,
    IDXGIAdapter1, IDXGIAdapter3, IDXGIFactory1,
};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::Interface as _;

/// PCI vendor id of AMD.
const VENDOR_AMD: u32 = 0x1002;

/// A device on the AMD adapter, with what the examples need around it.
pub struct Gpu {
    pub adapter: IDXGIAdapter1,
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub name: String,
    pub device_id: u32,
    pub dedicated_memory: usize,
}

/// Creates a hardware device on the first AMD adapter.
pub fn create_amd_device() -> Result<Gpu, Box<dyn Error>> {
    // SAFETY: plain factory creation; the result is an owned COM pointer.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }?;
    let mut index = 0;
    let (adapter, desc) = loop {
        // SAFETY: `factory` is a live COM object; enumeration ends with
        // DXGI_ERROR_NOT_FOUND, which `?` turns into the error below.
        let found = unsafe { factory.EnumAdapters1(index) };
        let adapter = found.map_err(|_| "no AMD display adapter found")?;
        // SAFETY: `adapter` is a live COM object.
        let desc = unsafe { adapter.GetDesc1() }?;
        if desc.VendorId == VENDOR_AMD {
            break (adapter, desc);
        }
        index += 1;
    };

    let mut device = None;
    let mut context = None;
    // SAFETY: the out-pointers are valid locals; with an explicit adapter the
    // driver type must be UNKNOWN and no software module is used.
    unsafe {
        D3D11CreateDevice(
            &adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }?;
    let name_len = desc
        .Description
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(desc.Description.len());
    Ok(Gpu {
        adapter,
        device: device.ok_or("D3D11CreateDevice returned no device")?,
        context: context.ok_or("D3D11CreateDevice returned no context")?,
        name: String::from_utf16_lossy(desc.Description.get(..name_len).unwrap_or(&[])),
        device_id: desc.DeviceId,
        dedicated_memory: desc.DedicatedVideoMemory,
    })
}

/// Whether `ID3D11Multithread` protection is on for `device`.
pub fn multithread_protected(device: &ID3D11Device) -> Result<bool, Box<dyn Error>> {
    let multithread: ID3D11Multithread = device.cast()?;
    // SAFETY: `multithread` is a live COM interface; the call reads a flag.
    Ok(unsafe { multithread.GetMultithreadProtected() }.as_bool())
}

/// Memory used by this process, in bytes.
#[derive(Debug, Clone, Copy, Default)]
pub struct MemoryUsage {
    /// Committed private memory (`PrivateUsage`).
    pub private: u64,
    pub working_set: u64,
    /// Dedicated GPU memory this process has allocated on the adapter.
    pub gpu: u64,
}

impl MemoryUsage {
    pub fn read(adapter: &IDXGIAdapter1) -> Self {
        let mut counters = PROCESS_MEMORY_COUNTERS_EX::default();
        let size = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS_EX>()).unwrap_or(0);
        // SAFETY: `counters` is a PROCESS_MEMORY_COUNTERS_EX, which starts
        // with the fields of PROCESS_MEMORY_COUNTERS; `size` tells the API
        // which of the two it may fill. The pseudo-handle needs no closing.
        let process_ok = unsafe {
            GetProcessMemoryInfo(
                GetCurrentProcess(),
                (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(),
                size,
            )
        }
        .is_ok();
        let mut video = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        let gpu = adapter.cast::<IDXGIAdapter3>().is_ok_and(|adapter3| {
            // SAFETY: `video` is a valid out-pointer for the call.
            unsafe { adapter3.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut video) }
                .is_ok()
        });
        Self {
            private: if process_ok {
                counters.PrivateUsage as u64
            } else {
                0
            },
            working_set: if process_ok {
                counters.WorkingSetSize as u64
            } else {
                0
            },
            gpu: if gpu { video.CurrentUsage } else { 0 },
        }
    }
}

/// Bytes as mebibytes, for printing.
#[expect(
    clippy::cast_precision_loss,
    reason = "display only; memory sizes are far below 2^52 bytes"
)]
pub fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}
