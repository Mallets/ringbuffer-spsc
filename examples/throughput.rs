use ringbuffer_spsc::ringbuffer;
use std::{
    hint::{black_box, spin_loop},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

fn main() {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let (mut tx, mut rx) = ringbuffer::<usize>(2_usize.pow(10));

    std::thread::spawn(move || loop {
        if tx.push(1).is_some() {
            spin_loop();
        }
    });

    std::thread::spawn(move || {
        let mut count = 0;
        loop {
            match rx.pull() {
                Some(v) => {
                    black_box(v);
                    count += 1;
                    COUNTER.store(count, Ordering::Relaxed);
                }
                None => spin_loop(),
            }
        }
    });

    static STEP: Duration = Duration::from_secs(1);
    let start = Instant::now();
    let mut prev = 0;
    for i in 1..=u32::MAX {
        std::thread::sleep(start + i * STEP - Instant::now());
        let cur = COUNTER.load(Ordering::Relaxed);
        println!("{} elem/s", cur - prev);
        prev = cur;
    }
}
