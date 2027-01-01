//! A place where a test stops a thread, to have another one come between two
//! steps of it that nothing else holds apart.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct Stop(parking_lot::Mutex<Option<Arc<AtomicBool>>>);

impl Stop {
    /// The place: whoever comes by next waits here, where a test says so.
    pub(crate) fn here(&self) {
        let go = self.0.lock().take();
        while go.as_ref().is_some_and(|go| !go.load(Ordering::Acquire)) {
            std::thread::yield_now();
        }
    }

    /// The next one to come by waits until the flag is set.
    pub(crate) fn the_next(&self) -> Arc<AtomicBool> {
        let go = Arc::new(AtomicBool::new(false));
        *self.0.lock() = Some(go.clone());
        go
    }

    /// Return once somebody has come by and waits.
    pub(crate) fn wait_for_one(&self) {
        self.wait_while(|| true);
    }

    /// As [`Self::wait_for_one`], for as long as `may_come` says so: one
    /// that ended without coming by is waited for no longer, and the test
    /// says what it did instead.
    fn wait_while(&self, may_come: impl Fn() -> bool) {
        while self.0.lock().is_some() && may_come() {
            std::thread::yield_now();
        }
    }

    /// Run `first`, stopped here until `second` is over, however long that
    /// takes. `second` waits for nothing that `first` holds.
    pub(crate) fn until(&self, first: impl FnOnce() + Send, second: impl FnOnce()) {
        /// Lets `first` go on whatever becomes of `second`.
        struct Go(Arc<AtomicBool>);
        impl Drop for Go {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let go = Go(self.the_next());
        std::thread::scope(|scope| {
            let first = scope.spawn(first);
            self.wait_while(|| !first.is_finished());
            second();
            drop(go);
        });
    }

    /// As [`Self::until`], for a `second` that may have to wait for `first`:
    /// it has 50 ms to come to that. What a test asserts holds as well where
    /// `second` comes to nothing in them.
    pub(crate) fn between(&self, first: impl FnOnce() + Send, second: impl FnOnce() + Send) {
        let go = self.the_next();
        std::thread::scope(|scope| {
            let first = scope.spawn(first);
            self.wait_while(|| !first.is_finished());
            let second = scope.spawn(second);
            let until = Instant::now() + Duration::from_millis(50);
            while !second.is_finished() && Instant::now() < until {
                std::thread::yield_now();
            }
            go.store(true, Ordering::Release);
        });
    }
}
