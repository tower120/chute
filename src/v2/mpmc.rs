#[cfg(test)]
mod tests;

use crate::v2::{
    arc::Arc,
    arc_from_weak_ptr,
    block::{BlockCtrl, BlockData, BLOCK_SIZE},
    circular_usize::CircularUsize,
    insert_block,
    spmc::{MAX_BLOCKS_BOUND},
    LendingReader, QueueMeta,
};
use std::{
    mem::{ManuallyDrop, MaybeUninit},
    ptr::NonNull,
    sync::atomic::Ordering,
};

pub type Reader<T> = LendingReader<T, true>;

pub fn queue<T>(bound: usize) -> (Writer<T>, Reader<T>) {
    let distance_in_blocks = bound
        .div_ceil(BLOCK_SIZE)
        .clamp(2, MAX_BLOCKS_BOUND);

    let meta = Arc::new(QueueMeta::new());
    let block = BlockCtrl::new(CircularUsize::default(), meta.clone());
    *meta.first_block.lock() = Arc::as_non_null(&block).as_ptr();
    *meta.last_block.write() = Arc::as_non_null(&block).as_ptr();

    (
        Writer {
            meta: meta.clone(),
            block_ctrl: block.clone(),
            truncate_distance: distance_in_blocks,
        },
        Reader::new(block, meta)
    )
}

pub struct Writer<T>{
    meta: Arc<QueueMeta<T>>,

    /// Keep alive last block
    block_ctrl: Arc<BlockCtrl<T>>,

    // TODO: move to QueueMeta?
    /// In blocks.
    truncate_distance: usize,
}

unsafe impl<T: Send> Send for Writer<T>{}
unsafe impl<T: Send> Sync for Writer<T>{}

impl<T> Clone for Writer<T> {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            meta: self.meta.clone(),
            block_ctrl: self.block_ctrl.clone(),
            truncate_distance: self.truncate_distance,
        }
    }
}

impl<T> Writer<T>{
    #[inline]
    pub fn session(mut self) -> WriterSession<T> {
        if let Err(block_ctrl) = self.block_ctrl.try_start_session(&self.meta){
            self.block_ctrl = block_ctrl;
        }

        let last_block_data = unsafe{NonNull::new_unchecked(
            self.block_ctrl.data.load(Ordering::Relaxed)
        )};

        WriterSession{
            writer: self,
            block_data: last_block_data,
        }
    }
}

pub struct WriterSession<T>{
    writer: Writer<T>,

    /// just for faster access.
    block_data: NonNull<BlockData<T>>,
}

impl<T> WriterSession<T>{
    #[inline]
    fn try_push(&mut self, value: T) -> Result<(), T> {
        let block_data = unsafe{ self.block_data.as_ref() };

        let occupied_len = block_data.len.fetch_add(1, Ordering::AcqRel);
        if occupied_len >= BLOCK_SIZE {
            std::hint::cold_path();
            return Err(value);
        }

        // Actually save value.
        let index = occupied_len;
        unsafe{
            block_data.mem().cast_mut()
            .add(index)
            .write(MaybeUninit::new(value));
        }

        // Update bitblock, indicating that value is ready to read.
        {
            let bit_block_index = index / 64;
            let bit_index = index % 64;

            let bitmask = 1 << bit_index;
            let atomic_block = unsafe{ block_data.bit_blocks.get_unchecked(bit_block_index) };
            atomic_block.fetch_or(bitmask, Ordering::Release);
        }

        Ok(())
    }

    /// Go to next block
    #[inline]
    fn next_block(&mut self) {
        let lock = self.writer.meta.mpmc_insert_block_lock.lock();

        let new_block = {
            // We're the only one who change `last_block`, and we're under lock, where it changed.
            let last_block_ptr = unsafe{ *self.writer.meta.last_block.as_mut_ptr() };
            let last_block = unsafe{ &*last_block_ptr };
            let last_block_data = unsafe{ &*last_block.data.load(Ordering::Relaxed) };
            if last_block_data.len.load(Ordering::Acquire) < BLOCK_SIZE {
                // Last block is good as-is for us
                unsafe{ arc_from_weak_ptr(last_block_ptr) }
            } else {
                // Construct new one
                insert_block(&self.writer.meta, self.writer.truncate_distance)
            }
        };

        // Start session in new_block
        let started = new_block.start_session();
        if !started{
            // This CAN NOT fail
            unsafe{ std::hint::unreachable_unchecked(); }
        }

        drop(lock);

        // end session in self.writer.block_ctrl
        self.writer.block_ctrl.end_session();

        // Update OUR data
        self.block_data = unsafe{NonNull::new_unchecked(
            new_block.data.load(Ordering::Relaxed)
        )};
        self.writer.block_ctrl = new_block;
    }

    #[cold]
    #[inline(never)]
    fn insert_block_and_push(&mut self, mut value: T){
        loop{
            self.next_block();
            let inserted = self.try_push(value);
            if let Err(v) = inserted {
                value = v;
            } else {
                break;
            }
        }
    }

    #[inline]
    pub fn push(&mut self, value: T){
        let inserted = self.try_push(value);
        if let Err(value) = inserted {
            self.insert_block_and_push(value);
        }
    }

    #[inline]
    pub fn end(self) -> Writer<T>{
        let this = ManuallyDrop::new(self);
        this.writer.block_ctrl.end_session();
        unsafe{
            std::ptr::read(&this.writer)
        }
    }
}

impl<T> Drop for WriterSession<T>{
    #[inline]
    fn drop(&mut self) {
        self.writer.block_ctrl.end_session();
    }
}