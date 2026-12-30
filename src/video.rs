//! The three video steps (contract 1 in docs/contracts.md). video-fetch downloads with yt-dlp,
//! video-transcribe reads the video natively via agy to produce semantic sections and planned
//! keyframes, and video-frames extracts those keyframes into assets/ and renders sections.json
//! and transcript.md. Tools run as child processes in the step's process group, so the
//! executor's timeout and cancel reach them.

mod fetch;
mod frames;
mod transcribe;

use std::{
    env,
    process::{ExitStatus, Stdio},
};

use serde::{Deserialize, Serialize};
use tokio::process::Command;

pub use fetch::fetch;
pub use frames::frames;
pub(crate) use transcribe::parse_srt;
pub use transcribe::transcribe;

use crate::pipeline::{StepFailure, StepResult};

/// One keyframe planned by video-transcribe, refined and extracted by video-frames.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlannedFrame {
    pub(crate) ms: u64,
    #[serde(default)]
    pub(crate) caption: String,
}

/// One semantic section produced by video-transcribe.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TranscriptSection {
    pub(crate) start_ms: u64,
    #[serde(default)]
    pub(crate) heading: String,
    pub(crate) paragraphs: Vec<String>,
    #[serde(default)]
    pub(crate) keyframes: Vec<PlannedFrame>,
}

/// transcript.json written by video-transcribe.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Transcript {
    pub(crate) language: Option<String>,
    pub(crate) sections: Vec<TranscriptSection>,
}

/// One subtitle cue parsed from an SRT file.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Segment {
    pub(crate) start_ms: u64,
    pub(crate) end_ms: u64,
    pub(crate) text: String,
}

/// Appends with a space only between two non-CJK characters, so Chinese text is not split by
/// spaces and English words are not glued together.
pub(crate) fn push_text(out: &mut String, piece: &str) {
    let piece = piece.split_whitespace().collect::<Vec<_>>().join(" ");
    if let (Some(prev), Some(next)) = (out.chars().last(), piece.chars().next())
        && !is_wide(prev)
        && !is_wide(next)
    {
        out.push(' ');
    }
    out.push_str(&piece);
}

/// CJK ideographs and punctuation, kana and full-width forms. Hangul is left out: Korean
/// separates words with spaces.
fn is_wide(c: char) -> bool {
    matches!(c, '\u{2E80}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}' | '\u{FF00}'..='\u{FFEF}')
}

fn env_value(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

/// Media tools on a finished download fail deterministically; only a signal (OOM kill) is retried.
async fn run_checked(mut cmd: Command, tool: &str) -> StepResult {
    let status = cmd
        .stdin(Stdio::null())
        .status()
        .await
        .map_err(|e| StepFailure::permanent(format!("{tool}: {e}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(exit_failure(tool, status))
    }
}

fn exit_failure(tool: &str, status: ExitStatus) -> StepFailure {
    match status.code() {
        Some(code) => StepFailure::permanent(format!("{tool} exited with {code}")),
        None => StepFailure::retry(format!("{tool} was killed by a signal")),
    }
}

#[cfg(test)]
mod tests;
