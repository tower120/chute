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

mod reader;
pub use reader::*;

mod lending_iterator;
pub use lending_iterator::*;

pub mod spmc;
pub mod mpmc;

use std::{ops::DerefMut, ptr::{NonNull, null_mut}, sync::atomic::{AtomicUsize, Ordering}};
use crate::v2::{arc::{Arc, DroppableArc}, block::BlockCtrl, circular_usize::CircularUsize};

#[derive(Default)]
pub(crate) struct QueueMeta<T>{
    // These actually triumph::Arc 's WITHOUT +1 counter
    // Ala weak references - that GUARANTEED to be alive.
    pub last_block : spin::RwLock<*mut BlockCtrl<T>>,

    /// We need it only for truncate, and queue size.
    pub first_block: spin::Mutex<*mut BlockCtrl<T>>,

    /// For diagnostic purposes. All accesses are Relaxed.
    pub allocated_blocks: AtomicUsize,

    /// Spin with yield for mpmc block insert.
    /// Yield - since operation is potentially somewhat heavy.
    pub mpmc_insert_block_lock: spin::mutex::Mutex<(), spin::relax::Yield>,
}
impl<T> DroppableArc for QueueMeta<T>{}

impl<T> QueueMeta<T>{
    #[inline]
    pub fn new() -> Self{
        QueueMeta {
            last_block: spin::RwLock::new(null_mut()),
            first_block: spin::Mutex::new(null_mut()),
            allocated_blocks: AtomicUsize::new(0),
            mpmc_insert_block_lock: spin::mutex::Mutex::new(()),
        }
    }

    #[inline]
    fn try_truncate_first(&self, last_block_index: CircularUsize, truncate_distance: usize) -> bool {
        let mut first_block_ptr = self.first_block.lock();
        let first_block_index = unsafe{(**first_block_ptr).block_index};

        // We can rely on that distance, since we keep first and last block
        // pointers updated (circular distance valid).
        if first_block_index.forward_distance_to(last_block_index) < truncate_distance{
            return false;
        }

        std::hint::cold_path();

        let first_block = unsafe{ arc_from_weak_ptr(*first_block_ptr) };

        let next_block = first_block.next.load(Ordering::Acquire);
        // There MUST be next block, otherwise - this is head, and we already checked for that.
        debug_assert!(!next_block.is_null());
        let next_block = unsafe{ NonNull::new_unchecked(next_block) };

        update_first_block(first_block_ptr.deref_mut(), next_block);

        // Drop lock first
        drop(first_block_ptr);

        // This can be heavy - since we potentially free data block.
        first_block.retire();

        true
    }
}

/// SAFETY: We should be the only one who change last_block in meta.
fn insert_block<T>(meta: &Arc<QueueMeta<T>>, truncate_distance: usize) -> Arc<BlockCtrl<T>> {
    // Take last_block from meta.
    let last_block = unsafe{ &**meta.last_block.as_mut_ptr() };

    let new_block_index = last_block.block_index.inc();

    // 1. Make new block
    let new_block = BlockCtrl::new(new_block_index, meta.clone());

    // 2. Connect new block with old
    last_block.next.store(
        // Store clone of new_block Arc
        Arc::into_raw(new_block.clone()).as_ptr(),
        Ordering::Release
    );

    // 3. Update meta
    *meta.last_block.write() = Arc::as_non_null(&new_block).as_ptr();

    // 4. Try truncate queue, if necessary
    meta.try_truncate_first(new_block_index, truncate_distance);

    new_block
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