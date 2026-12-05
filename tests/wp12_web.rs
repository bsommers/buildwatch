//! WP12 web server: every route through `tower::ServiceExt::oneshot`, and the security checks of
//! docs/PLAN.md sections 7 and 12 (Host / Origin / CSRF, loopback-only bind, no secrets in
//! responses, log chunk cap, client presence for SSE and polling pages).

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use buildwatch::clock::ManualClock;
use buildwatch::config::{Config, HostCfg, Recipe};
use buildwatch::jobs::remote::{LAUNCH_SH, LOG_SH, POLL_SH};
use buildwatch::model::{HostId, JobClass, Os, Timestamp, limits};
use buildwatch::paths::Paths;
use buildwatch::transport::FakeTransport;
use buildwatch::transport::fake::FakeReply;
use buildwatch::web::{self, WebOpts};
use buildwatch::{Core, Error};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const T0: i64 = 1_764_860_400_000;
const HOST: &str = "127.0.0.1:8792";
const ORIGIN: &str = "http://127.0.0.1:8792";
const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const SECRETS: [&str; 6] = [
    "secretuser",
    "secret-host.example",
    "supersecretvalue",
    "/srv/secret-repo-path",
    "secret-token-file",
    "/secret/recipe/cwd",
];

fn hid(s: &str) -> HostId {
    HostId::new(s).unwrap()
}

fn bb() -> HostId {
    hid("buildbox")
}

fn config() -> Config {
    let mut cfg = Config::default();
    let mut h = HostCfg::new(bb(), Os::Linux);
    h.user = Some("secretuser".into());
    h.host = Some("secret-host.example".into());
    cfg.hosts.insert(h.id.clone(), h);
    let mut mac = HostCfg::new(hid("mac"), Os::Macos);
    mac.monitor_only = true;
    cfg.hosts.insert(mac.id.clone(), mac);
    cfg.recipes.insert(
        "build".into(),
        Recipe {
            class: JobClass::Build,
            cwd: Some("/secret/recipe/cwd".into()),
            argv: vec!["cargo".into(), "build".into()],
            env: [("TOKEN".to_string(), "supersecretvalue".to_string())].into(),
        },
    );
    cfg.repos.insert(
        "app".into(),
        [(bb(), "/srv/secret-repo-path".to_string())].into(),
    );
    cfg.web.token_file = Some("~/secret-token-file".into());
    cfg
}

fn probe_output() -> String {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/linux");
    let mut out = String::new();
    for sec in [
        "metrics",
        "procs",
        "locks",
        "tmux_panes",
        "claude_files",
        "claude_procs",
    ] {
        out.push_str(&std::fs::read_to_string(format!("{dir}/{sec}/buildbox.txt")).unwrap());
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out.push_str("@@bw section=tmux_sessions v=1\n");
    out.push_str("work\t2\t1\t1764860000\nbw-20261204-153000-a1b2\t1\t0\t1764860000\n@end\n");
    out
}

struct Env {
    _dir: tempfile::TempDir,
    fake: Arc<FakeTransport>,
    core: Arc<Core>,
    app: Router,
}

impl Env {
    fn new() -> Self {
        Self::with_token(TOKEN)
    }

    fn with_token(token: &str) -> Self {
        let fake = Arc::new(FakeTransport::new());
        fake.on_prefix(
            &bb(),
            &["sh", "-c", LAUNCH_SH],
            FakeReply::ok("started 42\n"),
        );
        fake.on_prefix(
            &bb(),
            &["sh", "-c", POLL_SH],
            FakeReply::ok("running 42 0\n"),
        );
        fake.on_prefix(&bb(), &["sh", "-c", LOG_SH], FakeReply::ok("hello log\n"));
        fake.on_prefix(&bb(), &["sh", "-s"], FakeReply::ok(probe_output()));
        fake.on_prefix(&bb(), &["tmux", "kill-session"], FakeReply::ok(""));
        fake.set_default(FakeReply::ok(""));
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("cfg"), dir.path().join("state"));
        let core = Arc::new(
            Core::new(
                config(),
                paths,
                fake.clone(),
                Arc::new(ManualClock::new(Timestamp(T0))),
            )
            .unwrap(),
        );
        let opts = WebOpts {
            bind: HOST.parse().unwrap(),
            token_file: None,
            csrf_token: token.into(),
        };
        let app = web::router(core.clone(), opts);
        Self {
            _dir: dir,
            fake,
            core,
            app,
        }
    }

    async fn send(&self, req: Request<Body>) -> (StatusCode, HeaderMap, Bytes) {
        let r = self.app.clone().oneshot(req).await.unwrap();
        let (parts, body) = r.into_parts();
        let bytes = body.collect().await.unwrap().to_bytes();
        (parts.status, parts.headers, bytes)
    }

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        let (s, _, b) = self.send(get(path)).await;
        (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }

    async fn post(&self, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let (s, _, b) = self.send(post(path, body)).await;
        (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
    }
}

fn get(path: &str) -> Request<Body> {
    Request::get(path)
        .header(header::HOST, HOST)
        .body(Body::empty())
        .unwrap()
}

fn post(path: &str, body: Option<Value>) -> Request<Body> {
    let b = Request::post(path)
        .header(header::HOST, HOST)
        .header(header::ORIGIN, ORIGIN)
        .header(web::CSRF_HEADER, TOKEN);
    match body {
        Some(v) => b
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => b.body(Body::empty()).unwrap(),
    }
}

// ----- static page ------------------------------------------------------------------------------

#[tokio::test]
async fn page_and_assets_with_security_headers() {
    let env = Env::new();
    let (s, h, body) = env.send(get("/")).await;
    assert_eq!(s, StatusCode::OK);
    let html = String::from_utf8(body.to_vec()).unwrap();
    assert!(html.contains(&format!("<meta name=\"csrf-token\" content=\"{TOKEN}\">")));
    assert!(
        h[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    let csp = h[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
    assert!(csp.contains("script-src 'self'") && csp.contains("frame-ancestors 'none'"));
    assert!(!csp.contains("unsafe-inline"));
    assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(h[header::X_FRAME_OPTIONS], "DENY");
    assert_eq!(h[header::CACHE_CONTROL], "no-store");

    let (s, h, js) = env.send(get("/app.js")).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        h[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/javascript")
    );
    let js = String::from_utf8(js.to_vec()).unwrap();
    assert!(js.contains("EventSource") && js.contains("X-CSRF-Token"));
    assert!(!js.contains("innerHTML"));
    let (s, h, _) = env.send(get("/style.css")).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        h[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/css")
    );
    let (s, h, _) = env.send(get("/nope")).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
}

// ----- security -----------------------------------------------------------------------------------

fn with_host(path: &str, host: Option<&str>) -> Request<Body> {
    let mut b = Request::get(path);
    if let Some(h) = host {
        b = b.header(header::HOST, h);
    }
    b.body(Body::empty()).unwrap()
}

#[tokio::test]
async fn host_header_must_name_this_server() {
    let env = Env::new();
    for path in ["/", "/api/snapshot", "/app.js"] {
        for bad in [
            Some("evil.example"),
            Some("evil.example:8792"),
            Some("127.0.0.1:9999"),
            Some("127.0.0.1"),
            Some("localhost.evil.example:8792"),
            None,
        ] {
            let (s, _, b) = env.send(with_host(path, bad)).await;
            assert_eq!(s, StatusCode::FORBIDDEN, "{path} {bad:?}");
            assert!(
                String::from_utf8_lossy(&b).contains("Host"),
                "{path} {bad:?}"
            );
        }
        for good in ["127.0.0.1:8792", "localhost:8792", "LOCALHOST:8792"] {
            let (s, _, _) = env.send(with_host(path, Some(good))).await;
            assert_eq!(s, StatusCode::OK, "{path} {good}");
        }
    }
}

#[tokio::test]
async fn ipv6_loopback_bind_accepts_its_own_host() {
    let env = Env::new();
    let app = web::router(
        env.core.clone(),
        WebOpts {
            bind: "[::1]:8800".parse().unwrap(),
            token_file: None,
            csrf_token: TOKEN.into(),
        },
    );
    for (host, want) in [
        ("[::1]:8800", StatusCode::OK),
        ("localhost:8800", StatusCode::OK),
        ("127.0.0.1:8800", StatusCode::FORBIDDEN),
    ] {
        let r = app
            .clone()
            .oneshot(with_host("/api/status", Some(host)))
            .await
            .unwrap();
        assert_eq!(r.status(), want, "{host}");
    }
}

#[tokio::test]
async fn api_reads_refuse_foreign_origin_and_cross_site_fetches() {
    let env = Env::new();
    let req = |k: &str, v: &str| {
        Request::get("/api/snapshot")
            .header(header::HOST, HOST)
            .header(k, v)
            .body(Body::empty())
            .unwrap()
    };
    let (s, _, _) = env.send(req("origin", "http://evil.example")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _, _) = env.send(req("origin", "null")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _, _) = env.send(req("sec-fetch-site", "cross-site")).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (s, _, _) = env.send(req("origin", ORIGIN)).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _, _) = env.send(req("sec-fetch-site", "same-origin")).await;
    assert_eq!(s, StatusCode::OK);
}

#[tokio::test]
async fn posts_need_origin_and_csrf_token() {
    let env = Env::new();
    let path = "/api/refresh?host=buildbox";
    let build = |origin: Option<&str>, token: Option<&str>| {
        let mut b = Request::post(path).header(header::HOST, HOST);
        if let Some(o) = origin {
            b = b.header(header::ORIGIN, o);
        }
        if let Some(t) = token {
            b = b.header(web::CSRF_HEADER, t);
        }
        b.body(Body::empty()).unwrap()
    };
    let cases = [
        (None, Some(TOKEN), "Origin"),
        (Some("http://evil.example"), Some(TOKEN), "Origin"),
        (Some("http://127.0.0.1:8793"), Some(TOKEN), "Origin"),
        (Some(ORIGIN), None, "CSRF"),
        (Some(ORIGIN), Some("wrong"), "CSRF"),
        (Some(ORIGIN), Some(&TOKEN[..63]), "CSRF"),
    ];
    for (origin, token, why) in cases {
        let (s, _, b) = env.send(build(origin, token)).await;
        assert_eq!(s, StatusCode::FORBIDDEN, "{origin:?} {token:?}");
        assert!(
            String::from_utf8_lossy(&b)
                .to_lowercase()
                .contains(&why.to_lowercase()),
            "{origin:?} {token:?}"
        );
    }
    assert!(
        env.fake.calls().is_empty(),
        "no refused POST reached a host"
    );
    let (s, _, _) = env.send(build(Some(ORIGIN), Some(TOKEN))).await;
    assert_eq!(s, StatusCode::OK);
    assert!(!env.fake.calls().is_empty());
    // Other methods are refused the same way.
    let put = Request::put("/api/jobs")
        .header(header::HOST, HOST)
        .body(Body::empty())
        .unwrap();
    assert_eq!(env.send(put).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn without_a_csrf_token_every_post_is_refused() {
    let env = Env::with_token("");
    let (s, _) = env.post("/api/refresh", None).await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    let (_, _, page) = env.send(get("/")).await;
    assert!(String::from_utf8_lossy(&page).contains("content=\"\""));
}

#[tokio::test]
async fn non_loopback_bind_is_refused() {
    let env = Env::new();
    for bind in ["0.0.0.0:0", "192.168.1.10:8792", "[::]:0"] {
        let err = web::serve(env.core.clone(), bind.parse().unwrap(), None)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Refused(_)), "{bind}: {err}");
        assert!(err.to_string().contains("loopback"), "{err}");
    }
    assert!(web::check_bind("127.0.0.1:8792".parse().unwrap()).is_ok());
    assert!(web::check_bind("[::1]:8792".parse().unwrap()).is_ok());
}

#[tokio::test]
async fn csrf_tokens_are_random_hex() {
    let a = web::new_csrf_token();
    assert_eq!(a.len(), 64);
    assert!(a.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_ne!(a, web::new_csrf_token());
    assert_eq!(WebOpts::new(HOST.parse().unwrap()).csrf_token.len(), 64);
}

#[tokio::test]
async fn request_bodies_are_capped() {
    let env = Env::new();
    let big = json!({"host": "buildbox", "recipe": "x".repeat(web::BODY_MAX + 1)});
    let (s, _) = env.post("/api/jobs", Some(big)).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn responses_hold_no_secrets() {
    let env = Env::new();
    env.post("/api/refresh?host=buildbox", None).await;
    let (s, job) = env
        .post(
            "/api/jobs",
            Some(json!({"host": "buildbox", "recipe": "build", "repo": "app"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{job}");
    let id = job["id"].as_str().unwrap().to_string();
    let paths = [
        "/api/status".to_string(),
        "/api/snapshot".into(),
        "/api/hosts".into(),
        "/api/hosts/buildbox".into(),
        "/api/hosts/buildbox/freshness".into(),
        "/api/hosts/buildbox/repos".into(),
        "/api/freshness".into(),
        "/api/tmux?all=1".into(),
        "/api/recipes".into(),
        "/api/config/hosts".into(),
        "/api/jobs".into(),
        format!("/api/jobs/{id}"),
        format!("/api/jobs/{id}/log?offset=0"),
        "/api/sessions/buildbox/tmux/work/attach".into(),
    ];
    for p in paths {
        let (s, _, body) = env.send(get(&p)).await;
        assert_eq!(s, StatusCode::OK, "{p}");
        let text = String::from_utf8_lossy(&body);
        for secret in SECRETS {
            assert!(!text.contains(secret), "{p} leaks {secret}: {text}");
        }
        assert!(!text.contains(TOKEN), "{p} leaks the CSRF token");
    }
    // Errors do not echo the token either.
    let (_, _, b) = env.send(post("/api/jobs", Some(json!({"bad": 1})))).await;
    assert!(!String::from_utf8_lossy(&b).contains(TOKEN));
}

// ----- reads ---------------------------------------------------------------------------------------

#[tokio::test]
async fn read_routes() {
    let env = Env::new();
    let (s, st) = env.get("/api/status").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(st["job_owner"], true);
    assert_eq!(st["now"], T0);
    assert_eq!(st["log_chunk_max"], limits::LOG_CHUNK_MAX);

    let (s, _) = env.post("/api/refresh?host=buildbox", None).await;
    assert_eq!(s, StatusCode::OK);

    let (s, snap) = env.get("/api/snapshot").await;
    assert_eq!(s, StatusCode::OK);
    let keys: Vec<_> = snap["hosts"].as_object().unwrap().keys().cloned().collect();
    assert_eq!(keys, ["buildbox", "mac"]);
    assert_eq!(snap["hosts"]["buildbox"]["reach"]["state"], "up");
    assert_eq!(snap["hosts"]["mac"]["monitor_only"], true);

    let (s, hosts) = env.get("/api/hosts").await;
    assert_eq!((s, hosts.as_array().unwrap().len()), (StatusCode::OK, 2));
    let (s, h) = env.get("/api/hosts/buildbox").await;
    assert_eq!((s, h["id"].as_str()), (StatusCode::OK, Some("buildbox")));
    let (s, e) = env.get("/api/hosts/nope").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(e["error"].as_str().unwrap().contains("nope"));
    let (s, _) = env.get("/api/hosts/bad%20name").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    let (s, f) = env.get("/api/hosts/buildbox/freshness").await;
    assert_eq!((s, &f["tmux"]), (StatusCode::OK, &json!("fresh")));
    let (s, all) = env.get("/api/freshness").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(all["mac"]["metrics"], "unknown");
    let (s, repos) = env.get("/api/hosts/buildbox/repos").await;
    assert_eq!((s, repos), (StatusCode::OK, json!(["app"])));
    let (s, repos) = env.get("/api/hosts/mac/repos").await;
    assert_eq!((s, repos), (StatusCode::OK, json!([])));
    assert_eq!(
        env.get("/api/hosts/nope/repos").await.0,
        StatusCode::NOT_FOUND
    );

    let (s, recipes) = env.get("/api/recipes").await;
    assert_eq!(
        (s, recipes),
        (StatusCode::OK, json!([{"name": "build", "class": "build"}]))
    );
    let (s, cfg) = env.get("/api/config/hosts").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(cfg[0]["id"], "buildbox");
    assert_eq!(cfg[0]["repos"], json!(["app"]));
    assert_eq!(cfg[1]["monitor_only"], true);
    let fields: Vec<_> = cfg[0].as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        fields,
        [
            "enabled",
            "id",
            "monitor_only",
            "os",
            "repos",
            "vm_adapters"
        ]
    );

    let (s, e) = env.get("/api/nope").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert!(e["error"].is_string());
}

#[tokio::test]
async fn tmux_listing_hides_job_sessions_unless_all() {
    let env = Env::new();
    env.post("/api/refresh", None).await;
    let names = |v: &Value, h: &str| -> Vec<String> {
        v[h].as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_string())
            .collect()
    };
    let (_, t) = env.get("/api/tmux").await;
    assert_eq!(names(&t, "buildbox"), ["work"]);
    assert!(t["mac"].as_array().unwrap().is_empty());
    let (_, t) = env.get("/api/tmux?all=1").await;
    assert_eq!(names(&t, "buildbox"), ["work", "bw-20261204-153000-a1b2"]);
    let (_, t) = env.get("/api/tmux?host=buildbox&all=1").await;
    assert_eq!(t.as_object().unwrap().len(), 1);
    assert_eq!(
        env.get("/api/tmux?host=bad%20h").await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        env.get("/api/tmux?host=nope").await.0,
        StatusCode::NOT_FOUND
    );
}

// ----- jobs ----------------------------------------------------------------------------------------

#[tokio::test]
async fn job_routes() {
    let env = Env::new();
    let (s, jobs) = env.get("/api/jobs").await;
    assert_eq!((s, jobs), (StatusCode::OK, json!([])));

    let (s, job) = env
        .post(
            "/api/jobs",
            Some(json!({"host": "buildbox", "recipe": "build", "repo": "app"})),
        )
        .await;
    assert_eq!(s, StatusCode::OK, "{job}");
    assert_eq!(
        (job["host"].as_str(), job["recipe"].as_str()),
        (Some("buildbox"), Some("build"))
    );
    let id = job["id"].as_str().unwrap();

    let (s, list) = env.get("/api/jobs").await;
    assert_eq!((s, list[0]["id"].as_str()), (StatusCode::OK, Some(id)));
    let (s, one) = env.get(&format!("/api/jobs/{id}")).await;
    assert_eq!((s, one["id"].as_str()), (StatusCode::OK, Some(id)));
    let (s, snap) = env.get("/api/snapshot").await;
    assert_eq!(
        (s, snap["jobs"][0]["id"].as_str()),
        (StatusCode::OK, Some(id))
    );

    let (s, chunk) = env.get(&format!("/api/jobs/{id}/log")).await;
    assert_eq!(s, StatusCode::OK, "{chunk}");
    if job["state"] == "running" {
        assert_eq!(chunk["data"], "hello log\n");
        assert_eq!(chunk["next_offset"], 10);
    }
    assert_eq!(chunk["offset"], 0);
    let (s, _) = env.get(&format!("/api/jobs/{id}/log?offset=abc")).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);

    let (s, c) = env.post(&format!("/api/jobs/{id}/cancel"), None).await;
    assert_eq!(s, StatusCode::OK, "{c}");
    assert_eq!(c["id"].as_str(), Some(id));

    let missing = "20990101-000000-ffff";
    assert_eq!(
        env.get(&format!("/api/jobs/{missing}")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        env.post(&format!("/api/jobs/{missing}/cancel"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        env.get("/api/jobs/not%20an%20id").await.0,
        StatusCode::BAD_REQUEST
    );

    let (s, p) = env.post("/api/jobs/prune", None).await;
    assert_eq!(s, StatusCode::OK, "{p}");
    assert!(p["errors"].is_array());
}

#[tokio::test]
async fn job_submission_is_validated() {
    let env = Env::new();
    let cases = [
        (json!({"host": "buildbox"}), StatusCode::BAD_REQUEST),
        (
            json!({"host": "bad host", "recipe": "build"}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"host": "nope", "recipe": "build"}),
            StatusCode::NOT_FOUND,
        ),
        (
            json!({"host": "buildbox", "recipe": "nope"}),
            StatusCode::NOT_FOUND,
        ),
        (
            json!({"host": "buildbox", "recipe": "build", "repo": "nope"}),
            StatusCode::NOT_FOUND,
        ),
        (
            json!({"host": "mac", "recipe": "build"}),
            StatusCode::CONFLICT,
        ),
    ];
    for (body, want) in cases {
        let (s, e) = env.post("/api/jobs", Some(body.clone())).await;
        assert_eq!(s, want, "{body}: {e}");
        assert!(e["error"].is_string(), "{body}");
    }
    let raw = Request::post("/api/jobs")
        .header(header::HOST, HOST)
        .header(header::ORIGIN, ORIGIN)
        .header(web::CSRF_HEADER, TOKEN)
        .body(Body::from("not json"))
        .unwrap();
    assert_eq!(env.send(raw).await.0, StatusCode::BAD_REQUEST);
    assert!(env.get("/api/jobs").await.1.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn log_chunks_are_capped() {
    let env = Env::new();
    let (_, job) = env
        .post(
            "/api/jobs",
            Some(json!({"host": "buildbox", "recipe": "build"})),
        )
        .await;
    let id = job["id"].as_str().unwrap().to_string();
    env.fake.on_prefix(
        &bb(),
        &["sh", "-c", LOG_SH],
        FakeReply::ok(vec![b'x'; 4 * limits::LOG_CHUNK_MAX]),
    );
    let (s, chunk) = env.get(&format!("/api/jobs/{id}/log?offset=0")).await;
    assert_eq!(s, StatusCode::OK);
    assert!(chunk["data"].as_str().unwrap().len() <= limits::LOG_CHUNK_MAX);
    assert!(chunk["next_offset"].as_u64().unwrap() <= limits::LOG_CHUNK_MAX as u64);
}

// ----- VMs, sessions, host actions --------------------------------------------------------------

#[tokio::test]
async fn vm_routes_validate_and_refuse() {
    let env = Env::new();
    let cases = [
        ("/api/vms/buildbox/nope/vm1/start", StatusCode::BAD_REQUEST),
        (
            "/api/vms/buildbox/lin-devvm/vm1/destroy",
            StatusCode::BAD_REQUEST,
        ),
        (
            "/api/vms/buildbox/lin-devvm/bad%20vm/start",
            StatusCode::BAD_REQUEST,
        ),
        (
            "/api/vms/bad%20h/lin-devvm/vm1/start",
            StatusCode::BAD_REQUEST,
        ),
        ("/api/vms/nope/lin-devvm/vm1/status", StatusCode::NOT_FOUND),
        (
            "/api/vms/buildbox/lin-devvm/vm1/start",
            StatusCode::CONFLICT,
        ),
        ("/api/vms/mac/tart/vm1/start", StatusCode::CONFLICT),
    ];
    for (path, want) in cases {
        let (s, e) = env.post(path, None).await;
        assert_eq!(s, want, "{path}: {e}");
    }
    // GET is not an action route.
    assert_eq!(
        env.get("/api/vms/buildbox/lin-devvm/vm1/start").await.0,
        StatusCode::METHOD_NOT_ALLOWED
    );
}

#[tokio::test]
async fn session_routes() {
    let env = Env::new();
    env.post("/api/refresh?host=buildbox", None).await;

    let (s, a) = env.get("/api/sessions/buildbox/tmux/work/attach").await;
    assert_eq!(s, StatusCode::OK, "{a}");
    let cmd = a["command"].as_str().unwrap();
    assert!(cmd.starts_with("ssh -t") && cmd.contains("=work"), "{cmd}");
    assert_eq!(
        env.get("/api/sessions/buildbox/tmux/gone/attach").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        env.get("/api/sessions/buildbox/claude/4242/attach").await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        env.get("/api/sessions/buildbox/claude/x/attach").await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        env.get("/api/sessions/mac/tmux/work/attach").await.0,
        StatusCode::CONFLICT,
        "monitor-only"
    );

    env.fake.clear_calls();
    let (s, r) = env
        .post("/api/sessions/buildbox/tmux/work/kill", None)
        .await;
    assert_eq!(s, StatusCode::OK, "{r}");
    assert_eq!(r["ok"], true);
    let killed = env.fake.calls().iter().any(|c| {
        c.cmd
            .argv
            .starts_with(&["tmux".into(), "kill-session".into()])
    });
    assert!(killed);
    for (path, want) in [
        (
            "/api/sessions/buildbox/tmux/gone/kill",
            StatusCode::NOT_FOUND,
        ),
        (
            "/api/sessions/buildbox/tmux/bad%3Bname/kill",
            StatusCode::BAD_REQUEST,
        ),
        (
            "/api/sessions/buildbox/claude/4242/kill",
            StatusCode::NOT_FOUND,
        ),
        (
            "/api/sessions/buildbox/claude/0/kill",
            StatusCode::BAD_REQUEST,
        ),
        ("/api/sessions/mac/tmux/work/kill", StatusCode::CONFLICT),
    ] {
        let (s, e) = env.post(path, None).await;
        assert_eq!(s, want, "{path}: {e}");
    }
}

#[tokio::test]
async fn host_action_routes() {
    let env = Env::new();
    let (s, r) = env.post("/api/refresh", None).await;
    assert_eq!((s, r), (StatusCode::OK, json!({"ok": true})));
    assert_eq!(
        env.post("/api/refresh?host=nope", None).await.0,
        StatusCode::NOT_FOUND
    );

    let (s, checks) = env.post("/api/hosts/check?host=buildbox", None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(checks[0]["host"], "buildbox");
    assert_eq!(checks[0]["reachable"], true);
    let (s, checks) = env.post("/api/hosts/check", None).await;
    assert_eq!((s, checks.as_array().unwrap().len()), (StatusCode::OK, 2));

    let (s, findings) = env.post("/api/doctor", None).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        findings
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["level"].is_string())
    );
}

// ----- live updates and client presence ----------------------------------------------------------

#[tokio::test]
async fn sse_stream_holds_a_client_guard_and_carries_events() {
    let env = Env::new();
    assert_eq!(env.core.clients(), 0);
    let r = env.app.clone().oneshot(get("/api/events")).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(
        r.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let mut body = r.into_body();
    let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
    assert!(String::from_utf8_lossy(&first).contains("event: hello"));
    assert_eq!(env.core.clients(), 1);

    env.core.refresh(Some(&bb())).await.unwrap();
    let next = tokio::time::timeout(std::time::Duration::from_secs(5), body.frame())
        .await
        .expect("an event")
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    let text = String::from_utf8_lossy(&next);
    assert!(text.starts_with("data: "), "{text}");
    assert!(text.contains("\"type\":\"HostUpdated\""), "{text}");

    drop(body);
    assert_eq!(env.core.clients(), 0, "closing the stream detaches");
}

#[tokio::test]
async fn polling_pages_hold_a_lease() {
    let env = Env::new();
    let req = |id: &str| {
        Request::get("/api/snapshot")
            .header(header::HOST, HOST)
            .header(web::CLIENT_HEADER, id)
            .body(Body::empty())
            .unwrap()
    };
    env.send(req("page-one-1234")).await;
    env.send(req("page-one-1234")).await;
    assert_eq!(env.core.clients(), 1);
    env.send(req("page-two-1234")).await;
    assert_eq!(env.core.clients(), 2);
    env.send(req("x")).await;
    assert_eq!(env.core.clients(), 2, "invalid ids are ignored");
    let (_, st) = env.get("/api/status").await;
    assert_eq!(st["clients"], 2);
    // Refused requests do not attach.
    let bad = Request::get("/api/snapshot")
        .header(header::HOST, "evil.example")
        .header(web::CLIENT_HEADER, "page-three-1234")
        .body(Body::empty())
        .unwrap();
    env.send(bad).await;
    assert_eq!(env.core.clients(), 2);
}
