use crate::v2::{
    arc::Arc,
    arc_from_weak_ptr,
    block::{BlockCtrl, BlockData, BLOCK_SIZE},
    circular_usize::CircularUsize,
    spmc::{LendingReaderSession, LendingReaderSessionGuard},
    update_first_block, QueueMeta,
};
use std::{
    mem::MaybeUninit,
    ops::DerefMut,
    ptr::{null_mut, NonNull},
    sync::atomic::{AtomicUsize, Ordering},
};

pub const MAX_BLOCKS_BOUND: usize = usize::MAX / 4;

pub struct Queue<T>{
    meta: Arc<QueueMeta<T>>,

    /// Keep alive last block
    last_block: Arc<BlockCtrl<T>>,

    /// just for faster access.
    last_block_data: NonNull<BlockData<T>>,

    /// In blocks.
    truncate_distance: usize,
}

unsafe impl<T: Send> Send for Queue<T>{}
unsafe impl<T: Send> Sync for Queue<T>{}

impl<T> Default for Queue<T>{
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Queue<T> {
    pub fn new() -> Self {
        let meta = Arc::new(QueueMeta {
            last_block: spin::RwLock::new(null_mut()),
            first_block: spin::Mutex::new(null_mut()),
            allocated_blocks: AtomicUsize::new(0),
        });
        let block = BlockCtrl::new(CircularUsize::default(), meta.clone());
        *meta.first_block.lock() = Arc::as_non_null(&block).as_ptr();
        *meta.last_block.write() = Arc::as_non_null(&block).as_ptr();

        let last_block_data = unsafe{NonNull::new_unchecked(
            block.data.load(Ordering::Relaxed)
        )};

        Self{
            meta,
            last_block: block,
            last_block_data,
            truncate_distance: MAX_BLOCKS_BOUND,
        }
    }

    /// Set queue "soft" bound in messages. Also truncate to it's bound now, if necessary.
    ///
    /// Bound quantized to block size. And always at least 2 blocks (head+1), and
    /// not more then MAX_BOUND.
    ///
    /// When the queue become longer then that bound - blocks that further then
    /// target distance - will be marked as "truncated". That check and execution
    /// happens on writer side on each new block allocation.
    ///
    /// 1. Readers that try to start session in truncated blocks - will be moved
    ///    to the latest block.
    /// 2. Readers that have active session in truncated blocks - will read it's
    ///    block to the end (unless end session). After reader read it's block
    ///    it will try to start a session in an next one - then see 1.
    /// 3. As soon as truncated block end all it's sessions, its data will be free.
    ///    It will be freed immediately - if there are no active sessions.
    ///
    /// IOW - every time when truncation happens - it will truncated everything
    /// immediately, but postpone blocks with active read sessions.
    ///
    /// Truncate operation is O(N) - where N is the number of truncated blocks (not readers).
    /// It is also non-blocking - all readers can read in process without delays.
    pub fn set_bound(&mut self, distance: usize) {
        let distance_in_blocks = distance
            .div_ceil(BLOCK_SIZE)
            .clamp(2, MAX_BLOCKS_BOUND);
        self.truncate_distance = distance_in_blocks;

        while self.try_truncate_first(self.last_block.block_index){}
    }

    /// Currently alive blocks count.
    ///
    /// This number can be greater then [`Self::queue_len()`], which means
    /// that some blocks are still held by reader sessions.
    pub fn allocated_blocks(&self) -> usize {
        self.meta.allocated_blocks.load(Ordering::Relaxed)
    }

    /// Queue length in blocks.
    pub fn queue_len(&self) -> usize {
        // Alternatively, we could have Atomic block counter....
        // But do we need that?
        loop{
            let last  = self.meta.last_block.read();
            if let Some(first) = self.meta.first_block.try_lock(){
                let first_block_index = unsafe{(**first).block_index};
                let last_block_index  = unsafe{(**last).block_index};
                return first_block_index.forward_distance_to(last_block_index) + 1;
            }
            std::thread::yield_now();
        }
    }

    #[inline]
    fn try_truncate_first(&mut self, last_block_index: CircularUsize) -> bool {
        let mut first_block_ptr = self.meta.first_block.lock();
        let first_block_index = unsafe{(**first_block_ptr).block_index};

        // We can rely on that distance, since we keep first and last block
        // pointers updated (circular distance valid).
        if first_block_index.forward_distance_to(last_block_index) < self.truncate_distance{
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

    #[cold]
    #[inline(never)]
    fn insert_block(&mut self) {
        let new_block_index = self.last_block.block_index.inc();

        // 1. Make new block
        let new_block = BlockCtrl::new(new_block_index, self.meta.clone());

        // 2. Connect new block with old
        self.last_block.next.store(
            // Store clone of new_block Arc
            Arc::into_raw(new_block.clone()).as_ptr(),
            Ordering::Release
        );

        // 3. Update meta
        *self.meta.last_block.write() = Arc::as_non_null(&new_block).as_ptr();

        // 4. Set new block
        self.last_block_data = unsafe{NonNull::new_unchecked(
            new_block.data.load(Ordering::Relaxed)
        )};
        self.last_block = new_block;

        // 5. Try truncate queue, if necessary
        self.try_truncate_first(new_block_index);
    }

    #[inline]
    pub fn push(&mut self, value: T){
        // Take & instead of &mut to make MIRI happy about shared access.
        // Thou, we write with Unique access.

        // let last_block_data = unsafe{ self.last_block_data.as_ref() };
        let mut len = unsafe{ self.last_block_data.as_ref() }.len.load(Ordering::Relaxed);
        if len == BLOCK_SIZE {
            std::hint::cold_path();
            self.insert_block();
            len = 0;
        }

        let last_block_data = unsafe{ self.last_block_data.as_ref() };
        unsafe{
            last_block_data
                .mem().cast_mut()
                .add(len)
                .write(MaybeUninit::new(value));
        }

        last_block_data.len.store(len+1, Ordering::Release);
    }

    pub fn reader(&self) -> LendingReader<T>{
        LendingReader {
            block_ctrl: self.last_block.clone(),
            meta: self.meta.clone(),
            index: 0,
            len:   0,
        }
    }
}

pub struct LendingReader<T>{
    pub(crate) block_ctrl: Arc<BlockCtrl<T>>,
    pub(crate) meta : Arc<QueueMeta<T>>,
    pub(crate) index: usize,
    pub(crate) len  : usize,
}

unsafe impl<T: Sync> Send for LendingReader<T>{}
unsafe impl<T: Sync> Sync for LendingReader<T>{}

/// Tries to start session on `block_ctrl`.
/// If block session start fails, and block appears retired - take
/// last_block from meta under lock and start session on it.
///
/// Returns:
/// * Ok() - if started on provided `block_ctrl`.
/// * Err(last_block_arc) - last_block_arc WITH started session on it,
/// if provided `block_ctrl` was retired.
#[inline]
pub(crate) fn try_start_session<T>(block_ctrl: &Arc<BlockCtrl<T>>, meta: &QueueMeta<T>)
    -> Result<(), Arc<BlockCtrl<T>>>
{
    let retired_block = !block_ctrl.start_session();
    if retired_block{
        std::hint::cold_path();

        // Take last block Arc AND start session on it WHILE under lock.

        // 1. Take RW lock
        let last_block_ptr = meta.last_block.read();

        // 2. Load last block
        let last_block_arc = unsafe{ arc_from_weak_ptr(*last_block_ptr) };

        // 3. Start session
        let started = last_block_arc.start_session();
        if !started{
            // Head's session must be ALWAYS start-able.
            unsafe{ std::hint::unreachable_unchecked() }
        }

        // 4. Drop lock
        drop(last_block_ptr);

        Err(last_block_arc)
    } else {
        Ok(())
    }
}

impl<T> LendingReader<T>{
    #[inline]
    pub fn into_session(self) -> LendingReaderSession<T>{
        LendingReaderSession::new(self)
    }

    #[inline]
    pub fn session(&mut self) -> LendingReaderSessionGuard<'_, T>{
        LendingReaderSession::new(self)
    }
}