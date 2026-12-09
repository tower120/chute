use crate::v2::{
    arc::Arc,
    block::{BlockCtrl, BlockData, BLOCK_SIZE},
    circular_usize::CircularUsize,
    insert_block, LendingReader, QueueMeta,
};
use std::{mem::MaybeUninit, ptr::NonNull, sync::atomic::Ordering};

pub const MAX_BLOCKS_BOUND: usize = usize::MAX / 4;

pub type Reader<T> = LendingReader<T, false>;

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
        let meta = Arc::new(QueueMeta::new());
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

        while self.meta.try_truncate_first(
            self.last_block.block_index,
            self.truncate_distance
        ){}
    }

    /// Currently alive blocks count.
    ///
    /// This number can be greater then [`Self::queue_len()`], which means
    /// that some blocks are still held by reader sessions.
    pub fn allocated_blocks(&self) -> usize {
        self.meta.allocated_blocks.load(Ordering::Relaxed)
    }

    /// Queue length in blocks.
    pub fn queue_blocks_len(&self) -> usize {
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

    #[cold]
    #[inline(never)]
    fn insert_block(&mut self) {
        // 1. insert new block to chain
        let new_block = insert_block(&self.meta, self.truncate_distance);

        // 2. Set new block in self.
        self.last_block_data = unsafe{NonNull::new_unchecked(
            new_block.data.load(Ordering::Relaxed)
        )};
        self.last_block = new_block;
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

    #[inline]
    pub fn reader(&self) -> Reader<T> {
        LendingReader::new(self.last_block.clone(), self.meta.clone())
    }
}