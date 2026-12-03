use std::sync::atomic::AtomicUsize;

use crate::v2::block::BlockCtrl;

mod block;
mod unique_ptr;

mod lending_iterator;
pub use lending_iterator::*;

pub mod spmc;

#[derive(Default)]
pub(crate) struct QueueMeta<T>{
    // These actually triumph::Arc 's WITHOUT +1 counter
    // Ala weak references - that GUARANTEED to be alive.
    pub last_block : spin::RwLock<*mut BlockCtrl<T>>,
    pub first_block: spin::Mutex<*mut BlockCtrl<T>>,

    /// For diagnostic purposes. All accesses are Relaxed.
    pub allocated_blocks: AtomicUsize,
}

impl<T> QueueMeta<T>{
    /* #[inline]
    pub fn load_last_block(&self) -> triomphe::Arc<BlockCtrl<T>> {
        let ptr = self.last_block.read();
        let arc = unsafe{ triomphe::Arc::from_raw(*ptr) };
        inc_counter(&arc);
        arc
    } */

    /* /// Update first_block with `candidate`, if it's block_index higher.
    #[inline]
    pub fn update_first_block(&self, candidate: *const BlockCtrl<T>) {
        let mut first_block = self.first_block.lock();
        if unsafe{(**first_block).block_index} < unsafe{(*candidate).block_index}{
            *first_block = candidate.cast_mut();
        }
    } */
}

#[inline]
pub(crate) fn inc_counter<T>(arc: &triomphe::Arc<T>) {
    core::mem::forget(triomphe::Arc::clone(arc));
}

/// "Weak ptr" - means Arc stored in ptr - does not have it's strong counter +1.
#[inline]
pub(crate) unsafe fn arc_from_weak_ptr<T>(ptr: *mut T) -> triomphe::Arc<T> {
    let arc = unsafe{ triomphe::Arc::from_raw(ptr) };
    inc_counter(&arc);
    arc
}

/// Consumes Arc, decreasing it's strong counter - and returns pointer.
#[inline]
pub(crate) fn arc_into_weak_ptr<T>(arc: triomphe::Arc<T>) -> *mut T{
    debug_assert!(!arc.is_unique());
    arc.as_ptr().cast_mut()
}