//! Loading `amfrt64.dll` and reaching its factory.

use core::fmt;
use core::ptr::{self, NonNull};
use std::sync::{Mutex, PoisonError};

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{PCWSTR, s, w};

use crate::error::{Error, check};
use crate::ffi::ptr::AmfPtr;
use crate::ffi::sys::{self, ComponentVtbl, ContextVtbl};
use crate::props;

/// Serialises every call made through the factory and trace singletons. AMF
/// documents components as thread-safe but says nothing about the factory,
/// so this crate does not rely on it. The lock is only taken while creating
/// or configuring objects, never per frame.
static FACTORY_LOCK: Mutex<()> = Mutex::new(());

/// The AMF runtime, installed in System32 by the Radeon driver.
const DLL_NAME: PCWSTR = w!("amfrt64.dll");

/// A version of the AMF runtime or headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AmfVersion {
    pub major: u16,
    pub minor: u16,
    pub release: u16,
    pub build: u16,
}

impl AmfVersion {
    /// The version of the AMF headers this crate was written against.
    pub const HEADERS: Self = Self::from_raw(sys::HEADER_VERSION);

    /// Splits an `AMF_FULL_VERSION` value (four 16-bit fields).
    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        // The mask makes the cast lossless.
        const fn field(raw: u64, shift: u32) -> u16 {
            ((raw >> shift) & 0xFFFF) as u16
        }
        Self {
            major: field(raw, 48),
            minor: field(raw, 32),
            release: field(raw, 16),
            build: field(raw, 0),
        }
    }
}

impl fmt::Display for AmfVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}.{}.{}.{}",
            self.major, self.minor, self.release, self.build
        )
    }
}

/// Verbosity of AMF's own diagnostic trace (`AMF_TRACE_*` in Trace.h).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceLevel {
    Error,
    Warning,
    Info,
    Debug,
    Trace,
    /// Disable the writer.
    Off,
}

impl TraceLevel {
    const fn raw(self) -> i32 {
        match self {
            Self::Error => 0,
            Self::Warning => 1,
            Self::Info => 2,
            Self::Debug => 3,
            Self::Trace => 4,
            Self::Off => 100,
        }
    }
}

/// The loaded AMF runtime.
///
/// `amfrt64.dll` is loaded from the system directory and is never unloaded:
/// AMF runs worker threads inside it and gives no way to know when they are
/// gone. Loading it again is cheap and returns the same factory.
pub struct AmfRuntime {
    factory: NonNull<sys::Factory>,
    version: AmfVersion,
}

// SAFETY: the factory is a process-wide singleton inside the DLL with no
// thread affinity (no COM apartment, no thread-local state in its contract),
// so the pointer may be used from any thread. Every call through it is made
// under `FACTORY_LOCK`, so sharing `&AmfRuntime` between threads cannot run
// two factory calls at once either.
unsafe impl Send for AmfRuntime {}
// SAFETY: see `Send` above; all access is serialised by `FACTORY_LOCK`.
unsafe impl Sync for AmfRuntime {}

impl AmfRuntime {
    /// Loads `amfrt64.dll` and initialises AMF.
    pub fn load() -> Result<Self, Error> {
        // SAFETY: the name is a NUL-terminated literal. Loading from System32
        // only keeps a planted DLL next to the executable from being picked.
        let loaded = unsafe { LoadLibraryExW(DLL_NAME, None, LOAD_LIBRARY_SEARCH_SYSTEM32) };
        let module: HMODULE = loaded.map_err(Error::LoadLibrary)?;

        // SAFETY: `module` is a valid handle that is never freed; the name is
        // a NUL-terminated literal.
        let query_version = unsafe { GetProcAddress(module, s!("AMFQueryVersion")) }
            .ok_or(Error::MissingExport("AMFQueryVersion"))?;
        // SAFETY: `module` is a valid handle that is never freed; the name is
        // a NUL-terminated literal.
        let init = unsafe { GetProcAddress(module, s!("AMFInit")) }
            .ok_or(Error::MissingExport("AMFInit"))?;

        // SAFETY: `AMFQueryVersion` is documented (Factory.h) with exactly the
        // signature `QueryVersionFn`; the export of that name in the vendor's
        // runtime has it. `GetProcAddress` returns every export as the same
        // generic function pointer type, and Rust has no checked conversion
        // between function pointer types: `transmute` is the one the standard
        // library documents for this, and it at least verifies that both are
        // pointer sized.
        // ohmyrust:allow TRANSMUTE_USAGE reason="GetProcAddress yields an untyped export address; asserting its documented C signature has no checked form (From and bytemuck do not cover fn pointers)"
        let query_version: sys::QueryVersionFn = unsafe { core::mem::transmute(query_version) };
        // SAFETY: likewise, `AMFInit` is documented (Factory.h) with exactly
        // the signature `InitFn`.
        // ohmyrust:allow TRANSMUTE_USAGE reason="GetProcAddress yields an untyped export address; asserting its documented C signature has no checked form (From and bytemuck do not cover fn pointers)"
        let init: sys::InitFn = unsafe { core::mem::transmute(init) };

        let _guard = FACTORY_LOCK.lock().unwrap_or_else(PoisonError::into_inner);

        let mut raw_version = 0u64;
        // SAFETY: `raw_version` is a valid out-pointer.
        check("AMFQueryVersion", unsafe {
            query_version(&mut raw_version)
        })?;

        let mut factory = ptr::null_mut();
        // SAFETY: `factory` is a valid out-pointer. The version passed is the
        // one of the headers the vtable layouts in `sys` come from, which is
        // how the runtime is told which ABI the caller expects.
        check("AMFInit", unsafe {
            init(sys::HEADER_VERSION, &mut factory)
        })?;
        let factory = NonNull::new(factory).ok_or(Error::amf("AMFInit", sys::AMF_NO_INTERFACE))?;

        let version = AmfVersion::from_raw(raw_version);
        tracing::debug!(%version, "AMF runtime loaded");
        Ok(Self { factory, version })
    }

    /// The version of the installed runtime (`AMFQueryVersion`).
    #[must_use]
    pub fn version(&self) -> AmfVersion {
        self.version
    }

    fn factory_vtbl(&self) -> &sys::FactoryVtbl {
        // SAFETY: `factory` came from a successful `AMFInit`; the singleton
        // and its vtable live as long as the DLL, which is never unloaded.
        unsafe { &*(*self.factory.as_ptr()).vtbl }
    }

    /// Creates an AMF context bound to `device`.
    pub(crate) fn create_context(
        &self,
        device: &ID3D11Device,
    ) -> Result<AmfPtr<ContextVtbl>, Error> {
        const CALL: &str = "AMFFactory::CreateContext";
        let _guard = FACTORY_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let mut context = ptr::null_mut();
        let create_context = self.factory_vtbl().create_context;
        // SAFETY: the factory is valid (see `factory_vtbl`) and `context` is
        // a valid out-pointer.
        let result = unsafe { create_context(self.factory.as_ptr(), &mut context) };
        check(CALL, result)?;
        // SAFETY: on AMF_OK `context` is an `AMFContext*` with one reference
        // owned by the caller.
        let context = unsafe { AmfPtr::from_raw(context) };
        let context = context.ok_or(Error::amf(CALL, sys::AMF_NO_INTERFACE))?;
        context.init_dx11(device)?;
        Ok(context)
    }

    /// Creates the hardware AV1 encoder component on `context`. It is not
    /// initialised yet.
    pub(crate) fn create_av1_encoder(
        &self,
        context: &AmfPtr<ContextVtbl>,
    ) -> Result<AmfPtr<ComponentVtbl>, Error> {
        const CALL: &str = "AMFFactory::CreateComponent(AMFVideoEncoderHW_AV1)";
        self.create_component(context, props::ENCODER_AV1_ID, CALL)
    }

    /// Creates AMF's video converter (the scaler) on `context`. It is not
    /// initialised yet.
    pub(crate) fn create_video_converter(
        &self,
        context: &AmfPtr<ContextVtbl>,
    ) -> Result<AmfPtr<ComponentVtbl>, Error> {
        const CALL: &str = "AMFFactory::CreateComponent(AMFVideoConverter)";
        self.create_component(context, props::VIDEO_CONVERTER_ID, CALL)
    }

    /// Creates the hardware H.264 encoder component on `context`. It is not
    /// initialised yet.
    pub(crate) fn create_h264_encoder(
        &self,
        context: &AmfPtr<ContextVtbl>,
    ) -> Result<AmfPtr<ComponentVtbl>, Error> {
        const CALL: &str = "AMFFactory::CreateComponent(AMFVideoEncoderVCE_AVC)";
        self.create_component(context, props::ENCODER_H264_ID, CALL)
    }

    /// `AMFFactory::CreateComponent` for the component named `id`, which
    /// must be a NUL-terminated literal. `call` names it in errors.
    fn create_component(
        &self,
        context: &AmfPtr<ContextVtbl>,
        id: windows::core::PCWSTR,
        call: &'static str,
    ) -> Result<AmfPtr<ComponentVtbl>, Error> {
        let _guard = FACTORY_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let mut component = ptr::null_mut();
        // SAFETY: the factory and `context` are valid, the id is a
        // NUL-terminated literal and `component` is a valid out-pointer.
        let result = unsafe {
            (self.factory_vtbl().create_component)(
                self.factory.as_ptr(),
                context.as_raw(),
                id,
                &mut component,
            )
        };
        check(call, result)?;
        // SAFETY: on AMF_OK `component` is an `AMFComponent*` with one
        // reference owned by the caller.
        unsafe { AmfPtr::from_raw(component) }.ok_or(Error::amf(call, sys::AMF_NO_INTERFACE))
    }

    /// Routes AMF's own diagnostics to the console at `level`, or turns the
    /// console writer off. Meant for the command-line tools; AMF's messages
    /// explain rejected configurations far better than its result codes.
    pub fn set_console_trace(&self, level: TraceLevel) -> Result<(), Error> {
        const CONSOLE: PCWSTR = w!("Console");
        let _guard = FACTORY_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let mut trace: *mut sys::Trace = ptr::null_mut();
        // SAFETY: the factory is valid and `trace` is a valid out-pointer.
        let result = unsafe { (self.factory_vtbl().get_trace)(self.factory.as_ptr(), &mut trace) };
        check("AMFFactory::GetTrace", result)?;
        if trace.is_null() {
            return Err(Error::amf("AMFFactory::GetTrace", sys::AMF_NO_INTERFACE));
        }
        // SAFETY: `trace` is the trace singleton, valid for the life of the
        // DLL; its vtable starts with the slots declared in `TraceVtbl`. The
        // writer id is a NUL-terminated literal.
        unsafe {
            let vtbl = &*(*trace).vtbl;
            let enable = u8::from(level != TraceLevel::Off);
            (vtbl.enable_writer)(trace, CONSOLE, enable);
            if level != TraceLevel::Off {
                (vtbl.set_writer_level)(trace, CONSOLE, level.raw());
                (vtbl.set_global_level)(trace, level.raw());
            }
        }
        Ok(())
    }
}

impl fmt::Debug for AmfRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AmfRuntime")
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_fields_are_split_and_ordered() {
        let version = AmfVersion::from_raw(sys::make_version(1, 5, 3, 7));
        assert_eq!(
            version,
            AmfVersion {
                major: 1,
                minor: 5,
                release: 3,
                build: 7
            }
        );
        assert_eq!(version.to_string(), "1.5.3.7");
        assert_eq!(AmfVersion::HEADERS.to_string(), "1.5.3.0");
        assert!(AmfVersion::from_raw(sys::make_version(1, 4, 36, 0)) < AmfVersion::HEADERS);
    }
}
