//! A fast, small single-producer single-consumer (SPSC) ringbuffer designed
//! for low-latency and high-throughput exchange between a single writer and
//! a single reader. This crate is `#![no_std]` and uses `alloc` internally; it provides a
//! minimal, ergonomic API that works well from `no_std` contexts that supply
//! an allocator as well as from normal `std` programs and examples.
//!
//! Important design points:
//! - The ringbuffer capacity is specified at runtime via the [`ringbuffer`] constructor
//!   and **must be a power of two**. The implementation uses a bitmask to wrap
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
    ptr::NonNull,
};
use crossbeam_utils::CachePadded;

#[cfg(not(loom))]
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[cfg(loom)]
use loom::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Create a new ringbuffer with a fixed capacity.
///
/// # Panics
///
/// Panics if *capacity* is not a power of two.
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

    // Inner container
    let v = (0..capacity)
        .map(|_| MaybeUninit::uninit())
        .collect::<Vec<_>>()
        .into_boxed_slice();
    let raw_slice = Box::into_raw(v);
    let ptr = raw_slice as *mut MaybeUninit<T>;
    // Since capacity is a power of two, capacity-1 is a mask covering N elements overflowing when N elements have been added.
    // Indexes are left growing indefinitely and naturally wrap around once the index increment reaches usize::MAX.
    let mask = capacity - 1;

    let inner = NonNull::from(Box::leak(Box::new(RingBuffer {
        reader: CachePadded::new(ReaderLine {
            idx_r: AtomicUsize::new(0),
            // Keep the pointer to the boxed slice for deallocation in Drop
            ptr: raw_slice,
            mask,
            other_dropped: AtomicBool::new(false),
        }),
        idx_w: CachePadded::new(AtomicUsize::new(0)),
    })));
    (
        RingBufferWriter {
            ptr,
            mask,
            cached_max_idx_w: capacity,
            local_idx_w: 0,
            inner,
        },
        RingBufferReader {
            ptr,
            mask,
            local_idx_r: 0,
            cached_idx_w: 0,
            inner,
        },
    )
}

/// Reader index plus cold drop-only metadata packed into the reader's cache line.
/// `ptr`, `mask`, and `other_dropped` are never accessed on `push`/`pull`/`peek`, so
/// packing them here avoids a 3rd cache line with zero hot-path false sharing.
#[repr(C)]
struct ReaderLine<T> {
    idx_r: AtomicUsize,
    ptr: *mut [MaybeUninit<T>],
    mask: usize,
    other_dropped: AtomicBool,
}

/// Internal ringbuffer storage. This type is private to the crate.
///
/// Owned jointly by the single [`RingBufferWriter`] and single [`RingBufferReader`]
/// via a 1-byte `other_dropped` flag (avoiding `Arc`'s strong/weak refcount header).
/// Total heap size is exactly 2 cache lines (128 B on x86_64, 256 B on ARM64) —
/// half the size of `Arc<RingBuffer<T>>`.
#[repr(C)]
struct RingBuffer<T> {
    reader: CachePadded<ReaderLine<T>>,
    idx_w: CachePadded<AtomicUsize>,
}

#[inline]
unsafe fn drop_handle<T>(inner: NonNull<RingBuffer<T>>) {
    // `swap(true, AcqRel)`:
    // - First handle to drop observes `false` and releases all prior writes.
    // - Second handle to drop observes `true`, acquires those writes, and exclusively
    //   reclaims the `Box<RingBuffer<T>>`.
    if inner
        .as_ref()
        .reader
        .other_dropped
        .swap(true, Ordering::AcqRel)
    {
        mem::drop(Box::from_raw(inner.as_ptr()));
    }
}

impl<T> Drop for RingBuffer<T> {
    fn drop(&mut self) {
        // Exclusive access is guaranteed by the Acquire/Release swap in `drop_handle`.
        let mut idx_r = self.reader.idx_r.load(Ordering::Relaxed);
        let idx_w = self.idx_w.load(Ordering::Relaxed);
        let base = self.reader.ptr as *mut MaybeUninit<T>;

        while idx_r != idx_w {
            // SAFETY: we are in Drop and we must clean up any elements still
            // present in the buffer. Since only one producer and one
            // consumer exist, and we're dropping the entire buffer, it is
            // safe to assume we can take ownership of remaining initialized
            // elements between `idx_r` and `idx_w`.
            let t = unsafe { base.add(idx_r & self.reader.mask).read().assume_init() };
            mem::drop(t);
            idx_r = idx_r.wrapping_add(1);
        }

        // At this point we've taken ownership of and dropped every
        // initialized element that was still present in the buffer. It is
        // important to drop all elements before freeing the backing storage
        // so that each element's destructor runs exactly once. Converting
        // the raw pointer back into a `Box` will free the allocation for
        // the slice itself.
        let ptr = unsafe { Box::from_raw(self.reader.ptr) };
        mem::drop(ptr);
    }
}

/// Writer handle of the ringbuffer.
pub struct RingBufferWriter<T> {
    ptr: *mut MaybeUninit<T>,
    mask: usize,
    // Maximum write index (`cached_idx_r + capacity`) before the buffer is full.
    cached_max_idx_w: usize,
    local_idx_w: usize,
    // Kept last so the backing allocation is only freed after all other fields.
    inner: NonNull<RingBuffer<T>>,
}

unsafe impl<T: Send> Send for RingBufferWriter<T> {}
unsafe impl<T: Sync> Sync for RingBufferWriter<T> {}

impl<T> Drop for RingBufferWriter<T> {
    fn drop(&mut self) {
        unsafe { drop_handle(self.inner) };
    }
}

impl<T> RingBufferWriter<T> {
    /// Returns the capacity (number of slots) of the ringbuffer.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.mask + 1
    }

    #[cold]
    fn refresh_cached_max_idx_w(&mut self) -> bool {
        let idx_r = unsafe { self.inner.as_ref() }
            .reader
            .idx_r
            .load(Ordering::Acquire);
        self.cached_max_idx_w = idx_r.wrapping_add(self.capacity());
        self.local_idx_w == self.cached_max_idx_w
    }

    /// Push an element into the RingBuffer.
    ///
    /// Returns `Some(T)` when the buffer is full (giving back ownership of the value), otherwise returns `None` on success.
    #[inline]
    pub fn push(&mut self, t: T) -> Option<T> {
        // Check if the ringbuffer is full.
        if self.is_full() {
            return Some(t);
        }

        // Insert the element in the ringbuffer.
        // SAFETY: `slot` is in bounds and owned by the producer.
        let slot = self.local_idx_w & self.mask;
        unsafe { self.ptr.add(slot).write(MaybeUninit::new(t)) };

        // Let's increment the counter and let it grow indefinitely and potentially overflow resetting it to 0.
        self.local_idx_w = self.local_idx_w.wrapping_add(1);
        unsafe { self.inner.as_ref() }
            .idx_w
            .store(self.local_idx_w, Ordering::Release);

        None
    }

    /// Check if the RingBuffer is full.
    #[inline]
    pub fn is_full(&mut self) -> bool {
        // Check if the ringbuffer is potentially full.
        // `cached_max_idx_w` holds `cached_idx_r.wrapping_add(capacity)`, so a single
        // equality check suffices on the fast path.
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
    mask: usize,
    local_idx_r: usize,
    cached_idx_w: usize,
    // Kept last so the backing allocation is only freed after all other fields.
    inner: NonNull<RingBuffer<T>>,
}

unsafe impl<T: Send> Send for RingBufferReader<T> {}
unsafe impl<T: Sync> Sync for RingBufferReader<T> {}

impl<T> Drop for RingBufferReader<T> {
    fn drop(&mut self) {
        unsafe { drop_handle(self.inner) };
    }
}

impl<T> RingBufferReader<T> {
    /// Returns the capacity (number of slots) of the ringbuffer.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.mask + 1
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
        // Check if the ringbuffer is potentially empty
        if self.is_empty() {
            return None;
        }

        // Remove the element from the ringbuffer.
        // SAFETY: `slot` is in bounds and initialized by the producer.
        let slot = self.local_idx_r & self.mask;
        let t = unsafe { self.ptr.add(slot).read().assume_init() };
        // Let's increment the counter and let it grow indefinitely
        // and potentially overflow resetting it to 0.
        self.local_idx_r = self.local_idx_r.wrapping_add(1);
        unsafe { self.inner.as_ref() }
            .reader
            .idx_r
            .store(self.local_idx_r, Ordering::Release);

        Some(t)
    }

    /// Peek an element from the ringbuffer without pulling it out.
    ///
    /// Returns `Some(&T)` when at lease one element is present, or `None` when the buffer is empty.
    #[inline]
    pub fn peek(&mut self) -> Option<&T> {
        // Check if the ringbuffer is potentially empty
        if self.is_empty() {
            return None;
        }

        let slot = self.local_idx_r & self.mask;
        Some(unsafe { (*self.ptr.add(slot)).assume_init_ref() })
    }

    /// Peek a mutable element from the ringbuffer without pulling it out.
    ///
    /// Returns `Some(&mut T)` when at least one element is present, or `None` when the buffer is empty.
    #[inline]
    pub fn peek_mut(&mut self) -> Option<&mut T> {
        // Check if the ringbuffer is potentially empty
        if self.is_empty() {
            return None;
        }

        let slot = self.local_idx_r & self.mask;
        Some(unsafe { (*self.ptr.add(slot)).assume_init_mut() })
    }

    /// Check if the ringbuffer is empty.
    #[inline]
    pub fn is_empty(&mut self) -> bool {
        // Check if the ringbuffer is potentially empty
        if self.local_idx_r == self.cached_idx_w {
            self.refresh_cached_idx_w()
        } else {
            false
        }
    }
}
