use std::hint::black_box;
use std::thread;
use std::time::{Duration, Instant};

fn main() {
    let worker = thread::spawn(|| {
        thread::sleep(Duration::from_millis(450));
        cpu_burst(Duration::from_millis(920));
    });
    thread::sleep(Duration::from_millis(450));
    let mut buffer = vec![0_u8; 32 * 1024 * 1024];
    for (index, page) in buffer.chunks_mut(4096).enumerate() {
        page[0] = (index as u8).wrapping_add(1);
    }
    black_box(&buffer);
    thread::sleep(Duration::from_millis(900));
    drop(buffer);
    worker.join().expect("CPU workload completed");
    thread::sleep(Duration::from_secs(2));
}

#[inline(never)]
fn cpu_burst(duration: Duration) {
    let start = Instant::now();
    let mut value = 1_u64;
    while start.elapsed() < duration {
        for _ in 0..8192 {
            value = black_box(value)
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1);
        }
    }
    black_box(value);
}
