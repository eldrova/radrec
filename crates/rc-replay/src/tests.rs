use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rc_core::{Packet, SyncPoint, Track};

use super::*;

const VTS: u32 = 60_000;
const FRAME: i64 = 1_000;
const SR: u32 = 48_000;
const AFRAME: i64 = 1_024;
const DELAY: i64 = 1_024;

fn config(duration_s: u64, max_bytes: u64) -> ReplayConfig {
    ReplayConfig {
        video_timescale: VTS,
        audio_sample_rate: SR,
        audio_encoder_delay: 1_024,
        audio_preroll: 1_024,
        duration: Duration::from_secs(duration_s),
        max_bytes,
    }
}

fn payload(size: usize) -> Arc<[u8]> {
    Arc::from(vec![0u8; size])
}

fn video(frame: i64, gop: i64, data: &Arc<[u8]>) -> Packet {
    Packet {
        track: Track::Video,
        pts: frame * FRAME,
        dts: frame * FRAME,
        duration: 1_000,
        sync: if frame % gop == 0 {
            SyncPoint::Yes
        } else {
            SyncPoint::No
        },
        data: Arc::clone(data),
    }
}

fn audio(index: i64, data: &Arc<[u8]>) -> Packet {
    Packet {
        track: Track::Audio,
        pts: index * AFRAME,
        dts: index * AFRAME,
        duration: 1_024,
        sync: SyncPoint::Yes,
        data: Arc::clone(data),
    }
}

/// Pushes `seconds` of interleaved stream starting at `start_frame`, in
/// timeline order. Returns the next frame index and next audio index.
fn feed(
    buf: &ReplayBuffer,
    frames: std::ops::Range<i64>,
    gop: i64,
    next_audio: &mut i64,
    vdata: &Arc<[u8]>,
    adata: &Arc<[u8]>,
) {
    for f in frames {
        buf.push(video(f, gop, vdata));
        // Audio for the sound up to the end of this frame: its packets are
        // stamped `encoder_delay` samples later than the sound they carry.
        let frame_end_samples = (f + 1) * FRAME * i64::from(SR) / i64::from(VTS);
        while *next_audio * AFRAME < frame_end_samples + DELAY {
            buf.push(audio(*next_audio, adata));
            *next_audio += 1;
        }
    }
}

/// Checks every property a clip must have and returns its first key frame.
fn check_clip(clip: &ReplayClip, requested: Duration, held_from_pts: i64) -> i64 {
    let first = clip.video.first().unwrap();
    let last = clip.video.last().unwrap();
    assert!(first.is_sync(), "clip must start on a key frame");
    for pair in clip.video.windows(2) {
        assert_eq!(pair[1].pts - pair[0].pts, FRAME, "video must be contiguous");
    }
    let now = last.end_pts();
    let req_ticks = duration_to_ticks(requested, VTS);
    let cut = now - req_ticks;
    if held_from_pts <= cut {
        // Enough history: the clip starts at or before now - N, at the newest
        // such key frame.
        assert!(first.pts <= cut, "clip shorter than requested");
        let next_key = clip.video.iter().skip(1).find(|p| p.is_sync());
        if let Some(k) = next_key {
            assert!(
                k.pts > cut,
                "a later key frame was also at or before now - N"
            );
        }
    } else {
        assert_eq!(
            first.pts, held_from_pts,
            "clip must start at oldest key frame"
        );
    }

    if !clip.audio.is_empty() {
        for pair in clip.audio.windows(2) {
            assert_eq!(
                pair[1].pts - pair[0].pts,
                AFRAME,
                "audio must be contiguous"
            );
        }
        let a_first = clip.audio.first().unwrap();
        let a_last = clip.audio.last().unwrap();
        let start = first.pts * i64::from(SR) / i64::from(VTS);
        let need_from = start + DELAY - AFRAME;
        assert!(a_first.pts <= need_from && need_from < a_first.end_pts());
        let end = now * i64::from(SR) / i64::from(VTS) + DELAY;
        assert!(a_last.pts < end, "audio runs past the video");
        assert!(a_last.end_pts() >= end, "audio stops before the video ends");
    }
    first.pts
}

#[test]
fn empty_buffer_has_no_clip() {
    let buf = ReplayBuffer::new(&config(30, u64::MAX)).unwrap();
    assert!(matches!(buf.snapshot(), Err(Error::Empty)));
    assert_eq!(buf.stats().video_packets, 0);
}

#[test]
fn rejects_zero_timescale() {
    let mut cfg = config(30, u64::MAX);
    cfg.video_timescale = 0;
    assert!(matches!(
        ReplayBuffer::new(&cfg),
        Err(Error::InvalidConfig(_))
    ));
}

#[test]
fn drops_video_until_first_key_frame() {
    let buf = ReplayBuffer::new(&config(30, u64::MAX)).unwrap();
    let d = payload(10);
    for f in 1..60 {
        buf.push(video(f, 60, &d));
    }
    assert_eq!(buf.stats().video_packets, 0);
    assert_eq!(buf.stats().rejected_packets, 59);
    buf.push(video(60, 60, &d));
    buf.push(video(61, 60, &d));
    let clip = buf.snapshot().unwrap();
    assert_eq!(clip.video.len(), 2);
    assert!(clip.video[0].is_sync());
}

#[test]
fn rejects_packets_that_do_not_advance() {
    let buf = ReplayBuffer::new(&config(30, u64::MAX)).unwrap();
    let d = payload(10);
    buf.push(video(0, 60, &d));
    buf.push(video(1, 60, &d));
    buf.push(video(2, 60, &d));
    // Not key frames and not after the newest frame: dropped.
    buf.push(video(2, 60, &d));
    buf.push(video(1, 60, &d));
    buf.push(audio(3, &d));
    // Overlaps what is held: dropped.
    buf.push(audio(3, &d));
    buf.push(audio(2, &d));
    let stats = buf.stats();
    assert_eq!(stats.video_packets, 3);
    assert_eq!(stats.audio_packets, 1);
    assert_eq!(stats.rejected_packets, 4);
    assert_eq!(stats.discontinuities, 0);
    // The stream goes on as if nothing had happened.
    buf.push(video(3, 60, &d));
    buf.push(audio(4, &d));
    let stats = buf.stats();
    assert_eq!((stats.video_packets, stats.audio_packets), (4, 2));
}

// ---- Timeline breaks ---------------------------------------------------------

/// Packets in arrival order, as the pipeline delivers them: `frames` video
/// frames from timeline frame `base` (frame indexes listed in `holes` are
/// missing: the encoder dropped them), and the audio covering them, each
/// audio packet arriving `lag_ms` after the sound it carries. Nothing
/// arrives after the last video frame. No encoder delay (the real encoder).
fn arrival(base: i64, frames: i64, holes: &[i64], lag_ms: i64, d: &Arc<[u8]>) -> Vec<Packet> {
    let mut events: Vec<(i64, Packet)> = Vec::new();
    for f in base..base + frames {
        if holes.contains(&(f - base)) {
            continue;
        }
        let mut p = video(f, 120, d);
        // Key frames every two seconds from the start of this run.
        p.sync = if (f - base) % 120 == 0 {
            SyncPoint::Yes
        } else {
            SyncPoint::No
        };
        events.push(((f + 1) * 800, p));
    }
    let stop = (base + frames) * 800;
    let mut k = base * 800 / AFRAME - 2;
    loop {
        let arrives = (k + 1) * AFRAME + lag_ms * 48;
        if arrives > stop {
            break;
        }
        events.push((arrives, audio(k, d)));
        k += 1;
    }
    events.sort_by_key(|e| e.0);
    events.into_iter().map(|e| e.1).collect()
}

fn real_config(duration_s: u64) -> ReplayConfig {
    ReplayConfig {
        audio_encoder_delay: 0,
        ..config(duration_s, u64::MAX)
    }
}

fn push_all(buf: &ReplayBuffer, packets: Vec<Packet>) {
    for p in packets {
        buf.push(p);
    }
}

/// Every frame of the clip lies in `from..to` (timeline frames), starts on a
/// key frame, and the audio belongs to the same span.
fn assert_clip_within(clip: &ReplayClip, from: i64, to: i64) {
    assert!(clip.video[0].is_sync());
    for p in &clip.video {
        assert!(
            (from * FRAME..to * FRAME).contains(&p.pts),
            "video pts {} outside {from}..{to}",
            p.pts
        );
    }
    for p in &clip.audio {
        assert!(
            p.end_pts() > from * 800 - 2 * AFRAME && p.pts < to * 800,
            "audio pts {} outside frames {from}..{to}",
            p.pts
        );
    }
    for pair in clip.audio.windows(2) {
        assert_eq!(pair[1].pts - pair[0].pts, AFRAME, "audio is contiguous");
    }
}

/// The reviewer's scenario A: the pipeline is rebuilt, the application calls
/// `clear()` and the timestamps start again from zero.
#[test]
fn clear_forgets_the_timeline() {
    let buf = ReplayBuffer::new(&real_config(30)).unwrap();
    let d = payload(100);
    push_all(&buf, arrival(6000, 420, &[], 150, &d));
    assert_eq!(buf.stats().video_packets, 420);
    buf.clear();
    let s = buf.stats();
    assert_eq!(
        (s.video_packets, s.audio_packets, s.bytes_held()),
        (0, 0, 0)
    );
    assert!(matches!(buf.snapshot(), Err(Error::Empty)));
    assert_eq!(buf.ends(), ReplayEnds::default());

    push_all(&buf, arrival(0, 420, &[], 150, &d));
    let s = buf.stats();
    assert_eq!(s.rejected_packets, 0, "{s:?}");
    assert_eq!(s.discontinuities, 0, "clear() is not a break");
    assert_eq!(s.video_packets, 420);
    let clip = buf.snapshot().unwrap();
    assert_clip_within(&clip, 0, 420);
    assert_eq!(clip.video_duration(VTS), Duration::from_secs(7));
    assert!(!clip.audio.is_empty());
}

/// Scenario B: the same without `clear()`. The key frame that starts the new
/// timeline empties the buffer, whichever track restarts first.
#[test]
fn restart_empties_the_buffer_at_the_key_frame() {
    let d = payload(100);
    // Audio 150 ms behind (video restarts first) and audio ahead of the
    // video by 100 ms (audio restarts first).
    for lag in [150, -100] {
        let buf = ReplayBuffer::new(&real_config(30)).unwrap();
        push_all(&buf, arrival(6000, 420, &[], 150, &d));
        let mut restarted = arrival(0, 420, &[], lag, &d);
        // The first audio of a new run cannot arrive before the run starts.
        restarted.retain(|p| p.track == Track::Video || p.pts >= 0);
        if lag < 0 {
            assert_eq!(restarted[0].track, Track::Audio);
        }
        push_all(&buf, restarted);
        let s = buf.stats();
        assert_eq!(s.discontinuities, 1, "lag {lag}: {s:?}");
        assert_eq!(s.rejected_packets, 0, "lag {lag}: {s:?}");
        assert_eq!(s.video_packets, 420, "lag {lag}");
        let clip = buf.snapshot().unwrap();
        assert_clip_within(&clip, 0, 420);
        assert_eq!(clip.video_duration(VTS), Duration::from_secs(7));
        assert_eq!(clip.audio[0].pts, 0, "lag {lag}: audio from the restart on");
        // A clip of everything held does not reach across the break either.
        let all = buf.snapshot_last(Duration::from_secs(3600)).unwrap();
        assert_clip_within(&all, 0, 420);
    }
}

/// The restart is seen on the video first and audio of the old timeline is
/// still in flight: when the new audio arrives only the stale audio goes.
#[test]
fn stale_audio_after_a_restart_does_not_cost_the_video() {
    let buf = ReplayBuffer::new(&real_config(5)).unwrap();
    let d = payload(100);
    push_all(&buf, arrival(6000, 420, &[], 150, &d));
    let new = arrival(0, 300, &[], 150, &d);
    let (new_video, new_audio): (Vec<_>, Vec<_>) =
        new.into_iter().partition(|p| p.track == Track::Video);
    for p in &new_video[..30] {
        buf.push(p.clone());
    }
    // Old-timeline audio trickles in after the video restarted.
    let stale = 6420 * 800 / AFRAME;
    buf.push(audio(stale, &d));
    buf.push(audio(stale + 1, &d));
    for p in new_audio {
        buf.push(p);
    }
    for p in &new_video[30..] {
        buf.push(p.clone());
    }
    let s = buf.stats();
    assert_eq!(s.video_packets, 300, "{s:?}");
    assert_eq!(s.discontinuities, 2, "{s:?}");
    let clip = buf.snapshot().unwrap();
    assert_clip_within(&clip, 0, 300);
    assert!(!clip.audio.is_empty());
}

/// Scenario C: the timestamps jump ten minutes forward. The clip must not
/// contain a ten-minute frozen frame.
#[test]
fn forward_jump_empties_the_buffer() {
    let buf = ReplayBuffer::new(&real_config(5)).unwrap();
    let d = payload(100);
    push_all(&buf, arrival(6000, 420, &[], 150, &d));
    push_all(&buf, arrival(6000 + 36_000, 130, &[], 150, &d));
    let s = buf.stats();
    assert_eq!(s.discontinuities, 1, "{s:?}");
    assert_eq!(s.video_packets, 130);
    let clip = buf.snapshot_last(Duration::from_secs(3600)).unwrap();
    assert_clip_within(&clip, 42_000, 42_130);
    // 130 frames, not ten minutes.
    assert_eq!(
        clip.video_duration(VTS),
        Duration::from_nanos(2_166_666_666)
    );
    for pair in clip.video.windows(2) {
        assert_eq!(pair[1].pts - pair[0].pts, FRAME);
    }
}

/// A jump that lands in the middle of a group of pictures: the video starts
/// again at the next key frame.
#[test]
fn forward_jump_onto_a_delta_frame_waits_for_a_key_frame() {
    let buf = ReplayBuffer::new(&real_config(5)).unwrap();
    let d = payload(100);
    push_all(&buf, arrival(0, 300, &[], 150, &d));
    let mut after: Vec<Packet> = arrival(36_000, 300, &[], 150, &d);
    // Lose the key frame that starts the new run.
    after.retain(|p| !(p.track == Track::Video && p.pts == 36_000 * FRAME));
    push_all(&buf, after);
    let s = buf.stats();
    assert_eq!(s.discontinuities, 1, "{s:?}");
    assert_eq!(s.video_packets, 180, "from the key frame two seconds in");
    assert_eq!(s.rejected_packets, 119);
    let clip = buf.snapshot().unwrap();
    assert_clip_within(&clip, 36_120, 36_300);
}

/// Scenario D, and the limit: a missing frame or a stall up to `MAX_GAP` is
/// one timeline and stays in the clip as a longer frame; more is a break.
#[test]
fn holes_up_to_the_limit_are_kept() {
    let d = payload(100);
    let buf = ReplayBuffer::new(&real_config(30)).unwrap();
    push_all(&buf, arrival(6000, 420, &[200], 150, &d));
    let s = buf.stats();
    assert_eq!((s.discontinuities, s.rejected_packets), (0, 0));
    let clip = buf.snapshot().unwrap();
    assert_eq!(clip.video.len(), 419);
    let gaps: Vec<i64> = clip
        .video
        .windows(2)
        .map(|w| w[1].pts - w[0].pts)
        .filter(|g| *g != FRAME)
        .collect();
    assert_eq!(gaps, [2 * FRAME]);
    assert_eq!(clip.video_duration(VTS), Duration::from_secs(7));

    let limit = i64::try_from(MAX_GAP.as_millis()).unwrap() * i64::from(VTS) / 1000;
    for (step, breaks) in [(limit, 0), (limit + 1, 1)] {
        let buf = ReplayBuffer::new(&real_config(30)).unwrap();
        for f in 0..120 {
            buf.push(video(f, 60, &d));
        }
        let mut next = video(120, 60, &d);
        next.pts = 119 * FRAME + step;
        buf.push(next);
        let s = buf.stats();
        assert_eq!(s.discontinuities, breaks, "step {step}");
        assert_eq!(s.video_packets, if breaks == 0 { 121 } else { 1 });
    }
}

/// Video dropped while waiting for a key frame still advances the timeline,
/// so a long group of pictures after a byte-cap discard is not mistaken for
/// a jump (which would throw the audio away too).
#[test]
fn waiting_for_a_key_frame_is_not_a_jump() {
    let buf = ReplayBuffer::new(&config(600, 50_000)).unwrap();
    let (vd, ad) = (payload(1_000), payload(10));
    let mut next_audio = 0;
    // Key frames every 15 s (900 frames of 1 kB): far over the cap.
    feed(&buf, 0..930, 900, &mut next_audio, &vd, &ad);
    let s = buf.stats();
    assert_eq!(s.discontinuities, 0, "{s:?}");
    assert_eq!(s.video_packets, 30, "{s:?}");
    // The audio for the first frame kept arrived before its key frame: a
    // false break at the key frame would have thrown it away.
    let clip = buf.snapshot().unwrap();
    assert_eq!(
        check_clip(&clip, Duration::from_secs(600), 900 * FRAME),
        900 * FRAME
    );
}

// ---- Ending a clip at a chosen instant -----------------------------------------

/// Audio runs 150 ms behind the video. At the instant the key is pressed the
/// audio stops short; once the caller has waited for `ends()` to pass the
/// instant, `snapshot_until` ends both tracks exactly there.
#[test]
fn snapshot_until_ends_both_tracks_at_the_instant() {
    let buf = ReplayBuffer::new(&real_config(4)).unwrap();
    let d = payload(100);
    let all = arrival(6000, 480, &[], 150, &d);
    // The key is pressed when frame 6419 has just arrived: the clip is to
    // end with that frame, at 107.0 s.
    let press = all
        .iter()
        .position(|p| p.track == Track::Video && p.pts == 6419 * FRAME)
        .unwrap();
    let instant = 6420 * FRAME;
    let audio_instant = 6420 * 800;
    for p in &all[..=press] {
        buf.push(p.clone());
    }

    // Snapshot at once: the reviewer's finding. Audio is about 160 ms short.
    let ends = buf.ends();
    assert_eq!(ends.video, Some(instant));
    assert!(!ends.reached(instant, audio_instant));
    let early = buf.snapshot().unwrap();
    let short = audio_instant - early.audio.last().unwrap().end_pts();
    assert!((7_000..9_000).contains(&short), "audio short by {short}");

    // The caller waits; packets keep arriving.
    let mut waited = 0;
    for p in &all[press + 1..] {
        if buf.ends().reached(instant, audio_instant) {
            break;
        }
        buf.push(p.clone());
        waited += 1;
    }
    assert!(buf.ends().reached(instant, audio_instant));
    assert!(waited > 10 && waited < 30, "waited for {waited} packets");
    assert!(
        buf.ends().video.unwrap() > instant,
        "video went on meanwhile"
    );

    let clip = buf.snapshot_until(Duration::from_secs(4), instant).unwrap();
    let last = clip.video.last().unwrap();
    assert_eq!(last.end_pts(), instant, "video ends at the instant");
    assert!(clip.video[0].is_sync());
    // 4 s back from 107 s is frame 6180; the key frame at or before it is
    // 6120 (key frames every 120 frames from 6000).
    assert_eq!(clip.video[0].pts, 6120 * FRAME);
    assert_eq!(clip.video.len(), 300);
    // Audio: exactly the packets that overlap [start - pre-roll, instant).
    let a_last = clip.audio.last().unwrap();
    assert!(a_last.pts < audio_instant && a_last.end_pts() >= audio_instant);
    let a_first = clip.audio.first().unwrap();
    let start = 6120 * 800 - AFRAME;
    assert!(a_first.pts <= start && start < a_first.end_pts());
    for pair in clip.audio.windows(2) {
        assert_eq!(pair[1].pts - pair[0].pts, AFRAME);
    }
    // The plain snapshot now reaches past the instant; the trimmed one is a
    // prefix of it on both tracks.
    let full = buf.snapshot().unwrap();
    assert!(full.video.last().unwrap().pts > last.pts);

    // An instant inside a frame keeps that frame; one before everything
    // held is an error; one in the future is the plain snapshot.
    let mid = buf
        .snapshot_until(Duration::from_secs(4), instant - 1)
        .unwrap();
    assert_eq!(mid.video.last().unwrap().end_pts(), instant);
    let mid = buf
        .snapshot_until(Duration::from_secs(4), instant + 1)
        .unwrap();
    assert_eq!(mid.video.last().unwrap().pts, instant);
    assert!(matches!(
        buf.snapshot_until(Duration::from_secs(4), 0),
        Err(Error::Empty)
    ));
    let future = buf
        .snapshot_until(Duration::from_secs(4), i64::MAX)
        .unwrap();
    assert_eq!(future.video.len(), full.video.len());
    assert_eq!(future.audio.len(), full.audio.len());
    // A zero-length request still yields the last group of pictures.
    let tail = buf.snapshot_until(Duration::ZERO, instant).unwrap();
    assert_eq!(tail.video[0].pts, 6360 * FRAME);
    assert_eq!(tail.video.last().unwrap().end_pts(), instant);
}

// ---- Logging -----------------------------------------------------------------

#[test]
fn log_limiter_lets_one_message_through_per_interval() {
    let limiter = LogLimiter::default();
    let created = Instant::now();
    assert_eq!(limiter.pass(created), Some(0));
    for _ in 0..1000 {
        assert_eq!(limiter.pass(created), None);
    }
    // After the interval the next message reports what was left out.
    let earlier = created
        .checked_sub(Duration::from_millis(LOG_INTERVAL_MS + 50))
        .unwrap();
    assert_eq!(limiter.pass(earlier), Some(1000));
    assert_eq!(limiter.pass(earlier), None);
}

/// A flood of unusable packets costs no more than usable ones: nothing is
/// formatted or written per packet (a subscriber is not even installed
/// here; the point is the bound on calls into the logger, checked above,
/// and that the buffer keeps working).
#[test]
fn flood_of_rejected_packets_leaves_the_buffer_intact() {
    let buf = ReplayBuffer::new(&real_config(5)).unwrap();
    let d = payload(100);
    push_all(&buf, arrival(6000, 420, &[], 150, &d));
    let before = buf.stats();
    let mut stale = video(6001, 120, &d);
    stale.sync = SyncPoint::No;
    for _ in 0..100_000 {
        buf.push(stale.clone());
    }
    let after = buf.stats();
    assert_eq!(after.rejected_packets, before.rejected_packets + 100_000);
    assert_eq!(after.video_packets, before.video_packets);
    assert_eq!(after.discontinuities, 0);
    assert!(buf.snapshot().is_ok());
}

#[test]
fn eviction_keeps_duration_plus_one_gop_and_starts_on_key_frame() {
    let gop = 120; // 2 s
    let buf = ReplayBuffer::new(&config(10, u64::MAX)).unwrap();
    let (vd, ad) = (payload(1000), payload(100));
    let mut next_audio = 0;
    // Push 60 s and check the bounds after every frame.
    for f in 0..3600 {
        feed(&buf, f..f + 1, gop, &mut next_audio, &vd, &ad);
        let s = buf.stats();
        assert!(s.duration_held <= Duration::from_millis(12_000), "{s:?}");
        if f >= 600 {
            assert!(s.duration_held >= Duration::from_secs(10), "{s:?}");
        }
        assert_eq!(
            s.video_bytes,
            1000 * u64::try_from(s.video_packets).unwrap()
        );
    }
    let clip = buf.snapshot().unwrap();
    let oldest = clip.video[0].pts;
    check_clip(&clip, Duration::from_secs(10), oldest);
    // Retained audio does not grow without bound either.
    let s = buf.stats();
    assert!(s.audio_packets < 47 * 13, "{s:?}");
}

#[test]
fn clip_start_rule_for_many_durations_and_cut_points() {
    // Irregular key frame spacing: 90 frames (1.5 s).
    let gop = 90;
    let buf = ReplayBuffer::new(&config(60, u64::MAX)).unwrap();
    let (vd, ad) = (payload(10), payload(10));
    let mut next_audio = 0;
    let mut frame = 0;
    for step in [37, 211, 600, 1, 89, 90, 91, 1234] {
        feed(&buf, frame..frame + step, gop, &mut next_audio, &vd, &ad);
        frame += step;
        let held_from = buf.snapshot_last(Duration::from_secs(3600)).unwrap().video[0].pts;
        for secs in [0.0, 0.5, 1.0, 1.49, 1.5, 3.0, 15.0, 30.0, 59.9, 60.0, 120.0] {
            let req = Duration::from_secs_f64(secs);
            let clip = buf.snapshot_last(req).unwrap();
            check_clip(&clip, req, held_from);
        }
    }
}

#[test]
fn audio_covers_start_after_encoder_delay_and_preroll() {
    let buf = ReplayBuffer::new(&config(5, u64::MAX)).unwrap();
    let (vd, ad) = (payload(10), payload(10));
    let mut next_audio = 0;
    feed(&buf, 0..1000, 60, &mut next_audio, &vd, &ad);
    let clip = buf.snapshot().unwrap();
    // now = 1000 frames = 16.667 s, cut = 11.667 s, key frames every second,
    // so the clip starts at frame 660 (11 s = sample 528 000).
    assert_eq!(clip.video[0].pts, 660 * FRAME);
    // Needed decoded position: 528 000 + 1024 delay - 1024 pre-roll.
    // Packet 515 covers [527 360, 528 384).
    assert_eq!(clip.audio[0].pts, 515 * AFRAME);
    // End: 1000 frames = 800 000 samples, + delay = 801 024: last packet
    // starting before it is 782 (800 768).
    assert_eq!(clip.audio.last().unwrap().pts, 782 * AFRAME);
}

#[test]
fn snapshot_shares_payloads() {
    let buf = ReplayBuffer::new(&config(5, u64::MAX)).unwrap();
    let (vd, ad) = (payload(10), payload(10));
    let mut next_audio = 0;
    feed(&buf, 0..120, 60, &mut next_audio, &vd, &ad);
    let clip = buf.snapshot().unwrap();
    assert!(clip.video.iter().all(|p| Arc::ptr_eq(&p.data, &vd)));
    assert!(clip.audio.iter().all(|p| Arc::ptr_eq(&p.data, &ad)));
}

#[test]
fn duration_changes_while_running() {
    let gop = 60;
    let buf = ReplayBuffer::new(&config(30, u64::MAX)).unwrap();
    let (vd, ad) = (payload(10), payload(10));
    let mut next_audio = 0;
    feed(&buf, 0..60 * 40, gop, &mut next_audio, &vd, &ad);
    assert!(buf.stats().duration_held >= Duration::from_secs(30));

    // Shrinking evicts immediately.
    buf.set_duration(Duration::from_secs(15));
    let s = buf.stats();
    assert!(s.duration_held >= Duration::from_secs(15));
    assert!(s.duration_held <= Duration::from_secs(16), "{s:?}");
    assert_eq!(s.duration_setting, Duration::from_secs(15));
    let clip = buf.snapshot().unwrap();
    check_clip(&clip, Duration::from_secs(15), clip.video[0].pts);

    // Growing: history that was evicted is gone, so the clip starts at the
    // oldest key frame until enough new packets arrive.
    buf.set_duration(Duration::from_secs(600));
    let clip = buf.snapshot().unwrap();
    let held_from = clip.video[0].pts;
    check_clip(&clip, Duration::from_secs(600), held_from);
    feed(&buf, 60 * 40..60 * 700, gop, &mut next_audio, &vd, &ad);
    let s = buf.stats();
    assert!(s.duration_held >= Duration::from_secs(600), "{s:?}");
    assert!(s.duration_held <= Duration::from_secs(601), "{s:?}");
    let clip = buf.snapshot().unwrap();
    assert!(clip.video_duration(VTS) >= Duration::from_secs(600));
}

#[test]
fn byte_cap_evicts_whole_gops() {
    let gop = 60;
    // 1 MB frames, 60 MB per GOP; cap at 200 MB: at most three GOPs fit.
    let cap = 200_000_000;
    let buf = ReplayBuffer::new(&config(600, cap)).unwrap();
    let (vd, ad) = (payload(1_000_000), payload(500));
    let mut next_audio = 0;
    for f in 0..60 * 20 {
        feed(&buf, f..f + 1, gop, &mut next_audio, &vd, &ad);
        let s = buf.stats();
        assert!(s.bytes_held() <= cap, "{s:?}");
    }
    let clip = buf.snapshot().unwrap();
    assert!(clip.video[0].is_sync());
    let s = buf.stats();
    assert!(s.duration_held >= Duration::from_secs(2), "{s:?}");
    assert!(s.duration_held <= Duration::from_secs(4), "{s:?}");
    check_clip(&clip, Duration::from_secs(600), clip.video[0].pts);

    // Lowering the cap applies at once.
    buf.set_max_bytes(70_000_000);
    let s = buf.stats();
    assert!(s.bytes_held() <= 70_000_000);
    assert!(buf.snapshot().unwrap().video[0].is_sync());
}

#[test]
fn byte_cap_smaller_than_one_gop_restarts_at_next_key_frame() {
    let buf = ReplayBuffer::new(&config(600, 50_000)).unwrap();
    let (vd, ad) = (payload(1_000), payload(10));
    let mut next_audio = 0;
    // GOP of 60 frames = 60 kB > cap.
    feed(&buf, 0..59, 60, &mut next_audio, &vd, &ad);
    let s = buf.stats();
    assert!(s.bytes_held() <= 50_000);
    feed(&buf, 59..70, 60, &mut next_audio, &vd, &ad);
    let clip = buf.snapshot().unwrap();
    assert_eq!(clip.video[0].pts, 60 * FRAME);
    assert!(clip.video[0].is_sync());
}

#[test]
fn two_snapshots_in_quick_succession_and_buffer_keeps_running() {
    let buf = ReplayBuffer::new(&config(10, u64::MAX)).unwrap();
    let (vd, ad) = (payload(10), payload(10));
    let mut next_audio = 0;
    feed(&buf, 0..1200, 60, &mut next_audio, &vd, &ad);
    let a = buf.snapshot().unwrap();
    let b = buf.snapshot().unwrap();
    assert_eq!(a.video.len(), b.video.len());
    assert_eq!(a.audio.len(), b.audio.len());
    feed(&buf, 1200..1260, 60, &mut next_audio, &vd, &ad);
    let c = buf.snapshot().unwrap();
    assert_eq!(c.video.last().unwrap().pts, 1259 * FRAME);
    assert_eq!(a.video.last().unwrap().pts, 1199 * FRAME);
}

/// Realistic packet rates (60 video + 46.875 audio packets per second, 20
/// Mbit/s-sized frames sharing one payload) from two producer threads, with a
/// third thread taking snapshots and checking them, far faster than real
/// time.
#[test]
fn stress_concurrent_pushes_and_snapshots() {
    let seconds: i64 = 3_600; // one hour of stream
    let buf = Arc::new(ReplayBuffer::new(&config(600, 8_000_000_000)).unwrap());
    let vd = payload(41_666); // 20 Mbit/s at 60 fps
    let ad = payload(500);
    let video_progress = Arc::new(AtomicI64::new(0));
    let done = Arc::new(AtomicBool::new(false));

    let started = Instant::now();
    let vthread = {
        let (buf, vd, progress) = (
            Arc::clone(&buf),
            Arc::clone(&vd),
            Arc::clone(&video_progress),
        );
        thread::spawn(move || {
            let mut worst = Duration::ZERO;
            for f in 0..seconds * 60 {
                let p = video(f, 90, &vd);
                let t = Instant::now();
                buf.push(p);
                worst = worst.max(t.elapsed());
                progress.store(f, Ordering::Release);
            }
            worst
        })
    };
    let athread = {
        let (buf, ad, progress) = (
            Arc::clone(&buf),
            Arc::clone(&ad),
            Arc::clone(&video_progress),
        );
        thread::spawn(move || {
            let total = (seconds * i64::from(SR) + DELAY) / AFRAME + 1;
            for k in 0..total {
                // Stay within ~0.5 s of the video thread, like the real pipeline.
                let frame_of_audio = k * AFRAME * 60 / i64::from(SR);
                while frame_of_audio > progress.load(Ordering::Acquire) + 30 {
                    thread::yield_now();
                }
                buf.push(audio(k, &ad));
            }
        })
    };
    let sthread = {
        let (buf, done) = (Arc::clone(&buf), Arc::clone(&done));
        thread::spawn(move || {
            let mut count = 0u32;
            let mut longest = Duration::ZERO;
            while !done.load(Ordering::Acquire) {
                let t = Instant::now();
                let Ok(clip) = buf.snapshot() else {
                    continue;
                };
                longest = longest.max(t.elapsed());
                let first = clip.video[0].pts;
                assert!(clip.video[0].is_sync());
                for pair in clip.video.windows(2) {
                    assert_eq!(pair[1].pts - pair[0].pts, FRAME);
                }
                for pair in clip.audio.windows(2) {
                    assert_eq!(pair[1].pts - pair[0].pts, AFRAME);
                }
                if let Some(a) = clip.audio.first() {
                    let need = first * i64::from(SR) / i64::from(VTS);
                    assert!(a.end_pts() > need, "audio starts after the video");
                }
                count += 1;
            }
            (count, longest)
        })
    };
    let worst_push = vthread.join().unwrap();
    athread.join().unwrap();
    done.store(true, Ordering::Release);
    let (snapshots, longest_snapshot) = sthread.join().unwrap();
    let elapsed = started.elapsed();

    let s = buf.stats();
    let clip = buf.snapshot().unwrap();
    check_clip(&clip, Duration::from_secs(600), clip.video[0].pts);
    assert!(s.duration_held >= Duration::from_secs(600));
    assert!(s.duration_held <= Duration::from_secs(602));
    println!(
        "stress: {seconds} s of stream in {elapsed:?} ({:.0}x real time), {snapshots} snapshots, \
         worst push {worst_push:?}, longest snapshot {longest_snapshot:?}, final {s:?}",
        3600.0 / elapsed.as_secs_f64()
    );
    assert!(snapshots > 0);
}
