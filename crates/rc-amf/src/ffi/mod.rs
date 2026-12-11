//! The unsafe boundary of the crate: everything that touches `amfrt64.dll`.
//!
//! * [`sys`]: object layouts and vtables, transcribed from the AMF headers.
//! * [`ptr`]: the reference-counted smart pointer for AMF objects.
//! * [`variant`]: `AMFVariantStruct` to and from a safe value type.
//! * [`objects`]: one safe method per vtable call this crate makes.
//! * [`observer`]: `AMFSurfaceObserver` implemented in Rust.
//!
//! The rest of the crate is written against the safe methods exposed here.

pub(crate) mod objects;
pub(crate) mod observer;
pub(crate) mod ptr;
pub(crate) mod sys;
pub(crate) mod variant;
