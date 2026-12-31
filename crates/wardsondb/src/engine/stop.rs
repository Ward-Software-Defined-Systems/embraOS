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
        while self.0.lock().is_some() {
            std::thread::yield_now();
        }
    }

    /// Run `first`, stopped here until `second` is over or had 50 ms.
    /// `second` begins once `first` is stopped.
    pub(crate) fn between(&self, first: impl FnOnce() + Send, second: impl FnOnce() + Send) {
        let go = self.the_next();
        std::thread::scope(|scope| {
            scope.spawn(first);
            self.wait_for_one();
            let second = scope.spawn(second);
            let until = Instant::now() + Duration::from_millis(50);
            while !second.is_finished() && Instant::now() < until {
                std::thread::yield_now();
            }
            go.store(true, Ordering::Release);
        });
    }
}
