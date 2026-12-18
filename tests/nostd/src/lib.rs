//! Runtime shared by the Linux and Android test executable and the Android VPN test.

#![no_std]

use core::alloc::{GlobalAlloc, Layout};
use core::fmt::{self, Write};

#[cfg(target_os = "android")]
mod vpn;

struct Heap;

// SAFETY: posix_memalign accepts a power-of-two multiple of the pointer size. Its
// allocations are compatible with free, including when released by another thread.
unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let mut ptr = core::ptr::null_mut();
        let alignment = layout.align().max(size_of::<usize>());
        // SAFETY: ptr is writable and the layout guarantees a valid size and alignment.
        if unsafe { libc::posix_memalign(&mut ptr, alignment, layout.size()) } != 0 {
            return core::ptr::null_mut();
        }
        ptr.cast()
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _: Layout) {
        // SAFETY: the caller returns a live allocation from the same allocator.
        unsafe { libc::free(ptr.cast()) }
    }
}

#[global_allocator]
static HEAP: Heap = Heap;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    struct Stderr;
    impl Write for Stderr {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            // SAFETY: text remains readable until write returns.
            let n = unsafe { libc::write(2, text.as_ptr().cast(), text.len()) };
            if n == text.len() as isize {
                Ok(())
            } else {
                Err(fmt::Error)
            }
        }
    }
    let _ = writeln!(Stderr, "{info}");
    // SAFETY: a panic fails the whole test process.
    unsafe { libc::_exit(1) }
}

#[link(name = "c")]
#[cfg_attr(all(target_os = "linux", target_env = "gnu"), link(name = "pthread"))]
unsafe extern "C" {}
