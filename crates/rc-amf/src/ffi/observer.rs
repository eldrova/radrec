//! `AMFSurfaceObserver` implemented in Rust: ties the lifetime of a caller's
//! keep-alive guard to the AMF surface that wraps the caller's texture.
//!
//! `CreateSurfaceFromDX11Native` takes an observer and calls its
//! `OnSurfaceDataRelease` once, when the `AMFSurface` object is destroyed,
//! that is when the last AMF component has let go of the texture. The observer
//! is not reference counted; it only has to stay valid until that call.
//!
//! Each wrapped surface gets one [`Node`]. A node is a heap object whose first
//! field is the vtable pointer AMF expects. Its ownership moves like this:
//!
//! 1. [`SurfaceTracker::wrap`] takes a node from the free list (or allocates
//!    one), stores the guard in it and turns the `Box` into a raw pointer.
//! 2. AMF holds that pointer for as long as the surface lives.
//! 3. [`on_surface_data_release`] turns the pointer back into a `Box`, drops
//!    the guard and returns the node to the free list.
//!
//! Nodes are recycled so that steady-state encoding allocates nothing here.
//! A node in flight keeps the tracker alive through an `Arc`, so an encoder
//! can be dropped while AMF still holds surfaces.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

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
    /// Set while AMF holds the node; keeps the free list it returns to alive.
    tracker: Option<Arc<Shared>>,
    /// The caller's guard, dropped when AMF releases the surface.
    keep_alive: Option<Box<dyn Send>>,
}

// SAFETY: `vtbl` only ever points to the immutable static `OBSERVER_VTBL`,
// `Shared` is `Sync` (see below) and the guard is `Send`, so moving a node to
// another thread is sound. AMF may run the release callback on its own
// threads, which is why this is needed.
unsafe impl Send for Node {}

#[derive(Default)]
struct Shared {
    /// Nodes not lent to AMF, kept so that wrapping a texture does not
    /// allocate once the pool has warmed up.
    #[expect(
        clippy::vec_box,
        reason = "each node's heap allocation is what gets lent to AMF as a raw pointer and reused; the Vec only parks the boxes"
    )]
    free: Mutex<Vec<Box<Node>>>,
    wrapped: AtomicU64,
    released: AtomicU64,
}

/// Counts of surfaces handed to AMF and given back by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceCounts {
    /// Surfaces created over the encoder's lifetime.
    pub wrapped: u64,
    /// Surfaces AMF has destroyed (keep-alive guards dropped).
    pub released: u64,
}

impl SurfaceCounts {
    /// Surfaces AMF still holds.
    #[must_use]
    pub fn outstanding(&self) -> u64 {
        self.wrapped.saturating_sub(self.released)
    }
}

/// Creates observed AMF surfaces and tracks their release.
#[derive(Clone, Default)]
pub(crate) struct SurfaceTracker(Arc<Shared>);

impl SurfaceTracker {
    pub(crate) fn counts(&self) -> SurfaceCounts {
        SurfaceCounts {
            wrapped: self.0.wrapped.load(Ordering::Acquire),
            released: self.0.released.load(Ordering::Acquire),
        }
    }

    /// Wraps `texture` in an AMF surface. `keep_alive` is dropped when AMF
    /// destroys the surface, or before this returns if wrapping fails.
    pub(crate) fn wrap(
        &self,
        context: &AmfPtr<ContextVtbl>,
        texture: &ID3D11Texture2D,
        keep_alive: Box<dyn Send>,
    ) -> Result<AmfPtr<SurfaceVtbl>, Error> {
        let recycled = self
            .0
            .free
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop();
        let mut node = recycled.unwrap_or_else(|| {
            Box::new(Node {
                vtbl: &OBSERVER_VTBL,
                tracker: None,
                keep_alive: None,
            })
        });
        node.tracker = Some(Arc::clone(&self.0));
        node.keep_alive = Some(keep_alive);
        let raw = Box::into_raw(node);

        // SAFETY: `raw` is a `Node`, which is `#[repr(C)]` and starts with a
        // pointer to an `AMFSurfaceObserverVtbl`, so it is laid out as an
        // `AMFSurfaceObserver`. It stays valid until AMF calls
        // `on_surface_data_release`, because only that function (or the
        // failure path just below) frees it.
        let created = unsafe { context.create_surface_from_dx11_native(texture, raw.cast()) };
        match created {
            Ok(surface) => {
                self.0.wrapped.fetch_add(1, Ordering::AcqRel);
                Ok(surface)
            }
            Err(error) => {
                // SAFETY: no surface was created, so AMF holds no copy of
                // `raw` and will never call the observer; ownership of the
                // node is still ours.
                let mut node = unsafe { Box::from_raw(raw) };
                node.keep_alive = None;
                node.tracker = None;
                self.0.recycle(node);
                Err(error)
            }
        }
    }
}

impl Shared {
    fn recycle(&self, node: Box<Node>) {
        self.free
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(node);
    }
}

/// `AMFSurfaceObserver::OnSurfaceDataRelease`.
///
/// # Safety
///
/// Called only by AMF, with the observer pointer that
/// [`SurfaceTracker::wrap`] registered, once per surface, while destroying
/// that surface.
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
    let keep_alive = node.keep_alive.take();
    let tracker = node.tracker.take();
    // Drop the caller's guard first and outside the free-list lock: it runs
    // caller code.
    drop(keep_alive);
    if let Some(shared) = tracker {
        shared.released.fetch_add(1, Ordering::AcqRel);
        shared.recycle(node);
    }
}

impl core::fmt::Debug for SurfaceTracker {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SurfaceTracker")
            .field("counts", &self.counts())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    struct Flag(Arc<AtomicBool>);

    impl Drop for Flag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    /// Drives the callback the way AMF does, without a GPU: hand a node out
    /// as a raw pointer, then call the vtable function on it.
    #[test]
    fn release_callback_drops_the_guard_and_recycles_the_node() {
        let tracker = SurfaceTracker::default();
        let dropped = Arc::new(AtomicBool::new(false));

        let node = Box::new(Node {
            vtbl: &OBSERVER_VTBL,
            tracker: Some(Arc::clone(&tracker.0)),
            keep_alive: Some(Box::new(Flag(Arc::clone(&dropped)))),
        });
        tracker.0.wrapped.fetch_add(1, Ordering::AcqRel);
        let raw = Box::into_raw(node);
        assert_eq!(tracker.counts().outstanding(), 1);
        assert!(!dropped.load(Ordering::Acquire));

        // SAFETY: `raw` is a leaked `Node`; reading its vtable and calling the
        // callback once mirrors what AMF does when it destroys a surface.
        unsafe {
            let observer = raw.cast::<sys::SurfaceObserver>();
            ((*(*observer).vtbl).on_surface_data_release)(observer, core::ptr::null_mut());
        }

        assert!(dropped.load(Ordering::Acquire));
        assert_eq!(tracker.counts().outstanding(), 0);
        assert_eq!(tracker.counts().released, 1);
        let free = tracker.0.free.lock().expect("free list");
        assert_eq!(free.len(), 1);
        assert!(free.iter().all(|node| node.tracker.is_none()));
    }

    #[test]
    fn node_starts_with_the_vtable_pointer() {
        assert_eq!(core::mem::offset_of!(Node, vtbl), 0);
    }
}
