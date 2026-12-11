//! Manual cost measurement of each sampling step on the real machine.
//! Run with `cargo test -p rc-detect --release -- --ignored --nocapture poll_cost`.

use std::time::{Duration, Instant};

use super::*;

fn time<T>(n: u32, mut f: impl FnMut() -> T) -> Duration {
    let start = Instant::now();
    for _ in 0..n {
        std::hint::black_box(f());
    }
    start.elapsed() / n
}

#[test]
#[ignore = "measures the live system; run by hand"]
fn poll_cost() {
    let _com = ComGuard::new();
    let n = 50;
    let mut procs = Vec::new();
    println!(
        "processes():        {:?}",
        time(n, || processes(&mut procs))
    );
    println!("  ({} processes)", procs.len());
    let windows = main_windows();
    println!(
        "main_windows():     {:?}  ({} windows)",
        time(n, main_windows),
        windows.len()
    );
    println!("foreground_pid():   {:?}", time(n, foreground_pid));
    println!("exclusive_fs():     {:?}", time(n, exclusive_fullscreen));
    let first = windows.keys().copied().collect::<Vec<_>>();
    println!(
        "process_path() x{}: {:?}",
        first.len(),
        time(10, || first.iter().filter_map(|p| process_path(*p)).count())
    );
    let mut audio = audio::AudioSampler::new().expect("audio");
    let _ = audio.sample();
    println!(
        "audio sessions:     {:?}",
        time(n, || audio.sample().map(|s| s.len()))
    );
    let mut gpu = gpu::GpuSampler::new().expect("pdh");
    let gap = Duration::from_secs(60);
    let _ = gpu.sample(gap);
    std::thread::sleep(Duration::from_millis(200));
    println!(
        "gpu sample:         {:?}",
        time(10, || gpu.sample(gap).map(|m| m.len()))
    );
    let cpu0 = thread_cpu_time();
    let wall = Instant::now();
    for _ in 0..200 {
        processes(&mut procs).ok();
        std::hint::black_box(main_windows());
        std::hint::black_box(foreground_pid());
        std::hint::black_box(exclusive_fullscreen());
    }
    println!(
        "200 idle polls (no GPU/audio): thread CPU {:?}, wall {:?}",
        thread_cpu_time() - cpu0,
        wall.elapsed()
    );
}
