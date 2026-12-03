//! A concurrent memory pool for fixed-size objects.
//!
//! `ArrayPool` allocates arrays of `T` memory according to the compile-time specified `CAP`.
//! The goal is to be able to allocate and deallocate `T` on the fly, but without actually asking
//! the system for more memory until demand exceeds total capacity.
//!
//! Make a pool with `ArrayPool::new`, allocate with `ArrayPool::alloc`, and drop the returned `Orc`
//! pointer to release the memory back to the pool. Release a segment of memory back to the system
//! with `ArrayPool::trim`.
//!
//! # Design
//!
//! Allocating threads must first acquire the lists lock and increment the reference count of the
//! head of the partial list, after which the lists lock can be released and the thread may work
//! with the segment directly, which has its own synchronization.
//!
//! With an acquired segment, the `reserved` counter must be incremented to reserve a slot.
//! When reserved is already at `CAP`, release the reference and try again with a new segment.
//! The thread that reserves the last slot **must** acquire the lists lock and move the segment to
//! the full list. After a reservation has been made, the slot memory is handed to the user as an
//! `Orc` pointer.
//!
//! When the `Orc` pointer drops, the deallocating thread must acquire a partition lock and attach
//! the slot to the list, and then signal availability in the partition bitmap while still holding
//! the lock.
//!
//! After the slot has been stored in a partition, acquire the segment lock to decrement the
//! reservation counter. If the thread is returning a slot to a segment on the full list, it
//! **must** acquire the lists lock and move the segment to the partial list. While still holding
//! the segment lock, decrement the reference count. If the reference count is zero, the thread
//! **must** attempt to swap field `rc` to the `FROZEN` state to claim ownership. If this succeeds,
//! the thread **must** acquire the lists lock and move the segment to the frozen list.
//!
//! # Lock Ordering
//!
//! Nested locking must happen in the following partial order:
//!
//! `Partition Head` → `Partition` → `Segment` → `Grow` → `Pool`
//!
//! For example, a `Partition` lock holder must not attempt to acquire the `Partition Head` lock,
//! as the `Partition Head` holder will already be attempting to acquire `Partition` locks.

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::array;
use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::mem::{ManuallyDrop, offset_of};
use std::ops::{Deref, DerefMut};
use std::ptr::{NonNull, drop_in_place};
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, fence};
use std::thread::sleep;
use std::time::Duration;

use crate::cache_padded::Pad;
use crate::inc_guard::atomic::AtomicIncrementGuard;
use crate::page_size::page_size;
use crate::spin::Sleeplock;

const SEG_PARTITIONS: usize = 4;
const DEFAULT_MIN_SEG_BYTES: usize = 16 * 1024;

/// Sharing policy for `ArrayPool`.
/// The default policy is `Unique` and provides the most compact slot layout. `Orc` pointers may not
/// be cloned in this configuration, but allows it to implement `DerefMut`.
///
/// `Shared` allows `Orc` to be cloned but prevents `DerefMut` from being implemented directly.
/// It works similar to the standard `Arc` in this mode, and provides many of the same methods.
pub trait Policy {
    type Counter;

    /// Returns a new counter associated with no owner.
    fn new() -> Self::Counter;

    /// Returns a new counter associated with exactly one owner.
    fn new_acquired() -> Self::Counter;

    /// Acquire a reference to the slot.
    fn acquire_ref(c: &Self::Counter);

    /// Release a reference to the slot. Returns true if this was the last reference.
    fn release_ref(c: &Self::Counter) -> bool;
}

pub struct Unique;

impl Policy for Unique {
    type Counter = ();

    #[inline(always)]
    fn new() -> Self::Counter {
        ()
    }

    #[inline(always)]
    fn new_acquired() -> Self::Counter {
        ()
    }

    #[inline(always)]
    fn acquire_ref(c: &Self::Counter) {
        unreachable!("Orc cannot be cloned from Unique pool");
    }

    #[inline(always)]
    fn release_ref(c: &Self::Counter) -> bool {
        // It is always ready to deinit because it has a single owner.
        true
    }
}

pub struct Shared;

impl Policy for Shared {
    type Counter = AtomicU32;

    #[inline(always)]
    fn new() -> Self::Counter {
        AtomicU32::new(0)
    }

    #[inline(always)]
    fn new_acquired() -> Self::Counter {
        AtomicU32::new(1)
    }

    #[inline(always)]
    fn acquire_ref(c: &Self::Counter) {
        let old_size = c.fetch_add(1, Relaxed);
        debug_assert!(old_size < u32::MAX / 2, "Orc reference count overflow");
    }

    #[inline(always)]
    fn release_ref(c: &Self::Counter) -> bool {
        if c.fetch_sub(1, Release) != 1 {
            return false;
        }
        fence(Acquire);
        true
    }
}

pub type SharedArrayPool<T> = ArrayPool<T, Shared>;

/// A concurrent memory pool for fixed-size objects.
pub struct ArrayPool<T, P: Policy = Unique> {
    /// Inner pool data. Segments allocated by the pool will update some pool-wide shared data, so
    /// they need to store pointers. This is a stable address for that data.
    inner: NonNull<PoolInner<T, P>>,
    /// No segments will maintain pointers to this field, it is only used by the pool itself.
    /// Contains the number of slots currently being allocated.
    grow_lock: Sleeplock<usize>,
    /// Segment layout cached from `segment_layout`.
    seg_layout: Layout,
    /// Segment capacity, meaning number of allocatable slots.
    /// Cached from `segment_layout`.
    seg_cap: usize,
}

unsafe impl<T, P: Policy> Send for ArrayPool<T, P> {}
unsafe impl<T, P: Policy> Sync for ArrayPool<T, P> {}

pub struct ArrayPoolOpts {
    /// Minimum segments to keep in circulation.
    pub min_segments: u32,
    /// Minimum bytes per segment allocation. (default: 16KiB)
    /// The pool will scale this value up to ensure at least two items are allocated per segment.
    ///
    /// May be useful to get larger segments per allocation when `T` itself is very large, or the
    /// pool will experience bursty allocation patterns.
    pub min_segment_bytes: usize,
}

impl Default for ArrayPoolOpts {
    fn default() -> Self {
        Self { min_segments: 1, min_segment_bytes: DEFAULT_MIN_SEG_BYTES }
    }
}

/// Aligns `v` up to the next multiple of `align`.
/// Asserts `align` is a power of two.
const fn align_up(v: usize, align: usize) -> usize {
    debug_assert!(align.is_power_of_two());
    let mask = align - 1;
    (v + mask) & !mask
}

/// Returns page-aligned `Layout` for pool segments containing `SegmentHeader` and at least two
/// slots. The second return value `usize` is the segment slot capacity.
///
/// Also performs some checks:
///
/// Asserts:
///     1. `page_size` must be > 0, and also be a power of two.
///     2. No padding between segment header and slots.
fn segment_layout<T, P: Policy>(min_seg_bytes: usize, page_size: usize) -> (Layout, usize) {
    assert!(page_size > 0, "ArrayPool expects non-zero system page size");
    assert!(page_size.is_power_of_two(), "ArrayPool expects power of two system page size");

    // ArrayPool wants at least two (usually more) slots per segment.
    let header_layout = Layout::new::<Segment<T, P>>();
    let slot_size = size_of::<UnsafeCell<Slot<T, P>>>();
    let min_slot_layout =
        Layout::array::<UnsafeCell<Slot<T, P>>>(2).expect("ArrayPool slot layout overflow");
    let (seg_layout, slots_offset) =
        header_layout.extend(min_slot_layout).expect("ArrayPool segment layout overflow");

    #[rustfmt::skip]
    debug_assert_eq!(slots_offset, size_of::<Segment<T, P>>(), "ArrayPool expects zero padding between header and slots");

    // Segment size should be within a minimum/maximum size.
    let target_bytes = min_seg_bytes.max(seg_layout.size());
    let page_aligned_seg_bytes = align_up(target_bytes, page_size);

    let layout = Layout::from_size_align(page_aligned_seg_bytes, seg_layout.align())
        .expect("ArrayPool calculated invalid segment layout");

    // Truncates toward zero, so this may leave some wasted trailing bytes, but is safe.
    let cap = (layout.size() - size_of::<Segment<T, P>>()) / slot_size;

    (layout, cap)
}

impl<T, P: Policy> ArrayPool<T, P> {
    /// Returns a new `ArrayPool`.
    pub fn new(opts: ArrayPoolOpts) -> Self {
        let min = opts.min_segments.max(1);

        let page_size = page_size();
        let (seg_layout, seg_cap) = segment_layout::<T, P>(opts.min_segment_bytes, page_size);

        let inner_layout = Layout::new::<PoolInner<T, P>>();
        let inner_size = size_of::<PoolInner<T, P>>();
        let segment_bytes = seg_layout.size().saturating_mul(min as usize);
        let allocated_bytes = AtomicUsize::new(segment_bytes.saturating_add(inner_size));

        debug_assert!(size_of::<PoolInner<T, P>>() > 0, "PoolInner must not be a ZST");

        // SAFETY: Layout of `PoolInner` has non-zero size. ^^
        let inner_ptr: *mut PoolInner<T, P> = unsafe { alloc(inner_layout).cast() };
        if inner_ptr.is_null() {
            handle_alloc_error(inner_layout);
        }

        // SAFETY: `inner_ptr` is non-null and valid to dereference.
        // Initializing the lists here is fine because it is heap allocated and will not move again.
        unsafe {
            (*inner_ptr).in_flight_allocs = Default::default();
            (*inner_ptr).allocated_bytes = allocated_bytes;
            (*inner_ptr).in_flight_deallocs = Pad::new(Default::default());
            (*inner_ptr).lists = Sleeplock::new(Lists::uninit(min));
            (*inner_ptr).seg_layout = seg_layout;
            (*inner_ptr).seg_cap = seg_cap;

            // `inner_ptr` points to heap memory, and both `stats` and `lists` are initialized,
            // now `init` the links.
            let lists = (*inner_ptr).lists.get_mut();
            lists.init_to_self();

            let inner_nn = NonNull::new_unchecked(inner_ptr);
            for _ in 0..min {
                let seg: NonNull<Segment<T, P>> =
                    Segment::new_on_heap(inner_nn, seg_cap, seg_layout);
                Lists::push_to_partial_head(lists, seg.cast());
            }

            let grow_lock = Sleeplock::new(0);
            Self { inner: inner_nn, grow_lock, seg_layout, seg_cap }
        }
    }

    /// Returns the pool segment layout.
    pub fn layout(&self) -> Layout {
        self.seg_layout
    }

    /// Returns the number of allocatable slots per segment.
    pub fn cap(&self) -> usize {
        self.seg_cap
    }

    /// Allocates `value` in the pool and returns an `Orc` pointer to access it.
    pub fn alloc<'pool>(&'pool self, value: T) -> Orc<'pool, T, P> {
        // SAFETY: `inner` is valid to dereference.
        // It is not deallocated until the pool is dropped.
        let _alloc_sig_guard = unsafe { (*self.inner.as_ptr()).is_allocating() };

        'retry: loop {
            let acquired = unsafe { (*self.inner.as_ptr()).lists.lock().acquire_partial() };

            let header = match acquired {
                Ok(Some(head)) => head,
                Ok(None) => {
                    self.lock_grow();
                    continue 'retry;
                }
                Err(Blocked) => {
                    snooze();
                    continue 'retry;
                }
            };

            // SAFETY: `header` is valid to dereference.
            // Segments are not deallocated until they hit the frozen list, or the pool drops.
            // Now lock_reserve can safely acquire the lists lock when needed without deadlocking.
            unsafe { Segment::lock_reserve(header) };
            let slot = Segment::<T, P>::alloc_reserved(header.cast(), value);
            return Orc::new(slot);
        }
    }

    /// Attempts to acquire the grow lock and allocate new memory.
    /// If another thread wins the race, yield and return.
    fn lock_grow(&self) {
        let Some(mut grow_lock) = self.grow_lock.try_lock() else {
            snooze();
            return;
        };

        // SAFETY: `inner` is valid to dereference.
        // The memory is not deallocated until the pool is dropped.
        unsafe {
            let inner_ptr = self.inner.as_ptr();
            let lists_ptr = &raw const (*inner_ptr).lists;

            let deallocs = (*inner_ptr).in_flight_deallocs.value.load(Relaxed);
            let allocs = (*inner_ptr).in_flight_allocs.load(Relaxed);
            if deallocs >= (allocs + *grow_lock) {
                // Avoid allocating when deallocators/inbound memory can handle it.
                snooze();
                return;
            }

            // Mark the number of slots this thread will add.
            *grow_lock += self.seg_cap;
            drop(grow_lock);

            let seg = Segment::<T, P>::new_on_heap(self.inner, self.seg_cap, self.seg_layout);
            (*inner_ptr).allocated_bytes.fetch_add((*inner_ptr).seg_layout.size(), Relaxed);

            let mut lists_lock = (*lists_ptr).lock();
            lists_lock.push_to_partial_head(seg.cast());
            drop(lists_lock);

            // Now the new slots are in the pool, undo the mark.
            let mut grow_lock = self.grow_lock.lock();
            *grow_lock -= self.seg_cap;
            // Drop explicitly just in case more is added to this function.
            // It doesn't need to be locked anymore.
            drop(grow_lock);
        }
    }
} // impl ArrayPool

impl<'pool, T: Default, P: Policy> ArrayPool<T, P> {
    pub fn default(&'pool self) -> Orc<'pool, T, P> {
        self.alloc(T::default())
    }
}

/// Returns the number of items in `list`.
fn count_list(list: NonNull<Link>) -> usize {
    unsafe {
        let mut count = 0;
        let ptr = list.as_ptr();
        let mut curr = *(*ptr).next.get();
        while curr != list {
            count += 1;
            curr = *(*curr.as_ptr()).next.get();
        }
        count
    }
}

/// Deallocate `list`.
///
/// # Safety
///
/// `list` must no longer be referenced and must have been allocated with `layout`.
unsafe fn dealloc_list<T, P: Policy>(list: NonNull<Link>, layout: Layout) {
    while let Some(node) = Link::pop_head(list) {
        let seg = Segment::<T, P>::from_link(node);
        unsafe { dealloc(seg.as_ptr().cast(), layout) };
    }
}

impl<T, P: Policy> Drop for ArrayPool<T, P> {
    fn drop(&mut self) {
        let inner_ptr = self.inner.as_ptr();
        // SAFETY: `inner_ptr` is valid to dereference. It gets deallocated at the end of this fn.
        // The layouts used for deallocation are the same ones used in `alloc` calls.
        unsafe {
            let lists = (*inner_ptr).lists.get_mut();

            let partial = count_list(lists.partial);
            let full = count_list(lists.full);
            let frozen = count_list(lists.frozen);

            #[rustfmt::skip]
            debug_assert!(Link::is_empty(lists.full), "All slots must be returned before pool dealloc");

            dealloc_list::<T, P>(lists.frozen, self.seg_layout);
            dealloc_list::<T, P>(lists.partial, self.seg_layout);

            let link_layout = Layout::new::<Link>();
            dealloc(lists.partial.as_ptr().cast(), link_layout);
            dealloc(lists.full.as_ptr().cast(), link_layout);
            dealloc(lists.frozen.as_ptr().cast(), link_layout);

            dealloc(inner_ptr.cast(), Layout::new::<PoolInner<T, P>>());
        }
    }
}

pub type SharedOrc<'pool, T> = Orc<'pool, T, Shared>;

/// A thread-safe reference-counting pointer.
pub struct Orc<'pool, T, P: Policy = Unique> {
    slot: NonNull<Slot<T, P>>,
    _pd: PhantomData<&'pool ()>,
}

unsafe impl<'pool, T, P: Policy> Send for Orc<'pool, T, P> {}
unsafe impl<'pool, T, P: Policy> Sync for Orc<'pool, T, P> {}

impl<'pool, T, P: Policy> Orc<'pool, T, P> {
    /// Returns a new `Orc` pointer.
    ///
    /// # Safety
    ///
    /// `slot` must be a a valid pointer to allocated memory.
    fn new(slot: NonNull<Slot<T, P>>) -> Self {
        Orc { slot, _pd: PhantomData }
    }

    /// Drops the user data `T` in place.
    ///
    /// # Safety
    ///
    /// Has the same safety requirements as `drop_in_place`. User data `T` must be initialized and
    /// not already dropped.
    #[inline]
    unsafe fn drop_user_data(&mut self) {
        unsafe {
            let data: *mut ManuallyDrop<T> = &raw mut (*self.slot.as_ptr()).payload.data;
            drop_in_place(data as *mut T);
        }
    }

    /// Returns a reference to the inner data.
    #[inline]
    pub fn as_ref(&self) -> &T {
        unsafe { &(*self.slot.as_ptr()).payload.data }
    }
}

impl<'pool, T, P: Policy> Deref for Orc<'pool, T, P> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        unsafe { &(*self.slot.as_ptr()).payload.data }
    }
}

// TODO: Maybe check methods on standard Arc and add some, like the get_mut that returns Option.

// Only for `Unique` pools.
impl<'pool, T> DerefMut for Orc<'pool, T, Unique> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut (*self.slot.as_ptr()).payload.data }
    }
}

// Only for `Shared` pools.
impl<'pool, T> Clone for Orc<'pool, T, Shared> {
    #[inline]
    fn clone(&self) -> Self {
        unsafe {
            Shared::acquire_ref(&(*self.slot.as_ptr()).rc);
        }
        Self { slot: self.slot, _pd: PhantomData }
    }
}

impl<'pool, T, P: Policy> Drop for Orc<'pool, T, P> {
    #[inline]
    fn drop(&mut self) {
        unsafe {
            let slot_ptr = self.slot.as_ptr();
            // Depending on P (share policy), this either returns true immediately, or releases a
            // slot reference and returns true if `rc == 1`.
            if P::release_ref(&(*slot_ptr).rc) {
                let header = (*slot_ptr).header;
                self.drop_user_data();
                Segment::<T, P>::lock_dealloc_slot(header, self.slot);
            }
        }
    }
}

/// Shared pool data.
#[repr(C)]
struct PoolInner<T, P: Policy> {
    lists: Sleeplock<Lists<T, P>>,
    seg_layout: Layout,
    seg_cap: usize,
    /// Number of allocation operations in progress.
    in_flight_allocs: AtomicUsize,
    /// Total heap byte size of **all** pool allocations. Includes segment memory and any internal
    /// structures such as `PoolInner`.
    allocated_bytes: AtomicUsize,
    /// Number of deallocation operations in progress.
    in_flight_deallocs: Pad<AtomicUsize>,
}

impl<T, P: Policy> PoolInner<T, P> {
    /// Increments the allocating counter and returns a guard to decrement it on drop.
    fn is_allocating<'a>(&'a self) -> AtomicIncrementGuard<'a> {
        AtomicIncrementGuard::new(&self.in_flight_allocs)
    }

    /// Increments the deallocating counter and returns a guard to decrement it on drop.
    fn is_deallocating<'a>(&'a self) -> AtomicIncrementGuard<'a> {
        AtomicIncrementGuard::new(&self.in_flight_deallocs.value)
    }
}

/// Manages the intrusive linked lists of segments that form the pool. Lists are circular and
/// organized by capacity state. The three fields `partial`, `full`, and `frozen` are "dummy" links.
/// When a list is empty, the dummy `prev` and `next` point to itself. When it has exactly one item,
/// they point to that one item, and the `prev` and `next` of that one item point back to the dummy.
/// Otherwise, `next` points to the head of the list and `prev` to the tail.
struct Lists<T, P: Policy> {
    partial: NonNull<Link>,
    full: NonNull<Link>,
    frozen: NonNull<Link>,
    /// Number of allocated segments across all lists.
    num_segments: u32,
    /// Minimum segments to keep allocated.
    min_segments: u32,
    _pd: PhantomData<(T, P)>,
}

/// The list is blocked by a frozen segment.
struct Blocked;

impl<T, P: Policy> Lists<T, P> {
    /// Returns a new uninitialized `Lists` that must be initialized before use.
    fn uninit(min: u32) -> Self {
        unsafe {
            let layout = Layout::new::<Link>();

            let alloc_link = || {
                let ptr = alloc(layout) as *mut Link;
                if ptr.is_null() {
                    handle_alloc_error(layout);
                }
                ptr.write(Link::uninit());
                NonNull::new_unchecked(ptr)
            };

            Lists {
                partial: alloc_link(),
                full: alloc_link(),
                frozen: alloc_link(),
                num_segments: 0,
                min_segments: min,
                _pd: PhantomData,
            }
        }
    }

    /// Initializes the list links using the current pointers of `self`.
    ///
    /// # Safety
    ///
    /// Must be called only after `self` resides at its final memory address.
    unsafe fn init_to_self(&mut self) {
        unsafe {
            Link::init(self.partial);
            Link::init(self.full);
            Link::init(self.frozen);
        }
    }

    // Returns an acquired reference to a partially filled segment, or None when no segments are
    // available for allocation. Returns an error if the list is blocked.
    #[inline]
    fn acquire_partial(&mut self) -> Result<Option<NonNull<Segment<T, P>>>, Blocked> {
        if let Some(header) = self.partial_head() {
            let ptr = header.as_ptr();
            // SAFETY: `header_ptr` is valid to dereference.
            // Segment memory is not deallocated while the lock is held.
            unsafe {
                let inner_ptr = (*ptr).pool_inner.as_ptr();

                let prev_rc = (*ptr).rc.fetch_add(1, Acquire);
                if prev_rc < 0 || prev_rc as usize >= (*inner_ptr).seg_cap {
                    // The segment is frozen and the freezer is on the way to clear it,
                    // or the segment is over-acquired and won't be able to serve the request.
                    // The thread that takes the last slot will move it.
                    (*ptr).rc.fetch_sub(1, Relaxed);
                    return Err(Blocked);
                }
            }
            return Ok(Some(header));
        }

        // Try to recycle a frozen segment.
        if let Some(header) = self.pop_frozen_to_partial_head() {
            // SAFETY: `header` is valid to dereference.
            // Segment memory is not deallocated while the lock is held.
            unsafe { (*header.as_ptr()).rc.store(1, Release) };
            return Ok(Some(header));
        }

        // The pool has nothing available.
        Ok(None)
    }

    /// Returns a pointer to the head of the partial list, or None when the list is empty.
    #[inline]
    fn partial_head(&self) -> Option<NonNull<Segment<T, P>>> {
        // SAFETY: `self.partial.next` is inside an allocated `SegmentHeader`.
        unsafe {
            if Link::is_empty(self.partial) {
                return None;
            }
            let partial = *(*self.partial.as_ptr()).next.get();
            Some(Segment::from_link(partial))
        }
    }

    /// Moves a segment in the partial list to the full list.
    ///
    /// # Safety
    ///
    /// `header` must be valid to dereference.
    #[inline]
    unsafe fn move_partial_to_full(&mut self, header: NonNull<Segment<T, P>>) {
        unsafe {
            let link = Segment::link_ptr(header);
            Link::move_head(self.full, link);
        }
    }

    /// Moves a segment in the partial list to the frozen list.
    ///
    /// # Safety
    ///
    /// `header` must be valid to dereference.
    #[inline]
    unsafe fn move_partial_to_frozen(&mut self, header: NonNull<Segment<T, P>>) {
        unsafe {
            let link = Segment::link_ptr(header);
            Link::move_head(self.frozen, link);
        }
    }

    /// Moves a segment in the full list to the partial list tail.
    ///
    /// # Safety
    ///
    /// `header` must be valid to dereference.
    #[inline]
    unsafe fn move_full_to_partial_tail(&mut self, header: NonNull<Segment<T, P>>) {
        unsafe {
            let link = Segment::link_ptr(header);
            Link::move_tail(self.partial, link);
        }
    }

    /// Pops a segment off the frozen list head and decrements segment count.
    #[inline]
    fn pop_frozen(&mut self) -> Option<NonNull<Segment<T, P>>> {
        // SAFETY: `first_frozen_link` is inside an allocated `SegmentHeader`.
        let header = unsafe {
            let first_frozen_link = Link::pop_head(self.frozen)?; // Empty list, early return.
            Segment::from_link(first_frozen_link)
        };
        self.num_segments = self.num_segments.saturating_sub(1);
        Some(header)
    }

    /// Pops a segment off the frozen list and resets it before attaching it to the partial list head.
    #[inline]
    fn pop_frozen_to_partial_head(&mut self) -> Option<NonNull<Segment<T, P>>> {
        unsafe {
            if Link::is_empty(self.frozen) {
                return None;
            }

            let first_frozen_link = *(*self.frozen.as_ptr()).next.get();

            // Segments on partial **must** be ready to use, so reset it.
            let header = Segment::from_link(first_frozen_link);
            Segment::reset(header);

            // Attach it.
            Link::move_head(self.partial, first_frozen_link);
            Some(header)
        }
    }

    /// Attaches a segment to the partial list head and increments segment count.
    ///
    /// # Safety
    ///
    /// `header` must be valid to dereference.
    #[inline]
    unsafe fn push_to_partial_head(&mut self, header: NonNull<Segment<T, P>>) {
        unsafe {
            let link = Segment::link_ptr(header);
            Link::push_head(self.partial, link);
        }
        self.num_segments = self.num_segments.saturating_add(1);
    }
} // impl Lists

/// Circular list links. The internal links are dangling pointers and must be initialized with
/// `init` after reaching a stable memory address.
#[repr(C)]
struct Link {
    prev: UnsafeCell<NonNull<Link>>,
    next: UnsafeCell<NonNull<Link>>,
}

impl Link {
    /// Returns a new `Link` with dangling pointers.
    /// The returned structure must be initialized using `Link::init` before use.
    #[inline]
    const fn uninit() -> Self {
        Self {
            prev: UnsafeCell::new(NonNull::dangling()),
            next: UnsafeCell::new(NonNull::dangling()),
        }
    }

    /// Initializes `list` as linking to itself.
    ///
    /// # Safety
    ///
    /// `list` must be valid to dereference.
    #[inline]
    unsafe fn init(list: NonNull<Link>) {
        let ptr = list.as_ptr();
        unsafe {
            *(*ptr).next.get() = list;
            *(*ptr).prev.get() = list;
        }
    }

    /// Returns `true` if the list is empty.
    ///
    /// # Safety
    ///
    /// `list` must be valid to dereference.
    #[inline]
    unsafe fn is_empty(list: NonNull<Link>) -> bool {
        unsafe { *(*list.as_ptr()).next.get() == list }
    }

    /// Detaches `seg` from its current list by storing dangling pointers.
    ///
    /// # Safety
    ///
    /// `seg` must be valid to dereference.
    #[inline]
    unsafe fn unlink(seg: NonNull<Link>) {
        let ptr = seg.as_ptr();
        unsafe {
            let prev = *(*ptr).prev.get();
            let next = *(*ptr).next.get();
            *(*prev.as_ptr()).next.get() = next;
            *(*next.as_ptr()).prev.get() = prev;
            *(*ptr).prev.get() = NonNull::dangling();
            *(*ptr).next.get() = NonNull::dangling();
        }
    }

    /// Moves `seg` to the head of `list`. It is not necessary to `unlink` it first.
    ///
    /// # Safety
    ///
    /// `list` and `seg` must be valid to dereference.
    #[inline]
    unsafe fn move_head(list: NonNull<Link>, seg: NonNull<Link>) {
        let list_ptr = list.as_ptr();
        let seg_ptr = seg.as_ptr();
        unsafe {
            // Patch old list.
            let prev = *(*seg_ptr).prev.get();
            let next = *(*seg_ptr).next.get();
            *(*prev.as_ptr()).next.get() = next;
            *(*next.as_ptr()).prev.get() = prev;

            // Attach to new list head.
            let first = *(*list_ptr).next.get();
            *(*seg_ptr).prev.get() = list;
            *(*seg_ptr).next.get() = first;
            *(*first.as_ptr()).prev.get() = seg;
            *(*list_ptr).next.get() = seg;
        }
    }

    /// Moves `seg` to the tail of `list`. It is not necessary to `unlink` it first.
    ///
    /// # Safety
    ///
    /// `list` and `seg` must be valid to dereference.
    #[inline]
    unsafe fn move_tail(list: NonNull<Link>, seg: NonNull<Link>) {
        let list_ptr = list.as_ptr();
        let seg_ptr = seg.as_ptr();
        unsafe {
            // Patch old list.
            let old_prev = *(*seg_ptr).prev.get();
            let old_next = *(*seg_ptr).next.get();
            *(*old_prev.as_ptr()).next.get() = old_next;
            *(*old_next.as_ptr()).prev.get() = old_prev;

            // Attach to new list tail.
            let last = *(*list_ptr).prev.get();
            *(*seg_ptr).prev.get() = last;
            *(*seg_ptr).next.get() = list;
            *(*last.as_ptr()).next.get() = seg;
            *(*list_ptr).prev.get() = seg;
        }
    }

    /// Attaches `seg` to the head of `list`.
    ///
    /// # Safety
    ///
    /// `list` and `seg` must be valid to dereference.
    #[inline]
    unsafe fn push_head(list: NonNull<Link>, seg: NonNull<Link>) {
        let list_ptr = list.as_ptr();
        let seg_ptr = seg.as_ptr();
        unsafe {
            let first = *(*list_ptr).next.get();
            *(*seg_ptr).prev.get() = list;
            *(*seg_ptr).next.get() = first;
            *(*first.as_ptr()).prev.get() = seg;
            *(*list_ptr).next.get() = seg;
        }
    }

    /// Pops and returns the head of `list`.
    ///
    /// # Safety
    ///
    /// `list` must be valid to dereference.
    #[inline]
    unsafe fn pop_head(list: NonNull<Link>) -> Option<NonNull<Link>> {
        // SAFETY: `list` is valid to dereference.
        // The list is not empty, so `next` must also be valid to dereference.
        unsafe {
            if Self::is_empty(list) {
                return None;
            }
            let first_link = *(*list.as_ptr()).next.get();
            Self::unlink(first_link);
            Some(first_link)
        }
    }
} // impl Links

// >>>

// These are originally from the Linux kernel, but have been modified.
// https://rust.docs.kernel.org/src/kernel/lib.rs.html#220-228

#[doc(hidden)]
fn assert_same_type<T>(_: T, _: T) {}

macro_rules! container_of {
    ($field_ptr:expr, $Container:ty, $($fields:tt)*) => {{
        let offset: usize = ::core::mem::offset_of!($Container, $($fields)*);
        let field_ptr = $field_ptr;
        unsafe {
            let container_ptr = field_ptr.byte_sub(offset).cast::<$Container>();
            assert_same_type(field_ptr, (&raw const (*container_ptr).$($fields)*).cast_mut());
            container_ptr
        }
    }}
}

// <<<

/// Individual allocatable memory area for `ArrayPool`.
/// This type is what gets heap allocated during normal runtime operation of the pool.
/// It is usually allocated as page-sized, or some multiple of the system page size,
/// with the data region (slots) trailing the struct.
#[rustfmt::skip]
#[repr(C)]
struct Segment<T, P: Policy> {
    /// Reference count tracking the number of threads holding pointers to this segment.
    rc: AtomicI32,
    /// Index tracking the bump-allocation boundary. Used during initial "fast" phase of slot
    /// allocation. When exhausted, allocations come from `partition_head`.
    bump_index: AtomicU64,
    /// Bitmap state for `partitions`. The `partitions.len()` least significant bits are used to
    /// track availability of the partitions. Bits are zero when the partition is empty.
    /// Readable lock-free.
    partitions_bm: AtomicU32,
    /// Primary partition for allocators.
    partition_head: Sleeplock<Option<NonNull<Slot<T, P>>>>,
    /// Sharded partitions for deallocators. Reserved slots are returned to partitions here, and
    /// allocating threads lock a partition (using `partitions_bm` as a hint) to steal the list back
    /// to `partition_head` as needed.
    partitions: [Sleeplock<Option<NonNull<Slot<T, P>>>>; SEG_PARTITIONS],
    /// Number of slots reserved for allocation. It must be incremented on allocation and
    /// decremented *after* a slot is linked back to a partition.
    /// When the segment is full `(reserved == cap)` it must be moved from partial to full.
    reserved: Sleeplock<usize>,
    // Intrusive links to other segments. Accessed by the holder of the pool lists lock.
    link: Link,
    /// Shared pool data.
    pool_inner: NonNull<PoolInner<T, P>>,
}

impl<T, P: Policy> Segment<T, P> {
    /// Frozen segment sentinel value.
    const FROZEN: i32 = i32::MIN;

    /// Returns a pointer to the slot at `index`.
    /// Asserts `index` < segment cap.
    ///
    /// # Safety
    ///
    /// `seg` must be valid to dereference.
    #[inline]
    unsafe fn slot_ptr(seg: NonNull<Self>, index: usize) -> *mut UnsafeCell<Slot<T, P>> {
        let ptr = seg.as_ptr();
        // SAFETY: `ptr` points to `Segment` followed by `cap` slots.
        unsafe {
            let inner_ptr = (*ptr).pool_inner.as_ptr();
            debug_assert!(index < (*inner_ptr).seg_cap, "slot index out of bounds");
            let base = ptr.cast::<u8>();
            let first_slot_ptr = base.add(size_of::<Self>()).cast::<UnsafeCell<Slot<T, P>>>();
            first_slot_ptr.add(index)
        }
    }

    /// Allocates a new segment on the heap. Header fields are initialized and each slot has a valid
    /// header pointer. The slot payloads are None and must be set on allocation.
    ///
    /// # Panics
    ///
    /// Panics when the global allocator fails to allocate memory.
    ///
    /// # Safety
    ///
    /// `inner` must be valid to dereference. `layout` must be large enough to hold `Self` and `cap`
    /// number of slots after it. The values can be safely acquired from fn `segment_layout`.
    unsafe fn new_on_heap(
        inner: NonNull<PoolInner<T, P>>,
        cap: usize,
        layout: Layout,
    ) -> NonNull<Self> {
        // SAFETY: This block allocates some memory and initializes it.
        // Remaining unsafety comes from pointer dereferences, but since this block allocates the
        // memory and checks it, it should be safe.
        unsafe {
            let seg_ptr: *mut Segment<T, P> = alloc(layout).cast();
            if seg_ptr.is_null() {
                handle_alloc_error(layout);
            }

            seg_ptr.write(Segment {
                partition_head: Sleeplock::new(None),
                partitions: array::from_fn(|_| Sleeplock::new(None)),
                pool_inner: inner,
                rc: 0.into(),
                bump_index: 0.into(),
                reserved: Sleeplock::new(0),
                link: Link::uninit(),
                partitions_bm: 0.into(),
            });

            let seg_nn = NonNull::new_unchecked(seg_ptr);

            for i in 0..cap {
                let slot_cell_ptr = Self::slot_ptr(seg_nn, i);
                let slot_ptr: *mut Slot<T, P> = (*slot_cell_ptr).get();

                (&raw mut (*slot_ptr).header).write(seg_nn);
                (&raw mut (*slot_ptr).payload.next).write(None);
                (&raw mut (*slot_ptr).rc).write(P::new());
            }

            seg_nn
        }
    }

    /// Allocates a reserved slot from the segment.
    ///
    /// # Safety
    ///
    /// `seg` must be valid to dereference.
    #[inline]
    fn alloc_reserved(seg: NonNull<Self>, value: T) -> NonNull<Slot<T, P>> {
        let seg_ptr = seg.as_ptr();
        // SAFETY: `seg_ptr` is valid to dereference.
        // Segment memory is never deallocated while threads hold acquired references.
        unsafe {
            debug_assert!((*seg_ptr).rc.load(Acquire) > 0);

            // This
            let bump_index = (*seg_ptr).bump_index.fetch_add(1, Acquire);
            debug_assert_ne!(bump_index, u64::MAX);

            let inner_ptr = (*seg_ptr).pool_inner.as_ptr();
            let slot = if bump_index < ((*inner_ptr).seg_cap as u64) {
                let slot_cell_ptr = Self::slot_ptr(seg, bump_index as usize);
                let slot_ptr = (*slot_cell_ptr).get();

                debug_assert!(!slot_ptr.is_null());
                // It is okay to make a `NonNull` here because the pointer is definitely non-null,
                // see safety comment above.
                NonNull::new_unchecked(slot_ptr)
            } else {
                Self::alloc_reserved_from_partition(seg)
            };
            let slot_ptr = slot.as_ptr();

            // Depending on P (share policy), this is either a no-op or acquires the first slot reference.
            (*slot_ptr).rc = P::new_acquired();
            (*slot_ptr).payload.data = ManuallyDrop::new(value);
            slot
        }
    }

    /// Allocates a reserved slot from segment partitions.
    ///
    /// # Safety
    ///
    /// `seg` must be valid to dereference.
    #[inline]
    unsafe fn alloc_reserved_from_partition(seg: NonNull<Self>) -> NonNull<Slot<T, P>> {
        let ptr = seg.as_ptr();
        // SAFETY: `seg_ptr` is a valid pointer to allocated and initialized memory.
        // Segment memory is never deallocated while threads hold acquired references.
        unsafe {
            let mut partition_head_lock = {
                let mut partition_head_lock = (*ptr).partition_head.lock();
                if let Some(head) = *partition_head_lock {
                    *partition_head_lock = (*head.as_ptr()).payload.next;
                    return head;
                }
                partition_head_lock
            };

            // Steal a list into the partition head.
            let list = 'steal: loop {
                let mut map = (*ptr).partitions_bm.load(Acquire);
                debug_assert!(map != 0, "Bitmap must be >0 while holding lock");

                while map != 0 {
                    let index = map.trailing_zeros() as usize;
                    let mask = 1u32 << index;
                    map &= !mask;

                    if let Some(mut guard) = (*ptr).partitions[index].try_lock() {
                        let head = guard.take();
                        (*ptr).partitions_bm.fetch_and(!mask, Release);
                        if let Some(list) = head {
                            break 'steal list;
                        }
                    }
                }
            };

            // Keep the first slot for this thread and put the next one back in the partition head.
            *partition_head_lock = (*list.as_ptr()).payload.next;
            list
        }
    }

    /// Returns the `SegmentHeader` associated with `link`.
    ///
    /// # Safety
    ///
    /// `link` and the returned pointer must be in bounds of the same allocation.
    #[inline]
    unsafe fn from_link(link: NonNull<Link>) -> NonNull<Self> {
        let header_ptr = container_of!(link.as_ptr(), Self, link);
        unsafe { NonNull::new_unchecked(header_ptr) }
    }

    /// Returns a pointer to the `Link` of `header`.
    ///
    /// # Safety
    ///
    /// `header` must be valid to dereference.
    #[inline]
    unsafe fn link_ptr(header: NonNull<Self>) -> NonNull<Link> {
        unsafe {
            let header_link = &raw mut (*header.as_ptr()).link;
            NonNull::new_unchecked(header_link)
        }
    }

    /// Reserves a slot in the segment by incrementing the reservation counter.
    /// Assumes a slot *can* be available. (rc < cap)
    ///
    /// # Safety
    ///
    /// `header` must be valid to dereference.
    #[inline]
    unsafe fn lock_reserve(seg: NonNull<Self>) {
        let seg_ptr = seg.as_ptr();
        unsafe {
            let mut segment_lock = (*seg_ptr).reserved.lock();

            // This path assumes the slot has something available, otherwise the acquisition should
            // have been rejected.
            let inner_ptr = (*seg_ptr).pool_inner.as_ptr();
            debug_assert!(*segment_lock < (*inner_ptr).seg_cap);

            *segment_lock += 1;
            if *segment_lock == (*inner_ptr).seg_cap {
                // This reservation exhausted the segment, move it to full.
                let inner_ptr = (*seg_ptr).pool_inner.as_ptr();
                let mut lists_lock = (*inner_ptr).lists.lock();
                lists_lock.move_partial_to_full(seg);
            }
        }
    }

    /// Returns a slot to the segment.
    ///
    /// # Safety
    ///
    /// `header` and `slot` must be valid to dereference, and `slot` must be allocated from `header`.
    #[inline]
    unsafe fn lock_dealloc_slot(header: NonNull<Self>, slot: NonNull<Slot<T, P>>) {
        // SAFETY: `inner_ptr` is valid to dereference, it lives as long as the pool.
        unsafe {
            let inner_ptr = (*header.as_ptr()).pool_inner.as_ptr();
            let _dealloc_guard = (*inner_ptr).is_deallocating();

            Self::lock_push_partition(header, slot);
            Self::lock_release_unreserve(header);
        }
    }

    /// Attaches `slot` to an array partition in `header`. This effectively makes the slot
    /// allocatable again, so it should only be called when finished handling the slot.
    /// Slot must be allocated from the header.
    ///
    /// # Safety
    ///
    /// `header` and `slot` must be valid to dereference, and `slot` must be allocated from `header`.
    #[inline]
    unsafe fn lock_push_partition(header: NonNull<Self>, slot: NonNull<Slot<T, P>>) {
        let ptr = header.as_ptr();
        unsafe {
            let index = Self::natural_index(header, slot);
            let num_partitions = (*ptr).partitions.len();

            let (mut lock, index) = (0..num_partitions)
                .find_map(|offset| {
                    let index = (index + offset) % (*ptr).partitions.len();
                    (*ptr).partitions[index].try_lock().map(|lock| (lock, index))
                })
                .unwrap_or_else(|| ((*ptr).partitions[index].lock(), index));

            (*slot.as_ptr()).payload.next = *lock;
            *lock = Some(slot);
            (*ptr).partitions_bm.fetch_or(1u32 << index, Release);
        }
    }

    /// Releases a reservation on the segment.
    ///
    /// # Safety
    ///
    /// `header` must be valid to dereference.
    #[inline]
    unsafe fn lock_release_unreserve(seg: NonNull<Self>) {
        let seg_ptr = seg.as_ptr();
        // SAFETY: `header_ptr` is valid to dereference, so it is okay to grab `inner_ptr` and
        // dereference that too, because `PoolInner` lives as long as the pool.
        unsafe {
            let inner_ptr = (*seg_ptr).pool_inner.as_ptr();
            let mut segment_lock = (*seg_ptr).reserved.lock();

            debug_assert!(*segment_lock > 0);

            // If the segment is no longer full, move it off the full list.
            *segment_lock -= 1;
            if *segment_lock == (*inner_ptr).seg_cap - 1 {
                let mut lists_lock = (*inner_ptr).lists.lock();
                lists_lock.move_full_to_partial_tail(seg);
            }

            // Reference release and opportunistic freeze attempt.
            if (*seg_ptr).rc.fetch_sub(1, Release) == 1
                && (*seg_ptr).rc.compare_exchange(0, Self::FROZEN, Acquire, Relaxed).is_ok()
            {
                let mut lists_lock = (*inner_ptr).lists.lock();

                // Frozen list requires no aliasing on its segments. Move the segment over and
                // release the lists lock when all reads/writes to the segment are done.
                drop(segment_lock);

                if lists_lock.num_segments > lists_lock.min_segments {
                    // Pool is over capacity, this segment can just be deallocated.
                    lists_lock.num_segments -= 1;
                    Link::unlink(Self::link_ptr(seg));
                    drop(lists_lock);

                    dealloc(seg.as_ptr().cast(), (*inner_ptr).seg_layout);
                    (*inner_ptr).allocated_bytes.fetch_sub((*inner_ptr).seg_layout.size(), Relaxed);
                    return;
                }

                // Freeze it.
                lists_lock.move_partial_to_frozen(seg);
            }
        }
    }

    /// Returns the natural partition index of `slot`.
    /// The natural index is the partition that the slot will be assigned to, if it can be acquired.
    ///
    /// # Safety
    ///
    /// `header` and `slot` must be valid to dereference, and `slot` must be allocated from `header`.
    #[inline]
    unsafe fn natural_index(header: NonNull<Self>, slot: NonNull<Slot<T, P>>) -> usize {
        let header_ptr = header.as_ptr();
        let start_byte = header_ptr as *const _ as *const u8;
        let header_size = size_of::<Self>();

        // SAFETY: `Pool::new` asserts no padding between `header` and `slots` fields.
        unsafe {
            let array_start = start_byte.add(header_size).cast();
            let index = slot.as_ptr().offset_from(array_start);
            debug_assert!(index >= 0);
            index as usize % (*header_ptr).partitions.len()
        }
    }

    /// Resets a segment to pristine state.
    ///
    /// # Safety
    ///
    /// `header` must be valid to dereference. It must be uniquely owned by the caller because it
    /// will bypass the lock and write directly to the memory.
    #[inline]
    unsafe fn reset(header: NonNull<Self>) {
        let header_ptr = header.as_ptr();
        // SAFETY: `header_ptr` is a valid pointer to allocated and initialized memory.
        // This thread has exclusive access to it for the duration of the call.
        unsafe {
            let reserved_ptr = *(*header_ptr).reserved.data_ptr();

            #[rustfmt::skip]
            debug_assert_eq!(reserved_ptr, 0, "Expected segment to be unreserved, has {} reservations", reserved_ptr);

            *(*header_ptr).partition_head.data_ptr() = None;
            let partitions_ptr = (*header_ptr).partitions.as_ptr();
            for i in 0..(*header_ptr).partitions.len() {
                let n_ptr = partitions_ptr.add(i);
                (*n_ptr).data_ptr().write(None);
            }
            (*header_ptr).bump_index.store(0, Relaxed);
            (*header_ptr).partitions_bm.store(0, Release);
        }
    }
} // impl Segment

/// Individual allocatable memory area within a segment.
struct Slot<T, P: Policy = Unique> {
    /// Slot reference count for `Shared` pools. Zero-sized for `Unique` pools.
    rc: P::Counter,
    /// Pointer to the parent segment header.
    header: NonNull<Segment<T, P>>,
    /// User data.
    payload: SlotPayload<T, P>,
}

/// Union storing active user data when in allocated, or a pointer to the next free slot when the
/// slot is unallocated and linked to a segment.
union SlotPayload<T, P: Policy> {
    data: ManuallyDrop<T>,
    next: Option<NonNull<Slot<T, P>>>,
}

#[inline(always)]
fn snooze() {
    sleep(Duration::from_millis(1));
}

#[cfg(test)]
mod pool_tests {
    use std::sync::Arc;
    use std::thread::{scope, spawn};

    use super::*;

    struct DropCounter {
        drops: Arc<AtomicUsize>,
        value: u32,
    }

    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Relaxed);
        }
    }

    #[test]
    #[rustfmt::skip]
    fn test_pool_segment_lifecycle() {
        let opts = ArrayPoolOpts{
            min_segments: 2,
            ..Default::default()
        };
        let pool = ArrayPool::<u32>::new(opts);

        unsafe {
            let lists_ptr = (*pool.inner.as_ptr()).lists.data_ptr();

            assert_eq!(count_list((*lists_ptr).partial), 2, "Expected 2 segments in partial");
            assert_eq!(count_list((*lists_ptr).full), 0, "Expected empty full list");
            assert_eq!(count_list((*lists_ptr).frozen), 0, "Expected empty frozen list");

            // Allocate all slots from the first two segments + 1 to trigger growth.
            let mut orcs = Vec::new();
            for i in 0..pool.seg_cap * 2 + 1 {
                let slot = pool.alloc(i as u32);
                orcs.push(slot);
            }

            assert_eq!(count_list((*lists_ptr).partial), 1, "Expected 1 partial segment after growth");
            assert_eq!(count_list((*lists_ptr).full), 2, "Expected 2 full segments after growth");
            assert_eq!(count_list((*lists_ptr).frozen), 0, "Expected empty frozen list");

            // Fill remaining slots, now all three should be full.
            for i in (2 * pool.seg_cap + 1)..(3 * pool.seg_cap) {
                orcs.push(pool.alloc(i as u32));
            }

            // The pool is lazy so won't allocate another segment just yet.
            assert_eq!(count_list((*lists_ptr).partial), 0, "Expected empty partial list after filling");
            assert_eq!(count_list((*lists_ptr).full), 3, "Expected 3 segments in full list after filling");

            drop(orcs);

            assert_eq!(count_list((*lists_ptr).partial), 0, "Expected empty partial list after deallocating");
            assert_eq!(count_list((*lists_ptr).full), 0, "Expected empty full list after deallocating");
            // One gets deallocated right away, because the pool requests 2 min warm segments.
            assert_eq!(count_list((*lists_ptr).frozen), 2, "Expected 2 segments in frozen after deallocating");

            // The partial list is empty, but the frozen list still contains some segments.
            // Allocating again should recycle a frozen segment instead of growing.
            let _orc = pool.alloc(999);

            assert_eq!(count_list((*lists_ptr).partial), 1, "Expected a segment to be recycled from frozen");
            assert_eq!(count_list((*lists_ptr).frozen), 1, "Expected a segment to be popped from frozen");
        }
    }

    #[test]
    fn test_shared_pool() {
        let opts = ArrayPoolOpts { min_segments: 1, ..Default::default() };
        let pool = SharedArrayPool::<DropCounter>::new(opts);
        let cap = pool.seg_cap;
        let num_drops = Arc::new(AtomicUsize::new(0));

        let lists_ptr = unsafe { (*pool.inner.as_ptr()).lists.data_ptr() };

        // Allocating all `cap` slots should move the single segment to full.
        let mut primaries = Vec::with_capacity(cap);
        for i in 0..cap {
            primaries
                .push(pool.alloc(DropCounter { drops: Arc::clone(&num_drops), value: i as u32 }));
        }

        assert_eq!(count_list(unsafe { (*lists_ptr).full }), 1);
        assert_eq!(count_list(unsafe { (*lists_ptr).frozen }), 0);

        // Cloning the allocated Orcs across some threads should not cause anything to be dropped.
        scope(|s| {
            let orc1 = primaries[0].clone();
            let orc2 = primaries[0].clone();

            s.spawn(move || {
                assert_eq!(orc1.value, 0);
                drop(orc1);
            });
            s.spawn(move || {
                assert_eq!(orc2.value, 0);
                drop(orc2);
            });
        });
        assert_eq!(num_drops.load(Relaxed), 0);
        assert_eq!(count_list(unsafe { (*lists_ptr).full }), 1);
        assert_eq!(count_list(unsafe { (*lists_ptr).frozen }), 0);

        // Drop the primary handles which should cause the segment to migrate to frozen.
        drop(primaries);
        assert_eq!(num_drops.load(Relaxed), cap);
        assert_eq!(count_list(unsafe { (*lists_ptr).full }), 0);
        assert_eq!(count_list(unsafe { (*lists_ptr).frozen }), 1);

        // Now reuse a slot and make sure it has `rc` set back to 1.
        let reused = pool.alloc(DropCounter { drops: Arc::clone(&num_drops), value: 100 });
        let reused_clone = reused.clone();
        assert_eq!(reused.value, 100);
        assert_eq!(reused_clone.value, 100);
        drop(reused);
        assert_eq!(num_drops.load(Relaxed), cap, "Clone must still hold the slot reference");
        drop(reused_clone);
        assert_eq!(num_drops.load(Relaxed), cap + 1, "Dropping clone must return the slot");
    }

    #[test]
    fn test_link_init_and_empty() {
        unsafe {
            let mut link = Link::uninit();
            let list = NonNull::new_unchecked(&mut link as *mut Link);

            Link::init(list);
            // `init` should make it point to itself.
            assert!(Link::is_empty(list));
            assert_eq!(*link.next.get(), list);
            assert_eq!(*link.prev.get(), list);
        }
    }

    #[test]
    fn test_push_and_pop() {
        unsafe {
            let mut link = Link::uninit();
            let list = NonNull::new_unchecked(&mut link as *mut Link);
            Link::init(list);

            let mut l1 = Box::new(Link::uninit());
            let mut l2 = Box::new(Link::uninit());
            let n1 = NonNull::new_unchecked(&mut *l1 as *mut Link);
            let n2 = NonNull::new_unchecked(&mut *l2 as *mut Link);

            Link::push_head(list, n1);
            assert!(!Link::is_empty(list));
            Link::push_head(list, n2);
            // l2 should be the head.
            let popped1 = Link::pop_head(list);
            assert_eq!(popped1, Some(n2));
            // l1 should be next.
            let popped2 = Link::pop_head(list);
            assert_eq!(popped2, Some(n1));
            // Now it should be empty again.
            assert!(Link::is_empty(list));
            assert_eq!(Link::pop_head(list), None);
        }
    }

    #[test]
    fn test_list_management() {
        unsafe {
            let mut base1 = Link::uninit();
            let mut base2 = Link::uninit();
            let list1 = NonNull::new_unchecked(&mut base1 as *mut Link);
            let list2 = NonNull::new_unchecked(&mut base2 as *mut Link);
            Link::init(list1);
            Link::init(list2);

            let mut l1 = Box::new(Link::uninit());
            let mut l2 = Box::new(Link::uninit());
            let mut l3 = Box::new(Link::uninit());
            let n1 = NonNull::new_unchecked(&mut *l1 as *mut Link);
            let n2 = NonNull::new_unchecked(&mut *l2 as *mut Link);
            let n3 = NonNull::new_unchecked(&mut *l3 as *mut Link);

            // n3 should be the head, n2 the middle, n1 the tail.
            Link::push_head(list1, n1);
            Link::push_head(list1, n2);
            Link::push_head(list1, n3);

            // Head should not equal the tail because the list has more than one item.
            assert_eq!(*list1.as_ref().next.get(), n3);
            assert_eq!(*list1.as_ref().prev.get(), n1);

            Link::move_head(list2, n3);

            // An item was moved out of list1, but list1 should still have two items left in it.
            // Make sure everything still links together correctly.
            assert_eq!(*list1.as_ref().next.get(), n2);
            assert_eq!(*list1.as_ref().prev.get(), n1);

            assert_eq!(*n2.as_ref().prev.get(), list1);
            assert_eq!(*n1.as_ref().next.get(), list1);

            assert_eq!(*n2.as_ref().next.get(), n1);
            assert_eq!(*n1.as_ref().prev.get(), n2);

            assert_eq!(*list2.as_ref().next.get(), n3);
            assert_eq!(*list2.as_ref().prev.get(), n3);

            Link::move_tail(list2, n1);

            // Now list1 should have a single item.
            assert_eq!(*list1.as_ref().next.get(), n2);
            assert_eq!(*list1.as_ref().prev.get(), n2);
            assert_eq!(*n2.as_ref().next.get(), list1);
            assert_eq!(*n2.as_ref().prev.get(), list1);

            assert_eq!(*list2.as_ref().next.get(), n3);
            assert_eq!(*list2.as_ref().prev.get(), n1);
            assert_eq!(*n3.as_ref().next.get(), n1);
            assert_eq!(*n1.as_ref().prev.get(), n3);
        }
    }

    #[test]
    fn test_unlink() {
        unsafe {
            let mut link = Link::uninit();
            let list = NonNull::new_unchecked(&mut link as *mut Link);
            Link::init(list);

            let mut l1 = Box::new(Link::uninit());
            let n1 = NonNull::new_unchecked(&mut *l1 as *mut Link);

            Link::push_head(list, n1);
            assert!(!Link::is_empty(list));

            Link::unlink(n1);
            assert!(Link::is_empty(list));
        }
    }
}
