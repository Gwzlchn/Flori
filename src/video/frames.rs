//! video-frames: extracts the high-information keyframes planned by video-transcribe (refining
//! each timestamp in +-400ms to skip flat transitions and deduplicating via pHash+SSIM), falls
//! back to scene-cut scanning only when the model picked none without complete vision, and renders
//! sections.json and transcript.md.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    process::Stdio,
};

use tokio::process::Command;

use super::{PlannedFrame, Transcript, exit_failure, run_checked};
use crate::pipeline::{
    Frame, Manifest, MetaValue, Section, StepFailure, StepName, StepResult, clean_alt, clock,
    escape_markdown, prior_step, read_json, step_file, write_json, write_manifest,
};

pub(super) const THUMB_SIDE: usize = 32;
/// Fallback scan when video-transcribe planned no usable keyframes.
const SCAN_FILTER: &str = concat!(
    "scale=160:90,",
    "select='isnan(prev_selected_t)+gt(scene,0.3)+gte(t-prev_selected_t,15)',",
    "showinfo,scale=32:32,format=gray",
);
/// Sample offsets around a planned timestamp to dodge transition flashes or fades.
const REFINE_OFFSETS_MS: [i64; 3] = [-400, 0, 400];
const MIN_GAP_MS: u64 = 2_000;
const FLAT_VARIANCE: f64 = 25.0;
pub(super) const PHASH_DUPLICATE: u32 = 6;
pub(super) const PHASH_SIMILAR: u32 = 10;
pub(super) const SSIM_DUPLICATE: f64 = 0.92;
const HIGH_RES_SCALE: &str = "scale='min(1600,iw)':-2";

pub async fn frames(job_dir: &Path, out_dir: &Path) -> StepResult {
    frames_with(job_dir, out_dir, Path::new("ffmpeg")).await
}

pub(super) async fn frames_with(job_dir: &Path, out_dir: &Path, ffmpeg: &Path) -> StepResult {
    let video = step_file(job_dir, StepName::VideoFetch, "video")?;
    let (_, fetched) = prior_step(job_dir, StepName::VideoFetch)?;
    let duration_ms = match fetched.meta.get("duration_ms") {
        Some(MetaValue::Int(ms)) if *ms > 0 => Some(*ms as u64),
        _ => None,
    };
    let (_, transcribed) = prior_step(job_dir, StepName::VideoTranscribe)?;
    let vision_complete = transcribed.meta.get("vision") == Some(&MetaValue::Bool(true));
    let transcript_json = step_file(job_dir, StepName::VideoTranscribe, "transcript_json")?;
    let transcript: Transcript = read_json(&transcript_json)?;

    let assets = out_dir.join("assets");
    fs::create_dir(&assets)?;

    let mut kept: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut used_ms: BTreeSet<u64> = BTreeSet::new();
    let mut sections: Vec<Section> = Vec::with_capacity(transcript.sections.len());
    let mut asset_names: Vec<String> = Vec::new();

    for sec in &transcript.sections {
        let mut frames = Vec::new();
        for planned in &sec.keyframes {
            let Some((best_ms, hash, thumb)) =
                refine_and_dedup(ffmpeg, &video, planned, duration_ms, &kept, &used_ms).await?
            else {
                continue;
            };
            let file = format!("frame-{best_ms}.jpg");
            let path = assets.join(&file);
            if extract_jpeg(ffmpeg, &video, best_ms, &path).await? {
                used_ms.insert(best_ms);
                kept.push((hash, thumb));
                asset_names.push(file.clone());
                frames.push(Frame {
                    file,
                    ms: best_ms,
                    caption: planned.caption.trim().to_owned(),
                });
            }
        }
        sections.push(Section {
            start_ms: sec.start_ms,
            heading: sec.heading.trim().to_owned(),
            frames,
            text: sec.paragraphs.join("\n\n"),
        });
    }

    // Fallback when the model returned no usable keyframes and vision was not confirmed complete.
    if asset_names.is_empty() && !sections.is_empty() && !vision_complete {
        eprintln!("video-frames: no planned keyframes extracted, falling back to scene scan");
        let candidates = scan(ffmpeg, &video).await?;
        let starts: Vec<u64> = sections.iter().map(|s| s.start_ms).collect();
        for (sec_idx, ms) in pick_fallback_keyframes(&candidates, &starts) {
            let file = format!("frame-{ms}.jpg");
            let path = assets.join(&file);
            if extract_jpeg(ffmpeg, &video, ms, &path).await? {
                asset_names.push(file.clone());
                sections[sec_idx].frames.push(Frame {
                    file,
                    ms,
                    caption: String::new(),
                });
            }
        }
    } else if asset_names.is_empty() && !sections.is_empty() {
        eprintln!("video-frames: vision complete with 0 planned keyframes, skipping fallback scan");
    }

    write_json(&out_dir.join("sections.json"), &sections)?;
    fs::write(out_dir.join("transcript.md"), render_transcript(&sections))?;
    let manifest = Manifest {
        title: None,
        files: BTreeMap::from([
            ("transcript".into(), "transcript.md".into()),
            ("sections".into(), "sections.json".into()),
        ]),
        assets: asset_names,
        meta: BTreeMap::new(),
    };
    write_manifest(out_dir, &manifest)?;
    Ok(())
}

async fn refine_and_dedup(
    ffmpeg: &Path,
    video: &Path,
    planned: &PlannedFrame,
    duration_ms: Option<u64>,
    kept: &[(u64, Vec<u8>)],
    used_ms: &BTreeSet<u64>,
) -> Result<Option<(u64, u64, Vec<u8>)>, StepFailure> {
    let mut probe_times: Vec<u64> = REFINE_OFFSETS_MS
        .iter()
        .map(|offset| {
            let t = i128::from(planned.ms) + i128::from(*offset);
            let t = t.max(0) as u64;
            duration_ms.map_or(t, |d| t.min(d.saturating_sub(50)))
        })
        .collect();
    probe_times.sort_unstable();
    probe_times.dedup();

    let mut best: Option<(u64, f64, Vec<u8>)> = None;
    for ms in probe_times {
        let Some(thumb) = decode_thumb(ffmpeg, video, ms).await? else {
            continue;
        };
        let var = variance(&thumb);
        if var < FLAT_VARIANCE {
            continue;
        }
        let dist = ms.abs_diff(planned.ms);
        let take = match &best {
            None => true,
            Some((prev_ms, prev_var, _)) => {
                let prev_dist = prev_ms.abs_diff(planned.ms);
                dist < prev_dist || (dist == prev_dist && var > *prev_var)
            }
        };
        if take {
            best = Some((ms, var, thumb));
        }
    }
    let Some((best_ms, _, thumb)) = best else {
        eprintln!(
            "video-frames: planned frame at {} ms is flat or unreadable, skipped",
            planned.ms
        );
        return Ok(None);
    };
    if used_ms.contains(&best_ms) {
        return Ok(None);
    }
    let Some(hash) = perceptual_hash(&thumb) else {
        return Ok(None);
    };
    if is_duplicate(hash, &thumb, kept) {
        eprintln!("video-frames: planned frame at {best_ms} ms duplicates an earlier frame");
        return Ok(None);
    }
    Ok(Some((best_ms, hash, thumb)))
}

async fn decode_thumb(
    ffmpeg: &Path,
    video: &Path,
    ms: u64,
) -> Result<Option<Vec<u8>>, StepFailure> {
    let output = Command::new(ffmpeg)
        .args(["-hide_banner", "-nostdin", "-loglevel", "error", "-ss"])
        .arg(format!("{}.{:03}", ms / 1000, ms % 1000))
        .arg("-i")
        .arg(video)
        .args(["-frames:v", "1", "-vf", "scale=32:32,format=gray"])
        .args(["-f", "rawvideo", "pipe:1"])
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| StepFailure::permanent(format!("ffmpeg: {e}")))?;
    if !output.status.success() {
        return Ok(None);
    }
    if output.stdout.len() != THUMB_SIDE * THUMB_SIDE {
        return Ok(None);
    }
    Ok(Some(output.stdout))
}

async fn extract_jpeg(
    ffmpeg: &Path,
    video: &Path,
    ms: u64,
    path: &Path,
) -> Result<bool, StepFailure> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-loglevel", "error", "-ss"])
        .arg(format!("{}.{:03}", ms / 1000, ms % 1000))
        .arg("-i")
        .arg(video)
        .args(["-frames:v", "1", "-q:v", "2", "-y", "-vf", HIGH_RES_SCALE])
        .arg(path);
    run_checked(cmd, "ffmpeg").await?;
    if fs::metadata(path).is_ok_and(|m| m.len() > 0) {
        Ok(true)
    } else {
        eprintln!("video-frames: no frame decoded at {ms} ms, skipped");
        let _ = fs::remove_file(path);
        Ok(false)
    }
}

/// Candidate frames as (timestamp ms, 32x32 gray pixels).
async fn scan(ffmpeg: &Path, video: &Path) -> Result<Vec<(u64, Vec<u8>)>, StepFailure> {
    let output = Command::new(ffmpeg)
        .args(["-hide_banner", "-nostdin", "-nostats"])
        .args(["-loglevel", "info", "-i"])
        .arg(video)
        .args(["-an", "-sn", "-dn", "-vf", SCAN_FILTER])
        .args(["-fps_mode", "passthrough", "-f", "rawvideo", "pipe:1"])
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| StepFailure::permanent(format!("ffmpeg: {e}")))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        let lines: Vec<&str> = stderr.lines().collect();
        eprintln!("{}", lines[lines.len().saturating_sub(5)..].join("\n"));
        return Err(exit_failure("ffmpeg scan", output.status));
    }
    let times = showinfo_times(&stderr);
    let thumbs = output.stdout.chunks_exact(THUMB_SIDE * THUMB_SIDE);
    if thumbs.len() != times.len() || !thumbs.remainder().is_empty() {
        return Err(StepFailure::permanent(format!(
            "ffmpeg scan returned {} bytes for {} frames",
            output.stdout.len(),
            times.len()
        )));
    }
    Ok(times.into_iter().zip(thumbs.map(<[u8]>::to_vec)).collect())
}

pub(super) fn showinfo_times(stderr: &str) -> Vec<u64> {
    stderr
        .lines()
        .filter(|line| line.contains("Parsed_showinfo"))
        .filter_map(|line| {
            let value = line
                .split_ascii_whitespace()
                .find_map(|field| field.strip_prefix("pts_time:"))?;
            let seconds = value.parse::<f64>().ok().filter(|s| s.is_finite())?;
            Some((seconds.max(0.0) * 1000.0).round() as u64)
        })
        .collect()
}

/// Picks at most one non-flat, non-duplicate frame per semantic section for the fallback scan.
pub(super) fn pick_fallback_keyframes(
    candidates: &[(u64, Vec<u8>)],
    section_starts: &[u64],
) -> Vec<(usize, u64)> {
    let mut kept: Vec<(u64, Vec<u8>)> = Vec::new();
    let mut picked: Vec<(usize, u64)> = Vec::new();
    let mut last_ms: Option<u64> = None;
    let mut taken_sections: BTreeSet<usize> = BTreeSet::new();
    for (ms, pixels) in candidates {
        if variance(pixels) < FLAT_VARIANCE {
            continue;
        }
        if last_ms.is_some_and(|last| ms.saturating_sub(last) < MIN_GAP_MS) {
            continue;
        }
        let sec_idx = section_starts
            .partition_point(|&start| start <= *ms)
            .saturating_sub(1);
        if taken_sections.contains(&sec_idx) {
            continue;
        }
        let Some(hash) = perceptual_hash(pixels) else {
            continue;
        };
        if is_duplicate(hash, pixels, &kept) {
            continue;
        }
        kept.push((hash, pixels.clone()));
        taken_sections.insert(sec_idx);
        picked.push((sec_idx, *ms));
        last_ms = Some(*ms);
    }
    picked
}

fn is_duplicate(hash: u64, pixels: &[u8], seen: &[(u64, Vec<u8>)]) -> bool {
    seen.iter().any(|(seen_hash, seen_pixels)| {
        let distance = (hash ^ seen_hash).count_ones();
        distance <= PHASH_DUPLICATE
            || (distance <= PHASH_SIMILAR && ssim(pixels, seen_pixels) >= SSIM_DUPLICATE)
    })
}

fn mean(pixels: &[u8]) -> f64 {
    pixels.iter().map(|&p| f64::from(p)).sum::<f64>() / pixels.len().max(1) as f64
}

fn variance(pixels: &[u8]) -> f64 {
    let m = mean(pixels);
    let squares = pixels.iter().map(|&p| (f64::from(p) - m).powi(2));
    squares.sum::<f64>() / pixels.len().max(1) as f64
}

/// Global SSIM over two equally sized gray images.
pub(super) fn ssim(left: &[u8], right: &[u8]) -> f64 {
    let (mean_l, mean_r) = (mean(left), mean(right));
    let (mut var_l, mut var_r, mut cov) = (0.0, 0.0, 0.0);
    for (&l, &r) in left.iter().zip(right) {
        let (l, r) = (f64::from(l) - mean_l, f64::from(r) - mean_r);
        var_l += l * l;
        var_r += r * r;
        cov += l * r;
    }
    let n = (left.len().min(right.len()) as f64 - 1.0).max(1.0);
    let (var_l, var_r, cov) = (var_l / n, var_r / n, cov / n);
    let c1 = (0.01_f64 * 255.0).powi(2);
    let c2 = (0.03_f64 * 255.0).powi(2);
    ((2.0 * mean_l * mean_r + c1) * (2.0 * cov + c2))
        / ((mean_l.powi(2) + mean_r.powi(2) + c1) * (var_l + var_r + c2))
}

/// 64-bit DCT hash of a 32x32 gray image: low 8x8 coefficients against their median.
pub(super) fn perceptual_hash(pixels: &[u8]) -> Option<u64> {
    const HASH: usize = 8;
    if pixels.len() != THUMB_SIDE * THUMB_SIDE {
        return None;
    }
    let basis = |k: usize, x: usize| {
        (((2 * x + 1) * k) as f64 * std::f64::consts::PI / (2 * THUMB_SIDE) as f64).cos()
    };
    let mut coefficients = [0.0; HASH * HASH];
    for v in 0..HASH {
        for u in 0..HASH {
            let mut sum = 0.0;
            for y in 0..THUMB_SIDE {
                for x in 0..THUMB_SIDE {
                    sum += f64::from(pixels[y * THUMB_SIDE + x]) * basis(u, x) * basis(v, y);
                }
            }
            coefficients[v * HASH + u] = sum;
        }
    }
    let mut ac = coefficients[1..].to_vec();
    ac.sort_by(f64::total_cmp);
    let median = ac[ac.len() / 2];
    Some(
        coefficients
            .iter()
            .enumerate()
            .fold(0, |hash, (i, &c)| hash | (u64::from(c > median) << i)),
    )
}

/// Renders `## [MM:SS] <heading>` (or bare `## MM:SS` without heading), annotated images, and
/// escaped multi-paragraph prose.
pub(crate) fn render_transcript(sections: &[Section]) -> String {
    let mut md = String::new();
    for section in sections {
        let time = clock(section.start_ms);
        let heading = section.heading.trim();
        if heading.is_empty() {
            md.push_str(&format!("## {time}\n\n"));
        } else {
            md.push_str(&format!("## [{time}] {}\n\n", escape_markdown(heading)));
        }
        for frame in &section.frames {
            let alt = clean_alt(&frame.caption);
            md.push_str(&format!("![{alt}](assets/{})\n\n", frame.file));
        }
        let body = section.text.trim();
        if !body.is_empty() {
            for para in body.split("\n\n") {
                let para = para.trim();
                if !para.is_empty() {
                    md.push_str(&escape_markdown(para));
                    md.push_str("\n\n");
                }
            }
        }
    }
    md.truncate(md.trim_end().len());
    md.push('\n');
    md
}
