//! Reference-counted smart pointer for AMF interfaces.
//!
//! AMF objects are not COM objects (their base interface is `AMFInterface`,
//! with `Acquire`/`Release` instead of `IUnknown`), so the `windows` crate's
//! smart pointers cannot manage them. [`AmfPtr`] is the one place in this
//! crate where `Acquire` and `Release` are called.

use core::ffi::c_void;
use core::ptr::NonNull;

use super::sys::{
    AMF_NO_INTERFACE, AMF_OK, Guid, InterfaceVtable, InterfaceVtbl, Object, RawResult,
};

/// Owns one reference to an AMF object whose vtable is `V`.
///
/// Invariant: `self.0` points to a live AMF object whose vtable has the layout
/// `V`, and this value owns exactly one of the object's references. The
/// vtable itself is static data inside `amfrt64.dll`, which this crate never
/// unloads.
pub(crate) struct AmfPtr<V: InterfaceVtable>(NonNull<Object<V>>);

impl<V: InterfaceVtable> AmfPtr<V> {
    /// Takes ownership of one reference. Returns `None` for a null pointer.
    ///
    /// # Safety
    ///
    /// `raw` must be null, or point to a live AMF object whose vtable has the
    /// layout `V` and of which the caller owns one reference. That reference
    /// is transferred to the returned value.
    // ohmyrust:allow UNDOCUMENTED_UNSAFE reason="declares an unsafe fn; the caller's obligations are the Safety section above and each call site justifies them"
    pub(crate) unsafe fn from_raw(raw: *mut Object<V>) -> Option<Self> {
        NonNull::new(raw).map(Self)
    }

    pub(crate) fn as_raw(&self) -> *mut Object<V> {
        self.0.as_ptr()
    }

    pub(crate) fn as_void(&self) -> *mut c_void {
        self.0.as_ptr().cast()
    }

    pub(crate) fn vtbl(&self) -> &V {
        // SAFETY: by the type invariant `self.0` is a live object, its first
        // field is a valid pointer to a `V`, and the vtable outlives `self`.
        unsafe { &*(*self.0.as_ptr()).vtbl }
    }

    fn interface(&self) -> &InterfaceVtbl {
        // SAFETY: as in `vtbl`; `V: InterfaceVtable` guarantees the vtable
        // starts with an `InterfaceVtbl`, so the cast reads a valid prefix.
        unsafe { &*(*self.0.as_ptr()).vtbl.cast::<InterfaceVtbl>() }
    }

    /// `QueryInterface` for the interface identified by `interface_id`.
    ///
    /// # Safety
    ///
    /// `interface_id` must be the IID of an interface whose vtable has the
    /// layout `U`.
    // ohmyrust:allow UNDOCUMENTED_UNSAFE reason="declares an unsafe fn; the caller's obligations are the Safety section above and each call site justifies them"
    pub(crate) unsafe fn query<U: InterfaceVtable>(
        &self,
        interface_id: &Guid,
    ) -> Result<AmfPtr<U>, RawResult> {
        let mut out: *mut c_void = core::ptr::null_mut();
        let query_interface = self.interface().query_interface;
        // SAFETY: `self` is a live object, `interface_id` and `out` are valid
        // for the duration of the call.
        let result = unsafe { query_interface(self.as_void(), interface_id, &mut out) };
        if result != AMF_OK {
            return Err(result);
        }
        // SAFETY: on AMF_OK `out` holds a new reference to the same object
        // seen through the requested interface, whose vtable is `U` by this
        // function's contract.
        unsafe { AmfPtr::from_raw(out.cast::<Object<U>>()) }.ok_or(AMF_NO_INTERFACE)
    }
}

/// Only the base interface can be cloned. A pointer to a context or a
/// component is therefore the crate's single handle to that object, which
/// is what their `Send` implementations (see `objects.rs`) rely on.
impl Clone for AmfPtr<InterfaceVtbl> {
    fn clone(&self) -> Self {
        // SAFETY: `self` is a live object; `Acquire` adds the reference the
        // new `AmfPtr` will own.
        unsafe { (self.interface().acquire)(self.as_void()) };
        Self(self.0)
    }
}

impl<V: InterfaceVtable> Drop for AmfPtr<V> {
    fn drop(&mut self) {
        // SAFETY: `self` owns one reference to a live object and gives it up
        // here; the pointer is not used afterwards.
        unsafe { (self.interface().release)(self.as_void()) };
    }
}

impl<V: InterfaceVtable> core::fmt::Debug for AmfPtr<V> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("AmfPtr").field(&self.0).finish()
    }
}
