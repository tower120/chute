//! # Lagged readers and queue truncate
//!
//! Lagged (or even worse - dead) readers can cause Out-Of-Memory condition.
//! To prevent this, you may set max queue length with [`set_bound()`].
//! This will start marking all out-of-bounds blocks as "retired".
//! Readers in "retired" blocks will be routed to the latest block.
//! For readers in active session - this will be postponed until the end of session.
//! Blocks without active sessions are freed.
//!
//! # Read session
//!
//! In order to actually read messages from reader - you need to start session.
//! Started session prevents data (messages) from currently read block from
//! being destructed. During read - session started/ended at the end of each block.
//! Starting/ending session costs CAS (one for start, one for end).
//! Recommended following pattern:
//!
//! ```
//! let mut queue  = Queue::new();
//! let mut reader = queue.reader();
//!
//! // Somewhere later in a code, in another thread:
//! {
//!     let mut session = reader.session();
//!     while let Some(msg) = session.next(){
//!         // do something with msg
//!     }
//! }
//! ```
//!
//! If you sure that you read periodically at least something, you can store
//! session, instead of reader directly:
//! ```
//! let mut reader_session = queue.reader().into_session();
//! ```
//! This way reader's block, during truncate, will stay alive a little longer,
//! until reader finish it.
//!
//! If you open session - and will never read again - reader's block will stay alive
//! forever. But only that block.

mod arc;
mod block;
mod circular_usize;
// mod unique_ptr;

mod lending_iterator;
pub use lending_iterator::*;

pub mod spmc;

use std::{ptr::NonNull, sync::atomic::AtomicUsize};
use crate::v2::{arc::{Arc, DroppableArc}, block::BlockCtrl};

#[derive(Default)]
pub(crate) struct QueueMeta<T>{
    // These actually triumph::Arc 's WITHOUT +1 counter
    // Ala weak references - that GUARANTEED to be alive.
    pub last_block : spin::RwLock<*mut BlockCtrl<T>>,

    /// We need it only for truncate, and queue size.
    pub first_block: spin::Mutex<*mut BlockCtrl<T>>,

    /// For diagnostic purposes. All accesses are Relaxed.
    pub allocated_blocks: AtomicUsize,
}
impl<T> DroppableArc for QueueMeta<T>{}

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

/// Update first_block with `candidate`, if it's block_index higher.
///
/// We check for order, since readers
/// may acquire lock out-of-order, if they queue-up for a lock.
/// Non-retired blocks have valid "circular range".
#[inline]
pub(crate) fn update_first_block<T>(
    first_block: &mut *mut BlockCtrl<T>,
    candidate: NonNull<BlockCtrl<T>>
){
    let first_block_index = unsafe{(**first_block).block_index};
    let next_block_index  = unsafe{candidate.as_ref().block_index};
    if first_block_index.precedes(next_block_index){
        // This is LIKELY
        *first_block = candidate.as_ptr();
    }
}

/// "Weak ptr" - means Arc stored in ptr - does not have it's strong counter +1.
#[inline]
pub(crate) unsafe fn arc_from_weak_ptr<T: DroppableArc>(ptr: *mut T) -> Arc<T> {
    let ptr = NonNull::new_unchecked(ptr);
    unsafe{
        Arc::inc_counter(ptr);
        Arc::from_raw(ptr)
    }
}

/// Consumes Arc, decreasing it's strong counter - and returns pointer.
#[inline]
pub(crate) fn arc_into_weak_ptr<T: DroppableArc>(arc: Arc<T>) -> *mut T{
    debug_assert!(!Arc::is_unique(&arc));
    Arc::as_non_null(&arc).as_ptr()
}