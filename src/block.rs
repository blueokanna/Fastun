//! Receive blocks shared by the reader and owned frames. An initial slab serves small batches.

use crate::os::{self as io, Mutex, lock};
use alloc::{boxed::Box, format, sync::Arc, vec::Vec};
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, Ordering};

/// Zeroed memory from the allocator, freed when it is dropped. Its bytes are reached only
/// through the pointer it hands out, never through a reference to all of it, so stretches of it
/// that are lent apart stay valid however its owner moves and whatever else of it is lent.
pub(crate) struct Memory(NonNull<[u8]>);

// SAFETY: the memory is an allocation of its own, which any thread may use and free.
unsafe impl Send for Memory {}
// SAFETY: as above; shared access reads only where the memory lies.
unsafe impl Sync for Memory {}

impl Memory {
    pub(crate) fn start(&self) -> NonNull<u8> {
        self.0.cast()
    }

    pub(crate) fn try_new(size: usize) -> io::Result<Memory> {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(io::reserve_error)?;
        bytes.resize(size, 0u8);
        let memory = Box::into_raw(bytes.into_boxed_slice());
        Ok(Memory(NonNull::new(memory).expect("a box is never null")))
    }

    #[cfg(any(target_os = "macos", windows))]
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        // SAFETY: the memory came from a box, and nothing refers to it any more.
        drop(unsafe { Box::from_raw(self.0.as_ptr()) });
    }
}

#[derive(Default)]
struct Free {
    first: Vec<NonNull<u8>>,
    more: Vec<Memory>,
}

// SAFETY: the pointers refer to the first allocation of the pool that holds the list, and are
// only handed on.
unsafe impl Send for Free {}

pub struct Pool {
    size: usize,
    /// The allocation the pool started out with: its first blocks, side by side, for as long as
    /// the pool lives.
    _first: Memory,
    keep: usize,
    free: Mutex<Free>,
}

impl Pool {
    /// A pool of blocks of `size` bytes, and its first `count` blocks, which lie side by side.
    /// The pool keeps up to `count` further blocks while they are free. Fails when the blocks
    /// together are larger than an allocation can be.
    pub fn new(size: usize, count: usize) -> io::Result<(Arc<Pool>, Vec<Arc<Block>>)> {
        let total = size
            .checked_mul(count)
            .filter(|total| isize::try_from(*total).is_ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{count} blocks of {size} bytes are larger than an allocation can be"),
                )
            })?;
        // Reserve both free lists before lending any blocks. Returning a block, including
        // from a different thread during error recovery, must never grow either list.
        let mut free = Free::default();
        free.first
            .try_reserve_exact(count)
            .map_err(io::reserve_error)?;
        free.more
            .try_reserve_exact(count)
            .map_err(io::reserve_error)?;
        let mut blocks = Vec::new();
        blocks.try_reserve_exact(count).map_err(io::reserve_error)?;
        let first = Memory::try_new(total)?;
        let start = first.start();
        let pool = Arc::new(Pool {
            size,
            _first: first,
            keep: count,
            free: Mutex::new(free),
        });
        // SAFETY: block `index` starts inside the allocation of `count` blocks.
        for index in 0..count {
            blocks.push(Arc::new(Block {
                start: unsafe { start.add(index * size) },
                more: None,
                pool: pool.clone(),
                detached: AtomicBool::new(false),
            }));
        }
        Ok((pool, blocks))
    }

    pub fn block(self: &Arc<Pool>) -> io::Result<Arc<Block>> {
        let mut free = lock(&self.free);
        if let Some(start) = free.first.pop() {
            drop(free);
            return Ok(Arc::new(Block {
                start,
                more: None,
                pool: self.clone(),
                detached: AtomicBool::new(false),
            }));
        }
        let kept = free.more.pop();
        drop(free);
        let memory = match kept {
            Some(memory) => memory,
            None => Memory::try_new(self.size)?,
        };
        Ok(Arc::new(Block {
            start: memory.start(),
            more: Some(memory),
            pool: self.clone(),
            detached: AtomicBool::new(false),
        }))
    }
}

/// One block. Whoever holds it alone may write to it; a reader that shares it with a frame
/// leaves its memory to the frame.
pub struct Block {
    start: NonNull<u8>,
    /// The block's own memory, for a block that is not part of its pool's first allocation.
    more: Option<Memory>,
    pool: Arc<Pool>,
    /// A frame took an additional reference since the reader last had exclusive access.
    detached: AtomicBool,
}

// SAFETY: the memory is the pool's or the block's own; who may touch it is settled by who holds
// the block, on whatever thread.
unsafe impl Send for Block {}
// SAFETY: as above; shared access to the block itself reads only where its memory lies.
unsafe impl Sync for Block {}

impl Block {
    pub fn start(&self) -> NonNull<u8> {
        self.start
    }

    pub fn len(&self) -> usize {
        self.pool.size
    }

    /// Checks whether a receive slot can write to its block again.
    #[cfg(unix)]
    pub(crate) fn can_reuse(block: &mut Arc<Self>) -> bool {
        // Only the reader marks the block as detached, before handing it to the caller.
        // get_mut synchronizes with a possible last drop on another thread.
        if block.detached.load(Ordering::Relaxed) {
            let Some(block) = Arc::get_mut(block) else {
                return false;
            };
            *block.detached.get_mut() = false;
        }
        true
    }

    /// Takes an additional reference for an owned frame.
    ///
    /// # Safety
    ///
    /// `block` came from `Arc::as_ptr`. The receive slot still holds its `Arc` and cannot
    /// attempt to reuse the block while this call is in progress.
    pub(crate) unsafe fn detach(block: NonNull<Self>) -> Arc<Self> {
        // SAFETY: the slot keeps the allocation alive and is borrowed for this operation.
        unsafe {
            block.as_ref().detached.store(true, Ordering::Relaxed);
            Arc::increment_strong_count(block.as_ptr());
            Arc::from_raw(block.as_ptr())
        }
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        let mut free = lock(&self.pool.free);
        match self.more.take() {
            None => free.first.push(self.start),
            Some(memory) if free.more.len() < self.pool.keep => free.more.push(memory),
            Some(memory) => {
                drop(free);
                drop(memory);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn free(pool: &Pool) -> (usize, usize) {
        let free = lock(&pool.free);
        (free.first.len(), free.more.len())
    }

    #[test]
    fn the_first_blocks_lie_side_by_side_and_come_out_again_first() {
        let (pool, mut blocks) = Pool::new(4096, 2).unwrap();
        assert_eq!((blocks.len(), blocks[0].len()), (2, 4096));
        // SAFETY: both blocks start inside the pool's first allocation.
        assert_eq!(unsafe { blocks[0].start().add(4096) }, blocks[1].start());
        let (side, held) = (blocks[1].start(), blocks.remove(0));
        let [third, fourth, fifth] = core::array::from_fn(|_| pool.block().unwrap());
        assert!(third.more.is_some() && fourth.more.is_some() && fifth.more.is_some());
        drop(blocks);
        assert_eq!(free(&pool), (1, 0));
        let again = pool.block().unwrap();
        assert_eq!(
            again.start(),
            side,
            "a block of the first allocation comes before any other"
        );
        let shared = again.clone();
        drop(again);
        assert_eq!(free(&pool), (0, 0), "a block that is still held stays out");
        drop((shared, held));
        assert_eq!(free(&pool), (2, 0));
        drop((third, fourth, fifth));
        assert_eq!(
            free(&pool),
            (2, 2),
            "as many blocks of their own are kept as the pool started with"
        );
        let out: [_; 3] = core::array::from_fn(|_| pool.block().unwrap());
        assert!(out[0].more.is_none() && out[1].more.is_none() && out[2].more.is_some());
        assert_eq!(free(&pool), (0, 1));
    }

    #[test]
    fn a_pool_without_first_blocks_hands_out_blocks() {
        let (pool, blocks) = Pool::new(64, 0).unwrap();
        assert!(blocks.is_empty());
        let block = pool.block().unwrap();
        // SAFETY: the block is held alone.
        unsafe { block.start().write(7) };
        drop(block);
        assert_eq!(free(&pool), (0, 0), "a pool that keeps no block frees it");
    }

    #[test]
    fn a_pool_too_large_for_memory_is_refused() {
        let error = Pool::new(65_664, usize::MAX / 65_664 + 1)
            .err()
            .expect("the size overflows");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

        // With no initial blocks the oversized request is deferred until the first read.
        let (pool, _) = Pool::new(usize::MAX, 0).unwrap();
        let error = pool.block().err().expect("the replacement cannot fit");
        assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
        assert_eq!(free(&pool), (0, 0));
    }

    #[test]
    fn a_block_outlives_what_made_it() {
        let (pool, mut blocks) = Pool::new(64, 4).unwrap();
        let block = blocks.remove(2);
        drop((pool, blocks));
        // SAFETY: the block is held alone, and keeps the pool's first allocation alive.
        unsafe { block.start().write(7) };
        drop(block);
    }
}
