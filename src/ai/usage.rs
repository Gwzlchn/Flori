//! Normalized token usage parsed from agy, codex and claude CLI outputs, plus readers for
//! per-call metadata and cross-job usage aggregation.

use std::{fs, path::Path};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use crate::pipeline::AiTool;

/// Normalized token accounting for one AI call or an aggregated bucket.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct AiUsage {
    /// Total input tokens (uncached + cache_read + cache_write).
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// Total output tokens (includes `thinking_tokens` when the provider reports them).
    pub output_tokens: u64,
    pub thinking_tokens: u64,
    /// `input_tokens + output_tokens`.
    pub total_tokens: u64,
    /// Provider-reported list cost in USD when present (currently Claude CLI).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

impl AiUsage {
    pub fn add(&mut self, other: &AiUsage) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.thinking_tokens = self.thinking_tokens.saturating_add(other.thinking_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        if let Some(cost) = other.cost_usd {
            self.cost_usd = Some(self.cost_usd.unwrap_or(0.0) + cost);
        }
    }

    /// Compact single-line summary for `job.log`.
    pub fn summary(&self) -> String {
        let mut parts = vec![format!("in={}", self.input_tokens)];
        if self.cache_read_tokens > 0 {
            parts.push(format!("cache_read={}", self.cache_read_tokens));
        }
        if self.cache_write_tokens > 0 {
            parts.push(format!("cache_write={}", self.cache_write_tokens));
        }
        parts.push(format!("out={}", self.output_tokens));
        if self.thinking_tokens > 0 {
            parts.push(format!("think={}", self.thinking_tokens));
        }
        parts.push(format!("total={} tokens", self.total_tokens));
        if let Some(cost) = self.cost_usd {
            parts.push(format!("cost=${cost:.4}"));
        }
        parts.join(" ")
    }
}

/// Metadata extracted from `<stem>.call.json` (with `.out.json` fallback for `usage`).
#[derive(Debug, Clone, Default)]
pub(crate) struct CallMeta {
    pub tool: Option<AiTool>,
    pub model: Option<String>,
    pub started: Option<String>,
    pub duration_ms: Option<u64>,
    pub outcome: Option<String>,
    pub usage: Option<AiUsage>,
}

fn u64_field(obj: &Value, key: &str) -> u64 {
    obj.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// Extracts normalized token usage from a CLI's raw JSONL stdout.
pub(crate) fn parse_stdout(tool: AiTool, stdout: &str) -> Option<AiUsage> {
    match tool {
        AiTool::Codex => parse_codex(stdout),
        AiTool::Agy => parse_agy(stdout),
        AiTool::Claude => parse_claude(stdout),
    }
}

fn parse_codex(stdout: &str) -> Option<AiUsage> {
    let mut total = AiUsage::default();
    let mut found = false;
    for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(ev) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if ev.get("type").and_then(Value::as_str) != Some("turn.completed") {
            continue;
        }
        let Some(u) = ev.get("usage").filter(|v| v.is_object()) else {
            continue;
        };
        found = true;
        let raw_in = u64_field(u, "input_tokens");
        let cr = u64_field(u, "cached_input_tokens");
        let cw = u64_field(u, "cache_write_input_tokens");
        let in_t = if raw_in >= cr.saturating_add(cw) {
            raw_in
        } else {
            raw_in.saturating_add(cr).saturating_add(cw)
        };
        let out_t = u64_field(u, "output_tokens");
        let th_t = u64_field(u, "reasoning_output_tokens");
        total.input_tokens = total.input_tokens.saturating_add(in_t);
        total.cache_read_tokens = total.cache_read_tokens.saturating_add(cr);
        total.cache_write_tokens = total.cache_write_tokens.saturating_add(cw);
        total.output_tokens = total.output_tokens.saturating_add(out_t);
        total.thinking_tokens = total.thinking_tokens.saturating_add(th_t);
        total.total_tokens = total
            .total_tokens
            .saturating_add(in_t.saturating_add(out_t));
    }
    found.then_some(total)
}

fn parse_agy(stdout: &str) -> Option<AiUsage> {
    // Prefer the final `event=result` envelope.
    for line in stdout.lines().rev().filter(|l| !l.trim().is_empty()) {
        let Ok(ev) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if ev.get("event").and_then(Value::as_str) != Some("result") {
            continue;
        }
        if let Some(u) = ev
            .get("result")
            .and_then(|r| r.get("usage"))
            .filter(|v| v.is_object())
        {
            return Some(agy_usage_obj(u));
        }
    }
    // Fallback: sum `DONE` step_update events if the result envelope lacked usage.
    let mut total = AiUsage::default();
    let mut found = false;
    for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(ev) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if ev.get("event").and_then(Value::as_str) != Some("step_update") {
            continue;
        }
        let Some(su) = ev.get("step_update") else {
            continue;
        };
        if su.get("state").and_then(Value::as_str) != Some("DONE") {
            continue;
        }
        let Some(u) = su.get("usage").filter(|v| v.is_object()) else {
            continue;
        };
        found = true;
        total.add(&agy_usage_obj(u));
    }
    found.then_some(total)
}

fn agy_usage_obj(u: &Value) -> AiUsage {
    let cr = u64_field(u, "cache_read_tokens");
    let cw = u64_field(u, "cache_write_tokens");
    let in_t = u64_field(u, "input_tokens")
        .saturating_add(cr)
        .saturating_add(cw);
    let out_t = u64_field(u, "output_tokens");
    let th_t = u64_field(u, "thinking_tokens");
    AiUsage {
        input_tokens: in_t,
        cache_read_tokens: cr,
        cache_write_tokens: cw,
        output_tokens: out_t,
        thinking_tokens: th_t,
        total_tokens: in_t.saturating_add(out_t),
        cost_usd: None,
    }
}

fn parse_claude(stdout: &str) -> Option<AiUsage> {
    for line in stdout.lines().rev().filter(|l| !l.trim().is_empty()) {
        let Ok(ev) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if ev.get("type").and_then(Value::as_str) != Some("result") {
            continue;
        }
        let Some(u) = ev.get("usage").filter(|v| v.is_object()) else {
            continue;
        };
        let cr = u64_field(u, "cache_read_input_tokens");
        let cw = u64_field(u, "cache_creation_input_tokens");
        let in_t = u64_field(u, "input_tokens")
            .saturating_add(cr)
            .saturating_add(cw);
        let out_t = u64_field(u, "output_tokens");
        let th_t = u
            .get("output_tokens_details")
            .map_or(0, |d| u64_field(d, "thinking_tokens"));
        let cost_usd = ev.get("total_cost_usd").and_then(Value::as_f64);
        return Some(AiUsage {
            input_tokens: in_t,
            cache_read_tokens: cr,
            cache_write_tokens: cw,
            output_tokens: out_t,
            thinking_tokens: th_t,
            total_tokens: in_t.saturating_add(out_t),
            cost_usd,
        });
    }
    None
}

/// Reads `<stem>.call.json` and backfills `usage` from `<stem>.out.json` when missing.
pub(crate) fn read_call_record(ai_dir: &Path, stem: &str) -> CallMeta {
    let Ok(raw) = fs::read_to_string(ai_dir.join(format!("{stem}.call.json"))) else {
        return CallMeta::default();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return CallMeta::default();
    };
    if !val.is_object() {
        return CallMeta::default();
    }
    let text = |key: &str| {
        val.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let tool = val
        .get("tool")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<AiTool>().ok());
    let mut usage = val
        .get("usage")
        .and_then(|u| serde_json::from_value::<AiUsage>(u.clone()).ok());
    if usage.is_none()
        && let Some(tool) = tool
        && let Ok(out) = fs::read_to_string(ai_dir.join(format!("{stem}.out.json")))
    {
        usage = parse_stdout(tool, &out);
    }
    CallMeta {
        tool,
        model: text("model"),
        started: text("started"),
        duration_ms: val.get("duration_ms").and_then(Value::as_u64),
        outcome: text("outcome"),
        usage,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_codex_agy_and_claude_usage() {
        let codex = r#"{"type":"item.completed","item":{"type":"agent_message","text":"ok"}}
{"type":"turn.completed","usage":{"input_tokens":66620,"cached_input_tokens":8192,"cache_write_input_tokens":0,"output_tokens":13202,"reasoning_output_tokens":45}}"#;
        let u = parse_stdout(AiTool::Codex, codex).unwrap();
        assert_eq!(u.input_tokens, 66620);
        assert_eq!(u.cache_read_tokens, 8192);
        assert_eq!(u.output_tokens, 13202);
        assert_eq!(u.thinking_tokens, 45);
        assert_eq!(u.total_tokens, 79822);
        assert_eq!(u.cost_usd, None);

        assert!(parse_stdout(AiTool::Codex, r#"{"type":"turn.completed"}"#).is_none());

        let agy = r#"{"event":"step_update","step_update":{"state":"DONE","usage":{"input_tokens":10,"output_tokens":2,"cache_read_tokens":5}}}
{"event":"result","result":{"status":"SUCCESS","usage":{"input_tokens":62172,"output_tokens":43056,"thinking_tokens":22974,"cache_read_tokens":44216,"total_tokens":105228}}}"#;
        let u = parse_stdout(AiTool::Agy, agy).unwrap();
        assert_eq!(u.input_tokens, 106388);
        assert_eq!(u.cache_read_tokens, 44216);
        assert_eq!(u.output_tokens, 43056);
        assert_eq!(u.thinking_tokens, 22974);
        assert_eq!(u.total_tokens, 149444);

        let claude = r#"{"type":"result","total_cost_usd":1.1696468,"usage":{"input_tokens":2,"cache_creation_input_tokens":91278,"cache_read_input_tokens":2274,"output_tokens":21948,"output_tokens_details":{"thinking_tokens":7620}}}"#;
        let u = parse_stdout(AiTool::Claude, claude).unwrap();
        assert_eq!(u.input_tokens, 93554);
        assert_eq!(u.cache_read_tokens, 2274);
        assert_eq!(u.cache_write_tokens, 91278);
        assert_eq!(u.output_tokens, 21948);
        assert_eq!(u.thinking_tokens, 7620);
        assert_eq!(u.total_tokens, 115502);
        assert!((u.cost_usd.unwrap() - 1.1696468).abs() < 1e-6);
    }

    #[test]
    fn read_call_record_falls_back_to_out_json_and_handles_corrupt_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("note-a1-1.call.json"),
            r#"{"tool":"codex","model":"gpt-6.3-astra","duration_ms":1200,"outcome":"ok"}"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("note-a1-1.out.json"),
            r#"{"type":"turn.completed","usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":30}}"#,
        )
        .unwrap();
        let meta = read_call_record(dir.path(), "note-a1-1");
        assert_eq!(meta.tool, Some(AiTool::Codex));
        assert_eq!(meta.duration_ms, Some(1200));
        assert_eq!(meta.usage.unwrap().total_tokens, 130);

        fs::write(dir.path().join("bad-a1-1.call.json"), "{not json").unwrap();
        let bad = read_call_record(dir.path(), "bad-a1-1");
        assert_eq!(bad.tool, None);
        assert_eq!(bad.usage, None);
    }
}
