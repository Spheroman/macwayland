//! A mutex for short critical sections many threads want at once: an
//! `os_unfair_lock`, tried a while before sleeping for it.
//!
//! `std`'s `Mutex` on macOS is a pthread mutex, which is fair: let go while
//! others sleep for it, it goes to the next sleeper, through the kernel (a
//! few µs), even when a running thread wants it now. Locks every guest
//! thread takes on every system call (an address space's, a futex bucket's)
//! made convoys of that: 17 threads of a job system queuing on one futex as
//! a batch ended waited in line for each other, mostly asleep
//! (guest/fanout.c). An unfair lock goes to whoever is running when it's
//! let go. No poisoning: a panic under one ends the process anyway.

use std::cell::UnsafeCell;

pub struct Mutex<T: ?Sized> {
    lock: UnsafeCell<libc::os_unfair_lock>,
    data: UnsafeCell<T>,
}

// As std's Mutex: the data is only reached with the lock held.
unsafe impl<T: ?Sized + Send> Send for Mutex<T> {}
unsafe impl<T: ?Sized + Send> Sync for Mutex<T> {}

/// How many times the lock is tried before sleeping for it.
const SPIN: u32 = 200;

impl<T> Mutex<T> {
    pub const fn new(data: T) -> Self {
        Mutex { lock: UnsafeCell::new(libc::OS_UNFAIR_LOCK_INIT), data: UnsafeCell::new(data) }
    }

    pub fn into_inner(self) -> T {
        self.data.into_inner()
    }
}

impl<T: Default> Default for Mutex<T> {
    fn default() -> Self {
        Mutex::new(T::default())
    }
}

impl<T: ?Sized> Mutex<T> {
    pub fn lock(&self) -> MutexGuard<'_, T> {
        let l = self.lock.get();
        for _ in 0..SPIN {
            if unsafe { libc::os_unfair_lock_trylock(l) } {
                return MutexGuard { m: self, _not_send: std::marker::PhantomData };
            }
            std::hint::spin_loop();
        }
        unsafe { libc::os_unfair_lock_lock(l) };
        MutexGuard { m: self, _not_send: std::marker::PhantomData }
    }

    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }
}

impl<T: ?Sized + std::fmt::Debug> std::fmt::Debug for Mutex<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unfair::Mutex")
    }
}

/// The lock, held by this thread (an unfair lock is let go by the thread
/// that took it, so the guard doesn't move to another).
pub struct MutexGuard<'a, T: ?Sized> {
    m: &'a Mutex<T>,
    _not_send: std::marker::PhantomData<*const ()>,
}

unsafe impl<T: ?Sized + Sync> Sync for MutexGuard<'_, T> {}

impl<T: ?Sized> std::ops::Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*self.m.data.get() }
    }
}

impl<T: ?Sized> std::ops::DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.m.data.get() }
    }
}

impl<T: ?Sized> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        unsafe { libc::os_unfair_lock_unlock(self.m.lock.get()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_under_contention() {
        let m = std::sync::Arc::new(Mutex::new(0u64));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let m = m.clone();
                std::thread::spawn(move || {
                    for _ in 0..100_000 {
                        *m.lock() += 1;
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(*m.lock(), 800_000);
    }
}
