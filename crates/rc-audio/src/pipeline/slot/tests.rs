//! Tests of placement, on simulated captures.

use super::*;

/// An endpoint packet, read 11 ms before its stamp.
fn packet(stamp: f64, device_position: u64) -> PacketTiming {
    PacketTiming {
        stamp,
        frames: 480,
        device_position,
        discontinuity_flag: false,
        timestamp_error: false,
        read: stamp - ENDPOINT_EARLY,
    }
}

/// A process-loopback packet, read 10 ms after its stamp.
fn game_packet(stamp: f64) -> PacketTiming {
    PacketTiming {
        read: stamp + 480.0,
        ..packet(stamp, 0)
    }
}

/// How long before its timestamp an endpoint packet is read: 11 ms.
const ENDPOINT_EARLY: f64 = 528.0;

/// The lead at which the simulated capture has nothing left.
const LIMIT: f64 = ENDPOINT_EARLY;

/// A track fed with packets of a constant.
struct Rig {
    track: Track,
    value: f32,
}

impl std::ops::Deref for Rig {
    type Target = Track;
    fn deref(&self) -> &Track {
        &self.track
    }
}

impl std::ops::DerefMut for Rig {
    fn deref_mut(&mut self) -> &mut Track {
        &mut self.track
    }
}

impl Rig {
    fn new(placement: Placement) -> Self {
        Self {
            track: Track::new(placement),
            value: 0.5,
        }
    }

    fn feed(&mut self, p: &PacketTiming, grid: Option<&PacketGrid>) -> Option<f64> {
        let samples = vec![self.value; 960];
        self.track.feed(p, PacketData::Samples(&samples), grid)
    }
}

#[test]
fn endpoint_timestamp_step_with_continuous_position_is_slewed() {
    // Review finding: this machine's endpoint timestamps step back
    // 1.00 ms (48.2 frames) about every 210 s while the device position
    // stays continuous. That re-anchored the stream and cut 48 frames
    // out of it.
    let mut rig = Rig::new(Placement::Stamped);
    let mut step = 0.0;
    let mut worst_ppm = 0.0f64;
    for i in 0..12_000u32 {
        if i == 3_000 {
            step = -48.2;
        }
        let p = packet(f64::from(i) * 480.0 + step, u64::from(i) * 480);
        rig.feed(&p, None);
        worst_ppm = worst_ppm.max(rig.aligner.stats().correction_ppm.abs());
        if i == 3_040 {
            // Every position around the step was written, at full
            // level: nothing was cut out and nothing dipped.
            for pos in (3_000 * 480 - 8_000)..(3_000 * 480 + 15_000) {
                let f = rig.ring.read(pos).expect("no hole");
                assert!((f[0] - 0.5).abs() < 1e-3, "pos {pos}: {}", f[0]);
            }
        }
    }
    let st = rig.aligner.stats();
    assert_eq!(st.resyncs, 1, "the step must not re-anchor");
    assert_eq!(st.overlap_frames, 0);
    assert_eq!(st.gap_frames, 0);
    assert_eq!(rig.stats.device_position_jumps, 0);
    // The step is removed by a pitch change far below audibility
    // (5 cents is 2900 ppm)...
    assert!(worst_ppm < 200.0, "{worst_ppm} ppm");
    // ...and ninety seconds later the stream is on the new stamps.
    assert!(st.filtered_error.abs() < 1.0, "{}", st.filtered_error);
}

#[test]
fn endpoint_position_jump_is_a_gap_of_the_lost_time() {
    let mut rig = Rig::new(Placement::Stamped);
    for i in 0..50u32 {
        rig.feed(&packet(f64::from(i) * 480.0, u64::from(i) * 480), None);
    }
    // 20 ms never arrives: position and stamp both skip it.
    for i in 52..100u32 {
        rig.feed(&packet(f64::from(i) * 480.0, u64::from(i) * 480), None);
    }
    let st = rig.aligner.stats();
    assert_eq!(st.resyncs, 2);
    assert_eq!(st.gap_frames, 960);
    assert_eq!(rig.stats.device_position_jumps, 1);
    assert_eq!(rig.ring.read(50 * 480 + 100), None);
    assert!(rig.ring.read(52 * 480 + 200).is_some());
}

#[test]
fn positions_in_another_unit_are_ignored_after_a_few_packets() {
    let mut rig = Rig::new(Placement::Stamped);
    for i in 0..200u32 {
        // A device that counts 441 per 480-frame packet.
        rig.feed(&packet(f64::from(i) * 480.0, u64::from(i) * 441), None);
    }
    let st = rig.aligner.stats();
    assert!(st.resyncs <= u64::from(POSITION_MISMATCH_LIMIT) + 1);
    assert_eq!(
        rig.stats.device_position_jumps,
        u64::from(POSITION_MISMATCH_LIMIT)
    );
}

#[test]
fn flagged_timestamps_are_not_used_for_placement() {
    let mut rig = Rig::new(Placement::Stamped);
    // Before the anchor there is nowhere to put such a packet.
    let mut bad = packet(1_000_000.0, 0);
    bad.timestamp_error = true;
    assert_eq!(rig.feed(&bad, None), None);
    assert_eq!(rig.stats.dropped_packets, 1);
    for i in 1..20u32 {
        rig.feed(&packet(f64::from(i) * 480.0, u64::from(i) * 480), None);
    }
    // A wild stamp flagged as wrong continues the stream.
    let mut bad = packet(9_999_999.0, 20 * 480);
    bad.timestamp_error = true;
    let at = rig.feed(&bad, None).expect("placed");
    assert!((at - 20.0 * 480.0).abs() < 1.0);
    for i in 21..40u32 {
        rig.feed(&packet(f64::from(i) * 480.0, u64::from(i) * 480), None);
    }
    let st = rig.aligner.stats();
    assert_eq!(st.resyncs, 1);
    assert_eq!(st.gap_frames, 0);
    assert!(st.filtered_error.abs() < 0.01);
    assert!(rig.ring.read(20 * 480 + 100).is_some());
    assert_eq!(rig.stats.dropped_packets, 1);
}

#[test]
fn process_stream_anchors_on_the_packet_grid_of_a_younger_endpoint_capture() {
    // Both captures start together: the audio of the process stream's
    // first packet was played before the endpoint capture existed, so
    // no recorded packet carries it. The packet boundaries continue
    // backwards at the packet length.
    for phase in [-230.0, -62.0, 0.0, 62.0, 230.0] {
        let mut sys = Rig::new(Placement::Stamped);
        let mut game = Rig::new(Placement::Counted);
        for i in 0..4u32 {
            let p = packet(30_000.0 + f64::from(i) * 480.0, u64::from(i) * 480);
            sys.feed(&p, None);
        }
        // Audio that belongs four packets before the endpoint's first.
        let truth = 30_000.0 - 4.0 * 480.0;
        let grid = sys.grid;
        let at = game.feed(
            &game_packet(truth - PROCESS_STAMP_OFFSET_FRAMES + phase),
            Some(&grid),
        );
        assert!((at.unwrap() - truth).abs() < 0.6, "phase {phase}: {at:?}");
    }
    // Far from every recorded packet the boundaries are not trusted.
    let mut grid = PacketGrid::new();
    grid.record(100_000.0, 480);
    assert!((grid.snap(100_000.0 - 20.0 * 480.0 + 50.0) - (100_000.0 - 9_550.0)).abs() < 1e-9);
    assert!((grid.snap(100_000.0 - 5.0 * 480.0 + 50.0) - (100_000.0 - 2_400.0)).abs() < 1e-9);
}

#[test]
fn process_stream_waits_briefly_for_the_endpoint_stream() {
    let empty = PacketGrid::new();
    let mut game = Rig::new(Placement::Counted);
    for i in 0..ANCHOR_WAIT_PACKETS {
        let p = game_packet(50_000.0 + f64::from(i) * 480.0);
        assert_eq!(game.feed(&p, Some(&empty)), None);
    }
    // No endpoint stream after 200 ms: the measured offset places it.
    let stamp = 50_000.0 + f64::from(ANCHOR_WAIT_PACKETS) * 480.0;
    let at = game.feed(&game_packet(stamp), Some(&empty)).unwrap();
    assert!((at - (stamp + PROCESS_STAMP_OFFSET_FRAMES)).abs() < 0.6);
    assert_eq!(game.stats.dropped_packets, 0);
    assert_eq!(game.placed, 1);
}

#[test]
fn process_stream_without_an_endpoint_uses_the_measured_offset() {
    let mut game = Rig::new(Placement::Counted);
    let at = game.feed(&game_packet(50_000.0), None).unwrap();
    assert!((at - (50_000.0 + PROCESS_STAMP_OFFSET_FRAMES)).abs() < 0.6);
    // A grid whose packets are all long ago does not move it either.
    let mut grid = PacketGrid::new();
    grid.record(
        50_000.0 + PROCESS_STAMP_OFFSET_FRAMES - 20.0 * 480.0 + 100.0,
        480,
    );
    let mut game = Rig::new(Placement::Counted);
    let at = game.feed(&game_packet(50_000.0), Some(&grid)).unwrap();
    assert!((at - (50_000.0 + PROCESS_STAMP_OFFSET_FRAMES)).abs() < 0.6);
}

#[test]
fn process_stream_anchors_right_whenever_in_the_engine_period_it_starts() {
    // The audio of a capture's first packet belongs 10.5 to 20.5 ms
    // before its stamp, depending on when the capture was started.
    // Wherever in that range it is, the anchor is the endpoint packet
    // that carries the audio. (The rule this replaces looked within
    // 3.5 ms of 13.5 ms and was 4 to 10 ms off for half the range.)
    for tenth_ms in 107..=203u32 {
        let before_stamp = f64::from(tenth_ms) * 4.8;
        let mut sys = Rig::new(Placement::Stamped);
        for i in 0..12u32 {
            let p = packet(30_000.0 + f64::from(i) * 480.0, u64::from(i) * 480);
            sys.feed(&p, None);
        }
        let truth = 30_000.0 + 9.0 * 480.0;
        let grid = sys.grid;
        let mut game = Rig::new(Placement::Counted);
        let at = game.feed(&game_packet(truth + before_stamp), Some(&grid));
        assert!(
            (at.unwrap() - truth).abs() < 0.6,
            "{before_stamp} frames before the stamp: {at:?}"
        );
        assert!((game.placer.anchor_offset() + before_stamp).abs() < 0.6);
    }
}

#[test]
fn process_stamp_jump_is_a_gap_of_exactly_the_lost_time() {
    let mut game = Rig::new(Placement::Counted);
    for i in 0..20u32 {
        game.feed(&game_packet(f64::from(i) * 480.0 + 2_000.0), None);
    }
    let before = game.aligner.predicted_pos().unwrap();
    // Three packets (30 ms) are lost.
    for i in 23..40u32 {
        game.feed(&game_packet(f64::from(i) * 480.0 + 2_000.0), None);
    }
    let st = game.aligner.stats();
    assert_eq!(st.resyncs, 2);
    assert_eq!(st.gap_frames, 1_440);
    let after = game.aligner.predicted_pos().unwrap();
    assert!((after - before - 1_440.0 - 17.0 * 480.0).abs() < 1.0);
    #[expect(clippy::cast_possible_truncation, reason = "small test positions")]
    let hole = before.round() as i64 + 100;
    assert_eq!(game.ring.read(hole), None);
}

// ------------------------------------------------------------------
// The two streams together, as the machine produces them.

/// Test audio: a triangle wave over content frame numbers, or silence
/// inside `silent`.
fn content(k: i64, silent: &std::ops::Range<i64>) -> f32 {
    if silent.contains(&k) {
        return 0.0;
    }
    #[expect(clippy::cast_precision_loss, reason = "values below 4800")]
    let x = (k.rem_euclid(4_800) - 2_400).abs() as f32;
    x / 2_400.0 - 0.5
}

/// Largest change of [`content`] per frame.
const SLOPE: f32 = 1.0 / 2_400.0;

/// What a run of [`simulate`] saw.
struct Outcome {
    sys: Track,
    game: Track,
    /// Largest difference between the two rings at the same position,
    /// in frames of [`content`], over the whole run.
    worst_frames: f32,
    /// The same over the last two seconds.
    tail_frames: f32,
    /// Content frame at which each insertion happened.
    insertions: Vec<i64>,
    /// Largest sample-to-sample change in the game ring.
    worst_step: f32,
}

/// The zero crossing of [`content`] at or after `k`, so that silence
/// can begin and end without a step.
fn zero_crossing(k: i64) -> i64 {
    k - k.rem_euclid(4_800) + 4_800 + 1_200
}

/// Runs an endpoint stream and a process-loopback stream of the same
/// audio for `seconds`, feeding each packet when it would arrive.
///
/// The device runs `ppm` against the timeline (negative: slow) and
/// moves its timestamps back `step` frames every 210 s. Its
/// packets arrive 11 ms before their timestamps. The process stream
/// delivers a packet every 480 timeline frames, stamped at exactly
/// that pace, starting 13.5 ms minus `phase` frames ahead of its
/// audio; whenever its audio is `insert_lead` frames ahead of its
/// stamps it gets 1440 zero frames inserted 64 frames into a packet,
/// as Windows does. `game_from` is the tick at which the process
/// capture starts.
fn simulate_with(
    seconds: u32,
    ppm: f64,
    step: f64,
    phase: f64,
    game_from: u32,
    silent: &std::ops::Range<i64>,
    insert_lead: f64,
) -> Outcome {
    let mut sys = Track::new(Placement::Stamped);
    let mut game = Track::new(Placement::Counted);
    let period = 480.0 / (1.0 + ppm * 1e-6);
    let base = 10_000.0;
    // First content frame and stamp of recent endpoint packets: the
    // truth about where a content frame belongs.
    let mut stamps: std::collections::VecDeque<(i64, f64)> = std::collections::VecDeque::new();
    let mut next_sys = 0u32;
    let mut c: i64 = 0; // next content frame of the process stream
    let mut zeros_left = 0u32;
    let mut insert_at: Option<usize> = None;
    let mut game_stamp = 0.0;
    let mut game_start = f64::INFINITY;
    let mut out = Outcome {
        sys: Track::new(Placement::Stamped),
        game: Track::new(Placement::Counted),
        worst_frames: 0.0,
        tail_frames: 0.0,
        insertions: Vec::new(),
        worst_step: 0.0,
    };
    let mut checked_to = i64::MIN;
    let mut prev: Option<f32> = None;
    let mut samples = vec![0.0f32; 960];
    let ticks = seconds * 100;
    for n in 0..ticks {
        let now = base + f64::from(n) * 480.0;
        loop {
            let stamp = base + f64::from(next_sys) * period - step * f64::from(next_sys / 21_000);
            if stamp - ENDPOINT_EARLY > now {
                break;
            }
            let first = i64::from(next_sys) * 480;
            for (j, fr) in samples.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let v = content(first + i64::try_from(j).unwrap(), silent);
                *fr = [v, v];
            }
            sys.feed(
                &packet(stamp, u64::from(next_sys) * 480),
                PacketData::Samples(&samples),
                None,
            );
            stamps.push_back((first, stamp));
            if stamps.len() > 64 {
                stamps.pop_front();
            }
            next_sys += 1;
        }
        game.aligner
            .set_external_rate(Some(sys.aligner.stats().correction_ppm));
        if n < game_from {
            continue;
        }
        if n == game_from {
            // The capture starts with the packet whose audio belongs
            // nearest to 23.5 ms ago.
            let want = now - 480.0 + PROCESS_STAMP_OFFSET_FRAMES;
            let (first, truth) = stamps
                .iter()
                .copied()
                .min_by(|a, b| (a.1 - want).abs().total_cmp(&(b.1 - want).abs()))
                .unwrap();
            c = first;
            game_stamp = truth - PROCESS_STAMP_OFFSET_FRAMES - phase;
        }
        // Where the next content frame belongs, by the endpoint.
        let truth = stamps
            .iter()
            .rev()
            .find(|s| s.0 <= c)
            .map_or(f64::NAN, |s| {
                #[expect(clippy::cast_precision_loss, reason = "a few packets")]
                let within = (c - s.0) as f64;
                s.1 + within * period / 480.0
            });
        assert!(!truth.is_nan(), "simulation lost track of the endpoint");
        if zeros_left == 0 && insert_at.is_none() && truth - game_stamp > insert_lead {
            insert_at = Some(64);
            out.insertions.push(c);
        }
        for (j, fr) in samples.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            if insert_at == Some(j) {
                insert_at = None;
                zeros_left = INSERT_FRAMES;
            }
            if zeros_left > 0 {
                zeros_left -= 1;
                *fr = [0.0, 0.0];
            } else {
                let v = content(c, silent);
                *fr = [v, v];
                c += 1;
            }
        }
        let grid = sys.grid;
        let at = game.feed(
            &game_packet(game_stamp),
            PacketData::Samples(&samples),
            Some(&grid),
        );
        if let Some(at) = at {
            game_start = game_start.min(at);
        }
        game_stamp += 480.0;
        // Compare what the two rings hold at the same positions, once
        // nothing can rewrite them any more (a crossfaded skip reaches
        // 30 ms back) and past the fade-in at the start.
        let Some(end) = game.aligner.write_pos() else {
            continue;
        };
        #[expect(clippy::cast_possible_truncation, reason = "small test positions")]
        let first_pos = game_start as i64 + 300;
        let from = checked_to.max(end - 20_000).max(first_pos);
        for pos in from..end - 2_400 {
            let (Some(g), Some(s)) = (game.ring.read(pos), sys.ring.read(pos)) else {
                prev = None;
                continue;
            };
            let d = (g[0] - s[0]).abs() / SLOPE;
            out.worst_frames = out.worst_frames.max(d);
            if n + 200 >= ticks {
                out.tail_frames = out.tail_frames.max(d);
            }
            if let Some(p) = prev {
                out.worst_step = out.worst_step.max((g[0] - p).abs());
            }
            prev = Some(g[0]);
        }
        checked_to = checked_to.max(end - 2_400);
    }
    out.sys = sys;
    out.game = game;
    out
}

/// [`simulate_with`], Windows inserting just before the capture would
/// run dry.
fn simulate(
    seconds: u32,
    ppm: f64,
    step: f64,
    phase: f64,
    game_from: u32,
    silent: &std::ops::Range<i64>,
) -> Outcome {
    simulate_with(seconds, ppm, step, phase, game_from, silent, LIMIT - 10.0)
}

const NEVER: std::ops::Range<i64> = 0..0;

#[test]
fn process_stream_anchors_on_the_endpoint_packet_with_the_same_audio() {
    // Whatever phase the capture's stamps start with (the measured
    // spread is 1.3 ms either way), the two streams carry the same
    // audio at the same position, to the frame.
    for phase in [-62.0, -30.0, 0.0, 17.5, 62.0] {
        for game_from in [0u32, 2, 200] {
            let o = simulate(4, -24.0, 0.0, phase, game_from, &NEVER);
            assert!(
                o.worst_frames < 1.5,
                "phase {phase} from {game_from}: {} frames",
                o.worst_frames
            );
            assert_eq!(o.game.aligner.stats().resyncs, 1);
            assert!(o.game.placed > 150);
        }
    }
}

#[test]
fn late_first_audio_from_a_silent_game_is_not_cut() {
    // Review finding: a game that is silent when it is selected faded
    // in unaligned, and the first calibration afterwards moved the
    // stream by its whole start offset, dropping about 670 frames.
    // Placement no longer looks at the audio, so nothing happens when
    // the game starts to play.
    let silent = 0..zero_crossing(48_000 * 3);
    let o = simulate(30, -24.0, 0.0, 31.0, 100, &silent);
    let st = o.game.aligner.stats();
    assert_eq!(st.resyncs, 1);
    assert_eq!(st.overlap_frames, 0);
    assert_eq!(st.gap_frames, 0);
    assert_eq!(o.game.stats.removed_frames, 0);
    assert!(o.worst_frames < 1.5, "{} frames", o.worst_frames);
    // No step anywhere, the onset included (the triangle's own slope).
    assert!(o.worst_step < 2.5 * SLOPE, "{}", o.worst_step);
}

#[test]
fn process_stream_stays_on_the_endpoint_stream_for_hours() {
    // Review finding: the game stream had no absolute bound. Its
    // stamps advance at the nominal rate while the device runs 24 ppm
    // slow and steps its timestamps back 1 ms every 210 s, as this
    // machine does; and every 26 minutes Windows inserts 30 ms of
    // silence into it. Counting frames at the endpoint's ratio and
    // taking the insertions out keeps the two streams together to the
    // frame for as long as it runs, without a single splice.
    let o = simulate(3 * 3_600, -24.0, 48.2, 20.0, 150, &NEVER);
    assert!(o.insertions.len() >= 6, "{} insertions", o.insertions.len());
    assert_eq!(
        o.game.stats.removed_frames,
        u64::from(INSERT_FRAMES) * u64::try_from(o.insertions.len()).unwrap()
    );
    assert_eq!(o.game.stats.forced_skips, 0);
    assert_eq!(o.game.aligner.stats().resyncs, 1, "game stream re-anchored");
    assert_eq!(
        o.sys.aligner.stats().resyncs,
        1,
        "system stream re-anchored"
    );
    assert!(
        o.worst_frames < 1.5,
        "worst offset {} frames",
        o.worst_frames
    );
    assert!(o.worst_step < 2.5 * SLOPE, "step {}", o.worst_step);
    // The endpoint stream is on its timestamps.
    assert!(o.sys.aligner.stats().filtered_error.abs() < 48.0);
}

#[test]
fn a_pause_of_exactly_30_ms_in_the_game_is_kept_when_no_insertion_is_due() {
    // The game itself is digitally silent for exactly 1440 frames
    // early in the capture, when Windows cannot be about to insert.
    let from = zero_crossing(48_000 * 5);
    let silent = from..from + 1_440;
    let o = simulate(20, -24.0, 0.0, 0.0, 100, &silent);
    assert_eq!(o.game.stats.removed_frames, 0);
    assert_eq!(o.game.aligner.stats().resyncs, 1);
    // (The pause ends in a step of the test signal, which the two
    // resamplers ring on differently; the end of the run is clean.)
    assert!(o.tail_frames < 1.5, "{} frames", o.tail_frames);
}

/// Content frame of the first insertion of a run at -18.5 ppm.
fn first_insertion(insert_lead: f64) -> i64 {
    let o = simulate_with(1_500, -18.5, 0.0, 0.0, 100, &NEVER, insert_lead);
    *o.insertions.first().expect("an insertion in 25 minutes")
}

#[test]
fn an_insertion_is_removed_wherever_in_its_window_it_comes() {
    // Windows inserts when the capture has caught up with the engine;
    // where exactly that shows depends on how well the stream was
    // anchored and on the engine's punctuality.
    for early in [-100.0, 0.0, 100.0, 180.0] {
        let o = simulate_with(1_800, -18.5, 0.0, 0.0, 100, &NEVER, LIMIT - early);
        assert_eq!(o.insertions.len(), 1, "early {early}");
        assert_eq!(o.game.stats.removed_frames, 1_440, "early {early}");
        assert_eq!(o.game.aligner.stats().resyncs, 1);
        assert!(o.worst_frames < 1.5, "early {early}: {}", o.worst_frames);
        assert!(o.worst_step < 2.5 * SLOPE, "early {early}");
    }
}

#[test]
fn an_insertion_hidden_in_silence_is_dropped_from_the_silence() {
    // The game is digitally silent for ten minutes around the moment
    // Windows inserts its 30 ms: nothing can be seen in the audio.
    // The stamps give it away a few minutes later, and the frames are
    // dropped from the silence, where nobody hears it.
    let at = first_insertion(LIMIT - 10.0);
    let silent = zero_crossing(at - 48_000 * 60)..zero_crossing(at + 48_000 * 400);
    let o = simulate(1_900, -18.5, 0.0, 0.0, 100, &silent);
    assert_eq!(o.insertions.len(), 1);
    assert_eq!(o.game.stats.removed_frames, u64::from(INSERT_FRAMES));
    assert_eq!(o.game.stats.forced_skips, 0);
    assert_eq!(o.game.aligner.stats().resyncs, 1);
    // When the audio comes back it is where the endpoint has it.
    assert!(o.worst_frames < 1.5, "{} frames", o.worst_frames);
    assert!(o.worst_step < 2.5 * SLOPE, "step {}", o.worst_step);
}

#[test]
fn an_unseen_insertion_is_skipped_with_a_crossfade_if_no_silence_comes() {
    // The game is silent for two seconds, Windows inserts inside
    // them, and then the game plays without a pause. The stream is
    // 30 ms late from then on; once the stamps show it there is no
    // digital silence to drop the frames from, so after a wait they
    // are skipped with a crossfade.
    let at = first_insertion(LIMIT - 10.0);
    let silent = zero_crossing(at - 48_000)..zero_crossing(at + 48_000);
    let o = simulate(1_700, -18.5, 0.0, 0.0, 100, &silent);
    assert_eq!(o.insertions.len(), 1);
    assert_eq!(o.game.stats.forced_skips, 1);
    assert_eq!(
        o.game.aligner.stats().overlap_frames,
        u64::from(INSERT_FRAMES)
    );
    // Late by 30 ms in between...
    assert!(o.worst_frames > 1_000.0, "{}", o.worst_frames);
    // ...and back on the endpoint stream at the end.
    assert!(o.tail_frames < 1.5, "{} frames", o.tail_frames);
    // The skip is a crossfade, not a cut: no change larger than the
    // two triangles' slopes and the fade of their difference.
    assert!(
        o.worst_step < 1.0 / 480.0 + 3.0 * SLOPE,
        "step {}",
        o.worst_step
    );
}
