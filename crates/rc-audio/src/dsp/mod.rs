//! Platform-free signal processing: timeline ring, drift-correcting
//! aligner, resampler and crossfading mixer. Everything here is pure and
//! unit tested; the WASAPI and Media Foundation code only moves data in and
//! out.

pub mod align;
pub mod mixer;
pub mod resample;
pub mod ring;
pub mod stamp;
pub mod xcorr;
