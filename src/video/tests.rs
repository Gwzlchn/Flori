use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use super::{fetch::*, frames::*, transcribe::*, *};
use crate::pipeline::{
    self, AiTool, Manifest, MetaValue, Section, StepExit, StepResult, read_json, write_manifest,
};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/video")
        .join(name)
}

fn segment(start_ms: u64, end_ms: u64, text: &str) -> Segment {
    Segment {
        start_ms,
        end_ms,
        text: text.into(),
    }
}

fn exit_of(failure: Option<StepFailure>) -> Option<StepExit> {
    failure.map(|f| f.exit)
}

fn errors(lines: &[&str]) -> Vec<String> {
    lines.iter().map(|l| l.to_string()).collect()
}

#[test]
fn srt_fixture_parses_into_segments() {
    let text = fs::read_to_string(fixture("local-video.srt")).unwrap();
    assert_eq!(
        parse_srt(&text),
        [
            segment(0, 1000, "A source creates one pipeline job."),
            segment(1000, 2000, "Each task emits only declared artifacts."),
            segment(
                2000,
                3000,
                "Successful publication rotates current and previous."
            ),
        ]
    );
}

#[test]
fn srt_parser_tolerates_real_world_noise() {
    let text = "\u{feff}1\r\n00:00:01,200 --> 00:00:03,360 X1:10 X2:20\r\n<i>All right,</i> so\r\nhere   we are\r\n  \r\n2\r\n00:00:04.5 --> 00:00:05,000\r\n{\\an8}第一行\r\n第二行\r\n\r\n3\r\n00:00:06,000 --> 00:00:07,000\r\n<font color=\"red\"></font>\r\n\r\n4\r\nbroken --> line\r\nignored\r\n\r\n5\r\n01:02,000 --> 01:01,000\r\n42\r\n";
    assert_eq!(
        parse_srt(text),
        [
            segment(1200, 3360, "All right, so here we are"),
            segment(4500, 5000, "第一行第二行"),
            segment(62_000, 62_000, "42"),
        ]
    );
}

#[test]
fn subtitle_markup_is_stripped_but_spoken_brackets_stay() {
    let text = "1\n00:00:00,000 --> 00:00:01,000\n<i>use</i> Vec<String> here\n\n\
        2\n00:00:01,000 --> 00:00:02,000\n{\\an8}if a < b and c > d\n\n\
        3\n00:00:02,000 --> 00:00:03,000\n<c.colorE5E5E5>{key: value}</c> <b>bold</b>\n\n\
        4\n00:00:03,000 --> 00:00:04,000\n<font color=\"red\">fn main() { run() }</font>\n";
    let texts: Vec<String> = parse_srt(text).into_iter().map(|s| s.text).collect();
    assert_eq!(
        texts,
        [
            "use Vec<String> here",
            "if a < b and c > d",
            "{key: value} bold",
            "fn main() { run() }",
        ]
    );
}

#[test]
fn srt_time_rejects_garbage() {
    assert_eq!(parse_srt_time("01:02:03,004"), Some(3_723_004));
    assert_eq!(parse_srt_time(" 1:02:03.4 "), Some(3_723_400));
    assert_eq!(parse_srt_time("01:02:03"), None);
    assert_eq!(parse_srt_time("1:-2:03,000"), None);
    assert_eq!(parse_srt_time("00:00:01,0000"), None);
}

#[test]
fn text_join_spaces_only_between_latin_words() {
    let mut out = String::new();
    push_text(&mut out, "Hello");
    push_text(&mut out, "  world ");
    push_text(&mut out, "你好");
    push_text(&mut out, "世界。");
    push_text(&mut out, "Rust");
    push_text(&mut out, "");
    assert_eq!(out, "Hello world你好世界。Rust");
    // Chinese fragments without spaces between punctuation and a following ideograph or digit
    // join back into the same text.
    let mut zh = String::from("仅用19个交易日,");
    push_text(&mut zh, "吃进1,300万股。");
    assert_eq!(zh, "仅用19个交易日,吃进1,300万股。");
    // Korean separates words with spaces.
    let mut korean = String::from("안녕하세요");
    push_text(&mut korean, "여러분");
    assert_eq!(korean, "안녕하세요 여러분");
}

#[test]
fn variant_rank_orders_tracks_of_one_language() {
    let mut langs = ["zh-TW", "zh-Hant", "zh", "zh-Hans", "zh-CN", "en-US", "en"];
    langs.sort_by_key(|lang| (variant_rank(lang), *lang));
    assert_eq!(
        langs,
        ["en", "zh", "zh-CN", "zh-Hans", "en-US", "zh-Hant", "zh-TW"]
    );
}

/// Writes one-cue `subtitle.<lang>.srt` files (an empty text makes an unusable track) and runs
/// keep_subtitles for `zh` and `en` without AI tracks; returns what it reported and the files
/// left behind.
fn keep(original: Option<&str>, tracks: &[(&str, &str)]) -> (Kept, Vec<String>) {
    let (kept, left) = keep_with(original, &[], tracks);
    assert!(kept.ai.is_empty());
    (kept, left)
}

/// [`keep`] with Bilibili AI tracks in `ai_langs` allowed. Kept files show as `<file>=<cue>`.
fn keep_with(
    original: Option<&str>,
    ai_langs: &[&str],
    tracks: &[(&str, &str)],
) -> (Kept, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    for (lang, text) in tracks {
        let srt = format!("1\n00:00:00,000 --> 00:00:01,000\n{text}\n");
        fs::write(dir.path().join(format!("subtitle.{lang}.srt")), srt).unwrap();
    }
    fs::write(dir.path().join("video.mp4"), "x").unwrap();
    // Left by a subtitle run that failed before converting.
    fs::write(dir.path().join("video.en.vtt"), "partial").unwrap();
    let langs = match original {
        Some(o) if o != "zh" && o != "en" => vec![o, "zh"],
        _ => vec!["zh", "en"],
    };
    let kept = keep_subtitles(dir.path(), original, &langs, ai_langs).unwrap();
    let mut left = names(dir.path());
    for name in left.iter_mut().filter(|n| n.ends_with(".srt")) {
        let text = fs::read_to_string(dir.path().join(&*name)).unwrap();
        *name = format!("{name}={}", text.lines().nth(2).unwrap());
    }
    (kept, left)
}

/// What keep_subtitles reports.
fn kept(language: Option<&str>, chinese: bool, manual: &[&str], ai: &[&str]) -> Kept {
    let strings = |langs: &[&str]| langs.iter().map(|l| l.to_string()).collect();
    Kept {
        language: language.map(Into::into),
        chinese,
        manual: strings(manual),
        ai: strings(ai),
    }
}

fn files(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| n.to_string()).collect()
}

#[test]
fn subtitles_follow_the_original_language() {
    let both = [
        ("zh-Hans", "你好"),
        ("zh-Hant", "哈囉"),
        ("en", "hello"),
        ("de", "hallo"),
    ];
    // An English original: Chinese is the translation, not the transcript.
    assert_eq!(
        keep(Some("en"), &both),
        (
            kept(Some("en"), true, &[], &[]),
            files(&["subtitle.srt=hello", "subtitle_zh.srt=你好", "video.mp4"])
        )
    );
    // A Chinese original takes the Chinese track and has no translation.
    let zh_only = (
        kept(Some("zh"), false, &[], &[]),
        files(&["subtitle.srt=你好", "video.mp4"]),
    );
    assert_eq!(keep(Some("zh"), &both), zh_only);
    // A Chinese original without a Chinese track falls back to English.
    assert_eq!(
        keep(Some("zh"), &[("en", "hello")]),
        (
            kept(Some("en"), false, &[], &[]),
            files(&["subtitle.srt=hello", "video.mp4"])
        )
    );
    // Only a Chinese track of an English video: video-transcribe reads the video, the track translates.
    let translation_only = (
        kept(None, true, &[], &[]),
        files(&["subtitle_zh.srt=你好", "video.mp4"]),
    );
    assert_eq!(keep(Some("en"), &[("zh-Hans", "你好")]), translation_only);
    // A German original without a German track: English is not a fallback, video-transcribe reads the video.
    let de = [("en", "hello"), ("zh-Hans", "你好")];
    assert_eq!(keep(Some("de"), &de), translation_only);
    // A German original takes its own track.
    assert_eq!(
        keep(Some("de"), &both),
        (
            kept(Some("de"), true, &[], &[]),
            files(&["subtitle.srt=hallo", "subtitle_zh.srt=你好", "video.mp4"])
        )
    );
    // An unusable track never wins, neither as the transcript nor as the translation.
    let tracks = [("en", "hello"), ("zh-Hans", ""), ("zh-Hant", "哈囉")];
    assert_eq!(
        keep(Some("en"), &tracks),
        (
            kept(Some("en"), true, &[], &[]),
            files(&["subtitle.srt=hello", "subtitle_zh.srt=哈囉", "video.mp4"])
        ),
        "an empty simplified track gives way to traditional"
    );
    assert_eq!(
        keep(None, &[]),
        (kept(None, false, &[], &[]), files(&["video.mp4"]))
    );
}

#[test]
fn an_unknown_original_keeps_one_candidate_per_language_for_the_audio_to_pick() {
    // TED-Ed (job 12): yt-dlp reported no language, the tracks are English and a community
    // translation into traditional Chinese. Neither becomes subtitle.srt here.
    assert_eq!(
        keep(None, &[("en", "hello"), ("zh-TW", "哈囉")]),
        (
            kept(None, false, &["zh", "en"], &[]),
            files(&[
                "manual_subtitle_en.srt=hello",
                "manual_subtitle_zh.srt=哈囉",
                "video.mp4"
            ])
        )
    );
    // A Chinese video with only a Chinese track; simplified wins over traditional, and a
    // language that was not asked for goes.
    let tracks = [("zh-Hant", "哈囉"), ("zh-Hans", "你好"), ("de", "hallo")];
    assert_eq!(
        keep(None, &tracks),
        (
            kept(None, false, &["zh"], &[]),
            files(&["manual_subtitle_zh.srt=你好", "video.mp4"])
        )
    );
    // An unusable track is no candidate.
    assert_eq!(
        keep(None, &[("zh-Hans", ""), ("en", "hello")]),
        (
            kept(None, false, &["en"], &[]),
            files(&["manual_subtitle_en.srt=hello", "video.mp4"])
        )
    );
}

#[test]
fn ai_tracks_wait_for_video_transcribe_only_without_a_manual_transcript() {
    let ai = [
        ("ai-zh", "一度浮盈3个亿"),
        ("ai-en", "once up 300 million"),
        ("ai-ja", "一時は3億の含み益"),
    ];
    // Bilibili without a manual track: the AI tracks of the requested languages stay as
    // candidates; ai-ja was not requested.
    assert_eq!(
        keep_with(None, &["zh", "en"], &ai),
        (
            kept(None, false, &[], &["en", "zh"]),
            files(&[
                "ai_subtitle_en.srt=once up 300 million",
                "ai_subtitle_zh.srt=一度浮盈3个亿",
                "video.mp4",
            ])
        )
    );
    // With the original unknown, manual tracks are candidates too and the AI tracks stay: the
    // audio may be in a language only an AI track has.
    let mut with_manual = ai.to_vec();
    with_manual.push(("en", "hello"));
    assert_eq!(
        keep_with(None, &["zh", "en"], &with_manual),
        (
            kept(None, false, &["en"], &["en", "zh"]),
            files(&[
                "ai_subtitle_en.srt=once up 300 million",
                "ai_subtitle_zh.srt=一度浮盈3个亿",
                "manual_subtitle_en.srt=hello",
                "video.mp4",
            ])
        )
    );
    // A manual transcript wins; an AI Chinese track is never the translation.
    let tracks = [("en", "hello"), ("ai-zh", "你好")];
    assert_eq!(
        keep_with(Some("en"), &["en", "zh"], &tracks),
        (
            kept(Some("en"), false, &[], &[]),
            files(&["subtitle.srt=hello", "video.mp4"])
        )
    );
    // Without AI languages, as on YouTube, ai- tracks are never kept; nor is an empty one.
    let none = (kept(None, false, &[], &[]), files(&["video.mp4"]));
    assert_eq!(keep_with(None, &[], &ai), none);
    assert_eq!(keep_with(None, &["zh"], &[("ai-zh", "")]), none);
}

#[test]
fn ytdlp_errors_are_classified() {
    let permanent = [
        "ERROR: [youtube] aaaaaaaaaaa: This video is unavailable",
        "ERROR: [youtube] x: Private video. Sign in if you've been granted access to this video",
        "ERROR: [BiliBili] 1AB411c7mQ: This video may be deleted or geo-restricted. You might want to try a VPN or a proxy server (with --proxy)",
        "ERROR: [youtube] x: Sign in to confirm your age. This video may be inappropriate for some users.",
        "ERROR: [BiliBili] BV1x: This video is for premium members only. Use --cookies-from-browser or --cookies for the authentication.",
        "ERROR: [youtube] x: The uploader has not made this video available in your country",
        "ERROR: [BiliBili] BV1x: This video is only available for registered users. Use --cookies-from-browser or --cookies for the authentication.",
    ];
    for line in permanent {
        assert_eq!(
            exit_of(classify_ytdlp(false, &errors(&[line]))),
            Some(StepExit::Permanent),
            "{line}"
        );
    }
    let retry = [
        "ERROR: [youtube] jNQXAC9IVRw: Unable to download API page: [Errno 111] Connection refused (caused by TransportError('[Errno 111] Connection refused'))",
        "ERROR: [youtube] x: Sign in to confirm you're not a bot. Use --cookies-from-browser or --cookies for the authentication.",
        "ERROR: [BiliBili] BV1x: Unable to download webpage: HTTP Error 412: Precondition Failed",
        "ERROR: unable to download video data: HTTP Error 429: Too Many Requests",
        // Throttling worded as "Video unavailable" must not become permanent.
        "ERROR: [youtube] x: Video unavailable. This content isn't available, try again later. The current session has been rate-limited by YouTube for up to an hour. It is recommended to use `-t sleep` to add a delay between video requests to avoid exceeding the rate limit.",
    ];
    for line in retry {
        assert_eq!(
            exit_of(classify_ytdlp(false, &errors(&[line]))),
            Some(StepExit::Retry),
            "{line}"
        );
    }
    // Killed or crashed without an ERROR line.
    assert_eq!(exit_of(classify_ytdlp(false, &[])), Some(StepExit::Retry));
    // The last ERROR line decides.
    let mixed = errors(&[
        "ERROR: [youtube] x: HTTP Error 429: Too Many Requests",
        "ERROR: [youtube] x: Video unavailable. This video has been removed by the uploader",
    ]);
    assert_eq!(
        exit_of(classify_ytdlp(false, &mixed)),
        Some(StepExit::Permanent)
    );
}

#[test]
fn bilibili_nav_reply_decides_the_login_state() {
    let exit = |body: &str| login_state(body.as_bytes()).err().map(|f| f.exit);
    assert_eq!(
        exit(r#"{"code":0,"data":{"isLogin":true,"uname":"x"}}"#),
        None
    );
    assert_eq!(
        exit(r#"{"code":-101,"message":"账号未登录","ttl":1,"data":{"isLogin":false}}"#),
        Some(StepExit::Auth)
    );
    assert_eq!(
        exit(r#"{"code":-412,"message":"请求被拦截"}"#),
        Some(StepExit::Retry)
    );
    assert_eq!(exit("<html>412</html>"), Some(StepExit::Retry));
}

#[test]
fn malformed_sessdata_is_rejected_before_any_file_is_written() {
    let tmp = tempfile::tempdir().unwrap();
    let failure = CookieFile::write(tmp.path(), 1, "abc\ndef").err().unwrap();
    assert_eq!(failure.exit, StepExit::Auth);
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
}

#[test]
fn cookie_file_is_private_replaces_leftovers_and_goes_away_on_drop() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("flori-bili-7.cookies");
    fs::write(&path, "stale").unwrap();
    let cookie = CookieFile::write(tmp.path(), 7, "abc%2C123").unwrap();
    assert_eq!(cookie.0, path);
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.ends_with(".bilibili.com\tTRUE\t/\tTRUE\t0\tSESSDATA\tabc%2C123\n"));
    let mode = fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    drop(cookie);
    assert!(!path.exists());
}

#[test]
fn published_date_needs_eight_digits() {
    assert_eq!(published_date("20050424").as_deref(), Some("2005-04-24"));
    assert_eq!(published_date("2005042"), None);
    assert_eq!(published_date("2005-04-2"), None);
}

#[test]
fn showinfo_lines_give_candidate_times() {
    let stderr = "  Duration: 00:00:03.00, start: 0.000000, bitrate: 111 kb/s\n\
        [Parsed_showinfo_2 @ 0x55] n:   0 pts:      0 pts_time:0       pos: 2649 fmt:yuv420p\n\
        [Parsed_showinfo_2 @ 0x55] color_range:unknown color_space:unknown\n\
        [Parsed_showinfo_2 @ 0x55] n:   1 pts:  12800 pts_time:12.3456 pos: 9 fmt:yuv420p\n\
        [Parsed_showinfo_2 @ 0x55] n:   2 pts:  -10 pts_time:-0.021 pos: 9 fmt:yuv420p\n\
        frame=    1 fps=0.0 q=-0.0 Lsize=       1kB time=00:00:00.10\n";
    assert_eq!(showinfo_times(stderr), [0, 12_346, 0]);
}

/// Asymmetric 32x32 test frame: a sawtooth gradient and a bright block, both moved by `seed`.
/// Synthetic symmetric patterns make most DCT terms zero and the hash unstable.
fn slide(seed: usize) -> Vec<u8> {
    let (bx, by) = (seed * 13 % 20, seed * 7 % 20);
    (0..THUMB_SIDE * THUMB_SIDE)
        .map(|i| {
            let (x, y) = (i % THUMB_SIDE, i / THUMB_SIDE);
            if (bx..bx + 10).contains(&x) && (by..by + 8).contains(&y) {
                250
            } else {
                ((x * (3 + seed) + y * (5 + 2 * seed)) % 200) as u8
            }
        })
        .collect()
}

/// The same frame after a light re-encode: every 7th pixel off by up to 6.
fn noisy(pixels: &[u8]) -> Vec<u8> {
    pixels
        .iter()
        .enumerate()
        .map(|(i, &p)| {
            if i % 7 == 0 {
                p.saturating_add((i % 13) as u8 / 2)
            } else {
                p
            }
        })
        .collect()
}

#[test]
fn similarity_separates_equal_and_different_frames() {
    let (a, b) = (slide(0), slide(1));
    assert!((ssim(&a, &a) - 1.0).abs() < 1e-9);
    assert!(ssim(&a, &noisy(&a)) > SSIM_DUPLICATE);
    assert!(ssim(&a, &b) < 0.5);
    let (ha, hb) = (perceptual_hash(&a).unwrap(), perceptual_hash(&b).unwrap());
    assert!((ha ^ perceptual_hash(&noisy(&a)).unwrap()).count_ones() <= PHASH_DUPLICATE);
    assert!((ha ^ hb).count_ones() > PHASH_SIMILAR);
    assert_eq!(perceptual_hash(&[0; 10]), None);
}

#[test]
fn keyframes_skip_flat_bursts_and_duplicates() {
    let (slide_a, slide_b) = (slide(0), slide(1));
    let black = vec![0; THUMB_SIDE * THUMB_SIDE];
    let white = vec![255; THUMB_SIDE * THUMB_SIDE];
    let candidates = vec![
        (0, black.clone()),        // flat, and opens no gap window
        (1_000, slide_a.clone()),  // kept
        (2_000, slide_b.clone()),  // within 2s of the last kept frame
        (15_000, noisy(&slide_a)), // duplicate of slide_a
        (30_000, slide_b.clone()), // kept
        (45_000, slide_a.clone()), // a returning slide is still a duplicate
        (60_000, white),           // flash
        (61_000, slide(2)),        // kept right after the flash
    ];
    assert_eq!(
        pick_fallback_keyframes(&candidates, &[0, 30_000, 60_000]),
        [(0, 1_000), (1, 30_000), (2, 61_000)]
    );
}

/// `base` with a rectangle shifted by `amp` and a ±`checker` checkerboard on top, clamped.
fn edited(base: &[u8], rect: (usize, usize, usize, usize), amp: i32, checker: i32) -> Vec<u8> {
    let (x0, y0, w, h) = rect;
    base.iter()
        .enumerate()
        .map(|(i, &p)| {
            let (x, y) = (i % THUMB_SIDE, i / THUMB_SIDE);
            let mut v = i32::from(p);
            if (x0..x0 + w).contains(&x) && (y0..y0 + h).contains(&y) {
                v += amp;
            }
            v += if (x + y) % 2 == 1 { checker } else { -checker };
            v.clamp(0, 255) as u8
        })
        .collect()
}

#[test]
fn moderately_close_hashes_are_decided_by_ssim() {
    let base = slide(0);
    let distance =
        |b: &[u8]| (perceptual_hash(&base).unwrap() ^ perceptual_hash(b).unwrap()).count_ones();
    // A dark band along the bottom edge: the hash moves into the middle band, the picture
    // stays the same, so SSIM calls it a duplicate.
    let shaded = edited(&base, (18, 27, 14, 14), -104, 0);
    // A bright block plus heavy texture: same hash band, a different picture.
    let changed = edited(&base, (22, 16, 8, 10), 92, 58);
    for frame in [&shaded, &changed] {
        assert!(
            (PHASH_DUPLICATE + 1..=PHASH_SIMILAR).contains(&distance(frame)),
            "distance {}",
            distance(frame)
        );
    }
    assert!(ssim(&base, &shaded) >= SSIM_DUPLICATE);
    assert!(ssim(&base, &changed) < SSIM_DUPLICATE);
    assert_eq!(
        pick_fallback_keyframes(&[(0, base.clone()), (5_000, shaded)], &[0]),
        [(0, 0)]
    );
    assert_eq!(
        pick_fallback_keyframes(&[(0, base), (5_000, changed)], &[0, 4_000]),
        [(0, 0), (1, 5_000)]
    );
}

#[test]
fn fallback_keeps_at_most_one_frame_per_semantic_section() {
    let candidates = vec![
        (0, slide(0)),         // kept for section 0
        (10_000, slide(1)),    // skipped: section 0 already has one
        (40_000, slide(2)),    // kept for section 1
        (3_600_000, slide(3)), // kept for section 2
    ];
    assert_eq!(
        pick_fallback_keyframes(&candidates, &[0, 30_000, 3_600_000]),
        [(0, 0), (1, 40_000), (2, 3_600_000)]
    );
}

#[test]
fn windows_split_at_eight_minutes_and_merge_short_tail() {
    assert_eq!(plan_windows(0), [(0, 360_000)]);
    assert_eq!(plan_windows(300_000), [(0, 300_000)]);
    assert_eq!(plan_windows(449_999), [(0, 449_999)]);
    assert_eq!(plan_windows(450_000), [(0, 360_000), (360_000, 450_000)]);
    assert_eq!(plan_windows(600_000), [(0, 360_000), (360_000, 600_000)]);
    assert_eq!(plan_windows(800_000), [(0, 360_000), (360_000, 800_000)]);
    assert_eq!(
        plan_windows(900_000),
        [(0, 360_000), (360_000, 720_000), (720_000, 900_000)]
    );
}

#[test]
fn plan_windows_with_cues_snaps_to_largest_pause_within_tolerance() {
    let cues = [
        segment(350_000, 351_800, "a"),
        segment(352_200, 359_900, "b"), // 400ms pause, mid 352_000
        segment(360_100, 367_550, "c"), // 200ms gap, mid 360_000
        segment(368_450, 377_500, "d"), // 900ms pause, mid 368_000 (widest in +-15s)
        segment(382_500, 385_000, "e"), // 5000ms pause, mid 380_000 (outside +-15s)
    ];
    assert_eq!(
        plan_windows_with_cues(900_000, &cues),
        [(0, 368_000), (368_000, 728_000), (728_000, 900_000)]
    );

    // Equal-width pauses (>= 300ms) break ties by distance to raw_end.
    let tied = [
        segment(349_000, 350_000, "a"),
        segment(350_600, 363_000, "b"), // 600ms pause, mid 350_300 (dist 9_700)
        segment(363_600, 365_000, "c"), // 600ms pause, mid 363_300 (dist 3_300)
    ];
    assert_eq!(
        plan_windows_with_cues(600_000, &tied),
        [(0, 363_300), (363_300, 600_000)]
    );

    // When all gaps are < 300ms, pick the closest non-overlapping boundary.
    let tight = [
        segment(354_000, 355_000, "a"),
        segment(355_100, 361_000, "b"), // mid 355_050 (dist 4_950)
        segment(361_200, 363_000, "c"), // mid 361_100 (dist 1_100)
    ];
    assert_eq!(
        plan_windows_with_cues(600_000, &tight),
        [(0, 361_100), (361_100, 600_000)]
    );

    // Overlapping cues are ignored, falling back to raw_end.
    let overlapping = [
        segment(358_000, 362_000, "a"),
        segment(360_000, 364_000, "b"),
    ];
    assert_eq!(
        plan_windows_with_cues(600_000, &overlapping),
        [(0, 360_000), (360_000, 600_000)]
    );
}

#[test]
fn transcript_markdown_has_headings_annotated_frames_and_paragraphs() {
    let sections = [
        Section {
            start_ms: 0,
            heading: "价格与标记".into(),
            frames: vec![
                crate::pipeline::Frame {
                    file: "frame-0.jpg".into(),
                    ms: 0,
                    caption: "架构图 [A|B]".into(),
                },
                crate::pipeline::Frame {
                    file: "frame-12000.jpg".into(),
                    ms: 12_000,
                    caption: String::new(),
                },
            ],
            text: "It costs $5 and $10, see [1] or #rust *now*.\n\nSecond paragraph.".into(),
        },
        Section {
            start_ms: 60_000,
            heading: String::new(),
            frames: vec![],
            text: "~~~ 音乐 ~~~ 你好 100%% sure".into(),
        },
        Section {
            start_ms: 3_630_000,
            heading: "尾声".into(),
            frames: vec![],
            text: "- not a list".into(),
        },
    ];
    assert_eq!(
        render_transcript(&sections),
        "## [00:00] 价格与标记\n\n\
         ![架构图 A/B](assets/frame-0.jpg)\n\n\
         ![](assets/frame-12000.jpg)\n\n\
         It costs \\$5 and \\$10, see \\[1\\] or \\#rust \\*now\\*.\n\n\
         Second paragraph.\n\n\
         ## 01:00\n\n\
         \\~~~ 音乐 ~~~ 你好 100\\%\\% sure\n\n\
         ## [1:00:30] 尾声\n\n\
         \\- not a list\n"
    );
    assert_eq!(render_transcript(&[]), "\n");
}

#[test]
fn transcript_json_validates_windows_and_matches_contract() {
    let valid = r#"```json
{"language":"zh","sections":[{"start_ms":0,"heading":"原理","paragraphs":["第一段。","第二段。"],"keyframes":[{"ms":1200,"caption":"示意"}]}]}
```"#;
    let parsed = parse_and_validate(valid, 0, 60_000, 60_000).unwrap();
    assert_eq!(parsed.language, "zh");
    assert_eq!(parsed.sections.len(), 1);
    assert!(parse_and_validate(r#"{"language":"zh","sections":[]}"#, 0, 60_000, 60_000).is_err());
    let six_ok = r#"{"language":"zh","sections":[{"start_ms":0,"heading":"x","paragraphs":["p"],"keyframes":[{"ms":1,"caption":"a"},{"ms":2,"caption":"b"},{"ms":3,"caption":"c"},{"ms":4,"caption":"d"},{"ms":5,"caption":"e"},{"ms":6,"caption":"f"}]}]}"#;
    assert!(parse_and_validate(six_ok, 0, 60_000, 60_000).is_ok());
    let too_many = r#"{"language":"zh","sections":[{"start_ms":0,"heading":"x","paragraphs":["p"],"keyframes":[{"ms":1,"caption":"a"},{"ms":2,"caption":"b"},{"ms":3,"caption":"c"},{"ms":4,"caption":"d"},{"ms":5,"caption":"e"},{"ms":6,"caption":"f"},{"ms":7,"caption":"g"}]}]}"#;
    assert!(parse_and_validate(too_many, 0, 60_000, 60_000).is_err());
}

fn job_json(platform: &str, id: &str) -> String {
    serde_json::json!({
        "job_id": 7,
        "pipeline": "video",
        "source": {"platform": platform, "id": id, "url": "https://example.invalid/"},
        "domain": "ml",
        "collection": null,
        "translate": "auto",
        "ai": {"tool": "claude", "model_note": "m", "model_translate": "m", "cli_version": "1"},
        "created": "2026-11-08T10:00:00+08:00",
        "public_url": "http://nas.lan:8780",
        "vault_name": "flori",
    })
    .to_string()
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// A video-fetch run against tests/fixtures/video/fake/{yt-dlp,curl}. The fake yt-dlp acts on
/// words in the video id and logs its arguments to `steps/fake-yt-dlp.log`. The cache is
/// `cache/video-fetch` like the executor's.
struct FetchRun {
    job: tempfile::TempDir,
    tmp: tempfile::TempDir,
    env: FetchEnv,
}

impl FetchRun {
    fn new(platform: &str, id: &str, sessdata: Option<&str>) -> FetchRun {
        let job = tempfile::tempdir().unwrap();
        fs::write(job.path().join("job.json"), job_json(platform, id)).unwrap();
        fs::create_dir_all(job.path().join("steps/01-video-fetch.tmp")).unwrap();
        let cache = job.path().join("cache/video-fetch");
        fs::create_dir_all(&cache).unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let env = FetchEnv {
            proxy: None,
            sessdata: sessdata.map(Into::into),
            tmp_dir: tmp.path().into(),
            ytdlp: fixture("fake/yt-dlp").into(),
            curl: fixture("fake/curl").into(),
            python: "python3".into(),
            steps_dir: Some(fixture("fake").to_string_lossy().into_owned()),
            cache_dir: Some(cache),
        };
        FetchRun { job, tmp, env }
    }

    fn out(&self) -> PathBuf {
        self.job.path().join("steps/01-video-fetch.tmp")
    }

    fn cache(&self) -> PathBuf {
        self.job.path().join("cache/video-fetch")
    }

    /// What the executor does after a failed attempt: out_dir goes, an empty one comes back.
    /// `id` replaces the video id, so the fake yt-dlp can act differently.
    fn next_attempt(&self, id: Option<&str>) {
        fs::remove_dir_all(self.out()).unwrap();
        fs::create_dir(self.out()).unwrap();
        if let Some(id) = id {
            fs::write(self.job.path().join("job.json"), job_json("youtube", id)).unwrap();
        }
    }

    async fn run(&self) -> StepResult {
        fetch_with(self.job.path(), &self.out(), &self.env).await
    }

    fn log(&self) -> String {
        fs::read_to_string(self.job.path().join("steps/fake-yt-dlp.log")).unwrap_or_default()
    }

    /// The fake t2s.py runs logged, one per line.
    fn t2s_log(&self) -> String {
        fs::read_to_string(self.job.path().join("steps/fake-t2s.log")).unwrap_or_default()
    }

    fn manifest(&self) -> Manifest {
        pipeline::read_manifest(&self.out()).unwrap()
    }
}

#[tokio::test]
async fn failed_subtitles_do_not_cost_the_video() {
    for id in ["video-subs-429", "video-subs-404"] {
        let run = FetchRun::new("youtube", id, None);
        run.run().await.unwrap();
        assert_eq!(names(&run.out()), ["manifest.json", "video.mp4"], "{id}");
        let manifest = run.manifest();
        assert_eq!(manifest.title.as_deref(), Some("Title"));
        assert_eq!(manifest.files.keys().collect::<Vec<_>>(), ["video"]);
        let meta = &manifest.meta;
        assert_eq!(meta["title"], MetaValue::Text("Title".into()));
        assert_eq!(meta["uploader"], MetaValue::Text("U".into()));
        assert_eq!(meta["duration_ms"], MetaValue::Int(12_500));
        assert_eq!(meta["published"], MetaValue::Text("2024-01-02".into()));
        assert!(!meta.contains_key("subtitle_language"));
        assert_eq!(meta["width"], MetaValue::Int(1280));
        assert_eq!(meta["height"], MetaValue::Int(720));
        assert_eq!(meta["fps"], MetaValue::Float(29.97));
        assert_eq!(meta["vcodec"], MetaValue::Text("avc1.64001F".into()));
        assert_eq!(meta["acodec"], MetaValue::Text("mp4a.40.2".into()));
        let tags = MetaValue::List(vec!["talk".into(), "ted ed".into()]);
        assert_eq!(meta["tags"], tags);
        // The fake's video.mp4 is the 10 bytes "fake video".
        assert_eq!(meta["filesize_bytes"], MetaValue::Int(10));
    }
}

#[test]
fn media_values_are_checked_one_by_one() {
    let meta = |value: serde_json::Value| {
        let media: FetchedMedia = serde_json::from_value(value).unwrap();
        media_meta(&media)
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let odd = meta(serde_json::json!({
        "width": 0, "height": 1e9, "fps": -1, "vcodec": "none", "acodec": "<script>",
        "tags": "talk",
    }));
    assert!(odd.is_empty(), "{odd:?}");
    let odd = meta(serde_json::json!({
        "width": "1280", "height": 70_000, "fps": 5000, "vcodec": "x".repeat(65),
        "acodec": ["mp4a"], "tags": [1, null, "a\u{7}b", "x".repeat(101)],
    }));
    assert!(odd.is_empty(), "{odd:?}");
    assert!(meta(serde_json::json!({})).is_empty());
    // Tags stop before their text passes 500 characters; duplicates do not count.
    let tags: Vec<String> = (0..10).map(|i| format!("{i}{}", "x".repeat(99))).collect();
    let mut given = vec![tags[0].clone()];
    given.extend(tags.iter().cloned());
    let kept = meta(serde_json::json!({"tags": given, "width": 3840, "height": 2160, "fps": 60}));
    assert_eq!(kept["tags"], MetaValue::List(tags[..5].to_vec()));
    assert_eq!(kept["width"], MetaValue::Int(3840));
    assert_eq!(kept["fps"], MetaValue::Float(60.0));
}

#[tokio::test]
async fn subtitle_is_kept_and_both_runs_skip_live_streams() {
    let run = FetchRun::new("youtube", "video-lang-en-subs-ok", None);
    run.run().await.unwrap();
    assert_eq!(
        names(&run.out()),
        ["manifest.json", "subtitle.srt", "video.mp4"]
    );
    let manifest = run.manifest();
    assert_eq!(manifest.files["subtitle"], "subtitle.srt");
    assert_eq!(
        manifest.meta["subtitle_language"],
        MetaValue::Text("en".into())
    );
    let log = run.log();
    assert_eq!(log.lines().count(), 2);
    for line in log.lines() {
        assert!(line.contains(" --match-filter !is_live "), "{line}");
        assert!(line.contains("--playlist-items 1 "), "{line}");
        assert!(
            line.ends_with("-- https://www.youtube.com/watch?v=video-lang-en-subs-ok"),
            "{line}"
        );
    }
}

/// Both platforms ask for the same format; why the strings read like this is at `VIDEO_SORT`.
#[tokio::test]
async fn the_video_run_asks_for_the_highest_playable_format_as_mp4() {
    for (platform, id) in [("youtube", "video-subs-ok"), ("bilibili", "BV-subs-ok")] {
        let run = FetchRun::new(platform, id, None);
        run.run().await.unwrap();
        let video_run = run.log().lines().next().unwrap().to_owned();
        let want = concat!(
            " -f bv*[vcodec!~='(?i)^([hx]265|he?vc?|dvh)'][format_id!*=-sr]+ba/bv*[format_id!*=-sr]+ba/bv*+ba/b",
            " -S res:2160,hdr:sdr,vcodec:h264,fps,lang,acodec:aac",
            " --merge-output-format mp4 --remux-video mp4 ",
        );
        assert!(video_run.contains(want), "{platform}: {video_run}");
    }
}

#[tokio::test]
async fn original_language_picks_the_transcript_and_chinese_becomes_the_translation() {
    struct Case {
        platform: &'static str,
        id: &'static str,
        /// The cue in subtitle.srt and its meta.subtitle_language.
        subtitle: Option<(&'static str, &'static str)>,
        /// The cue in subtitle_zh.srt.
        chinese: Option<&'static str>,
        /// `(lang, cue)` of each manual_subtitle_<lang>.srt, then the ai_subtitle_<lang> kept.
        candidates: (
            &'static [(&'static str, &'static str)],
            &'static [&'static str],
        ),
        sub_langs: &'static str,
    }
    let none: (&[(&str, &str)], &[&str]) = (&[], &[]);
    let cases = [
        Case {
            platform: "youtube",
            id: "video-lang-en-subs-both",
            subtitle: Some(("hello", "en")),
            chinese: Some("你好"),
            candidates: none,
            sub_langs: "zh.*,en.*",
        },
        // Unknown original: any track may be a translation, so the audio decides later.
        Case {
            platform: "youtube",
            id: "video-subs-both",
            subtitle: None,
            chinese: None,
            candidates: (&[("en", "hello"), ("zh", "你好")], &[]),
            sub_langs: "zh.*,en.*",
        },
        // No English track: video-transcribe reads the video, the Chinese track is still the translation.
        Case {
            platform: "youtube",
            id: "video-lang-en-subs-zh",
            subtitle: None,
            chinese: Some("你好"),
            candidates: none,
            sub_langs: "zh.*,en.*",
        },
        Case {
            platform: "youtube",
            id: "video-lang-fr-subs-fr",
            subtitle: Some(("bonjour", "fr")),
            chinese: Some("你好"),
            candidates: none,
            sub_langs: "fr.*,zh.*",
        },
        // A French original with only English and Chinese tracks: English is never the
        // transcript, so it is not even requested.
        Case {
            platform: "youtube",
            id: "video-lang-fr-subs-both",
            subtitle: None,
            chinese: Some("你好"),
            candidates: none,
            sub_langs: "fr.*,zh.*",
        },
        // yt-dlp's Bilibili extractor sets no language, so every Bilibili track is a candidate,
        // the AI ones of the requested languages too.
        Case {
            platform: "bilibili",
            id: "BV-subs-both",
            subtitle: None,
            chinese: None,
            candidates: (&[("en", "hello"), ("zh", "你好")], &[]),
            sub_langs: "zh.*,en.*,ai-zh,ai-en",
        },
        Case {
            platform: "bilibili",
            id: "BV-subs-ai-manual",
            subtitle: None,
            chinese: None,
            candidates: (&[("zh", "你好")], &["en", "zh"]),
            sub_langs: "zh.*,en.*,ai-zh,ai-en",
        },
    ];
    for case in cases {
        let id = case.id;
        let run = FetchRun::new(case.platform, id, None);
        run.run().await.unwrap();
        let cue = |file: &str| {
            let text = fs::read_to_string(run.out().join(file)).ok()?;
            Some(text.lines().nth(2)?.to_owned())
        };
        assert_eq!(
            cue("subtitle.srt").as_deref(),
            case.subtitle.map(|s| s.0),
            "{id}"
        );
        assert_eq!(cue("subtitle_zh.srt").as_deref(), case.chinese, "{id}");
        let manifest = run.manifest();
        let file = |name: &str| manifest.files.get(name).map(String::as_str);
        assert_eq!(
            file("subtitle"),
            case.subtitle.map(|_| "subtitle.srt"),
            "{id}"
        );
        assert_eq!(
            file("subtitle_zh"),
            case.chinese.map(|_| "subtitle_zh.srt"),
            "{id}"
        );
        let language = case.subtitle.map(|s| MetaValue::Text(s.1.into()));
        assert_eq!(
            manifest.meta.get("subtitle_language"),
            language.as_ref(),
            "{id}"
        );
        let (manual, ai) = case.candidates;
        for (lang, text) in manual {
            let name = format!("{MANUAL_SUBTITLE}{lang}");
            assert_eq!(file(&name), Some(format!("{name}.srt").as_str()), "{id}");
            assert_eq!(cue(&format!("{name}.srt")).as_deref(), Some(*text), "{id}");
        }
        let prefixed = |prefix: &str| -> Vec<String> {
            let names = manifest.files.keys().filter_map(|k| k.strip_prefix(prefix));
            names.map(str::to_owned).collect()
        };
        let manual: Vec<String> = manual.iter().map(|(l, _)| l.to_string()).collect();
        assert_eq!(prefixed(MANUAL_SUBTITLE), manual, "{id}");
        assert_eq!(prefixed(AI_SUBTITLE), ai.to_vec(), "{id}");
        let subtitle_run = run.log().lines().nth(1).unwrap().to_owned();
        let sub_langs = format!("--sub-langs {} ", case.sub_langs);
        assert!(subtitle_run.contains(&sub_langs), "{id}: {subtitle_run}");
    }
}

#[tokio::test]
async fn chinese_titles_and_tracks_become_simplified() {
    let srt = |run: &FetchRun, file: &str| {
        let text = fs::read_to_string(run.out().join(file)).unwrap();
        text.lines().nth(2).unwrap().to_owned()
    };
    // TED-Ed's case with a traditional title: the community translation is a candidate.
    let run = FetchRun::new("youtube", "video-title-tw-subs-tw", None);
    run.run().await.unwrap();
    let manifest = run.manifest();
    // The simplified title names the job and the note; the meta keeps the platform's.
    assert_eq!(manifest.title.as_deref(), Some("这个标题说广"));
    assert_eq!(
        manifest.meta["title"],
        MetaValue::Text("這個標題說廣".into())
    );
    assert_eq!(srt(&run, "manual_subtitle_zh.srt"), "这个标题");
    assert_eq!(srt(&run, "manual_subtitle_en.srt"), "hello");
    assert_eq!(run.t2s_log(), "t2s\n");
    assert_eq!(
        names(&run.out()),
        [
            "manifest.json",
            "manual_subtitle_en.srt",
            "manual_subtitle_zh.srt",
            "video.mp4"
        ]
    );

    // A known English original: the traditional track is the human translation.
    let run = FetchRun::new("youtube", "video-lang-en-subs-tw", None);
    run.run().await.unwrap();
    assert_eq!(srt(&run, "subtitle_zh.srt"), "这个标题");
    assert_eq!(srt(&run, "subtitle.srt"), "hello");
    assert_eq!(run.manifest().title.as_deref(), Some("Title"));

    // A Japanese title keeps its kanji, and nothing Chinese means no Python at all.
    let run = FetchRun::new("youtube", "video-title-ja-subs-404", None);
    run.run().await.unwrap();
    assert_eq!(run.manifest().title.as_deref(), Some("東京の標題"));
    assert_eq!(run.t2s_log(), "");
}

#[test]
fn chinese_means_ideographs_without_kana_or_hangul() {
    assert!(chinese("脚踩刹车踏板，为何会刹停几吨重的汽车？"));
    assert!(chinese("4 ways 注意力"));
    // The katakana middle dot also separates names in Chinese; katakana around it does not.
    assert!(chinese("李奧納多・狄卡皮歐的電影"));
    assert!(!chinese("ハリー・ポッター 賢者の石"));
    assert!(!chinese("東京の標題"));
    assert!(!chinese("한국어 漢字"));
    assert!(!chinese("4 ways to fix your attention span"));
}

#[tokio::test]
async fn bilibili_ai_tracks_are_fetched_for_video_transcribe_to_check() {
    let run = FetchRun::new("bilibili", "BV-subs-ai", Some("good-cookie"));
    run.run().await.unwrap();
    assert_eq!(
        names(&run.out()),
        [
            "ai_subtitle_en.srt",
            "ai_subtitle_zh.srt",
            "manifest.json",
            "video.mp4"
        ]
    );
    let manifest = run.manifest();
    assert_eq!(manifest.files["ai_subtitle_zh"], "ai_subtitle_zh.srt");
    assert_eq!(manifest.files["ai_subtitle_en"], "ai_subtitle_en.srt");
    assert_eq!(manifest.files.len(), 3);
    assert!(!manifest.meta.contains_key("subtitle_language"));
    assert_eq!(
        fs::read_to_string(run.out().join("ai_subtitle_zh.srt")).unwrap(),
        fs::read_to_string(fixture("bili-ai-zh.srt")).unwrap()
    );
    let subtitle_run = run.log().lines().nth(1).unwrap().to_owned();
    assert!(
        subtitle_run.contains(" --sub-langs zh.*,en.*,ai-zh,ai-en "),
        "{subtitle_run}"
    );
    assert!(subtitle_run.contains(" --cookies "), "{subtitle_run}");

    // YouTube asks for no ai- track and keeps none.
    let run = FetchRun::new("youtube", "video-subs-ai", None);
    run.run().await.unwrap();
    assert_eq!(names(&run.out()), ["manifest.json", "video.mp4"]);
    assert!(run.log().contains(" --sub-langs zh.*,en.* "));
}

#[tokio::test]
async fn running_live_stream_is_a_readable_permanent_failure() {
    let run = FetchRun::new("youtube", "live", None);
    let failure = run.run().await.unwrap_err();
    assert_eq!(failure.exit, StepExit::Permanent);
    assert!(
        failure.message.contains("live stream"),
        "{}",
        failure.message
    );
}

#[tokio::test]
async fn multi_part_title_is_the_video_title_and_the_cookie_goes_away() {
    let run = FetchRun::new("bilibili", "BVmulti", Some("good-cookie"));
    run.run().await.unwrap();
    let manifest = run.manifest();
    assert_eq!(manifest.title.as_deref(), Some("Course"));
    assert_eq!(manifest.meta["title"], MetaValue::Text("Course".into()));
    let log = run.log();
    assert!(log.contains("--cookies "), "{log}");
    assert!(
        log.contains(" -- https://www.bilibili.com/video/BVmulti\n"),
        "{log}"
    );
    assert_eq!(names(run.tmp.path()), Vec::<String>::new());
}

/// Every file under `dir`, recursively.
fn all_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(all_files(&path));
        } else {
            files.push(path);
        }
    }
    files
}

#[tokio::test]
async fn cookie_never_reaches_the_job_dir_and_is_removed_after_a_failure() {
    let run = FetchRun::new("bilibili", "BVgone", Some("secret-cookie"));
    let failure = run.run().await.unwrap_err();
    assert_eq!(failure.exit, StepExit::Permanent);
    assert!(run.log().contains("--cookies "));
    assert_eq!(names(run.tmp.path()), Vec::<String>::new());
    for file in all_files(run.job.path()) {
        let bytes = fs::read(&file).unwrap();
        assert!(
            !String::from_utf8_lossy(&bytes).contains("secret-cookie"),
            "{}",
            file.display()
        );
    }
}

#[tokio::test]
async fn expired_sessdata_exits_30_before_downloading() {
    let run = FetchRun::new("bilibili", "BVany", Some("expired"));
    let failure = run.run().await.unwrap_err();
    assert_eq!(failure.exit, StepExit::Auth);
    assert_eq!(run.log(), "");
    assert_eq!(names(run.tmp.path()), Vec::<String>::new());
}

/// The executor's SIGTERM kills yt-dlp too, and the step can see that before the signal.
#[tokio::test]
async fn a_subtitle_run_killed_by_a_signal_is_retried() {
    let run = FetchRun::new("bilibili", "BVsubs-killed", Some("good-cookie"));
    let failure = run.run().await.unwrap_err();
    assert_eq!(failure.exit, StepExit::Retry, "{}", failure.message);
    // The finished video waits in the cache for the next attempt.
    assert_eq!(names(&run.out()), Vec::<String>::new());
    assert_eq!(names(&run.cache()), ["video.136+140.mp4"]);
    assert_eq!(names(run.tmp.path()), Vec::<String>::new());
}

/// On a slow link only attempts that each continue the last one's part get a video through the
/// step timeout.
#[tokio::test]
async fn the_next_attempt_continues_the_part_a_failed_one_left() {
    for id in ["video-part-fail", "video-part-killed", "BV-part-fail"] {
        let platform = if id.starts_with("BV") {
            "bilibili"
        } else {
            "youtube"
        };
        let run = FetchRun::new(platform, id, None);
        let failure = run.run().await.unwrap_err();
        assert_eq!(failure.exit, StepExit::Retry, "{id}: {}", failure.message);
        assert_eq!(names(&run.cache()), ["video.136+140.mp4.part"], "{id}");
        run.next_attempt(None);
        // The fake fails every fresh download of this id, so only a continued one gets here.
        run.run().await.unwrap();
        let video = fs::read(run.out().join(VIDEO_FILE)).unwrap();
        assert_eq!(String::from_utf8_lossy(&video), "fake video", "{id}");
        assert_eq!(run.manifest().meta["filesize_bytes"], MetaValue::Int(10));
        assert_eq!(names(&run.cache()), Vec::<String>::new(), "{id}");
        // The failed attempt logged one run, this one a video and a subtitle run.
        let video_run = run.log().lines().nth(1).unwrap().to_owned();
        let template = run.cache().join("video.%(format_id)s.%(ext)s");
        assert!(
            video_run.contains(&format!(" -o {} ", template.display())),
            "{id}: {video_run}"
        );
        for flag in ["--no-continue", "--no-part", "--force-overwrites"] {
            assert!(!video_run.contains(flag), "{id}: {video_run}");
        }
    }
}

#[tokio::test]
async fn a_part_of_another_format_is_left_alone_and_removed() {
    let run = FetchRun::new("youtube", "video-fmt18-part-fail", None);
    assert_eq!(run.run().await.unwrap_err().exit, StepExit::Retry);
    assert_eq!(names(&run.cache()), ["video.18.mp4.part"]);
    // The site now serves 136+140, which must not continue format 18's bytes.
    run.next_attempt(Some("video-lang-en-subs-ok"));
    run.run().await.unwrap();
    let video = fs::read(run.out().join(VIDEO_FILE)).unwrap();
    assert_eq!(String::from_utf8_lossy(&video), "fake video");
    assert_eq!(
        names(&run.out()),
        ["manifest.json", "subtitle.srt", "video.mp4"]
    );
    assert_eq!(names(&run.cache()), Vec::<String>::new());
}

/// The step timeout during a remux to mp4 leaves a short but playable mp4 next to the whole
/// original, and yt-dlp would take that mp4 as downloaded.
#[tokio::test]
async fn a_cut_off_remux_is_done_again_from_the_original() {
    let run = FetchRun::new("bilibili", "BV-remux-killed", None);
    assert_eq!(run.run().await.unwrap_err().exit, StepExit::Retry);
    assert_eq!(names(&run.cache()), ["video.80.flv", "video.80.mp4"]);
    run.next_attempt(None);
    run.run().await.unwrap();
    let video = fs::read(run.out().join(VIDEO_FILE)).unwrap();
    assert_eq!(String::from_utf8_lossy(&video), "fake video");
    assert_eq!(names(&run.cache()), Vec::<String>::new());
}

/// `just step` mounts the job directory and out_dir separately, so a rename crosses mounts.
/// /dev/shm stands in for the other mount where it is another filesystem than the temp dir.
#[tokio::test]
async fn the_video_is_copied_when_the_cache_is_on_another_filesystem() {
    use std::os::unix::fs::MetadataExt;
    let mut run = FetchRun::new("youtube", "video-subs-ok", None);
    let Ok(cache) = tempfile::tempdir_in("/dev/shm") else {
        return;
    };
    let dev = |path: &Path| fs::metadata(path).unwrap().dev();
    if dev(cache.path()) == dev(&run.out()) {
        return;
    }
    run.env.cache_dir = Some(cache.path().into());
    run.run().await.unwrap();
    let video = fs::read(run.out().join(VIDEO_FILE)).unwrap();
    assert_eq!(String::from_utf8_lossy(&video), "fake video");
    assert_eq!(names(cache.path()), Vec::<String>::new());
}

#[test]
fn the_download_line_counts_only_this_attempts_bytes() {
    let line = |size, earlier, secs| download_line(size, earlier, Duration::from_secs(secs));
    assert_eq!(
        line(31_200_000, 0, 1384),
        "video-fetch: 31.2 MB in 1384 s (22.5 KB/s)"
    );
    assert_eq!(
        line(31_200_000, 12_000_000, 853),
        "video-fetch: 31.2 MB, 19.2 MB of it in 853 s (22.5 KB/s), the rest from earlier attempts"
    );
    // A video finished by an earlier attempt; a merge's temp file can push the earlier bytes
    // past the size.
    assert_eq!(
        line(31_200_000, 40_000_000, 3),
        "video-fetch: 31.2 MB, 0.0 MB of it in 3 s (0.0 KB/s), the rest from earlier attempts"
    );
    assert_eq!(line(0, 0, 0), "video-fetch: 0.0 MB in 0 s (0.0 KB/s)");
}

/// What SIGTERM does in `fetch`: the download future is dropped mid-run.
#[tokio::test]
async fn dropping_a_running_download_removes_the_cookie() {
    let run = FetchRun::new("bilibili", "BVhang", Some("good-cookie"));
    let stopped = tokio::time::timeout(Duration::from_secs(2), run.run()).await;
    assert!(stopped.is_err(), "the fake yt-dlp should still be running");
    assert!(run.log().contains("--cookies "));
    assert_eq!(names(run.tmp.path()), Vec::<String>::new());
}

/// A finished video-fetch step with optional subtitle files and text meta.
fn fetched_job(
    spoken: &str,
    files: &[(&str, &str, &str)],
    meta: &[(&str, &str)],
) -> tempfile::TempDir {
    let job = tempfile::tempdir().unwrap();
    fs::write(job.path().join("job.json"), job_json("bilibili", "BVlocal")).unwrap();
    let fetch = job.path().join("steps/01-video-fetch");
    fs::create_dir_all(&fetch).unwrap();
    fs::write(fetch.join(VIDEO_FILE), spoken).unwrap();
    let mut manifest = Manifest::default();
    manifest.files.insert("video".into(), VIDEO_FILE.into());
    for (name, file, text) in files {
        fs::write(fetch.join(file), text).unwrap();
        manifest.files.insert(name.to_string(), file.to_string());
    }
    for (key, value) in meta {
        manifest
            .meta
            .insert(key.to_string(), MetaValue::Text(value.to_string()));
    }
    manifest
        .meta
        .insert("duration_ms".into(), MetaValue::Int(60_000));
    write_manifest(&fetch, &manifest).unwrap();
    job
}

fn text(value: &str) -> MetaValue {
    MetaValue::Text(value.into())
}

#[tokio::test]
async fn agy_transcribe_uses_reference_subs_and_caches_and_keeps_manual_zh() {
    let fake_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake");
    let home = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let path_env = format!("{}:/usr/bin:/bin", fake_dir.display());
    let env = vec![
        ("PATH".into(), path_env.into()),
        ("HOME".into(), home.path().into()),
        ("TMPDIR".into(), home.path().into()),
        ("FLORI_CACHE_DIR".into(), cache.path().into()),
    ];

    let en = "1\n00:00:06,586 --> 00:00:09,630\nFAKE_VIDEO_TRANSCRIPT FAKE_VIDEO_EN\n";
    let tw = "1\n00:00:06,586 --> 00:00:09,630\n中文参考翻译\n";
    let job = fetched_job(
        "en",
        &[
            ("manual_subtitle_en", "manual_subtitle_en.srt", en),
            ("manual_subtitle_zh", "manual_subtitle_zh.srt", tw),
        ],
        &[],
    );
    let out = job.path().join("steps/02-video-transcribe.tmp");
    fs::create_dir(&out).unwrap();
    transcribe_with(job.path(), &out, &env).await.unwrap();
    let manifest = pipeline::read_manifest(&out).unwrap();
    assert_eq!(manifest.meta["origin"], text("ai+subtitle"));
    assert_eq!(manifest.meta["language"], text("en"));
    assert_eq!(manifest.meta["windows"], MetaValue::Int(1));
    assert_eq!(manifest.meta["vision"], MetaValue::Bool(true));
    assert_eq!(manifest.files["subtitle_zh"], "subtitle_zh.srt");
    let transcript: Transcript = read_json(&out.join(TRANSCRIPT_JSON)).unwrap();
    assert_eq!(transcript.sections.len(), 1);
    assert_eq!(transcript.sections[0].heading, "Core mechanism");
    assert_eq!(transcript.sections[0].keyframes.len(), 1);

    // Second run hits the window cache without calling agy again.
    let log_before = fs::read_to_string(home.path().join("fake-ai.log")).unwrap();
    assert_eq!(log_before.lines().count(), 1);
    let out2 = job.path().join("steps/02-video-transcribe-2.tmp");
    fs::create_dir(&out2).unwrap();
    transcribe_with(job.path(), &out2, &env).await.unwrap();
    let manifest2 = pipeline::read_manifest(&out2).unwrap();
    assert_eq!(manifest2.meta["vision"], MetaValue::Bool(true));
    let log_after = fs::read_to_string(home.path().join("fake-ai.log")).unwrap();
    assert_eq!(log_after.lines().count(), 1);
}

#[tokio::test]
async fn transcribe_injects_uploader_into_prompt_and_cache_key() {
    let fake_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake");
    let home = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let path_env = format!("{}:/usr/bin:/bin", fake_dir.display());
    let env = vec![
        ("PATH".into(), path_env.into()),
        ("HOME".into(), home.path().into()),
        ("TMPDIR".into(), home.path().into()),
        ("FLORI_CACHE_DIR".into(), cache.path().into()),
    ];
    let sub = "1\n00:00:01,000 --> 00:00:02,000\nFAKE_VIDEO_TRANSCRIPT\n";

    let job = fetched_job(
        "zh",
        &[("subtitle", "subtitle.srt", sub)],
        &[("uploader", "PAKEN财经说")],
    );
    let out = job.path().join("steps/02-video-transcribe.tmp");
    fs::create_dir(&out).unwrap();
    transcribe_with(job.path(), &out, &env).await.unwrap();
    let manifest = pipeline::read_manifest(&out).unwrap();
    assert_eq!(manifest.meta["vision"], MetaValue::Bool(true));

    // A different uploader misses cache and updates the prompt line.
    let job2 = fetched_job(
        "zh",
        &[("subtitle", "subtitle.srt", sub)],
        &[("uploader", "另一个UP主")],
    );
    let out2 = job2.path().join("steps/02-video-transcribe.tmp");
    fs::create_dir(&out2).unwrap();
    transcribe_with(job2.path(), &out2, &env).await.unwrap();

    // Blank uploader is omitted from the prompt.
    let job3 = fetched_job(
        "zh",
        &[("subtitle", "subtitle.srt", sub)],
        &[("uploader", "   ")],
    );
    let out3 = job3.path().join("steps/02-video-transcribe.tmp");
    fs::create_dir(&out3).unwrap();
    transcribe_with(job3.path(), &out3, &env).await.unwrap();

    let log = fs::read_to_string(home.path().join("fake-ai.log")).unwrap();
    let calls: Vec<serde_json::Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(calls.len(), 3, "{log}");
    assert!(
        calls[0]["prompt"]
            .as_str()
            .unwrap()
            .contains("视频标题: BVlocal\nUP主/作者: PAKEN财经说\n")
    );
    assert!(
        calls[1]["prompt"]
            .as_str()
            .unwrap()
            .contains("视频标题: BVlocal\nUP主/作者: 另一个UP主\n")
    );
    assert!(!calls[2]["prompt"].as_str().unwrap().contains("UP主/作者:"));
}

#[tokio::test]
async fn agy_transcribe_reasks_once_on_invalid_json() {
    let fake_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake");
    let home = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let path_env = format!("{}:/usr/bin:/bin", fake_dir.display());
    let env = vec![
        ("PATH".into(), path_env.into()),
        ("HOME".into(), home.path().into()),
        ("TMPDIR".into(), home.path().into()),
        ("FLORI_CACHE_DIR".into(), cache.path().into()),
    ];
    let sub = "1\n00:00:01,000 --> 00:00:02,000\nFAKE_VIDEO_TRANSCRIPT FAKE_VIDEO_BAD_ONCE\n";
    let job = fetched_job("zh", &[("subtitle", "subtitle.srt", sub)], &[]);
    let out = job.path().join("steps/02-video-transcribe.tmp");
    fs::create_dir(&out).unwrap();
    transcribe_with(job.path(), &out, &env).await.unwrap();
    let log = fs::read_to_string(home.path().join("fake-ai.log")).unwrap();
    assert_eq!(log.lines().count(), 2);
}

#[test]
fn ref_subtitles_prefer_manual_order_zh_first_and_label_tracks() {
    let job = fetched_job(
        "zh",
        &[
            ("ai_subtitle_en", "ai_subtitle_en.srt", "en"),
            ("ai_subtitle_zh", "ai_subtitle_zh.srt", "zh"),
        ],
        &[],
    );
    let fetch_dir = job.path().join("steps/01-video-fetch");
    let fetched = pipeline::read_manifest(&fetch_dir).unwrap();
    let tracks = collect_ref_subtitles(&fetch_dir, &fetched, AiTool::Agy);
    let langs: Vec<&str> = tracks.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(langs, ["zh", "en"]);

    let job_manual = fetched_job(
        "zh",
        &[
            ("manual_subtitle_en", "manual_subtitle_en.srt", "en"),
            ("ai_subtitle_zh", "ai_subtitle_zh.srt", "zh"),
        ],
        &[],
    );
    let fetch_dir_m = job_manual.path().join("steps/01-video-fetch");
    let fetched_m = pipeline::read_manifest(&fetch_dir_m).unwrap();
    let langs_m: Vec<String> = collect_ref_subtitles(&fetch_dir_m, &fetched_m, AiTool::Agy)
        .into_iter()
        .map(|(l, _)| l)
        .collect();
    assert_eq!(langs_m, ["en"]);

    let verbose_en: Vec<Segment> = (0..400)
        .map(|i| segment(480_000 + i * 1000, 480_500 + i * 1000, &"x".repeat(40)))
        .collect();
    let zh = vec![segment(485_000, 487_000, "关键中文术语")];
    let tracks = [("zh".into(), zh), ("en".into(), verbose_en)];
    let text = window_ref_text(&tracks, 480_000, 960_000, 0);
    assert!(text.contains("--- 字幕轨 (zh) ---\n[08:05] 关键中文术语"));
    assert!(text.contains("--- 字幕轨 (en) ---\n[08:00] "));
    assert!(text.chars().count() < 16_500);
    let clip_text = window_ref_text(&tracks, 480_000, 960_000, 480_000);
    assert!(clip_text.contains("--- 字幕轨 (zh) ---\n[00:05] 关键中文术语"));
    assert!(clip_text.contains("--- 字幕轨 (en) ---\n[00:00] "));
}

#[test]
fn parse_and_validate_rejects_out_of_window_keyframe_ms() {
    let reply = r#"{"language":"zh","sections":[{"start_ms":480000,"heading":"核心逻辑拆解","paragraphs":["这一节讲解后续推导。"],"keyframes":[{"ms":12000,"caption":"误写成相对窗口的时间戳"}]}]}"#;
    let err = parse_and_validate(reply, 480_000, 960_000, 1_850_912).unwrap_err();
    assert!(err.contains("keyframe ms=12000"), "{err}");
    assert!(err.contains("[480000, 960000]"), "{err}");
}

#[tokio::test]
async fn multi_window_transcribe_slices_clips_and_shifts_timestamps() {
    use std::os::unix::fs::PermissionsExt;

    let fake_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake");
    let bin = tempfile::tempdir().unwrap();
    let ffmpeg = bin.path().join("ffmpeg");
    let log = bin.path().join("ffmpeg.log");
    fs::write(
        &ffmpeg,
        format!(
            "#!/bin/sh\necho \"$*\" >> {}\nfor last; do :; done\nprintf 'clip' > \"$last\"\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&ffmpeg, fs::Permissions::from_mode(0o755)).unwrap();

    let home = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let path_env = format!(
        "{}:{}:/usr/bin:/bin",
        bin.path().display(),
        fake_dir.display()
    );
    let env = vec![
        ("PATH".into(), path_env.into()),
        ("HOME".into(), home.path().into()),
        ("TMPDIR".into(), home.path().into()),
        ("FLORI_CACHE_DIR".into(), cache.path().into()),
    ];

    let sub = "1\n00:00:01,000 --> 00:00:02,000\nFAKE_VIDEO_TRANSCRIPT\n\n\
        2\n00:06:01,000 --> 00:06:02,000\nFAKE_VIDEO_TRANSCRIPT\n";
    let job = fetched_job("zh", &[("subtitle", "subtitle.srt", sub)], &[]);
    let fetch_dir = job.path().join("steps/01-video-fetch");
    let mut fetch_manifest = pipeline::read_manifest(&fetch_dir).unwrap();
    fetch_manifest
        .meta
        .insert("duration_ms".into(), MetaValue::Int(600_000));
    write_manifest(&fetch_dir, &fetch_manifest).unwrap();

    let out = job.path().join("steps/02-video-transcribe.tmp");
    fs::create_dir(&out).unwrap();
    transcribe_with(job.path(), &out, &env).await.unwrap();

    let manifest = pipeline::read_manifest(&out).unwrap();
    assert_eq!(manifest.meta["vision"], MetaValue::Bool(true));

    let calls = fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = calls.lines().collect();
    assert_eq!(lines.len(), 2, "{calls}");
    assert!(lines[0].contains("-ss 0.000 -t 360.000"), "{}", lines[0]);
    assert!(lines[1].contains("-ss 360.000 -t 240.000"), "{}", lines[1]);
    for line in &lines {
        for flag in [
            "fps=1,scale='min(960,iw)':-2",
            "-c:v libx264",
            "-preset veryfast",
            "-crf 27",
            "-c:a aac",
            "-ac 1",
            "-ar 16000",
            "-b:a 32k",
            "-movflags +faststart",
        ] {
            assert!(line.contains(flag), "missing {flag} in: {line}");
        }
    }

    let transcript: Transcript = read_json(&out.join(TRANSCRIPT_JSON)).unwrap();
    assert_eq!(transcript.sections.len(), 2);
    assert_eq!(transcript.sections[0].start_ms, 0);
    assert_eq!(transcript.sections[1].start_ms, 360_000);
    assert_eq!(transcript.sections[1].keyframes[0].ms, 361_000);
}

#[tokio::test]
async fn slice_window_clip_retries_with_tighter_encode_when_oversized() {
    use std::os::unix::fs::PermissionsExt;

    let fake_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake");
    let bin = tempfile::tempdir().unwrap();
    let ffmpeg = bin.path().join("ffmpeg");
    let log = bin.path().join("ffmpeg.log");
    fs::write(
        &ffmpeg,
        format!(
            "#!/bin/sh\necho \"$*\" >> {log}\nfor last; do :; done\nif [ \"$(wc -l < {log})\" -eq 1 ]; then\n  truncate -s 18000001 \"$last\"\nelse\n  printf 'clip' > \"$last\"\nfi\n",
            log = log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&ffmpeg, fs::Permissions::from_mode(0o755)).unwrap();

    let home = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let path_env = format!(
        "{}:{}:/usr/bin:/bin",
        bin.path().display(),
        fake_dir.display()
    );
    let env = vec![
        ("PATH".into(), path_env.into()),
        ("HOME".into(), home.path().into()),
        ("TMPDIR".into(), home.path().into()),
        ("FLORI_CACHE_DIR".into(), cache.path().into()),
    ];

    let sub = "1\n00:00:01,000 --> 00:00:02,000\nFAKE_VIDEO_TRANSCRIPT\n";
    let job = fetched_job("zh", &[("subtitle", "subtitle.srt", sub)], &[]);
    // Make source file > 18 MB (sparse) so single-window agy triggers slice_window_clip.
    fs::OpenOptions::new()
        .write(true)
        .open(job.path().join("steps/01-video-fetch").join(VIDEO_FILE))
        .unwrap()
        .set_len(18_000_001)
        .unwrap();
    let out = job.path().join("steps/02-video-transcribe.tmp");
    fs::create_dir(&out).unwrap();
    transcribe_with(job.path(), &out, &env).await.unwrap();

    let calls = fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = calls.lines().collect();
    assert_eq!(lines.len(), 2, "{calls}");
    assert!(
        lines[0].contains("fps=1,scale='min(960,iw)':-2"),
        "{}",
        lines[0]
    );
    assert!(lines[0].contains("-crf 27"), "{}", lines[0]);
    assert!(lines[0].contains("-b:a 32k"), "{}", lines[0]);
    assert!(
        lines[1].contains("fps=1,scale='min(768,iw)':-2"),
        "{}",
        lines[1]
    );
    assert!(lines[1].contains("-c:v libx264"), "{}", lines[1]);
    assert!(lines[1].contains("-crf 32"), "{}", lines[1]);
    assert!(lines[1].contains("-b:a 24k"), "{}", lines[1]);
}

#[tokio::test]
async fn frames_skip_fallback_scan_only_when_vision_is_true() {
    use std::os::unix::fs::PermissionsExt;

    let bin = tempfile::tempdir().unwrap();
    let ffmpeg = bin.path().join("ffmpeg");
    let log = bin.path().join("ffmpeg.log");
    fs::write(
        &ffmpeg,
        format!(
            concat!(
                "#!/usr/bin/env python3\n",
                "import sys\n",
                "args = sys.argv[1:]\n",
                "with open({log:?}, 'a') as f:\n",
                "    f.write(' '.join(args) + '\\n')\n",
                "if args[-1] == 'pipe:1':\n",
                "    sys.stderr.write('[Parsed_showinfo_1 @ 0x0] n:0 pts:0 pts_time:0.500\\n')\n",
                "    sys.stdout.buffer.write(b'\\x10' * 512 + b'\\xf0' * 512)\n",
                "else:\n",
                "    with open(args[-1], 'wb') as out:\n",
                "        out.write(b'\\xff\\xd8\\xff\\xd9')\n",
            ),
            log = log.to_string_lossy()
        ),
    )
    .unwrap();
    fs::set_permissions(&ffmpeg, fs::Permissions::from_mode(0o755)).unwrap();

    let ffmpeg = &ffmpeg;
    let run_case = |vision: Option<bool>| async move {
        let job = tempfile::tempdir().unwrap();
        fs::write(
            job.path().join("job.json"),
            job_json("bilibili", "BVframes"),
        )
        .unwrap();
        let fetch = job.path().join("steps/01-video-fetch");
        fs::create_dir_all(&fetch).unwrap();
        fs::copy(fixture("local-video.mp4"), fetch.join(VIDEO_FILE)).unwrap();
        let mut fetch_manifest = Manifest::default();
        fetch_manifest
            .files
            .insert("video".into(), VIDEO_FILE.into());
        fetch_manifest
            .meta
            .insert("duration_ms".into(), MetaValue::Int(3_000));
        write_manifest(&fetch, &fetch_manifest).unwrap();

        let transcribe = job.path().join("steps/02-video-transcribe");
        fs::create_dir_all(&transcribe).unwrap();
        let transcript = Transcript {
            language: Some("zh".into()),
            sections: vec![TranscriptSection {
                start_ms: 0,
                heading: "纯口播段落".into(),
                paragraphs: vec!["没有规划关键帧的内容。".into()],
                keyframes: vec![],
            }],
        };
        pipeline::write_json(&transcribe.join(TRANSCRIPT_JSON), &transcript).unwrap();
        let mut transcribe_manifest = Manifest::default();
        transcribe_manifest
            .files
            .insert("transcript_json".into(), TRANSCRIPT_JSON.into());
        if let Some(v) = vision {
            transcribe_manifest
                .meta
                .insert("vision".into(), MetaValue::Bool(v));
        }
        write_manifest(&transcribe, &transcribe_manifest).unwrap();

        let out = job.path().join("steps/03-video-frames.tmp");
        fs::create_dir(&out).unwrap();
        frames_with(job.path(), &out, ffmpeg).await.unwrap();
        pipeline::read_manifest(&out).unwrap()
    };

    let with_vision = run_case(Some(true)).await;
    assert!(
        with_vision.assets.is_empty(),
        "expected no fallback assets when vision=true, got {:?}",
        with_vision.assets
    );
    assert!(!log.exists(), "vision=true must not invoke ffmpeg");

    let without_vision = run_case(Some(false)).await;
    assert_eq!(without_vision.assets, vec!["frame-500.jpg"]);

    let missing_vision = run_case(None).await;
    assert_eq!(missing_vision.assets, vec!["frame-500.jpg"]);

    let calls = fs::read_to_string(&log).unwrap();
    assert_eq!(calls.lines().count(), 4, "{calls}");
}

#[tokio::test]
async fn codex_transcribe_refines_reference_subs_and_rejects_missing_subs() {
    let fake_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake");
    let home = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let path_env = format!("{}:/usr/bin:/bin", fake_dir.display());
    let env = vec![
        ("PATH".into(), path_env.into()),
        ("HOME".into(), home.path().into()),
        ("TMPDIR".into(), home.path().into()),
        ("FLORI_CACHE_DIR".into(), cache.path().into()),
    ];

    let sub = "1\n00:00:01,000 --> 00:00:02,000\n{\"language\":\"zh\",\"sections\":[{\"start_ms\":0,\"heading\":\"参考字幕整理\",\"paragraphs\":[\"这里是整理后的段落。\"],\"keyframes\":[]}]}\n";
    let job = fetched_job("zh", &[("subtitle", "subtitle.srt", sub)], &[]);
    let mut spec = pipeline::read_job(job.path()).unwrap();
    spec.ai.transcribe_tool = Some(pipeline::AiTool::Codex);
    spec.ai.model_transcribe = Some("gpt-6.3-astra".into());
    pipeline::write_json(&job.path().join(pipeline::JOB_FILE), &spec).unwrap();
    let out = job.path().join("steps/02-video-transcribe.tmp");
    fs::create_dir(&out).unwrap();
    // fake codex echoes what follows ---FLORI-INPUT---, so pass a direct JSON output via fake/codex isn't needed if we check error on missing subtitles first.
    let no_sub = fetched_job("zh", &[], &[]);
    let mut no_sub_spec = pipeline::read_job(no_sub.path()).unwrap();
    no_sub_spec.ai.transcribe_tool = Some(pipeline::AiTool::Codex);
    no_sub_spec.ai.model_transcribe = Some("gpt-6.3-astra".into());
    pipeline::write_json(&no_sub.path().join(pipeline::JOB_FILE), &no_sub_spec).unwrap();
    let no_sub_out = no_sub.path().join("steps/02-video-transcribe.tmp");
    fs::create_dir(&no_sub_out).unwrap();
    let err = transcribe_with(no_sub.path(), &no_sub_out, &env)
        .await
        .unwrap_err();
    assert_eq!(err.exit, pipeline::StepExit::Permanent);
    assert!(err.message.contains("agy"), "{}", err.message);

    // Replace codex on PATH with a minimal fake returning valid transcript JSON.
    use std::os::unix::fs::PermissionsExt;
    let bin = tempfile::tempdir().unwrap();
    let codex = bin.path().join("codex");
    fs::write(
        &codex,
        "#!/bin/sh\nout=''\nprev=''\nfor a in \"$@\"; do\n  if [ \"$prev\" = '--output-last-message' ]; then out=\"$a\"; fi\n  prev=\"$a\"\ndone\ncat > /dev/null\nprintf '%s\\n' '{\"language\":\"zh\",\"sections\":[{\"start_ms\":0,\"heading\":\"字幕校对节\",\"paragraphs\":[\"由 codex 整理。\"],\"keyframes\":[]}]}' > \"$out\"\n",
    )
    .unwrap();
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();
    let codex_env = vec![
        (
            "PATH".into(),
            format!(
                "{}:{}:/usr/bin:/bin",
                bin.path().display(),
                fake_dir.display()
            )
            .into(),
        ),
        ("HOME".into(), home.path().into()),
        ("TMPDIR".into(), home.path().into()),
        ("FLORI_CACHE_DIR".into(), cache.path().into()),
    ];
    transcribe_with(job.path(), &out, &codex_env).await.unwrap();
    let manifest = pipeline::read_manifest(&out).unwrap();
    assert_eq!(manifest.meta["tool"], text("codex"));
    assert_eq!(manifest.meta["origin"], text("ai+subtitle"));
    assert_eq!(manifest.meta["model"], text("gpt-6.3-astra"));
    assert_eq!(manifest.meta["vision"], MetaValue::Bool(true));
    let transcript: Transcript = read_json(&out.join(TRANSCRIPT_JSON)).unwrap();
    assert_eq!(transcript.sections[0].heading, "字幕校对节");
}

#[test]
fn roi_dedup_keeps_same_template_tables_and_drops_same_slide_with_minor_noise() {
    let base: Vec<u8> = (0..ROI_SIDE * ROI_SIDE)
        .map(|i| ((i * 7 + (i / ROI_SIDE) * 13) % 220 + 20) as u8)
        .collect();
    let mut same_slide = base
        .iter()
        .enumerate()
        .map(|(i, &p)| p.saturating_add((i % 3) as u8))
        .collect::<Vec<_>>();
    for dy in 0..8 {
        for dx in 0..8 {
            same_slide[dy * ROI_SIDE + dx] = same_slide[dy * ROI_SIDE + dx].wrapping_add(40);
        }
    }
    assert!(is_roi_duplicate(&same_slide, std::slice::from_ref(&base)));

    let mut next_quarter = base.clone();
    for &(bx, by) in &[(2, 2), (3, 2), (4, 3)] {
        for dy in 0..8 {
            for dx in 0..8 {
                let idx = (by * 8 + dy) * ROI_SIDE + (bx * 8 + dx);
                next_quarter[idx] = next_quarter[idx].saturating_add(30);
            }
        }
    }
    assert!(!is_roi_duplicate(&next_quarter, &[base]));
}

#[test]
fn chinese_title_filters_bilibili_mt_english_ai_subtitle_and_snaps_clause_boundaries() {
    let job = fetched_job(
        "zh",
        &[
            ("ai_subtitle_en", "ai_subtitle_en.srt", "en"),
            ("ai_subtitle_zh", "ai_subtitle_zh.srt", "zh"),
        ],
        &[],
    );
    let fetch_dir = job.path().join("steps/01-video-fetch");
    let mut fetched = pipeline::read_manifest(&fetch_dir).unwrap();
    fetched.title = Some("福建老哥坐庄记".into());
    let tracks = collect_ref_subtitles(&fetch_dir, &fetched, AiTool::Agy);
    let langs: Vec<&str> = tracks.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(langs, ["zh"]);

    // Non-agy text-only tools keep both tracks in case a Chinese-titled video has English audio.
    let codex_tracks = collect_ref_subtitles(&fetch_dir, &fetched, AiTool::Codex);
    let codex_langs: Vec<&str> = codex_tracks.iter().map(|(l, _)| l.as_str()).collect();
    assert_eq!(codex_langs, ["zh", "en"]);

    // If a Chinese-titled video only has `ai_subtitle_en`, `en` is preserved even for `agy`.
    let en_only_job = fetched_job("zh", &[("ai_subtitle_en", "ai_subtitle_en.srt", "en")], &[]);
    let en_only_dir = en_only_job.path().join("steps/01-video-fetch");
    let mut en_only_fetched = pipeline::read_manifest(&en_only_dir).unwrap();
    en_only_fetched.title = Some("【中字】英文演讲".into());
    let en_only_tracks = collect_ref_subtitles(&en_only_dir, &en_only_fetched, AiTool::Agy);
    assert_eq!(en_only_tracks.len(), 1);
    assert_eq!(en_only_tracks[0].0, "en");

    let zero_gap = [
        segment(355_000, 358_000, "关于这只股票的前期横盘走势"),
        segment(358_000, 360_050, "虽然表面上看成交量并不算大"),
        segment(360_050, 363_000, "但底仓其实已经悄悄建好了"),
        segment(363_000, 367_000, "到了3月15日主力正式开始拉抬"),
    ];
    assert_eq!(
        plan_windows_with_cues(600_000, &zero_gap),
        [(0, 363_000), (363_000, 600_000)]
    );

    // Subordinate pre-clauses ("分析完庄家的选股逻辑") must not be cut right before "接下来…".
    let pre_clause = [
        segment(355_080, 356_630, "背后就有这层逻辑"),
        segment(356_630, 358_410, "分析完庄家的选股逻辑"),
        segment(358_410, 361_049, "接下来我们正式进入操盘环节的解读"),
    ];
    assert_eq!(
        plan_windows_with_cues(600_000, &pre_clause),
        [(0, 356_630), (356_630, 600_000)]
    );

    // A >=300ms pause right after a dangling conjunction ("虽然") must not override a clean
    // zero-gap clause boundary ("接下来…").
    let dangling_pause = [
        segment(356_000, 359_000, "这一阶段的走势确实比较罕见。"),
        segment(359_000, 360_000, "接下来我们再拆解下一组实验数据，虽然"),
        segment(360_450, 364_000, "样本规模不大但趋势已经很明显"),
    ];
    assert_eq!(
        plan_windows_with_cues(600_000, &dangling_pause),
        [(0, 359_000), (359_000, 600_000)]
    );

    let long_gap = [
        segment(357_000, 359_000, "其次是刘某被同伙给出卖了"),
        segment(361_200, 364_000, "借钱给他的人全都指认"),
    ];
    assert_eq!(
        plan_windows_with_cues(600_000, &long_gap),
        [(0, 359_200), (359_200, 600_000)]
    );

    let prior = vec![TranscriptSection {
        start_ms: 0,
        heading: "第一阶段机制与背景梳理".into(),
        paragraphs: vec![
            "首段背景交代。".into(),
            "末尾自然段用于跨窗衔接校对。".into(),
        ],
        keyframes: vec![],
    }];
    let ctx = build_prev_context(&prior);
    assert!(ctx.contains("第一阶段机制与背景梳理"), "{ctx}");
    assert!(ctx.contains("末尾自然段用于跨窗衔接校对。"), "{ctx}");
}
