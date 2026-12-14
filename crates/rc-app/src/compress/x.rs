//! The copies for X (formerly Twitter): H.264 at no more than 1920x1080 for an account with
//! X Premium (or, as a choice next to it, 2560x1440), and 1280x720 for an account without.
//!
//! X does not take AV1 (tried on 2026-12-13: the AV1 file was refused), so these are the jobs
//! where the compressor uses the H.264 encoder, and scales the picture for all but the 1440p
//! copy. X then encodes every upload again, to about 9 Mbit/s at 1080p60 for a Premium account
//! (measured the same day), so a copy only has to be clearly better than that; its bit rate
//! is set to stay under the 25 Mbit/s X accepts in every second of it ([`CEILING`]). The
//! hardware encoder does not hold its buffer exactly: after a quiet stretch it spent up to a
//! third more than its highest rate in one second of a 1440p copy, so the rates leave room for
//! that. Measured on four clips, calm and fast, the fullest second held 23.8 Mbit/s (1440p),
//! 22.3 (1080p) and 15.7 (720p). Sound is copied as it is: AAC-LC stereo is what X asks for.
//!
//! X plays 1080p only for Premium accounts; everyone else's uploads are played at 720p, so the
//! copy for those accounts is 720p already: X then does not scale it a second time.
//!
//! 1440p: an upload seen on 2026-12-14 (3440x1440, 208 seconds) was kept by X at its own size
//! as the top quality, at 11 Mbit/s: about the bit rate X gives 1080p, for more pixels. With
//! x264 standing in for X's encoder at that bit rate, fast action scored lower uploaded at
//! 1440p than at 1080p (VMAF 80.8 against 81.4, both watched at 1440p) and calm footage scored
//! higher (95.2 against 89.7). So 1080p stays the copy for X Premium and 1440p is a choice
//! next to it. What X makes of a 1440p copy from this encoder has not been measured.

use std::time::Duration;

use rc_amf::{FrameRate, H264EncoderConfig};
use rc_core::ColorInfo;

/// Two seconds between key frames at 60 fps.
const IDR_PERIOD: u32 = 120;

/// The most bits one second of a copy's video may hold: X accepts 25 Mbit/s, and the sound and
/// the container need a little of that.
const CEILING: u64 = 24_500_000;

/// The kind of x.com account a copy is made for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Account {
    /// X Premium: played at up to 1080p.
    Premium,
    /// X Premium with the picture left at up to 2560x1440, which X has been seen to keep.
    Premium1440,
    /// No subscription: played at 720p, and no longer than [`STANDARD_LIMIT`].
    Standard,
}

/// The longest video X takes from an account without Premium (2 minutes 20 seconds; also at
/// most 512 MB, which a copy of that length never reaches).
pub const STANDARD_LIMIT: Duration = Duration::from_secs(140);

pub const ACCOUNTS: [Account; 3] = [Account::Premium, Account::Premium1440, Account::Standard];

impl Account {
    /// What the copy's name ends with: `clip (x).mp4`, `clip (x 1440p).mp4`,
    /// `clip (x 720p).mp4`.
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Premium => "x",
            Self::Premium1440 => "x 1440p",
            Self::Standard => "x 720p",
        }
    }

    /// The largest picture of the copy: what X plays back for the account, or for the 1440p
    /// copy the size of a recording.
    const fn max_size(self) -> (u32, u32) {
        match self {
            Self::Premium => (1920, 1080),
            Self::Premium1440 => (2560, 1440),
            Self::Standard => (1280, 720),
        }
    }

    /// Average and highest bit rate of the copy, in bits per second. Per pixel the 720p copy
    /// gets half as much again as the 1080p one: X compresses it harder, and at this size the
    /// file stays small anyway. The 1440p copy gets less than the 1080p one: at this size the
    /// encoder goes further above its highest rate, and X gives 1440p no more bits than 1080p.
    const fn bitrates(self) -> (u64, u64) {
        match self {
            Self::Premium => (18_000_000, 20_000_000),
            Self::Premium1440 => (17_000_000, 18_500_000),
            Self::Standard => (12_000_000, 15_000_000),
        }
    }

    /// The size of the stream's buffer in bits, which is also the most one frame may hold.
    /// After a quiet stretch the encoder may spend the whole buffer on top of the highest bit
    /// rate, so the two together stay at the [`CEILING`]; more than one second at the highest
    /// rate is of no use.
    const fn buffer_bits(self) -> u64 {
        let peak = self.bitrates().1;
        let room = CEILING.saturating_sub(peak);
        if room < peak { room } else { peak }
    }

    /// The average bit rate in whole Mbit/s, for the window's text.
    pub const fn target_mbps(self) -> u64 {
        self.bitrates().0 / 1_000_000
    }

    /// The largest even size of the source's shape that fits the account's picture; never
    /// larger than the source.
    pub fn size(self, width: u32, height: u32) -> (u32, u32) {
        let (max_width, max_height) = self.max_size();
        let even = |v: u64| u32::try_from(v & !1).unwrap_or(max_width).max(2);
        let (w, h) = (u64::from(width), u64::from(height));
        if width <= max_width && height <= max_height {
            return (even(w), even(h));
        }
        let (max_w, max_h) = (u64::from(max_width), u64::from(max_height));
        // Wider than 16:9: the width decides. Otherwise the height does.
        if w * max_h >= h * max_w {
            (max_width, even(h * max_w / w))
        } else {
            (even(w * max_h / h), max_height)
        }
    }

    /// The encoder configuration of the copy of a `source_width` x `source_height` video: the
    /// encoder scales it to [`size`](Self::size).
    pub fn encoder_config(self, source_width: u32, source_height: u32) -> H264EncoderConfig {
        let (width, height) = self.size(source_width, source_height);
        let (target_bitrate, peak_bitrate) = self.bitrates();
        H264EncoderConfig {
            width,
            height,
            frame_rate: FrameRate { num: 60, den: 1 },
            target_bitrate,
            peak_bitrate,
            buffer_bits: self.buffer_bits(),
            idr_period: IDR_PERIOD,
            color: ColorInfo::BT709_LIMITED,
            // An offline job waits for the encoder instead of dropping a frame.
            input_full_timeout: Duration::from_secs(1),
            scale_from: Some((source_width, source_height)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_picture_is_fitted_into_what_the_account_plays() {
        let size = |w, h| Account::Premium.size(w, h);
        assert_eq!(size(2560, 1440), (1920, 1080));
        assert_eq!(size(3840, 2160), (1920, 1080));
        // Other shapes keep theirs.
        assert_eq!(size(3440, 1440), (1920, 802));
        assert_eq!(size(1440, 2560), (606, 1080));
        assert_eq!(size(2560, 1600), (1728, 1080));
        // Nothing is enlarged.
        assert_eq!(size(1920, 1080), (1920, 1080));
        assert_eq!(size(1280, 720), (1280, 720));

        let size = |w, h| Account::Premium1440.size(w, h);
        assert_eq!(size(2560, 1440), (2560, 1440));
        assert_eq!(size(3840, 2160), (2560, 1440));
        assert_eq!(size(3440, 1440), (2560, 1070));
        assert_eq!(size(1920, 1080), (1920, 1080));

        let size = |w, h| Account::Standard.size(w, h);
        assert_eq!(size(2560, 1440), (1280, 720));
        assert_eq!(size(1920, 1080), (1280, 720));
        assert_eq!(size(3440, 1440), (1280, 534));
        assert_eq!(size(1440, 2560), (404, 720));
        assert_eq!(size(1280, 720), (1280, 720));
        assert_eq!(size(640, 360), (640, 360));
    }

    #[test]
    fn the_configurations_are_valid_and_within_what_x_accepts() {
        let config = Account::Premium.encoder_config(2560, 1440);
        config.validate().unwrap();
        assert_eq!((config.width, config.height), (1920, 1080));
        assert_eq!(config.input_size(), (2560, 1440));
        assert_eq!(config.timescale(), 60_000);
        // A source that is small enough is not scaled.
        let small = Account::Premium.encoder_config(1280, 720);
        assert_eq!((small.width, small.height), (1280, 720));
        assert_eq!(small.input_size(), (1280, 720));

        // A recording stays as large as it is in the 1440p copy.
        let full = Account::Premium1440.encoder_config(2560, 1440);
        full.validate().unwrap();
        assert_eq!((full.width, full.height), (2560, 1440));
        assert_eq!(full.input_size(), (2560, 1440));

        let standard = Account::Standard.encoder_config(2560, 1440);
        standard.validate().unwrap();
        assert_eq!((standard.width, standard.height), (1280, 720));
        assert_eq!(Account::Standard.target_mbps(), 12);
        assert_eq!(Account::Premium1440.target_mbps(), 17);

        for account in ACCOUNTS {
            let config = account.encoder_config(2560, 1440);
            // No second of the copy holds more than X accepts.
            assert!(
                config.peak_bitrate + config.buffer_bits <= CEILING,
                "{account:?}"
            );
            // The buffer holds a key frame several times the size of an average frame.
            assert!(
                config.buffer_bits >= config.target_bitrate / 60 * 8,
                "{account:?}"
            );
            // The longest video of a standard account stays far below its 512 MB.
            let bytes = config.peak_bitrate / 8 * STANDARD_LIMIT.as_secs();
            assert!(bytes < 512 * 1024 * 1024, "{account:?}");
        }
        let tags = ACCOUNTS.map(Account::tag);
        assert!(
            tags.iter()
                .all(|tag| tags.iter().filter(|t| *t == tag).count() == 1)
        );
    }
}
