use std::sync::Arc;
use rand::{Rng, SeedableRng};
use crate::{tests::StringWrapper, v2::{LaggedErr, LendingIterator, block::BLOCK_SIZE, spmc::Queue}};

#[test]
fn test(){
    let mut q = Queue::new();
    let mut rs = q.reader().into_session();

    assert_eq!(q.allocated_blocks(), 1);
    assert_eq!(q.queue_blocks_len(), 1);

    const COUNT: usize = BLOCK_SIZE*4 + BLOCK_SIZE/2;
    for i in 0..COUNT{
        q.push(i);
    }

    assert_eq!(q.allocated_blocks(), 5);
    assert_eq!(q.queue_blocks_len(), 5);

    /* while let Some(i) = rs.next(){
        println!("{i}");
    } */

    for i in 0..COUNT{
        let v = rs.next().unwrap().unwrap();
        assert_eq!(v, &i);
    }

    assert_eq!(q.allocated_blocks(), 1);
    assert_eq!(q.queue_blocks_len(), 1);

    assert_eq!(rs.next(), None);
}

#[test]
fn bound_test(){
    let mut q = Queue::new();
    let mut sessions = Vec::new();

    q.set_bound(2*BLOCK_SIZE);

    for _ in 0..4{
        let rs = q.reader().into_session();
        sessions.push(rs);
        for i in 0..BLOCK_SIZE{
            q.push(i);
        }
    }

    // queue truncated
    assert_eq!(q.queue_blocks_len(), 2);
    // But blocks still held by read sessions.
    assert_eq!(q.allocated_blocks(), 4);
}

#[test]
fn test_truncate(){
    let mut q = Queue::new();
    let r = q.reader();

    for i in 0..BLOCK_SIZE*4{
        q.push(i);
    }
    assert_eq!(q.queue_blocks_len(), 4);

    q.set_bound(2*BLOCK_SIZE);
    assert_eq!(q.queue_blocks_len(), 1);

    let mut rs = r.into_session();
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

    let mut rs = r.into_session();
    for i in 0..BLOCK_SIZE*4{
        q.push(i);
    }

    q.set_bound(1*BLOCK_SIZE);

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
        let rs = q.reader().into_session();
        sessions.push(rs);
        for i in 0..BLOCK_SIZE{
            q.push(i);
        }
    }

    for i in 0..BLOCK_SIZE{
        q.push(i);
    }

    assert_eq!(q.queue_blocks_len(), 5);
    assert_eq!(q.allocated_blocks(), 5);

    q.set_bound(2*BLOCK_SIZE);

    assert_eq!(q.queue_blocks_len(), 2);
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
                let mut session = reader.into_session();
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