//! Types used by device APIs. With `std` these are the standard I/O and descriptor
//! types. Linux and Android also provide them in builds with only `alloc` enabled.

#[cfg(feature = "std")]
pub use std::io::{Error, ErrorKind, IoSlice, IoSliceMut, Result};
#[cfg(all(feature = "std", unix))]
pub use std::os::fd;
#[cfg(feature = "std")]
pub(crate) use std::sync::Mutex;
#[cfg(feature = "std")]
pub(crate) use std::time::Instant;

#[cfg(feature = "std")]
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(not(feature = "std"))]
pub mod fd;
#[cfg(not(feature = "std"))]
mod io;
#[cfg(not(feature = "std"))]
mod sync;
#[cfg(not(feature = "std"))]
pub use io::{Error, ErrorKind, IoSlice, IoSliceMut, Result};
#[cfg(not(feature = "std"))]
pub(crate) use sync::{Mutex, lock};

#[cfg(not(feature = "std"))]
pub(crate) type Instant = core::time::Duration;

pub(crate) fn now() -> Result<Instant> {
    #[cfg(feature = "std")]
    return Ok(Instant::now());
    #[cfg(not(feature = "std"))]
    {
        let mut time = core::mem::MaybeUninit::uninit();
        // SAFETY: on success clock_gettime initializes a complete timespec.
        if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, time.as_mut_ptr()) } != 0 {
            return Err(Error::last_os_error());
        }
        // SAFETY: the call succeeded and monotonic times are nonnegative.
        let time = unsafe { time.assume_init() };
        Ok(Instant::new(time.tv_sec as u64, time.tv_nsec as u32))
    }
}

pub(crate) fn reserve_error(_: alloc::collections::TryReserveError) -> Error {
    ErrorKind::OutOfMemory.into()
}
