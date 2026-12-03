use crate::{
    block::CacheLineAlign,
    v2::{arc_from_weak_ptr, unique_ptr::UniquePtr, QueueMeta},
};
use std::{
    cell::UnsafeCell, cmp, mem::{self, ManuallyDrop, MaybeUninit}, ptr::{self, NonNull, null, null_mut}, sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering},
};

pub(crate) const BLOCK_SIZE: usize = if cfg!(miri) { 128 } else { 4096 };

/// "Magic value" for sessions_in_flight.
const RETIRE_BIAS: usize = 1 << (usize::BITS - 2);

pub struct BlockData<T>{
    /// # spmc
    ///
    /// `len` is synchronization point for `mem`.
    /// After we write to `mem`, we store `len` with "Release".
    /// Before we read from `mem`, we load `len` with "Acquire".
    /// In analogy with spin-lock synchronization.
    ///
    /// # mpmc
    ///
    /// It's len for writers. Readers use `bit_blocks` for getting
    /// actual block len.
    ///
    /// Will be >= BLOCK_SIZE after block is fully written.
    // Aligning with cache-line size gives us +10% perf.
    pub len : CacheLineAlign<AtomicUsize>,

    // This is not used in spmc.
    bit_blocks: [AtomicU64; BLOCK_SIZE/64],

    /* pub */ mem : UnsafeCell<[MaybeUninit<T>; BLOCK_SIZE]>,
}

impl<T> BlockData<T>{
    #[inline]
    pub fn mem(&self) -> *const MaybeUninit<T> {
        self.mem.get().cast()
    }
}

impl<T> Drop for BlockData<T>{
    #[inline]
    fn drop(&mut self) {
        if mem::needs_drop::<T>() {
            let len = cmp::min(self.len.load(Ordering::Acquire), BLOCK_SIZE);
            let mem = self.mem.get_mut();
            for i in 0..len {
                unsafe{
                    ptr::drop_in_place(mem.get_unchecked_mut(i).assume_init_mut());
                }
            }
        }
    }
}

pub struct BlockCtrl<T>{
    /// IMMUTABLE
    pub block_index: usize,

    // Always relaxed access - we need atomic just for atomic swap.
    // Atomic Option<UniquePtr>
    pub data: AtomicPtr<BlockData<T>>,

    // Need to keep track of `first_block`.
    // Costs almost nothing, and RAII-way simplify things.
    queue_meta: triomphe::Arc<QueueMeta<T>>,

    /// This is Option<triomphe::Arc> actually.
    ///
    /// Inside of session it can only change from null to non-null.
    /// non-null to null becomes only on retire, which can not happens until
    /// there are active sessions.
    pub next: AtomicPtr<BlockCtrl<T>>,

    /// If >= RETIRE_BIAS - we have "retire flag" raised.
    sessions_in_flight: AtomicUsize,
}

impl<T> BlockCtrl<T>{
    #[must_use]
    pub fn new(block_index: usize, queue_meta: triomphe::Arc<QueueMeta<T>>)
        -> /* UniquePtr<BlockCtrl<T>> */ Self
    {
        let mut data = UniquePtr::new_uninit();
        unsafe{
            let ptr: *mut BlockData<T> = data.as_mut_ptr();
            (&raw mut (*ptr).len).write(CacheLineAlign::new(AtomicUsize::new(0)));
            (&raw mut (*ptr).bit_blocks).write(core::array::from_fn(|_|AtomicU64::new(0)));
            // Leave mem "uninitialized".
        }

        queue_meta.allocated_blocks.fetch_add(1, Ordering::Relaxed);

        BlockCtrl{
            block_index,
            data: AtomicPtr::new(
                UniquePtr::into_raw(unsafe{data.assume_init()})
            ),
            queue_meta,
            next: AtomicPtr::new(null_mut()),
            sessions_in_flight: AtomicUsize::new(0),
        }
    }

/*     /// Without data.
    #[must_use]
    pub fn new_dummy(block_index: usize, queue_meta: triomphe::Arc<QueueMeta<T>>)
        -> /* UniquePtr<BlockCtrl<T>> */ Self
    {
        BlockCtrl{
            block_index,
            data: AtomicPtr::new(null_mut()),
            queue_meta,
            next: AtomicPtr::new(null_mut()),
            sessions_in_flight: AtomicUsize::new(0),
        }
    } */

    #[inline]
    pub fn next_block(&self, ordering: Ordering) -> Option<triomphe::Arc<BlockCtrl<T>>>{
        let ptr = self.next.load(ordering);
        if ptr.is_null(){
            return None;
        }
        Some(unsafe{arc_from_weak_ptr(ptr)})
    }

    fn dispose_data(&self){
        // AcqRel - only here - because we use it as sync primitive. retire() can be called from one
        // thread, and destructor happened later in another.
        // Destructor does not magically auto-synchronize in RUST.
        let ptr = self.data.swap(ptr::null_mut(), Ordering::AcqRel);
        if !ptr.is_null() {
            self.queue_meta.allocated_blocks.fetch_sub(1, Ordering::Relaxed);
            unsafe{ drop(UniquePtr::from_raw(ptr)) };
        }
    }

    fn drop_next(&self){
        // drop next (this may chain drop with recursive calls).
        // TODO: We probably should manually unroll drop chain in order to prevent
        //       potential stack-overflow due to recursive calls.
        //       This can only happens in drop, since in "truncate"/retire call -
        //       we keep next alive, to move forward.

        // We must take lock BEFORE resetting next - otherwise truncate can see next as null.
        let mut first_block = self.queue_meta.first_block.lock();

        // Relaxed - because no one will read `next` from this point but drop_next().
        let next = self.next.swap(null_mut(), Ordering::Relaxed);
        if let Some(next) = NonNull::new(next) {
            // Tail can be already ahead (moved by retire)

            // first_block may point to self.
            // This function can be called from drop(&mut self).
            // We can't read anything from address pointed by first_block,
            // if that's self, because we already hold `self` as &mut.
            let first_block_index = if std::ptr::eq(*first_block, self) {
                self.block_index
            } else {
                unsafe{(**first_block).block_index}
            };

            let next_block_index = unsafe{next.as_ref().block_index};

            if first_block_index < next_block_index {
                *first_block = next.as_ptr();
            }

            // Drop lock BEFORE dropping next Arc.
            drop(first_block);

            unsafe{
                // take and drop
                triomphe::Arc::from_raw(next.as_ptr());
            }
        }
    }

    fn do_retire(&self){
        self.dispose_data();
        self.drop_next();
    }

    /// SAFETY (logical contract): only one retire call per block.
    pub fn retire(&self) {
        // This could be Ordering::Release + fence(Acquire), but this
        // happens very rare - so leave more predictable AcqRel here.
        let prev = self.sessions_in_flight.fetch_add(RETIRE_BIAS, Ordering::AcqRel);
        debug_assert!(prev < RETIRE_BIAS, "retire() called more than once!");
        if prev == 0 {
            self.do_retire();
        }
    }

    /// Returns true  - if session in this block started.
    ///         false - if block retired.
    #[inline]
    pub fn start_session(&self) -> bool {
        let prev = self.sessions_in_flight.fetch_add(1, Ordering::Acquire);
        if prev >= RETIRE_BIAS {
            std::hint::cold_path();
            self.end_session();
            false
        } else {
            true
        }
    }

    #[inline]
    pub fn end_session(&self){
        if self.sessions_in_flight.fetch_sub(1, Ordering::Release) == RETIRE_BIAS + 1 {
            // WE have the honor to dispose data.
            std::hint::cold_path();
            // This way we can use fetch_sub(Ordering::Release) instead of
            // fetch_sub(Ordering::AcqRel)
            std::sync::atomic::fence(Ordering::Acquire);
            self.do_retire();
        } else{
            // someone else will dispose - there is still sessions in flight.
        }
    }
}

impl<T> Drop for BlockCtrl<T>{
    fn drop(&mut self) {
        self.do_retire();
    }
}

#[cfg(test)]
mod tests{
    use super::*;

    #[test]
    fn regression_heap_corruption(){
        let meta = triomphe::Arc::new(QueueMeta::default());
        let _ = BlockCtrl::<usize>::new(0 , meta);
    }
}