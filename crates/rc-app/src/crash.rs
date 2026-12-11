//! Leaves a trace in the log when the process dies of a hardware exception (an access
//! violation inside a driver or system library, for instance), which the panic hook never sees.
//!
//! The filter only records where it happened and lets Windows continue with what it would do
//! anyway (end the process). It is best effort: it runs in a process that is already broken.
#![expect(unsafe_code, reason = "unhandled exception filter FFI")]

use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::Diagnostics::Debug::{EXCEPTION_POINTERS, SetUnhandledExceptionFilter};
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};
use windows::core::PCWSTR;

/// `EXCEPTION_CONTINUE_SEARCH`: carry on as if this filter did not exist.
const CONTINUE_SEARCH: i32 = 0;

pub fn install() {
    // SAFETY: registers a function that stays valid for the life of the process.
    unsafe { SetUnhandledExceptionFilter(Some(on_unhandled_exception)) };
}

unsafe extern "system" fn on_unhandled_exception(info: *const EXCEPTION_POINTERS) -> i32 {
    // SAFETY: Windows passes a valid EXCEPTION_POINTERS whose record pointer is valid for the
    // duration of the call; both are checked for null before being read.
    let (code, address) = unsafe {
        match info.as_ref().and_then(|info| info.ExceptionRecord.as_ref()) {
            Some(record) => (record.ExceptionCode.0, record.ExceptionAddress.addr()),
            None => return CONTINUE_SEARCH,
        }
    };
    let mut module = HMODULE::default();
    let mut name = [0u16; 260];
    // SAFETY: with FROM_ADDRESS the "name" argument is an address inside the module looked
    // for and is never dereferenced as a string; the out-pointer and buffer are live locals.
    let len = unsafe {
        let found = GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(address as *const u16),
            &raw mut module,
        );
        if found.is_ok() {
            GetModuleFileNameW(Some(module), &mut name)
        } else {
            0
        }
    };
    let module_name = String::from_utf16_lossy(name.get(..len as usize).unwrap_or_default());
    tracing::error!(
        code = format_args!("{code:#010x}"),
        address = format_args!("{address:#x}"),
        module = %module_name,
        offset = format_args!("{:#x}", address.wrapping_sub(module.0.addr())),
        thread = std::thread::current().name().unwrap_or("?"),
        "fatal exception; the process is ending"
    );
    // Separately, so the line above is in the log even if walking the stack fails.
    let backtrace = std::backtrace::Backtrace::force_capture();
    tracing::error!(%backtrace, "fatal exception: stack");
    CONTINUE_SEARCH
}
