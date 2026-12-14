use super::*;

fn parse(args: &[&str]) -> Open {
    parse_args(args.iter().map(ToString::to_string))
}

#[test]
fn compress_arguments() {
    assert_eq!(parse(&["--compress"]), Open::Nothing);
    assert_eq!(
        parse(&["--compress", r"D:\a b\c.mp4"]),
        Open::File(PathBuf::from(r"D:\a b\c.mp4"))
    );
    assert_eq!(parse(&["--compress", "--latest-clip"]), Open::LatestClip);
    assert_eq!(parse(&["--compress", "--other"]), Open::Nothing);
}

#[test]
fn the_copy_is_named_after_the_source() {
    let none = |_: &Path| false;
    assert_eq!(
        model::tagged_path(Path::new(r"D:\c\x.mp4"), TAG, none),
        Some(PathBuf::from(r"D:\c\x (compressed).mp4"))
    );
    assert_eq!(
        model::tagged_path(Path::new(r"D:\c\x (trimmed).mp4"), TAG, none),
        Some(PathBuf::from(r"D:\c\x (trimmed) (compressed).mp4"))
    );
    // A compressed copy counts on instead of stacking suffixes, and never names itself.
    assert_eq!(
        model::tagged_path(Path::new(r"D:\c\x (compressed).mp4"), TAG, none),
        Some(PathBuf::from(r"D:\c\x (compressed 2).mp4"))
    );
    assert!(is_copy(Path::new(r"D:\c\x (compressed).mp4")));
    assert!(is_copy(Path::new(r"D:\c\x (compressed 12).mp4")));
    assert!(!is_copy(Path::new(r"D:\c\x (trimmed).mp4")));
    assert!(!is_copy(Path::new(r"D:\c\compressed.mp4")));
}

#[test]
fn a_copy_for_x_has_its_own_name_and_is_not_a_clip_to_open() {
    let none = |_: &Path| false;
    let premium = Goal::X(x::Account::Premium).tag();
    let standard = Goal::X(x::Account::Standard).tag();
    let clip = Path::new(r"D:\c\clip.mp4");
    assert_eq!(
        model::tagged_path(clip, premium, none),
        Some(PathBuf::from(r"D:\c\clip (x).mp4"))
    );
    assert_eq!(
        model::tagged_path(clip, standard, none),
        Some(PathBuf::from(r"D:\c\clip (x 720p).mp4"))
    );
    // A second copy counts on.
    let taken = |path: &Path| path.ends_with("clip (x 720p).mp4");
    assert_eq!(
        model::tagged_path(clip, standard, taken),
        Some(PathBuf::from(r"D:\c\clip (x 720p 2).mp4"))
    );
    // From a compressed copy the name says both.
    assert_eq!(
        model::tagged_path(Path::new(r"D:\c\clip (compressed).mp4"), premium, none),
        Some(PathBuf::from(r"D:\c\clip (compressed) (x).mp4"))
    );
    assert_eq!(
        model::tagged_path(clip, Goal::X(x::Account::Premium1440).tag(), none),
        Some(PathBuf::from(r"D:\c\clip (x 1440p).mp4"))
    );
    for copy in [
        "clip (x)",
        "clip (x 2)",
        "clip (x 720p)",
        "clip (x 720p 3)",
        "clip (x 1440p)",
        "clip (x 1440p 2)",
    ] {
        assert!(
            is_copy(&Path::new(r"D:\c").join(format!("{copy}.mp4"))),
            "{copy}"
        );
    }
    for clip in ["x", "clip x", "clip (x720p)", "clip (720p)", "clip (1440p)"] {
        assert!(
            !is_copy(&Path::new(r"D:\c").join(format!("{clip}.mp4"))),
            "{clip}"
        );
    }
}

#[test]
fn each_purpose_makes_its_copy() {
    let mut app = CompressorApp::new(PathBuf::from(r"D:\c"));
    assert_eq!(app.goal(), Goal::Smaller(Level::Recommended));
    // The quality level belongs to the general compressor only.
    app.level = Level::Smallest;
    app.purpose = Purpose::XPremium;
    assert_eq!(app.goal(), Goal::X(x::Account::Premium));
    app.purpose = Purpose::XPremium1440;
    assert_eq!(app.goal(), Goal::X(x::Account::Premium1440));
    app.purpose = Purpose::X;
    assert_eq!(app.goal(), Goal::X(x::Account::Standard));
    app.purpose = Purpose::General;
    assert_eq!(app.goal(), Goal::Smaller(Level::Smallest));
}

#[test]
fn a_test_can_run_a_copy_for_x() {
    #[cfg(feature = "diagnostics")]
    assert_eq!(
        parse(&["--compress", "--run", "a.mp4", "b.mp4", "x"]),
        Open::Run {
            src: PathBuf::from("a.mp4"),
            dst: PathBuf::from("b.mp4"),
            goal: Goal::X(x::Account::Premium),
        }
    );
    #[cfg(feature = "diagnostics")]
    assert_eq!(
        parse(&["--compress", "--run", "a.mp4", "b.mp4", "x720"]),
        Open::Run {
            src: PathBuf::from("a.mp4"),
            dst: PathBuf::from("b.mp4"),
            goal: Goal::X(x::Account::Standard),
        }
    );
    assert_eq!(
        Goal::from_name("recommended"),
        Some(Goal::Smaller(Level::Recommended))
    );
}

#[test]
fn the_result_names_both_sizes_and_the_ratio() {
    let summary = Summary {
        frames: 2969,
        duration: Duration::from_millis(49_483),
        bytes: 410_635_613,
        source_bytes: 1_812_117_458,
        elapsed: Duration::from_secs(52),
    };
    assert_eq!(
        result_text(&summary),
        "1.81 GB to 411 MB: 4.4 times smaller"
    );
    assert_eq!(size_text(999_999), "1000 KB");
    assert_eq!(size_text(52_400), "52 KB");
    assert_eq!(size_text(253_566_928), "254 MB");
    assert_eq!(size_text(12_345_678_901), "12.35 GB");
}

#[test]
fn the_title_names_the_file() {
    assert_eq!(window_title(None), "RadREC Compressor");
    assert_eq!(
        window_title(Some(Path::new(r"D:\Clips\x.mp4"))),
        "RadREC Compressor — x.mp4"
    );
}

#[test]
fn the_bit_rate_is_of_the_whole_file() {
    let source = Source {
        path: PathBuf::new(),
        size: [2560, 1440],
        frames: 600,
        duration: Duration::from_secs(10),
        bytes: 125_000_000,
    };
    assert!((source.mbps() - 100.0).abs() < 1e-9);
}

#[test]
fn each_kind_of_job_has_its_own_notice_until_it_is_switched_off() {
    let mut app = CompressorApp::new(PathBuf::from(r"D:\c"));
    app.prefs = Prefs::default();
    assert_eq!(app.due_notice(), Some(NoticeKind::General));
    app.purpose = Purpose::X;
    assert_eq!(app.due_notice(), Some(NoticeKind::X));

    // One tick covers both copies for X, and only them.
    app.prefs.hide_x_notice = true;
    assert_eq!(app.due_notice(), None);
    app.purpose = Purpose::XPremium;
    assert_eq!(app.due_notice(), None);
    app.purpose = Purpose::General;
    assert_eq!(app.due_notice(), Some(NoticeKind::General));

    app.prefs.hide_general_notice = true;
    assert_eq!(app.due_notice(), None);
}
