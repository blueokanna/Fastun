//! Process-private POSIX locks for the pool, queue list and interrupt descriptor.

use alloc::boxed::Box;
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};

pub(crate) struct Mutex<T> {
    // POSIX mutexes must remain at a stable address from first use until destruction.
    raw: Box<UnsafeCell<libc::pthread_mutex_t>>,
    data: UnsafeCell<T>,
}

// SAFETY: the native mutex serializes all access, including transfer between threads.
unsafe impl<T: Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    pub(crate) fn new(data: T) -> Self {
        Self {
            raw: Box::new(UnsafeCell::new(libc::PTHREAD_MUTEX_INITIALIZER)),
            data: UnsafeCell::new(data),
        }
    }
}

impl<T> Drop for Mutex<T> {
    fn drop(&mut self) {
        // SAFETY: an exclusive borrow excludes all waiters and guards. The mutex is
        // private to this module and no guard is retained across a callback or await.
        unsafe { libc::pthread_mutex_destroy(self.raw.get()) };
    }
}

// A guard must be released on the acquiring thread.
pub(crate) struct Guard<'a, T>(&'a Mutex<T>, PhantomData<*mut ()>);

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> Guard<'_, T> {
    // SAFETY: the initialized mutex stays alive and pinned through this borrow.
    let status = unsafe { libc::pthread_mutex_lock(mutex.raw.get()) };
    assert_eq!(status, 0, "pthread_mutex_lock");
    Guard(mutex, PhantomData)
}

impl<T> Deref for Guard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the lock is held for the guard's lifetime.
        unsafe { &*self.0.data.get() }
    }
}

impl<T> DerefMut for Guard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: this is the only guard, borrowed exclusively.
        unsafe { &mut *self.0.data.get() }
    }
}

impl<T> Drop for Guard<'_, T> {
    fn drop(&mut self) {
        // SAFETY: only the acquiring thread can drop this guard.
        unsafe { libc::pthread_mutex_unlock(self.0.raw.get()) };
    }
}
