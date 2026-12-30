//! The note step: the source text and every video keyframe or paper figure in one AI call, as
//! many as one request takes. The model places images with `![描述](img:N)`; the note on
//! disk links `assets/<basename>` instead, which publish resolves because it merges every step's
//! assets.

use std::{
    fmt::Write as _,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use serde::Deserialize;
use tokio::{io::AsyncWriteExt, process::Command};

use super::{Env, INPUT_MARKER, Image, Scratch, complete, inherited, media_type, until_terminated};
use crate::{
    pipeline::{
        self, Manifest, Pipeline, PromptName, Section, StepFailure, StepName, StepResult, clean_alt,
    },
    prompts::{self, Prompt},
};

const NOTE_TIMEOUT: Duration = Duration::from_secs(1800);
/// A video sends every keyframe and a paper every figure, so each key point can get
/// its image; video-frames bounds frames per section. Only one request's limits bound them here:
/// the API's image count, and the base64 bytes of the images. The API takes at most 32 MB per
/// request, prompt included, and base64 adds a third, so 20 MiB leaves room for the longest text.
const MAX_REQUEST_IMAGES: usize = 600;
const REQUEST_IMAGE_BYTES: u64 = 20 << 20;
/// How much of a frame's section text, or of a figure's label and caption, the image list shows.
const FRAME_TEXT_CHARS: usize = 150;
const CAPTION_CHARS: usize = 300;
/// Larger images are shrunk for the model; the vault keeps linking the original. Frames go as
/// small copies so a long video costs per minute, not per pixel of its source; figures keep up
/// to the model's standard resolution, since their text is small.
const MAX_IMAGE_BYTES: u64 = 1 << 20;
const FRAME_SIDE: u32 = 768;
const FIGURE_SIDE: u32 = 1568;
const SHRINK_TIMEOUT: Duration = Duration::from_secs(120);
/// How far into a file the SVG root element is looked for, past an XML declaration, comments and
/// a doctype.
const SVG_HEAD_BYTES: u64 = 4096;

/// An image the note may show.
#[derive(Debug)]
struct Picture {
    /// Name under the source step's `assets/`, which the note links.
    basename: String,
    /// The asset itself, which the call record names.
    asset: PathBuf,
    /// The file sent to the model: the asset itself or a shrunk copy.
    path: PathBuf,
    /// Its line in the image list: a time and section text, or a caption.
    label: String,
}

/// One entry of arxiv-convert's figures.json: a figure element of the page, in document order.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Figure {
    /// "Figure 2", or empty.
    label: String,
    caption: String,
    /// Asset basenames of all its images, nested panels included, in page order.
    images: Vec<String>,
}

pub async fn note(job_dir: &Path, out_dir: &Path) -> StepResult {
    until_terminated(note_with(job_dir, out_dir, &inherited())).await
}

pub(crate) async fn note_with(job_dir: &Path, out_dir: &Path, env: &Env) -> StepResult {
    let job = pipeline::read_job(job_dir)?;
    let (template, fetch, text, pictures, side) = match job.pipeline {
        Pipeline::Arxiv => {
            let (dir, converted) = pipeline::prior_step(job_dir, StepName::ArxivConvert)?;
            let original = fs::read_to_string(pipeline::step_file(
                job_dir,
                StepName::ArxivConvert,
                "original",
            )?)?;
            let figures_path = pipeline::step_file(job_dir, StepName::ArxivConvert, "figures")?;
            let figures = paper_figures(&dir, &converted, &figures_path)?;
            (
                PromptName::NoteArxiv,
                StepName::ArxivFetch,
                original,
                figures,
                FIGURE_SIDE,
            )
        }
        // Sections carry the semantic transcript with headings, paragraphs and times the note can cite.
        Pipeline::Video => {
            let (dir, _) = pipeline::prior_step(job_dir, StepName::VideoFrames)?;
            let sections = pipeline::read_sections(job_dir)?;
            let blocks: Vec<String> = sections
                .iter()
                .filter(|s| s.has_text())
                .map(|s| {
                    let time = pipeline::clock(s.start_ms);
                    let heading = s.heading.trim();
                    let head = if heading.is_empty() {
                        format!("## [{time}]")
                    } else {
                        format!("## [{time}] {heading}")
                    };
                    format!("{head}\n{}", s.text.trim())
                })
                .collect();
            let frames = video_frames(&sections, &dir.join("assets"));
            let text = blocks.join("\n\n");
            (
                PromptName::NoteVideo,
                StepName::VideoFetch,
                text,
                frames,
                FRAME_SIDE,
            )
        }
    };
    let title = pipeline::prior_step(job_dir, fetch)?.1.title;
    let title = title.unwrap_or_else(|| job.source.id.clone());
    let scratch = Scratch::new()?;
    let pictures = sendable(env, pictures, side, &scratch.0).await;
    let pictures = within_budget(pictures, REQUEST_IMAGE_BYTES);
    let template = Prompt::load(env, template)?;
    let image_rules = Prompt::load(env, PromptName::NoteImages)?;
    // The image instructions only go along with images; the domain requirement of the note
    // prompt comes after them, as the end of all instructions.
    let mut blocks = vec![template.text.as_str()];
    let mut list = String::new();
    if !pictures.is_empty() {
        blocks.push(&image_rules.text);
        blocks.extend(image_rules.domain.as_deref());
        list.push_str("图片(序号即消息末尾附图的顺序):\n");
        for (i, picture) in pictures.iter().enumerate() {
            let _ = writeln!(list, "[{}] {}", i + 1, picture.label);
        }
        list.push('\n');
    }
    blocks.extend(template.domain.as_deref());
    let instructions = prompts::compose(&blocks);
    let prompt = format!("{instructions}\n{INPUT_MARKER}\n标题:{title}\n\n{list}{text}");
    let images: Vec<Image> = pictures
        .iter()
        .map(|p| Image {
            file: p.path.clone(),
            shows: p.asset.clone(),
        })
        .collect();
    let reply = complete(
        env,
        job.ai.tool,
        &job.ai.model_note,
        &prompt,
        &images,
        NOTE_TIMEOUT,
    )
    .await?;
    let mut note = link_images(&reply, &pictures);
    if job.pipeline == Pipeline::Video {
        note = clean_screen_tags(&note);
    }
    if !note.ends_with('\n') {
        note.push('\n');
    }
    fs::write(out_dir.join("note.md"), note)?;
    let mut manifest = Manifest::default();
    manifest.files.insert("note".into(), "note.md".into());
    pipeline::write_manifest(out_dir, &manifest)?;
    Ok(())
}

/// Every extracted keyframe in time order, labeled with its timestamp, visual caption and
/// section heading (or start of text).
fn video_frames(sections: &[Section], dir: &Path) -> Vec<Picture> {
    let mut frames = Vec::new();
    for section in sections {
        let context = if !section.heading.trim().is_empty() {
            section.heading.trim().to_owned()
        } else {
            section.text.trim().chars().take(FRAME_TEXT_CHARS).collect()
        };
        for frame in &section.frames {
            if let Some(path) = usable(dir, &frame.file) {
                let caption = frame.caption.trim();
                let label = if caption.is_empty() {
                    format!("{} {context}", pipeline::clock(frame.ms))
                } else {
                    format!("{} {caption} ({context})", pipeline::clock(frame.ms))
                };
                frames.push((
                    frame.ms,
                    Picture {
                        basename: frame.file.clone(),
                        asset: path.clone(),
                        path,
                        label,
                    },
                ));
            }
        }
    }
    spread(frames, MAX_REQUEST_IMAGES)
}

/// The images of figures.json in document order, every one with its figure's label and caption.
/// Only assets arxiv-convert lists are taken, each once.
fn paper_figures(
    dir: &Path,
    converted: &Manifest,
    figures_path: &Path,
) -> Result<Vec<Picture>, StepFailure> {
    let figures: Vec<Figure> =
        pipeline::read_json(figures_path).map_err(|e| StepFailure::permanent(e.to_string()))?;
    let mut pictures: Vec<(u64, Picture)> = Vec::new();
    for figure in figures {
        let label = [figure.label.trim(), figure.caption.trim()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(": ");
        let label: String = label.chars().take(CAPTION_CHARS).collect();
        for name in figure.images {
            let seen = pictures.iter().any(|(_, p)| p.basename == name);
            if seen || !converted.assets.contains(&name) {
                continue;
            }
            if let Some(path) = usable(&dir.join("assets"), &name) {
                let position = pictures.len() as u64;
                pictures.push((
                    position,
                    Picture {
                        basename: name,
                        asset: path.clone(),
                        path,
                        label: label.clone(),
                    },
                ));
            }
        }
    }
    Ok(spread(pictures, MAX_REQUEST_IMAGES))
}

/// The asset's path when its bytes are an image the CLIs take, or an SVG drawing, which
/// [`sendable`] turns into a PNG. An HTML page saved under an image name is neither.
fn usable(dir: &Path, name: &str) -> Option<PathBuf> {
    let path = dir.join(name);
    let image = head(&path, 16).ok().and_then(|h| media_type(&h)).is_some();
    (image || is_svg(&path)).then_some(path)
}

/// The first `len` bytes of a file, or fewer when it is shorter.
fn head(path: &Path, len: u64) -> io::Result<Vec<u8>> {
    let mut head = Vec::new();
    fs::File::open(path)?.take(len).read_to_end(&mut head)?;
    Ok(head)
}

/// Whether the file is an SVG document: after an optional byte order mark, XML declaration,
/// comments and doctype, the root element is `<svg`. A doctype with an internal subset is
/// refused, since entity definitions are how XML documents blow up in a parser.
fn is_svg(path: &Path) -> bool {
    let Ok(bytes) = head(path, SVG_HEAD_BYTES) else {
        return false;
    };
    let mut rest = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    loop {
        rest = rest.trim_ascii_start();
        let skip = |open: &[u8], close: &[u8]| {
            let after = rest.strip_prefix(open)?;
            let end = after.windows(close.len()).position(|w| w == close)?;
            Some((&after[..end], &after[end + close.len()..]))
        };
        if let Some((_, after)) = skip(b"<?", b"?>").or_else(|| skip(b"<!--", b"-->")) {
            rest = after;
        } else if let Some((doctype, after)) = skip(b"<!DOCTYPE", b">") {
            if doctype.contains(&b'[') {
                return false;
            }
            rest = after;
        } else {
            break;
        }
    }
    rest.strip_prefix(b"<svg")
        .and_then(|after| after.first())
        .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'>' | b'/'))
}

/// At most `k` items spread evenly over their keys (time or position), first and last included.
fn spread(mut items: Vec<(u64, Picture)>, k: usize) -> Vec<Picture> {
    items.sort_by_key(|(key, _)| *key);
    let keys: Vec<u64> = items.iter().map(|(key, _)| *key).collect();
    let mut taken = evenly(&keys, k).into_iter();
    items.retain(|_| taken.next().unwrap_or(false));
    items.into_iter().map(|(_, picture)| picture).collect()
}

/// Which of the sorted `keys` to keep so that at most `k` remain, spread evenly over the keys:
/// the first and the last, then those nearest to equal steps between them. One keeps the first.
fn evenly(keys: &[u64], k: usize) -> Vec<bool> {
    if keys.len() <= k {
        return vec![true; keys.len()];
    }
    let mut taken = vec![false; keys.len()];
    if k == 1 {
        taken[0] = true;
    } else if k > 1 {
        let (first, last) = (keys[0], keys[keys.len() - 1]);
        for i in 0..k as u64 {
            let target = first + (last - first) * i / (k as u64 - 1);
            let nearest = (0..keys.len())
                .filter(|&j| !taken[j])
                .min_by_key(|&j| keys[j].abs_diff(target));
            if let Some(j) = nearest {
                taken[j] = true;
            }
        }
    }
    taken
}

/// The pictures whose files, base64-encoded, fit in `budget` bytes. When they all do not, as many
/// as fit are kept spread evenly over their positions, first and last included. The files are
/// the ones sent, after shrinking.
fn within_budget(pictures: Vec<Picture>, budget: u64) -> Vec<Picture> {
    let sizes: Vec<u64> = pictures
        .iter()
        .map(|p| {
            let bytes = fs::metadata(&p.path).map_or(MAX_IMAGE_BYTES, |m| m.len());
            bytes.div_ceil(3) * 4
        })
        .collect();
    let total: u64 = sizes.iter().sum();
    if total <= budget {
        return pictures;
    }
    let positions: Vec<u64> = (0..pictures.len() as u64).collect();
    // Start from the share the budget allows on average and give up one picture at a time.
    let mut k = usize::try_from(budget * pictures.len() as u64 / total).unwrap_or(0);
    let taken = loop {
        let taken = evenly(&positions, k);
        let size: u64 = sizes
            .iter()
            .zip(&taken)
            .filter(|(_, t)| **t)
            .map(|(s, _)| s)
            .sum();
        if size <= budget || k == 0 {
            break taken;
        }
        k -= 1;
    };
    eprintln!(
        "note: {} images are over the {} MiB request budget, sending {k} spread over the source",
        pictures.len(),
        budget >> 20
    );
    pictures
        .into_iter()
        .zip(taken)
        .filter_map(|(picture, taken)| taken.then_some(picture))
        .collect()
}

/// Pictures ready to send. An SVG is drawn into a PNG and one that is too large for `side` is
/// shrunk, both by ffmpeg into `scratch`; one that cannot be read, drawn or shrunk, or is still
/// too large afterwards, is left out, since a note without it is still a note and a rejected
/// image would fail the whole call.
async fn sendable(env: &Env, pictures: Vec<Picture>, side: u32, scratch: &Path) -> Vec<Picture> {
    let mut out = Vec::with_capacity(pictures.len());
    for (i, mut picture) in pictures.into_iter().enumerate() {
        let copy = if is_svg(&picture.path) {
            Ok(Some(rasterize(env, &picture.path, side, scratch, i).await))
        } else {
            match too_large(&picture.path, side) {
                Ok(false) => Ok(None),
                Ok(true) => Ok(Some(shrink(env, &picture.path, side, scratch, i).await)),
                Err(e) => Err(e),
            }
        };
        let shrunk = match copy {
            Ok(Some(Ok(copy))) if too_large(&copy, side).unwrap_or(true) => {
                Err(io::Error::other("still too large after shrinking"))
            }
            Ok(Some(result)) => result.map(Some),
            Ok(None) => Ok(None),
            Err(e) => Err(e),
        };
        match shrunk {
            Ok(None) => out.push(picture),
            Ok(Some(path)) => {
                picture.path = path;
                out.push(picture);
            }
            Err(e) => eprintln!("note: leaving out {}: {e}", picture.basename),
        }
    }
    out
}

/// Over 1 MiB, or a long side over `side` when the header tells: WebP is judged by bytes only.
fn too_large(path: &Path, side: u32) -> io::Result<bool> {
    if fs::metadata(path)?.len() > MAX_IMAGE_BYTES {
        return Ok(true);
    }
    Ok(image_size(&fs::read(path)?).is_some_and(|(w, h)| w.max(h) > side))
}

/// Width and height from a PNG, GIF or JPEG header; None for other formats.
fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let be16 = |i: usize| {
        Some(u32::from(u16::from_be_bytes(
            bytes.get(i..i + 2)?.try_into().ok()?,
        )))
    };
    let be32 = |i: usize| Some(u32::from_be_bytes(bytes.get(i..i + 4)?.try_into().ok()?));
    let le16 = |i: usize| {
        Some(u32::from(u16::from_le_bytes(
            bytes.get(i..i + 2)?.try_into().ok()?,
        )))
    };
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((be32(16)?, be32(20)?));
    }
    if bytes.starts_with(b"GIF8") {
        return Some((le16(6)?, le16(8)?));
    }
    if !bytes.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    // JPEG: walk the segments to the first start-of-frame marker.
    let mut i = 2;
    while *bytes.get(i)? == 0xFF {
        let marker = *bytes.get(i + 1)?;
        if marker == 0xFF {
            // Fill byte before a marker.
            i += 1;
            continue;
        }
        let start_of_frame =
            (0xC0..=0xCF).contains(&marker) && ![0xC4, 0xC8, 0xCC].contains(&marker);
        if start_of_frame {
            return Some((be16(i + 7)?, be16(i + 5)?));
        }
        i += 2 + usize::try_from(be16(i + 2)?).ok()?;
    }
    None
}

/// A copy within `side` x `side` for the model only. PNG stays PNG so transparency stays readable;
/// everything else becomes JPEG. The image bytes come from the paper, so ffmpeg reads them with
/// a demuxer fixed by their real type, may only open local files, and gets no credentials.
async fn shrink(
    env: &Env,
    source: &Path,
    side: u32,
    scratch: &Path,
    n: usize,
) -> io::Result<PathBuf> {
    let demuxer = match media_type(&head(source, 16)?) {
        Some("image/png") => "png_pipe",
        Some("image/jpeg") => "jpeg_pipe",
        Some("image/gif") => "gif",
        Some("image/webp") => "webp_pipe",
        _ => return Err(io::Error::other("not an image ffmpeg should read")),
    };
    let extension = if demuxer == "png_pipe" { "png" } else { "jpg" };
    let target = scratch.join(format!("image-{n}.{extension}"));
    let mut cmd = ffmpeg(env);
    cmd.args([
        "-nostdin",
        "-loglevel",
        "error",
        "-y",
        "-protocol_whitelist",
        "file",
    ])
    .args(["-f", demuxer, "-i"])
    .arg(source)
    .args(["-vf", &fit(side), "-frames:v", "1"])
    .arg(&target)
    .stdin(Stdio::null());
    let status = tokio::time::timeout(SHRINK_TIMEOUT, cmd.status())
        .await
        .map_err(|_| io::Error::other("ffmpeg timed out"))??;
    if !status.success() || !target.is_file() {
        return Err(io::Error::other(format!("ffmpeg failed ({status})")));
    }
    Ok(target)
}

/// A PNG of an SVG within `side` x `side`, on white, for the model only. ffmpeg's librsvg decoder
/// reads the drawing from stdin, so it has no file name for relative references to resolve
/// against, and only the pipe protocol is allowed. It draws `side` wide, or `side` high when
/// that would take more than twice `side` x `side` pixels; the declared size only sets the
/// aspect ratio, and a drawing too thin for both is left out.
async fn rasterize(
    env: &Env,
    source: &Path,
    side: u32,
    scratch: &Path,
    n: usize,
) -> io::Result<PathBuf> {
    let svg = fs::read(source)?;
    // The demuxer takes the whole input as one frame only when told its size.
    let frame_size = i32::try_from(svg.len()).map_err(|_| io::Error::other("SVG too large"))?;
    let target = scratch.join(format!("image-{n}.png"));
    // Cairo renders premultiplied alpha, so a pixel over white is its color plus 255 - alpha.
    let white = ["r", "g", "b"].map(|c| format!("{c}='{c}(X,Y)+255-alpha(X,Y)'"));
    let filter = format!("{},geq={},format=rgb24", fit(side), white.join(":"));
    let max_pixels = (2 * u64::from(side) * u64::from(side)).to_string();
    let mut failure = io::Error::other("ffmpeg did not run");
    for axis in ["-width", "-height"] {
        let mut cmd = ffmpeg(env);
        cmd.args(["-nostdin", "-loglevel", "error", "-y"])
            .args(["-protocol_whitelist", "pipe", "-f", "svg_pipe"])
            .args(["-frame_size", &frame_size.to_string(), "-c:v", "librsvg"])
            .args([axis, &side.to_string(), "-max_pixels", &max_pixels])
            .args(["-i", "pipe:0", "-vf", &filter, "-frames:v", "1"])
            .arg(&target)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            // Its errors go into the one line the caller logs.
            .stderr(Stdio::piped());
        let run = async {
            let mut child = cmd.spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                // ffmpeg may stop reading when it gives up; its status tells.
                let _ = stdin.write_all(&svg).await;
            }
            child.wait_with_output().await
        };
        let output = tokio::time::timeout(SHRINK_TIMEOUT, run)
            .await
            .map_err(|_| io::Error::other("ffmpeg timed out"))??;
        if output.status.success() && target.is_file() {
            return Ok(target);
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let reason: String = stderr
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect();
        failure = io::Error::other(format!("ffmpeg could not draw it: {reason}"));
    }
    Err(failure)
}

/// Scales into `side` x `side`, keeping the aspect ratio and never enlarging.
fn fit(side: u32) -> String {
    format!("scale='min({side},iw)':'min({side},ih)':force_original_aspect_ratio=decrease")
}

/// ffmpeg on image bytes that come from the paper or the video: of the step's environment only
/// PATH, LANG and TMPDIR, so no credentials, and killed when its future is dropped.
fn ffmpeg(env: &Env) -> Command {
    let allowed = env
        .iter()
        .filter(|(k, _)| ["PATH", "LANG", "TMPDIR"].iter().any(|name| k == name));
    let mut cmd = Command::new("ffmpeg");
    cmd.env_clear()
        .envs(allowed.map(|(k, v)| (k, v)))
        .kill_on_drop(true);
    cmd
}

/// Removes bare `(画面)` / `（画面）` tags and `(画面,` / `（画面，` prefixes outside fenced
/// code blocks and inline code spans, preserving substantive parenthesized notes.
pub(super) fn clean_screen_tags(note: &str) -> String {
    let mut out = String::with_capacity(note.len());
    let mut fence: Option<(u8, usize)> = None;
    for line in note.split_inclusive('\n') {
        if let Some((ch, open_len)) = fence {
            out.push_str(line);
            if is_closing_fence(line, ch, open_len) {
                fence = None;
            }
            continue;
        }
        if let Some(opened) = opening_fence(line) {
            fence = Some(opened);
            out.push_str(line);
            continue;
        }
        clean_screen_tags_line(line, &mut out);
    }
    out
}

fn opening_fence(line: &str) -> Option<(u8, usize)> {
    let trimmed = strip_up_to_three_spaces(line);
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let len = trimmed.bytes().take_while(|&b| b == first).count();
    if len < 3 {
        return None;
    }
    let info = &trimmed[len..];
    // Backtick fence info strings cannot contain backticks in CommonMark.
    if first == b'`' && info.contains('`') {
        return None;
    }
    Some((first, len))
}

fn is_closing_fence(line: &str, ch: u8, open_len: usize) -> bool {
    let trimmed = strip_up_to_three_spaces(line);
    let len = trimmed.bytes().take_while(|&b| b == ch).count();
    len >= open_len
        && trimmed[len..]
            .bytes()
            .all(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
}

fn strip_up_to_three_spaces(line: &str) -> &str {
    let spaces = line.bytes().take(3).take_while(|&b| b == b' ').count();
    &line[spaces..]
}

fn clean_screen_tags_line(mut rest: &str, out: &mut String) {
    while !rest.is_empty() {
        let Some(tick_pos) = rest.find('`') else {
            clean_screen_tags_plain(rest, out);
            return;
        };
        if tick_pos > 0 {
            clean_screen_tags_plain(&rest[..tick_pos], out);
            rest = &rest[tick_pos..];
        }
        let ticks = rest.bytes().take_while(|&b| b == b'`').count();
        let after_open = &rest[ticks..];
        if let Some(close_len) = find_matching_backticks(after_open, ticks) {
            let span_len = ticks + close_len;
            out.push_str(&rest[..span_len]);
            rest = &rest[span_len..];
        } else {
            out.push_str(&rest[..ticks]);
            rest = after_open;
        }
    }
}

fn find_matching_backticks(s: &str, wanted: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if run == wanted {
                return Some(i + run);
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

fn clean_screen_tags_plain(mut rest: &str, out: &mut String) {
    while !rest.is_empty() {
        if let Some(after) = rest
            .strip_prefix("（画面）")
            .or_else(|| rest.strip_prefix("(画面)"))
        {
            trim_trailing_inline_space(out);
            rest = after;
        } else if let Some(after) = rest
            .strip_prefix("（画面，")
            .or_else(|| rest.strip_prefix("（画面,"))
        {
            out.push('（');
            rest = after.trim_start_matches([' ', '\t']);
        } else if let Some(after) = rest
            .strip_prefix("(画面，")
            .or_else(|| rest.strip_prefix("(画面,"))
        {
            out.push('(');
            rest = after.trim_start_matches([' ', '\t']);
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
}

fn trim_trailing_inline_space(out: &mut String) {
    let bytes = out.as_bytes();
    let mut trim_to = bytes.len();
    while trim_to > 0 && matches!(bytes[trim_to - 1], b' ' | b'\t') {
        trim_to -= 1;
    }
    // Keep line indentation and table pipe spacing (`|  |`).
    if trim_to > 0 && !matches!(bytes[trim_to - 1], b'\n' | b'|') {
        out.truncate(trim_to);
    }
}

/// Replaces each `![描述](img:N)` with `![描述](assets/<basename>)` when N names a sent image and
/// drops the whole reference otherwise. Images already under `assets/` stay; any other image,
/// such as an `http`, `data:` or local path the model was talked into writing, is dropped: the
/// vault is append-only and every client would load it.
fn link_images(note: &str, pictures: &[Picture]) -> String {
    let mut out = String::with_capacity(note.len());
    let mut rest = note;
    while let Some(start) = rest.find("![") {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let Some((alt, target, len)) = image_link(rest) else {
            out.push_str("![");
            rest = &rest[2..];
            continue;
        };
        if let Some(n) = target.strip_prefix("img:") {
            let digits: String = n.chars().take_while(char::is_ascii_digit).collect();
            let index = digits.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
            if let Some(picture) = index.and_then(|i| pictures.get(i)) {
                let _ = write!(out, "![{}](assets/{})", clean_alt(alt), picture.basename);
            }
        } else if target.starts_with("assets/") && !target.contains("..") {
            out.push_str(&rest[..len]);
        }
        rest = &rest[len..];
    }
    out.push_str(rest);
    out
}

/// `![alt](target)` at the start of `s`, on one line: the alt text, the target up to the first
/// `)` and the byte length.
fn image_link(s: &str) -> Option<(&str, &str, usize)> {
    let line = s.split('\n').next()?;
    let close = line.find("](")?;
    let target_start = close + "](".len();
    let end = target_start + line[target_start..].find(')')?;
    Some((&line[2..close], &line[target_start..end], end + 1))
}

#[cfg(test)]
mod tests;
