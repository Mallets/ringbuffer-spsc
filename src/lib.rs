//! A fast, small single-producer single-consumer (SPSC) ringbuffer designed
//! for low-latency and high-throughput exchange between a single writer and
//! a single reader. This crate is `#![no_std]` and uses `alloc` internally; it provides a
//! minimal, ergonomic API that works well from `no_std` contexts that supply
//! an allocator as well as from normal `std` programs and examples.
//!
//! Important design points:
//! - The ringbuffer capacity is specified at runtime via the [`ringbuffer`] constructor
//!   and **must be a power of two** (up to `2^31`). The implementation uses a bitmask to wrap
//!   indices which is much faster than a modulo operation and reduces runtime
//!   overhead in hot paths.
//! - The API is non-blocking: [`RingBufferWriter::push`] returns `Some(T)` immediately when the
//!   buffer is full (giving back ownership of the value), and [`RingBufferReader::pull`] returns
//!   `None` immediately when the buffer is empty. Typical usage is to yield or
//!   retry in those cases.
//!
//! *NOTE:* elements remaining in the buffer are dropped when the internal storage is deallocated.
//! This happens when both [`RingBufferReader`] and [`RingBufferWriter`] are dropped.
//!
//! ## Example
//! ```rust
//! use ringbuffer_spsc::ringbuffer;
//!
//! const N: usize = 8;
//!
//! // Create a ringbuffer with capacity 16 (must be power of two)
//! let (mut writer, mut reader) = ringbuffer::<usize>(16);
//! // Producer
//! std::thread::spawn(move || for i in 0..N {
//!     if writer.push(i).is_some() {
//!         std::thread::yield_now();
//!     }
//! });
//! // Consumer
//! let mut i = 0;
//! while i < N {
//!     match reader.pull() {
//!         Some(_) => i += 1,
//!         None => std::thread::yield_now(),
//!     }
//! }
//! ```
#![no_std]
extern crate alloc;

use alloc::{boxed::Box, vec::Vec};
use core::{
    mem::{self, MaybeUninit},
    ptr::{self, NonNull},
};
use crossbeam_utils::CachePadded;

#[cfg(not(loom))]
use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(loom)]
use loom::sync::atomic::{AtomicBool, Ordering};

#[cfg(target_pointer_width = "64")]
type Index = u32;
#[cfg(not(target_pointer_width = "64"))]
type Index = usize;

#[cfg(all(not(loom), target_pointer_width = "64"))]
use core::sync::atomic::AtomicU32 as AtomicIndex;
#[cfg(all(not(loom), not(target_pointer_width = "64")))]
use core::sync::atomic::AtomicUsize as AtomicIndex;

#[cfg(all(loom, target_pointer_width = "64"))]
use loom::sync::atomic::AtomicU32 as AtomicIndex;
#[cfg(all(loom, not(target_pointer_width = "64")))]
use loom::sync::atomic::AtomicUsize as AtomicIndex;

/// Maximum supported capacity (`2^31` on 64-bit, `2^(BITS - 2)` on <= 32-bit targets),
/// ensuring power-of-two wraparound fits in [`Index`] and stays within `isize::MAX`.
const MAX_CAPACITY: usize = if usize::BITS > 32 {
    1usize << 31
} else {
    1usize << (usize::BITS - 2)
};

/// Create a new ringbuffer with a fixed capacity.
///
/// # Panics
///
/// Panics if *capacity* is not a power of two or exceeds `2^31`.
///
/// This requirement enables a fast bitmask wrap for indices which avoids the cost of `mod`
/// in the hot path.
///
/// # Returns
///
/// A `(`[`RingBufferWriter<T>`]`, `[`RingBufferReader<T>`]`)` pair where the writer is
/// intended for the single producer and the reader for the single consumer.
pub fn ringbuffer<T>(capacity: usize) -> (RingBufferWriter<T>, RingBufferReader<T>) {
    assert!(capacity.is_power_of_two(), "Capacity must be a power of 2");
    assert!(
        capacity <= MAX_CAPACITY,
        "Capacity must be at most {MAX_CAPACITY}"
    );

    // Inner container
    let v = (0..capacity)
        .map(|_| MaybeUninit::<T>::uninit())
        .collect::<Vec<_>>()
        .into_boxed_slice();
    // Since capacity is a power of two <= MAX_CAPACITY, capacity-1 is a mask covering N elements
    // and wrapping `Index` arithmetic naturally aligns with the power-of-two capacity.
    let mask = (capacity - 1) as Index;

    // Allocate `RingBuffer` before converting `v` to a raw pointer so `v` cannot leak
    // if the second allocation unwinds.
    let inner = NonNull::from(Box::leak(Box::new(RingBuffer {
        idx_r: AtomicIndex::new(0),
        other_dropped: AtomicBool::new(false),
        idx_w: CachePadded::new(AtomicIndex::new(0)),
    })));
    let ptr = Box::into_raw(v) as *mut MaybeUninit<T>;
    (
        RingBufferWriter {
            ptr,
            inner,
            mask,
            cached_max_idx_w: capacity as Index,
            local_idx_w: 0,
        },
        RingBufferReader {
            ptr,
            inner,
            mask,
            local_idx_r: 0,
            cached_idx_w: 0,
        },
    )
}

/// Internal synchronization state shared between the single writer and single reader.
///
/// `idx_w` is `CachePadded` so `idx_r` and `idx_w` always occupy two distinct cache-padded
/// regions while keeping total heap size to `2 * size_of::<CachePadded<AtomicIndex>>()`
/// (256 B on x86_64 and aarch64, half the 512 B of `Arc<RingBuffer>`).
/// `other_dropped` is only touched in `Drop`, so sharing `idx_r`'s line causes zero hot-path
/// false sharing.
struct RingBuffer {
    idx_r: AtomicIndex,
    other_dropped: AtomicBool,
    idx_w: CachePadded<AtomicIndex>,
}

/// Writer handle of the ringbuffer.
pub struct RingBufferWriter<T> {
    ptr: *mut MaybeUninit<T>,
    inner: NonNull<RingBuffer>,
    mask: Index,
    // Maximum write index (`cached_idx_r + capacity`) before the buffer is full.
    cached_max_idx_w: Index,
    local_idx_w: Index,
}

unsafe impl<T: Send> Send for RingBufferWriter<T> {}
unsafe impl<T: Sync> Sync for RingBufferWriter<T> {}

impl<T> Drop for RingBufferWriter<T> {
    fn drop(&mut self) {
        // `swap(true, AcqRel)`:
        // - First handle to drop observes `false` and releases all prior writes.
        // - Second handle to drop observes `true`, acquires those writes, and exclusively
        //   drops remaining elements and reclaims both heap allocations.
        if unsafe {
            self.inner
                .as_ref()
                .other_dropped
                .swap(true, Ordering::AcqRel)
        } {
            unsafe { drop_inner(self.inner, self.ptr, self.mask) };
        }
    }
}

impl<T> RingBufferWriter<T> {
    /// Returns the capacity (number of slots) of the ringbuffer.
    #[inline]
    pub fn capacity(&self) -> usize {
        (self.mask as usize) + 1
    }

    #[cold]
    fn refresh_cached_max_idx_w(&mut self) -> bool {
        let idx_r = unsafe { self.inner.as_ref() }.idx_r.load(Ordering::Acquire);
        self.cached_max_idx_w = idx_r.wrapping_add(self.mask.wrapping_add(1));
        self.local_idx_w == self.cached_max_idx_w
    }

    /// Push an element into the RingBuffer.
    ///
    /// Returns `Some(T)` when the buffer is full (giving back ownership of the value), otherwise returns `None` on success.
    #[inline]
    pub fn push(&mut self, t: T) -> Option<T> {
        if self.is_full() {
            return Some(t);
        }

        // SAFETY: `slot` is in bounds and owned by the producer.
        let slot = (self.local_idx_w & self.mask) as usize;
        unsafe { self.ptr.add(slot).write(MaybeUninit::new(t)) };

        self.local_idx_w = self.local_idx_w.wrapping_add(1);
        unsafe { self.inner.as_ref() }
            .idx_w
            .store(self.local_idx_w, Ordering::Release);

        None
    }

    /// Check if the RingBuffer is full.
    #[inline]
    pub fn is_full(&mut self) -> bool {
        if self.local_idx_w == self.cached_max_idx_w {
            self.refresh_cached_max_idx_w()
        } else {
            false
        }
    }
}

/// Reader handle of the ringbuffer.
pub struct RingBufferReader<T> {
    ptr: *mut MaybeUninit<T>,
    inner: NonNull<RingBuffer>,
    mask: Index,
    local_idx_r: Index,
    cached_idx_w: Index,
}

unsafe impl<T: Send> Send for RingBufferReader<T> {}
unsafe impl<T: Sync> Sync for RingBufferReader<T> {}

impl<T> Drop for RingBufferReader<T> {
    fn drop(&mut self) {
        if unsafe {
            self.inner
                .as_ref()
                .other_dropped
                .swap(true, Ordering::AcqRel)
        } {
            unsafe { drop_inner(self.inner, self.ptr, self.mask) };
        }
    }
}

impl<T> RingBufferReader<T> {
    /// Returns the capacity (number of slots) of the ringbuffer.
    #[inline]
    pub fn capacity(&self) -> usize {
        (self.mask as usize) + 1
    }

    #[cold]
    fn refresh_cached_idx_w(&mut self) -> bool {
        self.cached_idx_w = unsafe { self.inner.as_ref() }.idx_w.load(Ordering::Acquire);
        self.local_idx_r == self.cached_idx_w
    }

    /// Pull an element from the ringbuffer.
    ///
    /// Returns `Some(T)` if an element is available, otherwise `None` when the buffer is empty.
    #[inline]
    pub fn pull(&mut self) -> Option<T> {
        if self.is_empty() {
            return None;
        }

        // SAFETY: `slot` is in bounds and initialized by the producer.
        let slot = (self.local_idx_r & self.mask) as usize;
        let t = unsafe { self.ptr.add(slot).read().assume_init() };

        self.local_idx_r = self.local_idx_r.wrapping_add(1);
        unsafe { self.inner.as_ref() }
            .idx_r
            .store(self.local_idx_r, Ordering::Release);

        Some(t)
    }

    /// Peek an element from the ringbuffer without pulling it out.
    ///
    /// Returns `Some(&T)` when at least one element is present, or `None` when the buffer is empty.
    #[inline]
    pub fn peek(&mut self) -> Option<&T> {
        if self.is_empty() {
            return None;
        }

        let slot = (self.local_idx_r & self.mask) as usize;
        Some(unsafe { (*self.ptr.add(slot)).assume_init_ref() })
    }

    /// Peek a mutable element from the ringbuffer without pulling it out.
    ///
    /// Returns `Some(&mut T)` when at least one element is present, or `None` when the buffer is empty.
    #[inline]
    pub fn peek_mut(&mut self) -> Option<&mut T> {
        if self.is_empty() {
            return None;
        }

        let slot = (self.local_idx_r & self.mask) as usize;
        Some(unsafe { (*self.ptr.add(slot)).assume_init_mut() })
    }

    /// Check if the ringbuffer is empty.
    #[inline]
    pub fn is_empty(&mut self) -> bool {
        if self.local_idx_r == self.cached_idx_w {
            self.refresh_cached_idx_w()
        } else {
            false
        }
    }
}

#[cold]
#[inline(never)]
unsafe fn drop_inner<T>(inner: NonNull<RingBuffer>, ptr: *mut MaybeUninit<T>, mask: Index) {
    let rb = Box::from_raw(inner.as_ptr());
    let capacity = (mask as usize) + 1;
    let slice = Box::from_raw(ptr::slice_from_raw_parts_mut(ptr, capacity));
    let idx_r = rb.idx_r.load(Ordering::Relaxed);
    let idx_w = rb.idx_w.load(Ordering::Relaxed);

    // Ensures remaining elements and the backing slice are still dropped/freed
    // if an element's `Drop` panics while unwinding.
    struct DropGuard<T> {
        slice: Box<[MaybeUninit<T>]>,
        idx_r: Index,
        idx_w: Index,
        mask: Index,
    }

    impl<T> Drop for DropGuard<T> {
        fn drop(&mut self) {
            while self.idx_r != self.idx_w {
                let slot = (self.idx_r & self.mask) as usize;
                self.idx_r = self.idx_r.wrapping_add(1);
                unsafe {
                    self.slice.get_unchecked_mut(slot).assume_init_drop();
                }
            }
        }
    }

    let mut guard = DropGuard {
        slice,
        idx_r,
        idx_w,
        mask,
    };
    while guard.idx_r != guard.idx_w {
        let slot = (guard.idx_r & guard.mask) as usize;
        // Advance `idx_r` before dropping so a panicking `Drop` is never invoked twice.
        guard.idx_r = guard.idx_r.wrapping_add(1);
        guard.slice.get_unchecked_mut(slot).assume_init_drop();
    }
    mem::drop(guard);
    mem::drop(rb);
}

#[cfg(all(test, not(loom)))]
mod tests {
    use super::*;

    #[test]
    fn layout_sizes() {
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(mem::size_of::<RingBufferWriter<usize>>(), 32);
            assert_eq!(mem::size_of::<RingBufferReader<usize>>(), 32);
            assert_eq!(
                mem::size_of::<RingBuffer>(),
                2 * mem::size_of::<CachePadded<AtomicIndex>>()
            );
        }
    }
}
