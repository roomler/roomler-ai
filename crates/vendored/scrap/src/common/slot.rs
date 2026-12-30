//! ROOMLER PATCH (FR-135 R12, FR-167 #4996): the macOS stream's one-frame
//! slot, with a wake.
//!
//! Upstream keeps the newest frame of the display stream in an
//! `Arc<Mutex<Option<Frame>>>` that the stream's handler fills and `frame()`
//! empties with `try_lock`, so a caller that finds it empty can only poll:
//! roomlerd's capture slept 2 ms and asked again, 29 % of a 144 fps period.
//! The slot below is the same mutex and option, with a condvar beside it that
//! the handler signals, so a caller can wait for the delivery itself
//! (`Capturer::wait_within` on macOS).
//!
//! Compiled on every OS, though only the quartz capturer uses it, so its tests
//! run on every CI lane.
//!
//! The lock is held for a swap only: `put` stores, `try_take` takes,
//! `wait_within` reads whether a value is waiting. It is never held across the
//! condvar's wait (`Condvar::wait_timeout` releases it while it waits), across
//! I/O or across a log write.

use std::io;
use std::sync::{Condvar, Mutex, TryLockError};
use std::time::{Duration, Instant};

pub struct FrameSlot<T> {
    value: Mutex<Option<T>>,
    ready: Condvar,
}

impl<T> Default for FrameSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> FrameSlot<T> {
    pub fn new() -> Self {
        FrameSlot {
            value: Mutex::new(None),
            ready: Condvar::new(),
        }
    }

    /// The stream's handler: the newest value replaces one never taken, and a
    /// waiter wakes. A poisoned lock drops the value, as upstream's handler
    /// did.
    pub fn put(&self, value: T) {
        if let Ok(mut held) = self.value.lock() {
            *held = Some(value);
        }
        self.ready.notify_all();
    }

    /// The waiting value, never waiting for the lock: `WouldBlock` when the
    /// slot is empty or the handler holds the lock, `Other` when it is
    /// poisoned. Upstream's `frame()`, as it was.
    pub fn try_take(&self) -> io::Result<T> {
        match self.value.try_lock() {
            Ok(mut held) => held.take().ok_or_else(|| io::ErrorKind::WouldBlock.into()),
            Err(TryLockError::WouldBlock) => Err(io::ErrorKind::WouldBlock.into()),
            Err(TryLockError::Poisoned(..)) => Err(io::ErrorKind::Other.into()),
        }
    }

    /// Wait until a value is waiting, at most `within`: whether one is. A
    /// value already waiting returns at once. The take is the caller's
    /// (`try_take`), so the frame path's take stays upstream's.
    pub fn wait_within(&self, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        let Ok(mut held) = self.value.lock() else {
            return false;
        };
        while held.is_none() {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            held = match self.ready.wait_timeout(held, deadline - now) {
                Ok((held, _)) => held,
                Err(_) => return false,
            };
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::FrameSlot;
    use std::io;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn an_empty_slot_would_block_and_a_put_value_is_taken_once() {
        let slot = FrameSlot::new();
        assert_eq!(slot.try_take().unwrap_err().kind(), io::ErrorKind::WouldBlock);
        slot.put(1);
        slot.put(2);
        assert_eq!(slot.try_take().unwrap(), 2, "the newest wins");
        assert_eq!(slot.try_take().unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn the_wait_returns_within_its_budget_when_nothing_comes() {
        let slot = FrameSlot::<u32>::new();
        let t0 = Instant::now();
        assert!(!slot.wait_within(20 * MS));
        let took = t0.elapsed();
        assert!(took >= 20 * MS, "{:?}", took);
        assert!(took < 500 * MS, "{:?}", took);
    }

    #[test]
    fn a_waiting_value_returns_at_once() {
        let slot = FrameSlot::new();
        slot.put(7);
        let t0 = Instant::now();
        assert!(slot.wait_within(Duration::from_secs(5)));
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert_eq!(slot.try_take().unwrap(), 7, "the wait takes nothing");
    }

    #[test]
    fn a_put_wakes_the_waiter_before_its_budget_ends() {
        let slot = Arc::new(FrameSlot::new());
        let handler = {
            let slot = slot.clone();
            thread::spawn(move || {
                thread::sleep(30 * MS);
                slot.put(9);
            })
        };
        let t0 = Instant::now();
        assert!(slot.wait_within(Duration::from_secs(10)));
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
        assert_eq!(slot.try_take().unwrap(), 9);
        handler.join().unwrap();
    }

    /// The lock is not held across the wait: a handler's `put` lands while a
    /// caller waits, and a `try_take` from a third thread meanwhile finds the
    /// lock free (an empty slot, not a held lock, is what it reads).
    ///
    /// The waiter's budget sits far above the loop: the property is a lock
    /// that is free while a caller waits, not the budget's length. On a loaded
    /// macOS runner the loop's twenty 1 ms sleeps once passed the old 300 ms
    /// budget, and the waiter timed out before the `put` (#5034's CI). The
    /// `put` still ends the wait at once, so the cell takes as long as before.
    #[test]
    fn the_lock_is_free_while_a_caller_waits() {
        let slot = Arc::new(FrameSlot::<u32>::new());
        let waiter = {
            let slot = slot.clone();
            thread::spawn(move || slot.wait_within(10_000 * MS))
        };
        thread::sleep(50 * MS);
        let mut free = 0;
        for _ in 0..20 {
            assert_eq!(slot.try_take().unwrap_err().kind(), io::ErrorKind::WouldBlock);
            // A spurious wake takes the lock for a moment; a lock held across
            // the wait would never be free.
            free += slot.value.try_lock().is_ok() as u32;
            thread::sleep(MS);
        }
        assert!(free >= 15, "the lock was free {} times of 20", free);
        slot.put(3);
        assert!(waiter.join().unwrap());
    }
}
