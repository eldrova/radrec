//! State of a window procedure that stays safe when the procedure is entered again while it is
//! already running.
//!
//! A handler can pump messages without meaning to: showing a menu, a cross-process shell call or
//! a blocking system call all let Windows deliver further messages to the same window procedure,
//! on the same thread, before the handler has returned. Those messages find the state in use.
//! Here they are not dropped: every event is queued first, and whoever holds the state handles
//! the queue, in order, until it is empty. An event that arrives during a handler is therefore
//! handled as soon as that handler returns.

use std::cell::RefCell;
use std::collections::VecDeque;

pub struct Queue<S, E> {
    state: RefCell<Option<S>>,
    pending: RefCell<VecDeque<E>>,
}

impl<S, E> Queue<S, E> {
    pub const fn new() -> Self {
        Self {
            state: RefCell::new(None),
            pending: RefCell::new(VecDeque::new()),
        }
    }

    /// Puts the state in place. Events delivered before this stay queued until the next
    /// [`Self::drain`]. Returns the state back if a handler is running (never at start-up).
    pub fn install(&self, state: S) -> Result<(), S> {
        match self.state.try_borrow_mut() {
            Ok(mut slot) => {
                *slot = Some(state);
                Ok(())
            }
            Err(_) => Err(state),
        }
    }

    /// Removes the state; later events are queued and never handled. `None` if there is no
    /// state or a handler is running.
    pub fn take(&self) -> Option<S> {
        self.state.try_borrow_mut().ok()?.take()
    }

    /// Queues `event` and handles everything that is queued, unless a handler is already
    /// running further up the stack: that one handles it when it returns.
    pub fn deliver<R>(&self, event: E, handle: impl Fn(&mut S, E) -> R, after: impl Fn(R)) {
        self.pending.borrow_mut().push_back(event);
        self.drain(handle, after);
    }

    /// Handles queued events in order. `handle` gets the state; `after` gets its result once
    /// the state is free again, so it may run a message loop (events arriving then are handled
    /// at once, inside that loop).
    pub fn drain<R>(&self, handle: impl Fn(&mut S, E) -> R, after: impl Fn(R)) {
        loop {
            let Ok(mut guard) = self.state.try_borrow_mut() else {
                return;
            };
            let Some(state) = guard.as_mut() else {
                return;
            };
            let next = self.pending.borrow_mut().pop_front();
            let Some(event) = next else {
                return;
            };
            let result = handle(state, event);
            drop(guard);
            after(result);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_that_arrive_during_a_handler_are_handled_after_it_in_order() {
        let queue: Queue<Vec<u32>, u32> = Queue::new();
        assert!(queue.install(Vec::new()).is_ok());
        let handle = |log: &mut Vec<u32>, event: u32| {
            if event == 1 {
                // The handler pumps messages: two more arrive while the state is in use.
                queue.deliver(2, |_: &mut Vec<u32>, _| unreachable!(), |()| {});
                queue.deliver(3, |_: &mut Vec<u32>, _| unreachable!(), |()| {});
                assert!(log.is_empty(), "nothing may be handled re-entrantly");
            }
            log.push(event);
        };
        queue.deliver(1, handle, |()| {});
        assert_eq!(queue.take(), Some(vec![1, 2, 3]));
    }

    #[test]
    fn work_done_after_a_handler_may_deliver_and_is_served_at_once() {
        let queue: Queue<Vec<u32>, u32> = Queue::new();
        assert!(queue.install(Vec::new()).is_ok());
        let handle = |log: &mut Vec<u32>, event: u32| {
            log.push(event);
            event
        };
        // Like the tray menu: shown with the state released, and its choice comes back as an
        // event that must be handled inside that nested call.
        let after = |event: u32| {
            if event == 1 {
                queue.deliver(10, handle, |_| {});
            }
        };
        queue.deliver(1, handle, after);
        queue.deliver(2, handle, after);
        assert_eq!(queue.take(), Some(vec![1, 10, 2]));
    }

    #[test]
    fn events_before_the_state_exists_wait_for_it() {
        let queue: Queue<Vec<u32>, u32> = Queue::new();
        let handle = |log: &mut Vec<u32>, event: u32| log.push(event);
        queue.deliver(7, handle, |()| {});
        assert!(queue.install(Vec::new()).is_ok());
        queue.deliver(8, handle, |()| {});
        assert_eq!(queue.take(), Some(vec![7, 8]));
        // After the state is gone nothing is handled and nothing panics.
        queue.deliver(9, handle, |()| {});
        assert_eq!(queue.take(), None);
    }
}
