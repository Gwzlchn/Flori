use std::{fs, path::PathBuf, time::Duration};

use axum::{body::Body as AxumBody, http::Request as HttpRequest, http::header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use super::*;
use crate::{
    api::JobStatus,
    exec::tests::{config, fake, gone, tools, wait_for, wait_status},
};

struct App {
    dir: tempfile::TempDir,
    router: Router,
    state: AppState,
}

async fn app() -> App {
    let dir = tempfile::tempdir().unwrap();
    let config = Arc::new(config(dir.path()));
    fs::create_dir_all(&config.static_dir).unwrap();
    fs::write(config.static_dir.join("index.html"), "<!doctype html>index").unwrap();
    fs::write(config.static_dir.join("app.js"), "console.log(1)").unwrap();
    let db = db::open(&dir.path().join("t.sqlite")).await.unwrap();
    let exec = exec::launch(db.clone(), config.clone(), tools())
        .await
        .unwrap();
    let state = AppState { db, exec, config };
    App {
        router: router(state.clone()),
        dir,
        state,
    }
}

fn auth() -> String {
    format!("Basic {}", BASE64.encode("flori:test-only"))
}

impl App {
    async fn send(
        &self,
        req: HttpRequest<AxumBody>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let res = self.router.clone().oneshot(req).await.unwrap();
        let (parts, body) = res.into_parts();
        (
            parts.status,
            parts.headers,
            body.collect().await.unwrap().to_bytes().to_vec(),
        )
    }

    async fn call(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let req = HttpRequest::builder()
            .method(method)
            .uri(uri)
            .header(AUTHORIZATION, auth())
            .header(header::CONTENT_TYPE, "application/json");
        let req = req
            .body(body.map_or_else(AxumBody::empty, |b| AxumBody::from(b.to_string())))
            .unwrap();
        let (status, _, bytes) = self.send(req).await;
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn get(&self, uri: &str) -> (StatusCode, Value) {
        self.call("GET", uri, None).await
    }

    async fn post(&self, uri: &str, body: Value) -> (StatusCode, Value) {
        self.call("POST", uri, Some(body)).await
    }

    async fn put_text(&self, uri: String, text: Value) -> (StatusCode, Value) {
        self.call("PUT", &uri, Some(json!({"text": text}))).await
    }

    async fn domain(&self, name: &str) -> i64 {
        let (status, body) = self.post("/api/domains", json!({"name": name})).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["id"].as_i64().unwrap()
    }

    async fn collection(&self, domain_id: i64, name: &str) -> i64 {
        let body = json!({"domain_id": domain_id, "name": name});
        let (status, body) = self.post("/api/collections", body).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["id"].as_i64().unwrap()
    }

    fn job_dir(&self, id: i64) -> PathBuf {
        job_dir(&self.state.config.data_dir, id)
    }
}

fn code(body: &Value) -> &str {
    body["code"].as_str().unwrap_or_default()
}

#[tokio::test]
async fn auth_guards_everything_but_health() {
    let app = app().await;
    let plain = |uri: &str, auth: Option<&str>| {
        let mut req = HttpRequest::builder().uri(uri);
        if let Some(auth) = auth {
            req = req.header(AUTHORIZATION, auth);
        }
        req.body(AxumBody::empty()).unwrap()
    };
    let wrong = format!("Basic {}", BASE64.encode("flori:test-onlyX"));
    for uri in [
        "/api/domains",
        "/",
        "/jobs/1",
        "/app.js",
        "/api/jobs/1/files/job.json",
    ] {
        let (status, headers, _) = app.send(plain(uri, None)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
        assert!(
            headers[WWW_AUTHENTICATE]
                .to_str()
                .unwrap()
                .starts_with("Basic")
        );
        assert_eq!(
            app.send(plain(uri, Some(&wrong))).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            app.send(plain(uri, Some("Bearer x"))).await.0,
            StatusCode::UNAUTHORIZED
        );
    }
    let (status, _, body) = app.send(plain("/api/health", None)).await;
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));

    let ok = auth();
    for (uri, content) in [
        ("/", "index"),
        ("/jobs/12", "index"),
        ("/jobs/12/meta", "index"),
        ("/jobs/12/transcript", "index"),
        ("/app.js", "console.log(1)"),
    ] {
        let (status, _, body) = app.send(plain(uri, Some(&ok))).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert!(String::from_utf8(body).unwrap().contains(content), "{uri}");
    }
    // The page would run there under the API's weaker CSP and keep it through in-app links.
    for uri in ["/api", "/api/", "/api/nope"] {
        let (status, body) = app.get(uri).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::NOT_FOUND, "not_found"),
            "{uri}"
        );
    }
    let (status, body) = app.get("/api/jobs/abc").await;
    assert_eq!((status, code(&body)), (StatusCode::NOT_FOUND, "not_found"));
}

/// Paused clock: sleeps finish at once and move `Instant::now()` by exactly their length, so an
/// elapsed time of zero means the response was not held at all.
#[tokio::test(start_paused = true)]
async fn wrong_credentials_are_slowed_but_never_locked_out() {
    let auth_layer = middleware::from_fn_with_state(Auth::new("flori:test-only"), basic_auth);
    let router = Router::new()
        .route("/", get(|| async { "ok" }))
        .layer(auth_layer);
    let timed = |authorization: Option<String>| {
        let mut req = HttpRequest::builder().uri("/");
        if let Some(authorization) = authorization {
            req = req.header(AUTHORIZATION, authorization);
        }
        let req = req.body(AxumBody::empty()).unwrap();
        let router = router.clone();
        async move {
            let start = Instant::now();
            let status = router.oneshot(req).await.unwrap().status();
            (status, start.elapsed())
        }
    };
    let wrong = || Some(format!("Basic {}", BASE64.encode("flori:guess")));
    let at_once = (StatusCode::UNAUTHORIZED, Duration::ZERO);
    let slowed = (StatusCode::UNAUTHORIZED, FAILURE_DELAY);
    // A browser's first request has no credentials yet: answered at once and not counted.
    for _ in 0..3 * FAILURE_LIMIT {
        assert_eq!(timed(None).await, at_once);
    }
    for _ in 0..FAILURE_LIMIT {
        assert_eq!(timed(wrong()).await, at_once);
    }
    assert_eq!(timed(wrong()).await, slowed);
    assert_eq!(timed(Some("Bearer x".into())).await, slowed);
    assert_eq!(timed(Some(auth())).await, (StatusCode::OK, Duration::ZERO));
    assert_eq!(timed(None).await, at_once);
    // Concurrent guesses each wait the delay once instead of queueing behind each other.
    let start = Instant::now();
    let mut guesses = tokio::task::JoinSet::new();
    for _ in 0..5 {
        guesses.spawn(timed(wrong()));
    }
    while let Some(result) = guesses.join_next().await {
        assert_eq!(result.unwrap(), slowed);
    }
    assert_eq!(start.elapsed(), FAILURE_DELAY);
    tokio::time::advance(FAILURE_WINDOW).await;
    assert_eq!(timed(wrong()).await, at_once, "a new window starts at zero");
}

#[test]
fn auth_failure_lines_name_the_request_but_not_the_credentials() {
    let request = |method: &str, uri: &str, host: &str| {
        let credentials = BASE64.encode("someone:hunter2-guess");
        HttpRequest::builder()
            .method(method)
            .uri(uri)
            .header(HOST, host)
            .header(AUTHORIZATION, format!("Basic {credentials}"))
            .body(AxumBody::empty())
            .unwrap()
    };
    let host = "203.0.113.7:8792";
    assert_eq!(
        refused(&request("POST", "/api/jobs?token=from-query", host)),
        r#"wrong credentials: POST "/api/jobs" host "203.0.113.7:8792""#
    );
    // hyper bounds these only by the size of the whole head, about 400KB.
    let long = "a".repeat(5000);
    for (method, uri, host) in [
        ("POST", &*format!("/{long}"), host),
        (&*long.to_uppercase(), "/", host),
        ("POST", "/", &*long),
    ] {
        let line = refused(&request(method, uri, host));
        assert!(line.len() < LOGGED_CHARS + 60, "{}", line.len());
    }
}

#[tokio::test]
async fn domains_and_collections_validate_names_and_refuse_deletes_in_use() {
    let app = app().await;
    for bad in ["-ml", "", ".ml", "a b", &"a".repeat(33)] {
        let (status, body) = app.post("/api/domains", json!({"name": bad})).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::BAD_REQUEST, "invalid_name"),
            "{bad:?}"
        );
    }
    let (status, body) = app
        .post("/api/domains", json!({"name": "ml", "extra": 1}))
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );
    let ml = app.domain("ml").await;
    let math = app.domain(&format!("0{}", "a".repeat(31))).await;
    let (status, body) = app.post("/api/domains", json!({"name": "ml"})).await;
    assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "conflict"));
    assert_eq!(body.get("job_id"), None);

    let papers = app.collection(ml, "papers").await;
    app.collection(math, "papers").await;
    let (status, body) = app
        .post(
            "/api/collections",
            json!({"domain_id": ml, "name": "papers"}),
        )
        .await;
    assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "conflict"));
    let (status, body) = app
        .post("/api/collections", json!({"domain_id": 999, "name": "x"}))
        .await;
    assert_eq!((status, code(&body)), (StatusCode::NOT_FOUND, "not_found"));
    let (status, body) = app
        .post("/api/collections", json!({"domain_id": ml, "name": "a/b"}))
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "invalid_name")
    );
    for reserved in ["unsorted", "Unsorted"] {
        let unsorted = json!({"domain_id": ml, "name": reserved});
        let (status, body) = app.post("/api/collections", unsorted).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::BAD_REQUEST, "invalid_name"),
            "reserved name {reserved}"
        );
    }
    let (_, list) = app.get("/api/collections").await;
    assert_eq!(list.as_array().unwrap().len(), 2);

    let (status, _) = app
        .call("DELETE", &format!("/api/domains/{ml}"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "domain with a collection");
    let job = json!({"url": "2401.12345", "domain_id": ml, "collection_id": papers});
    assert_eq!(app.post("/api/jobs", job).await.0, StatusCode::CREATED);
    let (status, body) = app
        .call("DELETE", &format!("/api/collections/{papers}"), None)
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "conflict"),
        "collection with a job"
    );
    let empty = app.collection(ml, "empty").await;
    let (status, _) = app
        .call("DELETE", &format!("/api/collections/{empty}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = app
        .call("DELETE", &format!("/api/collections/{empty}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = app.call("DELETE", "/api/domains/999", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A domain whose only dependant is a job without a collection.
    let solo = app.domain("unsorted").await;
    let job = json!({"url": "2401.12345", "domain_id": solo});
    assert_eq!(app.post("/api/jobs", job).await.0, StatusCode::CREATED);
    let (status, body) = app
        .call("DELETE", &format!("/api/domains/{solo}"), None)
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "conflict"),
        "domain with a job"
    );
    let lone = app.domain("lone").await;
    let (status, _) = app
        .call("DELETE", &format!("/api/domains/{lone}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, list) = app.get("/api/domains").await;
    let names: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [format!("0{}", "a".repeat(31)).as_str(), "ml", "unsorted"]
    );
}

#[tokio::test]
async fn prompts_are_overridden_and_restored() {
    let app = app().await;
    let (status, list) = app.get("/api/prompts").await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "video-transcribe",
            "note-video",
            "note-arxiv",
            "note-images",
            "translate",
        ]
    );
    let builtin = prompts::builtin(PromptName::Translate);
    assert_eq!(
        list[4],
        json!({"name": "translate", "label": "翻译", "default_text": builtin, "text": builtin,
               "customized": false})
    );
    assert_eq!(list[0]["label"], "视频转写");

    let put = |name: &str, text: Value| app.put_text(format!("/api/prompts/{name}"), text);
    let (status, body) = put(
        "translate",
        json!(" \r\n\t\r\n只译成中文。\r\n- 保留术语。 \n\n"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["text"], "只译成中文。\n- 保留术语。");
    assert_eq!(body["customized"], true);
    assert_eq!(body["default_text"], builtin);
    let (_, list) = app.get("/api/prompts").await;
    assert_eq!(list[4], body);
    assert_eq!(list[0]["customized"], false);
    let longest = "长".repeat(prompts::TEXT_CHARS);
    assert_eq!(put("note-video", json!(longest)).await.0, StatusCode::OK);

    // The built-in text again, however its line ends are spelled, is no override.
    let (status, body) = put("translate", json!(builtin.replace('\n', "\r\n") + "  ")).await;
    assert_eq!(
        (status, &body["customized"]),
        (StatusCode::OK, &json!(false))
    );
    assert_eq!(body["text"], builtin);
    let (status, _) = app.call("DELETE", "/api/prompts/note-video", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = app.call("DELETE", "/api/prompts/note-video", None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, list) = app.get("/api/prompts").await;
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .all(|p| p["customized"] == false)
    );

    for (name, text) in [
        ("note", json!("x")),
        ("NOTE-VIDEO", json!("x")),
        ("translate", json!("")),
        ("translate", json!(" \n\t")),
        ("translate", json!("长".repeat(prompts::TEXT_CHARS + 1))),
        ("translate", json!(null)),
    ] {
        let (status, body) = put(name, text.clone()).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::BAD_REQUEST, "invalid_request"),
            "{name} {text}"
        );
    }
    let (status, body) = app
        .call(
            "PUT",
            "/api/prompts/translate",
            Some(json!({"text": "x", "domain": 1})),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );
    let (status, body) = app.call("DELETE", "/api/prompts/notes", None).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );
    let (_, list) = app.get("/api/prompts").await;
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .all(|p| p["customized"] == false)
    );
}

#[tokio::test]
async fn domain_requirements_are_set_cleared_and_go_with_the_domain() {
    let app = app().await;
    let arch = app.domain("计算机系统结构").await;
    let ml = app.domain("ml").await;
    let put = |domain: i64, name: &str, text: Value| {
        app.put_text(format!("/api/domains/{domain}/prompts/{name}"), text)
    };
    let (status, list) = app.get(&format!("/api/domains/{arch}/prompts")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list.as_array().unwrap().len(), 5);
    let builtin = prompts::builtin(PromptName::NoteVideo);
    assert_eq!(
        list[1],
        json!({"name": "note-video", "label": "视频笔记", "text": "", "base": builtin})
    );

    let override_text = json!({"text": "改过的视频笔记提示词"});
    let (status, _) = app
        .call("PUT", "/api/prompts/note-video", Some(override_text))
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = put(arch, "note-video", json!("\n- 讲清流水线冒险。\r\n")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({"name": "note-video", "label": "视频笔记", "text": "- 讲清流水线冒险。",
               "base": "改过的视频笔记提示词"})
    );
    let longest = "长".repeat(prompts::DOMAIN_CHARS);
    assert_eq!(
        put(arch, "translate", json!(longest)).await.0,
        StatusCode::OK
    );
    assert_eq!(
        put(ml, "translate", json!("ml 的要求")).await.0,
        StatusCode::OK
    );
    let (_, list) = app.get(&format!("/api/domains/{arch}/prompts")).await;
    let texts: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["", "- 讲清流水线冒险。", "", "", longest.as_str()]);

    // Empty text removes the requirement.
    let (status, body) = put(arch, "note-video", json!(" \n ")).await;
    assert_eq!((status, &body["text"]), (StatusCode::OK, &json!("")));

    for (domain, name, text, want) in [
        (
            arch,
            "notes",
            json!("x"),
            (StatusCode::BAD_REQUEST, "invalid_request"),
        ),
        (
            arch,
            "translate",
            json!("长".repeat(prompts::DOMAIN_CHARS + 1)),
            (StatusCode::BAD_REQUEST, "invalid_request"),
        ),
        (
            999,
            "translate",
            json!("x"),
            (StatusCode::NOT_FOUND, "not_found"),
        ),
    ] {
        let (status, body) = put(domain, name, text).await;
        assert_eq!((status, code(&body)), want, "{domain} {name}");
    }
    for uri in ["/api/domains/999/prompts", "/api/domains/x/prompts"] {
        let (status, body) = app.get(uri).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::NOT_FOUND, "not_found"),
            "{uri}"
        );
    }
    let (status, body) = app
        .call(
            "PUT",
            "/api/domains/x/prompts/translate",
            Some(json!({"text": "x"})),
        )
        .await;
    assert_eq!((status, code(&body)), (StatusCode::NOT_FOUND, "not_found"));

    // Deleting the domain takes its requirements along and leaves the other domain's.
    let (status, _) = app
        .call("DELETE", &format!("/api/domains/{arch}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let rows: Vec<(Option<i64>, String)> =
        sqlx::query_as("SELECT domain_id, name FROM prompts ORDER BY domain_id")
            .fetch_all(&app.state.db)
            .await
            .unwrap();
    assert_eq!(
        rows,
        [
            (None, "note-video".to_owned()),
            (Some(ml), "translate".to_owned())
        ]
    );
}

#[tokio::test]
async fn names_may_be_chinese_but_nothing_that_breaks_a_folder_or_tag() {
    let app = app().await;
    let invalid = |name: &str, body: &Value, status| {
        assert_eq!(
            (status, code(body)),
            (StatusCode::BAD_REQUEST, "invalid_name"),
            "{name:?}"
        );
    };
    let mut bad: Vec<String> = "/\\:*?\"<>|#^[],;"
        .chars()
        .map(|c| format!("计算{c}机"))
        .collect();
    // Whitespace anywhere, the ideographic and no-break spaces included; nothing is trimmed.
    for space in [" ", "\t", "\n", "\u{3000}", "\u{a0}", "\u{2028}"] {
        bad.extend([
            format!("计算{space}机"),
            format!("{space}计算机"),
            format!("计算机{space}"),
        ]);
    }
    for control in ["\u{0}", "\u{7}", "\u{1b}", "\u{7f}", "\u{9f}"] {
        bad.push(format!("计算{control}机"));
    }
    // Invisible: the name would look like another one, and its tag would not be the one typed.
    for invisible in [
        "\u{ad}", "\u{61c}", "\u{180e}", "\u{200b}", "\u{200e}", "\u{200f}", "\u{202a}",
        "\u{202e}", "\u{2060}", "\u{2064}", "\u{2066}", "\u{2069}", "\u{206f}", "\u{feff}",
    ] {
        bad.extend([format!("计算{invisible}机"), format!("{invisible}计算机")]);
    }
    // Windows drops a trailing dot, so the folder would sync under another name.
    bad.extend([
        ".计算机".into(),
        "-计算机".into(),
        "计算机.".into(),
        "数".repeat(33),
    ]);
    for name in &bad {
        let (status, body) = app.post("/api/domains", json!({"name": name})).await;
        invalid(name, &body, status);
    }
    let (_, list) = app.get("/api/domains").await;
    assert_eq!(list, json!([]));

    let arch = app.domain("计算机系统结构").await;
    let long = app.domain(&"数".repeat(32)).await;
    for name in [
        "LLM-推理",
        "C++",
        "a.b",
        "x_y",
        "数学(基础)",
        "Ünïcode",
        "👩\u{200d}💻编程",
    ] {
        app.domain(name).await;
    }
    // Stored composed, so a decomposed spelling of the same name is the same name.
    let (status, body) = app
        .post("/api/domains", json!({"name": "Schro\u{308}dinger"}))
        .await;
    assert_eq!(
        (status, &body["name"]),
        (StatusCode::CREATED, &json!("Schrödinger"))
    );
    // Phone, macOS and Windows file systems ignore case: one folder, one name.
    for taken in ["Schrödinger", "SCHRÖDINGER", "llm-推理", "ünÏcode"] {
        let (status, body) = app.post("/api/domains", json!({"name": taken})).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::CONFLICT, "conflict"),
            "{taken}"
        );
    }

    let cache = app.collection(arch, "CPU缓存").await;
    app.collection(long, "CPU缓存").await;
    for (name, want) in [("cpu缓存", "conflict"), ("UNSORTED", "invalid_name")] {
        let body = json!({"domain_id": arch, "name": name});
        let (_, body) = app.post("/api/collections", body).await;
        assert_eq!(code(&body), want, "{name}");
    }
    for name in &bad {
        let body = json!({"domain_id": arch, "name": name});
        let (status, body) = app.post("/api/collections", body).await;
        invalid(name, &body, status);
    }

    // The names reach job.json as they are; the Obsidian link encodes them.
    let cfg = &app.state.config;
    let folder = "flori/计算机系统结构/CPU缓存/2026-11-08-yt-dQw4w9WgXcQ";
    let publish = json!({"title": null, "files": {}, "assets": [], "meta": {
        "vault_path": folder, "note_file": "缓存 & 一致性.md",
    }});
    fake(cfg, 1, "publish.json", &publish.to_string());
    let job =
        json!({"url": "https://youtu.be/dQw4w9WgXcQ", "domain_id": arch, "collection_id": cache});
    let (status, body) = app.post("/api/jobs", job).await;
    assert_eq!((status, &body["id"]), (StatusCode::CREATED, &json!(1)));
    let spec = read_job(&app.job_dir(1)).unwrap();
    assert_eq!(
        (spec.domain.as_str(), spec.collection.as_deref()),
        ("计算机系统结构", Some("CPU缓存"))
    );
    wait_status(&app.state.db, 1, JobStatus::Succeeded).await;
    let (_, detail) = app.get("/api/jobs/1").await;
    assert_eq!(detail["vault_path"], folder);
    assert_eq!(
        detail["obsidian_uri"],
        "obsidian://open?vault=flori&file=%E8%AE%A1%E7%AE%97%E6%9C%BA%E7%B3%BB%E7%BB%9F%E7%BB%93%E6%9E%84\
         %2FCPU%E7%BC%93%E5%AD%98%2F2026-11-08-yt-dQw4w9WgXcQ%2F%E7%BC%93%E5%AD%98%20%26%20%E4%B8%80%E8%87%B4%E6%80%A7.md"
    );
}

#[tokio::test]
async fn duplicate_submissions_conflict_with_the_existing_job() {
    let app = app().await;
    let ml = app.domain("ml").await;
    let (status, body) = app
        .post(
            "/api/jobs",
            json!({"url": "https://b23.tv/x", "domain_id": ml}),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "invalid_url")
    );
    let (status, body) = app
        .post("/api/jobs", json!({"url": "2401.12345", "domain_id": 999}))
        .await;
    assert_eq!((status, code(&body)), (StatusCode::NOT_FOUND, "not_found"));
    let (status, body) = app
        .post(
            "/api/jobs",
            json!({"url": "2401.12345", "domain_id": ml, "x": 1}),
        )
        .await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );

    let submit =
        json!({"url": "https://arxiv.org/abs/2401.12345v2", "domain_id": ml, "translate": "off"});
    let (status, job) = app.post("/api/jobs", submit).await;
    assert_eq!(status, StatusCode::CREATED, "{job}");
    assert_eq!(
        (
            &job["platform"],
            &job["source_id"],
            &job["url"],
            &job["translate"]
        ),
        (
            &json!("arxiv"),
            &json!("2401.12345"),
            &json!("https://arxiv.org/abs/2401.12345"),
            &json!("off")
        )
    );
    // The string id is what publish computes from job.json alone; list and detail agree.
    let id = job["id"].as_i64().unwrap();
    let spec = read_job(&app.job_dir(id)).unwrap();
    let key = crate::pipeline::job_key(spec.source.platform, &spec.source.id, &spec.created);
    assert!(key.starts_with("arxiv-2401.12345-") && key.len() == "arxiv-2401.12345-".len() + 6);
    assert_eq!(job["job_key"], json!(key));
    let (_, detail) = app.get(&format!("/api/jobs/{id}")).await;
    assert_eq!(detail["job"]["job_key"], json!(key));
    let (_, list) = app.get("/api/jobs").await;
    assert_eq!(list[0]["job_key"], json!(key));
    let (status, body) = app
        .post(
            "/api/jobs",
            json!({"url": "arXiv:2401.12345v1", "domain_id": ml}),
        )
        .await;
    assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "conflict"));
    assert_eq!(body["job_id"], job["id"]);

    let papers = app.collection(ml, "papers").await;
    let other = json!({"url": "2401.12345", "domain_id": ml, "collection_id": papers});
    assert_eq!(
        app.post("/api/jobs", other).await.0,
        StatusCode::CREATED,
        "another collection"
    );
    let ai = app.domain("ai").await;
    let wrong = json!({"url": "2401.99999", "domain_id": ai, "collection_id": papers});
    assert_eq!(
        app.post("/api/jobs", wrong).await.0,
        StatusCode::NOT_FOUND,
        "collection of another domain"
    );
    let (_, list) = app.get("/api/jobs?limit=1").await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["collection_id"], papers, "newest first");
}

#[tokio::test]
async fn files_stay_inside_the_job_and_support_range() {
    let app = app().await;
    let ml = app.domain("ml").await;
    let (_, job) = app
        .post("/api/jobs", json!({"url": "2401.12345", "domain_id": ml}))
        .await;
    let id = job["id"].as_i64().unwrap();
    let dir = app.job_dir(id);
    let video: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
    fs::create_dir_all(dir.join("media")).unwrap();
    fs::write(dir.join("media/video.mp4"), &video).unwrap();
    fs::write(
        dir.join("media/page.html"),
        "<script>fetch('/api/jobs')</script>",
    )
    .unwrap();
    fs::write(app.dir.path().join("secret.txt"), "secret").unwrap();
    std::os::unix::fs::symlink(app.dir.path().join("secret.txt"), dir.join("link.txt")).unwrap();

    let get = |uri: String, range: Option<&str>| {
        let mut req = HttpRequest::builder()
            .uri(uri)
            .header(AUTHORIZATION, auth());
        if let Some(range) = range {
            req = req.header(header::RANGE, range);
        }
        req.body(AxumBody::empty()).unwrap()
    };
    let (status, headers, body) = app
        .send(get(format!("/api/jobs/{id}/files/media/video.mp4"), None))
        .await;
    assert_eq!((status, body.len()), (StatusCode::OK, 1000));
    assert_eq!(headers[header::CONTENT_TYPE], "video/mp4");
    let range = Some("bytes=100-199");
    let (status, headers, body) = app
        .send(get(format!("/api/jobs/{id}/files/media/video.mp4"), range))
        .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers[header::CONTENT_RANGE], "bytes 100-199/1000");
    assert_eq!(body, video[100..200]);
    // One policy value: a second CSP header would be enforced as well, not merged.
    let sandboxed = |headers: &axum::http::HeaderMap| {
        let policies: Vec<_> = headers
            .get_all(header::CONTENT_SECURITY_POLICY)
            .iter()
            .collect();
        policies == ["sandbox allow-same-origin; frame-ancestors 'none'"]
            && headers[header::X_CONTENT_TYPE_OPTIONS] == "nosniff"
            && headers[header::CACHE_CONTROL] == "no-store"
            && headers[header::REFERRER_POLICY] == "no-referrer"
    };
    assert!(sandboxed(&headers), "range response");
    let (status, headers, _) = app
        .send(get(format!("/api/jobs/{id}/files/media/page.html"), None))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    assert!(sandboxed(&headers), "html response");
    let (_, headers, _) = app
        .send(get(format!("/api/jobs/{id}/files/missing"), None))
        .await;
    assert!(sandboxed(&headers), "404 response");

    for path in [
        "../../../secret.txt",
        "..%2F..%2F..%2Fsecret.txt",
        "link.txt",
        "%2Fetc%2Fpasswd",
        "media",
        "missing.txt",
    ] {
        let (status, _, body) = app
            .send(get(format!("/api/jobs/{id}/files/{path}"), None))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(code(&serde_json::from_slice(&body).unwrap()), "not_found");
    }
    let (status, _, _) = app
        .send(get("/api/jobs/999/files/job.json".into(), None))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn job_text_is_served_as_utf8_and_binary_types_stay() {
    let app = app().await;
    let ml = app.domain("ml").await;
    let (_, job) = app
        .post("/api/jobs", json!({"url": "2401.12345", "domain_id": ml}))
        .await;
    let id = job["id"].as_i64().unwrap();
    let dir = app.job_dir(id).join("steps/05-translate");
    fs::create_dir_all(&dir).unwrap();
    let chinese = "## 00:00\n\n这是转写稿。\n";
    let text = [
        ("transcript.md", "text/markdown; charset=utf-8"),
        ("subtitle.srt", "text/plain; charset=utf-8"),
        ("subtitle.vtt", "text/vtt; charset=utf-8"),
        ("ffmpeg.log", "text/plain; charset=utf-8"),
        ("notes.txt", "text/plain; charset=utf-8"),
        ("manifest.json", "application/json; charset=utf-8"),
        ("page.html", "text/html; charset=utf-8"),
    ];
    for (name, _) in text {
        fs::write(dir.join(name), chinese).unwrap();
    }
    let binary = [
        ("video.mp4", "video/mp4"),
        ("frame-0.jpg", "image/jpeg"),
        ("figure.svg", "image/svg+xml"),
        ("blob", "application/octet-stream"),
    ];
    for (name, _) in binary {
        fs::write(dir.join(name), [0xe8, 0xbf, 0x99, 0]).unwrap();
    }
    let get = |name: &str, range: Option<&str>| {
        let mut req = HttpRequest::builder()
            .uri(format!("/api/jobs/{id}/files/steps/05-translate/{name}"))
            .header(AUTHORIZATION, auth());
        if let Some(range) = range {
            req = req.header(header::RANGE, range);
        }
        req.body(AxumBody::empty()).unwrap()
    };
    for (name, want) in text.into_iter().chain(binary) {
        let (status, headers, _) = app.send(get(name, None)).await;
        assert_eq!(status, StatusCode::OK, "{name}");
        let types: Vec<_> = headers.get_all(header::CONTENT_TYPE).iter().collect();
        assert_eq!(types, [want], "{name}");
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff", "{name}");
    }
    let (status, headers, body) = app.send(get("transcript.md", None)).await;
    assert_eq!(
        (status, body.as_slice()),
        (StatusCode::OK, chinese.as_bytes())
    );
    assert_eq!(headers[header::CONTENT_LENGTH], chinese.len().to_string());
    // A range of a text file keeps the charset and its bytes.
    let (status, headers, body) = app.send(get("transcript.md", Some("bytes=10-"))).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "text/markdown; charset=utf-8"
    );
    assert_eq!(body, chinese.as_bytes()[10..]);
}

#[tokio::test]
async fn logs_return_whole_lines_from_an_offset() {
    let app = app().await;
    let ml = app.domain("ml").await;
    let (id, log) = hold_log(&app, ml).await;
    let header = fs::read_to_string(&log).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(&log)
        .and_then(|mut f| std::io::Write::write_all(&mut f, "第一行\npartial".as_bytes()))
        .unwrap();

    let (status, chunk) = app.get(&format!("/api/jobs/{id}/logs")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(chunk["text"], format!("{header}第一行\n"));
    let next = chunk["next_offset"].as_u64().unwrap();
    assert_eq!(next as usize, header.len() + "第一行\n".len());
    let (_, chunk) = app.get(&format!("/api/jobs/{id}/logs?offset={next}")).await;
    assert_eq!(
        (chunk["text"].as_str(), chunk["next_offset"].as_u64()),
        (Some(""), Some(next))
    );
    let (status, _) = app.get("/api/jobs/999/logs").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let past = fs::metadata(&log).unwrap().len() + 1;
    for offset in [
        "-1".to_owned(),
        past.to_string(),
        "9223372036854775808".into(),
        u64::MAX.to_string(),
    ] {
        let (status, body) = app
            .get(&format!("/api/jobs/{id}/logs?offset={offset}"))
            .await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::BAD_REQUEST, "invalid_request"),
            "{offset}"
        );
    }
    app.post(&format!("/api/jobs/{id}/cancel"), json!(null))
        .await;
}

/// A job whose second step hangs, so the test can append to job.log undisturbed.
async fn hold_log(app: &App, domain_id: i64) -> (i64, PathBuf) {
    let id = 1;
    fake(&app.state.config, id, "video-transcribe", "hang");
    let job = json!({"url": "https://youtu.be/dQw4w9WgXcQ", "domain_id": domain_id});
    let (_, job) = app.post("/api/jobs", job).await;
    assert_eq!(job["id"], id);
    let log = app.job_dir(id).join("job.log");
    let hanging = || {
        fs::read_to_string(&log).is_ok_and(|t| t.contains("video-transcribe attempt 1 token hang"))
    };
    wait_for("hanging step", hanging).await;
    (id, log)
}

#[tokio::test]
async fn log_lines_longer_than_a_chunk_split_between_characters() {
    let app = app().await;
    let ml = app.domain("ml").await;
    let (id, log) = hold_log(&app, ml).await;
    // 256KiB from the start of this line ends inside the first 数.
    let line = format!("{}数数数\n", "a".repeat(256 * 1024 - 1));
    fs::OpenOptions::new()
        .append(true)
        .open(&log)
        .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()))
        .unwrap();
    let whole = fs::read_to_string(&log).unwrap();
    let (mut text, mut offset) = (String::new(), 0);
    while offset < whole.len() as u64 {
        let (status, chunk) = app
            .get(&format!("/api/jobs/{id}/logs?offset={offset}"))
            .await;
        assert_eq!(status, StatusCode::OK);
        let piece = chunk["text"].as_str().unwrap();
        assert!(!piece.is_empty() && !piece.contains('\u{FFFD}'));
        text.push_str(piece);
        offset = chunk["next_offset"].as_u64().unwrap();
    }
    assert_eq!(text, whole);
    app.post(&format!("/api/jobs/{id}/cancel"), json!(null))
        .await;
}

#[tokio::test]
async fn detail_merges_manifests_and_builds_the_obsidian_link() {
    let app = app().await;
    let ml = app.domain("ml").await;
    let cfg = &app.state.config;
    let manifest = |title: &str, files: Value, assets: Value, meta: Value| {
        json!({"title": title, "files": files, "assets": assets, "meta": meta}).to_string()
    };
    fake(
        cfg,
        1,
        "video-fetch.json",
        &manifest("Talk", json!({"video": "video.mp4"}), json!([]), json!({})),
    );
    let frames = manifest(
        "x",
        json!({"transcript": "transcript.md", "sections": "s.json"}),
        json!(["frame-0.jpg"]),
        json!({}),
    );
    fake(cfg, 1, "video-frames.json", &frames);
    let translate = manifest(
        "y",
        json!({"transcript": "transcript.md"}),
        json!([]),
        json!({"skipped_reason": "chinese"}),
    );
    fake(cfg, 1, "translate.json", &translate);
    let meta = json!({"vault_path": "flori/ml/unsorted/2026-11-08-yt-dQw4w9WgXcQ/", "note_file": "数学 & AI.md"});
    fake(
        cfg,
        1,
        "publish.json",
        &manifest("z", json!({}), json!([]), meta.clone()),
    );
    let (_, job) = app
        .post(
            "/api/jobs",
            json!({"url": "https://youtu.be/dQw4w9WgXcQ", "domain_id": ml}),
        )
        .await;
    assert_eq!(job["id"], 1);
    wait_status(&app.state.db, 1, JobStatus::Succeeded).await;

    // Call records as note and translate leave them, plus names that are no record.
    let ai = app.job_dir(1).join("ai");
    for name in [
        "note-a1-1.err.txt",
        "note-a1-1.out.json",
        "note-a1-1.prompt.md",
        "note-a1-1.call.json",
        "note-a1-2.prompt.md",
        "note-a2-10.call.json",
        "note-a2-9.call.json",
        "note-a2-9.out.txt.tmp",
        "translate-a1-1.out.txt",
        "note-ax-1.call.json",
        "readme.txt",
    ] {
        fs::write(ai.join(name), "x").unwrap();
    }

    let (status, detail) = app.get("/api/jobs/1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["job"]["title"], "Talk");
    let call = |name: &str, attempt: u32, index: u32, kinds: &[&str]| {
        let files: Vec<String> = kinds.iter().map(|k| format!("ai/{name}.{k}")).collect();
        json!({"name": name, "attempt": attempt, "index": index, "files": files})
    };
    assert_eq!(
        detail["steps"][3]["ai_calls"],
        json!([
            call(
                "note-a1-1",
                1,
                1,
                &["prompt.md", "call.json", "out.json", "err.txt"]
            ),
            call("note-a1-2", 1, 2, &["prompt.md"]),
            call("note-a2-9", 2, 9, &["call.json"]),
            call("note-a2-10", 2, 10, &["call.json"]),
        ])
    );
    assert_eq!(
        detail["steps"][4]["ai_calls"],
        json!([call("translate-a1-1", 1, 1, &["out.txt"])])
    );
    assert_eq!(detail["steps"][0]["ai_calls"], json!([]));
    assert_eq!(
        detail["files"],
        json!([
            {"name": "sections", "path": "steps/03-video-frames/s.json"},
            {"name": "transcript", "path": "steps/05-translate/transcript.md"},
            {"name": "video", "path": "steps/01-video-fetch/video.mp4"},
        ])
    );
    assert_eq!(
        detail["assets"],
        json!({"frame-0.jpg": "steps/03-video-frames/assets/frame-0.jpg"})
    );
    assert_eq!(detail["steps"][4]["skipped_reason"], "chinese");
    assert_eq!(detail["steps"][0]["skipped_reason"], Value::Null);
    // Each step keeps its own files, so both transcripts stay reachable, and its meta as written.
    assert_eq!(
        detail["steps"][2]["files"],
        json!([
            {"name": "sections", "path": "steps/03-video-frames/s.json"},
            {"name": "transcript", "path": "steps/03-video-frames/transcript.md"},
        ])
    );
    assert_eq!(
        detail["steps"][4]["files"],
        json!([{"name": "transcript", "path": "steps/05-translate/transcript.md"}])
    );
    assert_eq!(
        detail["steps"][4]["meta"],
        json!({"skipped_reason": "chinese"})
    );
    assert_eq!(detail["steps"][5]["meta"], meta);
    assert_eq!(detail["steps"][0]["meta"], json!({}));
    assert_eq!(detail["steps"][3]["files"], json!([]));
    assert_eq!(detail["preview_base"], "/api/jobs/1/files/");
    assert_eq!(detail["job_url"], "http://nas.lan:8780/jobs/1");
    assert_eq!(detail["ai"]["tool"], "claude");
    assert_eq!(
        detail["ai"]["model_note"],
        app.state
            .config
            .models(crate::pipeline::AiTool::Claude)
            .note
    );
    assert_eq!(
        detail["vault_path"],
        "flori/ml/unsorted/2026-11-08-yt-dQw4w9WgXcQ/"
    );
    assert_eq!(
        detail["obsidian_uri"],
        "obsidian://open?vault=flori&file=ml%2Funsorted%2F2026-11-08-yt-dQw4w9WgXcQ%2F%E6%95%B0%E5%AD%A6%20%26%20AI.md"
    );
    let (status, _) = app.get("/api/jobs/2").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_list_carries_what_the_note_list_shows_once_published() {
    let app = app().await;
    let ml = app.domain("ml").await;
    let cfg = &app.state.config;
    let fetched = json!({"title": "Talk", "files": {}, "assets": [], "meta": {
        "uploader": " 3Blue1Brown ", "published": "2024-04-01", "duration_ms": 1_612_000,
        "tags": ["math"],
    }});
    let published = json!({"title": null, "files": {}, "assets": [], "meta": {
        "vault_path": "flori/ml/unsorted/2026-11-08-yt-dQw4w9WgXcQ", "note_file": "Talk.md",
        "description": "注意力如何工作。",
    }});
    fake(cfg, 1, "video-fetch.json", &fetched.to_string());
    fake(cfg, 1, "publish.json", &published.to_string());
    fake(cfg, 1, "publish", "hang");
    let submit = json!({"url": "https://youtu.be/dQw4w9WgXcQ", "domain_id": ml});
    let (_, job) = app.post("/api/jobs", submit).await;
    assert_eq!(job["author"], Value::Null);
    let hanging = || app.job_dir(1).join("fake/publish.pid").exists();
    wait_for("publish to start", hanging).await;
    // Fetch is done, but the row only learns about the note when publish succeeds.
    let (_, list) = app.get("/api/jobs").await;
    assert_eq!(
        (&list[0]["author"], &list[0]["published"]),
        (&Value::Null, &Value::Null)
    );
    app.post("/api/jobs/1/cancel", json!(null)).await;
    fake(cfg, 1, "publish", "0");
    app.post("/api/jobs/1/retry", json!(null)).await;
    wait_status(&app.state.db, 1, JobStatus::Succeeded).await;
    let (_, list) = app.get("/api/jobs").await;
    let want = json!({
        "author": "3Blue1Brown", "published": "2024-04-01", "duration_ms": 1_612_000,
        "description": "注意力如何工作。",
    });
    for (key, value) in want.as_object().unwrap() {
        assert_eq!(&list[0][key], value, "{key}");
    }
    let (_, detail) = app.get("/api/jobs/1").await;
    assert_eq!(detail["job"]["description"], "注意力如何工作。");
}

#[tokio::test]
async fn system_reports_the_instance_without_its_secrets() {
    let app = app().await;
    let ml = app.domain("ml").await;
    let talks = json!({"domain_id": ml, "name": "talks"});
    app.post("/api/collections", talks).await;
    fake(&app.state.config, 1, "video-fetch", "20");
    for url in ["https://youtu.be/dQw4w9WgXcQ", "2401.12345", "2401.12346"] {
        let submit = json!({"url": url, "domain_id": ml, "translate": "off"});
        assert_eq!(app.post("/api/jobs", submit).await.0, StatusCode::CREATED);
    }
    wait_status(&app.state.db, 1, JobStatus::Failed).await;
    for id in [2, 3] {
        wait_status(&app.state.db, id, JobStatus::Succeeded).await;
    }
    // One of the three was submitted five weeks ago: outside the window.
    sqlx::query("UPDATE jobs SET created = '2020-01-01T10:00:00+08:00' WHERE id = 2")
        .execute(&app.state.db)
        .await
        .unwrap();

    let (status, system) = app.get("/api/system").await;
    assert_eq!(status, StatusCode::OK);
    let cfg = &app.state.config;
    let want = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "ai": {
            "tool": "claude", "model_note": "model-note", "model_translate": "model-translate",
            "model_transcribe": "claude-video", "cli_version": "1.0",
        },
        "translate_tool": "claude",
        "translate_model": "model-translate",
        "transcribe_tool": "agy",
        "video_model": "agy-video",
        "bili_login": false,
        "proxy": true,
        "ytdlp_version": "2026.10.21",
        "data_dir": cfg.data_dir.display().to_string(),
        "vault_name": "flori",
        "domains": 1,
        "collections": 1,
        "notes": 2,
        "weekly_goal": 3,
    });
    for (key, value) in want.as_object().unwrap() {
        assert_eq!(&system[key], value, "{key}");
    }
    assert_eq!(system["ai_tools"].as_array().unwrap().len(), 3);
    assert!(!system["commit"].as_str().unwrap().is_empty());
    let (free, total) = (&system["disk_free_bytes"], &system["disk_total_bytes"]);
    assert!(free.as_u64().unwrap() <= total.as_u64().unwrap() && total.as_u64().unwrap() > 0);
    let weeks = system["weeks"].as_array().unwrap();
    let used: Vec<(u64, bool)> = weeks
        .iter()
        .map(|w| (w["submitted"].as_u64().unwrap(), w["met"] == true))
        .collect();
    assert_eq!(used, [(2, false), (0, false), (0, false), (0, false)]);
    assert!(weeks[0]["start"].as_str().unwrap() > weeks[3]["start"].as_str().unwrap());

    // A whitelist: these exact keys, and no configured value that is a secret or holds one.
    let keys: Vec<&str> = system
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "ai",
            "ai_tools",
            "ai_usage",
            "bili_login",
            "collections",
            "commit",
            "data_dir",
            "disk_free_bytes",
            "disk_total_bytes",
            "domains",
            "notes",
            "proxy",
            "transcribe_tool",
            "translate_model",
            "translate_tool",
            "vault_name",
            "version",
            "video_model",
            "weekly_goal",
            "weeks",
            "ytdlp_version",
        ]
    );
    let text = system.to_string();
    for secret in [cfg.web_password.as_str(), "proxy.invalid"] {
        assert!(!text.contains(secret), "{secret}");
    }
    // With the login state and the token set, the answer says so and still holds neither.
    let mut with_secrets = (**cfg).clone();
    with_secrets.bili_sessdata = Some("sessdata-sentinel".into());
    with_secrets.claude_oauth_token = Some("oauth-sentinel".into());
    let state = AppState {
        config: Arc::new(with_secrets),
        ..app.state.clone()
    };
    let request = HttpRequest::get("/api/system")
        .header(AUTHORIZATION, auth())
        .body(AxumBody::empty())
        .unwrap();
    let response = router(state).oneshot(request).await.unwrap();
    let text = String::from_utf8(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(text.contains(r#""bili_login":true"#), "{text}");
    for secret in [
        "sessdata-sentinel",
        "oauth-sentinel",
        "test-only",
        "proxy.invalid",
    ] {
        assert!(!text.contains(secret), "{secret}");
    }
    // Like the rest of /api, not for anonymous readers.
    let anonymous = HttpRequest::get("/api/system")
        .body(AxumBody::empty())
        .unwrap();
    let response = app.router.clone().oneshot(anonymous).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn submit_job_accepts_per_job_ai_tool() {
    let app = app().await;
    let ml = app.domain("ml").await;
    let (status, body) = app
        .post(
            "/api/jobs",
            json!({"url": "2401.12345", "domain_id": ml, "ai_tool": "agy", "translate_tool": "codex"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_i64().unwrap();
    let (_, detail) = app.get(&format!("/api/jobs/{id}")).await;
    assert_eq!(detail["ai"]["tool"], "agy");
    assert_eq!(detail["ai"]["model_note"], "agy-note");
    assert_eq!(detail["ai"]["cli_version"], "1.6.6");
    assert_eq!(detail["ai"]["translate_tool"], "codex");
    assert_eq!(detail["ai"]["model_translate"], "codex-translate");
    assert_eq!(detail["ai"]["translate_cli_version"], "0.177.4");
    assert!(detail["ai"].get("transcribe_tool").is_none());

    let (status, vbody) = app
        .post(
            "/api/jobs",
            json!({
                "url": "https://youtu.be/dQw4w9WgXcQ",
                "domain_id": ml,
                "ai_tool": "codex",
                "translate_tool": "agy",
                "transcribe_tool": "agy",
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{vbody}");
    let vid = vbody["id"].as_i64().unwrap();
    let (_, vdetail) = app.get(&format!("/api/jobs/{vid}")).await;
    assert_eq!(vdetail["ai"]["tool"], "codex");
    assert_eq!(vdetail["ai"]["model_note"], "codex-note");
    assert_eq!(vdetail["ai"]["cli_version"], "0.177.4");
    assert_eq!(vdetail["ai"]["translate_tool"], "agy");
    assert_eq!(vdetail["ai"]["model_translate"], "agy-translate");
    assert_eq!(vdetail["ai"]["translate_cli_version"], "1.6.6");
    assert_eq!(vdetail["ai"]["transcribe_tool"], "agy");
    assert_eq!(vdetail["ai"]["model_transcribe"], "agy-video");
    assert_eq!(vdetail["ai"]["transcribe_cli_version"], "1.6.6");
}

#[tokio::test]
async fn a_failed_step_still_lists_its_ai_calls() {
    let app = app().await;
    let ml = app.domain("ml").await;
    fake(&app.state.config, 1, "note", "20");
    app.post(
        "/api/jobs",
        json!({"url": "https://youtu.be/dQw4w9WgXcQ", "domain_id": ml}),
    )
    .await;
    wait_status(&app.state.db, 1, JobStatus::Failed).await;
    fs::write(app.job_dir(1).join("ai/note-a1-1.call.json"), "{}").unwrap();
    let (_, detail) = app.get("/api/jobs/1").await;
    assert_eq!(detail["steps"][3]["status"], "failed");
    assert_eq!(
        detail["steps"][3]["ai_calls"][0]["files"],
        json!(["ai/note-a1-1.call.json"])
    );
}

#[tokio::test]
async fn retry_resumes_at_the_failed_step() {
    let app = app().await;
    let ml = app.domain("ml").await;
    fake(&app.state.config, 1, "note", "20 0");
    let (_, job) = app
        .post(
            "/api/jobs",
            json!({"url": "https://youtu.be/dQw4w9WgXcQ", "domain_id": ml}),
        )
        .await;
    let id = job["id"].as_i64().unwrap();
    let failed = wait_status(&app.state.db, id, JobStatus::Failed).await;
    assert_eq!(failed.current_step, Some(StepName::Note));
    let (status, body) = app
        .post(&format!("/api/jobs/{id}/cancel"), json!(null))
        .await;
    assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "conflict"));

    let (status, body) = app
        .post(&format!("/api/jobs/{id}/retry"), json!(null))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    wait_status(&app.state.db, id, JobStatus::Succeeded).await;
    let (_, detail) = app.get(&format!("/api/jobs/{id}")).await;
    let attempts: Vec<u64> = detail["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["attempts"].as_u64().unwrap())
        .collect();
    assert_eq!(attempts, [1, 1, 1, 2, 1, 1]);
    assert_eq!(detail["steps"][3]["error"], Value::Null);
    let log = fs::read_to_string(app.job_dir(id).join("job.log")).unwrap();
    assert!(log.contains("== 04-note attempt 1 ==") && log.contains("== 04-note attempt 2 =="));
    assert_eq!(log.matches("== 01-video-fetch attempt").count(), 1, "{log}");
    let (status, _) = app
        .post(&format!("/api/jobs/{id}/retry"), json!(null))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = app.post("/api/jobs/999/retry", json!(null)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn cancel_kills_the_whole_process_group_and_retry_continues() {
    let app = app().await;
    let ml = app.domain("ml").await;
    let cfg = &app.state.config;
    fake(cfg, 1, "video-transcribe", "hang 0");
    let (_, job) = app
        .post(
            "/api/jobs",
            json!({"url": "https://youtu.be/dQw4w9WgXcQ", "domain_id": ml}),
        )
        .await;
    let id = job["id"].as_i64().unwrap();
    let pid_file = app.job_dir(id).join("fake/video-transcribe.pid");
    wait_for("hanging step", || pid_file.exists()).await;
    let pid: i32 = fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(!gone(pid));

    let (status, body) = app
        .post(&format!("/api/jobs/{id}/cancel"), json!(null))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        (&body["status"], &body["current_step"]),
        (&json!("canceled"), &json!("video-transcribe"))
    );
    wait_for("grandchild exit", || gone(pid)).await;
    let tmp = app.job_dir(id).join("steps/02-video-transcribe.tmp");
    wait_for("tmp removal", || !tmp.exists()).await;
    let steps = db::steps(&app.state.db, id).await.unwrap();
    assert_eq!(steps[1].status, StepStatus::Canceled);
    assert_eq!(
        db::get_job(&app.state.db, id)
            .await
            .unwrap()
            .unwrap()
            .0
            .status,
        JobStatus::Canceled
    );

    let (status, _) = app
        .post(&format!("/api/jobs/{id}/retry"), json!(null))
        .await;
    assert_eq!(status, StatusCode::OK);
    wait_status(&app.state.db, id, JobStatus::Succeeded).await;
    let log = fs::read_to_string(app.job_dir(id).join("job.log")).unwrap();
    let first = log.find("== 02-video-transcribe attempt 1 ==").unwrap();
    assert!(
        log[first..].contains("== 02-video-transcribe attempt 2 =="),
        "{log}"
    );
}

#[tokio::test]
async fn feeds_bind_list_and_submit_in_batches() {
    let app = app().await;
    let ml = app.domain("ml").await;
    let coll = app.collection(ml, "channel").await;
    let feed = format!("/api/collections/{coll}/feed");
    let put = |url: Value| app.call("PUT", &feed, Some(json!({"url": url})));

    let (status, body) = app.get(&feed).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "invalid_request"),
        "no feed bound"
    );
    let (status, body) = put(json!("https://www.youtube.com/watch?v=dQw4w9WgXcQ")).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::BAD_REQUEST, "invalid_url")
    );
    let (status, body) = put(json!("https://m.youtube.com/@demo/featured")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["feed"],
        json!({
            "kind": "yt_channel",
            "url": "https://www.youtube.com/@demo/videos",
            "auto": false,
            "translate": "auto",
            "last_checked": null,
            "last_error": null
        })
    );
    let (status, _) = app
        .call(
            "PUT",
            "/api/collections/999/feed",
            Some(json!({"url": null})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    for limit in [0, 101] {
        let (status, body) = app.get(&format!("{feed}?limit={limit}")).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::BAD_REQUEST, "invalid_request"),
            "{limit}"
        );
    }
    let (status, list) = app.get(&format!("{feed}?limit=3")).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["items"].as_array().unwrap().len(), 3);
    assert_eq!(list["items"][0]["job"], Value::Null);
    // feed.py starts from a cleared environment plus the YouTube proxy.
    assert_eq!(
        list["title"],
        "fake yt_channel env=FLORI_VIDEO_PROXY,HOME,LANG,PATH proxy=http://video-proxy.invalid:7897"
    );

    let jobs = format!("{feed}/jobs");
    let picks = |n: usize| -> Vec<Value> {
        (0..n)
            .map(|i| json!({"platform": "youtube", "source_id": format!("fakevideo{i:02}")}))
            .collect()
    };
    for items in [picks(21), picks(0)] {
        let (status, body) = app.post(&jobs, json!({"items": items})).await;
        assert_eq!(
            (status, code(&body)),
            (StatusCode::BAD_REQUEST, "invalid_request")
        );
    }
    let bad = json!({"items": [{"platform": "youtube", "source_id": "../../x"}]});
    assert_eq!(app.post(&jobs, bad).await.0, StatusCode::BAD_REQUEST);
    let arxiv = json!({"items": [{"platform": "arxiv", "source_id": "2401.12345"}]});
    assert_eq!(app.post(&jobs, arxiv).await.0, StatusCode::BAD_REQUEST);

    let batch = json!({"items": picks(2), "translate": "off"});
    let (status, first) = app.post(&jobs, batch.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(
        (
            first["created"].as_array().unwrap().len(),
            first["skipped"].as_array().unwrap().len()
        ),
        (2, 0)
    );
    let (status, again) = app.post(&jobs, batch).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again["created"], json!([]));
    let skipped: Vec<&Value> = again["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| &s["job"]["id"])
        .collect();
    let created: Vec<&Value> = first["created"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| &s["job"]["id"])
        .collect();
    assert_eq!(skipped, created);
    let (_, job) = app.get(&format!("/api/jobs/{}", created[0])).await;
    assert_eq!(
        job["job"]["url"],
        "https://www.youtube.com/watch?v=fakevideo00"
    );
    assert_eq!(job["job"]["translate"], "off");

    after_interval().await;
    let (_, list) = app.get(&format!("{feed}?limit=3")).await;
    assert_eq!(list["items"][0]["job"]["id"], *created[0]);
    assert_eq!(list["items"][2]["job"], Value::Null);

    let (status, body) = put(json!("https://www.youtube.com/@failing")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    after_interval().await;
    let (status, body) = app.get(&feed).await;
    assert_eq!((status, code(&body)), (StatusCode::BAD_GATEWAY, "upstream"));
    assert_eq!(body["message"], "upstream refused the request");
    let (status, body) = put(Value::Null).await;
    assert_eq!((status, &body["feed"]), (StatusCode::OK, &Value::Null));
}

#[tokio::test]
async fn feed_py_falls_back_to_flori_proxy() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path());
    let url = "https://www.youtube.com/@3blue1brown/videos";
    let title = async |cfg: &Config| {
        run_feed(cfg, FeedKind::YtChannel, url, 1)
            .await
            .unwrap()
            .title
    };
    cfg.video_proxy = None;
    assert_eq!(
        title(&cfg).await,
        "fake yt_channel env=FLORI_VIDEO_PROXY,HOME,LANG,PATH proxy=http://proxy.invalid:3128"
    );
    cfg.proxy = None;
    assert_eq!(
        title(&cfg).await,
        "fake yt_channel env=HOME,LANG,PATH proxy=None"
    );
}

#[tokio::test]
async fn only_one_feed_refresh_runs_at_a_time() {
    let app = app().await;
    let ml = app.domain("ml").await;
    let coll = app.collection(ml, "slow").await;
    let feed = format!("/api/collections/{coll}/feed");
    let body = json!({"url": "https://www.youtube.com/@slowchannel"});
    assert_eq!(app.call("PUT", &feed, Some(body)).await.0, StatusCode::OK);

    let first = tokio::spawn({
        let router = app.router.clone();
        let req = HttpRequest::builder()
            .uri(&feed)
            .header(AUTHORIZATION, auth())
            .body(AxumBody::empty())
            .unwrap();
        async move { router.oneshot(req).await.unwrap().status() }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (status, body) = app.get(&feed).await;
    assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "conflict"));
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("already running")
    );
    assert_eq!(first.await.unwrap(), StatusCode::OK);
    after_interval().await;
    assert_eq!(app.get(&format!("{feed}?limit=1")).await.0, StatusCode::OK);
}

async fn after_interval() {
    tokio::time::sleep(FEED_INTERVAL + Duration::from_millis(50)).await;
}

#[tokio::test]
async fn feed_refreshes_wait_out_the_interval() {
    let app = app().await;
    let ml = app.domain("ml").await;
    let coll = app.collection(ml, "feed").await;
    let feed = format!("/api/collections/{coll}/feed");
    let put = |url: &str| app.call("PUT", &feed, Some(json!({"url": url})));
    assert_eq!(put("https://www.youtube.com/@demo").await.0, StatusCode::OK);
    assert_eq!(app.get(&feed).await.0, StatusCode::OK);
    let (status, body) = app.get(&feed).await;
    assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "conflict"));
    assert!(
        body["message"].as_str().unwrap().contains("try again"),
        "{body}"
    );
    after_interval().await;
    // A failed refresh starts the interval as well.
    assert_eq!(
        put("https://www.youtube.com/@failing").await.0,
        StatusCode::OK
    );
    assert_eq!(app.get(&feed).await.0, StatusCode::BAD_GATEWAY);
    assert_eq!(app.get(&feed).await.0, StatusCode::CONFLICT);
    after_interval().await;
    assert_eq!(app.get(&feed).await.0, StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn feed_auto_sync_seeds_enqueues_records_errors_and_resets() {
    let dir = tempfile::tempdir().unwrap();
    let steps_dir = dir.path().join("steps");
    let state_file = dir.path().join("feed_state.txt");
    fs::create_dir_all(&steps_dir).unwrap();
    fs::write(&state_file, "initial").unwrap();
    let script = format!(
        r#"import json, pathlib, sys
url = sys.argv[3]
if "fail" in url:
    print("sync upstream error", file=sys.stderr)
    sys.exit(20)
mode = pathlib.Path({:?}).read_text().strip()
if mode == "initial":
    ids = ["oldvideo001", "oldvideo002"]
elif mode == "seven_new":
    ids = ["newvideo001", "newvideo002", "newvideo003", "newvideo004", "newvideo005", "newvideo006", "newvideo007", "oldvideo001", "oldvideo002"]
else:
    ids = ["oldvideo001", "oldvideo002"]
items = [{{"platform": "youtube", "source_id": i, "title": i, "published": "2026-11-01", "duration_s": 60}} for i in ids]
print(json.dumps({{"title": "auto test", "items": items}}))
"#,
        state_file.display().to_string()
    );
    fs::write(steps_dir.join("feed.py"), script).unwrap();

    let mut cfg = config(dir.path());
    cfg.steps_dir = steps_dir;
    fs::create_dir_all(&cfg.static_dir).unwrap();
    fs::write(cfg.static_dir.join("index.html"), "<!doctype html>index").unwrap();
    let cfg = Arc::new(cfg);
    let db = db::open(&dir.path().join("t.sqlite")).await.unwrap();
    let exec = exec::launch(db.clone(), cfg.clone(), tools())
        .await
        .unwrap();
    let state = AppState {
        db,
        exec,
        config: cfg,
    };
    let app = App {
        router: router(state.clone()),
        dir,
        state,
    };

    let ml = app.domain("ml").await;
    let coll = app.collection(ml, "auto").await;
    let feed = format!("/api/collections/{coll}/feed");
    let sync = format!("{feed}/sync");

    // 404 for missing collection, 400 when no feed is bound.
    assert_eq!(
        app.post("/api/collections/999/feed/sync", json!({}))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        (
            app.post(&sync, json!({})).await.0,
            code(&app.post(&sync, json!({})).await.1)
        ),
        (StatusCode::BAD_REQUEST, "invalid_request")
    );

    // Bind feed with auto=false first, then toggle auto=true leaving baseline NULL.
    let url = "https://www.youtube.com/@demo/videos";
    let (status, bound) = app.call("PUT", &feed, Some(json!({"url": url}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bound["feed"]["auto"], false);
    assert_eq!(bound["feed"]["translate"], "auto");

    let (status, toggled) = app
        .call(
            "PUT",
            &feed,
            Some(json!({"url": url, "auto": true, "translate": "off"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(toggled["feed"]["auto"], true);
    assert_eq!(toggled["feed"]["translate"], "off");
    assert_eq!(
        db::get_feed_baseline(&app.state.db, coll).await.unwrap(),
        None
    );

    // First sync seeds baseline without enqueuing historical videos.
    let (status, res) = app.post(&sync, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["baseline_seeded"], true);
    assert_eq!(res["created"], json!([]));
    assert!(res["collection"]["feed"]["last_checked"].is_string());
    assert_eq!(res["collection"]["feed"]["last_error"], Value::Null);
    assert_eq!(
        db::get_feed_baseline(&app.state.db, coll).await.unwrap(),
        Some(vec!["oldvideo001".to_owned(), "oldvideo002".to_owned()])
    );

    // Cooldown returns 409.
    let (status, body) = app.post(&sync, json!({})).await;
    assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "conflict"));

    // Next sync sees 7 new items: takes 5 newest, creates them oldest-first with translate=off.
    fs::write(&state_file, "seven_new").unwrap();
    after_interval().await;
    let (status, res) = app.post(&sync, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["baseline_seeded"], false);
    let created_ids: Vec<&str> = res["created"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["source_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        created_ids,
        [
            "newvideo005",
            "newvideo004",
            "newvideo003",
            "newvideo002",
            "newvideo001"
        ]
    );
    let first_job_id = res["created"][0]["job"]["id"].as_i64().unwrap();
    let (_, detail) = app.get(&format!("/api/jobs/{first_job_id}")).await;
    assert_eq!(detail["job"]["translate"], "off");

    // Subsequent sync picks up the remaining 2 older unseen items (oldest-first).
    after_interval().await;
    let (status, res) = app.post(&sync, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let created_ids: Vec<&str> = res["created"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["source_id"].as_str().unwrap())
        .collect();
    assert_eq!(created_ids, ["newvideo007", "newvideo006"]);

    // Binding the same URL preserves baseline/checked/error; different URL resets them.
    let checked_before = res["collection"]["feed"]["last_checked"].clone();
    let (status, same) = app
        .call(
            "PUT",
            &feed,
            Some(json!({"url": "https://m.youtube.com/@demo"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(same["feed"]["last_checked"], checked_before);
    assert!(
        db::get_feed_baseline(&app.state.db, coll)
            .await
            .unwrap()
            .is_some()
    );

    let (status, changed) = app
        .call(
            "PUT",
            &feed,
            Some(json!({"url": "https://www.youtube.com/@failing"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(changed["feed"]["last_checked"], Value::Null);
    assert_eq!(changed["feed"]["last_error"], Value::Null);
    assert_eq!(
        db::get_feed_baseline(&app.state.db, coll).await.unwrap(),
        None
    );

    // Failed sync records last_checked and last_error.
    after_interval().await;
    let (status, body) = app.post(&sync, json!({})).await;
    assert_eq!((status, code(&body)), (StatusCode::BAD_GATEWAY, "upstream"));
    let stored = db::get_collection(&app.state.db, coll)
        .await
        .unwrap()
        .unwrap();
    let feed_state = stored.feed.unwrap();
    assert!(feed_state.last_checked.is_some());
    assert_eq!(
        feed_state.last_error.as_deref(),
        Some("sync upstream error")
    );

    // list_feed seeds baseline when feed_auto is true and feed_baseline is NULL.
    let coll2 = app.collection(ml, "auto2").await;
    let feed2 = format!("/api/collections/{coll2}/feed");
    fs::write(&state_file, "initial").unwrap();
    assert_eq!(
        app.call("PUT", &feed2, Some(json!({"url": url, "auto": true})))
            .await
            .0,
        StatusCode::OK
    );
    after_interval().await;
    assert_eq!(app.get(&feed2).await.0, StatusCode::OK);
    assert_eq!(
        db::get_feed_baseline(&app.state.db, coll2).await.unwrap(),
        Some(vec!["oldvideo001".to_owned(), "oldvideo002".to_owned()])
    );

    // Unbinding clears url, auto, translate, checked, error, and baseline.
    let (status, unbound) = app.call("PUT", &feed, Some(json!({"url": null}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(unbound["feed"], Value::Null);
    let raw: (
        Option<String>,
        i64,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT feed_url, feed_auto, feed_translate, feed_checked, feed_error, feed_baseline \
             FROM collections WHERE id = ?",
    )
    .bind(coll)
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert_eq!(raw, (None, 0, "auto".to_owned(), None, None, None));
}

#[tokio::test]
async fn get_job_aggregates_ai_usage_per_step_and_estimates_cost() {
    let app = app().await;
    let ml = app.domain("ml").await;
    let (status, job) = app
        .post("/api/jobs", json!({"url": "2401.12345", "domain_id": ml}))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let id = job["id"].as_i64().unwrap();
    let ai_dir = app.job_dir(id).join("ai");
    fs::create_dir_all(&ai_dir).unwrap();
    fs::write(
        ai_dir.join("note-a1-1.call.json"),
        json!({
            "tool": "codex",
            "model": "gpt-6.3-astra",
            "outcome": "ok",
            "duration_ms": 1000,
            "usage": {
                "input_tokens": 100000,
                "cache_read_tokens": 20000,
                "cache_write_tokens": 0,
                "output_tokens": 10000,
                "thinking_tokens": 0,
                "total_tokens": 110000
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        ai_dir.join("translate-a1-1.call.json"),
        json!({
            "tool": "agy",
            "model": "gemini-helium-high",
            "outcome": "ok",
            "duration_ms": 500,
            "usage": {
                "input_tokens": 50000,
                "cache_read_tokens": 0,
                "cache_write_tokens": 0,
                "output_tokens": 5000,
                "thinking_tokens": 0,
                "total_tokens": 55000
            }
        })
        .to_string(),
    )
    .unwrap();
    let (status, detail) = app.get(&format!("/api/jobs/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    let steps = detail["steps"].as_array().unwrap();
    let note_step = steps.iter().find(|s| s["name"] == "note").unwrap();
    let tr_step = steps.iter().find(|s| s["name"] == "translate").unwrap();
    assert_eq!(note_step["ai_usage"]["total_tokens"], 110000);
    assert_eq!(tr_step["ai_usage"]["total_tokens"], 55000);
    let note_cost = note_step["ai_usage"]["estimated_cost_usd"]
        .as_f64()
        .unwrap();
    let want_note = (80000.0 * 2.50 + 20000.0 * 0.25 + 10000.0 * 15.00) / 1_000_000.0;
    assert!((note_cost - want_note).abs() < 1e-9);
    let tr_cost = tr_step["ai_usage"]["estimated_cost_usd"].as_f64().unwrap();
    let want_tr = (50000.0 * 0.50 + 5000.0 * 3.00) / 1_000_000.0;
    assert!((tr_cost - want_tr).abs() < 1e-9);
    let total_cost = detail["ai_usage"]["estimated_cost_usd"].as_f64().unwrap();
    assert!((total_cost - (want_note + want_tr)).abs() < 1e-9);
    // Non-AI steps omit ai_usage.
    assert!(steps[0].get("ai_usage").is_none());
}

/// The fake feed.py accepts only the contract's normal forms, so this catches a parser that
/// stores something feed.py would refuse.
#[tokio::test]
async fn every_feed_kind_binds_to_a_form_feed_py_accepts() {
    let app = app().await;
    let ml = app.domain("ml").await;
    let coll = app.collection(ml, "feeds").await;
    let feed = format!("/api/collections/{coll}/feed");
    for input in [
        "https://space.bilibili.com/946974/video",
        "https://space.bilibili.com/100/channel/collectiondetail?sid=200",
        "https://space.bilibili.com/100/lists/200?type=series",
        "https://space.bilibili.com/247209804/favlist?fid=987654&ftype=create",
        "https://www.bilibili.com/medialist/detail/ml987654",
        "https://www.youtube.com/channel/UCYO_jab_esuFRV4b17AJtAw/featured",
        "https://www.youtube.com/playlist?list=PLZHQObOWTQDPD3MizzM2xVFitgF8hE_ab",
    ] {
        after_interval().await;
        let (status, body) = app.call("PUT", &feed, Some(json!({"url": input}))).await;
        assert_eq!(status, StatusCode::OK, "{input}: {body}");
        let (status, list) = app.get(&format!("{feed}?limit=1")).await;
        assert_eq!(status, StatusCode::OK, "{input}: {list}");
        assert_eq!(list["items"].as_array().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn writes_from_other_sites_are_refused() {
    let app = app().await;
    let ml = app.domain("ml").await;
    hold_log(&app, ml).await;
    let cancel = |headers: &[(&str, &str)]| {
        let mut req = HttpRequest::builder()
            .method("POST")
            .uri("/api/jobs/1/cancel")
            .header(AUTHORIZATION, auth());
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        req.body(AxumBody::empty()).unwrap()
    };
    for headers in [
        &[("sec-fetch-site", "cross-site")][..],
        &[("sec-fetch-site", "same-site")],
        &[("origin", "http://evil.example"), ("host", "nas.lan:8780")],
        &[("origin", "null"), ("host", "nas.lan:8780")],
    ] {
        let (status, _, _) = app.send(cancel(headers)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{headers:?}");
    }
    // Only GET and HEAD skip the write rule; OPTIONS and TRACE do not.
    let evil = [("origin", "http://evil.example"), ("host", "nas.lan:8780")];
    let (status, _, _) = app
        .send(browser("OPTIONS", "/api/jobs/1/cancel", &evil))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "OPTIONS");
    let (status, _, body) = app.send(browser("GET", "/api/jobs/1", &[])).await;
    assert_eq!(status, StatusCode::OK);
    let detail: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        detail["job"]["status"], "running",
        "refused cancels changed nothing"
    );
    let same = [
        ("sec-fetch-site", "same-origin"),
        ("origin", "http://nas.lan:8780"),
        ("host", "nas.lan:8780"),
    ];
    let (status, _, _) = app.send(cancel(&same)).await;
    assert_eq!(status, StatusCode::OK);
}

/// An authenticated request with the given headers.
fn browser(method: &str, uri: &str, headers: &[(&str, &str)]) -> HttpRequest<AxumBody> {
    let mut req = HttpRequest::builder()
        .method(method)
        .uri(uri)
        .header(AUTHORIZATION, auth())
        .header(header::CONTENT_TYPE, "application/json");
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let body = if method == "POST" {
        AxumBody::from(r#"{"name":"x"}"#)
    } else {
        AxumBody::empty()
    };
    req.body(body).unwrap()
}

#[tokio::test]
async fn every_response_carries_the_security_headers() {
    let app = app().await;
    let anonymous = |uri: &str| {
        HttpRequest::builder()
            .uri(uri)
            .body(AxumBody::empty())
            .unwrap()
    };
    let page = "default-src 'self'; img-src 'self' data:; media-src 'self'; \
        style-src 'self' 'unsafe-inline'; object-src 'none'; base-uri 'none'; \
        form-action 'self'; frame-ancestors 'none'";
    let cross_post = browser("POST", "/api/domains", &[("sec-fetch-site", "cross-site")]);
    let framed_page = browser("GET", "/jobs/1", &[("sec-fetch-dest", "iframe")]);
    let no_route = browser("GET", "/api/nope", &[]);
    for (what, req, expected) in [
        ("page", browser("GET", "/", &[]), StatusCode::OK),
        ("spa route", browser("GET", "/jobs/1", &[]), StatusCode::OK),
        ("asset", browser("GET", "/app.js", &[]), StatusCode::OK),
        ("page 401", anonymous("/"), StatusCode::UNAUTHORIZED),
        ("page 403", framed_page, StatusCode::FORBIDDEN),
        ("api", browser("GET", "/api/jobs", &[]), StatusCode::OK),
        ("api 404", no_route, StatusCode::NOT_FOUND),
        ("api 401", anonymous("/api/jobs"), StatusCode::UNAUTHORIZED),
        ("api 403", cross_post, StatusCode::FORBIDDEN),
        ("health", anonymous("/api/health"), StatusCode::OK),
    ] {
        let (status, headers, _) = app.send(req).await;
        assert_eq!(status, expected, "{what}");
        assert_eq!(headers[header::X_FRAME_OPTIONS], "DENY", "{what}");
        assert_eq!(headers[header::REFERRER_POLICY], "no-referrer", "{what}");
        let policies: Vec<_> = headers
            .get_all(header::CONTENT_SECURITY_POLICY)
            .iter()
            .collect();
        let api = what.starts_with("api") || what == "health";
        let policy = if api { "frame-ancestors 'none'" } else { page };
        assert_eq!(policies, [policy], "{what}");
        let cache: Vec<_> = headers.get_all(header::CACHE_CONTROL).iter().collect();
        if api {
            assert_eq!(cache, ["no-store"], "{what}");
        } else {
            assert!(cache.is_empty(), "{what}: static files keep their caching");
        }
    }
}

#[tokio::test]
async fn other_sites_and_frames_reach_only_top_level_pages() {
    let app = app().await;
    let refused = [
        (
            "GET",
            "/api/collections/999/feed",
            vec![("sec-fetch-site", "cross-site")],
        ),
        (
            "GET",
            "/api/collections/999/feed",
            vec![("sec-fetch-site", "same-site")],
        ),
        (
            "GET",
            "/api/jobs",
            vec![
                ("sec-fetch-site", "cross-site"),
                ("sec-fetch-mode", "navigate"),
                ("sec-fetch-dest", "document"),
            ],
        ),
        (
            "GET",
            "/api/jobs/1/files/x",
            vec![
                ("sec-fetch-site", "cross-site"),
                ("sec-fetch-dest", "image"),
            ],
        ),
        (
            "GET",
            "/",
            vec![
                ("sec-fetch-site", "cross-site"),
                ("sec-fetch-dest", "image"),
            ],
        ),
        (
            "GET",
            "/jobs/1",
            vec![
                ("sec-fetch-site", "cross-site"),
                ("sec-fetch-mode", "no-cors"),
                ("sec-fetch-dest", "document"),
            ],
        ),
        (
            "GET",
            "/",
            vec![
                ("sec-fetch-site", "same-origin"),
                ("sec-fetch-dest", "iframe"),
            ],
        ),
        (
            "GET",
            "/",
            vec![
                ("sec-fetch-site", "same-origin"),
                ("sec-fetch-dest", "frame"),
            ],
        ),
        ("GET", "/", vec![("sec-fetch-dest", "embed")]),
        ("GET", "/", vec![("sec-fetch-dest", "object")]),
        (
            "POST",
            "/api/domains",
            vec![
                ("sec-fetch-site", "same-origin"),
                ("sec-fetch-dest", "iframe"),
            ],
        ),
    ];
    for (method, uri, headers) in refused {
        let (status, _, _) = app.send(browser(method, uri, &headers)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri} {headers:?}");
    }
    let navigate = [
        ("sec-fetch-site", "cross-site"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-dest", "document"),
    ];
    let (status, _, body) = app.send(browser("GET", "/jobs/1", &navigate)).await;
    assert_eq!(status, StatusCode::OK, "a job_url link from a note opens");
    assert!(String::from_utf8(body).unwrap().contains("index"));
    let allowed = [
        (
            "GET",
            "/",
            vec![
                ("sec-fetch-site", "none"),
                ("sec-fetch-mode", "navigate"),
                ("sec-fetch-dest", "document"),
            ],
        ),
        (
            "GET",
            "/api/jobs",
            vec![
                ("sec-fetch-site", "same-origin"),
                ("sec-fetch-dest", "empty"),
            ],
        ),
        ("GET", "/api/domains", vec![("sec-fetch-site", "none")]),
        (
            "GET",
            "/app.js",
            vec![
                ("sec-fetch-site", "same-origin"),
                ("sec-fetch-dest", "script"),
            ],
        ),
    ];
    for (method, uri, headers) in allowed {
        let (status, _, _) = app.send(browser(method, uri, &headers)).await;
        assert_eq!(status, StatusCode::OK, "{method} {uri} {headers:?}");
    }
    // The SPA's own page loads, images and video ranges, as the browser labels them.
    let same_page = [
        ("sec-fetch-site", "same-origin"),
        ("sec-fetch-mode", "navigate"),
        ("sec-fetch-dest", "document"),
    ];
    assert_eq!(
        app.send(browser("GET", "/jobs/1", &same_page)).await.0,
        StatusCode::OK
    );
    let ml = app.domain("ml").await;
    let (_, job) = app
        .post("/api/jobs", json!({"url": "2401.12345", "domain_id": ml}))
        .await;
    let media = app.job_dir(job["id"].as_i64().unwrap()).join("media");
    fs::create_dir_all(&media).unwrap();
    fs::write(media.join("fig.png"), "png").unwrap();
    fs::write(media.join("video.mp4"), vec![0u8; 1000]).unwrap();
    let files = format!("/api/jobs/{}/files/media", job["id"]);
    let image = [
        ("sec-fetch-site", "same-origin"),
        ("sec-fetch-mode", "no-cors"),
        ("sec-fetch-dest", "image"),
    ];
    let (status, _, _) = app
        .send(browser("GET", &format!("{files}/fig.png"), &image))
        .await;
    assert_eq!(status, StatusCode::OK, "image in a preview");
    let video = [
        ("sec-fetch-site", "same-origin"),
        ("sec-fetch-mode", "no-cors"),
        ("sec-fetch-dest", "video"),
        ("range", "bytes=0-99"),
    ];
    let (status, _, _) = app
        .send(browser("GET", &format!("{files}/video.mp4"), &video))
        .await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT, "video playback");
    // Refused before authentication: a foreign page gets no 401 login prompt.
    let anonymous = HttpRequest::builder()
        .uri("/api/jobs")
        .header("sec-fetch-site", "cross-site")
        .body(AxumBody::empty())
        .unwrap();
    assert_eq!(app.send(anonymous).await.0, StatusCode::FORBIDDEN);
    let same = [
        ("sec-fetch-site", "same-origin"),
        ("sec-fetch-dest", "empty"),
    ];
    let (status, _, _) = app.send(browser("POST", "/api/domains", &same)).await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn a_refresh_dropped_midway_still_starts_the_interval() {
    let app = app().await;
    let ml = app.domain("ml").await;
    let coll = app.collection(ml, "slow").await;
    let feed = format!("/api/collections/{coll}/feed");
    let bind = json!({"url": "https://www.youtube.com/@slowchannel"});
    assert_eq!(app.call("PUT", &feed, Some(bind)).await.0, StatusCode::OK);
    let refresh = tokio::spawn({
        let router = app.router.clone();
        let req = browser("GET", &feed, &[]);
        async move { router.oneshot(req).await }
    });
    // Lets the spawned request reach the lock first; "already running" then proves it started.
    tokio::time::sleep(Duration::from_millis(100)).await;
    loop {
        let (status, body) = app.get(&feed).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        if body["message"]
            .as_str()
            .unwrap()
            .contains("already running")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The client goes away: the handler and its feed.py run are dropped.
    refresh.abort();
    assert!(refresh.await.unwrap_err().is_cancelled());
    let (status, body) = app.get(&feed).await;
    assert_eq!((status, code(&body)), (StatusCode::CONFLICT, "conflict"));
    assert!(
        body["message"].as_str().unwrap().contains("try again"),
        "{body}"
    );
}
