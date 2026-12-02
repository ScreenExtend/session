use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::{
    body::Bytes,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, State,
    },
    http::{header, HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::Engine as _;
use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::Deserialize;
use serde_json::{json, Value};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::trace::TraceLayer;

const INDEX_HTML: &str = include_str!("../static/index.html");
const STYLES_CSS: &str = include_str!("../static/styles.css");
const LOGO_SVG: &str = include_str!("../static/logo.svg");
const TRANSFORM_WORKER_JS: &str = include_str!("../static/transform-worker.js");
const INPUT_JS: &str = include_str!("../static/input.js");
const AUDIO_JS: &str = include_str!("../static/audio.js");
const AUDIO_WORKER_JS: &str = include_str!("../static/audio-worker.js");
const AUDIO_WORKLET_JS: &str = include_str!("../static/audio-worklet.js");
const NOSLEEP_JS: &str = include_str!("../static/nosleep.js");
const I18N_JS: &str = include_str!("../static/i18n.js");
// The page's string table, embedded into the page in place of `__SE_I18N__` (see `i18n_literal`).
const I18N_EN_JSON: &str = include_str!("../static/i18n/en.json");

const SESSION_ID_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
const HEARTBEAT_SEC: u64 = 20;
const HOST_GRACE: Duration = Duration::from_secs(12);

type HmacSha1 = Hmac<Sha1>;

#[derive(Clone)]
struct Config {
    turn_secret: Option<String>,
    turn_ttl: u64,
    stun_urls: Vec<String>,
    turn_urls: Vec<String>,
    body_limit: usize,
    join_origin: String,
    ip_salt: String,
}

impl Config {
    fn from_env() -> Self {
        fn list(key: &str, default: &[&str]) -> Vec<String> {
            match std::env::var(key) {
                Ok(v) if !v.trim().is_empty() => v
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect(),
                _ => default.iter().map(|s| s.to_string()).collect(),
            }
        }

        let mut salt = [0u8; 16];
        rand::thread_rng().fill_bytes(&mut salt);

        Config {
            turn_secret: std::env::var("TURN_STATIC_AUTH_SECRET")
                .ok()
                .filter(|s| !s.is_empty()),
            turn_ttl: std::env::var("TURN_TTL_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(600),
            stun_urls: list("STUN_URLS", &["stun:stun.l.google.com:19302"]),
            turn_urls: list(
                "TURN_URLS",
                &[
                    "turn:turn.screenextend.app:3478?transport=udp",
                    "turn:turn.screenextend.app:3478?transport=tcp",
                    "turns:turn.screenextend.app:5349?transport=tcp",
                ],
            ),
            body_limit: std::env::var("BODY_LIMIT_BYTES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(65536),
            join_origin: std::env::var("JOIN_ORIGIN")
                .unwrap_or_else(|_| "https://session.screenextend.app".to_string()),
            ip_salt: base64::engine::general_purpose::STANDARD_NO_PAD.encode(salt),
        }
    }

    fn ice_servers(&self) -> Value {
        let mut servers = Vec::new();
        if !self.stun_urls.is_empty() {
            servers.push(json!({ "urls": self.stun_urls }));
        }
        if let Some(secret) = &self.turn_secret {
            if !self.turn_urls.is_empty() {
                let (username, credential) = turn_credentials(secret, self.turn_ttl);
                servers.push(json!({
                    "urls": self.turn_urls,
                    "username": username,
                    "credential": credential,
                }));
            }
        }
        json!({ "iceServers": servers })
    }
}

fn turn_credentials(secret: &str, ttl: u64) -> (String, String) {
    let expiry = now_unix() + ttl;
    let username = format!("{expiry}:se");
    let mut mac = HmacSha1::new_from_slice(secret.as_bytes()).expect("hmac accepts any key length");
    mac.update(username.as_bytes());
    let credential = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
    (username, credential)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

struct RateLimiter {
    windows: DashMap<String, (Instant, u32)>,
    max: u32,
    window: Duration,
}

impl RateLimiter {
    fn new(max: u32, window: Duration) -> Self {
        RateLimiter {
            windows: DashMap::new(),
            max,
            window,
        }
    }

    fn check(&self, key: &str) -> bool {
        let now = Instant::now();
        let mut entry = self.windows.entry(key.to_string()).or_insert((now, 0));
        let (start, count) = *entry;
        if now.duration_since(start) > self.window {
            *entry = (now, 1);
            true
        } else if count >= self.max {
            false
        } else {
            *entry = (start, count + 1);
            true
        }
    }

    /// Whole seconds until `key`'s window resets, at least 1: what a refusal's `Retry-After` says.
    fn retry_after(&self, key: &str) -> u64 {
        let Some(entry) = self.windows.get(key) else {
            return 1;
        };
        let left = self
            .window
            .saturating_sub(Instant::now().duration_since(entry.0));
        left.as_secs().max(1)
    }

    fn sweep(&self) {
        let now = Instant::now();
        self.windows
            .retain(|_, (start, _)| now.duration_since(*start) <= self.window);
    }
}

/// How long a cookie's route to a session is kept: the cookie's own lifetime, plus an hour.
const CID_ROUTE_TTL: Duration = Duration::from_secs(25 * 3600);

#[derive(Clone)]
struct Relay {
    sessions: Arc<DashMap<String, HostConn>>,
    /// The session each browser cookie last joined, and when that route was last used. Only a
    /// fallback: a page that names its session with `?sid=` is routed by that.
    cid_sessions: Arc<DashMap<String, (String, Instant)>>,
    whep_limiter: Arc<RateLimiter>,
    register_limiter: Arc<RateLimiter>,
    cfg: Config,
}

#[derive(Clone)]
struct HostConn {
    conn_id: String,
    tx: mpsc::UnboundedSender<Message>,
    pending: Arc<DashMap<String, oneshot::Sender<SignalResponse>>>,
    draining: Arc<AtomicBool>,
}

#[derive(Deserialize)]
struct SignalResponse {
    #[serde(default)]
    status: u16,
    #[serde(default)]
    headers: Value,
    #[serde(default)]
    body: String,
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cfg = Config::from_env();
    let body_limit = cfg.body_limit;

    fn env_u32(key: &str, default: u32) -> u32 {
        std::env::var(key)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }
    let rate_window = Duration::from_secs(env_u32("RATE_WINDOW_SECS", 60) as u64);
    let whep_limiter = Arc::new(RateLimiter::new(env_u32("WHEP_RATE_MAX", 30), rate_window));
    let register_limiter = Arc::new(RateLimiter::new(
        env_u32("REGISTER_RATE_MAX", 60),
        rate_window,
    ));

    let cid_sessions: Arc<DashMap<String, (String, Instant)>> = Arc::new(DashMap::new());
    let relay = Relay {
        sessions: Arc::new(DashMap::new()),
        cid_sessions: cid_sessions.clone(),
        whep_limiter: whep_limiter.clone(),
        register_limiter: register_limiter.clone(),
        cfg,
    };

    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(300));
        tick.tick().await;
        loop {
            tick.tick().await;
            whep_limiter.sweep();
            register_limiter.sweep();
            // one entry per browser that ever joined, otherwise kept until the process restarts
            sweep_routes(&cid_sessions, Instant::now());
        }
    });

    let app = Router::new()
        .route("/", get(index))
        .route("/styles.css", get(styles))
        .route("/logo.svg", get(logo))
        .route("/transform-worker.js", get(worker))
        .route("/input.js", get(input_js))
        .route("/audio.js", get(audio_js))
        .route("/audio-worker.js", get(audio_worker_js))
        .route("/audio-worklet.js", get(audio_worklet_js))
        .route("/nosleep.js", get(nosleep_js))
        .route("/i18n.js", get(i18n_js))
        .route("/health", get(health))
        .route("/ice-config", get(ice_config))
        .route("/net-config", get(net_config))
        .route("/whep", post(tunnel))
        .route("/reconfig", get(tunnel))
        // the page's last-resort goodbye is an image request, so /leave is also a GET
        .route("/leave", post(tunnel).get(tunnel))
        // Posted by audio.js when the output list changes. Tunnelled rather than answered here so
        // the host can attach the list to the join once it handles the route; a host that does
        // not answers 404, which the page ignores.
        .route("/audio-outputs", post(tunnel))
        .route("/host/v1/connect", get(host_ws))
        .layer(RequestBodyLimitLayer::new(body_limit))
        .layer(TraceLayer::new_for_http())
        .with_state(relay);

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8080);
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("bind listener");
    tracing::info!("relay listening on {addr}");

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .expect("server error");
}

/// The page with its placeholders filled, built once: the relay is never on the host's machine,
/// and the string table is the one compiled in.
fn index_page() -> &'static str {
    static PAGE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PAGE.get_or_init(|| {
        INDEX_HTML
            .replace("__SAME_DEVICE_FLAG__", "false")
            .replace("__SE_I18N__", i18n_literal())
    })
}

/// `static/i18n/en.json` as a JavaScript literal that is safe inside an inline `<script>`.
fn i18n_literal() -> &'static str {
    static CELL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    CELL.get_or_init(|| to_script_literal(I18N_EN_JSON))
}

/// Re-serialises the JSON, which validates it, then escapes what could end the `<script>`
/// element or an old engine's string literal. Those characters only ever occur inside JSON
/// strings, where a `\u` escape means the same thing. A table that does not parse becomes `{}`,
/// and the page falls back to showing keys rather than failing to load.
fn to_script_literal(raw: &str) -> String {
    let value = serde_json::from_str::<Value>(raw).unwrap_or_else(|e| {
        tracing::error!("client string table does not parse: {e}");
        Value::Object(serde_json::Map::new())
    });
    let json = value.to_string();
    let mut out = String::with_capacity(json.len() + 16);
    for c in json.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            // line terminators inside a string literal before ES2019
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out
}

async fn index(headers: HeaderMap) -> Response {
    let mut resp = (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        index_page(),
    )
        .into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-cache"),
    );
    h.insert(
        header::HeaderName::from_static("cross-origin-opener-policy"),
        header::HeaderValue::from_static("same-origin"),
    );
    h.insert(
        header::HeaderName::from_static("cross-origin-embedder-policy"),
        header::HeaderValue::from_static("require-corp"),
    );
    // Re-sent on every load, not only when absent: the cookie's 24 h counts from the last time it
    // was set, so a long session no longer loses its route partway through.
    let cid = read_cid(&headers).unwrap_or_else(mint_cid);
    if let Ok(v) = cookie_header(&cid).parse() {
        resp.headers_mut().insert(header::SET_COOKIE, v);
    }
    resp
}

// Every asset is revalidated on each load (`no-cache`), so a deploy never leaves a browser running
// a fresh `index.html` against a cached older `audio.js` or worker: the page's files are one
// contract and must move together.
fn asset(content_type: &'static str, body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

// The page is served cross-origin isolated (COOP + COEP above), so every script that runs as a
// dedicated worker or worklet must carry its own embedder policy, or the browser refuses to load
// it and the page falls to its slower paths (the same fix the host made in server.rs).
fn worker_script(body: &'static str) -> Response {
    let mut resp = asset("text/javascript", body);
    let h = resp.headers_mut();
    h.insert(
        header::HeaderName::from_static("cross-origin-embedder-policy"),
        header::HeaderValue::from_static("require-corp"),
    );
    h.insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        header::HeaderValue::from_static("same-origin"),
    );
    resp
}

async fn styles() -> Response {
    asset("text/css", STYLES_CSS)
}

async fn logo() -> Response {
    asset("image/svg+xml", LOGO_SVG)
}

async fn worker() -> Response {
    worker_script(TRANSFORM_WORKER_JS)
}

async fn input_js() -> Response {
    asset("text/javascript", INPUT_JS)
}

async fn audio_js() -> Response {
    asset("text/javascript", AUDIO_JS)
}

async fn audio_worklet_js() -> Response {
    worker_script(AUDIO_WORKLET_JS)
}

async fn audio_worker_js() -> Response {
    worker_script(AUDIO_WORKER_JS)
}

async fn nosleep_js() -> Response {
    asset("text/javascript", NOSLEEP_JS)
}

async fn i18n_js() -> Response {
    asset("text/javascript", I18N_JS)
}

async fn health() -> &'static str {
    "ok"
}

async fn ice_config(State(relay): State<Relay>) -> Response {
    let mut resp = Json(relay.cfg.ice_servers()).into_response();
    no_store(resp.headers_mut());
    resp
}

// `trickleIce` false: the page trickles only on `trickleIce === true`, and a trickled candidate is
// a `PATCH /whep/{id}` that neither this relay nor the host tunnel carries. `relayed` makes the
// page wait past this relay's own 15 s for the host's answer.
async fn net_config() -> Response {
    Json(json!({ "httpsPort": 443, "trickleIce": false, "relayed": true })).into_response()
}

async fn tunnel(
    State(relay): State<Relay>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path();

    // set on every answer, which slides its 24 h along with the session
    let cid = read_cid(&headers).unwrap_or_else(mint_cid);
    let set_cookie = Some(cid.clone());

    let session_id = if path == "/whep" {
        let ip = client_ip(&headers, &peer);
        let (by_cid, by_ip) = (format!("cid:{cid}"), format!("ip:{ip}"));
        if !relay.whep_limiter.check(&by_cid) || !relay.whep_limiter.check(&by_ip) {
            let wait = relay
                .whep_limiter
                .retry_after(&by_cid)
                .max(relay.whep_limiter.retry_after(&by_ip));
            let mut out = refuse(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "too many requests",
                set_cookie,
            );
            out.headers_mut()
                .insert(header::RETRY_AFTER, header::HeaderValue::from(wait));
            return out;
        }
        match parse_session_id(&body) {
            Some(s) if valid_session_id(&s) => s,
            _ => {
                return refuse(
                    StatusCode::BAD_REQUEST,
                    "bad_request",
                    "bad request",
                    set_cookie,
                )
            }
        }
    } else {
        match route_session(&relay.cid_sessions, &cid, uri.query().unwrap_or("")) {
            Some(s) => s,
            None => {
                return finish(StatusCode::NO_CONTENT, "", set_cookie, "text/plain");
            }
        }
    };

    let host = match relay.sessions.get(&session_id) {
        Some(h) if !h.draining.load(Ordering::Relaxed) => h.clone(),
        _ => {
            return refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "host_offline",
                "host offline",
                set_cookie,
            )
        }
    };

    if path == "/whep" {
        relay
            .cid_sessions
            .insert(cid.clone(), (session_id.clone(), Instant::now()));
    }

    let request_id = mint_id("r_");
    let (otx, orx) = oneshot::channel();
    host.pending.insert(request_id.clone(), otx);

    let mut msg = json!({
        "type": "signal_request",
        "requestId": request_id,
        "sessionId": session_id,
        "clientId": cid,
        // hosts accept the goodbye only as a POST, so a GET /leave is forwarded as one
        "method": if path == "/leave" { "POST" } else { method.as_str() },
        // `path` stays bare and the query (the page's `?join=<id>`) rides in its own field:
        // released hosts match the path exactly, so folding the query into it would make them
        // answer 404 to every `/reconfig` and `/leave`.
        "path": path,
        "query": uri.query().unwrap_or(""),
        "headers": forward_headers(&headers),
        "body": String::from_utf8_lossy(&body),
        "remote": { "ipHash": ip_hash(&relay.cfg.ip_salt, &headers, &peer) },
    });
    if path == "/whep" {
        if let Some(ice) = relay.cfg.ice_servers().get("iceServers") {
            msg["iceServers"] = ice.clone();
        }
    }

    if host.tx.send(Message::Text(msg.to_string().into())).is_err() {
        host.pending.remove(&request_id);
        return refuse(
            StatusCode::BAD_GATEWAY,
            "host_gone",
            "host gone",
            set_cookie,
        );
    }

    let timeout = route_timeout(path);
    match tokio::time::timeout(timeout, orx).await {
        Ok(Ok(resp)) => build_tunnel_response(resp, set_cookie),
        Ok(Err(_)) => {
            host.pending.remove(&request_id);
            refuse(
                StatusCode::BAD_GATEWAY,
                "host_gone",
                "host gone",
                set_cookie,
            )
        }
        Err(_) => {
            host.pending.remove(&request_id);
            refuse(
                StatusCode::GATEWAY_TIMEOUT,
                "host_timeout",
                "host did not respond",
                set_cookie,
            )
        }
    }
}

fn route_timeout(path: &str) -> Duration {
    match path {
        "/whep" => Duration::from_secs(15),
        "/reconfig" => Duration::from_secs(5),
        "/leave" | "/audio-outputs" => Duration::from_secs(3),
        _ => Duration::from_secs(10),
    }
}

fn build_tunnel_response(resp: SignalResponse, set_cookie: Option<String>) -> Response {
    let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = resp
        .headers
        .get("content-type")
        .or_else(|| resp.headers.get("Content-Type"))
        .and_then(|v| v.as_str())
        .unwrap_or("application/octet-stream")
        .to_string();

    let mut out = Response::new(resp.body.into());
    *out.status_mut() = status;
    if let Ok(v) = content_type.parse() {
        out.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    // `x-device-token` is what a rejoin presents instead of the OTP, and `x-join-id` is the only
    // way a relayed page learns which session it holds: there is no `Location` through the
    // tunnel. `x-se-error` and `retry-after` say why the host refused a join, which the page
    // turns into its own sentence. Same-origin, so no CORS exposure is needed.
    for name in [
        "x-device-token",
        "x-join-id",
        ERROR_CODE_HEADER,
        "retry-after",
    ] {
        let value = resp.headers.as_object().and_then(|h| {
            h.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .and_then(|(_, v)| v.as_str())
        });
        if let Some(v) = value.and_then(|v| header::HeaderValue::from_str(v).ok()) {
            out.headers_mut()
                .insert(header::HeaderName::from_static(name), v);
        }
    }
    no_store(out.headers_mut());
    apply_set_cookie(&mut out, set_cookie);
    out
}

/// The header that names a refusal for the client page: a stable code the page maps to a
/// translated sentence. The body stays readable English, which is what an older page shows.
const ERROR_CODE_HEADER: &str = "x-se-error";

/// A refusal the relay makes itself, with its code beside the readable body.
fn refuse(
    status: StatusCode,
    code: &'static str,
    body: &'static str,
    set_cookie: Option<String>,
) -> Response {
    let mut out = finish(status, body, set_cookie, "text/plain");
    out.headers_mut().insert(
        header::HeaderName::from_static(ERROR_CODE_HEADER),
        header::HeaderValue::from_static(code),
    );
    out
}

fn finish(
    status: StatusCode,
    body: &'static str,
    set_cookie: Option<String>,
    ct: &str,
) -> Response {
    let mut out = Response::new(body.to_string().into());
    *out.status_mut() = status;
    if let Ok(v) = ct.parse() {
        out.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    no_store(out.headers_mut());
    apply_set_cookie(&mut out, set_cookie);
    out
}

fn apply_set_cookie(out: &mut Response, set_cookie: Option<String>) {
    if let Some(cid) = set_cookie {
        if let Ok(v) = cookie_header(&cid).parse() {
            out.headers_mut().insert(header::SET_COOKIE, v);
        }
    }
}

fn no_store(headers: &mut HeaderMap) {
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
}

async fn host_ws(
    ws: WebSocketUpgrade,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    State(relay): State<Relay>,
) -> Response {
    let ip = client_ip(&headers, &peer);
    ws.on_upgrade(move |socket| handle_host(socket, relay, ip))
}

async fn handle_host(socket: WebSocket, relay: Relay, ip: String) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let conn_id = mint_id("conn_");
    let pending: Arc<DashMap<String, oneshot::Sender<SignalResponse>>> = Arc::new(DashMap::new());
    let draining = Arc::new(AtomicBool::new(false));

    let host = HostConn {
        conn_id: conn_id.clone(),
        tx: tx.clone(),
        pending: pending.clone(),
        draining: draining.clone(),
    };

    let writer = tokio::spawn(async move {
        let mut ping = tokio::time::interval(Duration::from_secs(HEARTBEAT_SEC));
        ping.tick().await;
        loop {
            tokio::select! {
                msg = rx.recv() => match msg {
                    Some(m) => {
                        if sink.send(m).await.is_err() { break; }
                    }
                    None => break,
                },
                _ = ping.tick() => {
                    if sink.send(Message::Ping(Vec::new().into())).await.is_err() { break; }
                }
            }
        }
    });

    let mut my_sessions: Vec<String> = Vec::new();

    while let Some(Ok(msg)) = stream.next().await {
        let text = match msg {
            Message::Text(t) => t.to_string(),
            Message::Close(_) => break,
            _ => continue,
        };
        let Ok(v) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        match v.get("type").and_then(Value::as_str) {
            Some("register") => {
                handle_register(&relay, &host, &v, &ip, &mut my_sessions);
            }
            Some("signal_response") => {
                if let Some(req_id) = v.get("requestId").and_then(Value::as_str) {
                    if let Some((_, sender)) = pending.remove(req_id) {
                        if let Ok(resp) = serde_json::from_value::<SignalResponse>(v.clone()) {
                            let _ = sender.send(resp);
                        }
                    }
                }
            }
            Some("unregister") => {
                if let Some(sid) = v.get("sessionId").and_then(Value::as_str) {
                    remove_session(&relay, sid, &conn_id);
                    my_sessions.retain(|s| s != sid);
                }
            }
            _ => {}
        }
    }

    draining.store(true, Ordering::Relaxed);
    writer.abort();
    pending.clear();

    for sid in my_sessions {
        let relay = relay.clone();
        let conn_id = conn_id.clone();
        tokio::spawn(async move {
            tokio::time::sleep(HOST_GRACE).await;
            remove_session(&relay, &sid, &conn_id);
        });
    }
}

fn handle_register(
    relay: &Relay,
    host: &HostConn,
    v: &Value,
    ip: &str,
    my_sessions: &mut Vec<String>,
) {
    let sid = v.get("sessionId").and_then(Value::as_str).unwrap_or("");

    if !relay.register_limiter.check(ip) {
        let _ = host.tx.send(register_error(
            sid,
            "rate_limited",
            "too many register attempts",
        ));
        return;
    }

    if !valid_session_id(sid) {
        let _ = host.tx.send(register_error(
            sid,
            "invalid_session",
            "malformed session ID",
        ));
        return;
    }
    if let Some(p) = v.get("protocol").and_then(Value::as_u64) {
        if p != 1 {
            let _ = host.tx.send(register_error(
                sid,
                "version_unsupported",
                "protocol must be 1",
            ));
            return;
        }
    }

    if let Some(existing) = relay.sessions.get(sid) {
        if !existing.draining.load(Ordering::Relaxed) && existing.conn_id != host.conn_id {
            drop(existing);
            let _ = host.tx.send(register_error(
                sid,
                "session_taken",
                "session already hosted",
            ));
            return;
        }
    }

    relay.sessions.insert(sid.to_string(), host.clone());
    if !my_sessions.iter().any(|s| s == sid) {
        my_sessions.push(sid.to_string());
    }

    let join_url = format!("{}/?id={}", relay.cfg.join_origin, sid);
    let _ = host.tx.send(Message::Text(
        json!({
            "type": "registered",
            "sessionId": sid,
            "joinUrl": join_url,
            "heartbeatSec": HEARTBEAT_SEC,
        })
        .to_string()
        .into(),
    ));
    tracing::info!(session = %sid, "registered");
}

fn register_error(sid: &str, code: &str, message: &str) -> Message {
    Message::Text(
        json!({
            "type": "register_error",
            "sessionId": sid,
            "code": code,
            "message": message,
        })
        .to_string()
        .into(),
    )
}

fn remove_session(relay: &Relay, sid: &str, conn_id: &str) {
    let should_remove = relay
        .sessions
        .get(sid)
        .map(|h| h.conn_id == conn_id)
        .unwrap_or(false);
    if should_remove {
        relay.sessions.remove(sid);
        tracing::info!(session = %sid, "unregistered");
    }
}

fn valid_session_id(s: &str) -> bool {
    s.len() == 12 && s.bytes().all(|b| SESSION_ID_ALPHABET.contains(&b))
}

fn parse_session_id(body: &Bytes) -> Option<String> {
    let v: Value = serde_json::from_slice(body).ok()?;
    v.get("sessionId")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
}

fn forward_headers(headers: &HeaderMap) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(ct) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        out.insert("content-type".to_string(), Value::String(ct.to_string()));
    }
    Value::Object(out)
}

/// The session a session-scoped request (`/reconfig`, `/leave`, `/audio-outputs`) belongs to.
///
/// The page names it with `?sid=`, and that wins: a cookie is shared by every tab of the browser,
/// so two tabs joined to two hosts share one route, and a cookie that was blocked, expired or
/// minted after a relay restart has none. The cookie's route is the fallback for an older page.
fn route_session(
    routes: &DashMap<String, (String, Instant)>,
    cid: &str,
    query: &str,
) -> Option<String> {
    let named = query.split('&').find_map(|kv| kv.strip_prefix("sid="));
    if let Some(sid) = named {
        if valid_session_id(sid) {
            return Some(sid.to_string());
        }
    }
    let mut route = routes.get_mut(cid)?;
    route.1 = Instant::now();
    Some(route.0.clone())
}

fn sweep_routes(routes: &DashMap<String, (String, Instant)>, now: Instant) {
    routes.retain(|_, (_, used)| now.duration_since(*used) <= CID_ROUTE_TTL);
}

fn read_cid(headers: &HeaderMap) -> Option<String> {
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in cookie.split(';') {
        let part = part.trim();
        if let Some(val) = part.strip_prefix("se_cid=") {
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn mint_cid() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    format!(
        "c_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

fn mint_id(prefix: &str) -> String {
    format!("{prefix}{}", uuid::Uuid::new_v4().simple())
}

fn cookie_header(cid: &str) -> String {
    format!("se_cid={cid}; Path=/; Max-Age=86400; Secure; HttpOnly; SameSite=Lax")
}

/// The client's address, for the per-address rate limit and the host's address hash.
///
/// The last `X-Forwarded-For` entry, not the first: a client can send its own header, and the
/// proxy in front of this relay appends the address it actually saw, so only the rightmost entry
/// is not the client's to choose.
fn client_ip(headers: &HeaderMap, peer: &SocketAddr) -> String {
    headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.rsplit(',').map(str::trim).find(|s| !s.is_empty()))
        .map(|s| s.to_string())
        .or_else(|| {
            headers
                .get("x-real-ip")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| peer.ip().to_string())
}

fn ip_hash(salt: &str, headers: &HeaderMap, peer: &SocketAddr) -> String {
    let ip = client_ip(headers, peer);

    let mut hasher = Sha256::new();
    hasher.update(salt.as_bytes());
    hasher.update(b":");
    hasher.update(ip.as_bytes());
    let digest = hasher.finalize();
    format!(
        "sha256:{}",
        base64::engine::general_purpose::STANDARD_NO_PAD.encode(digest)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_string_table_parses_and_is_script_safe() {
        let parsed: Value =
            serde_json::from_str(I18N_EN_JSON).expect("static/i18n/en.json is valid JSON");
        let lit = i18n_literal();
        assert!(!lit.contains('<') && !lit.contains('>'));
        assert_eq!(serde_json::from_str::<Value>(lit).unwrap(), parsed);
    }

    #[test]
    fn markup_inside_a_string_cannot_close_the_script() {
        let lit = to_script_literal(r#"{"a":"</script>&\u2028"}"#);
        assert_eq!(lit, r#"{"a":"\u003c/script\u003e\u0026\u2028"}"#);
        assert_eq!(
            serde_json::from_str::<Value>(&lit).unwrap()["a"],
            "</script>&\u{2028}"
        );
        assert_eq!(to_script_literal("{not json"), "{}");
    }

    #[test]
    fn a_relay_refusal_names_itself_beside_its_readable_body() {
        let r = refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "host_offline",
            "host offline",
            None,
        );
        assert_eq!(r.headers()[ERROR_CODE_HEADER], "host_offline");
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn a_host_refusal_reaches_the_page_with_its_code_and_wait() {
        let resp = SignalResponse {
            status: 429,
            headers: json!({
                "content-type": "text/plain",
                "x-se-error": "otp_locked",
                "retry-after": "31",
                "x-not-forwarded": "1",
            }),
            body: "too many invalid OTP attempts; try again in 31s".to_string(),
        };
        let out = build_tunnel_response(resp, None);
        assert_eq!(out.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(out.headers()[ERROR_CODE_HEADER], "otp_locked");
        assert_eq!(out.headers()[header::RETRY_AFTER], "31");
        assert!(out.headers().get("x-not-forwarded").is_none());
    }

    #[test]
    fn a_named_session_wins_over_the_cookie_route() {
        let routes = DashMap::new();
        routes.insert(
            "c_1".to_string(),
            ("ABCDEFGHJKLM".to_string(), Instant::now()),
        );
        assert_eq!(
            route_session(&routes, "c_1", "join=ab&sid=MLKJHGFEDCBA").as_deref(),
            Some("MLKJHGFEDCBA")
        );
        // the cookie route covers an older page that names nothing
        assert_eq!(
            route_session(&routes, "c_1", "join=ab").as_deref(),
            Some("ABCDEFGHJKLM")
        );
        // a blocked or new cookie still reaches the session the page names
        assert_eq!(
            route_session(&routes, "c_new", "join=ab&sid=MLKJHGFEDCBA").as_deref(),
            Some("MLKJHGFEDCBA")
        );
        // a malformed id is ignored, not forwarded
        assert_eq!(route_session(&routes, "c_new", "sid=nope").as_deref(), None);
        assert_eq!(
            route_session(&routes, "c_1", "sid=0OIL00000000").as_deref(),
            Some("ABCDEFGHJKLM")
        );
    }

    #[test]
    fn routes_unused_past_their_lifetime_are_swept() {
        // swept as of a moment past the lifetime, so no Instant has to predate the machine's boot
        let routes = DashMap::new();
        let then = Instant::now();
        let now = then + CID_ROUTE_TTL + Duration::from_secs(1);
        routes.insert("fresh".to_string(), ("ABCDEFGHJKLM".to_string(), now));
        routes.insert("old".to_string(), ("ABCDEFGHJKLM".to_string(), then));
        sweep_routes(&routes, now);
        assert!(routes.contains_key("fresh") && !routes.contains_key("old"));
    }

    #[test]
    fn the_rate_limited_address_is_the_one_the_proxy_appended() {
        let peer: SocketAddr = "10.0.0.9:1234".parse().unwrap();
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", "6.6.6.6, 203.0.113.7".parse().unwrap());
        assert_eq!(client_ip(&h, &peer), "203.0.113.7");
        let mut one = HeaderMap::new();
        one.insert("x-forwarded-for", "203.0.113.8".parse().unwrap());
        assert_eq!(client_ip(&one, &peer), "203.0.113.8");
        assert_eq!(client_ip(&HeaderMap::new(), &peer), "10.0.0.9");
    }

    #[test]
    fn a_refusal_says_how_long_to_wait() {
        let l = RateLimiter::new(1, Duration::from_secs(60));
        assert!(l.check("k"));
        assert!(!l.check("k"));
        let wait = l.retry_after("k");
        assert!((59..=60).contains(&wait), "{wait}");
        assert_eq!(l.retry_after("never-seen"), 1);
    }

    #[test]
    fn the_page_is_told_it_is_relayed() {
        let body = tokio::runtime::Runtime::new().unwrap().block_on(async {
            let r = net_config().await;
            axum::body::to_bytes(r.into_body(), 1024).await.unwrap()
        });
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["relayed"], true);
        assert_eq!(v["trickleIce"], false);
    }

    #[test]
    fn the_served_page_has_no_placeholder_left() {
        let page = index_page();
        assert!(!page.contains("__SE_I18N__") && !page.contains("__SAME_DEVICE_FLAG__"));
    }
}
