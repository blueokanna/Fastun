use alloc::borrow::Cow;
use core::fmt;
use core::ops::{Deref, DerefMut};

use crate::WireError;

/// A device operation's result.
pub type Result<T> = core::result::Result<T, Error>;

/// Categories of errors returned by device operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The file or interface was not found.
    NotFound,
    /// The process lacks permission for this operation.
    PermissionDenied,
    /// The resource already exists.
    AlreadyExists,
    /// The address is already in use.
    AddrInUse,
    /// The address is not configured on this interface.
    AddrNotAvailable,
    /// The descriptor is not ready for nonblocking I/O.
    WouldBlock,
    /// The operation's parameters were rejected.
    InvalidInput,
    /// A response failed validation.
    InvalidData,
    /// A deadline expired.
    TimedOut,
    /// A frame could not be written in full.
    WriteZero,
    /// A signal or an explicit interrupt ended the wait.
    Interrupted,
    /// The platform or device does not support this operation.
    Unsupported,
    /// The device returned an empty read.
    UnexpectedEof,
    /// Memory for the operation could not be reserved.
    OutOfMemory,
    /// Another failure, possibly with a system error code.
    Other,
}

#[derive(Debug)]
enum Detail {
    Code(i32),
    Message(Cow<'static, str>),
    Wire(WireError),
    Kind,
}

/// A native I/O error. Use [`Error::kind`] for retry decisions and
/// [`Error::raw_os_error`] for kernel error codes.
#[derive(Debug)]
pub struct Error(ErrorKind, Detail);

impl Error {
    pub(crate) fn new(kind: ErrorKind, message: impl Into<Cow<'static, str>>) -> Self {
        Self(kind, Detail::Message(message.into()))
    }

    pub(crate) fn other(message: impl Into<Cow<'static, str>>) -> Self {
        Self::new(ErrorKind::Other, message)
    }

    /// Reads `errno` from the calling thread.
    pub fn last_os_error() -> Self {
        #[cfg(target_os = "android")]
        // SAFETY: Bionic returns this thread's errno location.
        let code = unsafe { *libc::__errno() };
        #[cfg(target_os = "linux")]
        // SAFETY: the Linux C library returns this thread's errno location.
        let code = unsafe { *libc::__errno_location() };
        Self::from_raw_os_error(code)
    }

    /// Constructs an error from a positive `errno` value.
    pub fn from_raw_os_error(code: i32) -> Self {
        let kind = match code {
            libc::ENOENT => ErrorKind::NotFound,
            libc::EPERM | libc::EACCES => ErrorKind::PermissionDenied,
            libc::EEXIST => ErrorKind::AlreadyExists,
            libc::EADDRINUSE => ErrorKind::AddrInUse,
            libc::EADDRNOTAVAIL => ErrorKind::AddrNotAvailable,
            libc::EAGAIN => ErrorKind::WouldBlock,
            libc::EINVAL => ErrorKind::InvalidInput,
            libc::ETIMEDOUT => ErrorKind::TimedOut,
            libc::EINTR => ErrorKind::Interrupted,
            libc::ENOSYS | libc::EOPNOTSUPP => ErrorKind::Unsupported,
            libc::ENOMEM => ErrorKind::OutOfMemory,
            _ => ErrorKind::Other,
        };
        Self(kind, Detail::Code(code))
    }

    /// Returns the failure category.
    pub fn kind(&self) -> ErrorKind {
        self.0
    }

    /// Returns the direct system error code, if any.
    pub fn raw_os_error(&self) -> Option<i32> {
        match self.1 {
            Detail::Code(code) => Some(code),
            _ => None,
        }
    }
}

impl From<ErrorKind> for Error {
    fn from(kind: ErrorKind) -> Self {
        Self(kind, Detail::Kind)
    }
}

impl From<WireError> for Error {
    fn from(error: WireError) -> Self {
        Self(ErrorKind::InvalidInput, Detail::Wire(error))
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.1 {
            Detail::Code(code) => write!(f, "{:?} (os error {code})", self.0),
            Detail::Message(message) => f.write_str(message),
            Detail::Wire(error) => error.fmt(f),
            Detail::Kind => write!(f, "{:?}", self.0),
        }
    }
}

impl core::error::Error for Error {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match &self.1 {
            Detail::Wire(error) => Some(error),
            _ => None,
        }
    }
}

/// A borrowed piece of a packet for vectored sends.
#[derive(Clone, Copy, Debug)]
pub struct IoSlice<'a>(&'a [u8]);

impl<'a> IoSlice<'a> {
    /// Borrows bytes without copying them.
    pub fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }
}

impl AsRef<[u8]> for IoSlice<'_> {
    fn as_ref(&self) -> &[u8] {
        self.0
    }
}

impl Deref for IoSlice<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.0
    }
}

/// A writable piece of a packet for vectored receives.
#[derive(Debug)]
pub struct IoSliceMut<'a>(&'a mut [u8]);

impl<'a> IoSliceMut<'a> {
    /// Borrows a destination buffer.
    pub fn new(bytes: &'a mut [u8]) -> Self {
        Self(bytes)
    }
}

impl Deref for IoSliceMut<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.0
    }
}

impl DerefMut for IoSliceMut<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.0
    }
}
