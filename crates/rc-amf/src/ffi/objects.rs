//! Safe methods on the AMF interfaces this crate uses.
//!
//! Each method wraps exactly one vtable call. The safety argument is the
//! same for all of them and is stated once here: the `AmfPtr` receiver
//! guarantees a live object with the right vtable layout (see
//! `ptr::AmfPtr`), every pointer argument points to a local that outlives
//! the call, and every property name is a NUL-terminated wide string
//! literal. Each `// SAFETY:` comment below only adds what is specific to
//! that call.

use core::ffi::c_void;
use core::mem::ManuallyDrop;
use core::ptr;

use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
    ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::core::Interface as _;

use super::ptr::AmfPtr;
use super::sys::{
    self, BufferVtbl, CapsVtbl, ComponentVtbl, ContextVtbl, DataVtable, DataVtbl, InterfaceVtable,
    IoCapsVtbl, PropertyStorageVtable, PropertyStorageVtbl, RawResult, SurfaceVtbl, Variant,
};
use super::variant::{OwnedVariant, PropertyValue, wide_to_string};
use crate::error::{AmfResult, Error, check};
use crate::props::Prop;

/// Upper bound on enum entries read from a property description, in case a
/// table lacks its terminator.
const MAX_ENUM_ENTRIES: usize = 256;

/// Longest property name `GetPropertyAt` is asked to write, in UTF-16 units.
const NAME_CAPACITY: usize = 128;

/// Description of one property a component declares (`AMFPropertyInfo`).
#[derive(Debug, Clone, PartialEq)]
pub struct PropertyDescription {
    pub name: String,
    pub description: String,
    pub default: PropertyValue,
    pub min: PropertyValue,
    pub max: PropertyValue,
    /// `AMF_PROPERTY_ACCESS_TYPE` bits.
    pub access: i32,
    /// For enumerated properties: every allowed value and its label.
    pub enum_values: Vec<(i32, String)>,
}

// SAFETY: the AMF API reference states that all AMF components are
// thread-safe; a component has no thread affinity, so a reference to one may
// move to another thread.
unsafe impl Send for AmfPtr<ComponentVtbl> {}
// SAFETY: an `AMFContext` is shared by AMF's own worker threads and guards
// its device with internal locks (`LockDX11`); it has no thread affinity.
unsafe impl Send for AmfPtr<ContextVtbl> {}

/// Whether `ID3D11Multithread` protection was already on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeviceProtection {
    AlreadyOn,
    TurnedOn,
}

/// Turns on `ID3D11Multithread` protection for `device`.
///
/// AMF calls into the device's immediate context from its own threads, and
/// the capture stage uses the same immediate context from its thread. A D3D11
/// immediate context is only safe to share that way with this protection on
/// (AMF's own samples enable it on every device they create).
pub(crate) fn protect_device(device: &ID3D11Device) -> Result<DeviceProtection, Error> {
    let multithread: ID3D11Multithread = device.cast()?;
    // SAFETY: `multithread` is a live COM interface of the device; the call
    // takes a plain flag and returns the previous one.
    let was_on = unsafe { multithread.SetMultithreadProtected(true) }.as_bool();
    Ok(if was_on {
        DeviceProtection::AlreadyOn
    } else {
        DeviceProtection::TurnedOn
    })
}

/// `ID3D11Texture2D::GetDesc`.
pub(crate) fn texture_desc(texture: &ID3D11Texture2D) -> D3D11_TEXTURE2D_DESC {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `texture` is a live COM object and `desc` is a valid
    // out-pointer; `GetDesc` only fills it in.
    unsafe { texture.GetDesc(&mut desc) };
    desc
}

/// Creates an NV12 texture the encoder accepts in every mode. Its contents
/// are whatever the driver leaves in new textures.
pub(crate) fn create_nv12_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, Error> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: u32::try_from(D3D11_BIND_SHADER_RESOURCE.0).unwrap_or(0),
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: `desc` and `texture` are valid for the duration of the call;
    // no initial data is passed.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }?;
    texture.ok_or(Error::InvalidTexture(
        "CreateTexture2D succeeded without returning a texture",
    ))
}

impl<V: InterfaceVtable> AmfPtr<V> {
    /// `QueryInterface` for `AMFBuffer`.
    pub(crate) fn to_buffer(&self) -> Result<AmfPtr<BufferVtbl>, Error> {
        // SAFETY: `IID_BUFFER` is the IID of `AMFBuffer`, whose vtable layout
        // is `BufferVtbl`.
        unsafe { self.query(&sys::IID_BUFFER) }
            .map_err(|result| Error::amf("QueryInterface(AMFBuffer)", result))
    }
}

impl<V: PropertyStorageVtable> AmfPtr<V> {
    fn storage(&self) -> &PropertyStorageVtbl {
        // SAFETY: `V: PropertyStorageVtable` guarantees the vtable starts
        // with a `PropertyStorageVtbl`, so the cast reads a valid prefix.
        unsafe { &*ptr::from_ref(self.vtbl()).cast::<PropertyStorageVtbl>() }
    }

    /// `SetProperty`. Only plain-data values can be set.
    pub(crate) fn set_property(&self, prop: Prop, value: &PropertyValue) -> Result<(), Error> {
        let rejected = |result: RawResult| Error::Property {
            name: prop.name,
            value: value.to_string(),
            result: AmfResult(result),
        };
        let raw = value.to_raw().ok_or_else(|| rejected(sys::AMF_NOT_FOUND))?;
        // SAFETY: `raw` is a plain-data variant; AMF copies it.
        let result = unsafe { (self.storage().set_property)(self.as_void(), prop.wide, raw) };
        if result == sys::AMF_OK {
            Ok(())
        } else {
            Err(rejected(result))
        }
    }

    /// `GetProperty`.
    pub(crate) fn get_property(&self, prop: Prop) -> Result<OwnedVariant, RawResult> {
        let mut raw = Variant::empty();
        // SAFETY: AMF writes a variant the caller owns into `raw`.
        let result = unsafe { (self.storage().get_property)(self.as_void(), prop.wide, &mut raw) };
        // SAFETY: `raw` is still empty or was filled in by AMF for us.
        let owned = unsafe { OwnedVariant::from_raw(raw) };
        if result == sys::AMF_OK {
            Ok(owned)
        } else {
            Err(result)
        }
    }

    /// The decoded value of a property, or `None` if it is not set.
    pub(crate) fn property_value(&self, prop: Prop) -> Option<PropertyValue> {
        self.get_property(prop).ok().map(|variant| variant.value())
    }

    /// Every property currently stored on the object.
    pub(crate) fn properties(&self) -> Vec<(String, PropertyValue)> {
        // SAFETY: no arguments besides the receiver.
        let count = unsafe { (self.storage().get_property_count)(self.as_void()) };
        let mut out = Vec::with_capacity(count);
        for index in 0..count {
            let mut name = [0u16; NAME_CAPACITY];
            let mut raw = Variant::empty();
            // SAFETY: `name` has room for `NAME_CAPACITY` units, which is the
            // size passed; AMF truncates and NUL-terminates within it.
            let result = unsafe {
                (self.storage().get_property_at)(
                    self.as_void(),
                    index,
                    name.as_mut_ptr(),
                    NAME_CAPACITY,
                    &mut raw,
                )
            };
            // SAFETY: `raw` is still empty or was filled in by AMF for us.
            let owned = unsafe { OwnedVariant::from_raw(raw) };
            if result != sys::AMF_OK {
                continue;
            }
            let length = name.iter().position(|&unit| unit == 0).unwrap_or(0);
            let name = String::from_utf16_lossy(name.get(..length).unwrap_or(&[]));
            out.push((name, owned.value()));
        }
        out
    }
}

impl<V: DataVtable> AmfPtr<V> {
    fn data(&self) -> &DataVtbl {
        // SAFETY: `V: DataVtable` guarantees the vtable starts with a
        // `DataVtbl`, so the cast reads a valid prefix.
        unsafe { &*ptr::from_ref(self.vtbl()).cast::<DataVtbl>() }
    }

    /// `SetPts`, in 100 ns units.
    pub(crate) fn set_pts(&self, pts: i64) {
        // SAFETY: no pointer arguments.
        unsafe { (self.data().set_pts)(self.as_void(), pts) }
    }

    /// `SetDuration`, in 100 ns units.
    pub(crate) fn set_duration(&self, duration: i64) {
        // SAFETY: no pointer arguments.
        unsafe { (self.data().set_duration)(self.as_void(), duration) }
    }
}

impl AmfPtr<ContextVtbl> {
    /// `AMFContext::InitDX11(device, AMF_DX11_1)`.
    pub(crate) fn init_dx11(&self, device: &ID3D11Device) -> Result<(), Error> {
        let init_dx11 = self.vtbl().init_dx11;
        // SAFETY: `device.as_raw()` is a live `ID3D11Device*`; AMF takes its
        // own COM reference.
        let result = unsafe { init_dx11(self.as_raw(), device.as_raw(), sys::AMF_DX11_1) };
        check("AMFContext::InitDX11", result)
    }

    /// `AMFContext::Terminate`.
    pub(crate) fn terminate(&self) -> RawResult {
        // SAFETY: no pointer arguments.
        unsafe { (self.vtbl().terminate)(self.as_raw()) }
    }

    /// `AMFContext::CreateSurfaceFromDX11Native`.
    ///
    /// # Safety
    ///
    /// `observer` must be null, or point to an object laid out as an
    /// `AMFSurfaceObserver` that stays valid until AMF calls its
    /// `OnSurfaceDataRelease` (which AMF does once, when the returned surface
    /// is destroyed). On failure AMF never calls the observer.
    pub(crate) unsafe fn create_surface_from_dx11_native(
        &self,
        texture: &ID3D11Texture2D,
        observer: *mut sys::SurfaceObserver,
    ) -> Result<AmfPtr<SurfaceVtbl>, Error> {
        const CALL: &str = "AMFContext::CreateSurfaceFromDX11Native";
        let mut surface = ptr::null_mut();
        // SAFETY: `texture.as_raw()` is a live `ID3D11Texture2D*` of which
        // AMF takes its own COM reference; `observer` is valid per this
        // function's contract.
        let result = unsafe {
            (self.vtbl().create_surface_from_dx11_native)(
                self.as_raw(),
                texture.as_raw(),
                &mut surface,
                observer,
            )
        };
        check(CALL, result)?;
        // SAFETY: on AMF_OK `surface` is a new AMFSurface with one reference
        // owned by the caller.
        unsafe { AmfPtr::from_raw(surface) }.ok_or(Error::amf(CALL, sys::AMF_NO_INTERFACE))
    }
}

impl AmfPtr<ComponentVtbl> {
    /// `AMFComponent::Init`.
    pub(crate) fn init(&self, format: i32, width: i32, height: i32) -> Result<(), Error> {
        // SAFETY: no pointer arguments.
        let result = unsafe { (self.vtbl().init)(self.as_raw(), format, width, height) };
        check("AMFComponent::Init", result)
    }

    /// `AMFComponent::Terminate`.
    pub(crate) fn terminate(&self) -> RawResult {
        // SAFETY: no pointer arguments.
        unsafe { (self.vtbl().terminate)(self.as_raw()) }
    }

    /// `AMFComponent::Drain`.
    pub(crate) fn drain(&self) -> RawResult {
        // SAFETY: no pointer arguments.
        unsafe { (self.vtbl().drain)(self.as_raw()) }
    }

    /// `AMFComponent::Flush`.
    pub(crate) fn flush(&self) -> RawResult {
        // SAFETY: no pointer arguments.
        unsafe { (self.vtbl().flush)(self.as_raw()) }
    }

    /// `AMFComponent::SubmitInput`. The component takes its own reference to
    /// the surface if it accepts it.
    pub(crate) fn submit_input(&self, surface: &AmfPtr<SurfaceVtbl>) -> RawResult {
        // SAFETY: `AMFSurface` derives from `AMFData` by single inheritance,
        // so the surface pointer is also a valid `AMFData*`.
        unsafe { (self.vtbl().submit_input)(self.as_raw(), surface.as_raw().cast()) }
    }

    /// `AMFComponent::QueryOutput`: the result code and the output, if any.
    pub(crate) fn query_output(&self) -> (RawResult, Option<AmfPtr<DataVtbl>>) {
        let mut data = ptr::null_mut();
        // SAFETY: `data` is a valid out-pointer.
        let result = unsafe { (self.vtbl().query_output)(self.as_raw(), &mut data) };
        // SAFETY: AMF leaves `data` null or stores an `AMFData*` with one
        // reference owned by the caller.
        (result, unsafe { AmfPtr::from_raw(data) })
    }

    /// `AMFComponent::GetCaps`.
    pub(crate) fn caps(&self) -> Result<AmfPtr<CapsVtbl>, Error> {
        const CALL: &str = "AMFComponent::GetCaps";
        let mut caps = ptr::null_mut();
        // SAFETY: `caps` is a valid out-pointer.
        let result = unsafe { (self.vtbl().get_caps)(self.as_raw(), &mut caps) };
        check(CALL, result)?;
        // SAFETY: on AMF_OK `caps` is an `AMFCaps*` with one reference owned
        // by the caller.
        unsafe { AmfPtr::from_raw(caps) }.ok_or(Error::amf(CALL, sys::AMF_NO_INTERFACE))
    }

    /// Every property the component declares, with defaults and ranges
    /// (`AMFPropertyStorageEx::GetPropertyInfo`).
    pub(crate) fn property_descriptions(&self) -> Vec<PropertyDescription> {
        // SAFETY: no pointer arguments.
        let count = unsafe { (self.vtbl().get_properties_info_count)(self.as_raw()) };
        let mut out = Vec::with_capacity(count);
        for index in 0..count {
            let mut info: *const sys::PropertyInfo = ptr::null();
            let get_property_info_at = self.vtbl().get_property_info_at;
            // SAFETY: `info` is a valid out-pointer.
            let result = unsafe { get_property_info_at(self.as_raw(), index, &mut info) };
            if result != sys::AMF_OK || info.is_null() {
                continue;
            }
            // SAFETY: on AMF_OK `info` points to a property description owned
            // by the component, valid while the component is alive (`self`
            // is borrowed for the whole call).
            out.push(unsafe { describe(&*info) });
        }
        out
    }
}

/// Copies an `AMFPropertyInfo` into owned Rust data.
///
/// # Safety
///
/// `info` must be a property description returned by AMF: `name` and `desc`
/// null or NUL-terminated, the three variants initialised, and
/// `enum_description` null or an array terminated by an entry with a null
/// name.
unsafe fn describe(info: &sys::PropertyInfo) -> PropertyDescription {
    // The variants belong to the component, so they are decoded through
    // `ManuallyDrop` and never freed here.
    let decode = |raw: Variant| {
        // SAFETY: `raw` was initialised by AMF per this function's contract;
        // `ManuallyDrop` leaves its resources with their owner.
        ManuallyDrop::new(unsafe { OwnedVariant::from_raw(raw) }).value()
    };
    let text = |wide: windows::core::PCWSTR| {
        if wide.is_null() {
            String::new()
        } else {
            // SAFETY: non-null and NUL-terminated per this function's
            // contract.
            unsafe { wide_to_string(wide.0) }
        }
    };
    let mut enum_values = Vec::new();
    if !info.enum_description.is_null() {
        for index in 0..MAX_ENUM_ENTRIES {
            // SAFETY: the array is terminated by a null-name entry, and the
            // loop stops at that entry, so `index` is within the array.
            let entry = unsafe { &*info.enum_description.add(index) };
            if entry.name.is_null() {
                break;
            }
            enum_values.push((entry.value, text(entry.name)));
        }
    }
    PropertyDescription {
        name: text(info.name),
        description: text(info.desc),
        default: decode(info.default_value),
        min: decode(info.min_value),
        max: decode(info.max_value),
        access: info.access_type,
        enum_values,
    }
}

impl AmfPtr<BufferVtbl> {
    /// The buffer's bytes. Encoder output buffers live in host memory.
    pub(crate) fn bytes(&self) -> &[u8] {
        // SAFETY: no pointer arguments.
        let size = unsafe { (self.vtbl().get_size)(self.as_raw()) };
        // SAFETY: no pointer arguments.
        let native: *mut c_void = unsafe { (self.vtbl().get_native)(self.as_raw()) };
        if native.is_null() || size == 0 {
            return &[];
        }
        // SAFETY: for a host-memory buffer `GetNative` is the start of
        // `GetSize` readable bytes owned by the buffer, which `self` keeps
        // alive for the returned lifetime. Nothing else holds this buffer
        // (the encoder handed over its only reference in `QueryOutput`), so
        // the bytes are not written while borrowed.
        unsafe { core::slice::from_raw_parts(native.cast::<u8>(), size) }
    }
}

impl AmfPtr<CapsVtbl> {
    /// `AMFCaps::GetAccelerationType` (`AMF_ACCELERATION_TYPE`).
    pub(crate) fn acceleration_type(&self) -> i32 {
        // SAFETY: no pointer arguments.
        unsafe { (self.vtbl().get_acceleration_type)(self.as_raw()) }
    }

    /// `AMFCaps::GetInputCaps`.
    pub(crate) fn input_caps(&self) -> Option<AmfPtr<IoCapsVtbl>> {
        let mut io = ptr::null_mut();
        // SAFETY: `io` is a valid out-pointer.
        let result = unsafe { (self.vtbl().get_input_caps)(self.as_raw(), &mut io) };
        // SAFETY: AMF leaves `io` null or stores an `AMFIOCaps*` with one
        // reference owned by the caller.
        let io = unsafe { AmfPtr::from_raw(io) };
        if result == sys::AMF_OK { io } else { None }
    }

    /// `AMFCaps::GetOutputCaps`.
    pub(crate) fn output_caps(&self) -> Option<AmfPtr<IoCapsVtbl>> {
        let mut io = ptr::null_mut();
        // SAFETY: `io` is a valid out-pointer.
        let result = unsafe { (self.vtbl().get_output_caps)(self.as_raw(), &mut io) };
        // SAFETY: AMF leaves `io` null or stores an `AMFIOCaps*` with one
        // reference owned by the caller.
        let io = unsafe { AmfPtr::from_raw(io) };
        if result == sys::AMF_OK { io } else { None }
    }
}

impl AmfPtr<IoCapsVtbl> {
    /// `(min, max)` width in pixels.
    pub(crate) fn width_range(&self) -> (i32, i32) {
        let (mut min, mut max) = (0, 0);
        // SAFETY: both out-pointers are valid.
        unsafe { (self.vtbl().get_width_range)(self.as_raw(), &mut min, &mut max) };
        (min, max)
    }

    /// `(min, max)` height in lines.
    pub(crate) fn height_range(&self) -> (i32, i32) {
        let (mut min, mut max) = (0, 0);
        // SAFETY: both out-pointers are valid.
        unsafe { (self.vtbl().get_height_range)(self.as_raw(), &mut min, &mut max) };
        (min, max)
    }

    /// Vertical alignment in lines.
    pub(crate) fn vertical_alignment(&self) -> i32 {
        // SAFETY: no pointer arguments.
        unsafe { (self.vtbl().get_vert_align)(self.as_raw()) }
    }

    /// Supported `AMF_SURFACE_FORMAT`s, each with its "native" flag.
    pub(crate) fn formats(&self) -> Vec<(i32, bool)> {
        // SAFETY: no pointer arguments.
        let count = unsafe { (self.vtbl().get_num_of_formats)(self.as_raw()) };
        let mut out = Vec::new();
        for index in 0..count {
            let (mut format, mut native) = (0i32, 0u8);
            // SAFETY: both out-pointers are valid.
            let result = unsafe {
                (self.vtbl().get_format_at)(self.as_raw(), index, &mut format, &mut native)
            };
            if result == sys::AMF_OK {
                out.push((format, native != 0));
            }
        }
        out
    }

    /// Supported `AMF_MEMORY_TYPE`s, each with its "native" flag.
    pub(crate) fn memory_types(&self) -> Vec<(i32, bool)> {
        // SAFETY: no pointer arguments.
        let count = unsafe { (self.vtbl().get_num_of_memory_types)(self.as_raw()) };
        let mut out = Vec::new();
        for index in 0..count {
            let (mut memory_type, mut native) = (0i32, 0u8);
            // SAFETY: both out-pointers are valid.
            let result = unsafe {
                (self.vtbl().get_memory_type_at)(
                    self.as_raw(),
                    index,
                    &mut memory_type,
                    &mut native,
                )
            };
            if result == sys::AMF_OK {
                out.push((memory_type, native != 0));
            }
        }
        out
    }
}
