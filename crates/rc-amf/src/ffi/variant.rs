//! Conversion between `AMFVariantStruct` and a safe value type.

use core::ffi::c_void;

use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::PCWSTR;

use super::ptr::AmfPtr;
use super::sys::{self, InterfaceVtbl, Variant};

/// The value of an AMF property, as a safe Rust type.
#[derive(Debug, Clone, PartialEq)]
pub enum PropertyValue {
    Empty,
    Bool(bool),
    Int64(i64),
    Double(f64),
    Float(f32),
    Size {
        width: i32,
        height: i32,
    },
    Rate {
        num: u32,
        den: u32,
    },
    Ratio {
        num: u32,
        den: u32,
    },
    Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    },
    Text(String),
    /// An AMF object (for example the `Av1ExtraData` buffer).
    Interface,
    /// A variant type this crate does not decode; holds `AMF_VARIANT_TYPE`.
    Other(i32),
}

impl core::fmt::Display for PropertyValue {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Empty => f.write_str("<empty>"),
            Self::Bool(value) => write!(f, "{value}"),
            Self::Int64(value) => write!(f, "{value}"),
            Self::Double(value) => write!(f, "{value}"),
            Self::Float(value) => write!(f, "{value}"),
            Self::Size { width, height } => write!(f, "{width}x{height}"),
            Self::Rate { num, den } | Self::Ratio { num, den } => write!(f, "{num}/{den}"),
            Self::Rect {
                left,
                top,
                right,
                bottom,
            } => write!(f, "({left},{top})-({right},{bottom})"),
            Self::Text(text) => write!(f, "\"{text}\""),
            Self::Interface => f.write_str("<interface>"),
            Self::Other(kind) => write!(f, "<variant type {kind}>"),
        }
    }
}

impl PropertyValue {
    /// Builds the raw variant for a value this crate sets. Only plain-data
    /// kinds can be set; the others return `None`.
    pub(crate) fn to_raw(&self) -> Option<Variant> {
        // Start from a fully initialised union so that no byte AMF copies is
        // uninitialised; writing a `Copy` union member is safe.
        let mut raw = Variant::empty();
        match *self {
            Self::Bool(value) => {
                raw.kind = sys::AMF_VARIANT_BOOL;
                raw.value.bool_value = u8::from(value);
            }
            Self::Int64(value) => {
                raw.kind = sys::AMF_VARIANT_INT64;
                raw.value.int64_value = value;
            }
            Self::Double(value) => {
                raw.kind = sys::AMF_VARIANT_DOUBLE;
                raw.value.double_value = value;
            }
            Self::Float(value) => {
                raw.kind = sys::AMF_VARIANT_FLOAT;
                raw.value.float_value = value;
            }
            Self::Size { width, height } => {
                raw.kind = sys::AMF_VARIANT_SIZE;
                raw.value.size = sys::Size { width, height };
            }
            Self::Rate { num, den } => {
                raw.kind = sys::AMF_VARIANT_RATE;
                raw.value.rate = sys::Rate { num, den };
            }
            Self::Ratio { num, den } => {
                raw.kind = sys::AMF_VARIANT_RATIO;
                raw.value.rate = sys::Rate { num, den };
            }
            _ => return None,
        }
        Some(raw)
    }
}

/// A variant filled in by AMF (`GetProperty`, `GetPropertyAt`), which may own
/// a string allocation or an interface reference. Dropping it frees them,
/// like `AMFVariantClear`.
pub(crate) struct OwnedVariant(Variant);

impl OwnedVariant {
    /// Wraps a variant AMF wrote into an out-parameter.
    ///
    /// # Safety
    ///
    /// `raw` must be `Variant::empty()` or a variant AMF filled in for the
    /// caller, whose resources (string memory, interface reference) the
    /// caller owns and has not released.
    // ohmyrust:allow UNDOCUMENTED_UNSAFE reason="declares an unsafe fn; the caller's obligations are the Safety section above and each call site justifies them"
    pub(crate) unsafe fn from_raw(raw: Variant) -> Self {
        Self(raw)
    }

    /// Decodes the value. Strings are copied.
    pub(crate) fn value(&self) -> PropertyValue {
        let value = &self.0.value;
        // SAFETY: every arm reads the union member selected by the type tag
        // AMF set, which is the member AMF initialised. The string pointers
        // are NUL-terminated allocations owned by `self` (see `from_raw`),
        // which is what `CStr::from_ptr` and `PCWSTR::as_wide` need to find
        // the end, and neither result outlives this call.
        unsafe {
            match self.0.kind {
                sys::AMF_VARIANT_EMPTY => PropertyValue::Empty,
                sys::AMF_VARIANT_BOOL => PropertyValue::Bool(value.bool_value != 0),
                sys::AMF_VARIANT_INT64 => PropertyValue::Int64(value.int64_value),
                sys::AMF_VARIANT_DOUBLE => PropertyValue::Double(value.double_value),
                sys::AMF_VARIANT_FLOAT => PropertyValue::Float(value.float_value),
                sys::AMF_VARIANT_SIZE => PropertyValue::Size {
                    width: value.size.width,
                    height: value.size.height,
                },
                sys::AMF_VARIANT_RATE => PropertyValue::Rate {
                    num: value.rate.num,
                    den: value.rate.den,
                },
                sys::AMF_VARIANT_RATIO => PropertyValue::Ratio {
                    num: value.rate.num,
                    den: value.rate.den,
                },
                sys::AMF_VARIANT_RECT => PropertyValue::Rect {
                    left: value.rect.left,
                    top: value.rect.top,
                    right: value.rect.right,
                    bottom: value.rect.bottom,
                },
                sys::AMF_VARIANT_STRING if !value.string_value.is_null() => {
                    let text = core::ffi::CStr::from_ptr(value.string_value.cast());
                    PropertyValue::Text(text.to_string_lossy().into_owned())
                }
                sys::AMF_VARIANT_WSTRING if !value.wstring_value.is_null() => {
                    let text = PCWSTR(value.wstring_value.cast_const());
                    PropertyValue::Text(String::from_utf16_lossy(text.as_wide()))
                }
                sys::AMF_VARIANT_INTERFACE => PropertyValue::Interface,
                other => PropertyValue::Other(other),
            }
        }
    }

    /// A new reference to the interface held by an `AMF_VARIANT_INTERFACE`.
    pub(crate) fn interface(&self) -> Option<AmfPtr<InterfaceVtbl>> {
        if self.0.kind != sys::AMF_VARIANT_INTERFACE {
            return None;
        }
        // SAFETY: the tag says `interface` is the initialised member.
        let raw = unsafe { self.0.value.interface };
        // SAFETY: `raw` is null or a live AMF object of which `self` owns a
        // reference. `ManuallyDrop` keeps that reference with `self`; the
        // clone acquires a separate one for the caller.
        let borrowed = core::mem::ManuallyDrop::new(unsafe { AmfPtr::from_raw(raw) }?);
        Some(AmfPtr::clone(&borrowed))
    }
}

impl Drop for OwnedVariant {
    fn drop(&mut self) {
        match self.0.kind {
            sys::AMF_VARIANT_STRING | sys::AMF_VARIANT_WSTRING => {
                // SAFETY: for both tags the union holds one pointer at the
                // same offset; AMF allocated it with `CoTaskMemAlloc`
                // (`amf_variant_alloc` in Platform.h) and `self` owns it.
                // `CoTaskMemFree` accepts null.
                unsafe {
                    let memory: *const c_void = self.0.value.string_value.cast();
                    CoTaskMemFree(Some(memory));
                }
            }
            sys::AMF_VARIANT_INTERFACE => {
                // SAFETY: the tag says `interface` is initialised; `self`
                // owns one reference to it, released by dropping the
                // `AmfPtr`.
                drop(unsafe { AmfPtr::from_raw(self.0.value.interface) });
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(value: &PropertyValue) -> PropertyValue {
        let raw = value.to_raw().expect("settable value");
        // SAFETY: a plain-data variant owns no resources.
        unsafe { OwnedVariant::from_raw(raw) }.value()
    }

    #[test]
    fn plain_values_round_trip() {
        for value in [
            PropertyValue::Bool(true),
            PropertyValue::Bool(false),
            PropertyValue::Int64(-7),
            PropertyValue::Int64(i64::MAX),
            PropertyValue::Double(1.5),
            PropertyValue::Float(0.25),
            PropertyValue::Size {
                width: 2560,
                height: 1440,
            },
            PropertyValue::Rate { num: 60, den: 1 },
            PropertyValue::Ratio { num: 16, den: 9 },
        ] {
            assert_eq!(round_trip(&value), value);
        }
    }

    #[test]
    fn non_settable_values_have_no_raw_form() {
        assert!(PropertyValue::Empty.to_raw().is_none());
        assert!(PropertyValue::Interface.to_raw().is_none());
        assert!(PropertyValue::Text("x".into()).to_raw().is_none());
    }

    #[test]
    fn empty_variant_decodes_as_empty_and_has_no_interface() {
        // SAFETY: an empty variant owns no resources.
        let variant = unsafe { OwnedVariant::from_raw(Variant::empty()) };
        assert_eq!(variant.value(), PropertyValue::Empty);
        assert!(variant.interface().is_none());
    }

    #[test]
    fn wide_string_variants_are_copied() {
        let mut wide: Vec<u16> = "Av1Usage\0".encode_utf16().collect();
        let mut raw = Variant::empty();
        raw.kind = sys::AMF_VARIANT_WSTRING;
        raw.value.wstring_value = wide.as_mut_ptr();
        // `ManuallyDrop`: the string belongs to `wide`, not to AMF's
        // allocator, so the variant must not free it.
        // SAFETY: the tag matches the member written above, which points to
        // a NUL-terminated string that outlives the variant.
        let variant = core::mem::ManuallyDrop::new(unsafe { OwnedVariant::from_raw(raw) });
        assert_eq!(variant.value(), PropertyValue::Text("Av1Usage".into()));
    }
}
