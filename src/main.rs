//! Flori: one process serves the web UI and runs two fixed pipelines.
//! `flori serve` starts the server and executor. `flori step <name> <job_dir> <out_dir>` runs one
//! built-in step as a child process of the executor (contract 1 in docs/contracts.md).

mod ai;
mod api;
mod db;
mod exec;
mod http;
mod pipeline;
mod prompts;
mod publish;
mod system;
mod translate;
mod video;

use std::{collections::BTreeMap, env, path::Path, path::PathBuf, process::ExitCode, sync::Arc};

use serde::Deserialize;

use ai::usage::ModelPricing;
use pipeline::{AiTool, StepFailure, StepName};

const BUILTIN_AI_CONFIG: &str = include_str!("../config/ai.json");

/// Per-tool model names for note generation, translation, and video transcription.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolModels {
    pub note: String,
    pub translate: String,
    pub transcribe: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct AiDefaults {
    note_tool: AiTool,
    translate_tool: AiTool,
    transcribe_tool: AiTool,
    tools: BTreeMap<AiTool, ToolModels>,
    #[serde(default)]
    pricing: BTreeMap<String, ModelPricing>,
}

/// Runtime configuration. Environment variables override defaults loaded from `config/ai.json`.
#[derive(Debug, Clone)]
pub struct Config {
    pub data_dir: PathBuf,
    pub listen: String,
    pub web_user: String,
    pub web_password: String,
    /// Built frontend (`index.html` and assets).
    pub static_dir: PathBuf,
    /// Python steps and `feed.py`.
    pub steps_dir: PathBuf,
    /// Binary started for built-in steps. Tests point it at a fake.
    pub self_exe: PathBuf,
    /// The AI CLIs, and YouTube while `video_proxy` is unset.
    pub proxy: Option<String>,
    /// YouTube only; see [`Config::youtube_proxy`].
    pub video_proxy: Option<String>,
    pub public_url: String,
    pub vault_name: String,
    pub ai_tool: AiTool,
    pub translate_tool: AiTool,
    pub transcribe_tool: AiTool,
    pub ai_models: BTreeMap<AiTool, ToolModels>,
    pub pricing: BTreeMap<String, ModelPricing>,
    /// Background feed poll interval in minutes; 0 disables polling.
    pub feed_interval_mins: u64,
    pub bili_sessdata: Option<String>,
    pub claude_oauth_token: Option<String>,
    pub codex_home: Option<PathBuf>,
}

fn validate_tool_model(tool: AiTool, value: &str, label: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if tool == AiTool::Codex {
        pipeline::parse_codex_model(value).map_err(|e| format!("{label}: {e}"))?;
    }
    Ok(())
}

fn parse_ai_defaults(raw: &str, source: &str) -> Result<AiDefaults, String> {
    let defaults: AiDefaults =
        serde_json::from_str(raw).map_err(|e| format!("parse {source}: {e}"))?;
    for tool in AiTool::ALL {
        let models = defaults
            .tools
            .get(&tool)
            .ok_or_else(|| format!("{source}: missing tools.{tool}"))?;
        for (field, value) in [
            ("note", &models.note),
            ("translate", &models.translate),
            ("transcribe", &models.transcribe),
        ] {
            validate_tool_model(tool, value, &format!("{source}: tools.{tool}.{field}"))?;
        }
    }
    for (model, price) in &defaults.pricing {
        for (field, value) in [
            ("input", price.input),
            ("cache_read", price.cache_read),
            ("cache_write", price.cache_write),
            ("output", price.output),
        ] {
            if !value.is_finite() || value < 0.0 {
                return Err(format!(
                    "{source}: pricing.{model}.{field} must be a non-negative finite number"
                ));
            }
        }
    }
    Ok(defaults)
}

fn load_ai_defaults() -> Result<AiDefaults, String> {
    if let Some(path) = optional("FLORI_AI_CONFIG") {
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| format!("read FLORI_AI_CONFIG ({path}): {e}"))?;
        return parse_ai_defaults(&raw, &path);
    }
    for candidate in ["/app/config/ai.json", "config/ai.json"] {
        if Path::new(candidate).is_file() {
            let raw =
                std::fs::read_to_string(candidate).map_err(|e| format!("read {candidate}: {e}"))?;
            return parse_ai_defaults(&raw, candidate);
        }
    }
    parse_ai_defaults(BUILTIN_AI_CONFIG, "built-in config/ai.json")
}

impl Config {
    fn from_env() -> Result<Config, String> {
        let data_dir = PathBuf::from(var_or("FLORI_DATA_DIR", "/data"));
        let defaults = load_ai_defaults()?;
        let ai_tool: AiTool = match optional("FLORI_AI_TOOL") {
            Some(raw) => raw
                .parse()
                .map_err(|_| format!("FLORI_AI_TOOL must be agy, codex or claude, got {raw:?}"))?,
            None => defaults.note_tool,
        };
        let translate_tool: AiTool = match optional("FLORI_TRANSLATE_TOOL") {
            Some(raw) => raw.parse().map_err(|_| {
                format!("FLORI_TRANSLATE_TOOL must be agy, codex or claude, got {raw:?}")
            })?,
            None => defaults.translate_tool,
        };
        let transcribe_tool: AiTool = match optional("FLORI_TRANSCRIBE_TOOL") {
            Some(raw) => raw.parse().map_err(|_| {
                format!("FLORI_TRANSCRIBE_TOOL must be agy, codex or claude, got {raw:?}")
            })?,
            None => defaults.transcribe_tool,
        };
        let mut ai_models = BTreeMap::new();
        for tool in AiTool::ALL {
            let prefix = tool.as_str().to_ascii_uppercase();
            let def = &defaults.tools[&tool];
            let resolve = |step: &str, fallback: &str| -> Result<String, String> {
                let name = format!("FLORI_{prefix}_MODEL_{step}");
                match optional(&name) {
                    Some(val) => {
                        validate_tool_model(tool, &val, &name)?;
                        Ok(val)
                    }
                    None => Ok(fallback.to_owned()),
                }
            };
            ai_models.insert(
                tool,
                ToolModels {
                    note: resolve("NOTE", &def.note)?,
                    translate: resolve("TRANSLATE", &def.translate)?,
                    transcribe: resolve("TRANSCRIBE", &def.transcribe)?,
                },
            );
        }
        let feed_interval_mins = match optional("FLORI_FEED_INTERVAL_MINS") {
            Some(raw) => raw.parse::<u64>().map_err(|_| {
                format!("FLORI_FEED_INTERVAL_MINS must be a non-negative integer, got {raw:?}")
            })?,
            None => 60,
        };
        Ok(Config {
            listen: var_or("FLORI_LISTEN", "0.0.0.0:8780"),
            web_user: var_or("FLORI_WEB_USER", "flori"),
            web_password: required("FLORI_WEB_PASSWORD")?,
            static_dir: PathBuf::from(var_or("FLORI_STATIC_DIR", "/app/web")),
            steps_dir: PathBuf::from(var_or("FLORI_STEPS_DIR", "/app/steps")),
            self_exe: env::current_exe().map_err(|e| format!("current_exe: {e}"))?,
            proxy: optional("FLORI_PROXY"),
            video_proxy: optional("FLORI_VIDEO_PROXY"),
            public_url: required("FLORI_PUBLIC_URL")?
                .trim_end_matches('/')
                .to_owned(),
            vault_name: var_or("FLORI_VAULT_NAME", "flori"),
            ai_tool,
            translate_tool,
            transcribe_tool,
            ai_models,
            pricing: defaults.pricing,
            feed_interval_mins,
            bili_sessdata: optional("FLORI_BILI_SESSDATA"),
            claude_oauth_token: optional("CLAUDE_CODE_OAUTH_TOKEN"),
            codex_home: optional("CODEX_HOME").map(PathBuf::from),
            data_dir,
        })
    }

    pub fn models(&self, tool: AiTool) -> &ToolModels {
        &self.ai_models[&tool]
    }

    pub fn translate_model(&self, tool: AiTool) -> &str {
        &self.models(tool).translate
    }

    pub fn transcribe_model(&self, tool: AiTool) -> &str {
        &self.models(tool).transcribe
    }

    /// The proxy of every yt-dlp request to YouTube, the download and the feed listing alike:
    /// FLORI_VIDEO_PROXY, or FLORI_PROXY when that is unset. Bilibili never takes a proxy.
    pub fn youtube_proxy(&self) -> Option<&str> {
        self.video_proxy.as_deref().or(self.proxy.as_deref())
    }
}

fn optional(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

fn var_or(name: &str, default: &str) -> String {
    optional(name).unwrap_or_else(|| default.to_owned())
}

fn required(name: &str) -> Result<String, String> {
    optional(name).ok_or_else(|| format!("{name} is required"))
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["serve"] => serve(),
        ["step", name, job_dir, out_dir] => step(name, Path::new(job_dir), Path::new(out_dir)),
        _ => {
            eprintln!("usage: flori serve | flori step <name> <job_dir> <out_dir>");
            ExitCode::from(2)
        }
    }
}

fn serve() -> ExitCode {
    let config = match Config::from_env() {
        Ok(config) => Arc::new(config),
        Err(err) => {
            eprintln!("flori: {err}");
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("flori: tokio runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run_server(config)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("flori: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn run_server(config: Arc<Config>) -> Result<(), String> {
    let db = db::open(&config.data_dir.join("flori.sqlite"))
        .await
        .map_err(|e| format!("open database: {e}"))?;
    let exec = exec::start(db.clone(), config.clone()).await?;
    let refresh = http::FeedRefresh::default();
    http::spawn_feed_poller(db.clone(), config.clone(), exec.clone(), refresh.clone());
    let listener = tokio::net::TcpListener::bind(&config.listen)
        .await
        .map_err(|e| format!("bind {}: {e}", config.listen))?;
    eprintln!(
        "flori {} listening on {}",
        env!("CARGO_PKG_VERSION"),
        config.listen
    );
    let app = http::router_with_refresh(http::AppState { db, exec, config }, refresh);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|e| format!("serve: {e}"))
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::terminate()) {
        Ok(mut term) => {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

fn step(name: &str, job_dir: &Path, out_dir: &Path) -> ExitCode {
    let result = match name.parse::<StepName>() {
        Ok(name) => run_step(name, job_dir, out_dir),
        Err(err) => Err(StepFailure::permanent(err)),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("{}", failure.message);
            ExitCode::from(failure.exit as u8)
        }
    }
}

fn run_step(name: StepName, job_dir: &Path, out_dir: &Path) -> pipeline::StepResult {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| StepFailure::retry(format!("tokio runtime: {e}")))?;
    runtime.block_on(async {
        match name {
            StepName::VideoFetch => video::fetch(job_dir, out_dir).await,
            StepName::VideoTranscribe => video::transcribe(job_dir, out_dir).await,
            StepName::VideoFrames => video::frames(job_dir, out_dir).await,
            StepName::Note => ai::note(job_dir, out_dir).await,
            StepName::Translate => translate::run(job_dir, out_dir).await,
            StepName::Publish => publish::run(job_dir, out_dir).await,
            StepName::ArxivFetch | StepName::ArxivConvert => Err(StepFailure::permanent(format!(
                "{name} runs as steps/arxiv.py, not as a built-in step"
            ))),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_ai_config_is_valid() {
        let defaults = parse_ai_defaults(BUILTIN_AI_CONFIG, "config/ai.json").unwrap();
        assert_eq!(defaults.note_tool, AiTool::Codex);
        assert_eq!(defaults.translate_tool, AiTool::Agy);
        assert_eq!(defaults.transcribe_tool, AiTool::Agy);
        assert_eq!(defaults.tools[&AiTool::Agy].note, "gemini-4-neon-high");
        assert_eq!(defaults.tools[&AiTool::Codex].note, "gpt-6.3-astra@ultra");
        assert_eq!(defaults.tools[&AiTool::Codex].translate, "gpt-6.2-sol");
        assert_eq!(
            defaults.tools[&AiTool::Codex].transcribe,
            "gpt-6.3-astra@ultra"
        );
        assert_eq!(
            defaults.tools[&AiTool::Agy].transcribe,
            "gemini-helium-high"
        );
        assert_eq!(defaults.pricing.len(), 7);
        assert_eq!(defaults.pricing["gpt-6.2-sol"].cache_read, 0.125);
        assert_eq!(defaults.pricing["claude-opus-5-5"].output, 25.0);
    }

    #[test]
    fn parse_ai_defaults_rejects_missing_tool_or_empty_model() {
        let missing = r#"{"note_tool":"codex","translate_tool":"agy","transcribe_tool":"agy","tools":{"agy":{"note":"a","translate":"b","transcribe":"c"}}}"#;
        assert!(
            parse_ai_defaults(missing, "test")
                .unwrap_err()
                .contains("missing tools.")
        );

        let empty = r#"{"note_tool":"codex","translate_tool":"agy","transcribe_tool":"agy","tools":{
            "agy":{"note":"a","translate":"b","transcribe":" "},
            "codex":{"note":"a","translate":"b","transcribe":"c"},
            "claude":{"note":"a","translate":"b","transcribe":"c"}
        }}"#;
        assert!(
            parse_ai_defaults(empty, "test")
                .unwrap_err()
                .contains("must not be empty")
        );

        for bad in [
            "gpt-6.3-astra@",
            "@ultra",
            "gpt-6.3-astra@ultra@x",
            "gpt-6.3-astra @ultra",
        ] {
            let malformed = format!(
                r#"{{"note_tool":"codex","translate_tool":"agy","transcribe_tool":"agy","tools":{{
                    "agy":{{"note":"a","translate":"b","transcribe":"c"}},
                    "codex":{{"note":"{bad}","translate":"b","transcribe":"c"}},
                    "claude":{{"note":"a","translate":"b","transcribe":"c"}}
                }}}}"#
            );
            assert!(
                parse_ai_defaults(&malformed, "test")
                    .unwrap_err()
                    .contains("invalid codex model"),
                "{bad}"
            );
        }
    }
}
