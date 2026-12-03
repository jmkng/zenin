use std::hint::black_box;
use std::iter::repeat_with;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use zenin::array_pool::{ArrayPool, ArrayPoolOpts, Orc};
use zenin::cache_padded::Pad;

#[repr(C)]
#[derive(Default, Copy, Clone)]
pub struct Payload {
    pub data: [u8; 32],
}

fn bench_thread(
    pool: Arc<ArrayPool<Payload>>,
    batch_size: usize,
    stop: Arc<AtomicBool>,
    alloc_ops: Arc<Pad<AtomicUsize>>,
    dealloc_ops: Arc<Pad<AtomicUsize>>,
) {
    let mut slots: Vec<Option<Orc<'_, Payload>>> = repeat_with(|| None).take(batch_size).collect();
    let mut local_allocs = 0usize;
    let mut local_deallocs = 0usize;
    let mut next_payload = 0u8;

    // Drops an Orc. Increments `deallocs`.
    let drop_orc = |orc: &mut Option<Orc<'_, Payload>>, deallocs: &mut usize| {
        if let Some(slot) = orc.take() {
            let check = slot.as_ref().data[0];
            black_box(check);
            drop(black_box(slot));
            *deallocs += 1;
        }
    };

    // Publish `allocs` and `deallocs` to the counters. Resets them both.
    let flush_ops = |allocs: &mut usize, deallocs: &mut usize| {
        if *allocs > 0 {
            alloc_ops.value.fetch_add(*allocs, Ordering::Relaxed);
            *allocs = 0;
        }
        if *deallocs > 0 {
            dealloc_ops.value.fetch_add(*deallocs, Ordering::Relaxed);
            *deallocs = 0;
        }
    };

    while !stop.load(Ordering::Relaxed) {
        next_payload = next_payload.wrapping_add(1);

        for item in slots.iter_mut() {
            *item = Some(pool.alloc(black_box(Payload { data: [next_payload; 32] })));
            local_allocs += 1;
        }

        // Drop/refill a slice of the Orcs from the head of the buffer.
        for div in [8usize, 6, 4, 2] {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let prefix = batch_size / div;
            for item in slots.iter_mut().take(prefix) {
                drop_orc(item, &mut local_deallocs);
            }
            for item in slots.iter_mut().take(prefix) {
                *item = Some(pool.alloc(black_box(Payload { data: [next_payload; 32] })));
                local_allocs += 1;
            }
        }

        // Drop/refill individual Orcs through the buffer at varying steps.
        for step in [37usize, 23, 13, 7] {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            for item in slots.iter_mut().step_by(step) {
                drop_orc(item, &mut local_deallocs);
            }
            for item in slots.iter_mut().step_by(step) {
                *item = Some(pool.alloc(black_box(Payload { data: [next_payload; 32] })));
                local_allocs += 1;
            }
        }

        for item in slots.iter_mut() {
            drop_orc(item, &mut local_deallocs);
        }
        flush_ops(&mut local_allocs, &mut local_deallocs);
    }

    // Test loops also check the stop flag, so clean up one more time here.
    for item in slots.iter_mut() {
        drop_orc(item, &mut local_deallocs);
    }
    flush_ops(&mut local_allocs, &mut local_deallocs);
}

fn main() {
    let threads = 32;
    let batch_size = 2048;
    let duration_secs = 10;

    let opts = ArrayPoolOpts::default();
    let pool = Arc::new(ArrayPool::<Payload>::new(opts));

    println!(
        "ArrayPool Benchmark ({} threads, {} slots/thread, {} bytes/seg, {}s)",
        threads,
        batch_size,
        pool.layout().size(),
        duration_secs
    );

    let stop = Arc::new(AtomicBool::new(false));

    let num_allocs = Arc::new(Pad::new(AtomicUsize::new(0)));
    let num_deallocs = Arc::new(Pad::new(AtomicUsize::new(0)));

    let started = Instant::now();
    let mut handles = vec![];

    for _ in 0..threads {
        let pool = Arc::clone(&pool);
        let stop = Arc::clone(&stop);
        let num_allocs = Arc::clone(&num_allocs);
        let num_deallocs = Arc::clone(&num_deallocs);

        handles.push(thread::spawn(move || {
            bench_thread(pool, batch_size, stop, num_allocs, num_deallocs);
        }));
    }

    let mut alloc_ops = 0;
    let mut dealloc_ops = 0;
    let mut prev = Instant::now();

    for _ in 0..duration_secs {
        sleep(Duration::from_secs(1));

        let now = Instant::now();
        let elapsed = now.duration_since(prev).as_secs_f64();

        let a = num_allocs.value.load(Ordering::Relaxed);
        let d = num_deallocs.value.load(Ordering::Relaxed);

        println!(
            "1s Throughput: {:.2} M allocs/s | {:.2} M deallocs/s",
            (a - alloc_ops) as f64 / elapsed / 1_000_000.0,
            (d - dealloc_ops) as f64 / elapsed / 1_000_000.0
        );

        alloc_ops = a;
        dealloc_ops = d;
        prev = now;
    }

    stop.store(true, Ordering::Relaxed);

    for handle in handles {
        handle.join().unwrap();
    }

    let dur_secs = started.elapsed().as_secs_f64();

    let total_allocs = num_allocs.value.load(Ordering::Relaxed);
    let total_deallocs = num_deallocs.value.load(Ordering::Relaxed);

    println!(
        "{}s Average Throughput: {:.2} M allocs/s | {:.2} M deallocs/s",
        duration_secs,
        (total_allocs as f64 / dur_secs) / 1_000_000.0,
        (total_deallocs as f64 / dur_secs) / 1_000_000.0
    );
    println!("Total Operations: {}", total_allocs);
}
