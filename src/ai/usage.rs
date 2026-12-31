//! Normalized token usage parsed from agy, codex and claude CLI outputs, plus readers for
//! per-call metadata and cross-job usage aggregation.

use std::{collections::BTreeMap, fs, path::Path, sync::OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use crate::pipeline::AiTool;

/// Per-model token pricing in USD per 1M tokens, loaded from `config/ai.json`.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPricing {
    pub input: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub output: f64,
}

#[derive(Deserialize)]
struct BuiltinPricing {
    #[serde(default)]
    pricing: BTreeMap<String, ModelPricing>,
}

/// Pricing map compiled in from `config/ai.json` for step subprocesses and fallback lookups.
pub(crate) fn builtin_pricing() -> &'static BTreeMap<String, ModelPricing> {
    static MAP: OnceLock<BTreeMap<String, ModelPricing>> = OnceLock::new();
    MAP.get_or_init(|| {
        serde_json::from_str::<BuiltinPricing>(include_str!("../../config/ai.json"))
            .map(|b| b.pricing)
            .unwrap_or_default()
    })
}

fn find_pricing<'a>(
    model: &str,
    pricing: &'a BTreeMap<String, ModelPricing>,
) -> Option<&'a ModelPricing> {
    let base = model.split_once('@').map_or(model, |(m, _)| m);
    if let Some(exact) = pricing.get(model).or_else(|| pricing.get(base)) {
        return Some(exact);
    }
    let lower = model.to_ascii_lowercase();
    let fallback_key = if lower.contains("helium") || lower.contains("flash") {
        "gemini-helium-high"
    } else if lower.contains("carbon") || lower.contains("pro") {
        "gemini-4-carbon-high"
    } else if lower.contains("neon") {
        "gemini-4-neon-high"
    } else if lower.contains("sol") || lower.contains("mini") {
        "gpt-6.2-sol"
    } else if lower.contains("astra") || lower.contains("gpt") {
        "gpt-6.3-astra"
    } else if lower.contains("sonnet") {
        "claude-sonnet-5-5"
    } else if lower.contains("opus") {
        "claude-opus-5-5"
    } else {
        return None;
    };
    pricing
        .get(fallback_key)
        .or_else(|| builtin_pricing().get(fallback_key))
}

/// Returns the provider-reported cost when present, or estimates USD from token counts and
/// `pricing` (with substring fallback for renamed or preview model tags).
pub(crate) fn estimate_cost_usd(
    usage: &AiUsage,
    model: Option<&str>,
    pricing: &BTreeMap<String, ModelPricing>,
) -> f64 {
    if let Some(cost) = usage.cost_usd {
        return cost;
    }
    let Some(p) = model.and_then(|m| find_pricing(m, pricing)) else {
        return 0.0;
    };
    let uncached = usage
        .input_tokens
        .saturating_sub(usage.cache_read_tokens)
        .saturating_sub(usage.cache_write_tokens);
    (uncached as f64 * p.input
        + usage.cache_read_tokens as f64 * p.cache_read
        + usage.cache_write_tokens as f64 * p.cache_write
        + usage.output_tokens as f64 * p.output)
        / 1_000_000.0
}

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
    /// Provider-reported cost when present, otherwise estimated from `config/ai.json` pricing.
    #[serde(default)]
    pub estimated_cost_usd: f64,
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
        self.estimated_cost_usd += other.estimated_cost_usd;
    }

    pub(crate) fn with_cost(
        mut self,
        model: Option<&str>,
        pricing: &BTreeMap<String, ModelPricing>,
    ) -> Self {
        self.estimated_cost_usd = estimate_cost_usd(&self, model, pricing);
        self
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
        } else if self.estimated_cost_usd > 0.0 {
            parts.push(format!("est=${:.4}", self.estimated_cost_usd));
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
pub(crate) fn parse_stdout(tool: AiTool, stdout: &str, model: Option<&str>) -> Option<AiUsage> {
    let usage = match tool {
        AiTool::Codex => parse_codex(stdout),
        AiTool::Agy => parse_agy(stdout),
        AiTool::Claude => parse_claude(stdout),
    }?;
    Some(usage.with_cost(model, builtin_pricing()))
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
        estimated_cost_usd: 0.0,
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
            estimated_cost_usd: 0.0,
        });
    }
    None
}

/// Reads `<stem>.call.json`, backfilling `usage` from `<stem>.out.json` when missing and
/// computing `estimated_cost_usd` from `pricing`.
pub(crate) fn read_call_record(
    ai_dir: &Path,
    stem: &str,
    pricing: &BTreeMap<String, ModelPricing>,
) -> CallMeta {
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
    let model = text("model");
    let mut usage = val
        .get("usage")
        .and_then(|u| serde_json::from_value::<AiUsage>(u.clone()).ok());
    if usage.is_none()
        && let Some(tool) = tool
        && let Ok(out) = fs::read_to_string(ai_dir.join(format!("{stem}.out.json")))
    {
        usage = parse_stdout(tool, &out, model.as_deref());
    }
    let usage = usage.map(|u| u.with_cost(model.as_deref(), pricing));
    CallMeta {
        tool,
        model,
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
        let u = parse_stdout(AiTool::Codex, codex, Some("gpt-6.3-astra")).unwrap();
        assert_eq!(u.input_tokens, 66620);
        assert_eq!(u.cache_read_tokens, 8192);
        assert_eq!(u.output_tokens, 13202);
        assert_eq!(u.thinking_tokens, 45);
        assert_eq!(u.total_tokens, 79822);
        assert_eq!(u.cost_usd, None);
        // uncached = 66620 - 8192 = 58428 @ 2.50, cache_read = 8192 @ 0.25, output = 13202 @ 15.00
        let want_codex = (58428.0 * 2.50 + 8192.0 * 0.25 + 13202.0 * 15.00) / 1_000_000.0;
        assert!((u.estimated_cost_usd - want_codex).abs() < 1e-9);

        assert!(parse_stdout(AiTool::Codex, r#"{"type":"turn.completed"}"#, None).is_none());

        let agy = r#"{"event":"step_update","step_update":{"state":"DONE","usage":{"input_tokens":10,"output_tokens":2,"cache_read_tokens":5}}}
{"event":"result","result":{"status":"SUCCESS","usage":{"input_tokens":62172,"output_tokens":43056,"thinking_tokens":22974,"cache_read_tokens":44216,"total_tokens":105228}}}"#;
        let u = parse_stdout(AiTool::Agy, agy, Some("gemini-helium-high")).unwrap();
        assert_eq!(u.input_tokens, 106388);
        assert_eq!(u.cache_read_tokens, 44216);
        assert_eq!(u.output_tokens, 43056);
        assert_eq!(u.thinking_tokens, 22974);
        assert_eq!(u.total_tokens, 149444);
        let want_agy = (62172.0 * 0.50 + 44216.0 * 0.05 + 43056.0 * 3.00) / 1_000_000.0;
        assert!((u.estimated_cost_usd - want_agy).abs() < 1e-9);

        let claude = r#"{"type":"result","total_cost_usd":1.1696468,"usage":{"input_tokens":2,"cache_creation_input_tokens":91278,"cache_read_input_tokens":2274,"output_tokens":21948,"output_tokens_details":{"thinking_tokens":7620}}}"#;
        let u = parse_stdout(AiTool::Claude, claude, Some("claude-opus-5-5")).unwrap();
        assert_eq!(u.input_tokens, 93554);
        assert_eq!(u.cache_read_tokens, 2274);
        assert_eq!(u.cache_write_tokens, 91278);
        assert_eq!(u.output_tokens, 21948);
        assert_eq!(u.thinking_tokens, 7620);
        assert_eq!(u.total_tokens, 115502);
        assert!((u.cost_usd.unwrap() - 1.1696468).abs() < 1e-6);
        assert!((u.estimated_cost_usd - 1.1696468).abs() < 1e-6);
    }

    #[test]
    fn estimate_cost_covers_exact_fallback_cached_math_and_passthrough() {
        let pricing = builtin_pricing();
        // Exact match with uncached, cache_read, cache_write, and output tokens.
        let mut usage = AiUsage {
            input_tokens: 1_000_000,
            cache_read_tokens: 200_000,
            cache_write_tokens: 100_000,
            output_tokens: 50_000,
            thinking_tokens: 10_000,
            total_tokens: 1_050_000,
            cost_usd: None,
            estimated_cost_usd: 0.0,
        };
        let exact = estimate_cost_usd(&usage, Some("claude-sonnet-5-5"), pricing);
        // uncached = 700k @ 3.00, cache_read = 200k @ 0.30, cache_write = 100k @ 3.75, output = 50k @ 15.00
        let want = 0.7 * 3.00 + 0.2 * 0.30 + 0.1 * 3.75 + 0.05 * 15.00;
        assert!((exact - want).abs() < 1e-9);
        let with_effort = estimate_cost_usd(&usage, Some("claude-sonnet-5-5@high"), pricing);
        assert!((with_effort - want).abs() < 1e-9);

        // Substring fallbacks map cleanly to their tier pricing.
        for (alias, canonical) in [
            ("gemini-2.5-flash", "gemini-helium-high"),
            ("gemini-pro-preview", "gemini-4-carbon-high"),
            ("neon-exp", "gemini-4-neon-high"),
            ("gpt-5-mini", "gpt-6.2-sol"),
            ("gpt-6-preview", "gpt-6.3-astra"),
            ("my-sonnet-test", "claude-sonnet-5-5"),
            ("opus-latest", "claude-opus-5-5"),
        ] {
            let by_alias = estimate_cost_usd(&usage, Some(alias), pricing);
            let by_canon = estimate_cost_usd(&usage, Some(canonical), pricing);
            assert!((by_alias - by_canon).abs() < 1e-9, "{alias} vs {canonical}");
        }
        assert_eq!(
            estimate_cost_usd(&usage, Some("unknown-model"), pricing),
            0.0
        );

        // Explicit cost_usd passes through unchanged even for unknown models.
        usage.cost_usd = Some(0.42);
        assert!((estimate_cost_usd(&usage, Some("unknown-model"), pricing) - 0.42).abs() < 1e-9);

        // Saturating subtraction prevents underflow on inconsistent cache counts.
        let weird = AiUsage {
            input_tokens: 100,
            cache_read_tokens: 80,
            cache_write_tokens: 80,
            output_tokens: 0,
            ..AiUsage::default()
        };
        let cost = estimate_cost_usd(&weird, Some("gemini-helium-high"), pricing);
        let want_weird = (80.0 * 0.05 + 80.0 * 0.50) / 1_000_000.0;
        assert!((cost - want_weird).abs() < 1e-12);

        // `add` sums estimated_cost_usd across calls.
        let mut a = AiUsage {
            estimated_cost_usd: 0.12,
            ..AiUsage::default()
        };
        let b = AiUsage {
            estimated_cost_usd: 0.34,
            ..AiUsage::default()
        };
        a.add(&b);
        assert!((a.estimated_cost_usd - 0.46).abs() < 1e-9);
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
        let meta = read_call_record(dir.path(), "note-a1-1", builtin_pricing());
        assert_eq!(meta.tool, Some(AiTool::Codex));
        assert_eq!(meta.duration_ms, Some(1200));
        let usage = meta.usage.unwrap();
        assert_eq!(usage.total_tokens, 130);
        assert!(usage.estimated_cost_usd > 0.0);

        fs::write(dir.path().join("bad-a1-1.call.json"), "{not json").unwrap();
        let bad = read_call_record(dir.path(), "bad-a1-1", builtin_pricing());
        assert_eq!(bad.tool, None);
        assert_eq!(bad.usage, None);
    }
}
