//! Owned and borrowed file descriptors for Linux and Android without `std`.

use core::marker::PhantomData;
use core::mem::ManuallyDrop;

use super::{Error, Result};

/// A Unix descriptor number.
pub type RawFd = libc::c_int;

/// An open descriptor closed exactly once on drop.
#[derive(Debug)]
#[repr(transparent)]
pub struct OwnedFd(RawFd);

impl OwnedFd {
    /// Takes ownership of a descriptor, including one detached from a `ParcelFileDescriptor`.
    ///
    /// # Safety
    ///
    /// `fd` must be open, exclusively owned by the caller and safe to release with `close`.
    /// The caller transfers that ownership and must no longer close the descriptor.
    pub unsafe fn from_raw_fd(fd: RawFd) -> Self {
        Self(fd)
    }

    /// Returns the descriptor number without transferring ownership.
    pub fn as_raw_fd(&self) -> RawFd {
        self.0
    }

    /// Borrows the descriptor until the owner is released.
    pub fn as_fd(&self) -> BorrowedFd<'_> {
        BorrowedFd(self.0, PhantomData)
    }

    /// Transfers ownership and the obligation to close the descriptor to the caller.
    pub fn into_raw_fd(self) -> RawFd {
        ManuallyDrop::new(self).0
    }

    /// Duplicates the descriptor with `FD_CLOEXEC` set atomically.
    pub fn try_clone(&self) -> Result<Self> {
        self.as_fd().try_clone_to_owned()
    }
}

impl Drop for OwnedFd {
    fn drop(&mut self) {
        // SAFETY: we own this descriptor. On Linux even an interrupted close releases
        // the number, so retrying could close a different thread's descriptor.
        unsafe { libc::close(self.0) };
    }
}

/// A descriptor whose owner keeps it open for the borrow.
#[derive(Clone, Copy, Debug)]
#[repr(transparent)]
pub struct BorrowedFd<'fd>(RawFd, PhantomData<&'fd OwnedFd>);

impl<'fd> BorrowedFd<'fd> {
    /// Borrows a descriptor without taking ownership.
    ///
    /// # Safety
    ///
    /// `fd` must stay open and refer to the same file for all of `'fd`.
    pub unsafe fn borrow_raw(fd: RawFd) -> Self {
        Self(fd, PhantomData)
    }

    /// Returns the number of the borrowed descriptor.
    pub fn as_raw_fd(&self) -> RawFd {
        self.0
    }

    /// Duplicates the descriptor without sharing its ownership.
    pub fn try_clone_to_owned(&self) -> Result<OwnedFd> {
        loop {
            // SAFETY: the borrowed descriptor is open and this command takes an integer.
            let fd = unsafe { libc::fcntl(self.0, libc::F_DUPFD_CLOEXEC, 3) };
            if fd >= 0 {
                return Ok(OwnedFd(fd));
            }
            let error = Error::last_os_error();
            if error.raw_os_error() != Some(libc::EINTR) {
                return Err(error);
            }
        }
    }
}
