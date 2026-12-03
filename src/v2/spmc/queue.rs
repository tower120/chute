use crate::v2::{
    arc_from_weak_ptr, arc_into_weak_ptr,
    block::{BlockCtrl, BlockData, BLOCK_SIZE},
    LaggedErr, LendingIterator, QueueMeta,
};
use std::{
    mem::{MaybeUninit},
    ptr::{null_mut, NonNull},
    sync::{
        atomic::{AtomicUsize, Ordering},
    },
};

pub struct Queue<T>{
    meta: triomphe::Arc<QueueMeta<T>>,

    // Keep alive last block
    last_block: triomphe::Arc<BlockCtrl<T>>,

    // just for faster access.
    last_block_data: NonNull<BlockData<T>>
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
            last_block_data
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
    pub fn truncate(&mut self, keep_last_n: usize){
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
fn try_start_session<T>(block_ctrl: &triomphe::Arc<BlockCtrl<T>>, meta: &QueueMeta<T>)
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
    pub fn session(mut self) -> LendingReaderSession<T>{
        let mut skipped = 0;
        if let Err(last_block) = try_start_session(&self.block_ctrl, &self.meta){
            std::hint::cold_path();
            skipped = {
                let full_blocks_skipped = last_block.block_index - (self.block_ctrl.block_index+1);
                // We can skip only full-len blocks, otherwise there would be no blocks ahead.
                (full_blocks_skipped * BLOCK_SIZE) + (BLOCK_SIZE - self.index)
            };

            self.index = BLOCK_SIZE;
            self.len = BLOCK_SIZE;
            self.block_ctrl = last_block;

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
            NonNull::new_unchecked(self.block_ctrl.data.load(Ordering::Relaxed))
        };

        LendingReaderSession{
            reader: self,
            block_data,
            initial_skipped: skipped,
        }
    }
}

pub struct LendingReaderSession<T>{
    reader: LendingReader<T>,
    block_data: NonNull<BlockData<T>>,
    initial_skipped: usize,
}

unsafe impl<T: Sync> Send for LendingReaderSession<T>{}
unsafe impl<T: Sync> Sync for LendingReaderSession<T>{}

impl<T> LendingReaderSession<T>{
    /// End session
    #[inline]
    pub fn end(self) -> LendingReader<T>{
        self.reader
    }
}

impl<T> LendingIterator for LendingReaderSession<T>{
    type Item = T;

    #[inline]
    fn next(&mut self) -> Option<Result<&Self::Item, LaggedErr>> {
        if self.reader.index == self.reader.len {
            if self.reader.len == BLOCK_SIZE {
                std::hint::cold_path();

                // TODO: We could pass some dummy block, instead of this.
                //
                // Show LaggedErr, if we detected them during construction.
                // But looks like it is good as-is for now.
                {
                    if self.initial_skipped != 0 {
                        std::hint::cold_path();
                        let skipped = self.initial_skipped;
                        self.initial_skipped = 0;

                        self.reader.index = 0;
                        self.reader.len =
                            unsafe{ self.block_data.as_ref() }
                            .len.load(Ordering::Acquire);

                        return Some(Err(LaggedErr(skipped)));
                    }
                }

                // fetch next block, release current
                if let Some(mut next_block) = self.reader.block_ctrl.next_block(Ordering::Acquire){
                    // Try start session in a next_block
                    let mut skipped_blocks = 0;
                    if let Err(last_block) = try_start_session(&next_block, &self.reader.meta){
                        next_block = last_block;
                        skipped_blocks = next_block.block_index - (self.reader.block_ctrl.block_index+1);
                    }

                    // We can now release read session in current block.
                    self.reader.block_ctrl.end_session();

                    self.reader.block_ctrl = next_block;
                    self.block_data = unsafe{
                        NonNull::new_unchecked(self.reader.block_ctrl.data.load(
                            Ordering::Relaxed
                        ))
                    };
                    self.reader.index = 0;
                    self.reader.len =
                        unsafe{ self.block_data.as_ref() }
                        .len.load(Ordering::Acquire);

                    if skipped_blocks != 0{
                        std::hint::cold_path();
                        return Some(Err(LaggedErr(skipped_blocks as usize * BLOCK_SIZE)));
                    }

                    // TODO: We CAN disallow empty blocks.
                    //       Queue::insert_block should construct block WITH 1 value.
                    if self.reader.len == 0 {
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
                if self.reader.len == block_len {
                    // nothing changed.
                    return None;
                }
                self.reader.len = block_len;
            }
        }

        {
            let value = unsafe{
                &*self.block_data.as_ref()
                .mem().add(self.reader.index)
                .cast::<T>()
            };
            self.reader.index += 1;
            Some(Ok(value))
        }
    }
}

#[cfg(test)]
mod tests{
    use std::sync::Arc;
    use rand::{Rng, SeedableRng};
    use crate::tests::StringWrapper;
    use super::*;

    #[test]
    fn test(){
        let mut q = Queue::new();
        let mut rs = q.reader().session();

        assert_eq!(q.allocated_blocks(), 1);
        assert_eq!(q.queue_len(), 1);

        const COUNT: usize = BLOCK_SIZE*4 + BLOCK_SIZE/2;
        for i in 0..COUNT{
            q.push(i);
        }

        assert_eq!(q.allocated_blocks(), 5);
        assert_eq!(q.queue_len(), 5);

        /* while let Some(i) = rs.next(){
            println!("{i}");
        } */

        for i in 0..COUNT{
            let v = rs.next().unwrap().unwrap();
            assert_eq!(v, &i);
        }

        assert_eq!(q.allocated_blocks(), 1);
        assert_eq!(q.queue_len(), 1);

        assert_eq!(rs.next(), None);
    }

    #[test]
    fn test_truncate(){
        let mut q = Queue::new();
        let r = q.reader();

        for i in 0..BLOCK_SIZE*4{
            q.push(i);
        }
        assert_eq!(q.queue_len(), 4);

        q.truncate(2);
        assert_eq!(q.queue_len(), 1);

        let mut rs = r.session();
        assert_eq!(rs.next(), Some(Err(LaggedErr(3*BLOCK_SIZE))));
        for i in BLOCK_SIZE*3..BLOCK_SIZE*4{
            let v = rs.next().unwrap().unwrap();
            assert_eq!(v, &i);
        }
        assert_eq!(rs.next(), None);
    }

    #[test]
    fn test_truncate_in_session(){
        let mut q = Queue::new();
        let r = q.reader();

        let mut rs = r.session();
        for i in 0..BLOCK_SIZE*4{
            q.push(i);
        }

        q.truncate(1);

        for i in BLOCK_SIZE*0..BLOCK_SIZE*1{
            let v = rs.next().unwrap().unwrap();
            assert_eq!(v, &i);
        }
        assert_eq!(rs.next(), Some(Err(LaggedErr(2*BLOCK_SIZE))));
        for i in BLOCK_SIZE*3..BLOCK_SIZE*4{
            let v = rs.next().unwrap().unwrap();
            assert_eq!(v, &i);
        }
        assert_eq!(rs.next(), None);
    }

    #[test]
    fn test_truncate_in_session2(){
        let mut q = Queue::new();
        let mut sessions = Vec::new();

        for _ in 0..4{
            let rs = q.reader().session();
            sessions.push(rs);
            for i in 0..BLOCK_SIZE{
                q.push(i);
            }
        }

        for i in 0..BLOCK_SIZE{
            q.push(i);
        }

        assert_eq!(q.queue_len(), 5);
        assert_eq!(q.allocated_blocks(), 5);

        q.truncate(2);

        assert_eq!(q.queue_len(), 2);
        assert_eq!(q.allocated_blocks(), 5);
    }

    fn test_spmc_mt<Value>(rt: usize, len: usize)
    where
        Value: From<usize> + Into<usize> + Clone + Send + Sync + 'static,
    {
        let queue: Arc<spin::Mutex<Queue<Value>>> = Default::default();

        let mut joins = Vec::new();

        // Readers
        let control_sum = (0..len).sum();
        for _ in 0..rt {
            let mut reader = queue.lock().reader();
            joins.push(std::thread::spawn(move || {
                let mut sum = 0;
                let mut i = 0;
                loop {
                    let mut session = reader.session();
                    while let Some(value) = session.next(){
                        sum += value.unwrap().clone().into();
                        i += 1;
                    }
                    reader = session.end();

                    if i == len {
                        break;
                    }
                }
                assert_eq!(sum, control_sum);
            }));
        }

        joins.push(std::thread::spawn(move || {
            for i in 0..len{
                queue.lock().push(i.into());
            }
        }));

        for join in joins{
            join.join().unwrap();
        }
    }

    #[test]
    fn fuzzy_spmc(){
        const MAX_THREADS: usize = if cfg!(miri) {4 } else {16  };
        const RANGE      : usize = if cfg!(miri) {8 } else {40  } * BLOCK_SIZE;
        const REPEATS    : usize = if cfg!(miri) {10} else {1000};

        let mut rng = rand::rngs::StdRng::seed_from_u64(0xe15bb9db3dee3a0f);
        for _ in 0..REPEATS {
            let rt  = rng.gen_range(1..=MAX_THREADS);
            let len = rng.gen_range(0..RANGE);
            test_spmc_mt::<usize>(rt, len);
            test_spmc_mt::<StringWrapper>(rt, len);
        }
    }
}