//! A WASAPI sine/click renderer used by the test tools (`tone_player`,
//! `audio_probe --self-tone`). It renders on the default render endpoint in
//! shared mode and reports, for every click, the QPC time at which the
//! click's frame was at the device according to `IAudioClock`.

use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient,
    IAudioClock, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX,
    eConsole, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::System::Threading::WaitForSingleObject;

use rc_audio::sys::{ComGuard, MmcssGuard, create_event};

const RATE: u32 = 48_000;

/// What to play.
#[derive(Debug, Clone, Copy)]
pub struct ToneConfig {
    pub freq: f64,
    /// Sine amplitude in dBFS.
    pub db: f64,
    pub seconds: f64,
    /// Seconds after start of the first click, and the click period.
    pub clicks: Option<(f64, f64)>,
    /// Click amplitude in dBFS (a single-sample impulse on both channels).
    pub click_db: f64,
    /// White noise (peak `db`) instead of a sine.
    pub noise: bool,
    /// White noise at this peak level (dBFS) added to the sine.
    pub noise_db: Option<f64>,
    /// Seconds of digital silence before the sound starts (the stream is
    /// open and running all the while). Clicks before that are skipped.
    pub silent_for: f64,
}

/// A click that has been played.
#[derive(Debug, Clone, Copy)]
pub struct Click {
    pub frame: u64,
    /// QPC time (100 ns) at which the click frame was played.
    pub qpc: i64,
}

fn db_to_amp(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

/// Plays `cfg` until done or `stop` is set, calling `on_click` for each
/// click once it has been played.
pub fn play(
    cfg: ToneConfig,
    stop: &AtomicBool,
    mut on_click: impl FnMut(Click),
) -> Result<(), Box<dyn Error>> {
    let _com = ComGuard::new()?;
    // Without MMCSS the render thread underflows when the machine is busy
    // (observed while compiling), which puts dropouts into the test tone.
    let _mmcss = MmcssGuard::register();
    // SAFETY: COM is initialised on this thread; plain activation calls.
    let (client, render, clock, clock_freq) = unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let mix = client.GetMixFormat()?;
        if !mix.is_null() {
            let m = mix.read_unaligned();
            let (rate, ch, bits) = (m.nSamplesPerSec, m.nChannels, m.wBitsPerSample);
            eprintln!("device mix format: {rate} Hz, {ch} ch, {bits} bit");
            windows::Win32::System::Com::CoTaskMemFree(Some(mix.cast_const().cast()));
        }
        let format = WAVEFORMATEX {
            wFormatTag: 3,
            nChannels: 2,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            2_000_000,
            0,
            &raw const format,
            None,
        )?;
        let render: IAudioRenderClient = client.GetService()?;
        let clock: IAudioClock = client.GetService()?;
        let freq = clock.GetFrequency()?;
        (client, render, clock, freq)
    };
    let event = create_event()?;
    // SAFETY: the event outlives the client's use of it (client is stopped
    // before return, and `event` is dropped after).
    unsafe { client.SetEventHandle(*event)? };
    // SAFETY: plain COM call.
    let buffer_frames = unsafe { client.GetBufferSize()? };

    let amp = db_to_amp(cfg.db);
    let click_amp = db_to_amp(cfg.click_db);
    let rate = f64::from(RATE);
    let total = (cfg.seconds * rate).round();
    let fade = 0.010 * rate;
    let onset = cfg.silent_for * rate;
    let mut clicks: Vec<u64> = Vec::new();
    if let Some((first, period)) = cfg.clicks {
        let mut t = first;
        while t < cfg.seconds - 0.05 {
            if t >= cfg.silent_for {
                clicks.push(to_u64((t * rate).round()));
            }
            t += period;
        }
    }
    let mut reported = 0usize;
    let mut frame: u64 = 0;
    let total_frames = to_u64(total);
    let w = 2.0 * std::f64::consts::PI * cfg.freq / rate;
    let mut started = false;
    let mut seed = 0x1234_5678u32 ^ std::process::id();

    loop {
        if stop.load(Ordering::Relaxed) || frame >= total_frames {
            break;
        }
        // SAFETY: plain COM calls; the buffer returned by GetBuffer is
        // valid for `n` frames of 2 x f32 until ReleaseBuffer and is only
        // written through `out`.
        unsafe {
            let padding = client.GetCurrentPadding()?;
            let n = buffer_frames.saturating_sub(padding);
            if n > 0 {
                let p = render.GetBuffer(n)?;
                let len = usize::try_from(n)? * 2;
                let out = std::slice::from_raw_parts_mut(p.cast::<f32>(), len);
                for o in out.as_chunks_mut::<2>().0 {
                    let f = to_f64(frame);
                    let env = ((f - onset) / fade).min((total - f) / fade).clamp(0.0, 1.0);
                    let mut s = if frame < total_frames {
                        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        let white = f64::from(seed >> 8) / f64::from(1u32 << 23) - 1.0;
                        let wave = if cfg.noise { white } else { (w * f).sin() };
                        let layer = cfg.noise_db.map_or(0.0, |d| db_to_amp(d) * white);
                        env * (amp * wave + layer)
                    } else {
                        0.0
                    };
                    if clicks.binary_search(&frame).is_ok() {
                        s += click_amp;
                    }
                    #[expect(clippy::cast_possible_truncation, reason = "audio sample")]
                    let s = s as f32;
                    *o = [s, s];
                    frame += 1;
                }
                render.ReleaseBuffer(n, 0)?;
            }
            if !started {
                client.Start()?;
                started = true;
            }
            let _ = WaitForSingleObject(*event, 200);
            report_clicks(&clock, clock_freq, &clicks, &mut reported, &mut on_click)?;
        }
    }
    // Let the buffer play out, then report the remaining clicks.
    // SAFETY: plain COM calls.
    unsafe {
        while client.GetCurrentPadding()? > 0 && !stop.load(Ordering::Relaxed) {
            let _ = WaitForSingleObject(*event, 200);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        report_clicks(&clock, clock_freq, &clicks, &mut reported, &mut on_click)?;
        client.Stop()?;
    }
    Ok(())
}

/// Reports every click whose frame the device clock has passed.
///
/// # Safety
/// `clock` must be a valid `IAudioClock`.
// SAFETY: callers must pass a live clock obtained from a started client;
// the body only calls GetPosition on it.
unsafe fn report_clicks(
    clock: &IAudioClock,
    clock_freq: u64,
    clicks: &[u64],
    reported: &mut usize,
    on_click: &mut impl FnMut(Click),
) -> Result<(), Box<dyn Error>> {
    let mut pos = 0u64;
    let mut qpc = 0u64;
    // SAFETY: out-pointers are live locals.
    unsafe { clock.GetPosition(&mut pos, Some(&mut qpc))? };
    let pos_frames = to_f64(pos) * f64::from(RATE) / to_f64(clock_freq);
    while let Some(&c) = clicks.get(*reported) {
        if to_f64(c) >= pos_frames {
            break;
        }
        let dt = (to_f64(c) - pos_frames) / f64::from(RATE) * 1e7;
        #[expect(
            clippy::cast_possible_truncation,
            reason = "click offset is a few seconds of 100 ns ticks, far inside i64"
        )]
        let t = i64::try_from(qpc)? + dt.round() as i64;
        on_click(Click { frame: c, qpc: t });
        *reported += 1;
    }
    Ok(())
}

fn to_f64(v: u64) -> f64 {
    #[expect(clippy::cast_precision_loss, reason = "frame counts are small")]
    let f = v as f64;
    f
}

fn to_u64(v: f64) -> u64 {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "non-negative frame counts"
    )]
    let u = v.max(0.0) as u64;
    u
}
