//! Ending a stream: the loop behind [`Av1Encoder::finish`] and
//! [`H264Encoder::finish`].
//!
//! [`Av1Encoder::finish`]: super::Av1Encoder::finish
//! [`H264Encoder::finish`]: crate::H264Encoder::finish

use std::collections::VecDeque;
use std::thread;
use std::time::{Duration, Instant};

use rc_core::Packet;

use super::RETRY_INTERVAL;
use crate::error::Error;
use crate::ffi::sys::{self, RawResult};

/// What the end-of-stream loop needs from an encoder. It is a trait so that
/// the loop can be run against a scripted encoder in the unit tests.
pub(crate) trait Drain {
    /// `AMFComponent::Drain`: tells the encoder no more input is coming.
    fn request_drain(&mut self) -> Result<RawResult, Error>;

    /// Takes one finished packet from the encoder, if it has one, and puts
    /// it at the back of [`pending`](Self::pending). Returns whether it did.
    fn pull_output(&mut self) -> Result<bool, Error>;

    /// The encoder reported the end of the stream or holds no more frames.
    fn is_drained(&self) -> bool;

    /// Packets taken from the encoder and not handed to the caller yet.
    fn pending(&mut self) -> &mut VecDeque<Packet>;
}

/// Drains `encoder` and returns every packet it had, in order.
///
/// Packets are only moved out of the pending queue on success. On every
/// error path the ones already taken from the encoder stay queued, where
/// `poll` finds them.
///
/// Fails with [`Error::DrainTimeout`] when the encoder gives nothing for
/// `stall_timeout` before it is drained.
pub(crate) fn finish<E: Drain>(
    encoder: &mut E,
    stall_timeout: Duration,
) -> Result<Vec<Packet>, Error> {
    let started = Instant::now();
    let mut last_progress = started;
    let timed_out = |last_progress: Instant, encoder: &mut E| {
        (last_progress.elapsed() >= stall_timeout).then(|| Error::DrainTimeout {
            waited: started.elapsed(),
            received: encoder.pending().len(),
        })
    };

    // Drain is refused with AMF_INPUT_FULL while the input queue is full;
    // take output until it is accepted.
    loop {
        match encoder.request_drain()? {
            sys::AMF_OK => break,
            sys::AMF_INPUT_FULL => {
                if encoder.pull_output()? {
                    last_progress = Instant::now();
                } else if let Some(error) = timed_out(last_progress, encoder) {
                    return Err(error);
                } else {
                    thread::sleep(RETRY_INTERVAL);
                }
            }
            other => return Err(Error::amf("AMFComponent::Drain", other)),
        }
    }
    while !encoder.is_drained() {
        if encoder.pull_output()? {
            last_progress = Instant::now();
        } else if let Some(error) = timed_out(last_progress, encoder) {
            return Err(error);
        } else if !encoder.is_drained() {
            thread::sleep(RETRY_INTERVAL);
        }
    }
    Ok(encoder.pending().drain(..).collect())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rc_core::{SyncPoint, Track};

    use super::*;

    /// One answer of the scripted encoder to `pull_output`.
    enum Pull {
        Packet,
        Nothing,
        Fail,
    }

    /// An encoder that answers from a script and then gives nothing.
    struct Scripted {
        /// Answers to `request_drain`, in order; `AMF_OK` once used up.
        drain_results: VecDeque<RawResult>,
        pulls: VecDeque<Pull>,
        /// Frames whose packets have not come out.
        frames_inside: u64,
        pending: VecDeque<Packet>,
        next_pts: i64,
    }

    impl Scripted {
        /// An encoder holding `frames_inside` frames, with `already_polled`
        /// packets waiting from before `finish`.
        fn new(frames_inside: u64, already_polled: usize, pulls: Vec<Pull>) -> Self {
            let mut encoder = Self {
                drain_results: VecDeque::new(),
                pulls: pulls.into(),
                frames_inside,
                pending: VecDeque::new(),
                next_pts: 0,
            };
            for _ in 0..already_polled {
                encoder.queue_packet();
            }
            encoder
        }

        fn queue_packet(&mut self) {
            self.pending.push_back(Packet {
                track: Track::Video,
                pts: self.next_pts,
                dts: self.next_pts,
                duration: 1000,
                sync: SyncPoint::No,
                data: Arc::from([0x12, 0x00]),
            });
            self.next_pts += 1000;
        }
    }

    impl Drain for Scripted {
        fn request_drain(&mut self) -> Result<RawResult, Error> {
            Ok(self.drain_results.pop_front().unwrap_or(sys::AMF_OK))
        }

        fn pull_output(&mut self) -> Result<bool, Error> {
            match self.pulls.pop_front() {
                Some(Pull::Packet) => {
                    self.queue_packet();
                    self.frames_inside -= 1;
                    Ok(true)
                }
                Some(Pull::Nothing) | None => Ok(false),
                Some(Pull::Fail) => Err(Error::amf("AMFComponent::QueryOutput", 1)),
            }
        }

        fn is_drained(&self) -> bool {
            self.frames_inside == 0
        }

        fn pending(&mut self) -> &mut VecDeque<Packet> {
            &mut self.pending
        }
    }

    const STALL: Duration = Duration::from_millis(30);

    fn timestamps<'a>(packets: impl IntoIterator<Item = &'a Packet>) -> Vec<i64> {
        packets.into_iter().map(|packet| packet.pts).collect()
    }

    #[test]
    fn a_clean_drain_returns_every_packet_in_order() {
        let pulls = vec![Pull::Packet, Pull::Nothing, Pull::Packet, Pull::Packet];
        let mut encoder = Scripted::new(3, 2, pulls);
        let packets = finish(&mut encoder, STALL).expect("drains");
        assert_eq!(timestamps(&packets), [0, 1000, 2000, 3000, 4000]);
        assert!(encoder.pending.is_empty());
    }

    #[test]
    fn a_stalled_drain_keeps_the_packets_it_received() {
        // Four frames inside, but only two packets ever come out.
        let mut encoder = Scripted::new(4, 1, vec![Pull::Packet, Pull::Packet]);
        let error = finish(&mut encoder, STALL).expect_err("stalls");
        assert!(
            matches!(error, Error::DrainTimeout { received: 3, waited } if waited >= STALL),
            "{error:?}"
        );
        // The packet from before and the two drained ones are still queued
        // for `poll`, in order.
        assert_eq!(timestamps(&encoder.pending), [0, 1000, 2000]);
    }

    #[test]
    fn a_failed_pull_keeps_the_packets_it_received() {
        let pulls = vec![Pull::Packet, Pull::Packet, Pull::Fail];
        let mut encoder = Scripted::new(5, 0, pulls);
        let error = finish(&mut encoder, STALL).expect_err("fails");
        assert!(matches!(error, Error::Amf { .. }), "{error:?}");
        assert_eq!(timestamps(&encoder.pending), [0, 1000]);
    }

    #[test]
    fn a_refused_drain_request_keeps_the_packets_it_received() {
        // The input queue is full twice (a packet is taken each time), then
        // Drain fails outright.
        let mut encoder = Scripted::new(6, 1, vec![Pull::Packet, Pull::Packet]);
        encoder.drain_results = [sys::AMF_INPUT_FULL, sys::AMF_INPUT_FULL, 1].into();
        let error = finish(&mut encoder, STALL).expect_err("fails");
        assert!(
            matches!(
                error,
                Error::Amf {
                    call: "AMFComponent::Drain",
                    ..
                }
            ),
            "{error:?}"
        );
        assert_eq!(timestamps(&encoder.pending), [0, 1000, 2000]);

        // Input stays full and nothing comes out: a timeout, same outcome.
        let mut encoder = Scripted::new(6, 2, Vec::new());
        encoder.drain_results = [sys::AMF_INPUT_FULL; 4096].into();
        let error = finish(&mut encoder, STALL).expect_err("stalls");
        assert!(
            matches!(error, Error::DrainTimeout { received: 2, .. }),
            "{error:?}"
        );
        assert_eq!(timestamps(&encoder.pending), [0, 1000]);
    }

    #[test]
    fn an_empty_encoder_finishes_at_once() {
        let mut encoder = Scripted::new(0, 0, Vec::new());
        assert!(finish(&mut encoder, STALL).expect("drains").is_empty());
    }
}
