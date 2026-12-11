//! Per-process GPU engine use from the `GPU Engine` performance counters.
//!
//! Instance names look like
//! `pid_10476_luid_0x00000000_0x0000D1DE_phys_0_eng_0_engtype_3D`; one
//! instance exists per process, adapter and engine. A wildcard counter is
//! expanded by PDH on every collection, so new processes appear without
//! re-adding counters. Utilisation is a rate, so the first collection after
//! a pause yields nothing useful and is discarded.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use windows::Win32::System::Performance::{
    PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE,
    PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA, PdhAddEnglishCounterW, PdhCloseQuery,
    PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};
use windows::core::{HSTRING, PCWSTR};

use crate::decide::GpuObs;

const COUNTER_3D: &str = "\\GPU Engine(*engtype_3D)\\Utilization Percentage";
/// AMD exposes "Video Codec Engine"; NVIDIA and Intel "VideoDecode".
const COUNTER_VIDEO: &str = "\\GPU Engine(*engtype_Video*)\\Utilization Percentage";

/// An open PDH query over the 3D and video engine counters.
#[derive(Debug)]
pub(crate) struct GpuSampler {
    query: PDH_HQUERY,
    three_d: PDH_HCOUNTER,
    video: Option<PDH_HCOUNTER>,
    last_collect: Option<Instant>,
    buffer: Vec<u64>,
    pub(crate) last_cost: Duration,
}

impl GpuSampler {
    pub(crate) fn new() -> Option<Self> {
        let mut query = PDH_HQUERY::default();
        // SAFETY: a null data source means the live system; `query` is a
        // valid out pointer.
        let status = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &raw mut query) };
        if status != 0 {
            tracing::warn!(status, "PdhOpenQueryW failed; GPU use is unavailable");
            return None;
        }
        let mut sampler = Self {
            query,
            three_d: PDH_HCOUNTER::default(),
            video: None,
            last_collect: None,
            buffer: Vec::new(),
            last_cost: Duration::ZERO,
        };
        sampler.three_d = sampler.add(COUNTER_3D)?;
        sampler.video = sampler.add(COUNTER_VIDEO);
        Some(sampler)
    }

    fn add(&self, path: &str) -> Option<PDH_HCOUNTER> {
        let mut counter = PDH_HCOUNTER::default();
        let wide = HSTRING::from(path);
        // SAFETY: `self.query` is an open query, `wide` is NUL-terminated and
        // `counter` is a valid out pointer.
        let status = unsafe { PdhAddEnglishCounterW(self.query, &wide, 0, &raw mut counter) };
        if status != 0 {
            tracing::warn!(status, path = %path, "PdhAddEnglishCounterW failed");
            return None;
        }
        Some(counter)
    }

    /// Collects one sample. Returns per-process use, or `None` when this
    /// collection only re-established the baseline.
    pub(crate) fn sample(&mut self, max_gap: Duration) -> Option<HashMap<u32, GpuObs>> {
        let started = Instant::now();
        // SAFETY: `self.query` is an open query owned by this sampler.
        let status = unsafe { PdhCollectQueryData(self.query) };
        let fresh = self.last_collect.is_some_and(|t| t.elapsed() <= max_gap);
        self.last_collect = Some(Instant::now());
        if status != 0 || !fresh {
            self.last_cost = started.elapsed();
            return None;
        }
        let mut out: HashMap<u32, GpuObs> = HashMap::new();
        let three_d = self.three_d;
        self.read(three_d, |pid, v| {
            out.entry(pid)
                .or_insert(GpuObs {
                    three_d: 0.0,
                    video: 0.0,
                })
                .three_d += v;
        });
        if let Some(video) = self.video {
            self.read(video, |pid, v| {
                out.entry(pid)
                    .or_insert(GpuObs {
                        three_d: 0.0,
                        video: 0.0,
                    })
                    .video += v;
            });
        }
        for g in out.values_mut() {
            g.three_d = g.three_d.min(100.0);
            g.video = g.video.min(100.0);
        }
        self.last_cost = started.elapsed();
        Some(out)
    }

    fn read(&mut self, counter: PDH_HCOUNTER, mut each: impl FnMut(u32, f32)) {
        let mut bytes = 0u32;
        let mut count = 0u32;
        // SAFETY: a null item buffer with zero size asks PDH for the size.
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_DOUBLE,
                &raw mut bytes,
                &raw mut count,
                None,
            )
        };
        if status != PDH_MORE_DATA {
            return;
        }
        let Ok(byte_len) = usize::try_from(bytes) else {
            return;
        };
        // u64 storage keeps the item array 8-byte aligned.
        let words = byte_len.div_ceil(8);
        if self.buffer.len() < words {
            self.buffer.resize(words, 0);
        }
        let items = self
            .buffer
            .as_mut_ptr()
            .cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
        // SAFETY: `items` points at `bytes` writable, suitably aligned bytes.
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                counter,
                PDH_FMT_DOUBLE,
                &raw mut bytes,
                &raw mut count,
                Some(items),
            )
        };
        if status != 0 {
            return;
        }
        let Ok(count) = usize::try_from(count) else {
            return;
        };
        // SAFETY: on success PDH wrote `count` initialised items at the start
        // of the buffer (their strings follow them in the same buffer), and
        // the buffer is not touched again while the slice is alive.
        let items = unsafe { std::slice::from_raw_parts(items, count) };
        for item in items {
            let status = item.FmtValue.CStatus;
            if status != PDH_CSTATUS_VALID_DATA && status != PDH_CSTATUS_NEW_DATA {
                continue;
            }
            // SAFETY: PDH_FMT_DOUBLE was requested, so the double member is
            // the initialised one.
            let value = unsafe { item.FmtValue.Anonymous.doubleValue };
            // SAFETY: `szName` points at a NUL-terminated string inside the
            // buffer filled above.
            let Ok(name) = (unsafe { item.szName.to_string() }) else {
                continue;
            };
            if let Some(pid) = pid_of_instance(&name) {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "a percentage; f32 precision is plenty"
                )]
                each(pid, value as f32);
            }
        }
    }
}

impl Drop for GpuSampler {
    fn drop(&mut self) {
        // SAFETY: the query was opened by PdhOpenQueryW and is closed once;
        // closing it also frees its counters.
        let _ = unsafe { PdhCloseQuery(self.query) };
    }
}

/// The process id in a `GPU Engine` instance name.
pub(crate) fn pid_of_instance(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("pid_")?;
    let end = rest.find('_').unwrap_or(rest.len());
    rest.get(..end)?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_names() {
        assert_eq!(
            pid_of_instance("pid_10476_luid_0x00000000_0x0000D1DE_phys_0_eng_0_engtype_3D"),
            Some(10476)
        );
        assert_eq!(pid_of_instance("pid_0_luid_x"), Some(0));
        assert_eq!(pid_of_instance("luid_0x0"), None);
        assert_eq!(pid_of_instance("pid_x_luid"), None);
    }
}
