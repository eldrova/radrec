//! Integration tests for the MP4 writers. Files go to `out\rc-mux\`.
//!
//! Tests that need ffmpeg/ffprobe skip themselves when the tools are not
//! found (set `RC_FFMPEG_DIR` to their directory to override the default).
//! The 4 GB tests are `#[ignore]`d; run them with
//! `cargo test -p rc-mux --release -- --ignored large`.

#![expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "measurements convert between frame/sample counts and seconds"
)]

#[cfg(test)]
mod align;
#[cfg(test)]
mod clip;
#[cfg(test)]
mod common;
#[cfg(test)]
mod findings;
#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod large;
#[cfg(test)]
#[expect(
    unsafe_code,
    reason = "calls the Media Foundation source reader to check files as Windows players read them"
)]
mod mf;
#[cfg(test)]
mod mp4read;
#[cfg(test)]
mod players;
#[cfg(test)]
mod real;
#[cfg(test)]
mod recording;
#[cfg(test)]
mod recovery;
#[cfg(test)]
mod trim;
