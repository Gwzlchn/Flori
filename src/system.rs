//! `GET /api/system`: a read-only picture of the running instance. Every field is copied by
//! name into `SystemInfo`; `Config` itself is never serialized, and secrets appear only as
//! "configured or not".

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::Path,
};

use axum::{Json, extract::State};
use time::{Date, Duration, OffsetDateTime, macros::offset};

use crate::{
    ai::usage::{ModelPricing, read_call_record},
    api::{AiCallLogEntry, AiModelUsage, AiUsageBucket, AiUsageSummary, SystemInfo, WeekUse},
    db,
    http::{AppState, Error},
    pipeline::{AiSpec, AiTool},
};

/// The usage gate in CLAUDE.md: submissions a week has to reach.
const WEEKLY_GOAL: u32 = 3;
const WEEKS: i64 = 4;
const RECENT_CALLS: usize = 25;

/// Set by `just image`; other builds do not know their commit.
const COMMIT: &str = match option_env!("FLORI_BUILD_COMMIT") {
    Some(commit) => commit,
    None => "unknown",
};

#[utoipa::path(get, path = "/api/system", responses((status = 200, body = SystemInfo)))]
pub async fn get_system(State(s): State<AppState>) -> Result<Json<SystemInfo>, Error> {
    let config = &s.config;
    let today = OffsetDateTime::now_utc().to_offset(offset!(+8)).date();
    let first = week_start(today) - Duration::weeks(WEEKS - 1);
    let days = db::submissions_since(&s.db, &first.to_string()).await?;
    let (domains, collections, notes) = db::counts(&s.db).await?;
    let titles: Vec<(i64, Option<String>)> = sqlx::query_as("SELECT id, title FROM jobs")
        .fetch_all(&s.db)
        .await?;
    let title_map: HashMap<i64, Option<String>> = titles.into_iter().collect();
    let ai_usage = collect_ai_usage(
        &db::jobs_root(&config.data_dir),
        &title_map,
        today,
        &config.pricing,
    );
    let tools = s.exec.tools();
    // Sizes of the filesystem under the data directory; a failed statvfs only blanks them.
    let disk = rustix::fs::statvfs(&config.data_dir).ok();
    let ai_spec = |tool: AiTool| {
        let models = config.models(tool);
        AiSpec {
            tool,
            model_note: models.note.clone(),
            model_translate: models.translate.clone(),
            model_transcribe: Some(models.transcribe.clone()),
            cli_version: tools.cli_version(tool).to_owned(),
            translate_tool: None,
            translate_cli_version: None,
            transcribe_tool: None,
            transcribe_cli_version: None,
        }
    };
    Ok(Json(SystemInfo {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        commit: COMMIT.to_owned(),
        ai: ai_spec(config.ai_tool),
        translate_tool: config.translate_tool,
        translate_model: config.translate_model(config.translate_tool).to_owned(),
        transcribe_tool: config.transcribe_tool,
        ai_tools: AiTool::ALL.into_iter().map(ai_spec).collect(),
        video_model: config.transcribe_model(config.transcribe_tool).to_owned(),
        ai_usage,
        bili_login: config.bili_sessdata.is_some(),
        proxy: config.proxy.is_some(),
        ytdlp_version: tools.ytdlp_version.clone(),
        data_dir: config.data_dir.display().to_string(),
        vault_name: config.vault_name.clone(),
        disk_free_bytes: disk.as_ref().map(|d| d.f_bavail.saturating_mul(d.f_frsize)),
        disk_total_bytes: disk.as_ref().map(|d| d.f_blocks.saturating_mul(d.f_frsize)),
        domains,
        collections,
        notes,
        weekly_goal: WEEKLY_GOAL,
        weeks: weeks(today, &days),
    }))
}

/// Monday of the week `day` is in.
fn week_start(day: Date) -> Date {
    day - Duration::days(day.weekday().number_days_from_monday().into())
}

fn record_bucket(
    bucket: &mut AiUsageBucket,
    outcome: Option<&str>,
    duration_ms: Option<u64>,
    usage: Option<&crate::ai::usage::AiUsage>,
) {
    bucket.calls = bucket.calls.saturating_add(1);
    match outcome {
        Some("ok") => bucket.ok_calls = bucket.ok_calls.saturating_add(1),
        Some("failed") => bucket.failed_calls = bucket.failed_calls.saturating_add(1),
        _ => {}
    }
    bucket.duration_ms = bucket.duration_ms.saturating_add(duration_ms.unwrap_or(0));
    if let Some(u) = usage {
        bucket.usage.add(u);
    }
}

/// Scans `jobs/*/ai/*.call.json` (with `.out.json` fallback) so usage stats cover historical
/// calls immediately without requiring a new SQLite table.
fn collect_ai_usage(
    jobs_dir: &Path,
    titles: &HashMap<i64, Option<String>>,
    today: Date,
    pricing: &BTreeMap<String, ModelPricing>,
) -> AiUsageSummary {
    let today_str = today.to_string();
    let seven_days_ago = (today - Duration::days(6)).to_string();
    let mut summary = AiUsageSummary::default();
    let mut by_model: BTreeMap<(AiTool, String), AiModelUsage> = BTreeMap::new();
    let mut entries: Vec<AiCallLogEntry> = Vec::new();

    for job_entry in fs::read_dir(jobs_dir).into_iter().flatten().flatten() {
        let Some(job_id) = job_entry
            .file_name()
            .to_str()
            .and_then(|s| s.parse::<i64>().ok())
        else {
            continue;
        };
        let ai_dir = job_entry.path().join("ai");
        let job_title = titles.get(&job_id).cloned().flatten();
        for file_entry in fs::read_dir(&ai_dir).into_iter().flatten().flatten() {
            let fname = file_entry.file_name().to_string_lossy().into_owned();
            let Some(stem) = fname.strip_suffix(".call.json") else {
                continue;
            };
            let Some((head, _)) = stem.rsplit_once('-') else {
                continue;
            };
            let Some((step, _)) = head.rsplit_once("-a") else {
                continue;
            };
            let meta = read_call_record(&ai_dir, stem, pricing);
            let Some(tool) = meta.tool else {
                continue;
            };
            let model = meta.model.unwrap_or_else(|| "unknown".into());
            let started = meta.started.unwrap_or_default();
            let day = started.get(..10).unwrap_or("");
            record_bucket(
                &mut summary.total,
                meta.outcome.as_deref(),
                meta.duration_ms,
                meta.usage.as_ref(),
            );
            if day == today_str {
                record_bucket(
                    &mut summary.today,
                    meta.outcome.as_deref(),
                    meta.duration_ms,
                    meta.usage.as_ref(),
                );
            }
            if day >= seven_days_ago.as_str() {
                record_bucket(
                    &mut summary.last_7d,
                    meta.outcome.as_deref(),
                    meta.duration_ms,
                    meta.usage.as_ref(),
                );
            }
            let entry = by_model
                .entry((tool, model.clone()))
                .or_insert_with(|| AiModelUsage {
                    tool,
                    model: model.clone(),
                    calls: 0,
                    ok_calls: 0,
                    failed_calls: 0,
                    duration_ms: 0,
                    usage: crate::ai::usage::AiUsage::default(),
                });
            entry.calls = entry.calls.saturating_add(1);
            match meta.outcome.as_deref() {
                Some("ok") => entry.ok_calls = entry.ok_calls.saturating_add(1),
                Some("failed") => entry.failed_calls = entry.failed_calls.saturating_add(1),
                _ => {}
            }
            entry.duration_ms = entry
                .duration_ms
                .saturating_add(meta.duration_ms.unwrap_or(0));
            if let Some(u) = &meta.usage {
                entry.usage.add(u);
            }
            entries.push(AiCallLogEntry {
                job_id,
                job_title: job_title.clone(),
                step: step.to_owned(),
                name: stem.to_owned(),
                tool,
                model,
                started,
                duration_ms: meta.duration_ms,
                outcome: meta.outcome,
                usage: meta.usage,
            });
        }
    }
    let mut models: Vec<AiModelUsage> = by_model.into_values().collect();
    models.sort_by(|a, b| {
        b.usage
            .total_tokens
            .cmp(&a.usage.total_tokens)
            .then_with(|| b.calls.cmp(&a.calls))
    });
    entries.sort_by(|a, b| {
        b.started
            .cmp(&a.started)
            .then_with(|| b.job_id.cmp(&a.job_id))
            .then_with(|| b.name.cmp(&a.name))
    });
    entries.truncate(RECENT_CALLS);
    summary.by_model = models;
    summary.recent_calls = entries;
    summary
}

/// The week of `today` and the three before it, newest first, from `(YYYY-MM-DD, jobs created
/// that day)` rows. Days are +08:00 dates, like every `created`.
fn weeks(today: Date, days: &[(String, u32)]) -> Vec<WeekUse> {
    (0..WEEKS)
        .map(|back| {
            let start = week_start(today) - Duration::weeks(back);
            let (from, to) = (start.to_string(), (start + Duration::weeks(1)).to_string());
            let submitted = days
                .iter()
                .filter(|(day, _)| *day >= from && *day < to)
                .map(|(_, n)| n)
                .sum();
            WeekUse {
                start: from,
                submitted,
                met: submitted >= WEEKLY_GOAL,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use time::macros::date;

    use super::*;

    #[test]
    fn weeks_start_on_monday_and_count_their_own_days() {
        let days = [
            ("2026-10-18", 9), // Sunday before the window
            ("2026-10-19", 1), // Monday, first day of the oldest week
            ("2026-10-25", 2), // its Sunday
            ("2026-11-02", 2),
            ("2026-11-09", 1),
            ("2026-11-12", 3),
        ]
        .map(|(day, n)| (day.to_owned(), n));
        // A Thursday, then the Monday and Sunday of the same week.
        for today in [
            date!(2026 - 11 - 12),
            date!(2026 - 11 - 09),
            date!(2026 - 11 - 15),
        ] {
            let got: Vec<(String, u32, bool)> = weeks(today, &days)
                .into_iter()
                .map(|w| (w.start, w.submitted, w.met))
                .collect();
            let want = [
                ("2026-11-09", 4, true),
                ("2026-11-02", 2, false),
                ("2026-10-26", 0, false),
                ("2026-10-19", 3, true),
            ]
            .map(|(start, n, met)| (start.to_owned(), n, met));
            assert_eq!(got, want, "{today}");
        }
    }
}
