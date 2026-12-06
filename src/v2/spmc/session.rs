use crate::v2::{
    block::{BlockData, BLOCK_SIZE},
    spmc::{try_start_session, LendingReader},
    LaggedErr, LendingIterator,
};
use std::{borrow::BorrowMut, mem::ManuallyDrop, ptr::NonNull, sync::atomic::Ordering};

pub struct LendingReaderSession<T, Reader: BorrowMut<LendingReader<T>> = LendingReader<T>>{
    reader: Reader,
    block_data: NonNull<BlockData<T>>,
    initial_skipped: usize,
}

impl<T, Reader: BorrowMut<LendingReader<T>>> LendingReaderSession<T, Reader>{
    /// Start session
    pub(crate) fn new(mut reader_borrowable: Reader) -> Self{
        let reader = reader_borrowable.borrow_mut();
        let mut skipped = 0;
        if let Err(last_block) = try_start_session(&reader.block_ctrl, &reader.meta){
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
}

impl<T, Reader: BorrowMut<LendingReader<T>>> LendingIterator for LendingReaderSession<T, Reader>{
    type Item = T;

    #[inline]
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
                    if let Err(last_block) = try_start_session(&next_block, &reader.meta){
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
                    reader.len =
                        unsafe{ self.block_data.as_ref() }
                        .len.load(Ordering::Acquire);

                    if skipped_blocks != 0{
                        std::hint::cold_path();
                        return Some(Err(LaggedErr(skipped_blocks as usize * BLOCK_SIZE)));
                    }

                    // TODO: We CAN disallow empty blocks.
                    //       Queue::insert_block should construct block WITH 1 value.
                    if reader.len == 0 {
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
                let block_len =
                    unsafe{ self.block_data.as_ref() }
                    .len.load(Ordering::Acquire);
                if reader.len == block_len {
                    // nothing changed.
                    return None;
                }
                reader.len = block_len;
            }
        }

        {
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

impl<T, Reader: BorrowMut<LendingReader<T>>> Drop for LendingReaderSession<T, Reader>{
    #[inline]
    fn drop(&mut self) {
        self.reader.borrow_mut().block_ctrl.end_session();
    }
}

unsafe impl<T: Sync, R: BorrowMut<LendingReader<T>>> Send for LendingReaderSession<T, R>{}
unsafe impl<T: Sync, R: BorrowMut<LendingReader<T>>> Sync for LendingReaderSession<T, R>{}

pub type LendingReaderSessionGuard<'a, T> = LendingReaderSession<T, &'a mut LendingReader<T>>;