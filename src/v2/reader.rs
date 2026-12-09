use crate::v2::{
    arc::Arc,
    block::{BlockCtrl, BlockData, BLOCK_SIZE},
    LaggedErr, LendingIterator, QueueMeta,
};
use std::{borrow::BorrowMut, mem::ManuallyDrop, ptr::NonNull, sync::atomic::Ordering};

pub struct LendingReader<T, const MPMC: bool>{
    pub(crate) block_ctrl: Arc<BlockCtrl<T>>,
    pub(crate) meta : Arc<QueueMeta<T>>,
    pub(crate) index: usize,
    pub(crate) len  : usize,
    pub(crate) bitblock_index: usize,   // Used only in MPMC
}

unsafe impl<T: Sync, const MPMC: bool> Send for LendingReader<T, MPMC>{}
unsafe impl<T: Sync, const MPMC: bool> Sync for LendingReader<T, MPMC>{}

impl<T, const MPMC: bool> Clone for LendingReader<T, MPMC> {
    #[inline]
    fn clone(&self) -> Self {
        Self {
            block_ctrl: self.block_ctrl.clone(),
            meta: self.meta.clone(),
            index: self.index,
            len: self.len,
            bitblock_index: self.bitblock_index,
        }
    }
}

impl<T, const MPMC: bool> LendingReader<T, MPMC>{
    /// Start at the very block end
    #[inline]
    pub(crate) fn new(
        block_ctrl: Arc<BlockCtrl<T>>,
        meta : Arc<QueueMeta<T>>,
    ) -> Self {
        let block_data = unsafe{ &*block_ctrl.data.load(Ordering::Relaxed) };
        let block_len  = block_data.len.load(Ordering::Acquire);
        Self{
            block_ctrl,
            meta,
            index: block_len,
            len: block_len,
            bitblock_index: block_len/64,
        }
    }

    #[inline]
    pub fn into_session(self) -> LendingReaderSessionOwned<T, MPMC> {
        LendingReaderSession::new(self)
    }

    #[inline]
    pub fn session(&mut self) -> LendingReaderSessionGuard<'_, T, MPMC> {
        LendingReaderSession::new(self)
    }
}


pub struct LendingReaderSession<
    T, Reader: BorrowMut<LendingReader<T, MPMC>> /* = LendingReader<T> */,
    const MPMC: bool
>{
    reader: Reader,
    block_data: NonNull<BlockData<T>>,
    initial_skipped: usize,
}

impl<T, Reader: BorrowMut<LendingReader<T, MPMC>>, const MPMC: bool> LendingReaderSession<T, Reader, MPMC>{
    /// Start session
    pub(crate) fn new(mut reader_borrowable: Reader) -> Self{
        let reader = reader_borrowable.borrow_mut();

        let mut skipped = 0;
        if let Err(last_block) = reader.block_ctrl.try_start_session(&reader.meta){
            std::hint::cold_path();
            skipped = {
                // let full_blocks_skipped = last_block.block_index - (reader.block_ctrl.block_index+1);
                let full_blocks_skipped = reader.block_ctrl.block_index.inc()
                    .forward_distance_to(last_block.block_index);

                // We can skip only full-len blocks, otherwise there would be no blocks ahead.
                (full_blocks_skipped * BLOCK_SIZE) + (BLOCK_SIZE - reader.index)
            };

            reader.index = BLOCK_SIZE;
            reader.len = BLOCK_SIZE;
            reader.block_ctrl = last_block;

            /* {
                let mut dummy_block = BlockCtrl::new(
                    self.block_ctrl.block_index,    // No matter what exactly
                    self.meta.clone()
                );
                let mut dummy_block = triomphe::Arc::new(dummy_block);

                let mut dummy_block_next = BlockCtrl::new_dummy(
                    self.block_ctrl.block_index+1,
                    self.meta.clone()
                );
                let mut dummy_block_next = triomphe::Arc::new(dummy_block_next);
                dummy_block_next.start_session();
                dummy_block_next.retire();

                dummy_block.next.store(
                    triomphe::Arc::into_raw(dummy_block_next).cast_mut(),
                    // dummy_block_next.as_ptr().cast_mut(),
                    // arc_into_weak_ptr(dummy_block_next.clone()),
                    Ordering::Relaxed
                );

                // dummy_block.start_session();
                dummy_block.start_session();

                // inc_counter(&dummy_block);
                // inc_counter(&dummy_block_next);

                self.block_ctrl = dummy_block;
            } */
        }

        let block_data = unsafe{
            NonNull::new_unchecked(reader.block_ctrl.data.load(Ordering::Relaxed))
        };

        Self{
            reader: reader_borrowable,
            block_data,
            initial_skipped: skipped,
        }
    }

    /// End session
    #[inline]
    pub fn end(self) -> Reader {
        let mut this = ManuallyDrop::new(self);
        this.reader.borrow_mut().block_ctrl.end_session();
        unsafe{
            std::ptr::read(&this.reader)
        }
    }

    #[inline(always)]
    fn reread_new_block_len(&mut self){
        let reader = self.reader.borrow_mut();
        let block_data = unsafe{ self.block_data.as_ref() };

        if MPMC{
            let bit_block = unsafe {
                block_data.bit_blocks.get_unchecked(0)
            }.load(Ordering::Acquire);

            reader.len   = bit_block.trailing_ones() as usize;
            reader.bitblock_index = (bit_block == u64::MAX) as usize;
        } else {
            reader.len = block_data.len.load(Ordering::Acquire);
        }
    }

    #[inline(always)]
    fn reread_len(&mut self) -> bool {
        let reader = self.reader.borrow_mut();
        let block_data = unsafe{ self.block_data.as_ref() };

        if MPMC{
            let bit_block = unsafe {
                block_data.bit_blocks.get_unchecked(reader.bitblock_index)
            }.load(Ordering::Acquire);

            let new_len = reader.bitblock_index*64 + bit_block.trailing_ones() as usize;

            if reader.len == new_len {
                // nothing changed.
                return false;
            }

            // Switch to next bitblock.
            // Do not check for >=BLOCK_SIZE. That will happen later.
            if bit_block == u64::MAX {
                reader.bitblock_index = reader.bitblock_index + 1;
            }

            reader.len = new_len;
        } else {
            let block_len = block_data.len.load(Ordering::Acquire);
            if reader.len == block_len {
                // nothing changed.
                return false;
            }
            reader.len = block_len;
        }

        true
    }
}

impl<T, Reader: BorrowMut<LendingReader<T, MPMC>>, const MPMC: bool> LendingIterator for LendingReaderSession<T, Reader, MPMC>{
    type Item = T;

    #[inline(always)]
    fn next(&mut self) -> Option<Result<&Self::Item, LaggedErr>> {
        let reader = self.reader.borrow_mut();
        if reader.index == reader.len {
            if reader.len == BLOCK_SIZE {
                std::hint::cold_path();

                // TODO: We could pass some dummy block, instead of this.
                //       But looks like it is good as-is for now.
                {
                    // Show LaggedErr, if we detected them during construction.
                    if self.initial_skipped != 0 {
                        std::hint::cold_path();
                        let skipped = self.initial_skipped;
                        self.initial_skipped = 0;

                        reader.index = 0;
                        reader.len =
                            unsafe{ self.block_data.as_ref() }
                            .len.load(Ordering::Acquire);

                        return Some(Err(LaggedErr(skipped)));
                    }
                }

                // fetch next block, release current
                if let Some(mut next_block) = reader.block_ctrl.next_block(Ordering::Acquire){
                    // Try start session in a next_block
                    let mut skipped_blocks = 0;
                    if let Err(last_block) = next_block.try_start_session(&reader.meta){
                        std::hint::cold_path();
                        next_block = last_block;

                        //next_block.block_index - (reader.block_ctrl.block_index+1);
                        skipped_blocks = reader.block_ctrl.block_index.inc()
                            .forward_distance_to(next_block.block_index);
                    }

                    // We can now release read session in current block.
                    reader.block_ctrl.end_session();

                    reader.block_ctrl = next_block;
                    self.block_data = unsafe{
                        NonNull::new_unchecked(reader.block_ctrl.data.load(
                            Ordering::Relaxed
                        ))
                    };

                    reader.index = 0;
                    self.reread_new_block_len();

                    if skipped_blocks != 0{
                        std::hint::cold_path();
                        return Some(Err(LaggedErr(skipped_blocks as usize * BLOCK_SIZE)));
                    }

                    // TODO: We CAN disallow empty blocks.
                    //       Queue::insert_block should construct block WITH 1 value.
                    if self.reader.borrow().len == 0 {
                        std::hint::cold_path();
                        return None;
                    }
                } else {
                    return None;
                }
            } else {
                // Reread len.
                // This is synchronization point. `mem` data should be in
                // current thread visibility, after `len` atomic load.
                // In analogue with spin-lock.
                if !self.reread_len(){
                    return None;
                }
            }
        }

        {
            let reader = self.reader.borrow_mut();
            let value = unsafe{
                &*self.block_data.as_ref()
                .mem().add(reader.index)
                .cast::<T>()
            };
            reader.index += 1;
            Some(Ok(value))
        }
    }
}

impl<T, Reader: BorrowMut<LendingReader<T, MPMC>>, const MPMC: bool> Drop for LendingReaderSession<T, Reader, MPMC>{
    #[inline]
    fn drop(&mut self) {
        self.reader.borrow_mut().block_ctrl.end_session();
    }
}

unsafe impl<T: Sync, R: BorrowMut<LendingReader<T, MPMC>>, const MPMC: bool> Send for LendingReaderSession<T, R, MPMC>{}
unsafe impl<T: Sync, R: BorrowMut<LendingReader<T, MPMC>>, const MPMC: bool> Sync for LendingReaderSession<T, R, MPMC>{}

pub type LendingReaderSessionGuard<'a, T, const MPMC: bool> = LendingReaderSession<T, &'a mut LendingReader<T, MPMC>, MPMC>;
pub type LendingReaderSessionOwned<T, const MPMC: bool> = LendingReaderSession<T, LendingReader<T, MPMC>, MPMC>;