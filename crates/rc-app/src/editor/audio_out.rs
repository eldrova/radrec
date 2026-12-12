//! Sound output for playback: a shared-mode WASAPI stream on the default output device, fed by
//! polling. Its play position is the playback clock, so picture and sound stay together.
#![expect(unsafe_code, reason = "WASAPI render client and audio clock FFI")]

use std::collections::VecDeque;
use std::time::Duration;

use anyhow::Context as _;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioClock, IAudioRenderClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};

use super::mf::{AUDIO_CHANNELS, AUDIO_RATE, AudioReader};

/// `WAVE_FORMAT_IEEE_FLOAT`.
const FLOAT_FORMAT: u16 = 3;
/// Length of the device buffer: enough to ride out a slow picture decode between fills.
const BUFFER_HNS: i64 = 2_000_000;
const CHANNELS: usize = AUDIO_CHANNELS as usize;

/// Whether the sound is heard. The stream runs either way: it is the clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sound {
    On,
    Muted,
}

struct Output {
    client: IAudioClient,
    render: IAudioRenderClient,
    clock: IAudioClock,
    buffer_frames: u32,
    frequency: u64,
}

impl Output {
    fn open() -> anyhow::Result<Self> {
        let block = AUDIO_CHANNELS * 4;
        let format = WAVEFORMATEX {
            wFormatTag: FLOAT_FORMAT,
            nChannels: AUDIO_CHANNELS,
            nSamplesPerSec: AUDIO_RATE,
            nAvgBytesPerSec: AUDIO_RATE * u32::from(block),
            nBlockAlign: block,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        // SAFETY: plain COM calls on the calling thread (COM is initialised by its MfThread);
        // `format` outlives the Initialize call.
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .context("no sound output device")?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    BUFFER_HNS,
                    0,
                    &raw const format,
                    None,
                )
                .context("IAudioClient::Initialize")?;
            let buffer_frames = client.GetBufferSize()?;
            let render: IAudioRenderClient = client.GetService()?;
            let clock: IAudioClock = client.GetService()?;
            let frequency = clock.GetFrequency()?.max(1);
            Ok(Self {
                client,
                render,
                clock,
                buffer_frames,
                frequency,
            })
        }
    }

    fn free_frames(&self) -> anyhow::Result<usize> {
        // SAFETY: plain call on the initialised client.
        let padding = unsafe { self.client.GetCurrentPadding() }?;
        Ok(usize::try_from(self.buffer_frames.saturating_sub(padding))?)
    }

    /// Writes `frames` frames: from `queue` (removed from it) or silence where it runs short.
    fn write(&self, frames: usize, queue: &mut VecDeque<f32>, sound: Sound) -> anyhow::Result<()> {
        if frames == 0 {
            return Ok(());
        }
        let count = u32::try_from(frames)?;
        // SAFETY: GetBuffer returns room for `frames` frames of the stream's format
        // (`CHANNELS` f32 each); it is written in full below and released with the same count.
        unsafe {
            let data = self.render.GetBuffer(count)?;
            let out = std::slice::from_raw_parts_mut(data.cast::<f32>(), frames * CHANNELS);
            for sample in out.iter_mut() {
                *sample = queue.pop_front().unwrap_or(0.0);
            }
            let flags = match sound {
                Sound::On => 0,
                Sound::Muted => u32::try_from(AUDCLNT_BUFFERFLAGS_SILENT.0)?,
            };
            self.render.ReleaseBuffer(count, flags)?;
        }
        Ok(())
    }

    fn played(&self) -> anyhow::Result<Duration> {
        let mut position = 0u64;
        // SAFETY: the out pointer is a live local.
        unsafe { self.clock.GetPosition(&raw mut position, None) }?;
        let nanos = u128::from(position) * 1_000_000_000 / u128::from(self.frequency);
        Ok(Duration::from_nanos(
            u64::try_from(nanos).unwrap_or(u64::MAX),
        ))
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        // SAFETY: stopping a stream that may or may not be running is harmless.
        let _ = unsafe { self.client.Stop() };
    }
}

/// Plays the file's sound from a given time and tells how far it got.
pub struct Playback {
    reader: AudioReader,
    output: Output,
    queue: VecDeque<f32>,
    block: Vec<f32>,
    /// Samples still to drop from the front of the decoded sound (before the start time).
    skip: usize,
    ended: bool,
    sound: Sound,
}

impl std::fmt::Debug for Playback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Playback")
            .field("queued", &self.queue.len())
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

impl Playback {
    /// Starts the sound at `start` (filled and running when this returns).
    pub fn start(reader: AudioReader, start: Duration, sound: Sound) -> anyhow::Result<Self> {
        reader.seek(start)?;
        let mut this = Self {
            reader,
            output: Output::open()?,
            queue: VecDeque::new(),
            block: Vec::new(),
            skip: 0,
            ended: false,
            sound,
        };
        // The first block starts at or before `start`: drop what lies before it.
        this.block.clear();
        match this.reader.next(&mut this.block)? {
            Some(t) => {
                let early = start.saturating_sub(t);
                let frames = early.as_nanos() * u128::from(AUDIO_RATE) / 1_000_000_000;
                this.skip = usize::try_from(frames)?.saturating_mul(CHANNELS);
                this.take_block();
            }
            None => this.ended = true,
        }
        this.fill()?;
        // SAFETY: starts the initialised stream.
        unsafe { this.output.client.Start() }?;
        Ok(this)
    }

    fn take_block(&mut self) {
        let drop = self.skip.min(self.block.len());
        self.skip -= drop;
        self.queue.extend(self.block.iter().skip(drop));
    }

    /// Tops the device buffer up. Call every few milliseconds.
    pub fn fill(&mut self) -> anyhow::Result<()> {
        let free = self.output.free_frames()?;
        while !self.ended && self.queue.len() < free * CHANNELS {
            self.block.clear();
            match self.reader.next(&mut self.block)? {
                Some(_) => self.take_block(),
                None => self.ended = true,
            }
        }
        self.output.write(free, &mut self.queue, self.sound)
    }

    pub fn set_sound(&mut self, sound: Sound) {
        self.sound = sound;
    }

    /// How much has been heard since the start.
    pub fn played(&self) -> anyhow::Result<Duration> {
        self.output.played()
    }
}
