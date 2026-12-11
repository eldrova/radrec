//! Tests of the aligner.

use super::*;

/// Simulates a device whose clock runs `drift_ppm` fast relative to QPC,
/// delivering 480-frame packets stamped with `jitter`-frame noise.
/// Returns the aligner and the ring after `seconds`.
fn simulate(
    cfg: AlignerConfig,
    drift_ppm: f64,
    seconds: u32,
    jitter: f64,
) -> (SourceAligner, TimelineRing, Vec<f64>) {
    let mut a = SourceAligner::new(cfg);
    let mut ring = TimelineRing::new(16);
    let packet = vec![0.25f32; 960];
    let mut errors = Vec::new();
    let packets = seconds * 100;
    let mut seed = 12345u32;
    for p in 0..packets {
        let device_frame = f64::from(p) * 480.0;
        let t0 = 1000.0 + device_frame / (1.0 + drift_ppm * 1e-6);
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
        let noise = (f64::from(seed >> 16) / 32768.0 - 1.0) * jitter;
        a.push(
            t0 + noise,
            PacketData::Samples(&packet),
            Continuity::Continuous,
            &mut ring,
        );
        errors.push(a.stats().filtered_error);
    }
    (a, ring, errors)
}

#[test]
fn first_packet_anchors_at_its_timestamp() {
    let mut a = SourceAligner::new(AlignerConfig::default());
    let mut ring = TimelineRing::new(12);
    let data = [0.5f32; 960];
    a.push(
        100.4,
        PacketData::Samples(&data),
        Continuity::Continuous,
        &mut ring,
    );
    assert_eq!(ring.read(99), None);
    assert!(ring.read(100).is_some());
    // Look-ahead holds back HALF frames.
    assert_eq!(
        a.write_pos(),
        Some(100 + 480 - i64::try_from(HALF).unwrap())
    );
}

#[test]
fn converges_on_device_drift_and_stays_aligned() {
    for drift in [-120.0, -30.0, 0.0, 45.0, 150.0] {
        let (a, _, errors) = simulate(AlignerConfig::default(), drift, 120, 0.0);
        let st = a.stats();
        assert_eq!(st.resyncs, 1, "drift {drift}: unexpected re-anchor");
        assert!(
            (st.correction_ppm - drift).abs() < 2.0,
            "drift {drift}: correction {}",
            st.correction_ppm
        );
        // After settling the filtered error is well under a millisecond.
        let worst_late = errors[6000..].iter().fold(0.0f64, |m, e| m.max(e.abs()));
        assert!(worst_late < 2.0, "drift {drift}: late error {worst_late}");
        let worst = errors.iter().fold(0.0f64, |m, e| m.max(e.abs()));
        assert!(worst < 48.0, "drift {drift}: transient error {worst}");
    }
}

#[test]
fn jitter_barely_moves_the_ratio() {
    // ±2 ms of timestamp noise (not seen on process loopback, whose
    // timestamps are exact, but the controller must tolerate it).
    let cfg = AlignerConfig {
        resync_threshold: 960.0,
        ..AlignerConfig::default()
    };
    let (a, _, _) = simulate(cfg, 40.0, 120, 96.0);
    let st = a.stats();
    assert_eq!(st.resyncs, 1);
    assert!(
        (st.correction_ppm - 40.0).abs() < 25.0,
        "{}",
        st.correction_ppm
    );
}

#[test]
fn gap_is_filled_with_exact_silence_length() {
    let mut a = SourceAligner::new(AlignerConfig::default());
    let mut ring = TimelineRing::new(16);
    let data = [0.5f32; 960];
    a.push(
        0.0,
        PacketData::Samples(&data),
        Continuity::Continuous,
        &mut ring,
    );
    a.push(
        480.0,
        PacketData::Samples(&data),
        Continuity::Continuous,
        &mut ring,
    );
    // Source stalls for 100 ms, then resumes.
    a.push(
        960.0 + 4800.0,
        PacketData::Samples(&data),
        Continuity::Continuous,
        &mut ring,
    );
    let st = a.stats();
    assert_eq!(st.resyncs, 2);
    assert_eq!(st.gap_frames, 4800);
    // Everything before the stall was flushed out.
    assert!(ring.read(959).is_some());
    assert_eq!(ring.read(960), None);
    assert_eq!(ring.read(960 + 4799), None);
    assert!(ring.read(960 + 4800).is_some());
    assert!((ring.read(960 + 4800 + 100).unwrap()[0] - 0.5).abs() < 1e-3);
    // Both edges of the gap are faded.
    assert!(ring.read(959).unwrap()[0].abs() < 0.01);
    assert!(ring.read(960 + 4800).unwrap()[0].abs() < 0.01);
    assert!((ring.read(960 - 48).unwrap()[0] - 0.25).abs() < 0.01);
}

#[test]
fn small_timestamp_jump_becomes_a_gap_at_once() {
    // Measured engine behaviour: timestamps jump forward by the lost
    // time (here 13 ms) without a discontinuity flag.
    let mut a = SourceAligner::new(AlignerConfig::default());
    let mut ring = TimelineRing::new(16);
    let data = [0.5f32; 960];
    for i in 0..10u32 {
        a.push(
            f64::from(i) * 480.0,
            PacketData::Samples(&data),
            Continuity::Continuous,
            &mut ring,
        );
    }
    a.push(
        4800.0 + 624.0,
        PacketData::Samples(&data),
        Continuity::Continuous,
        &mut ring,
    );
    let st = a.stats();
    assert_eq!(st.resyncs, 2);
    assert_eq!(st.gap_frames, 624);
    assert!(ring.read(4799).is_some());
    assert_eq!(ring.read(4800), None);
    assert!(ring.read(5424).is_some());
}

#[test]
fn discontinuity_flag_reanchors() {
    let mut a = SourceAligner::new(AlignerConfig::default());
    let mut ring = TimelineRing::new(16);
    let data = [0.5f32; 960];
    a.push(
        0.0,
        PacketData::Samples(&data),
        Continuity::Continuous,
        &mut ring,
    );
    a.push(
        500.0,
        PacketData::Samples(&data),
        Continuity::Discontinuity,
        &mut ring,
    );
    assert_eq!(a.stats().resyncs, 2);
    assert_eq!(a.stats().gap_frames, 20);
}

/// Feeds 50 packets of a constant, then moves the timestamps by `jump`
/// frames and feeds `after` more with the value `second`. Returns the
/// aligner, the ring and the position the jump happened at.
fn jump(
    jump: f64,
    continuity: Continuity,
    second: f32,
    after: u32,
) -> (SourceAligner, TimelineRing, i64) {
    let mut a = SourceAligner::new(AlignerConfig::default());
    let mut ring = TimelineRing::new(16);
    let first = [0.5f32; 960];
    let then = [second; 960];
    for i in 0..50u32 {
        a.push(
            f64::from(i) * 480.0,
            PacketData::Samples(&first),
            Continuity::Continuous,
            &mut ring,
        );
    }
    for i in 50..50 + after {
        let c = if i == 50 {
            continuity
        } else {
            Continuity::Continuous
        };
        a.push(
            f64::from(i) * 480.0 + jump,
            PacketData::Samples(&then),
            c,
            &mut ring,
        );
    }
    (a, ring, 50 * 480)
}

/// Largest sample-to-sample change over `range`; panics on a hole.
fn largest_step(ring: &TimelineRing, range: std::ops::Range<i64>) -> f32 {
    let mut worst = 0.0f32;
    let mut prev = ring.read(range.start).expect("no hole")[0];
    for pos in range {
        let v = ring.read(pos).expect("no hole")[0];
        worst = worst.max((v - prev).abs());
        prev = v;
    }
    worst
}

#[test]
fn timestamp_steps_are_slewed_not_spliced() {
    // Review finding: a timestamp step of 48.3 frames (this machine
    // produces -48.2 every 3.5 minutes) re-anchored the stream: backward
    // it cut 48 frames out and stepped the signal by half its level,
    // forward it inserted a gap. Steps up to 10 ms are now slewed.
    for step in [-48.3, 48.3, -20.0, 20.0, -300.0, 300.0, -479.0, 479.0] {
        let (a, ring, at) = jump(step, Continuity::Continuous, 0.5, 60);
        let st = a.stats();
        assert_eq!(st.resyncs, 1, "step {step}");
        assert_eq!(st.gap_frames, 0, "step {step}");
        assert_eq!(st.overlap_frames, 0, "step {step}");
        let end = a.write_pos().unwrap();
        // A constant input stays constant: no dip, no hole, no step.
        assert!(
            largest_step(&ring, at - 4_800..end) < 1e-4,
            "step {step}: {}",
            largest_step(&ring, at - 4_800..end)
        );
        assert!((ring.read(at + 200).unwrap()[0] - 0.5).abs() < 1e-3);
    }
}

#[test]
fn backward_reanchor_crossfades_into_what_is_there() {
    // Review finding: a backward re-anchor of 700 frames overwrote the
    // ring from the new position with a fade-in from silence: a full
    // level step. It now crossfades from the audio that is there.
    for back in [-700.0, -96.0, -200.0, -2_000.0] {
        let (a, ring, at) = jump(back, Continuity::Discontinuity, 0.5, 20);
        let st = a.stats();
        assert_eq!(st.resyncs, 2, "back {back}");
        assert_eq!(st.gap_frames, 0);
        let end = a.write_pos().unwrap();
        // The same level on both sides: the level never moves.
        let worst = largest_step(&ring, at - 4_800..end);
        assert!(worst < 0.005, "back {back}: step {worst}");
    }
    // Less than 2 ms of overlap is too short to crossfade in: the old
    // audio fades out and the new fades in (2 ms each), still without
    // a step.
    for back in [-48.3, -5.0, -0.2, -95.0] {
        let (a, ring, at) = jump(back, Continuity::Discontinuity, 0.5, 20);
        assert_eq!(a.stats().resyncs, 2, "back {back}");
        let end = a.write_pos().unwrap();
        let worst = largest_step(&ring, at - 4_800..end);
        assert!(worst < 0.5 / 96.0 * 2.5, "back {back}: step {worst}");
    }
    // With different audio on the two sides the change is spread over
    // the crossfade (10 ms when that much overlaps).
    let (a, ring, at) = jump(-700.0, Continuity::Discontinuity, -0.5, 20);
    let end = a.write_pos().unwrap();
    let worst = largest_step(&ring, at - 4_800..end);
    assert!(worst < 1.0 / 480.0 * 1.3, "step {worst}");
    assert!((ring.read(at - 700 - 10).unwrap()[0] - 0.5).abs() < 1e-3);
    assert!((ring.read(at - 700 + 600).unwrap()[0] + 0.5).abs() < 1e-3);
    assert_eq!(a.stats().overlap_frames, 700);
}

#[test]
fn forward_reanchor_fades_both_edges_of_the_gap() {
    let (a, ring, at) = jump(960.0, Continuity::Discontinuity, 0.5, 20);
    let st = a.stats();
    assert_eq!(st.resyncs, 2);
    assert_eq!(st.gap_frames, 960);
    assert_eq!(ring.read(at + 10), None);
    // Largest change next to the hole: one step of a 2 ms fade.
    let before = largest_step(&ring, at - 4_800..at);
    let after = largest_step(&ring, at + 960..a.write_pos().unwrap());
    assert!(before < 0.5 / 96.0 * 1.5, "{before}");
    assert!(after < 0.5 / 96.0 * 2.5, "{after}");
    assert!(ring.read(at - 1).unwrap()[0].abs() < 0.01);
    assert!(ring.read(at + 960).unwrap()[0].abs() < 0.01);
}

#[test]
fn a_following_stream_ignores_its_timestamps() {
    // Timestamps that advance at the nominal rate while the audio is
    // being resampled by 100 ppm: the placement follows the given
    // ratio, not the stamps, and never re-anchors however far the
    // stamps wander.
    let mut a = SourceAligner::new(AlignerConfig::default());
    let mut ring = TimelineRing::new(16);
    a.set_external_rate(Some(-100.0));
    let data = [0.5f32; 960];
    let packets = 200_000u32;
    for i in 0..packets {
        a.push(
            f64::from(i) * 480.0,
            PacketData::Samples(&data),
            Continuity::Continuous,
            &mut ring,
        );
    }
    let st = a.stats();
    assert_eq!(st.resyncs, 1);
    let consumed = f64::from(packets) * 480.0;
    let expected = consumed / (1.0 - 100e-6);
    let end = a.predicted_pos().unwrap();
    assert!((end - expected).abs() < 2.0, "{end} vs {expected}");
    // The stamps are 9600 frames (200 ms) away by now.
    assert!(st.last_error.abs() > 9_000.0);
}

#[test]
fn untimed_packets_continue_the_stream() {
    let mut a = SourceAligner::new(AlignerConfig::default());
    let mut ring = TimelineRing::new(16);
    let data = [0.5f32; 960];
    assert!(!a.push_untimed(PacketData::Samples(&data), &mut ring));
    for i in 0..10u32 {
        a.push(
            f64::from(i) * 480.0,
            PacketData::Samples(&data),
            Continuity::Continuous,
            &mut ring,
        );
    }
    assert!(a.push_untimed(PacketData::Samples(&data), &mut ring));
    a.push(
        11.0 * 480.0,
        PacketData::Samples(&data),
        Continuity::Continuous,
        &mut ring,
    );
    let st = a.stats();
    assert_eq!(st.resyncs, 1);
    assert_eq!(st.input_frames, 12 * 480);
    assert!(st.last_error.abs() < 1e-6);
    assert!(largest_step(&ring, 2_000..a.write_pos().unwrap()) < 1e-4);
}

#[test]
fn silence_packets_write_zeros() {
    let mut a = SourceAligner::new(AlignerConfig::default());
    let mut ring = TimelineRing::new(12);
    a.push(
        0.0,
        PacketData::Silence(480),
        Continuity::Continuous,
        &mut ring,
    );
    assert_eq!(ring.read(10), Some([0.0, 0.0]));
}
