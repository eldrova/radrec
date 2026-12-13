//! The headless mode's command line and the commands it reads while running.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, bail};
use rc_capture::Fault;

use crate::config::Quality;
use crate::engine::EngineSettings;
use crate::engine::diag::DebugCommand;
use crate::engine::video::VideoFault;
use crate::file_name;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Feedback {
    Off,
    On,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Options {
    pub(super) out: PathBuf,
    pub(super) replay: Duration,
    /// Bytes.
    pub(super) replay_memory: u64,
    /// A folder per game for clips, recordings and screenshots.
    pub(super) game_folders: bool,
    pub(super) quality: Quality,
    pub(super) cursor: bool,
    pub(super) always_game: Vec<String>,
    pub(super) never_game: Vec<String>,
    pub(super) feedback: Feedback,
    pub(super) stats_every: Option<Duration>,
    pub(super) rec_queue_packets: Option<usize>,
    pub(super) rec_queue_bytes: Option<u64>,
    pub(super) q_indexes: Option<(u8, u8, u8)>,
    /// See [`crate::file_name`].
    pub(super) name_format: String,
    pub(super) script: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Setting {
    Replay(Duration),
    Quality(Quality),
    Cursor(bool),
    Always(Vec<String>),
    Never(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Command {
    Wait(Duration),
    Clip,
    ToggleRecording,
    Screenshot,
    Stats,
    /// Shows the recording reminder as if the recording had run this long.
    Reminder(Duration),
    Set(Setting),
    Fault(DebugCommand),
    Quit,
}

pub(super) fn parse_seconds(text: &str) -> anyhow::Result<Duration> {
    let seconds: f64 = text
        .parse()
        .with_context(|| format!("not a number of seconds: {text}"))?;
    Duration::try_from_secs_f64(seconds).with_context(|| format!("not a duration: {text}"))
}

pub(super) fn parse_quality(text: &str) -> anyhow::Result<Quality> {
    Ok(match text {
        "low" => Quality::Low,
        "medium" => Quality::Medium,
        "high" => Quality::High,
        "ultra" => Quality::Ultra,
        "extreme" => Quality::Extreme,
        "raw" => Quality::Raw,
        _ => bail!("unknown quality: {text}"),
    })
}

/// One q index for all frame types, or `INTRA,INTER,B`.
pub(super) fn parse_q_indexes(text: &str) -> anyhow::Result<(u8, u8, u8)> {
    let parse = |part: &str| -> anyhow::Result<u8> {
        match part.trim().parse() {
            Ok(q) if q >= 1 => Ok(q),
            _ => bail!("not a q index in 1..=255: {part}"),
        }
    };
    let parts: Vec<&str> = text.split(',').collect();
    Ok(match parts.as_slice() {
        [all] => {
            let q = parse(all)?;
            (q, q, q)
        }
        [intra, inter, b] => (parse(intra)?, parse(inter)?, parse(b)?),
        _ => bail!("expected N or INTRA,INTER,B: {text}"),
    })
}

pub(super) fn parse_switch(text: &str) -> anyhow::Result<bool> {
    Ok(match text {
        "on" => true,
        "off" => false,
        _ => bail!("expected on or off: {text}"),
    })
}

pub(super) fn parse_names(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(super) fn parse_options(args: impl IntoIterator<Item = String>) -> anyhow::Result<Options> {
    let mut options = Options {
        out: PathBuf::new(),
        replay: Duration::from_secs(30),
        replay_memory: u64::from(crate::config::DEFAULT_REPLAY_MEMORY_GB) << 30,
        game_folders: true,
        quality: Quality::default(),
        cursor: true,
        always_game: Vec::new(),
        never_game: Vec::new(),
        feedback: Feedback::Off,
        stats_every: None,
        rec_queue_packets: None,
        rec_queue_bytes: None,
        q_indexes: None,
        name_format: file_name::DEFAULT_FORMAT.to_owned(),
        script: None,
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--headless" => {}
            "--out" => options.out = PathBuf::from(value()?),
            "--replay" => options.replay = parse_seconds(&value()?)?,
            "--quality" => options.quality = parse_quality(&value()?)?,
            "--game-folders" => options.game_folders = parse_switch(&value()?)?,
            "--replay-memory-gb" => {
                let text = value()?;
                let gb: u64 = text
                    .parse()
                    .with_context(|| format!("not a number of GB: {text}"))?;
                options.replay_memory = gb << 30;
            }
            "--no-cursor" => options.cursor = false,
            "--always-game" => options.always_game.push(value()?),
            "--never-game" => options.never_game.push(value()?),
            "--feedback" => options.feedback = Feedback::On,
            "--stats-every" => options.stats_every = Some(parse_seconds(&value()?)?),
            "--rec-queue-packets" => options.rec_queue_packets = Some(value()?.parse()?),
            "--rec-queue-bytes" => options.rec_queue_bytes = Some(value()?.parse()?),
            "--q-index" => options.q_indexes = Some(parse_q_indexes(&value()?)?),
            "--name-format" => {
                let format = value()?;
                if let Err(problem) = file_name::check(&format) {
                    bail!("--name-format: {problem}");
                }
                options.name_format = format;
            }
            "--script" => options.script = Some(value()?),
            other => bail!("unknown option: {other}"),
        }
    }
    if options.out.as_os_str().is_empty() {
        bail!("--out DIR is required");
    }
    Ok(options)
}

pub(super) fn parse_command(line: &str) -> anyhow::Result<Command> {
    let mut words = line.split_whitespace();
    let Some(verb) = words.next() else {
        bail!("empty command");
    };
    let mut word = || words.next().with_context(|| format!("incomplete: {line}"));
    Ok(match verb {
        "wait" => Command::Wait(parse_seconds(word()?)?),
        "clip" => Command::Clip,
        "shot" => Command::Screenshot,
        "rec" => Command::ToggleRecording,
        "stats" => Command::Stats,
        "reminder" => Command::Reminder(parse_seconds(word()?)?),
        "quit" => Command::Quit,
        "set" => Command::Set(match word()? {
            "replay" => Setting::Replay(parse_seconds(word()?)?),
            "quality" => Setting::Quality(parse_quality(word()?)?),
            "cursor" => Setting::Cursor(parse_switch(word()?)?),
            "always" => Setting::Always(parse_names(words.next().unwrap_or_default())),
            "never" => Setting::Never(parse_names(words.next().unwrap_or_default())),
            other => bail!("unknown setting: {other}"),
        }),
        "fault" => Command::Fault(match word()? {
            "device-lost" => DebugCommand::Video(VideoFault::Capture(Fault::DeviceLost)),
            "session" => DebugCommand::Video(VideoFault::Capture(Fault::SessionFailure)),
            "item-closed" => DebugCommand::Video(VideoFault::Capture(Fault::ItemClosed)),
            "encoder" => DebugCommand::Video(VideoFault::Encoder),
            "video-panic" => DebugCommand::Video(VideoFault::Panic),
            "crash" => DebugCommand::Video(VideoFault::Crash),
            "audio-panic" => DebugCommand::AudioPanic,
            "controller-panic" => DebugCommand::ControllerPanic,
            "disk-low" => DebugCommand::PretendFreeSpace(Some(0)),
            "disk-ok" => DebugCommand::PretendFreeSpace(None),
            "suspend" => DebugCommand::Suspend(parse_seconds(word()?)?),
            "video-freeze" => DebugCommand::Video(VideoFault::Freeze(parse_seconds(word()?)?)),
            "audio-hang" => DebugCommand::AudioHang(parse_seconds(word()?)?),
            "audio-start-delay" => DebugCommand::AudioStartDelay(parse_seconds(word()?)?),
            "hold-router" => DebugCommand::HoldRouter(parse_seconds(word()?)?),
            other => bail!("unknown fault: {other}"),
        }),
        other => bail!("unknown command: {other}"),
    })
}

pub(super) fn apply_setting(settings: &mut EngineSettings, setting: Setting) {
    match setting {
        Setting::Replay(length) => settings.replay_length = length,
        Setting::Quality(quality) => settings.quality = quality,
        Setting::Cursor(shown) => settings.capture_cursor = shown,
        Setting::Always(names) => settings.always_game = names,
        Setting::Never(names) => settings.never_game = names,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn options() -> anyhow::Result<()> {
        let o = parse_options(args(&[
            "--headless",
            "--out",
            "out/x",
            "--replay",
            "15",
            "--quality",
            "high",
            "--no-cursor",
            "--always-game",
            "a.exe",
            "--always-game",
            "b.exe",
            "--feedback",
            "--stats-every",
            "2.5",
            "--script",
            "wait 1; clip",
        ]))?;
        assert_eq!(o.out, PathBuf::from("out/x"));
        assert_eq!(o.replay, Duration::from_secs(15));
        assert_eq!(o.quality, Quality::High);
        assert!(!o.cursor);
        assert_eq!(o.always_game, ["a.exe", "b.exe"]);
        assert_eq!(o.feedback, Feedback::On);
        assert_eq!(o.stats_every, Some(Duration::from_millis(2500)));
        assert_eq!(o.script.as_deref(), Some("wait 1; clip"));
        assert_eq!(o.q_indexes, None);
        Ok(())
    }

    #[test]
    fn q_index_override() -> anyhow::Result<()> {
        let q = |text: &str| parse_options(args(&["--out", "x", "--q-index", text]));
        assert_eq!(q("8")?.q_indexes, Some((8, 8, 8)));
        assert_eq!(q("4, 8,12")?.q_indexes, Some((4, 8, 12)));
        for bad in ["", "0", "256", "8,8", "8,0,8", "8,8,8,8", "x"] {
            assert!(q(bad).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn options_need_an_output_folder_and_reject_typos() {
        assert!(parse_options(args(&["--headless"])).is_err());
        assert!(parse_options(args(&["--out", "x", "--replya", "3"])).is_err());
        assert!(parse_options(args(&["--out"])).is_err());
    }

    #[test]
    fn commands() -> anyhow::Result<()> {
        assert_eq!(
            parse_command("wait 0.25")?,
            Command::Wait(Duration::from_millis(250))
        );
        assert_eq!(parse_command("clip")?, Command::Clip);
        assert_eq!(parse_command("shot")?, Command::Screenshot);
        assert_eq!(parse_command("rec")?, Command::ToggleRecording);
        assert_eq!(
            parse_command("set replay 120")?,
            Command::Set(Setting::Replay(Duration::from_secs(120)))
        );
        assert_eq!(
            parse_command("set cursor off")?,
            Command::Set(Setting::Cursor(false))
        );
        assert_eq!(
            parse_command("set always a.exe,b.exe")?,
            Command::Set(Setting::Always(vec!["a.exe".into(), "b.exe".into()]))
        );
        assert_eq!(
            parse_command("set never")?,
            Command::Set(Setting::Never(Vec::new()))
        );
        assert_eq!(
            parse_command("fault device-lost")?,
            Command::Fault(DebugCommand::Video(VideoFault::Capture(Fault::DeviceLost)))
        );
        assert_eq!(
            parse_command("fault audio-panic")?,
            Command::Fault(DebugCommand::AudioPanic)
        );
        assert_eq!(
            parse_command("fault suspend 8")?,
            Command::Fault(DebugCommand::Suspend(Duration::from_secs(8)))
        );
        assert_eq!(
            parse_command("fault video-freeze 0.5")?,
            Command::Fault(DebugCommand::Video(VideoFault::Freeze(
                Duration::from_millis(500)
            )))
        );
        assert_eq!(
            parse_command("fault hold-router 2")?,
            Command::Fault(DebugCommand::HoldRouter(Duration::from_secs(2)))
        );
        for bad in [
            "",
            "wait",
            "wait x",
            "set",
            "set replay",
            "fault",
            "fault x",
            "fault suspend",
            "dance",
        ] {
            assert!(parse_command(bad).is_err(), "{bad}");
        }
        Ok(())
    }
}
