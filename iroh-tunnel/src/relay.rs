//! `relay`: an Anthropic-compatible API over iroh, backed by this machine's
//! Claude login.
//!
//! The point is to share *only the model*, not the workspace. A friend runs
//! their own `opencode` locally (their builds, their files, their tools) and
//! points its provider at `http://127.0.0.1:4097`, which `delayed connect`
//! tunnels here. Requests are forwarded to Anthropic with this machine's
//! Claude Code OAuth token (or an API key), and nothing is executed locally.
//!
//! This is credential sharing. It spends the host's Claude plan usage, and it
//! may conflict with Anthropic's terms. Prefer an API key for teams.

use std::{
    collections::BTreeSet,
    convert::Infallible,
    env,
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{bail, Context, Result};
use bytes::Bytes;
use futures_util::stream;
use http_body_util::{BodyExt, Full, Limited, StreamBody};
use hyper::{
    body::{Frame, Incoming},
    header::{self, HeaderMap},
    http::request::Builder as RequestBuilder,
    Method, Request, Response, StatusCode,
};
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::{TokioExecutor, TokioIo},
};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use serde_json::{json, Value};
use tokio::{
    net::TcpListener,
    sync::{mpsc, Mutex},
};

use crate::{
    config::{glob, User, Users},
    dashboard,
    gate::{now_ms, Gate, LogEntry, Verdict},
    host::{host_password, parse_version},
    identity::{make_endpoint, ticket_for, token_from, TOKEN_LEN},
    proxy::{full, Body},
};

const MAX_BODY: usize = 16 << 20;
const MARKER: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
const DEFAULT_TOKEN_URL: &str = "https://platform.claude.com/v1/oauth/token";
const DEFAULT_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";

pub(crate) struct RelayOpts {
    pub secret_key: PathBuf,
    pub ticket_out: PathBuf,
    pub users: PathBuf,
    pub log: PathBuf,
    pub state: PathBuf,
    pub listen: Option<SocketAddr>,
    pub dashboard_port: u16,
    pub upstream: String,
    pub credentials: Option<PathBuf>,
}

type Upstream = Client<hyper_rustls::HttpsConnector<HttpConnector>, Full<Bytes>>;
type BoxError = Box<dyn std::error::Error + Send + Sync>;

struct Ctx {
    gate: Arc<Gate>,
    auth: Auth,
    client: Upstream,
    upstream: String,
    agent: String,
}

pub(crate) async fn relay(o: RelayOpts) -> Result<()> {
    let multi = o.users.exists();
    let users = if multi {
        Users::load(&o.users)?
    } else {
        Users::single_admin("owner", &host_password()?)
    };
    let user_count = users.all().count();

    let https = HttpsConnectorBuilder::new()
        .with_native_roots()
        .context("load system TLS roots")?
        .https_or_http()
        .enable_http1()
        .build();
    let client: Upstream = Client::builder(TokioExecutor::new()).build(https);
    let agent = claude_agent();
    let auth = Auth::load(&client, &agent, o.credentials.clone())?;
    let upstream = o.upstream.trim_end_matches('/').to_string();

    let gate = Arc::new(Gate::new(
        users,
        multi.then(|| o.users.clone()),
        o.state.clone(),
        &o.log,
    ));
    let ctx = Arc::new(Ctx {
        gate: gate.clone(),
        auth,
        client,
        upstream,
        agent,
    });

    let ep = Arc::new(make_endpoint(&o.secret_key).await?);
    let ticket = serde_json::to_string(&ticket_for(&ep))?;
    std::fs::write(&o.ticket_out, &ticket)?;

    println!("relay: Anthropic-compatible model API over iroh");
    if ctx.auth.is_oauth() {
        println!(
            "relay: using this machine's Claude Code login. Requests spend this plan's usage.\n\
             relay: sharing a subscription login may conflict with Anthropic's terms."
        );
    } else {
        println!("relay: using ANTHROPIC_API_KEY from the environment");
    }
    println!("ticket file: {}", o.ticket_out.display());
    if multi {
        println!(
            "{user_count} user(s) from {}. Give each person the ticket and their own token; on their machine:\n\
             \x20 delayed connect --secret <their token> --ticket @{} --listen 127.0.0.1:4097\n\
             \x20 opencode   # provider baseURL http://127.0.0.1:4097, apiKey = their token",
            o.users.display(),
            o.ticket_out.display()
        );
    } else {
        println!(
            "single-user mode (no {}). On the other machine:\n\
             \x20 delayed connect --secret <the host secret> --ticket @{} --listen 127.0.0.1:4097\n\
             \x20 opencode   # provider baseURL http://127.0.0.1:4097, apiKey = the host secret\n\n\
             To let other people in with their own limits: delayed add-user NAME",
            o.users.display(),
            o.ticket_out.display()
        );
    }

    let dash = if o.dashboard_port != 0 {
        let addr: SocketAddr = ([127, 0, 0, 1], o.dashboard_port).into();
        println!("\ndashboard (this machine only): http://{addr}");
        Some(tokio::spawn(dashboard::run(addr, gate.clone())))
    } else {
        None
    };
    let local = match o.listen {
        Some(addr) => {
            println!("direct HTTP (no iroh): http://{addr} — requires x-api-key");
            Some(tokio::spawn(local_server(addr, ctx.clone())))
        }
        None => None,
    };
    println!("requests are logged to {}", o.log.display());
    println!("stop: Ctrl-C\n");

    tokio::spawn(tick(gate.clone()));

    let res = tokio::select! {
        r = accept_loop(ep.clone(), ctx.clone()) => r,
        r = async { match local { Some(h) => h.await?, None => std::future::pending().await } } => r.context("local listener"),
        r = async { match dash { Some(h) => h.await?, None => std::future::pending().await } } => r.context("dashboard"),
        _ = tokio::signal::ctrl_c() => {
            println!("\nstopping ...");
            Ok(())
        }
    };
    gate.save_if_dirty();
    let _ = tokio::time::timeout(Duration::from_secs(2), ep.close()).await;
    res
}

// ---------------------------------------------------------------------------
// transports
// ---------------------------------------------------------------------------

async fn accept_loop(ep: Arc<iroh::Endpoint>, ctx: Arc<Ctx>) -> Result<()> {
    while let Some(incoming) = ep.accept().await {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let conn = match incoming.await {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("relay: incoming connection failed: {e}");
                    return;
                }
            };
            while let Ok((send, recv)) = conn.accept_bi().await {
                let ctx = ctx.clone();
                let conn = conn.clone();
                tokio::spawn(async move {
                    if let Err(e) = stream(ctx, conn, send, recv).await {
                        eprintln!("relay stream: {e:#}");
                    }
                });
            }
        });
    }
    Ok(())
}

async fn stream(
    ctx: Arc<Ctx>,
    conn: Connection,
    send: SendStream,
    mut recv: RecvStream,
) -> Result<()> {
    let mut got = [0u8; TOKEN_LEN];
    tokio::time::timeout(Duration::from_secs(10), recv.read_exact(&mut got))
        .await
        .context("timed out waiting for token")??;
    let Some(user) = ctx.gate.user_by_token(&got) else {
        conn.close(2u32.into(), b"unknown token");
        bail!("unknown token from {}", conn.remote_id().fmt_short());
    };
    if ctx.gate.is_blocked(&user) {
        conn.close(3u32.into(), b"blocked by host");
        bail!("blocked user {} tried to connect", user.name);
    }

    let id = ctx.gate.add_conn(&user.name, conn.clone());
    let name = user.name.clone();
    let io = TokioIo::new(tokio::io::join(recv, send));
    let hctx = ctx.clone();
    let svc = hyper::service::service_fn(move |req| handle(hctx.clone(), Some(name.clone()), req));
    let res = hyper::server::conn::http1::Builder::new()
        .serve_connection(io, svc)
        .await;
    ctx.gate.remove_conn(id);
    res.map_err(Into::into)
}

async fn local_server(addr: SocketAddr, ctx: Arc<Ctx>) -> Result<()> {
    let listener = TcpListener::bind(addr).await?;
    loop {
        let (tcp, _) = listener.accept().await?;
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let svc = hyper::service::service_fn(move |req| handle(ctx.clone(), None, req));
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(tcp), svc)
                .await;
        });
    }
}

async fn tick(gate: Arc<Gate>) {
    let mut iv = tokio::time::interval(Duration::from_secs(3));
    loop {
        iv.tick().await;
        gate.reload_if_changed();
        gate.save_if_dirty();
    }
}

// ---------------------------------------------------------------------------
// requests
// ---------------------------------------------------------------------------

async fn handle(
    ctx: Arc<Ctx>,
    name: Option<String>,
    req: Request<Incoming>,
) -> Result<Response<Body>, Infallible> {
    let start = Instant::now();
    let method = req.method().to_string();
    let path = req.uri().path().to_string();
    ctx.gate.reload_if_changed();

    let user = match name {
        Some(n) => ctx.gate.user(&n),
        None => user_from_headers(&ctx.gate, req.headers()),
    };
    let mut entry = LogEntry {
        ts: now_ms(),
        user: user.as_ref().map(|u| u.name.clone()).unwrap_or_default(),
        method,
        path,
        status: 0,
        ms: 0,
        note: None,
        prompt: None,
        session: None,
    };

    let resp = match user {
        None => api_error(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "missing or invalid token",
        ),
        Some(user) if ctx.gate.is_blocked(&user) => {
            ctx.gate.kick(&user.name);
            api_error(StatusCode::FORBIDDEN, "permission_error", "blocked by the host")
        }
        Some(user) => match route(&ctx, &user, req, &mut entry).await {
            Ok(r) => r,
            Err(e) => {
                entry.note = Some(format!("{e:#}"));
                api_error(
                    StatusCode::BAD_GATEWAY,
                    "api_error",
                    &format!("delayed relay: {e:#}"),
                )
            }
        },
    };
    entry.status = resp.status().as_u16();
    entry.ms = start.elapsed().as_millis() as u64;
    ctx.gate.log(entry);
    Ok(resp)
}

async fn route(
    ctx: &Ctx,
    user: &User,
    req: Request<Incoming>,
    entry: &mut LogEntry,
) -> Result<Response<Body>> {
    let raw = req.uri().path().to_string();
    // The Anthropic SDK appends `/messages` to `baseURL`, so accept both
    // `http://host:port` and `http://host:port/v1`.
    let path = raw.strip_prefix("/v1").unwrap_or(&raw);
    let method = req.method().clone();
    match (method, path) {
        (Method::POST, "/messages") => messages(ctx, user, req, entry).await,
        (Method::POST, "/messages/count_tokens") => passthrough(ctx, req).await,
        (Method::GET, "/models") => models(ctx, user).await,
        _ => Ok(api_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            "delayed relay only serves /v1/messages, /v1/messages/count_tokens and /v1/models",
        )),
    }
}

async fn messages(
    ctx: &Ctx,
    user: &User,
    req: Request<Incoming>,
    entry: &mut LogEntry,
) -> Result<Response<Body>> {
    let beta = header_string(req.headers(), "anthropic-beta");
    let version = header_string(req.headers(), "anthropic-version");
    let bytes = match read_body(req.into_body()).await {
        Ok(bytes) => bytes,
        Err(e) => {
            return Ok(api_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_request_error",
                &format!("{e:#}"),
            ))
        }
    };
    let mut body: Value = serde_json::from_slice(&bytes).context("request body is not JSON")?;
    if !body.is_object() {
        return Ok(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "request body must be a JSON object",
        ));
    }

    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if model.is_empty() {
        return Ok(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "missing model",
        ));
    }
    if !model_allowed(user, &model) {
        return Ok(api_error(
            StatusCode::FORBIDDEN,
            "permission_error",
            &format!("{model} is not allowed for you"),
        ));
    }
    if let Verdict::Deny(why) = ctx.gate.admit_prompt(user) {
        return Ok(api_error(StatusCode::TOO_MANY_REQUESTS, "rate_limit_error", &why));
    }

    if ctx.auth.is_oauth() {
        inject_marker(&mut body)?;
    }
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    entry.note = Some(format!("model={model}{}", if stream { " stream" } else { "" }));

    let out = Bytes::from(serde_json::to_vec(&body)?);
    let resp = send(ctx, "/v1/messages", out, stream, beta.as_deref(), version.as_deref()).await?;
    let status = resp.status();
    let headers = resp.headers().clone();
    if !status.is_success() {
        let bytes = resp.into_body().collect().await?.to_bytes();
        return Ok(copy_headers(Response::builder().status(status), &headers)
            .body(full(bytes))
            .unwrap());
    }

    let sse = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"));

    let builder = copy_headers(Response::builder().status(status), &headers);
    if sse {
        let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, BoxError>>(8);
        let gate = ctx.gate.clone();
        let owner = user.name.clone();
        let name = model.clone();
        tokio::spawn(async move {
            let mut scan = Scan::default();
            let mut body = resp.into_body();
            while let Some(frame) = body.frame().await {
                match frame {
                    Ok(frame) => {
                        if let Some(data) = frame.data_ref() {
                            scan.feed(data);
                        }
                        if tx.send(Ok(frame)).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(Box::new(e) as BoxError)).await;
                        break;
                    }
                }
            }
            let tokens = scan.tokens();
            gate.charge(&owner, tokens, 0.0);
            gate.log(LogEntry {
                ts: now_ms(),
                user: owner,
                method: "STREAM".into(),
                path: "/v1/messages".into(),
                status: 200,
                ms: 0,
                note: Some(format!("done model={name} tokens={tokens}")),
                prompt: None,
                session: None,
            });
        });
        let body = stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        });
        Ok(builder
            .body(BodyExt::boxed(StreamBody::new(body)))
            .unwrap())
    } else {
        let bytes = resp.into_body().collect().await?.to_bytes();
        let tokens = json_tokens(&bytes);
        ctx.gate.charge(&user.name, tokens, 0.0);
        Ok(builder.body(full(bytes)).unwrap())
    }
}

async fn passthrough(ctx: &Ctx, req: Request<Incoming>) -> Result<Response<Body>> {
    let beta = header_string(req.headers(), "anthropic-beta");
    let version = header_string(req.headers(), "anthropic-version");
    let bytes = match read_body(req.into_body()).await {
        Ok(bytes) => bytes,
        Err(e) => {
            return Ok(api_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_request_error",
                &format!("{e:#}"),
            ))
        }
    };
    let resp = send(
        ctx,
        "/v1/messages/count_tokens",
        bytes,
        false,
        beta.as_deref(),
        version.as_deref(),
    )
    .await?;
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await?.to_bytes();
    Ok(copy_headers(Response::builder().status(status), &headers)
        .body(full(bytes))
        .unwrap())
}

async fn models(ctx: &Ctx, user: &User) -> Result<Response<Body>> {
    let resp = send(ctx, "/v1/models", Bytes::new(), false, None, None).await?;
    let status = resp.status();
    let bytes = resp.into_body().collect().await?.to_bytes();
    if !status.is_success() {
        return Ok(Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, "application/json")
            .body(full(bytes))
            .unwrap());
    }
    let mut v: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({"data": []}));
    if let Some(data) = v.get_mut("data").and_then(Value::as_array_mut) {
        data.retain(|m| {
            let id = m.get("id").and_then(Value::as_str).unwrap_or_default();
            model_allowed(user, id)
        });
    }
    v["has_more"] = json!(false);
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json")
        .body(full(serde_json::to_vec(&v)?))
        .unwrap())
}

// ---------------------------------------------------------------------------
// upstream request
// ---------------------------------------------------------------------------

async fn send(
    ctx: &Ctx,
    path: &str,
    body: Bytes,
    stream: bool,
    beta: Option<&str>,
    version: Option<&str>,
) -> Result<Response<Incoming>> {
    let mut force = false;
    loop {
        let token = ctx.auth.token(force).await?;
        let mut rb = Request::builder()
            .method(if body.is_empty() && path == "/v1/models" {
                Method::GET
            } else {
                Method::POST
            })
            .uri(format!("{}{path}", ctx.upstream))
            .header(header::ACCEPT, if stream { "text/event-stream" } else { "application/json" })
            .header("anthropic-version", version.unwrap_or("2023-06-01"));
        if !body.is_empty() || path != "/v1/models" {
            rb = rb.header(header::CONTENT_TYPE, "application/json");
        }
        rb = apply_auth(rb, ctx, &token, beta);
        let resp = ctx.client.request(rb.body(Full::new(body.clone()))?).await?;
        if resp.status() == StatusCode::UNAUTHORIZED && ctx.auth.is_oauth() && !force {
            force = true;
            continue;
        }
        return Ok(resp);
    }
}

fn apply_auth<'a>(
    rb: RequestBuilder,
    ctx: &'a Ctx,
    token: &'a Token,
    beta: Option<&'a str>,
) -> RequestBuilder {
    match token {
        Token::Key(key) => {
            let rb = rb.header("x-api-key", key);
            match beta {
                Some(b) => rb.header("anthropic-beta", b),
                None => rb,
            }
        }
        Token::Oauth(access) => rb
            .header(header::AUTHORIZATION, format!("Bearer {access}"))
            .header(header::USER_AGENT, ctx.agent.clone())
            .header("x-app", "cli")
            .header("anthropic-beta", merge_betas(beta)),
    }
}

fn merge_betas(client: Option<&str>) -> String {
    let mut set = BTreeSet::new();
    for part in client.unwrap_or_default().split(',') {
        let part = part.trim();
        if !part.is_empty() {
            set.insert(part.to_string());
        }
    }
    set.insert("claude-code-20250219".into());
    set.insert("oauth-2025-04-20".into());
    set.into_iter().collect::<Vec<_>>().join(",")
}

fn copy_headers(
    mut rb: hyper::http::response::Builder,
    src: &HeaderMap,
) -> hyper::http::response::Builder {
    for (name, value) in src {
        if matches!(
            name.as_str(),
            "content-length"
                | "transfer-encoding"
                | "connection"
                | "keep-alive"
                | "proxy-authenticate"
                | "proxy-authorization"
                | "te"
                | "trailer"
                | "upgrade"
        ) {
            continue;
        }
        rb = rb.header(name, value);
    }
    rb
}

async fn read_body(body: Incoming) -> Result<Bytes> {
    Limited::new(body, MAX_BODY)
        .collect()
        .await
        .map(|c| c.to_bytes())
        .map_err(|e| anyhow::anyhow!("request body too large or unreadable: {e}"))
}

fn header_string(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

fn user_from_headers(gate: &Gate, headers: &HeaderMap) -> Option<User> {
    let token = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("Bearer "))
                .map(str::to_string)
        })?;
    gate.user_by_token(&token_from(&token))
}

// ---------------------------------------------------------------------------
// model + system helpers
// ---------------------------------------------------------------------------

fn model_allowed(user: &User, model: &str) -> bool {
    if user.admin || user.models.is_empty() {
        return true;
    }
    user.models.iter().any(|pattern| {
        // Anthropic model IDs do not contain `/`, so accept either the bare ID
        // (`claude-*`) or a provider-qualified one (`delayed/claude-*`).
        let pattern = pattern.split_once('/').map(|(_, rest)| rest).unwrap_or(pattern);
        glob(pattern, model)
    })
}

fn inject_marker(body: &mut Value) -> Result<()> {
    let marker = json!({"type": "text", "text": MARKER});
    match body.get("system").cloned() {
        None | Some(Value::Null) => body["system"] = json!([marker]),
        Some(Value::String(system)) => {
            body["system"] = json!([marker, {"type": "text", "text": system}])
        }
        Some(Value::Array(mut blocks)) => {
            let already = blocks
                .first()
                .and_then(|b| b.get("text"))
                .and_then(Value::as_str)
                == Some(MARKER);
            if !already {
                blocks.insert(0, marker);
            }
            body["system"] = Value::Array(blocks);
        }
        Some(_) => bail!("system must be a string or an array of blocks"),
    }
    Ok(())
}

fn api_error(status: StatusCode, kind: &str, message: &str) -> Response<Body> {
    let body = json!({
        "type": "error",
        "error": { "type": kind, "message": message }
    })
    .to_string();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(full(body))
        .unwrap()
}

// ---------------------------------------------------------------------------
// Claude login
// ---------------------------------------------------------------------------

enum Auth {
    Key(String),
    Oauth(Credentials),
    StaticOauth(String),
}

impl Auth {
    fn load(client: &Upstream, agent: &str, explicit: Option<PathBuf>) -> Result<Self> {
        if let Ok(key) = env::var("ANTHROPIC_API_KEY") {
            if !key.is_empty() {
                return Ok(Auth::Key(key));
            }
        }
        if let Ok(token) = env::var("CLAUDE_CODE_OAUTH_TOKEN") {
            if !token.is_empty() {
                return Ok(Auth::StaticOauth(token));
            }
        }
        let path = explicit.unwrap_or_else(credentials_path);
        let creds = Credentials::load(path, client.clone(), agent.to_string())?;
        Ok(Auth::Oauth(creds))
    }

    fn is_oauth(&self) -> bool {
        !matches!(self, Auth::Key(_))
    }

    async fn token(&self, force: bool) -> Result<Token> {
        match self {
            Auth::Key(key) => Ok(Token::Key(key.clone())),
            Auth::StaticOauth(token) => Ok(Token::Oauth(token.clone())),
            Auth::Oauth(creds) => Ok(Token::Oauth(creds.access(force).await?)),
        }
    }
}

enum Token {
    Key(String),
    Oauth(String),
}

struct Credentials {
    path: PathBuf,
    state: Mutex<OauthState>,
    client: Upstream,
    agent: String,
    token_url: String,
    client_id: String,
}

struct OauthState {
    access: String,
    refresh: String,
    expires_ms: u64,
}

impl Credentials {
    fn load(path: PathBuf, client: Upstream, agent: String) -> Result<Self> {
        let raw = std::fs::read_to_string(&path).with_context(|| {
            format!(
                "read {} (run `claude auth login` on this machine, or set ANTHROPIC_API_KEY)",
                path.display()
            )
        })?;
        let root: Value = serde_json::from_str(&raw).context("parse Claude credentials")?;
        let oauth = root
            .get("claudeAiOauth")
            .context("Claude credentials have no claudeAiOauth section")?;
        let access = oauth
            .get("accessToken")
            .and_then(Value::as_str)
            .context("missing accessToken")?
            .to_string();
        let refresh = oauth
            .get("refreshToken")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let expires_ms = oauth
            .get("expiresAt")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Ok(Credentials {
            path,
            state: Mutex::new(OauthState {
                access,
                refresh,
                expires_ms,
            }),
            client,
            agent,
            token_url: env::var("DELAYED_OAUTH_TOKEN_URL")
                .unwrap_or_else(|_| DEFAULT_TOKEN_URL.into()),
            client_id: env::var("DELAYED_OAUTH_CLIENT_ID")
                .unwrap_or_else(|_| DEFAULT_CLIENT_ID.into()),
        })
    }

    async fn access(&self, force: bool) -> Result<String> {
        let mut st = self.state.lock().await;
        if !force && st.expires_ms > now_ms() + 120_000 {
            return Ok(st.access.clone());
        }
        if st.refresh.is_empty() {
            bail!("Claude login has no refresh token; run `claude auth login` again");
        }
        let (access, refresh, expires_in) = self.refresh(&st.refresh).await?;
        st.access = access.clone();
        if let Some(refresh) = refresh {
            st.refresh = refresh;
        }
        st.expires_ms = now_ms() + expires_in.saturating_mul(1000);
        if let Err(e) = self.persist(&st) {
            eprintln!("relay: could not save refreshed Claude credentials: {e:#}");
        }
        Ok(access)
    }

    async fn refresh(&self, refresh: &str) -> Result<(String, Option<String>, u64)> {
        let body = json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh,
            "client_id": self.client_id,
        })
        .to_string();
        let req = Request::post(&self.token_url)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json")
            .header(header::USER_AGENT, self.agent.clone())
            .body(Full::new(Bytes::from(body)))?;
        let resp = self.client.request(req).await.context("refresh Claude login")?;
        let status = resp.status();
        let bytes = resp.into_body().collect().await?.to_bytes();
        if !status.is_success() {
            let detail = String::from_utf8_lossy(&bytes);
            bail!("Claude login refresh failed ({status}): {}", detail.trim());
        }
        let v: Value = serde_json::from_slice(&bytes).context("parse refresh response")?;
        let access = v
            .get("access_token")
            .and_then(Value::as_str)
            .context("refresh response has no access_token")?
            .to_string();
        let refresh = v
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::to_string);
        let expires_in = v.get("expires_in").and_then(Value::as_u64).unwrap_or(3600);
        Ok((access, refresh, expires_in))
    }

    fn persist(&self, st: &OauthState) -> Result<()> {
        let raw = std::fs::read_to_string(&self.path)?;
        let mut root: Value = serde_json::from_str(&raw)?;
        let oauth = root
            .get_mut("claudeAiOauth")
            .context("Claude credentials have no claudeAiOauth section")?;
        oauth["accessToken"] = json!(st.access);
        oauth["refreshToken"] = json!(st.refresh);
        oauth["expiresAt"] = json!(st.expires_ms);
        let tmp = self.path.with_extension("json.tmp");
        crate::identity::write_private(&tmp, &serde_json::to_string_pretty(&root)?)?;
        std::fs::rename(&tmp, &self.path).with_context(|| format!("replace {}", self.path.display()))
    }
}

fn credentials_path() -> PathBuf {
    if let Some(dir) = env::var_os("CLAUDE_CONFIG_DIR") {
        return PathBuf::from(dir).join(".credentials.json");
    }
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".claude").join(".credentials.json")
}

fn claude_agent() -> String {
    let bin = env::var("OPENCODE_CLAUDE_PATH").unwrap_or_else(|_| "claude".into());
    let version = std::process::Command::new(bin)
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| parse_version(&String::from_utf8_lossy(&o.stdout)))
        .map(|(a, b, c)| format!("{a}.{b}.{c}"))
        .unwrap_or_else(|| "2.1.248".into());
    format!("claude-cli/{version} (external, cli)")
}

// ---------------------------------------------------------------------------
// usage from Anthropic responses
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Scan {
    buf: Vec<u8>,
    input: u64,
    output: u64,
    cache_creation: u64,
    cache_read: u64,
}

impl Scan {
    fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&line);
            let Some(data) = line.trim().strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(data) {
                match v.get("type").and_then(Value::as_str) {
                    Some("message_start") => {
                        if let Some(usage) = v.pointer("/message/usage") {
                            self.absorb(usage);
                        }
                    }
                    Some("message_delta") => {
                        if let Some(usage) = v.get("usage") {
                            self.absorb(usage);
                        }
                    }
                    _ => {}
                }
            }
        }
        if self.buf.len() > (1 << 20) {
            self.buf.clear();
        }
    }

    fn absorb(&mut self, usage: &Value) {
        let get = |k: &str| usage.get(k).and_then(Value::as_u64).unwrap_or(0);
        self.input = self.input.max(get("input_tokens"));
        self.output = self.output.max(get("output_tokens"));
        self.cache_creation = self.cache_creation.max(get("cache_creation_input_tokens"));
        self.cache_read = self.cache_read.max(get("cache_read_input_tokens"));
    }

    fn tokens(&self) -> u64 {
        self.input + self.output + self.cache_creation + self.cache_read
    }
}

fn json_tokens(bytes: &[u8]) -> u64 {
    let Ok(v) = serde_json::from_slice::<Value>(bytes) else {
        return 0;
    };
    let Some(usage) = v.get("usage") else {
        return 0;
    };
    let get = |k: &str| usage.get(k).and_then(Value::as_u64).unwrap_or(0);
    get("input_tokens")
        + get("output_tokens")
        + get("cache_creation_input_tokens")
        + get("cache_read_input_tokens")
}

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_is_prepended() {
        let mut v = json!({"messages": []});
        inject_marker(&mut v).unwrap();
        assert_eq!(v["system"][0]["text"], MARKER);

        let mut v = json!({"system": "be brief"});
        inject_marker(&mut v).unwrap();
        assert_eq!(v["system"][0]["text"], MARKER);
        assert_eq!(v["system"][1]["text"], "be brief");

        let mut v = json!({"system": [{"type": "text", "text": "x"}]});
        inject_marker(&mut v).unwrap();
        assert_eq!(v["system"][0]["text"], MARKER);
        assert_eq!(v["system"][1]["text"], "x");
    }

    #[test]
    fn marker_is_not_duplicated() {
        let mut v = json!({"system": [{"type": "text", "text": MARKER}]});
        inject_marker(&mut v).unwrap();
        assert_eq!(v["system"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn betas_are_merged() {
        assert_eq!(
            merge_betas(Some("foo, oauth-2025-04-20")),
            "claude-code-20250219,foo,oauth-2025-04-20"
        );
        assert_eq!(
            merge_betas(None),
            "claude-code-20250219,oauth-2025-04-20"
        );
    }

    #[test]
    fn scans_stream_usage() {
        let mut s = Scan::default();
        s.feed(b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":5}}}\n\n");
        s.feed(b"event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":7}}\n\n");
        assert_eq!(s.tokens(), 22);
    }

    #[test]
    fn scans_json_usage() {
        let bytes = br#"{"usage":{"input_tokens":3,"output_tokens":4,"cache_creation_input_tokens":2,"cache_read_input_tokens":1}}"#;
        assert_eq!(json_tokens(bytes), 10);
    }

    #[test]
    fn model_patterns_match() {
        let mut u: User = serde_json::from_value(json!({"name": "a", "token": "0123456789abcdef"})).unwrap();
        u.models = vec!["claude-*".into()];
        assert!(model_allowed(&u, "claude-sonnet-5"));
        assert!(!model_allowed(&u, "gpt-5"));
        u.models = vec!["delayed/claude-*".into()];
        assert!(model_allowed(&u, "claude-opus-5"));
    }
}
