//! `AMFSurfaceObserver` implemented in Rust: ties the lifetime of a caller's
//! keep-alive guard to the AMF surface that wraps the caller's texture.
//!
//! `CreateSurfaceFromDX11Native` takes an observer and calls its
//! `OnSurfaceDataRelease` once, when the `AMFSurface` object is destroyed,
//! that is when the last AMF component has let go of the texture. The observer
//! is not reference counted; it only has to stay valid until that call.
//!
//! AMF makes that call from inside its own code: inside `QueryOutput` or
//! `Terminate` on the encoder's thread (every release measured on the
//! RX 9070 XT), or possibly on one of its worker threads. No code of the
//! caller may run there: a panic unwinding out of the callback would abort
//! the process, and a guard that blocks could deadlock against whatever AMF
//! holds at that moment. So the callback only *parks* the guard, and the
//! encoder's thread drops parked guards between its AMF calls.
//!
//! Each wrapped surface gets one [`Node`]. A node is a heap object whose first
//! field is the vtable pointer AMF expects. Its ownership moves like this:
//!
//! 1. [`SurfaceTracker::wrap`] takes a node from the free list (or allocates
//!    one), stores the guard in it and turns the `Box` into a raw pointer.
//! 2. AMF holds that pointer for as long as the surface lives.
//! 3. [`on_surface_data_release`] turns the pointer back into a `Box` and
//!    pushes it, guard still inside, onto the parked list.
//! 4. [`SurfaceTracker::release_parked`], called by the encoder on its own
//!    thread, drops the guards of all parked nodes and returns the nodes to
//!    the free list.
//!
//! Nodes are recycled so that steady-state encoding allocates nothing here.
//!
//! When the encoder is dropped the tracker is closed: it releases what is
//! parked and marks the list as orphaned. Should AMF destroy a surface after
//! that (it did not in any test), nobody is left to do step 4, so the
//! callback starts a short-lived thread that does it.

use std::any::Any;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

use super::ptr::AmfPtr;
use super::sys::{self, ContextVtbl, SurfaceObserverVtbl, SurfaceVtbl};
use crate::error::Error;

/// The vtable AMF calls through. One static instance serves every node.
static OBSERVER_VTBL: SurfaceObserverVtbl = SurfaceObserverVtbl {
    on_surface_data_release,
};

/// One observer. `#[repr(C)]` with the vtable pointer first, so a
/// `*mut Node` is a valid `AMFSurfaceObserver*`.
#[repr(C)]
struct Node {
    vtbl: *const SurfaceObserverVtbl,
    /// Set while AMF holds the node: the list the node is parked on when
    /// AMF lets go of it.
    owner: Option<Arc<Shared>>,
    /// The caller's guard, from `wrap` until the encoder's thread drops it.
    keep_alive: Option<Box<dyn Send>>,
}

// SAFETY: `vtbl` only ever points to the immutable static `OBSERVER_VTBL`,
// `owner` is an `Arc` of state made of atomics and a mutex, and the guard is
// `Send`, so moving a node to another thread is sound. AMF may run the
// release callback on its own threads, which is why this is needed.
unsafe impl Send for Node {}

/// What the release callback and the tracker share.
#[derive(Default)]
struct Shared {
    parked: Mutex<Parked>,
    wrapped: AtomicU64,
    released: AtomicU64,
    /// Guards whose `Drop` panicked.
    guard_panics: AtomicU64,
}

/// Nodes AMF has given back whose guards have not been dropped yet.
///
/// The mutex around this is only ever held for a push, a swap or a take:
/// never across an AMF call, a Direct3D call or a guard's `Drop`. The
/// callback therefore cannot be kept waiting by anything the caller does.
#[derive(Default)]
struct Parked {
    #[expect(
        clippy::vec_box,
        reason = "each node's heap allocation is what gets lent to AMF as a raw pointer and reused; the Vec only parks the boxes"
    )]
    nodes: Vec<Box<Node>>,
    /// The tracker is closed: nobody collects `nodes` unless the callback
    /// arranges it.
    orphaned: bool,
}

/// Counts of surfaces handed to AMF and given back by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceCounts {
    /// Surfaces created over the encoder's lifetime.
    pub wrapped: u64,
    /// Surfaces AMF has destroyed. The keep-alive guard of each is dropped
    /// on the encoder's thread, no later than the encoder's next call.
    pub released: u64,
}

impl SurfaceCounts {
    /// Surfaces AMF still holds.
    #[must_use]
    pub fn outstanding(&self) -> u64 {
        self.wrapped.saturating_sub(self.released)
    }
}

/// Creates observed AMF surfaces and releases their guards. Owned by the
/// encoder and used on the encoder's thread only.
#[derive(Default)]
pub(crate) struct SurfaceTracker {
    shared: Arc<Shared>,
    /// Nodes not lent to AMF, kept so that wrapping a texture does not
    /// allocate once the pool has warmed up.
    #[expect(
        clippy::vec_box,
        reason = "each node's heap allocation is what gets lent to AMF as a raw pointer and reused; the Vec only parks the boxes"
    )]
    free: Vec<Box<Node>>,
    /// Swapped with the parked list, so that collecting it neither allocates
    /// nor holds the lock while guards are dropped.
    #[expect(
        clippy::vec_box,
        reason = "holds the boxes of the parked list for a moment; see `Parked::nodes`"
    )]
    collected: Vec<Box<Node>>,
}

impl SurfaceTracker {
    pub(crate) fn counts(&self) -> SurfaceCounts {
        self.shared.counts()
    }

    /// Guards whose `Drop` panicked so far.
    pub(crate) fn guard_panics(&self) -> u64 {
        self.shared.guard_panics.load(Ordering::Acquire)
    }

    /// Wraps `texture` in an AMF surface. `keep_alive` is parked when AMF
    /// destroys the surface, or dropped before this returns if wrapping
    /// fails.
    pub(crate) fn wrap(
        &mut self,
        context: &AmfPtr<ContextVtbl>,
        texture: &ID3D11Texture2D,
        keep_alive: Box<dyn Send>,
    ) -> Result<AmfPtr<SurfaceVtbl>, Error> {
        let raw = self.lend(keep_alive);
        // SAFETY: `raw` is a `Node`, which is `#[repr(C)]` and starts with a
        // pointer to an `AMFSurfaceObserverVtbl`, so it is laid out as an
        // `AMFSurfaceObserver`. It stays valid until AMF calls
        // `on_surface_data_release`, because only that function (or the
        // failure path just below) takes it back.
        let created = unsafe { context.create_surface_from_dx11_native(texture, raw.cast()) };
        match created {
            Ok(surface) => {
                self.shared.wrapped.fetch_add(1, Ordering::AcqRel);
                Ok(surface)
            }
            Err(error) => {
                // SAFETY: no surface was created, so AMF holds no copy of
                // `raw` and will never call the observer; ownership of the
                // node is still ours.
                let mut node = unsafe { Box::from_raw(raw) };
                node.owner = None;
                self.shared.drop_guard(node.keep_alive.take());
                self.free.push(node);
                Err(error)
            }
        }
    }

    /// Puts `keep_alive` in a node and gives the node up as the raw observer
    /// pointer AMF is handed. Whoever receives the pointer owns the node.
    fn lend(&mut self, keep_alive: Box<dyn Send>) -> *mut Node {
        let mut node = self.free.pop().unwrap_or_else(|| {
            Box::new(Node {
                vtbl: &OBSERVER_VTBL,
                owner: None,
                keep_alive: None,
            })
        });
        node.owner = Some(Arc::clone(&self.shared));
        node.keep_alive = Some(keep_alive);
        Box::into_raw(node)
    }

    /// Drops a guard that never reached AMF, with the same panic containment
    /// as the guards that did.
    pub(crate) fn discard(&self, keep_alive: Box<dyn Send>) {
        self.shared.drop_guard(Some(keep_alive));
    }

    /// Drops the guard of every surface AMF has destroyed since the last
    /// call. Must be called on the encoder's thread, outside any AMF call.
    pub(crate) fn release_parked(&mut self) {
        self.collect(Collect::KeepOpen);
    }

    /// Releases what is parked and stops collecting: from now on a surface
    /// AMF destroys releases its guard by itself (see the module docs).
    /// Returns the final counts; surfaces still outstanding are ones AMF has
    /// not let go of.
    pub(crate) fn close(&mut self) -> SurfaceCounts {
        self.collect(Collect::Close);
        self.shared.counts()
    }

    fn collect(&mut self, mode: Collect) {
        {
            let mut parked = self.shared.lock_parked();
            if mode == Collect::Close {
                parked.orphaned = true;
            }
            if parked.nodes.is_empty() {
                return;
            }
            core::mem::swap(&mut parked.nodes, &mut self.collected);
        }
        for mut node in self.collected.drain(..) {
            self.shared.drop_guard(node.keep_alive.take());
            self.free.push(node);
        }
    }
}

impl Drop for SurfaceTracker {
    fn drop(&mut self) {
        self.close();
    }
}

/// Whether collecting the parked list also ends the tracker's duty to do so.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Collect {
    KeepOpen,
    Close,
}

impl Shared {
    fn counts(&self) -> SurfaceCounts {
        SurfaceCounts {
            wrapped: self.wrapped.load(Ordering::Acquire),
            released: self.released.load(Ordering::Acquire),
        }
    }

    fn lock_parked(&self) -> MutexGuard<'_, Parked> {
        // Nothing can panic while the lock is held, so it is never poisoned;
        // recovering anyway keeps this free of a panic path.
        self.parked.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Drops one guard. A panic in its `Drop` stops here: it is reported and
    /// counted, and neither unwinds into the encoder nor keeps the guards
    /// after it from being dropped.
    fn drop_guard(&self, guard: Option<Box<dyn Send>>) {
        let Some(guard) = guard else {
            return;
        };
        if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(move || drop(guard))) {
            let panics = self.guard_panics.fetch_add(1, Ordering::AcqRel) + 1;
            tracing::error!(
                panic = panic_message(payload.as_ref()),
                panics,
                "a keep-alive guard panicked while being dropped"
            );
            // The payload is the caller's too, and dropping it could panic
            // again. Leaking it is the only way to be sure it does not.
            core::mem::forget(payload);
        }
    }

    /// Drops the guards parked on an orphaned list. Runs on a thread of its
    /// own, started by the callback.
    fn release_orphans(&self) {
        let nodes = core::mem::take(&mut self.lock_parked().nodes);
        if nodes.is_empty() {
            return;
        }
        tracing::warn!(
            surfaces = nodes.len(),
            "AMF released input surfaces after their encoder was dropped"
        );
        for mut node in nodes {
            self.drop_guard(node.keep_alive.take());
        }
    }
}

/// The text of a panic payload, when it is one of the two usual types.
fn panic_message(payload: &(dyn Any + Send)) -> &str {
    if let Some(text) = payload.downcast_ref::<&'static str>() {
        text
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text
    } else {
        "(not a string)"
    }
}

/// Starts the thread that releases the guards of an orphaned list.
///
/// The thread owns a reference to `shared`, so the list outlives every node
/// parked on it. If no thread can be started the reference is leaked
/// instead: the guards are then never dropped, which is the lesser evil
/// compared with dropping them here, inside AMF's call.
fn release_orphans_on_a_thread(shared: Arc<Shared>) {
    let keep = Arc::clone(&shared);
    let spawned = thread::Builder::new()
        .name("rc-amf-late-guards".to_owned())
        .spawn(move || shared.release_orphans());
    if spawned.is_err() {
        core::mem::forget(keep);
    }
}

/// `AMFSurfaceObserver::OnSurfaceDataRelease`.
///
/// Runs inside AMF, on whatever thread destroys the surface. It moves the
/// node onto the parked list and does nothing else: it runs no code of the
/// caller, waits for nothing but the list's own lock (see [`Parked`]) and
/// has no path that can unwind.
///
/// # Safety
///
/// Called only by AMF, with the observer pointer that
/// [`SurfaceTracker::wrap`] registered, once per surface, while destroying
/// that surface.
// ohmyrust:allow UNDOCUMENTED_UNSAFE reason="declares the callback AMF calls; AMF's obligations are the Safety section above and the body's one unsafe block has its own SAFETY comment"
unsafe extern "system" fn on_surface_data_release(
    this: *mut sys::SurfaceObserver,
    _surface: *mut sys::Surface,
) {
    if this.is_null() {
        return;
    }
    // SAFETY: `this` is the pointer `wrap` produced with `Box::into_raw` and
    // registered for exactly this surface. AMF calls the observer once per
    // surface and never touches the pointer again, so ownership of the node
    // returns to us here.
    let mut node = unsafe { Box::from_raw(this.cast::<Node>()) };
    let Some(shared) = node.owner.take() else {
        // `lend` always sets the owner, so this cannot happen. If it did,
        // dropping the node would run the guard's `Drop` right here, which
        // is the one thing this function must never do; leak it instead.
        core::mem::forget(node);
        return;
    };
    shared.released.fetch_add(1, Ordering::AcqRel);
    let orphaned = {
        let mut parked = shared.lock_parked();
        parked.nodes.push(node);
        parked.orphaned
    };
    if orphaned {
        release_orphans_on_a_thread(shared);
    }
    // Otherwise the tracker collects the node. Dropping `shared` here runs
    // no guard even if it is the last reference: a list that is not orphaned
    // is emptied by the tracker when it closes, and an orphaned one is kept
    // alive by the thread started above.
}

impl core::fmt::Debug for SurfaceTracker {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SurfaceTracker")
            .field("counts", &self.counts())
            .field("guard_panics", &self.guard_panics())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;
