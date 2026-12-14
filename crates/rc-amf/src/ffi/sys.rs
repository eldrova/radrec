//! Raw AMF ABI: object layouts, vtables and plain-data structs.
//!
//! Everything here is transcribed by hand from the C branches (`#else` of
//! `#if defined(__cplusplus)`) of the AMF 1.5.3 headers vendored in
//! `third_party/amf/include`. Those branches describe each interface as a
//! struct holding one pointer to a table of `__stdcall` function pointers,
//! which is the layout declared below. FFmpeg binds against the same C
//! layouts, so they are a stable contract of `amfrt64.dll`.
//!
//! Rules followed in this file:
//!
//! * A vtable of a derived interface embeds its base vtable as the first
//!   field (`base`), which gives the same slot order as the flattened C
//!   declaration.
//! * Slots this crate never calls are declared as [`Slot`] so the offsets of
//!   the later slots stay right. The unit tests at the bottom pin the slot
//!   index of every function that *is* called.
//! * `amf_bool` is one byte and is declared as `u8`, never as `bool`, so a
//!   value other than 0 or 1 coming back from the runtime is not undefined
//!   behaviour.
//! * Every function pointer type is written with `foreign_fn!`, the one
//!   place that says such a pointer is `unsafe` to call.
//! * This file contains declarations only. Nothing here calls into AMF.

use core::ffi::c_void;

use windows::core::PCWSTR;

/// `amf_long`: `long`, which is 32 bits on Windows.
pub type AmfLong = i32;

/// `AMF_RESULT`, a C `enum` (an `int`).
pub type RawResult = i32;

/// A vtable slot this crate does not call. Pointer sized, never read.
pub type Slot = *const c_void;

/// `amf_pts`: a time in 100 ns units.
pub type AmfPts = i64;

/// The type of a pointer to a function inside `amfrt64.dll`: a vtable slot
/// (`extern "system"`, AMF's `AMF_STD_CALL`) or one of the two exports
/// (`extern "C"`, `AMF_CDECL_CALL`).
///
/// Expands to `unsafe extern <abi> fn(..) -> ..`. The pointers are `unsafe`
/// to call because AMF takes every argument on trust, the object pointer
/// first of all; each call site justifies its call.
macro_rules! foreign_fn {
    (extern $abi:literal fn($($arg:ident: $ty:ty),* $(,)?) $(-> $ret:ty)?) => {
        // ohmyrust:allow UNDOCUMENTED_UNSAFE reason="expands to a function pointer type, which declares an ABI and calls nothing; the unsafe operation is the call, justified at each call site"
        unsafe extern $abi fn($($arg: $ty),*) $(-> $ret)?
    };
}

/// `AMF_FULL_VERSION` of the headers these bindings were written against.
pub const HEADER_VERSION: u64 = make_version(1, 5, 3, 0);

/// `AMF_MAKE_FULL_VERSION`.
#[must_use]
pub const fn make_version(major: u16, minor: u16, release: u16, build: u16) -> u64 {
    ((major as u64) << 48) | ((minor as u64) << 32) | ((release as u64) << 16) | (build as u64)
}

// `AMF_RESULT` values used by this crate (Result.h). The enum is sequential
// from zero; the full name table lives in `crate::error`.
pub const AMF_OK: RawResult = 0;
pub const AMF_NO_INTERFACE: RawResult = 8;
pub const AMF_NOT_FOUND: RawResult = 11;
pub const AMF_EOF: RawResult = 23;
pub const AMF_REPEAT: RawResult = 24;
pub const AMF_INPUT_FULL: RawResult = 25;
pub const AMF_NEED_MORE_INPUT: RawResult = 44;

/// `AMF_MEMORY_TYPE::AMF_MEMORY_HOST` (Data.h): plain process memory.
pub const AMF_MEMORY_HOST: i32 = 1;
/// `AMF_MEMORY_TYPE::AMF_MEMORY_DX11`: a Direct3D 11 texture.
pub const AMF_MEMORY_DX11: i32 = 3;
/// `AMF_SURFACE_FORMAT::AMF_SURFACE_NV12`.
pub const AMF_SURFACE_NV12: i32 = 1;
/// `AMF_DX_VERSION::AMF_DX11_1`.
pub const AMF_DX11_1: i32 = 111;

// `AMF_VARIANT_TYPE` (Variant.h).
pub const AMF_VARIANT_EMPTY: i32 = 0;
pub const AMF_VARIANT_BOOL: i32 = 1;
pub const AMF_VARIANT_INT64: i32 = 2;
pub const AMF_VARIANT_DOUBLE: i32 = 3;
pub const AMF_VARIANT_RECT: i32 = 4;
pub const AMF_VARIANT_SIZE: i32 = 5;
// 6 is AMF_VARIANT_POINT; no encoder property uses it.
pub const AMF_VARIANT_RATE: i32 = 7;
pub const AMF_VARIANT_RATIO: i32 = 8;
// 9 is AMF_VARIANT_COLOR; no encoder property uses it.
pub const AMF_VARIANT_STRING: i32 = 10;
pub const AMF_VARIANT_WSTRING: i32 = 11;
pub const AMF_VARIANT_INTERFACE: i32 = 12;
pub const AMF_VARIANT_FLOAT: i32 = 13;

/// `AMFGuid` (Platform.h): same size and field order as a Windows `GUID`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

/// `IID_AMFBuffer` (Buffer.h).
pub const IID_BUFFER: Guid = Guid {
    data1: 0xb04b_7248,
    data2: 0xb6f0,
    data3: 0x4321,
    data4: [0xb6, 0x91, 0xba, 0xa4, 0x74, 0x0f, 0x9f, 0xcb],
};

/// `AMFRect`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// `AMFSize`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub width: i32,
    pub height: i32,
}

/// `AMFRate` and `AMFRatio` (identical layout).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rate {
    pub num: u32,
    pub den: u32,
}

/// The anonymous union inside `AMFVariantStruct`.
///
/// The largest members are 16 bytes (`AMFRect`, `AMFFloatVector4D`) and the
/// strictest alignment is 8 (the pointers, `amf_int64`, `amf_double`).
#[repr(C)]
#[derive(Clone, Copy)]
pub union VariantValue {
    pub bool_value: u8,
    pub int64_value: i64,
    pub double_value: f64,
    pub string_value: *mut u8,
    pub wstring_value: *mut u16,
    pub interface: *mut Interface,
    pub rect: Rect,
    pub size: Size,
    pub rate: Rate,
    pub color: [u8; 4],
    pub float_value: f32,
    pub float_vector4: [f32; 4],
}

/// `AMFVariantStruct` (Variant.h): 4-byte type tag, 4 bytes of padding, then
/// the 16-byte union. 24 bytes in total, so the Win64 ABI passes it by
/// pointer to a caller-owned copy when it is a by-value argument; Rust's
/// `extern "system"` does the same for a `#[repr(C)]` struct of this size.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Variant {
    pub kind: i32,
    pub value: VariantValue,
}

impl Variant {
    /// `AMF_VARIANT_EMPTY`, with every byte of the union initialised.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            kind: AMF_VARIANT_EMPTY,
            value: VariantValue {
                float_vector4: [0.0; 4],
            },
        }
    }
}

/// Any AMF object: one pointer to its vtable.
#[repr(C)]
pub struct Object<V> {
    pub vtbl: *const V,
}

pub type Interface = Object<InterfaceVtbl>;
pub type Context = Object<ContextVtbl>;
pub type Component = Object<ComponentVtbl>;
pub type Data = Object<DataVtbl>;
pub type Buffer = Object<BufferVtbl>;
pub type Surface = Object<SurfaceVtbl>;
pub type Caps = Object<CapsVtbl>;
pub type IoCaps = Object<IoCapsVtbl>;
pub type Factory = Object<FactoryVtbl>;
pub type Trace = Object<TraceVtbl>;
pub type SurfaceObserver = Object<SurfaceObserverVtbl>;

/// Marks a vtable whose first three slots are `AMFInterface`'s
/// `Acquire`/`Release`/`QueryInterface`.
///
/// # Safety
///
/// The implementing type must be `#[repr(C)]` and start, directly or through
/// nested `base` fields, with an [`InterfaceVtbl`].
// ohmyrust:allow UNDOCUMENTED_UNSAFE reason="declares an unsafe marker trait; the layout obligation is discharged by the SAFETY comment on each unsafe impl below"
pub unsafe trait InterfaceVtable {}

/// `AMFInterfaceVtbl` (Interface.h).
#[repr(C)]
pub struct InterfaceVtbl {
    pub acquire: foreign_fn!(extern "system" fn(this: *mut c_void) -> AmfLong),
    pub release: foreign_fn!(extern "system" fn(this: *mut c_void) -> AmfLong),
    pub query_interface: foreign_fn!(
        extern "system" fn(
            this: *mut c_void,
            interface_id: *const Guid,
            out: *mut *mut c_void,
        ) -> RawResult
    ),
}

/// `AMFPropertyStorageVtbl` (PropertyStorage.h).
#[repr(C)]
pub struct PropertyStorageVtbl {
    pub base: InterfaceVtbl,
    pub set_property: foreign_fn!(
        extern "system" fn(this: *mut c_void, name: PCWSTR, value: Variant) -> RawResult
    ),
    pub get_property: foreign_fn!(
        extern "system" fn(this: *mut c_void, name: PCWSTR, value: *mut Variant) -> RawResult
    ),
    pub has_property: foreign_fn!(extern "system" fn(this: *mut c_void, name: PCWSTR) -> u8),
    pub get_property_count: foreign_fn!(extern "system" fn(this: *mut c_void) -> usize),
    pub get_property_at: foreign_fn!(
        extern "system" fn(
            this: *mut c_void,
            index: usize,
            name: *mut u16,
            name_size: usize,
            value: *mut Variant,
        ) -> RawResult
    ),
    pub clear: Slot,
    pub add_to: Slot,
    pub copy_to: Slot,
    pub add_observer: Slot,
    pub remove_observer: Slot,
}

/// `AMFEnumDescriptionEntry` (PropertyStorageEx.h).
#[repr(C)]
pub struct EnumDescriptionEntry {
    pub value: i32,
    pub name: PCWSTR,
}

/// `AMFPropertyInfo` (PropertyStorageEx.h), in its C layout: a reserved
/// pointer where the C++ vtable pointer used to be, then the fields.
#[repr(C)]
pub struct PropertyInfo {
    pub reserved: *const c_void,
    pub name: PCWSTR,
    pub desc: PCWSTR,
    pub kind: i32,
    pub content_type: u32,
    pub default_value: Variant,
    pub min_value: Variant,
    pub max_value: Variant,
    pub access_type: i32,
    pub enum_description: *const EnumDescriptionEntry,
}

/// `AMFContextVtbl` (Context.h). Only the base `AMFContext` slots are
/// declared; `AMFContext1`/`AMFContext2` append slots this crate never uses.
#[repr(C)]
pub struct ContextVtbl {
    pub base: PropertyStorageVtbl,
    pub terminate: foreign_fn!(extern "system" fn(this: *mut Context) -> RawResult),
    pub init_dx9: Slot,
    pub get_dx9_device: Slot,
    pub lock_dx9: Slot,
    pub unlock_dx9: Slot,
    pub init_dx11: foreign_fn!(
        extern "system" fn(
            this: *mut Context,
            dx11_device: *mut c_void,
            dx_version_required: i32,
        ) -> RawResult
    ),
    pub get_dx11_device: Slot,
    pub lock_dx11: Slot,
    pub unlock_dx11: Slot,
    pub init_opencl: Slot,
    pub get_opencl_context: Slot,
    pub get_opencl_command_queue: Slot,
    pub get_opencl_device_id: Slot,
    pub get_opencl_compute_factory: Slot,
    pub init_opencl_ex: Slot,
    pub lock_opencl: Slot,
    pub unlock_opencl: Slot,
    pub init_opengl: Slot,
    pub get_opengl_context: Slot,
    pub get_opengl_drawable: Slot,
    pub lock_opengl: Slot,
    pub unlock_opengl: Slot,
    pub init_xv: Slot,
    pub get_xv_device: Slot,
    pub lock_xv: Slot,
    pub unlock_xv: Slot,
    pub init_gralloc: Slot,
    pub get_gralloc_device: Slot,
    pub lock_gralloc: Slot,
    pub unlock_gralloc: Slot,
    pub alloc_buffer: Slot,
    pub alloc_surface: Slot,
    pub alloc_audio_buffer: Slot,
    pub create_buffer_from_host_native: Slot,
    pub create_surface_from_host_native: Slot,
    pub create_surface_from_dx9_native: Slot,
    pub create_surface_from_dx11_native: foreign_fn!(
        extern "system" fn(
            this: *mut Context,
            dx11_surface: *mut c_void,
            surface: *mut *mut Surface,
            observer: *mut SurfaceObserver,
        ) -> RawResult
    ),
    pub create_surface_from_opengl_native: Slot,
    pub create_surface_from_gralloc_native: Slot,
    pub create_surface_from_opencl_native: Slot,
    pub create_buffer_from_opencl_native: Slot,
    pub get_compute: Slot,
}

/// `AMFComponentVtbl` (Component.h).
///
/// `GetPropertyInfo` comes before `GetPropertyInfoAt` on Windows: they are
/// overloads of one C++ name and MSVC emits overloads in reverse declaration
/// order (the header documents this).
#[repr(C)]
pub struct ComponentVtbl {
    pub base: PropertyStorageVtbl,
    pub get_properties_info_count: foreign_fn!(extern "system" fn(this: *mut Component) -> usize),
    pub get_property_info: Slot,
    pub get_property_info_at: foreign_fn!(
        extern "system" fn(
            this: *mut Component,
            index: usize,
            info: *mut *const PropertyInfo,
        ) -> RawResult
    ),
    pub validate_property: Slot,
    pub init: foreign_fn!(
        extern "system" fn(this: *mut Component, format: i32, width: i32, height: i32) -> RawResult
    ),
    pub reinit: Slot,
    pub terminate: foreign_fn!(extern "system" fn(this: *mut Component) -> RawResult),
    pub drain: foreign_fn!(extern "system" fn(this: *mut Component) -> RawResult),
    pub flush: foreign_fn!(extern "system" fn(this: *mut Component) -> RawResult),
    pub submit_input:
        foreign_fn!(extern "system" fn(this: *mut Component, data: *mut Data) -> RawResult),
    pub query_output:
        foreign_fn!(extern "system" fn(this: *mut Component, data: *mut *mut Data) -> RawResult),
    pub get_context: Slot,
    pub set_output_data_allocator_cb: Slot,
    pub get_caps:
        foreign_fn!(extern "system" fn(this: *mut Component, caps: *mut *mut Caps) -> RawResult),
    pub optimize: Slot,
}

/// `AMFDataVtbl` (Data.h).
#[repr(C)]
pub struct DataVtbl {
    pub base: PropertyStorageVtbl,
    pub get_memory_type: foreign_fn!(extern "system" fn(this: *mut c_void) -> i32),
    pub duplicate: Slot,
    pub convert: Slot,
    pub interop: Slot,
    pub get_data_type: Slot,
    pub is_reusable: Slot,
    pub set_pts: foreign_fn!(extern "system" fn(this: *mut c_void, pts: AmfPts)),
    pub get_pts: foreign_fn!(extern "system" fn(this: *mut c_void) -> AmfPts),
    pub set_duration: foreign_fn!(extern "system" fn(this: *mut c_void, duration: AmfPts)),
    pub get_duration: Slot,
}

/// `AMFBufferVtbl` (Buffer.h).
#[repr(C)]
pub struct BufferVtbl {
    pub base: DataVtbl,
    pub set_size: Slot,
    pub get_size: foreign_fn!(extern "system" fn(this: *mut Buffer) -> usize),
    pub get_native: foreign_fn!(extern "system" fn(this: *mut Buffer) -> *mut c_void),
    pub add_observer_buffer: Slot,
    pub remove_observer_buffer: Slot,
}

/// `AMFSurfaceVtbl` (Surface.h).
#[repr(C)]
pub struct SurfaceVtbl {
    pub base: DataVtbl,
    pub get_format: Slot,
    pub get_planes_count: Slot,
    pub get_plane_at: Slot,
    pub get_plane: Slot,
    pub get_frame_type: Slot,
    pub set_frame_type: Slot,
    pub set_crop: Slot,
    pub copy_surface_region: Slot,
    pub add_observer_surface: Slot,
    pub remove_observer_surface: Slot,
}

/// `AMFSurfaceObserverVtbl` (Surface.h). Not an `AMFInterface`: a single
/// callback, no reference counting.
#[repr(C)]
pub struct SurfaceObserverVtbl {
    pub on_surface_data_release:
        foreign_fn!(extern "system" fn(this: *mut SurfaceObserver, surface: *mut Surface)),
}

/// `AMFCapsVtbl` (ComponentCaps.h).
#[repr(C)]
pub struct CapsVtbl {
    pub base: PropertyStorageVtbl,
    pub get_acceleration_type: foreign_fn!(extern "system" fn(this: *mut Caps) -> i32),
    pub get_input_caps:
        foreign_fn!(extern "system" fn(this: *mut Caps, input: *mut *mut IoCaps) -> RawResult),
    pub get_output_caps:
        foreign_fn!(extern "system" fn(this: *mut Caps, output: *mut *mut IoCaps) -> RawResult),
}

/// `AMFIOCapsVtbl` (ComponentCaps.h).
#[repr(C)]
pub struct IoCapsVtbl {
    pub base: InterfaceVtbl,
    pub get_width_range:
        foreign_fn!(extern "system" fn(this: *mut IoCaps, min: *mut i32, max: *mut i32)),
    pub get_height_range:
        foreign_fn!(extern "system" fn(this: *mut IoCaps, min: *mut i32, max: *mut i32)),
    pub get_vert_align: foreign_fn!(extern "system" fn(this: *mut IoCaps) -> i32),
    pub get_num_of_formats: foreign_fn!(extern "system" fn(this: *mut IoCaps) -> i32),
    pub get_format_at: foreign_fn!(
        extern "system" fn(
            this: *mut IoCaps,
            index: i32,
            format: *mut i32,
            native: *mut u8,
        ) -> RawResult
    ),
    pub get_num_of_memory_types: foreign_fn!(extern "system" fn(this: *mut IoCaps) -> i32),
    pub get_memory_type_at: foreign_fn!(
        extern "system" fn(
            this: *mut IoCaps,
            index: i32,
            memory_type: *mut i32,
            native: *mut u8,
        ) -> RawResult
    ),
    pub is_interlaced_supported: Slot,
}

/// `AMFFactoryVtbl` (Factory.h). The factory is a process-wide singleton and
/// is not an `AMFInterface`: it has no reference count.
#[repr(C)]
pub struct FactoryVtbl {
    pub create_context: foreign_fn!(
        extern "system" fn(this: *mut Factory, context: *mut *mut Context) -> RawResult
    ),
    pub create_component: foreign_fn!(
        extern "system" fn(
            this: *mut Factory,
            context: *mut Context,
            id: PCWSTR,
            component: *mut *mut Component,
        ) -> RawResult
    ),
    pub set_cache_folder: Slot,
    pub get_cache_folder: Slot,
    pub get_debug: Slot,
    pub get_trace:
        foreign_fn!(extern "system" fn(this: *mut Factory, trace: *mut *mut Trace) -> RawResult),
    pub get_programs: Slot,
}

/// The leading slots of `AMFTraceVtbl` (Trace.h). A singleton like the
/// factory. Later slots are never used and are not declared.
#[repr(C)]
pub struct TraceVtbl {
    pub trace_w: Slot,
    pub trace: Slot,
    pub set_global_level: foreign_fn!(extern "system" fn(this: *mut Trace, level: i32) -> i32),
    pub get_global_level: Slot,
    pub enable_writer:
        foreign_fn!(extern "system" fn(this: *mut Trace, writer_id: PCWSTR, enable: u8) -> u8),
    pub writer_enabled: Slot,
    pub trace_enable_async: Slot,
    pub trace_flush: Slot,
    pub set_path: Slot,
    pub get_path: Slot,
    pub set_writer_level:
        foreign_fn!(extern "system" fn(this: *mut Trace, writer_id: PCWSTR, level: i32) -> i32),
}

// SAFETY: `InterfaceVtbl` is the `AMFInterface` vtable itself.
unsafe impl InterfaceVtable for InterfaceVtbl {}
// SAFETY: `#[repr(C)]`, first field is `InterfaceVtbl`.
unsafe impl InterfaceVtable for PropertyStorageVtbl {}
// SAFETY: `#[repr(C)]`, first field is `PropertyStorageVtbl` (see above).
unsafe impl InterfaceVtable for ContextVtbl {}
// SAFETY: `#[repr(C)]`, first field is `PropertyStorageVtbl` (see above).
unsafe impl InterfaceVtable for ComponentVtbl {}
// SAFETY: `#[repr(C)]`, first field is `PropertyStorageVtbl` (see above).
unsafe impl InterfaceVtable for DataVtbl {}
// SAFETY: `#[repr(C)]`, first field is `DataVtbl` (see above).
unsafe impl InterfaceVtable for BufferVtbl {}
// SAFETY: `#[repr(C)]`, first field is `DataVtbl` (see above).
unsafe impl InterfaceVtable for SurfaceVtbl {}
// SAFETY: `#[repr(C)]`, first field is `PropertyStorageVtbl` (see above).
unsafe impl InterfaceVtable for CapsVtbl {}
// SAFETY: `#[repr(C)]`, first field is `InterfaceVtbl`.
unsafe impl InterfaceVtable for IoCapsVtbl {}

/// Marks a vtable that starts with `AMFPropertyStorage`'s slots.
///
/// # Safety
///
/// The implementing type must be `#[repr(C)]` and start, directly or through
/// nested `base` fields, with a [`PropertyStorageVtbl`].
// ohmyrust:allow UNDOCUMENTED_UNSAFE reason="declares an unsafe marker trait; the layout obligation is discharged by the SAFETY comment on each unsafe impl below"
pub unsafe trait PropertyStorageVtable: InterfaceVtable {}

// SAFETY: it is the `AMFPropertyStorage` vtable itself.
unsafe impl PropertyStorageVtable for PropertyStorageVtbl {}
// SAFETY: `#[repr(C)]`, first field is `PropertyStorageVtbl`.
unsafe impl PropertyStorageVtable for ContextVtbl {}
// SAFETY: `#[repr(C)]`, first field is `PropertyStorageVtbl`.
unsafe impl PropertyStorageVtable for ComponentVtbl {}
// SAFETY: `#[repr(C)]`, first field is `PropertyStorageVtbl`.
unsafe impl PropertyStorageVtable for DataVtbl {}
// SAFETY: `#[repr(C)]`, first field is `DataVtbl`, which starts with it.
unsafe impl PropertyStorageVtable for BufferVtbl {}
// SAFETY: `#[repr(C)]`, first field is `DataVtbl`, which starts with it.
unsafe impl PropertyStorageVtable for SurfaceVtbl {}
// SAFETY: `#[repr(C)]`, first field is `PropertyStorageVtbl`.
unsafe impl PropertyStorageVtable for CapsVtbl {}

/// Marks a vtable that starts with `AMFData`'s slots.
///
/// # Safety
///
/// The implementing type must be `#[repr(C)]` and start with a [`DataVtbl`].
// ohmyrust:allow UNDOCUMENTED_UNSAFE reason="declares an unsafe marker trait; the layout obligation is discharged by the SAFETY comment on each unsafe impl below"
pub unsafe trait DataVtable: PropertyStorageVtable {}

// SAFETY: it is the `AMFData` vtable itself.
unsafe impl DataVtable for DataVtbl {}
// SAFETY: `#[repr(C)]`, first field is `DataVtbl`.
unsafe impl DataVtable for BufferVtbl {}
// SAFETY: `#[repr(C)]`, first field is `DataVtbl`.
unsafe impl DataVtable for SurfaceVtbl {}

/// `AMFInit_Fn` (Factory.h), `__cdecl`.
pub type InitFn = foreign_fn!(extern "C" fn(version: u64, factory: *mut *mut Factory) -> RawResult);
/// `AMFQueryVersion_Fn` (Factory.h), `__cdecl`.
pub type QueryVersionFn = foreign_fn!(extern "C" fn(version: *mut u64) -> RawResult);

#[cfg(test)]
mod tests {
    use core::mem::{align_of, offset_of, size_of};

    use super::*;

    const PTR: usize = size_of::<usize>();

    #[test]
    fn plain_structs_match_the_c_layout() {
        assert_eq!(size_of::<Guid>(), 16);
        assert_eq!(size_of::<Variant>(), 24);
        assert_eq!(align_of::<Variant>(), 8);
        assert_eq!(offset_of!(Variant, value), 8);
        assert_eq!(size_of::<Rect>(), 16);
        assert_eq!(size_of::<Size>(), 8);
        assert_eq!(size_of::<Rate>(), 8);
        // reserved, name, desc, type + contentType, three variants,
        // accessType (+ padding), pEnumDescription.
        assert_eq!(size_of::<PropertyInfo>(), 3 * PTR + 8 + 3 * 24 + 8 + PTR);
        assert_eq!(offset_of!(PropertyInfo, default_value), 32);
        assert_eq!(offset_of!(PropertyInfo, access_type), 104);
    }

    #[test]
    fn header_version_matches_the_vendored_headers() {
        assert_eq!(HEADER_VERSION, 0x0001_0005_0003_0000);
    }

    #[test]
    fn interface_and_property_storage_slots() {
        assert_eq!(offset_of!(InterfaceVtbl, acquire), 0);
        assert_eq!(offset_of!(InterfaceVtbl, release), PTR);
        assert_eq!(offset_of!(InterfaceVtbl, query_interface), 2 * PTR);
        assert_eq!(offset_of!(PropertyStorageVtbl, set_property), 3 * PTR);
        assert_eq!(offset_of!(PropertyStorageVtbl, get_property), 4 * PTR);
        assert_eq!(offset_of!(PropertyStorageVtbl, has_property), 5 * PTR);
        assert_eq!(offset_of!(PropertyStorageVtbl, get_property_count), 6 * PTR);
        assert_eq!(offset_of!(PropertyStorageVtbl, get_property_at), 7 * PTR);
        assert_eq!(size_of::<PropertyStorageVtbl>(), 13 * PTR);
    }

    #[test]
    fn context_slots() {
        assert_eq!(offset_of!(ContextVtbl, terminate), 13 * PTR);
        assert_eq!(offset_of!(ContextVtbl, init_dx11), 18 * PTR);
        assert_eq!(offset_of!(ContextVtbl, alloc_buffer), 43 * PTR);
        assert_eq!(
            offset_of!(ContextVtbl, create_surface_from_dx11_native),
            49 * PTR
        );
        assert_eq!(size_of::<ContextVtbl>(), 55 * PTR);
    }

    #[test]
    fn component_slots() {
        assert_eq!(
            offset_of!(ComponentVtbl, get_properties_info_count),
            13 * PTR
        );
        assert_eq!(offset_of!(ComponentVtbl, get_property_info_at), 15 * PTR);
        assert_eq!(offset_of!(ComponentVtbl, init), 17 * PTR);
        assert_eq!(offset_of!(ComponentVtbl, terminate), 19 * PTR);
        assert_eq!(offset_of!(ComponentVtbl, drain), 20 * PTR);
        assert_eq!(offset_of!(ComponentVtbl, flush), 21 * PTR);
        assert_eq!(offset_of!(ComponentVtbl, submit_input), 22 * PTR);
        assert_eq!(offset_of!(ComponentVtbl, query_output), 23 * PTR);
        assert_eq!(offset_of!(ComponentVtbl, get_caps), 26 * PTR);
        assert_eq!(size_of::<ComponentVtbl>(), 28 * PTR);
    }

    #[test]
    fn data_buffer_and_surface_slots() {
        assert_eq!(offset_of!(DataVtbl, get_memory_type), 13 * PTR);
        assert_eq!(offset_of!(DataVtbl, set_pts), 19 * PTR);
        assert_eq!(offset_of!(DataVtbl, get_pts), 20 * PTR);
        assert_eq!(offset_of!(DataVtbl, set_duration), 21 * PTR);
        assert_eq!(size_of::<DataVtbl>(), 23 * PTR);
        assert_eq!(offset_of!(BufferVtbl, get_size), 24 * PTR);
        assert_eq!(offset_of!(BufferVtbl, get_native), 25 * PTR);
        assert_eq!(size_of::<BufferVtbl>(), 28 * PTR);
        assert_eq!(size_of::<SurfaceVtbl>(), 33 * PTR);
    }

    #[test]
    fn caps_factory_and_trace_slots() {
        assert_eq!(offset_of!(CapsVtbl, get_acceleration_type), 13 * PTR);
        assert_eq!(offset_of!(CapsVtbl, get_input_caps), 14 * PTR);
        assert_eq!(offset_of!(IoCapsVtbl, get_width_range), 3 * PTR);
        assert_eq!(offset_of!(IoCapsVtbl, get_format_at), 7 * PTR);
        assert_eq!(offset_of!(IoCapsVtbl, get_memory_type_at), 9 * PTR);
        assert_eq!(offset_of!(FactoryVtbl, create_component), PTR);
        assert_eq!(offset_of!(FactoryVtbl, get_trace), 5 * PTR);
        assert_eq!(offset_of!(TraceVtbl, set_global_level), 2 * PTR);
        assert_eq!(offset_of!(TraceVtbl, enable_writer), 4 * PTR);
        assert_eq!(offset_of!(TraceVtbl, set_writer_level), 10 * PTR);
    }
}
