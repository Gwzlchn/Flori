//! video-transcribe: reads video.mp4 natively via `agy` in <= 6-minute windows (with optional
//! downloaded subtitles as reference) and writes semantic transcript.json with headings,
//! multi-paragraph prose, and planned high-information keyframes.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::process::Command;

use super::{
    PlannedFrame, Segment, Transcript, TranscriptSection,
    fetch::{AI_SUBTITLE, MANUAL_SUBTITLE, SUBTITLE_ZH_FILE},
    push_text,
};
use crate::{
    ai::{self, Env, INPUT_MARKER, Image},
    pipeline::{
        self, AiTool, Manifest, MetaValue, PromptName, StepFailure, StepName, StepResult, clock,
        prior_step, step_file, write_json, write_manifest,
    },
    prompts::Prompt,
};

pub(super) const TRANSCRIPT_JSON: &str = "transcript.json";
const DEFAULT_AGY_VIDEO_MODEL: &str = "gemini-helium-high";
const DEFAULT_CODEX_VIDEO_MODEL: &str = "gpt-6.3-astra";
const DEFAULT_CLAUDE_VIDEO_MODEL: &str = "claude-sonnet-5-5";
const MAX_SAMPLED_FRAMES: usize = 16;
/// 6-minute window: at 1 FPS this is 360 frames, safely under agy's 600-frame window cap.
const WINDOW_MS: u64 = 360_000;
/// A trailing sliver shorter than 90s merges into the previous window (max 450s < 600 frames).
const MERGE_TAIL_MS: u64 = 90_000;
/// Search radius around a raw window boundary to snap to a subtitle pause.
const SNAP_TOLERANCE_MS: u64 = 15_000;
/// Preferred minimum silence gap between adjacent subtitle cues when snapping a cut point.
const MIN_PAUSE_GAP_MS: u64 = 300;
/// Gaps at least this wide may hide speech dropped by Bilibili ASR; cut near `prev.end_ms` so any
/// uncaptioned sentence stays intact at the start of the next window instead of splitting in half.
const LONG_GAP_MS: u64 = 1_500;
const LONG_GAP_PAD_MS: u64 = 200;
const PREV_TAIL_CHARS: usize = 120;
const WINDOW_TIMEOUT: Duration = Duration::from_secs(900);
const MAX_KEYFRAMES_PER_SECTION: usize = 6;
const VALID_LANGS: &[&str] = &["zh", "en", "ja", "ko", "other"];
const FEEDBACK_MARKER: &str = "---FLORI-FEEDBACK---";
/// Small tolerance for model-reported start_ms around window boundaries.
const BOUNDARY_DRIFT_MS: u64 = 5_000;
/// Reference subtitle characters sent per window.
const MAX_REF_CHARS: usize = 16_000;
/// Keep direct and sliced video clips safely below agy's 24 MiB inline media cap.
const MAX_DIRECT_VIDEO_BYTES: u64 = 18_000_000;

const PRIMARY_SLICE_ARGS: &[&str] = &[
    "-map",
    "0:v:0",
    "-map",
    "0:a:0?",
    "-vf",
    "fps=1,scale='min(960,iw)':-2",
    "-c:v",
    "libx264",
    "-preset",
    "veryfast",
    "-crf",
    "27",
    "-c:a",
    "aac",
    "-ac",
    "1",
    "-ar",
    "16000",
    "-b:a",
    "32k",
    "-movflags",
    "+faststart",
];
const TIGHT_SLICE_ARGS: &[&str] = &[
    "-map",
    "0:v:0",
    "-map",
    "0:a:0?",
    "-vf",
    "fps=1,scale='min(768,iw)':-2",
    "-c:v",
    "libx264",
    "-preset",
    "veryfast",
    "-crf",
    "32",
    "-c:a",
    "aac",
    "-ac",
    "1",
    "-ar",
    "16000",
    "-b:a",
    "24k",
    "-movflags",
    "+faststart",
];

fn default_transcribe_model(tool: AiTool) -> &'static str {
    match tool {
        AiTool::Agy => DEFAULT_AGY_VIDEO_MODEL,
        AiTool::Codex => DEFAULT_CODEX_VIDEO_MODEL,
        AiTool::Claude => DEFAULT_CLAUDE_VIDEO_MODEL,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WindowOutput {
    pub(super) language: String,
    pub(super) sections: Vec<TranscriptSection>,
}

pub async fn transcribe(job_dir: &Path, out_dir: &Path) -> StepResult {
    ai::until_terminated(transcribe_with(job_dir, out_dir, &ai::inherited())).await
}

pub(crate) async fn transcribe_with(job_dir: &Path, out_dir: &Path, env: &Env) -> StepResult {
    let job = pipeline::read_job(job_dir)?;
    let (fetch_dir, fetched) = prior_step(job_dir, StepName::VideoFetch)?;
    let video = step_file(job_dir, StepName::VideoFetch, "video")?;
    let title = fetched
        .title
        .clone()
        .unwrap_or_else(|| job.source.id.clone());
    let uploader = match fetched.meta.get("uploader") {
        Some(MetaValue::Text(u)) if !u.trim().is_empty() => Some(u.trim()),
        _ => None,
    };
    let duration_ms = match fetched.meta.get("duration_ms") {
        Some(MetaValue::Int(ms)) if *ms > 0 => *ms as u64,
        _ => probe_duration_ms(&video).await.unwrap_or(0),
    };
    let tool = job.ai.transcribe_tool.unwrap_or(AiTool::Agy);
    let ref_tracks = collect_ref_subtitles(&fetch_dir, &fetched, tool);
    let has_ref_subs = !ref_tracks.is_empty();
    let ref_cues: Vec<(String, Vec<Segment>)> = ref_tracks
        .into_iter()
        .map(|(lang, path)| {
            let cues = fs::read_to_string(path)
                .map(|text| parse_srt(&text))
                .unwrap_or_default();
            (lang, cues)
        })
        .collect();
    let video_size = fs::metadata(&video).map_or(0, |m| m.len());
    let model = job
        .ai
        .model_transcribe
        .clone()
        .unwrap_or_else(|| default_transcribe_model(tool).to_owned());
    let instructions = Prompt::load(env, PromptName::VideoTranscribe)?.instructions();
    let cache_dir = env_value_in(env, "FLORI_CACHE_DIR").map(PathBuf::from);
    if let Some(dir) = &cache_dir {
        fs::create_dir_all(dir)?;
    }

    let primary_cues = ref_cues.first().map_or(&[][..], |(_, c)| c.as_slice());
    let windows = plan_windows_with_cues(duration_ms, primary_cues);
    let slice_clips =
        tool == AiTool::Agy && (windows.len() > 1 || video_size > MAX_DIRECT_VIDEO_BYTES);
    let mut all_sections: Vec<TranscriptSection> = Vec::new();
    let mut lang_chars: BTreeMap<String, usize> = BTreeMap::new();
    let mut all_windows_have_vision = !windows.is_empty();
    for (idx, &(start_ms, end_ms)) in windows.iter().enumerate() {
        let label = format!(
            "window {}/{} [{}-{}]",
            idx + 1,
            windows.len(),
            clock(start_ms),
            clock(end_ms)
        );
        let offset_ms = if slice_clips { start_ms } else { 0 };
        let ref_text = window_ref_text(&ref_cues, start_ms, end_ms, offset_ms);
        let prev_context = build_prev_context(&all_sections);
        let (output, has_vision) = transcribe_window(
            env,
            tool,
            &model,
            &instructions,
            &title,
            uploader,
            &prev_context,
            &video,
            video_size,
            start_ms,
            end_ms,
            duration_ms,
            slice_clips,
            &ref_text,
            cache_dir.as_deref(),
            &label,
        )
        .await?;
        all_windows_have_vision &= has_vision;
        let chars: usize = output
            .sections
            .iter()
            .flat_map(|s| s.paragraphs.iter())
            .map(|p| p.chars().count())
            .sum();
        *lang_chars.entry(output.language).or_insert(0) += chars;
        all_sections.extend(output.sections);
    }

    let language = lang_chars
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(lang, _)| lang)
        .unwrap_or_else(|| "unknown".to_owned());
    // Ensure global non-decreasing order across window joins.
    all_sections.sort_by_key(|s| s.start_ms);

    let transcript = Transcript {
        language: Some(language.clone()),
        sections: all_sections,
    };
    write_json(&out_dir.join(TRANSCRIPT_JSON), &transcript)?;
    let mut files = BTreeMap::from([("transcript_json".into(), TRANSCRIPT_JSON.into())]);
    // If yt-dlp did not know the spoken language and saved manual_subtitle_zh.srt, keep it as a
    // human Chinese translation when the video itself turned out not to be Chinese.
    if language != "zh"
        && !fetched.files.contains_key("subtitle_zh")
        && let Some(zh_rel) = fetched.files.get(&format!("{MANUAL_SUBTITLE}zh"))
    {
        fs::copy(fetch_dir.join(zh_rel), out_dir.join(SUBTITLE_ZH_FILE))?;
        files.insert("subtitle_zh".into(), SUBTITLE_ZH_FILE.into());
    }
    let origin = if has_ref_subs { "ai+subtitle" } else { "ai" };
    let meta = BTreeMap::from([
        ("origin".into(), MetaValue::Text(origin.into())),
        ("tool".into(), MetaValue::Text(tool.as_str().into())),
        ("language".into(), MetaValue::Text(language)),
        ("model".into(), MetaValue::Text(model)),
        ("windows".into(), MetaValue::Int(windows.len() as i64)),
        (
            "sections".into(),
            MetaValue::Int(transcript.sections.len() as i64),
        ),
        ("vision".into(), MetaValue::Bool(all_windows_have_vision)),
    ]);
    let manifest = Manifest {
        title: None,
        files,
        assets: Vec::new(),
        meta,
    };
    write_manifest(out_dir, &manifest)?;
    Ok(())
}

/// Splits `[0, duration_ms)` into windows of roughly `WINDOW_MS`; merges a short tail (< 90s)
/// into the preceding window so the last call is never a tiny fragment.
#[cfg(test)]
pub(super) fn plan_windows(duration_ms: u64) -> Vec<(u64, u64)> {
    plan_windows_with_cues(duration_ms, &[])
}

/// Like [`plan_windows`], snapping each internal boundary within `±SNAP_TOLERANCE_MS` to a pause
/// between adjacent non-overlapping subtitle cues (preferring a clean pause >= `MIN_PAUSE_GAP_MS`,
/// cutting near `prev.end_ms` on multi-second gaps that may hide uncaptioned speech, and scoring
/// clause boundaries when zero-gap ASR cues leave no silence).
pub(super) fn plan_windows_with_cues(duration_ms: u64, cues: &[Segment]) -> Vec<(u64, u64)> {
    if duration_ms == 0 {
        return vec![(0, WINDOW_MS)];
    }
    let mut windows = Vec::new();
    let mut start = 0;
    while start < duration_ms {
        let raw_end = (start + WINDOW_MS).min(duration_ms);
        let end = if duration_ms - raw_end < MERGE_TAIL_MS {
            duration_ms
        } else if !cues.is_empty() {
            let low = raw_end
                .saturating_sub(SNAP_TOLERANCE_MS)
                .max(start + 60_000);
            let high = (raw_end + SNAP_TOLERANCE_MS).min(duration_ms.saturating_sub(MERGE_TAIL_MS));
            // Non-dangling pauses >= MIN_PAUSE_GAP_MS: (gap, -dist). Dangling pauses (score < 0)
            // are excluded here so they never override a clean zero-gap clause boundary.
            let mut best_pause: Option<((u64, i64), u64)> = None;
            // Fallback across all in-range boundaries: (semantic_score, gap, -dist).
            let mut best_boundary: Option<((i32, u64, i64), u64)> = None;
            for pair in cues.windows(2) {
                let (prev, next) = (&pair[0], &pair[1]);
                if next.start_ms < prev.end_ms {
                    continue;
                }
                let gap = next.start_ms - prev.end_ms;
                let cut_ms = if gap >= LONG_GAP_MS {
                    prev.end_ms + LONG_GAP_PAD_MS
                } else {
                    prev.end_ms + gap / 2
                };
                if cut_ms < low || cut_ms > high {
                    continue;
                }
                let score = cue_boundary_score(&prev.text, &next.text);
                let neg_dist = -(cut_ms.abs_diff(raw_end) as i64);
                if gap >= MIN_PAUSE_GAP_MS && score >= 0 {
                    let key = (gap, neg_dist);
                    if best_pause.is_none_or(|(best_key, _)| key > best_key) {
                        best_pause = Some((key, cut_ms));
                    }
                }
                let b_key = (score, gap, neg_dist);
                if best_boundary.is_none_or(|(best_key, _)| b_key > best_key) {
                    best_boundary = Some((b_key, cut_ms));
                }
            }
            best_pause
                .map(|(_, cut)| cut)
                .or(best_boundary.map(|(_, cut)| cut))
                .unwrap_or(raw_end)
        } else {
            raw_end
        };
        windows.push((start, end));
        start = end;
    }
    windows
}

/// Heuristic sentence-boundary score for zero-gap ASR subtitle pairs: penalizes dangling
/// conjunctions at the end of `prev`, rewards topic transitions at the start of `next` and
/// sentence-ending particles or punctuation at the end of `prev`.
fn cue_boundary_score(prev: &str, next: &str) -> i32 {
    const DANGLING_SUFFIXES: &[&str] = &[
        "虽然",
        "因为",
        "由于",
        "如果",
        "要是",
        "假如",
        "不仅",
        "不但",
        "而且",
        "并且",
        "但是",
        "不过",
        "可是",
        "所以",
        "因此",
        "加上",
        "以及",
        "或者",
        "还是",
        "不得不说",
        "值得一提",
        "根据",
        "按照",
        "通过",
        "对于",
        "关于",
        "除了",
    ];
    const TOPIC_PREFIXES: &[&str] = &[
        "接下来",
        "回归正题",
        "我们回归",
        "我们正式",
        "到了",
        "时间来到",
        "等到了",
        "再来看",
        "先来看",
        "最后我们",
        "首先",
        "其次",
        "最后",
        "第一点",
        "第二点",
        "第三点",
        "一是",
        "二是",
        "三是",
        "四是",
        "除此之外",
        "值得一提",
        "不过好在",
        "不过话说",
        "更有意思",
        "有意思的是",
        "这里有",
        "这里给",
        "这里再",
        "顺便",
        "视频最后",
        "又到了",
        "看到这",
        "综合看",
        "说干就干",
        "当然了",
        "话说回来",
        "与此同时",
    ];
    const END_PARTICLES: &[&str] = &[
        "了", "呢", "吗", "吧", "啊", "而已", "罢了", "完毕", "结束", "解读", "准备",
    ];
    // Subordinate temporal pre-clauses like "分析完庄家的选股逻辑" belong to the following
    // main clause ("接下来我们正式进入…") and must not be stranded at the end of a window.
    const PRE_CLAUSE_PREFIXES: &[&str] = &[
        "分析完",
        "介绍完",
        "讲完",
        "说完",
        "看完",
        "聊完",
        "解释完",
        "盘点完",
        "回顾完",
        "拆解完",
        "梳理完",
    ];
    let p = prev.trim();
    let n = next.trim();
    if p.ends_with([',', '，', '、', '：', ':'])
        || DANGLING_SUFFIXES.iter().any(|s| p.ends_with(s))
        || (!p.contains(['。', '！', '？', '!', '?'])
            && p.chars().count() <= 18
            && PRE_CLAUSE_PREFIXES.iter().any(|pre| p.starts_with(pre)))
    {
        return -2;
    }
    let mut score = 0;
    if TOPIC_PREFIXES.iter().any(|pre| n.starts_with(pre)) {
        score += 2;
    }
    if p.ends_with(['。', '！', '？', '!', '?']) || END_PARTICLES.iter().any(|suf| p.ends_with(suf))
    {
        score += 1;
    }
    score
}

pub(super) fn build_prev_context(prior_sections: &[TranscriptSection]) -> String {
    let Some(last) = prior_sections.last() else {
        return String::new();
    };
    let headings: Vec<&str> = prior_sections
        .iter()
        .map(|s| s.heading.trim())
        .filter(|h| !h.is_empty())
        .collect();
    let tail_para = last.paragraphs.last().map_or("", |p| p.trim());
    let chars: Vec<char> = tail_para.chars().collect();
    let tail: String = chars[chars.len().saturating_sub(PREV_TAIL_CHARS)..]
        .iter()
        .collect();
    let mut out = String::from(
        "\n\n前序窗口衔接参考(仅供统一人物/机构/术语写法及判断句界;若本窗开头原声与上一窗末尾文字重叠,请直接顺接后续新内容,严禁重复输出):\n",
    );
    if !headings.is_empty() {
        out.push_str(&format!("- 已出小标题: {}\n", headings.join(" / ")));
    }
    if !tail.is_empty() {
        out.push_str(&format!("- 上一窗末尾原文: {tail}"));
    }
    out
}

pub(super) fn collect_ref_subtitles(
    fetch_dir: &Path,
    fetched: &Manifest,
    tool: AiTool,
) -> Vec<(String, PathBuf)> {
    if let Some(sub) = fetched.files.get("subtitle") {
        let lang = match fetched.meta.get("subtitle_language") {
            Some(MetaValue::Text(l)) => l.clone(),
            _ => "original".into(),
        };
        return vec![(lang, fetch_dir.join(sub))];
    }
    let collect = |prefix: &str| -> Vec<(String, PathBuf)> {
        let mut tracks: Vec<(String, PathBuf)> = fetched
            .files
            .iter()
            .filter_map(|(name, rel)| {
                name.strip_prefix(prefix)
                    .map(|lang| (lang.to_owned(), fetch_dir.join(rel)))
            })
            .collect();
        tracks.sort_by(|a, b| (a.0 != "zh", &a.0).cmp(&(b.0 != "zh", &b.0)));
        tracks
    };
    let manual = collect(MANUAL_SUBTITLE);
    if !manual.is_empty() {
        return manual;
    }
    let mut ai = collect(AI_SUBTITLE);
    // Bilibili often serves `ai-zh` (Chinese ASR) alongside `ai-en` (machine-translated English)
    // for Chinese videos; in `agy` mode (which listens directly to original audio anyway),
    // dropping the MT English track preserves the full subtitle budget for Chinese ASR while
    // leaving text-only `codex`/`claude` fallback with both tracks on Chinese-titled English reposts.
    let chinese_title = fetched.title.as_deref().is_some_and(super::fetch::chinese);
    if tool == AiTool::Agy && chinese_title && ai.iter().any(|(lang, _)| lang == "zh") {
        ai.retain(|(lang, _)| lang == "zh");
    }
    ai
}

pub(super) fn window_ref_text(
    tracks: &[(String, Vec<Segment>)],
    start_ms: u64,
    end_ms: u64,
    offset_ms: u64,
) -> String {
    let per_track = MAX_REF_CHARS / tracks.len().max(1);
    let label_tracks = tracks.len() > 1;
    let mut blocks = Vec::new();
    for (lang, cues) in tracks {
        let mut lines = Vec::new();
        let mut chars = 0;
        for cue in cues {
            if cue.start_ms < start_ms || cue.start_ms >= end_ms {
                continue;
            }
            let line = format!(
                "[{}] {}",
                clock(cue.start_ms.saturating_sub(offset_ms)),
                cue.text.trim()
            );
            chars += line.chars().count() + 1;
            if chars > per_track {
                break;
            }
            lines.push(line);
        }
        if !lines.is_empty() {
            if label_tracks {
                blocks.push(format!("--- 字幕轨 ({lang}) ---\n{}", lines.join("\n")));
            } else {
                blocks.push(lines.join("\n"));
            }
        }
    }
    blocks.join("\n\n")
}

#[allow(clippy::too_many_arguments)]
async fn transcribe_window(
    env: &Env,
    tool: AiTool,
    model: &str,
    instructions: &str,
    title: &str,
    uploader: Option<&str>,
    prev_context: &str,
    video: &Path,
    video_size: u64,
    start_ms: u64,
    end_ms: u64,
    duration_ms: u64,
    slice_clips: bool,
    ref_text: &str,
    cache_dir: Option<&Path>,
    label: &str,
) -> Result<(WindowOutput, bool), StepFailure> {
    if tool != AiTool::Agy && ref_text.trim().is_empty() {
        return Err(StepFailure::permanent(format!(
            "{tool} CLI 暂不支持无字幕视频原声直读,请将转写引擎设为 agy"
        )));
    }
    let clip_dur_ms = end_ms.saturating_sub(start_ms);
    let uploader_line = uploader
        .map(|u| format!("UP主/作者: {u}\n"))
        .unwrap_or_default();
    let ref_block = if ref_text.is_empty() {
        String::new()
    } else {
        format!("\n\n参考字幕(仅供辅助定位和校对,以原声与画面为准):\n{ref_text}")
    };
    let cache_path = cache_dir.map(|dir| {
        let mut hash = Sha256::new();
        for piece in [
            tool.as_str(),
            instructions,
            model,
            &start_ms.to_string(),
            &end_ms.to_string(),
            &video_size.to_string(),
            ref_text,
        ] {
            hash.update(piece.len().to_le_bytes());
            hash.update(piece);
        }
        if let Some(u) = uploader {
            hash.update(u.len().to_le_bytes());
            hash.update(u);
        }
        if !prev_context.is_empty() {
            hash.update(prev_context.len().to_le_bytes());
            hash.update(prev_context);
        }
        let key: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        dir.join(format!("{key}.json"))
    });
    if let Some(path) = &cache_path
        && let Ok(text) = fs::read_to_string(path)
        && let Ok(valid) = parse_and_validate(&text, start_ms, end_ms, duration_ms)
    {
        let name = path.file_stem().unwrap_or_default().to_string_lossy();
        eprintln!(
            "video-transcribe {label}: cached {}",
            &name[..name.len().min(12)]
        );
        let has_vision = if tool == AiTool::Agy {
            video_size > 0
        } else {
            valid.sections.iter().any(|s| !s.keyframes.is_empty()) || video_size > 0
        };
        return Ok((valid, has_vision));
    }

    let _scratch: Option<ClipScratch>;
    let payload;
    let media_path: Option<PathBuf>;
    let sampled_images: Vec<Image>;
    let (val_start, val_end, val_dur);

    if tool == AiTool::Agy {
        if slice_clips {
            let dir = ClipScratch::new()?;
            let clip_path = dir.0.join("clip.mp4");
            slice_window_clip(env, video, start_ms, clip_dur_ms, &clip_path).await?;
            media_path = Some(clip_path);
            _scratch = Some(dir);
            payload = format!(
                "视频标题: {title}\n{uploader_line}文件: video.mp4\nStartTime: 0\nEndTime: {clip_dur_ms}\n片段时长: 00:00 - {} (对应全片 {} - {}){prev_context}{ref_block}",
                clock(clip_dur_ms),
                clock(start_ms),
                clock(end_ms)
            );
            (val_start, val_end, val_dur) = (0, clip_dur_ms, clip_dur_ms);
        } else {
            _scratch = None;
            media_path = Some(video.to_path_buf());
            payload = format!(
                "视频标题: {title}\n{uploader_line}文件: video.mp4\nStartTime: {start_ms}\nEndTime: {end_ms}\n时间窗: {} - {}{prev_context}{ref_block}",
                clock(start_ms),
                clock(end_ms)
            );
            (val_start, val_end, val_dur) = (start_ms, end_ms, duration_ms);
        }
        sampled_images = Vec::new();
    } else {
        let dir = ClipScratch::new()?;
        let frames = sample_window_frames(env, video, start_ms, end_ms, &dir.0).await;
        let frame_lines: Vec<String> = frames
            .iter()
            .enumerate()
            .map(|(i, (ms, _))| format!("[{}] 采样画面 {} ({ms} ms)", i + 1, clock(*ms)))
            .collect();
        let frame_block = if frame_lines.is_empty() {
            String::new()
        } else {
            format!("\n\n采样画面:\n{}", frame_lines.join("\n"))
        };
        sampled_images = frames.into_iter().map(|(_, img)| img).collect();
        _scratch = Some(dir);
        media_path = None;
        payload = format!(
            "视频标题: {title}\n{uploader_line}转写引擎: {tool}\nStartTime: {start_ms}\nEndTime: {end_ms}\n时间窗: {} - {}{prev_context}{frame_block}{ref_block}",
            clock(start_ms),
            clock(end_ms)
        );
        (val_start, val_end, val_dur) = (start_ms, end_ms, duration_ms);
    }

    let has_vision = if tool == AiTool::Agy {
        video_size > 0
    } else {
        !sampled_images.is_empty()
    };

    let ask = |feedback: &str| format!("{instructions}\n{feedback}{INPUT_MARKER}\n{payload}");
    let reply = match &media_path {
        Some(path) => ai::complete_video(env, model, &ask(""), path, WINDOW_TIMEOUT).await?,
        None => ai::complete(env, tool, model, &ask(""), &sampled_images, WINDOW_TIMEOUT).await?,
    };
    let mut output = match parse_and_validate(&reply, val_start, val_end, val_dur) {
        Ok(valid) => valid,
        Err(problem) => {
            eprintln!("video-transcribe {label}: validation failed ({problem}), re-asking once");
            let feedback = format!(
                "{FEEDBACK_MARKER}\n上一次输出没有通过校验:{problem}。请修正后重新输出完整严格 JSON。\n"
            );
            let retry = match &media_path {
                Some(path) => {
                    ai::complete_video(env, model, &ask(&feedback), path, WINDOW_TIMEOUT).await?
                }
                None => {
                    ai::complete(
                        env,
                        tool,
                        model,
                        &ask(&feedback),
                        &sampled_images,
                        WINDOW_TIMEOUT,
                    )
                    .await?
                }
            };
            parse_and_validate(&retry, val_start, val_end, val_dur).map_err(|p| {
                StepFailure::permanent(format!("{label}: reply failed validation twice: {p}"))
            })?
        }
    };
    if slice_clips {
        let upper = if duration_ms > 0 {
            end_ms.min(duration_ms)
        } else {
            end_ms
        };
        for sec in &mut output.sections {
            sec.start_ms = (sec.start_ms + start_ms).min(upper);
            for kf in &mut sec.keyframes {
                kf.ms = (kf.ms + start_ms).min(upper);
            }
        }
    }
    if let Some(path) = cache_path {
        let tmp = path.with_extension("tmp");
        let json = serde_json::to_string_pretty(&output)
            .map_err(|e| StepFailure::permanent(e.to_string()))?;
        fs::write(&tmp, format!("{json}\n"))?;
        fs::rename(&tmp, &path)?;
    }
    Ok((output, has_vision))
}

struct ClipScratch(PathBuf);

impl ClipScratch {
    fn new() -> Result<Self, StepFailure> {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("flori-clip-{}-{id}-{stamp}", std::process::id()));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for ClipScratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn slice_window_clip(
    env: &Env,
    video: &Path,
    start_ms: u64,
    dur_ms: u64,
    out: &Path,
) -> Result<(), StepFailure> {
    let started = std::time::Instant::now();
    let mut bytes = run_ffmpeg_slice(env, video, start_ms, dur_ms, out, PRIMARY_SLICE_ARGS).await?;
    if bytes > MAX_DIRECT_VIDEO_BYTES {
        eprintln!(
            "video-transcribe: sliced clip is {bytes} bytes (> {MAX_DIRECT_VIDEO_BYTES}), retrying with tighter encode"
        );
        bytes = run_ffmpeg_slice(env, video, start_ms, dur_ms, out, TIGHT_SLICE_ARGS).await?;
    }
    if bytes > MAX_DIRECT_VIDEO_BYTES {
        return Err(StepFailure::permanent(format!(
            "sliced clip is {bytes} bytes, still over {MAX_DIRECT_VIDEO_BYTES} byte limit"
        )));
    }
    eprintln!(
        "video-transcribe: sliced [{}-{}] to {:.1} MB in {:.1}s",
        clock(start_ms),
        clock(start_ms + dur_ms),
        bytes as f64 / 1e6,
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

async fn run_ffmpeg_slice(
    env: &Env,
    video: &Path,
    start_ms: u64,
    dur_ms: u64,
    out: &Path,
    encode_args: &[&str],
) -> Result<u64, StepFailure> {
    let start_s = format!("{:.3}", start_ms as f64 / 1000.0);
    let dur_s = format!("{:.3}", dur_ms as f64 / 1000.0);
    let path_env =
        env_value_in(env, "PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    let lang_env = env_value_in(env, "LANG").unwrap_or_else(|| "C.UTF-8".into());
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-nostdin", "-v", "error", "-y", "-ss", &start_s, "-t", &dur_s, "-i",
    ])
    .arg(video)
    .args(encode_args)
    .arg(out)
    .stdin(Stdio::null())
    .env_clear()
    .env("PATH", path_env)
    .env("LANG", lang_env);
    if let Some(tmpdir) = env_value_in(env, "TMPDIR") {
        cmd.env("TMPDIR", tmpdir);
    }
    let output = cmd
        .output()
        .await
        .map_err(|e| StepFailure::retry(format!("ffmpeg slice clip: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StepFailure::retry(format!(
            "ffmpeg slice clip failed ({}): {}",
            output.status,
            stderr.trim()
        )));
    }
    fs::metadata(out)
        .map(|m| m.len())
        .map_err(|e| StepFailure::retry(format!("stat sliced clip: {e}")))
}

/// Best-effort sampling of evenly-spaced <=768px JPEGs for non-agy CLIs that cannot read mp4.
async fn sample_window_frames(
    env: &Env,
    video: &Path,
    start_ms: u64,
    end_ms: u64,
    out_dir: &Path,
) -> Vec<(u64, Image)> {
    let span = end_ms.saturating_sub(start_ms);
    if span == 0 {
        return Vec::new();
    }
    let path_env =
        env_value_in(env, "PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    let lang_env = env_value_in(env, "LANG").unwrap_or_else(|| "C.UTF-8".into());
    let count = ((span / 30_000) as usize).clamp(1, MAX_SAMPLED_FRAMES);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let ms = start_ms + (span * (2 * i as u64 + 1)) / (2 * count as u64);
        let dst = out_dir.join(format!("sample-{i}.jpg"));
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-nostdin",
            "-v",
            "error",
            "-y",
            "-ss",
            &format!("{:.3}", ms as f64 / 1000.0),
            "-i",
        ])
        .arg(video)
        .args([
            "-frames:v",
            "1",
            "-vf",
            "scale='min(768,iw)':-2",
            "-q:v",
            "5",
        ])
        .arg(&dst)
        .stdin(Stdio::null())
        .env_clear()
        .env("PATH", &path_env)
        .env("LANG", &lang_env);
        if let Some(tmpdir) = env_value_in(env, "TMPDIR") {
            cmd.env("TMPDIR", tmpdir);
        }
        if let Ok(output) = cmd.output().await
            && output.status.success()
            && fs::metadata(&dst).is_ok_and(|m| m.len() > 0)
        {
            out.push((
                ms,
                Image {
                    file: dst.clone(),
                    shows: dst,
                },
            ));
        }
    }
    out
}

pub(super) fn parse_and_validate(
    reply: &str,
    start_ms: u64,
    end_ms: u64,
    duration_ms: u64,
) -> Result<WindowOutput, String> {
    let mut body = reply.trim();
    if body.starts_with("```") {
        body = body.split_once('\n').map_or("", |(_, rest)| rest);
        body = body.trim_end().trim_end_matches("```").trim();
    }
    let parsed: WindowOutput =
        serde_json::from_str(body).map_err(|e| format!("不是合法 JSON({e})"))?;
    let language = parsed.language.trim().to_ascii_lowercase();
    if !VALID_LANGS.contains(&language.as_str()) {
        return Err(format!("language {:?} 不在允许集合内", parsed.language));
    }
    if parsed.sections.is_empty() {
        return Err("sections 为空".into());
    }
    let upper = if duration_ms > 0 {
        end_ms.min(duration_ms)
    } else {
        end_ms
    };
    let mut prev_start = start_ms;
    let mut sections = Vec::with_capacity(parsed.sections.len());
    for (i, sec) in parsed.sections.into_iter().enumerate() {
        if sec.start_ms + BOUNDARY_DRIFT_MS < start_ms || sec.start_ms > upper + BOUNDARY_DRIFT_MS {
            return Err(format!(
                "第 {} 节 start_ms={} 超出窗口 [{start_ms}, {upper}]",
                i + 1,
                sec.start_ms
            ));
        }
        let sec_start = sec.start_ms.clamp(start_ms, upper).max(prev_start);
        prev_start = sec_start;
        let paragraphs: Vec<String> = sec
            .paragraphs
            .into_iter()
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty())
            .collect();
        if paragraphs.is_empty() {
            return Err(format!("第 {} 节 paragraphs 为空", i + 1));
        }
        if sec.keyframes.len() > MAX_KEYFRAMES_PER_SECTION {
            return Err(format!(
                "第 {} 节 keyframes 有 {} 项,超过上限 {MAX_KEYFRAMES_PER_SECTION}",
                i + 1,
                sec.keyframes.len()
            ));
        }
        let mut keyframes = Vec::with_capacity(sec.keyframes.len());
        for kf in sec.keyframes {
            let caption = kf.caption.trim().to_owned();
            if caption.is_empty() {
                return Err(format!("第 {} 节存在空 caption 的 keyframe", i + 1));
            }
            if kf.ms + BOUNDARY_DRIFT_MS < start_ms || kf.ms > upper + BOUNDARY_DRIFT_MS {
                return Err(format!(
                    "第 {} 节 keyframe ms={} 超出窗口 [{start_ms}, {upper}]",
                    i + 1,
                    kf.ms
                ));
            }
            let ms = kf.ms.clamp(start_ms, upper);
            keyframes.push(PlannedFrame { ms, caption });
        }
        sections.push(TranscriptSection {
            start_ms: sec_start,
            heading: sec.heading.trim().to_owned(),
            paragraphs,
            keyframes,
        });
    }
    Ok(WindowOutput { language, sections })
}

async fn probe_duration_ms(video: &Path) -> Option<u64> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(video)
        .stdin(Stdio::null())
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<f64>()
        .ok()?;
    (s.is_finite() && s > 0.0).then_some((s * 1000.0).round() as u64)
}

fn env_value_in(env: &Env, name: &str) -> Option<String> {
    env.iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.to_string_lossy().into_owned())
        .filter(|v| !v.is_empty())
}

/// Lenient SRT reader: index lines and unparseable blocks are skipped, markup is stripped and
/// cues without text are dropped.
pub(crate) fn parse_srt(text: &str) -> Vec<Segment> {
    let mut segments = Vec::new();
    let mut current: Option<Segment> = None;
    for line in text.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if let Some((start_ms, end_ms)) = parse_timing(line) {
            segments.extend(current.take());
            current = Some(Segment {
                start_ms,
                end_ms: end_ms.max(start_ms),
                text: String::new(),
            });
        } else if line.is_empty() {
            segments.extend(current.take());
        } else if let Some(segment) = &mut current {
            push_text(&mut segment.text, &strip_markup(line));
        }
    }
    segments.extend(current);
    segments.retain(|segment| !segment.text.is_empty());
    segments
}

fn parse_timing(line: &str) -> Option<(u64, u64)> {
    let (start, end) = line.split_once("-->")?;
    Some((parse_srt_time(start)?, parse_srt_time(end)?))
}

/// `HH:MM:SS,mmm`, also `MM:SS.mmm`; trailing position settings are ignored.
pub(super) fn parse_srt_time(value: &str) -> Option<u64> {
    let value = value.split_whitespace().next()?;
    let (clock, fraction) = value.split_once([',', '.'])?;
    let fields: Vec<&str> = clock.split(':').collect();
    if !(2..=3).contains(&fields.len())
        || !(1..=3).contains(&fraction.len())
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut seconds = 0_u64;
    for field in fields {
        if field.is_empty() || !field.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        seconds = seconds.checked_mul(60)?.checked_add(field.parse().ok()?)?;
    }
    let millis = fraction.parse::<u64>().ok()? * 10_u64.pow(3 - fraction.len() as u32);
    seconds.checked_mul(1000)?.checked_add(millis)
}

/// Drops the subtitle markup yt-dlp and ffmpeg leave in SRT: `<i>`, `<b>`, `<u>`, `<s>`,
/// `<font ...>`, WebVTT `<c.class>` and ASS `{\an8}`. Other angle brackets and braces are
/// spoken text, such as `Vec<String>` or `a < b`, and stay.
fn strip_markup(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(open) = rest.find(['<', '{']) {
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        let skip = match markup_len(rest) {
            Some(len) => len,
            None => {
                out.push_str(&rest[..1]);
                1
            }
        };
        rest = &rest[skip..];
    }
    out.push_str(rest);
    out
}

/// Byte length of the markup `text` starts with, if it is one.
fn markup_len(text: &str) -> Option<usize> {
    if text.starts_with("{\\") {
        return text.find('}').map(|end| end + 1);
    }
    let tag = text.strip_prefix('<')?;
    let tag = tag.strip_prefix('/').unwrap_or(tag);
    let name_len = tag
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(tag.len());
    let (name, after) = tag.split_at(name_len);
    let known = ["i", "b", "u", "s", "c", "font"].contains(&name.to_ascii_lowercase().as_str());
    if !known || !after.starts_with(['>', ' ', '.']) {
        return None;
    }
    text.find('>').map(|end| end + 1)
}
