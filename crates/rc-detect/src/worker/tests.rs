//! Tests of the detector thread's contract and of the live poll cost.

use super::*;

/// Cycle cost of the parts of a light poll on the live system.
/// `cargo test -p rc-detect --release -- --ignored --nocapture light_poll_cost`
#[test]
#[ignore = "measures the live system; run by hand"]
fn light_poll_cost() {
    let _com = ComGuard::new();
    let mut sampler = Sampler::new();
    let mut engine = Engine::new(&DetectorConfig::default());
    let library = scan_library();
    let started = Instant::now();
    let gap = Duration::from_secs(3);
    // Warm up (first poll reads the process list and caches paths).
    let obs = sampler
        .observe(started.elapsed(), &engine, &library, Full::No, gap)
        .unwrap();
    engine.step(&obs, Report::StateOnly);
    let (mut observe, mut step, mut windows) = (0u64, 0u64, 0u64);
    let n = 200u64;
    for _ in 0..n {
        let c0 = sys::thread_cycles();
        std::hint::black_box(sys::main_windows());
        let c1 = sys::thread_cycles();
        // Keep `now` inside the process-list period so these are light polls.
        let obs = sampler
            .observe(Duration::from_secs(1), &engine, &library, Full::No, gap)
            .unwrap();
        let c2 = sys::thread_cycles();
        engine.step(&obs, Report::StateOnly);
        let c3 = sys::thread_cycles();
        windows += c1 - c0;
        observe += c2 - c1;
        step += c3 - c2;
    }
    println!(
        "per light poll: main_windows {} kcycles, observe {} kcycles, step {} kcycles; full lists {}",
        windows / n / 1000,
        observe / n / 1000,
        step / n / 1000,
        sampler.process_list_reads
    );
    let c0 = sys::thread_cycles();
    let mut raw = Vec::new();
    for _ in 0..20 {
        sys::processes(&mut raw).unwrap();
    }
    println!(
        "process list: {} kcycles",
        (sys::thread_cycles() - c0) / 20 / 1000
    );
}

#[expect(clippy::panic, reason = "these tests inject panics on purpose")]
fn boom(message: &str) {
    panic!("{message}");
}

fn game(pid: u32, audio_pid: u32, reason: &str) -> State {
    State::Game(crate::Game {
        pid,
        exe_path: PathBuf::from("C:\\g\\g.exe"),
        name: "G".into(),
        audio_pid,
        evidence: crate::Evidence::UserList,
        reason: reason.into(),
    })
}

/// Finding 4: the shared state is updated before the callback runs, so
/// a consumer woken by the callback reads the state it was told about.
#[test]
fn shared_state_is_updated_before_the_callback() {
    let shared = Arc::new(Shared::new());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (shared_cb, seen_cb) = (Arc::clone(&shared), Arc::clone(&seen));
    let mut notifier = Notifier::new(Box::new(move |told| {
        let current = shared_cb.state.lock().unwrap().clone();
        seen_cb.lock().unwrap().push((told, current));
    }));
    for state in [game(7, 7, "a"), game(7, 8, "a"), State::Desktop] {
        notifier.publish(&shared, &state);
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    for (told, current) in seen.iter() {
        assert_eq!(told, current);
    }
}

#[test]
fn callback_runs_only_when_the_target_changes_but_current_follows_the_reason() {
    let shared = Shared::new();
    let calls = Arc::new(AtomicU64::new(0));
    let calls_cb = Arc::clone(&calls);
    let mut notifier = Notifier::new(Box::new(move |_| {
        calls_cb.fetch_add(1, Ordering::Relaxed);
    }));
    // The first decision is not reported while it is desktop.
    notifier.publish(&shared, &State::Desktop);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    notifier.publish(&shared, &game(7, 7, "a"));
    notifier.publish(&shared, &game(7, 7, "b"));
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(*shared.state.lock().unwrap(), game(7, 7, "b"));
}

/// Finding 4: a panicking callback used to kill the detector thread
/// silently, freezing `current()`.
#[test]
fn callback_panic_is_caught_and_detection_continues() {
    let shared = Shared::new();
    let calls = Arc::new(AtomicU64::new(0));
    let calls_cb = Arc::clone(&calls);
    let mut notifier = Notifier::new(Box::new(move |_| {
        if calls_cb.fetch_add(1, Ordering::Relaxed) == 0 {
            boom("consumer bug");
        }
    }));
    notifier.publish(&shared, &game(7, 7, "a"));
    assert_eq!(shared.callback_panics.load(Ordering::Relaxed), 1);
    assert_eq!(*shared.state.lock().unwrap(), game(7, 7, "a"));
    notifier.publish(&shared, &State::Desktop);
    assert_eq!(
        calls.load(Ordering::Relaxed),
        2,
        "called again after its panic"
    );
    assert_eq!(shared.callback_panics.load(Ordering::Relaxed), 1);
    assert_eq!(*shared.state.lock().unwrap(), State::Desktop);
}

/// Finding 4: a panic on the detector thread itself falls back to
/// desktop, tells the consumer, and starts the body again.
#[test]
fn thread_panic_falls_back_to_desktop_and_restarts() {
    let shared = Shared::new();
    let told = Arc::new(Mutex::new(Vec::new()));
    let told_cb = Arc::clone(&told);
    let mut notifier = Notifier::new(Box::new(move |s: State| {
        told_cb.lock().unwrap().push(s.same_target(&State::Desktop));
    }));
    let (_tx, rx) = mpsc::sync_channel::<Command>(4);
    let mut config = DetectorConfig::default();
    let mut runs = 0;
    supervise(
        &mut config,
        &mut notifier,
        &rx,
        &shared,
        Duration::from_millis(5),
        |_, notifier, _, shared| {
            runs += 1;
            if runs <= 2 {
                notifier.publish(shared, &game(7, 7, "a"));
                boom("poll bug");
            }
        },
    );
    assert_eq!(runs, 3);
    assert_eq!(shared.restarts.load(Ordering::Relaxed), 2);
    assert_eq!(*shared.state.lock().unwrap(), State::Desktop);
    // game, desktop (fallback), game, desktop (fallback)
    assert_eq!(*told.lock().unwrap(), vec![false, true, false, true]);
}

#[test]
fn stop_and_config_are_honoured_while_waiting_to_restart() {
    let shared = Shared::new();
    let mut notifier = Notifier::new(Box::new(|_| {}));
    let (tx, rx) = mpsc::sync_channel::<Command>(4);
    let mut config = DetectorConfig::default();
    tx.send(Command::Config(DetectorConfig {
        always_game: vec!["x".into()],
        ..DetectorConfig::default()
    }))
    .unwrap();
    tx.send(Command::Stop).unwrap();
    let mut runs = 0;
    let started = Instant::now();
    supervise(
        &mut config,
        &mut notifier,
        &rx,
        &shared,
        Duration::from_secs(600),
        |_, _, _, _| {
            runs += 1;
            boom("always");
        },
    );
    assert_eq!(runs, 1);
    assert_eq!(config.always_game, vec!["x".to_owned()]);
    assert!(started.elapsed() < Duration::from_secs(60));
}

/// Finding 7: a failed path lookup used to be cached for the life of
/// the pid.
#[test]
fn failed_path_lookups_are_retried_a_bounded_number_of_times() {
    let name: Arc<str> = Arc::from("cod.exe");
    let secs = Duration::from_secs;
    let path = || Some(PathBuf::from("C:\\g\\cod.exe"));

    // Denied twice, then readable: found at the second retry.
    let mut cache = PathCache::default();
    let mut lookups = 0;
    let mut answers = [None, None, path()].into_iter();
    let mut get = |cache: &mut PathCache, at: Duration| {
        cache.get(42, &name, at, |_| {
            lookups += 1;
            answers.next().flatten()
        })
    };
    assert_eq!(get(&mut cache, secs(0)), None);
    // Not on every poll.
    assert_eq!(get(&mut cache, secs(1)), None);
    assert_eq!(get(&mut cache, secs(2)), None);
    assert_eq!(get(&mut cache, secs(3)), None);
    assert_eq!(get(&mut cache, secs(5)), None);
    assert_eq!(get(&mut cache, secs(6)), path());
    // Cached from now on.
    assert_eq!(get(&mut cache, secs(60)), path());
    assert_eq!(lookups, 3);

    // Never readable: bounded.
    let mut cache = PathCache::default();
    let mut lookups = 0u32;
    for s in 0..600 {
        let got = cache.get(4, &name, secs(s), |_| {
            lookups += 1;
            None
        });
        assert_eq!(got, None);
    }
    assert_eq!(lookups, PATH_RETRY_LIMIT);

    // A reused pid starts over; exited pids are forgotten.
    let mut cache = PathCache::default();
    assert_eq!(cache.get(9, &name, secs(0), |_| None), None);
    let other: Arc<str> = Arc::from("other.exe");
    assert_eq!(cache.get(9, &other, secs(1), |_| path()), path());
    cache.retain(&HashSet::new());
    assert!(cache.entries.is_empty());
}
