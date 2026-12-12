//! Leaves a trace when the process dies of a hardware exception (an access violation inside a
//! driver or system library, for instance), which the panic hook never sees.
//!
//! The filter runs on the thread that crashed, in a process that is already broken: that
//! thread may have been holding the heap lock, the loader lock or the log's mutex. So the
//! filter itself takes no lock and allocates nothing. It formats one line into a buffer on its
//! stack and appends it to `crash.log`, through a handle that was opened when the filter was
//! installed, with a single `WriteFile`.
//!
//! Everything that could block (finding the module's name takes the loader lock, the ordinary
//! log takes its mutex) is left to a helper thread that was started in advance and is only
//! woken. The filter waits for it for [`HELPER_WAIT_MS`] and then lets Windows carry on with
//! what it would do anyway, which is to end the process. If the helper gets stuck, the line in
//! `crash.log` is already on its way to the disk and the process still dies.
#![expect(unsafe_code, reason = "unhandled exception filter FFI")]

use std::ffi::c_void;
use std::fmt::Write as _;
use std::os::windows::io::IntoRawHandle as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};

use windows::Win32::Foundation::{HANDLE, HMODULE};
use windows::Win32::Storage::FileSystem::WriteFile;
use windows::Win32::System::Diagnostics::Debug::{EXCEPTION_POINTERS, SetUnhandledExceptionFilter};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentThreadId, INFINITE, SetEvent, WaitForSingleObject,
};
use windows::core::PCWSTR;

/// `EXCEPTION_CONTINUE_SEARCH`: carry on as if this filter did not exist.
const CONTINUE_SEARCH: i32 = 0;
/// How long the filter gives the helper thread before the process is allowed to die.
const HELPER_WAIT_MS: u32 = 300;

/// The handle of `crash.log`, opened for appending; null when it could not be opened.
static LOG: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
/// Auto-reset events: "a crash has been recorded" and "the helper is done with it".
static REQUEST: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static DONE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
/// Only the first crash is recorded; a second thread crashing meanwhile changes nothing.
static ENTERED: AtomicBool = AtomicBool::new(false);
/// What the filter found, for the helper thread.
static CODE: AtomicU32 = AtomicU32::new(0);
static ADDRESS: AtomicUsize = AtomicUsize::new(0);
static MODULE_BASE: AtomicUsize = AtomicUsize::new(0);
static THREAD_ID: AtomicU32 = AtomicU32::new(0);

/// Installs the filter. `dir` is where `crash.log` goes (the log folder).
pub fn install(dir: &Path) {
    let path = dir.join("crash.log");
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        // The handle is never closed: it must be usable until the process ends.
        Ok(file) => LOG.store(file.into_raw_handle(), Ordering::Release),
        Err(error) => tracing::warn!(path = %path.display(), %error, "crash log cannot be opened"),
    }
    // SAFETY: plain calls without pointers; the handles are kept for the life of the process.
    let events = unsafe {
        (
            CreateEventW(None, false, false, PCWSTR::null()),
            CreateEventW(None, false, false, PCWSTR::null()),
        )
    };
    if let (Ok(request), Ok(done)) = events {
        let helper = std::thread::Builder::new()
            .name("rc-crash".into())
            .spawn(describe_crashes);
        match helper {
            Ok(_thread) => {
                REQUEST.store(request.0, Ordering::Release);
                DONE.store(done.0, Ordering::Release);
            }
            Err(error) => tracing::warn!(%error, "crash helper thread could not be started"),
        }
    }
    // SAFETY: registers a function that stays valid for the life of the process.
    unsafe { SetUnhandledExceptionFilter(Some(on_unhandled_exception)) };
}

/// A line of text in a fixed buffer. Text that does not fit is cut off; writing never fails
/// and never allocates.
struct Line {
    bytes: [u8; 256],
    len: usize,
}

impl Line {
    const fn new() -> Self {
        Self {
            bytes: [0; 256],
            len: 0,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or_default()
    }
}

impl std::fmt::Write for Line {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        let free = self.bytes.get_mut(self.len..).unwrap_or_default();
        let taken = text.len().min(free.len());
        if let (Some(to), Some(from)) = (free.get_mut(..taken), text.as_bytes().get(..taken)) {
            to.copy_from_slice(from);
            self.len += taken;
        }
        Ok(())
    }
}

/// Formats the crash line. No allocation: `core::fmt` writes integers digit by digit.
fn crash_line(
    time: (u16, u16, u16, u16, u16, u16),
    code: u32,
    address: usize,
    module_base: usize,
    thread_id: u32,
) -> Line {
    let mut line = Line::new();
    let (year, month, day, hour, minute, second) = time;
    // `Line` never reports an error.
    write!(
        line,
        "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} fatal exception \
         code={code:#010x} address={address:#x} module_base={module_base:#x} offset={:#x} \
         thread_id={thread_id} pid={}\r\n",
        address.wrapping_sub(module_base),
        std::process::id(),
    )
    .unwrap_or(());
    line
}

// SAFETY: only Windows calls this, as the unhandled-exception filter, with a pointer that is
// valid for the duration of the call; the body checks it for null before reading through it.
unsafe extern "system" fn on_unhandled_exception(info: *const EXCEPTION_POINTERS) -> i32 {
    // SAFETY: Windows passes a valid EXCEPTION_POINTERS whose record pointer is valid for the
    // duration of the call; both are checked for null before being read.
    let (code, address) = unsafe {
        match info.as_ref().and_then(|info| info.ExceptionRecord.as_ref()) {
            Some(record) => (record.ExceptionCode.0, record.ExceptionAddress.addr()),
            None => return CONTINUE_SEARCH,
        }
    };
    if ENTERED.swap(true, Ordering::AcqRel) {
        return CONTINUE_SEARCH;
    }
    // Which module the address is in, without the loader: the base of the mapping it belongs
    // to is the module's handle.
    let mut region = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: `region` is a live local of the size passed; the address is only looked up in the
    // process's memory map, never dereferenced.
    let found = unsafe {
        VirtualQuery(
            Some(address as *const c_void),
            &raw mut region,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    let module_base = if found == 0 {
        0
    } else {
        region.AllocationBase.addr()
    };
    // SAFETY: both calls take no pointers and no locks.
    let (thread_id, now) = unsafe { (GetCurrentThreadId(), GetLocalTime()) };
    let line = crash_line(
        (
            now.wYear,
            now.wMonth,
            now.wDay,
            now.wHour,
            now.wMinute,
            now.wSecond,
        ),
        // Exception codes are shown as the unsigned values the documentation lists.
        u32::from_ne_bytes(code.to_ne_bytes()),
        address,
        module_base,
        thread_id,
    );
    let log = LOG.load(Ordering::Acquire);
    if !log.is_null() {
        let mut written = 0_u32;
        // SAFETY: `log` is a file handle that is never closed, the buffer is a live local and
        // `written` receives the count. A failed write cannot be reported anywhere.
        let appended = unsafe {
            WriteFile(
                HANDLE(log),
                Some(line.as_bytes()),
                Some(&raw mut written),
                None,
            )
        };
        drop(appended);
    }

    // The rest may block; a thread that is not part of the wreck does it.
    let (request, done) = (
        REQUEST.load(Ordering::Acquire),
        DONE.load(Ordering::Acquire),
    );
    if !request.is_null() && !done.is_null() {
        CODE.store(u32::from_ne_bytes(code.to_ne_bytes()), Ordering::Release);
        ADDRESS.store(address, Ordering::Release);
        MODULE_BASE.store(module_base, Ordering::Release);
        THREAD_ID.store(thread_id, Ordering::Release);
        // SAFETY: both are event handles created at install time and never closed.
        unsafe {
            if SetEvent(HANDLE(request)).is_ok() {
                WaitForSingleObject(HANDLE(done), HELPER_WAIT_MS);
            }
        }
    }
    CONTINUE_SEARCH
}

/// The helper thread: sleeps until the filter has recorded a crash, then says in the ordinary
/// log what can be found out about it.
fn describe_crashes() {
    loop {
        let (request, done) = (
            REQUEST.load(Ordering::Acquire),
            DONE.load(Ordering::Acquire),
        );
        if request.is_null() || done.is_null() {
            // `install` has not stored the handles yet.
            std::thread::sleep(std::time::Duration::from_millis(50));
            continue;
        }
        // SAFETY: an event handle created at install time and never closed.
        unsafe { WaitForSingleObject(HANDLE(request), INFINITE) };
        let address = ADDRESS.load(Ordering::Acquire);
        let module_base = MODULE_BASE.load(Ordering::Acquire);
        let mut name = [0u16; 260];
        let len = if module_base == 0 {
            0
        } else {
            // SAFETY: the base address of a mapped module is its handle; the buffer is a live
            // local. A value that is not a module makes the call fail, which is handled.
            unsafe { GetModuleFileNameW(Some(HMODULE(module_base as *mut c_void)), &mut name) }
        };
        let module = String::from_utf16_lossy(
            name.get(..usize::try_from(len).unwrap_or(0))
                .unwrap_or_default(),
        );
        tracing::error!(
            code = format_args!("{:#010x}", CODE.load(Ordering::Acquire)),
            address = format_args!("{address:#x}"),
            module = %module,
            offset = format_args!("{:#x}", address.wrapping_sub(module_base)),
            thread_id = THREAD_ID.load(Ordering::Acquire),
            "fatal exception; the process is ending (also recorded in crash.log)"
        );
        // SAFETY: an event handle created at install time and never closed.
        if let Err(error) = unsafe { SetEvent(HANDLE(done)) } {
            tracing::debug!(%error, "the crash filter could not be told the helper is done");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_crash_line_is_formatted_without_a_heap() {
        let line = crash_line(
            (2026, 3, 7, 9, 5, 1),
            0xC000_0005,
            0x7FFA_1234_5678,
            0x7FFA_1230_0000,
            4242,
        );
        let text = std::str::from_utf8(line.as_bytes()).unwrap();
        assert!(text.starts_with(
            "2026-03-07 09:05:01 fatal exception code=0xc0000005 address=0x7ffa12345678 \
             module_base=0x7ffa12300000 offset=0x45678 thread_id=4242 pid="
        ));
        assert!(text.ends_with("\r\n"));
    }

    #[test]
    fn a_line_that_does_not_fit_is_cut_not_overrun() {
        let mut line = Line::new();
        for _ in 0..100 {
            write!(line, "0123456789").unwrap();
        }
        assert_eq!(line.as_bytes().len(), 256);
        assert!(line.as_bytes().ends_with(b"012345"));
    }

    #[test]
    fn the_module_of_an_address_is_found_without_the_loader() {
        let mut region = MEMORY_BASIC_INFORMATION::default();
        let address = the_module_of_an_address_is_found_without_the_loader as *const c_void;
        // SAFETY: `region` is a live local of the size passed.
        let found = unsafe {
            VirtualQuery(
                Some(address),
                &raw mut region,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        assert_ne!(found, 0);
        let base = region.AllocationBase.addr();
        assert!(base != 0 && base <= address.addr());
        // The base is the test executable's module handle.
        let mut name = [0u16; 260];
        // SAFETY: as in `describe_crashes`.
        let len = unsafe { GetModuleFileNameW(Some(HMODULE(base as *mut c_void)), &mut name) };
        let module = String::from_utf16_lossy(&name[..len as usize]);
        assert!(module.to_ascii_lowercase().ends_with(".exe"), "{module}");
    }
}
