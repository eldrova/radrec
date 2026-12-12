//! The capture object on the real device and the real screen: the recovery
//! and overload paths that pure arithmetic cannot cover. Nothing here
//! depends on what the screen shows.

use std::time::Instant;

use windows::Win32::System::Threading::{
    GetCurrentThread, GetThreadPriority, THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_NORMAL,
};

use super::*;
use crate::clock::slot_due;

const FPS: u32 = 60;
const SLOT: Duration = Duration::from_nanos(1_000_000_000 / 60);

fn config(pacing_thread: PacingThread) -> CaptureConfig {
    let mut config = CaptureConfig::new(OutputFormat::QHD_60, CursorCapture::Hidden);
    config.tuning.pacing_thread = pacing_thread;
    config
}

fn epoch_before_now(age: Duration) -> Epoch {
    Epoch {
        qpc_ticks: qpc_ticks() - i64::try_from(age.as_nanos() / 100).unwrap(),
    }
}

/// A capture whose epoch lies `age` in the past, on a device of its own.
fn start(first: FirstSlot, age: Duration) -> (GraphicsDevice, MonitorCapture, Epoch) {
    let graphics = GraphicsDevice::new().expect("D3D11 device");
    let epoch = epoch_before_now(age);
    let capture =
        MonitorCapture::start_at(&graphics, config(PacingThread::Unchanged), epoch, first)
            .expect("capture start");
    (graphics, capture, epoch)
}

fn current_priority() -> i32 {
    // SAFETY: the pseudo-handle is always valid for the calling thread.
    unsafe { GetThreadPriority(GetCurrentThread()) }
}

#[test]
fn capture_objects_can_move_between_threads() {
    fn assert_send<T: Send + 'static>() {}
    assert_send::<MonitorCapture>();
    assert_send::<Frame>();
    assert_send::<SharedTexture>();
    assert_send::<GraphicsDevice>();
    assert_send::<crate::Snapshot>();
}

#[test]
fn odd_or_empty_formats_are_rejected() {
    let ok = OutputFormat::QHD_60;
    assert!(validate(ok).is_ok());
    assert!(validate(OutputFormat { width: 2559, ..ok }).is_err());
    assert!(validate(OutputFormat { height: 0, ..ok }).is_err());
    assert!(validate(OutputFormat { fps: 0, ..ok }).is_err());
}

#[test]
fn start_hands_out_every_slot_since_the_epoch() {
    let (_graphics, mut capture, _) = start(FirstSlot::Zero, Duration::from_millis(500));
    assert_eq!(capture.next_index(), 0);
    let began = Instant::now();
    for index in 0..30 {
        assert_eq!(capture.next_frame().unwrap().index, index);
    }
    // Half a second of slots was overdue: they come without waiting.
    assert!(began.elapsed() < Duration::from_millis(250));
    assert!(capture.last_slot().lateness >= SLOT);
}

#[test]
fn start_at_upcoming_begins_at_the_present_whatever_the_age_of_the_epoch() {
    // Five days of uptime: 25 920 000 slots that must not be handed out.
    let age = Duration::from_secs(5 * 24 * 3600);
    let before = qpc_ticks();
    let (_graphics, mut capture, epoch) = start(FirstSlot::Upcoming, age);
    let after = qpc_ticks();
    let first = capture.next_index();
    assert!(first >= 25_920_000);
    // The first slot was the next one due at some moment inside `start_at`.
    assert!(slot_due(epoch, first, FPS) >= before);
    assert!(slot_due(epoch, first - 1, FPS) < after);

    let began = Instant::now();
    assert_eq!(capture.next_frame().unwrap().index, first);
    assert_eq!(capture.next_frame().unwrap().index, first + 1);
    // No backlog: two slots take about two slot lengths, and neither is
    // anywhere near as late as an overdue slot of an old epoch would be.
    assert!(began.elapsed() >= SLOT);
    assert!(capture.last_slot().lateness < Duration::from_secs(1));
}

#[test]
fn start_at_index_continues_another_captures_sequence() {
    let (graphics, mut old, epoch) = start(FirstSlot::Zero, Duration::ZERO);
    for _ in 0..5 {
        old.next_frame().unwrap();
    }
    let resume = old.next_index();
    assert_eq!(resume, 5);
    let mut new = MonitorCapture::start_at(
        &graphics,
        config(PacingThread::Unchanged),
        epoch,
        FirstSlot::Index(resume),
    )
    .unwrap();
    drop(old);
    for index in resume..resume + 5 {
        assert_eq!(new.next_frame().unwrap().index, index);
    }
}

#[test]
fn a_lost_device_blocks_each_further_call_until_the_next_slot() {
    let (_graphics, mut capture, _) = start(FirstSlot::Upcoming, Duration::from_secs(1));
    let first = capture.next_frame().unwrap().index;
    capture.inject_fault(Fault::DeviceLost);
    assert!(matches!(capture.next_frame(), Err(Error::DeviceLost)));

    // A caller that just calls again: one failure per slot, not a spin.
    let began = Instant::now();
    let calls = 12_u32;
    for _ in 0..calls {
        assert!(matches!(capture.next_frame(), Err(Error::DeviceLost)));
    }
    let elapsed = began.elapsed();
    assert!(
        elapsed >= SLOT * (calls - 1) && elapsed < SLOT * (calls + 6),
        "{calls} failing calls took {elapsed:?}"
    );
    assert_eq!(capture.stats().device_losses, 1);
    assert_eq!(capture.next_index(), first + 1, "the counter must not move");

    // A new device: the sequence continues where it stopped, and the slots
    // of the outage are handed out.
    let graphics = GraphicsDevice::new().unwrap();
    capture.replace_device(&graphics).unwrap();
    let frame = capture.next_frame().unwrap();
    assert_eq!(frame.index, first + 1);
    assert!(!frame.repeated);
    assert!(capture.last_slot().lateness >= SLOT * 10);
}

#[test]
fn a_caller_slower_than_the_slot_rate_gets_a_capture_in_every_slot() {
    let (_graphics, mut capture, _) = start(FirstSlot::Upcoming, Duration::from_secs(1));
    capture.next_frame().unwrap();
    let before = capture.stats();
    let mut expected = capture.next_index();
    for _ in 0..12 {
        std::thread::sleep(Duration::from_millis(25));
        let frame = capture.next_frame().unwrap();
        assert_eq!(frame.index, expected);
        expected += 1;
    }
    // The caller is by now several slots behind, and still no slot skipped
    // looking for a picture.
    assert!(capture.last_slot().lateness >= SLOT * 3);
    assert_eq!(capture.stats().caught_up, before.caught_up);

    // Without the sleep the backlog is handed out as repeats, and the slot
    // that brings the caller level is on time again.
    let mut overdue = 0_u64;
    while capture.next_frame().is_ok() && capture.last_slot().lateness >= SLOT {
        overdue += 1;
    }
    assert!(overdue >= 2);
    assert!(capture.stats().caught_up >= before.caught_up + overdue - 1);
    assert_eq!(capture.next_index(), expected + overdue + 1);
}

#[test]
fn a_session_that_delivers_nothing_is_replaced() {
    // Silence counts from the session's last frame, and an unchanging screen
    // delivers none after the first: the only instant the silence certainly
    // began after is the one before the session existed.
    let began = Instant::now();
    let (_graphics, mut capture, _) = start(FirstSlot::Upcoming, Duration::from_secs(1));
    capture.set_silence_limit(Duration::from_millis(200));
    let mut expected = capture.next_frame().unwrap().index + 1;
    capture.inject_fault(Fault::SilentSession);
    let mut longest_call = Duration::ZERO;
    while capture.stats().watchdog_restarts == 0 {
        assert!(began.elapsed() < Duration::from_secs(3), "no replacement");
        let called = Instant::now();
        assert_eq!(capture.next_frame().unwrap().index, expected);
        longest_call = longest_call.max(called.elapsed());
        expected += 1;
    }
    assert!(began.elapsed() >= Duration::from_millis(200));
    assert_eq!(capture.stats().session_restarts, 1);
    // The replacement happened inside one call; it must not cost slots.
    assert!(longest_call < SLOT * 3, "a call took {longest_call:?}");
    // A new session always delivers the screen once, changed or not.
    let frames_before = capture.stats().source_frames;
    for _ in 0..10 {
        assert_eq!(capture.next_frame().unwrap().index, expected);
        expected += 1;
    }
    assert!(capture.stats().source_frames > frames_before);
    assert_eq!(capture.stats().session_failures, 0);
}

#[test]
fn the_raised_priority_is_put_back_on_drop_and_when_the_thread_changes() {
    let (_graphics, capture, _) = start(FirstSlot::Upcoming, Duration::ZERO);
    let mut capture = MonitorCapture {
        config: config(PacingThread::Highest),
        ..capture
    };
    // A first thread calls `next_frame`, then hands the capture on and
    // stays alive to see its own priority come back.
    let (to_first, from_main) = std::sync::mpsc::channel::<()>();
    let (to_main, from_first) = std::sync::mpsc::channel::<MonitorCapture>();
    let first = std::thread::spawn(move || {
        assert_eq!(current_priority(), THREAD_PRIORITY_NORMAL.0);
        capture.next_frame().unwrap();
        assert_eq!(current_priority(), THREAD_PRIORITY_HIGHEST.0);
        to_main.send(capture).unwrap();
        // Released by the main thread once the second thread has taken over.
        from_main.recv().unwrap();
        current_priority()
    });
    let mut capture = from_first.recv().unwrap();
    let second = std::thread::spawn(move || {
        capture.next_frame().unwrap();
        assert_eq!(current_priority(), THREAD_PRIORITY_HIGHEST.0);
        to_first.send(()).unwrap();
        drop(capture);
        current_priority()
    });
    assert_eq!(second.join().unwrap(), THREAD_PRIORITY_NORMAL.0);
    assert_eq!(first.join().unwrap(), THREAD_PRIORITY_NORMAL.0);
}

#[test]
fn raising_only_while_waiting_leaves_the_caller_its_own_priority() {
    let (_graphics, capture, _) = start(FirstSlot::Upcoming, Duration::ZERO);
    let mut capture = MonitorCapture {
        config: config(PacingThread::HighestWhileWaiting),
        ..capture
    };
    std::thread::spawn(move || {
        for _ in 0..3 {
            capture.next_frame().unwrap();
            assert_eq!(current_priority(), THREAD_PRIORITY_NORMAL.0);
        }
    })
    .join()
    .unwrap();
}

/// Mean of BT.709 limited-range luma over every pixel of a BGRA picture,
/// computed as the converter does (on the gamma-encoded values).
fn mean_luma_of_bgra(pixels: &[u8]) -> f64 {
    let mut sum = 0.0;
    for [b, g, r, _] in pixels.as_chunks::<4>().0 {
        let (b, g, r) = (f64::from(*b), f64::from(*g), f64::from(*r));
        sum += 16.0 + (0.2126 * r + 0.7152 * g + 0.0722 * b) * 219.0 / 255.0;
    }
    sum / f64::from(u32::try_from(pixels.len() / 4).unwrap())
}

#[test]
fn a_snapshot_is_the_streamed_picture_at_the_monitor_s_resolution() {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};

    let (graphics, mut capture, _) = start(FirstSlot::Upcoming, Duration::ZERO);
    let mut taken = None;
    for _ in 0..120 {
        let frame = capture.next_frame().unwrap();
        if let Some(snapshot) = capture.snapshot().unwrap() {
            taken = Some((snapshot, frame));
            break;
        }
    }
    let (snapshot, frame) = taken.expect("a captured picture within two seconds");

    // Read back on another thread while the capture goes on, as the app does.
    let reader = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(image) = snapshot.read().unwrap() {
                return image;
            }
            assert!(Instant::now() < deadline, "the copy never finished");
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    let streamed = crate::read_nv12(&graphics, &frame.texture).unwrap();
    drop(frame);
    for _ in 0..30 {
        capture.next_frame().unwrap();
    }
    let image = reader.join().unwrap();

    let mut info = MONITORINFO {
        cbSize: u32::try_from(size_of::<MONITORINFO>()).unwrap(),
        ..Default::default()
    };
    // SAFETY: a monitor handle and a live, sized MONITORINFO.
    assert!(unsafe { GetMonitorInfoW(crate::captured_monitor(), &raw mut info) }.as_bool());
    let width = u32::try_from(info.rcMonitor.right - info.rcMonitor.left).unwrap();
    let height = u32::try_from(info.rcMonitor.bottom - info.rcMonitor.top).unwrap();
    assert_eq!((image.width, image.height), (width, height));
    assert_eq!(image.pixels.len(), width as usize * height as usize * 4);

    // The same picture as the slot that was streamed, when no scaling is
    // involved: whole-picture mean luma within rounding.
    if (width, height) == (streamed.width, streamed.height) {
        let snapshot_luma = mean_luma_of_bgra(&image.pixels);
        let streamed_luma = streamed.y.iter().map(|y| f64::from(*y)).sum::<f64>()
            / f64::from(u32::try_from(streamed.y.len()).unwrap());
        assert!(
            (snapshot_luma - streamed_luma).abs() < 1.0,
            "snapshot {snapshot_luma:.2} vs stream {streamed_luma:.2}"
        );
    }
    // Nothing of the capture was disturbed.
    assert_eq!(capture.stats().device_losses, 0);
    assert_eq!(capture.stats().session_failures, 0);
}
