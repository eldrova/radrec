//! Drives the release callback the way AMF does, without a GPU: a node is
//! lent out as a raw observer pointer and the vtable function is called on
//! it, from this thread or another one.

use std::thread::ThreadId;
use std::time::{Duration, Instant};

use super::*;

/// Where a [`Flag`] was dropped, if it has been.
type DroppedOn = Arc<Mutex<Option<ThreadId>>>;

/// A guard that records the thread it is dropped on.
struct Flag(DroppedOn);

impl Drop for Flag {
    fn drop(&mut self) {
        *self.0.lock().expect("flag") = Some(thread::current().id());
    }
}

fn flag() -> (Box<Flag>, DroppedOn) {
    let dropped = DroppedOn::default();
    (Box::new(Flag(Arc::clone(&dropped))), dropped)
}

fn dropped_on(flag: &DroppedOn) -> Option<ThreadId> {
    *flag.lock().expect("flag")
}

/// A guard whose `Drop` panics.
struct Bomb;

impl Drop for Bomb {
    #[expect(
        clippy::panic,
        reason = "the test subject is a guard that panics while being dropped"
    )]
    fn drop(&mut self) {
        panic!("keep-alive guard panicked on purpose");
    }
}

/// A node in AMF's hands.
struct Lent(*mut Node);

// SAFETY: the pointer owns a `Node`, which is `Send`; the wrapper only
// exists to carry it to the thread that plays AMF.
unsafe impl Send for Lent {}

impl Lent {
    /// What AMF does when it destroys the surface: one call through the
    /// observer's vtable.
    fn amf_destroys_the_surface(self) {
        let observer = self.0.cast::<sys::SurfaceObserver>();
        // SAFETY: the pointer came from `lend` and is handed back exactly
        // once (`self` is consumed), as the callback's contract requires.
        unsafe { ((*(*observer).vtbl).on_surface_data_release)(observer, core::ptr::null_mut()) };
    }
}

/// `SurfaceTracker::wrap` without the AMF call in the middle.
fn lend(tracker: &mut SurfaceTracker, guard: Box<dyn Send>) -> Lent {
    let raw = tracker.lend(guard);
    tracker.shared.wrapped.fetch_add(1, Ordering::AcqRel);
    Lent(raw)
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn the_callback_parks_the_guard_and_the_tracker_drops_it() {
    let mut tracker = SurfaceTracker::default();
    let (guard, dropped) = flag();
    let lent = lend(&mut tracker, guard);
    assert_eq!(tracker.counts().outstanding(), 1);

    lent.amf_destroys_the_surface();
    // AMF has let go, but no caller code has run inside its call.
    assert_eq!(tracker.counts().outstanding(), 0);
    assert_eq!(tracker.counts().released, 1);
    assert_eq!(dropped_on(&dropped), None);
    assert!(tracker.free.is_empty());

    tracker.release_parked();
    assert_eq!(dropped_on(&dropped), Some(thread::current().id()));
    assert_eq!(tracker.free.len(), 1);
    assert!(
        tracker
            .free
            .iter()
            .all(|node| node.owner.is_none() && node.keep_alive.is_none())
    );
}

#[test]
fn a_release_on_an_amf_thread_is_dropped_on_the_trackers_thread() {
    let mut tracker = SurfaceTracker::default();
    let (guard, dropped) = flag();
    let lent = lend(&mut tracker, guard);

    thread::spawn(move || lent.amf_destroys_the_surface())
        .join()
        .expect("the callback must not panic");
    assert_eq!(tracker.counts().outstanding(), 0);
    assert_eq!(dropped_on(&dropped), None);

    tracker.release_parked();
    assert_eq!(dropped_on(&dropped), Some(thread::current().id()));
}

#[test]
fn a_guard_that_panics_is_contained_and_the_others_are_still_dropped() {
    let mut tracker = SurfaceTracker::default();
    let (first, first_dropped) = flag();
    let (last, last_dropped) = flag();
    let lent = [
        lend(&mut tracker, first),
        lend(&mut tracker, Box::new(Bomb)),
        lend(&mut tracker, last),
    ];

    // Nothing unwinds out of the callback: it does not run the guard.
    for node in lent {
        node.amf_destroys_the_surface();
    }
    assert_eq!(tracker.guard_panics(), 0);

    // Nothing unwinds out of the collection either.
    tracker.release_parked();
    assert_eq!(tracker.guard_panics(), 1);
    assert!(dropped_on(&first_dropped).is_some());
    assert!(dropped_on(&last_dropped).is_some());
    assert_eq!(tracker.free.len(), 3);

    // The tracker keeps working afterwards.
    let (next, next_dropped) = flag();
    lend(&mut tracker, next).amf_destroys_the_surface();
    tracker.release_parked();
    assert!(dropped_on(&next_dropped).is_some());
}

#[test]
fn a_guard_that_never_reached_amf_is_discarded_with_the_same_containment() {
    let tracker = SurfaceTracker::default();
    tracker.discard(Box::new(Bomb));
    assert_eq!(tracker.guard_panics(), 1);
    let (guard, dropped) = flag();
    tracker.discard(guard);
    assert!(dropped_on(&dropped).is_some());
}

#[test]
fn closing_releases_what_amf_gave_back_and_reports_what_it_still_holds() {
    let mut tracker = SurfaceTracker::default();
    let (returned, returned_dropped) = flag();
    let (held, held_dropped) = flag();
    let returned = lend(&mut tracker, returned);
    let held = lend(&mut tracker, held);

    // The encoder is dropped with one frame given back and one in flight.
    returned.amf_destroys_the_surface();
    let counts = tracker.close();
    assert_eq!(counts.outstanding(), 1);
    assert!(dropped_on(&returned_dropped).is_some());
    assert_eq!(dropped_on(&held_dropped), None);

    // AMF lets go of the other one with the tracker closed but still alive.
    held.amf_destroys_the_surface();
    wait_until("the late guard is dropped", || {
        dropped_on(&held_dropped).is_some()
    });
    assert_ne!(dropped_on(&held_dropped), Some(thread::current().id()));
    assert_eq!(tracker.counts().outstanding(), 0);
}

#[test]
fn a_release_after_the_tracker_is_gone_still_drops_the_guard() {
    let mut tracker = SurfaceTracker::default();
    let (early, early_dropped) = flag();
    let (late, late_dropped) = flag();
    let early = lend(&mut tracker, early);
    let bomb = lend(&mut tracker, Box::new(Bomb));
    let late = lend(&mut tracker, late);
    let shared = Arc::downgrade(&tracker.shared);

    // Dropping the tracker closes it; the three surfaces are still AMF's.
    drop(tracker);
    assert_eq!(dropped_on(&early_dropped), None);

    // AMF destroys them afterwards, on this thread and on one of its own.
    // No call may unwind, and no guard may run on the calling thread.
    let caller = thread::current().id();
    early.amf_destroys_the_surface();
    bomb.amf_destroys_the_surface();
    thread::spawn(move || late.amf_destroys_the_surface())
        .join()
        .expect("the callback must not panic");

    wait_until("both late guards are dropped", || {
        dropped_on(&early_dropped).is_some() && dropped_on(&late_dropped).is_some()
    });
    assert_ne!(dropped_on(&early_dropped), Some(caller));
    // With the last node released nothing keeps the shared state alive.
    wait_until("the shared state is freed", || shared.strong_count() == 0);
}

#[test]
fn nodes_are_recycled_so_steady_state_allocates_nothing() {
    let mut tracker = SurfaceTracker::default();
    let first = lend(&mut tracker, Box::new(()));
    let address = first.0;
    first.amf_destroys_the_surface();
    tracker.release_parked();

    let second = lend(&mut tracker, Box::new(()));
    assert_eq!(second.0, address);
    second.amf_destroys_the_surface();
    tracker.release_parked();
    assert_eq!(tracker.free.len(), 1);
    assert_eq!(tracker.counts().wrapped, 2);
    assert_eq!(tracker.counts().released, 2);
}

#[test]
fn node_starts_with_the_vtable_pointer() {
    assert_eq!(core::mem::offset_of!(Node, vtbl), 0);
}
