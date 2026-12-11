//! Raising the pacing thread's priority and putting it back.

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, GetThreadPriority, OpenThread, SetThreadPriority,
    THREAD_PRIORITY, THREAD_PRIORITY_HIGHEST, THREAD_QUERY_LIMITED_INFORMATION,
    THREAD_SET_LIMITED_INFORMATION,
};

/// The priority the pacing thread is raised to.
const RAISED: THREAD_PRIORITY = THREAD_PRIORITY_HIGHEST;
/// What `GetThreadPriority` returns when it fails.
const PRIORITY_UNKNOWN: i32 = 0x7fff_ffff;

/// The calling thread's priority, when it is below [`RAISED`] and so worth
/// raising. `None` when it is already that high (a caller's own choice is
/// never lowered) or cannot be read.
fn raisable_priority() -> Option<i32> {
    // SAFETY: the pseudo-handle from `GetCurrentThread` is always valid for
    // the calling thread.
    let current = unsafe { GetThreadPriority(GetCurrentThread()) };
    (current != PRIORITY_UNKNOWN && current < RAISED.0).then_some(current)
}

/// Runs `wait` with the calling thread raised to [`RAISED`] and puts the
/// thread's own priority back before returning.
pub(crate) fn raised_during<T>(wait: impl FnOnce() -> T) -> T {
    let Some(original) = raisable_priority() else {
        return wait();
    };
    // SAFETY: the pseudo-handle is always valid for the calling thread.
    let raised = unsafe { SetThreadPriority(GetCurrentThread(), RAISED) };
    let result = wait();
    if raised.is_ok() {
        let original = THREAD_PRIORITY(original);
        // SAFETY: as above. `original` is a value the system reported for
        // this thread a moment ago.
        let restored = unsafe { SetThreadPriority(GetCurrentThread(), original) };
        if let Err(error) = restored {
            tracing::warn!(%error, "the pacing thread's priority could not be restored");
        }
    }
    result
}

/// The thread whose priority is currently raised for pacing. Dropping the
/// value, on any thread, restores the priority that thread had before.
#[derive(Debug)]
pub(crate) struct RaisedThread {
    id: u32,
    /// What to put back and through which handle; `None` when the thread
    /// was left alone (it already ran at [`RAISED`] or above, or the system
    /// refused). Held only to be dropped.
    _restore: Option<Restore>,
}

#[derive(Debug)]
struct Restore {
    /// A real handle to the thread (not the pseudo-handle), so the priority
    /// can be restored from whichever thread drops the capture.
    handle: HANDLE,
    original: i32,
}

// SAFETY: a thread handle is a process-wide reference to a kernel object. It
// may be used and closed from any thread, and `Restore` is only reachable
// through its owner, which hands out no copies of the handle.
unsafe impl Send for Restore {}

impl RaisedThread {
    /// Raises the calling thread to [`RAISED`].
    pub(crate) fn raise_current() -> Self {
        // SAFETY: no arguments; reads the calling thread's id.
        let id = unsafe { GetCurrentThreadId() };
        Self {
            id,
            _restore: Self::raise(id),
        }
    }

    fn raise(id: u32) -> Option<Restore> {
        let original = raisable_priority()?;
        let access = THREAD_SET_LIMITED_INFORMATION | THREAD_QUERY_LIMITED_INFORMATION;
        // SAFETY: no pointers are passed; `id` is the calling thread's id,
        // so the thread exists.
        let handle = match unsafe { OpenThread(access, false, id) } {
            Ok(handle) => handle,
            Err(error) => {
                tracing::warn!(%error, "the pacing thread could not be opened; its priority is unchanged");
                return None;
            }
        };
        // SAFETY: `handle` was just opened with the right to set the
        // thread's priority.
        match unsafe { SetThreadPriority(handle, RAISED) } {
            Ok(()) => Some(Restore { handle, original }),
            Err(error) => {
                tracing::warn!(%error, "the pacing thread's priority could not be raised");
                // SAFETY: `handle` is open, owned here and not used again.
                let _ = unsafe { CloseHandle(handle) };
                None
            }
        }
    }

    /// True when the calling thread is the one this value describes.
    pub(crate) fn is_current(&self) -> bool {
        // SAFETY: no arguments; reads the calling thread's id.
        self.id == unsafe { GetCurrentThreadId() }
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        // The thread may have ended (its handle stays valid) or its owner
        // may have chosen another priority since; only undo our own change.
        // SAFETY: `self.handle` is an open handle owned by `self`, with the
        // rights to read and set the thread's priority.
        let current = unsafe { GetThreadPriority(self.handle) };
        if current == RAISED.0 {
            let original = THREAD_PRIORITY(self.original);
            // SAFETY: as above; `original` is a priority the system reported
            // for this thread.
            let restored = unsafe { SetThreadPriority(self.handle, original) };
            if let Err(error) = restored {
                tracing::debug!(%error, "the pacing thread's priority could not be restored");
            }
        }
        // SAFETY: the handle was opened by `raise`, is owned by `self` and
        // is closed exactly once, here.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::System::Threading::{
        THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_NORMAL, THREAD_PRIORITY_TIME_CRITICAL,
    };

    use super::*;

    fn current() -> i32 {
        // SAFETY: the pseudo-handle is always valid for the calling thread.
        unsafe { GetThreadPriority(GetCurrentThread()) }
    }

    fn set(priority: THREAD_PRIORITY) {
        // SAFETY: the pseudo-handle is always valid for the calling thread.
        unsafe { SetThreadPriority(GetCurrentThread(), priority) }.unwrap();
    }

    /// Each test runs on a thread of its own: the test harness's threads
    /// must not be left with a changed priority.
    fn on_a_fresh_thread(test: impl FnOnce() + Send + 'static) {
        std::thread::spawn(test).join().unwrap();
    }

    #[test]
    fn raising_is_undone_on_drop() {
        on_a_fresh_thread(|| {
            set(THREAD_PRIORITY_ABOVE_NORMAL);
            let raised = RaisedThread::raise_current();
            assert!(raised.is_current());
            assert_eq!(current(), THREAD_PRIORITY_HIGHEST.0);
            drop(raised);
            assert_eq!(current(), THREAD_PRIORITY_ABOVE_NORMAL.0);
        });
    }

    #[test]
    fn dropping_on_another_thread_restores_the_raised_thread() {
        on_a_fresh_thread(|| {
            let raised = RaisedThread::raise_current();
            assert_eq!(current(), THREAD_PRIORITY_HIGHEST.0);
            let elsewhere = std::thread::spawn(move || {
                assert!(!raised.is_current());
                assert_eq!(current(), THREAD_PRIORITY_NORMAL.0);
                drop(raised);
            });
            elsewhere.join().unwrap();
            assert_eq!(current(), THREAD_PRIORITY_NORMAL.0);
        });
    }

    #[test]
    fn a_thread_that_ended_is_restored_without_fuss() {
        let raised = std::thread::spawn(RaisedThread::raise_current)
            .join()
            .unwrap();
        assert!(!raised.is_current());
        drop(raised);
    }

    #[test]
    fn a_higher_priority_chosen_by_the_caller_is_left_alone() {
        on_a_fresh_thread(|| {
            set(THREAD_PRIORITY_TIME_CRITICAL);
            let raised = RaisedThread::raise_current();
            assert_eq!(current(), THREAD_PRIORITY_TIME_CRITICAL.0);
            drop(raised);
            assert_eq!(current(), THREAD_PRIORITY_TIME_CRITICAL.0);
            assert_eq!(raised_during(current), THREAD_PRIORITY_TIME_CRITICAL.0);
        });
    }

    #[test]
    fn a_priority_changed_after_raising_is_not_overwritten() {
        on_a_fresh_thread(|| {
            let raised = RaisedThread::raise_current();
            set(THREAD_PRIORITY_ABOVE_NORMAL);
            drop(raised);
            assert_eq!(current(), THREAD_PRIORITY_ABOVE_NORMAL.0);
        });
    }

    #[test]
    fn raised_during_covers_only_the_closure() {
        on_a_fresh_thread(|| {
            assert_eq!(current(), THREAD_PRIORITY_NORMAL.0);
            assert_eq!(raised_during(current), THREAD_PRIORITY_HIGHEST.0);
            assert_eq!(current(), THREAD_PRIORITY_NORMAL.0);
        });
    }
}
