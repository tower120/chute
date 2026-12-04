use crate::v2::{
    arc_from_weak_ptr, arc_into_weak_ptr,
    block::{BlockCtrl, BlockData, BLOCK_SIZE},
    spmc::{LendingReaderSession, LendingReaderSessionGuard},
    LaggedErr, LendingIterator, QueueMeta,
};
use std::{
    cmp,
    mem::MaybeUninit,
    ptr::{null_mut, NonNull},
    sync::atomic::{AtomicUsize, Ordering},
};

pub struct Queue<T>{
    meta: triomphe::Arc<QueueMeta<T>>,

    /// Keep alive last block
    last_block: triomphe::Arc<BlockCtrl<T>>,

    /// just for faster access.
    last_block_data: NonNull<BlockData<T>>,

    /// In blocks.
    truncate_distance: usize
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
        let meta = triomphe::Arc::new(QueueMeta {
            last_block: spin::RwLock::new(null_mut()),
            first_block: spin::Mutex::new(null_mut()),
            allocated_blocks: AtomicUsize::new(0),
        });
        let block = triomphe::Arc::new(BlockCtrl::new(0, meta.clone()));
        *meta.first_block.lock() = block.as_ptr().cast_mut();
        *meta.last_block.write() = block.as_ptr().cast_mut();

        let last_block_data = unsafe{NonNull::new_unchecked(
            block.data.load(Ordering::Relaxed)
        )};

        Self{
            meta,
            last_block: block,
            last_block_data,
            truncate_distance: usize::MAX
        }
    }

    /// Set queue "soft" bound in messages. Also truncate to it's bound now, if necessary.
    ///
    /// Bound quantized to block size. And always at least 2 blocks (head+1).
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
        let distance_in_blocks = cmp::max(2, distance.div_ceil(BLOCK_SIZE));
        self.truncate_distance = distance_in_blocks;
        self.try_truncate();
    }

    #[inline]
    fn try_truncate(&mut self){
        // We have assumption that most of the time we don't have to truncate.
        // So we don't take Arc initially.
        let first_block_index = {
            let ptr = self.meta.first_block.lock();
                    unsafe{(**ptr).block_index}
        };
        let last_block_index = self.last_block.block_index;
        if (last_block_index - first_block_index) >= self.truncate_distance {
            std::hint::cold_path();
            self.truncate(self.truncate_distance);
        }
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
                let n = unsafe{
                    1 + (**last).block_index - (**first).block_index
                };
                return n;
            }
            std::thread::yield_now();
        }
    }

    /// Truncate all blocks that further then `n` blocks from head including
    /// (latest block).
    ///
    /// 1. Readers that try to start session in truncated blocks - will be moved to latest block.
    /// 2. Readers that have active session in truncated blocks - will read it's
    ///    block to the end (unless end session). After it read it's block it will
    ///    try to start a session in an next one - then see 1.
    /// 3. As soon as truncated block end all it's sessions, its data will be free.
    ///    It will be freed immediately - if there are no active sessions.
    ///
    /// O(N) - where N is number of truncated blocks (not readers).
    ///
    /// Non-blocking - all readers can read in process without delays.
    pub(crate) fn truncate(&mut self, keep_last_n: usize){
        let last_block_index = self.last_block.block_index;
        let truncate_to = 1 + last_block_index - keep_last_n;

        // for mpmc - We need separate truncate lock.

        let mut block = {
            let first_block_lock = self.meta.first_block.lock();
            unsafe{ arc_from_weak_ptr(*first_block_lock) }
        };

        while block.block_index < truncate_to {
            // We take next_block without session - because we're the only one who can
            // call retire() (except block destructors) - and block destructor can not be called -
            // since we're holding Arc to it.
            let next_block = block.next_block(Ordering::Acquire);

            // Relaxed - because we have single writer.
            let next_block = match /* block.next_block(Ordering::Relaxed) */next_block {
                Some(block) => block,
                None => /* NEVER retire last block */ break,
            };

            block.retire();
            block = next_block;
        }

        // Tail may be not moved automatically right now - if there are active sessions in blocks.
        // But we want (and can) to move tail immediately.
        {
            if !block.is_unique(){
                let mut first_block_lock = self.meta.first_block.lock();

                debug_assert!(
                    // No reader can dispose block and move "tail", further then block
                    unsafe{(**first_block_lock).block_index} <= block.block_index
                );

                *first_block_lock = arc_into_weak_ptr(block);
            } else {
                // If block is unique - means no-one pointing to it, but we.
                // Hence - first_block already somewhere ahead, or pointing to it.
                debug_assert!(
                    unsafe{
                        (**self.meta.first_block.lock()).block_index >= block.block_index
                    }
                );
            }
        }
    }

    #[cold]
    #[inline(never)]
    fn insert_block(&mut self) {
        let new_block_index = self.last_block.block_index + 1;

        // 1. Make new block
        let new_block = triomphe::Arc::new(
            BlockCtrl::new(new_block_index, self.meta.clone())
        );

        // 2. Connect new block with old
        self.last_block.next.store(
            // Store clone of new_block Arc
            triomphe::Arc::into_raw(new_block.clone()).cast_mut(),
            Ordering::Release
        );

        // 3. Update meta
        *self.meta.last_block.write() = new_block.as_ptr().cast_mut();

        // 4. Set new block
        self.last_block_data = unsafe{NonNull::new_unchecked(
            new_block.data.load(Ordering::Relaxed)
        )};
        self.last_block = new_block;

        // 5. Try truncate queue, if necessary
        self.try_truncate();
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
    pub(crate) block_ctrl: triomphe::Arc<BlockCtrl<T>>,
    pub(crate) meta: triomphe::Arc<QueueMeta<T>>,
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
pub(crate) fn try_start_session<T>(block_ctrl: &triomphe::Arc<BlockCtrl<T>>, meta: &QueueMeta<T>)
    -> Result<(), triomphe::Arc<BlockCtrl<T>>>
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