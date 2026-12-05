#![cfg(loom)]

use loom::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread,
};
use ringbuffer_spsc::ringbuffer;

#[test]
fn spsc_push_pull_wrap_around() {
    loom::model(|| {
        const N: usize = 3;
        let (mut tx, mut rx) = ringbuffer::<usize>(2);

        let producer = thread::spawn(move || {
            let mut i = 0;
            while i < N {
                if tx.push(i).is_none() {
                    i += 1;
                } else {
                    thread::yield_now();
                }
            }
        });

        let mut i = 0;
        while i < N {
            if let Some(v) = rx.peek() {
                assert_eq!(*v, i);
                let v = rx.peek_mut().unwrap();
                assert_eq!(*v, i);
                assert_eq!(rx.pull(), Some(i));
                i += 1;
            } else {
                thread::yield_now();
            }
        }

        producer.join().unwrap();
        assert!(rx.is_empty());
    });
}

#[test]
fn spsc_concurrent_drop() {
    struct Tracked(Arc<AtomicUsize>);

    impl Tracked {
        fn new(live: &Arc<AtomicUsize>) -> Self {
            live.fetch_add(1, Ordering::SeqCst);
            Self(Arc::clone(live))
        }
    }

    impl Drop for Tracked {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    loom::model(|| {
        let live = Arc::new(AtomicUsize::new(0));
        let (mut tx, mut rx) = ringbuffer::<Tracked>(2);

        let live_p = Arc::clone(&live);
        let producer = thread::spawn(move || {
            let _ = tx.push(Tracked::new(&live_p));
            let _ = tx.push(Tracked::new(&live_p));
            drop(tx);
        });

        let _ = rx.pull();
        drop(rx);

        producer.join().unwrap();
        assert_eq!(live.load(Ordering::SeqCst), 0);
    });
}
