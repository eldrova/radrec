//! Runs the buffer wrappers against an `AMFBuffer` implemented here, so the
//! memory-type check can be tested with buffers the real encoder never
//! produces.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use windows::core::PCWSTR;

use super::*;
use crate::ffi::sys::{AmfLong, AmfPts, Buffer, Guid, InterfaceVtbl};

/// `AMF_MEMORY_TYPE::AMF_MEMORY_DX11`.
const AMF_MEMORY_DX11: i32 = 3;

/// What the test can observe about a [`FakeBuffer`] after handing it over.
#[derive(Default)]
struct Calls {
    get_native: AtomicU32,
    freed: AtomicU32,
}

/// A stand-in for an AMF buffer: the vtable pointer first, as in every AMF
/// object, then its state.
#[repr(C)]
struct FakeBuffer {
    vtbl: *const BufferVtbl,
    references: AtomicU32,
    memory_type: i32,
    bytes: Vec<u8>,
    calls: Arc<Calls>,
}

impl FakeBuffer {
    /// A buffer with one reference, owned by the returned pointer.
    fn create(memory_type: i32, bytes: &[u8]) -> (AmfPtr<BufferVtbl>, Arc<Calls>) {
        let calls = Arc::new(Calls::default());
        let raw = Box::into_raw(Box::new(Self {
            vtbl: &VTBL,
            references: AtomicU32::new(1),
            memory_type,
            bytes: bytes.to_vec(),
            calls: Arc::clone(&calls),
        }));
        // SAFETY: `raw` is a live object that starts with a pointer to a
        // `BufferVtbl` and holds the one reference handed over here.
        let buffer = unsafe { AmfPtr::from_raw(raw.cast::<Buffer>()) }.expect("non-null");
        (buffer, calls)
    }
}

// Every function below is only reachable through `VTBL`, which is only
// installed in `FakeBuffer`s, so its `this` is always a live `FakeBuffer`.
// That is the invariant behind each `unsafe` block in them.

extern "system" fn acquire(this: *mut c_void) -> AmfLong {
    // SAFETY: `this` is a live `FakeBuffer` (see above).
    let buffer = unsafe { &*this.cast::<FakeBuffer>() };
    AmfLong::try_from(buffer.references.fetch_add(1, Ordering::AcqRel) + 1).unwrap_or(AmfLong::MAX)
}

extern "system" fn release(this: *mut c_void) -> AmfLong {
    // SAFETY: `this` is a live `FakeBuffer` (see above).
    let left = unsafe { &*this.cast::<FakeBuffer>() }
        .references
        .fetch_sub(1, Ordering::AcqRel)
        - 1;
    if left == 0 {
        // SAFETY: the last reference is gone, so nothing else uses the
        // object, which `create` allocated as a `Box<FakeBuffer>`.
        let buffer = unsafe { Box::from_raw(this.cast::<FakeBuffer>()) };
        buffer.calls.freed.fetch_add(1, Ordering::AcqRel);
    }
    AmfLong::try_from(left).unwrap_or(AmfLong::MAX)
}

extern "system" fn query_interface(
    _this: *mut c_void,
    _interface_id: *const Guid,
    _out: *mut *mut c_void,
) -> RawResult {
    sys::AMF_NO_INTERFACE
}

extern "system" fn set_property(_this: *mut c_void, _name: PCWSTR, _value: Variant) -> RawResult {
    sys::AMF_NOT_FOUND
}

extern "system" fn get_property(
    _this: *mut c_void,
    _name: PCWSTR,
    _value: *mut Variant,
) -> RawResult {
    sys::AMF_NOT_FOUND
}

extern "system" fn has_property(_this: *mut c_void, _name: PCWSTR) -> u8 {
    0
}

extern "system" fn get_property_count(_this: *mut c_void) -> usize {
    0
}

extern "system" fn get_property_at(
    _this: *mut c_void,
    _index: usize,
    _name: *mut u16,
    _name_size: usize,
    _value: *mut Variant,
) -> RawResult {
    sys::AMF_NOT_FOUND
}

extern "system" fn get_memory_type(this: *mut c_void) -> i32 {
    // SAFETY: `this` is a live `FakeBuffer` (see above).
    unsafe { &*this.cast::<FakeBuffer>() }.memory_type
}

extern "system" fn set_pts(_this: *mut c_void, _pts: AmfPts) {}

extern "system" fn get_pts(_this: *mut c_void) -> AmfPts {
    0
}

extern "system" fn get_size(this: *mut Buffer) -> usize {
    // SAFETY: `this` is a live `FakeBuffer` (see above).
    unsafe { &*this.cast::<FakeBuffer>() }.bytes.len()
}

extern "system" fn get_native(this: *mut Buffer) -> *mut c_void {
    // SAFETY: `this` is a live `FakeBuffer` (see above).
    let buffer = unsafe { &*this.cast::<FakeBuffer>() };
    buffer.calls.get_native.fetch_add(1, Ordering::AcqRel);
    if buffer.memory_type == sys::AMF_MEMORY_HOST {
        buffer.bytes.as_ptr().cast_mut().cast()
    } else {
        // What a device buffer returns: an object pointer, not data. Reading
        // `GetSize` bytes from it would run off the end of the object.
        this.cast()
    }
}

/// A `const`, not a `static`: the unused slots are raw pointers, which a
/// `static` may not hold. `&VTBL` is promoted to a `'static` reference.
const VTBL: BufferVtbl = BufferVtbl {
    base: DataVtbl {
        base: PropertyStorageVtbl {
            base: InterfaceVtbl {
                acquire,
                release,
                query_interface,
            },
            set_property,
            get_property,
            has_property,
            get_property_count,
            get_property_at,
            clear: ptr::null(),
            add_to: ptr::null(),
            copy_to: ptr::null(),
            add_observer: ptr::null(),
            remove_observer: ptr::null(),
        },
        get_memory_type,
        duplicate: ptr::null(),
        convert: ptr::null(),
        interop: ptr::null(),
        get_data_type: ptr::null(),
        is_reusable: ptr::null(),
        set_pts,
        get_pts,
        set_duration: set_pts,
        get_duration: ptr::null(),
    },
    set_size: ptr::null(),
    get_size,
    get_native,
    add_observer_buffer: ptr::null(),
    remove_observer_buffer: ptr::null(),
};

#[test]
fn a_host_memory_buffer_gives_its_bytes() {
    let (buffer, calls) = FakeBuffer::create(sys::AMF_MEMORY_HOST, &[0x12, 0x00, 0x32, 0x05]);
    assert_eq!(buffer.memory_type(), sys::AMF_MEMORY_HOST);
    assert_eq!(
        buffer.bytes().expect("host memory"),
        [0x12, 0x00, 0x32, 0x05]
    );
    drop(buffer);
    assert_eq!(calls.freed.load(Ordering::Acquire), 1);
}

#[test]
fn an_empty_host_memory_buffer_gives_no_bytes() {
    let (buffer, _calls) = FakeBuffer::create(sys::AMF_MEMORY_HOST, &[]);
    assert!(buffer.bytes().expect("host memory").is_empty());
}

#[test]
fn a_buffer_outside_host_memory_is_refused_without_touching_its_native_pointer() {
    let (buffer, calls) = FakeBuffer::create(AMF_MEMORY_DX11, &[1, 2, 3, 4]);
    let error = buffer.bytes().expect_err("not host memory");
    assert!(
        matches!(error, Error::UnexpectedOutput(message) if message.contains("host memory")),
        "{error:?}"
    );
    assert_eq!(calls.get_native.load(Ordering::Acquire), 0);
    drop(buffer);
    assert_eq!(calls.freed.load(Ordering::Acquire), 1);
}
