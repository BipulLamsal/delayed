//! The host's gateway: every iroh stream carries HTTP for one user. Each request
//! is checked against that user's rules, rewritten where needed, forwarded to
//! OpenCode with the host's own credentials, and logged.

use std::{convert::Infallible, sync::Arc, time::Duration, time::Instant};

use anyhow::{bail, Context, Result};
use bytes::{Bytes, BytesMut};
use http_body_util::{combinators::BoxBody, BodyExt, Empty, Full, StreamBody};
use hyper::{
    body::{Frame, Incoming},
    header::{self, HeaderValue},
    Method, Request, Response, StatusCode,
};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::{TokioExecutor, TokioIo},
};
use iroh::{endpoint::Connection, Endpoint};
use serde_json::{json, Value};

use crate::{
    config::User,
    gate::{now_ms, Gate, LogEntry, Verdict},
    identity::TOKEN_LEN,
};

type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub(crate) type Body = BoxBody<Bytes, BoxError>;

const MAX_BODY: usize = 16 << 20;

pub(crate) struct Upstream {
    client: Client<HttpConnector, Body>,
    base: String,
    auth: HeaderValue,
}

impl Upstream {
    pub fn new(port: u16, password: &str) -> Self {
        let auth = format!("Basic {}", base64(format!("opencode:{password}").as_bytes()));
        Upstream {
            client: Client::builder(TokioExecutor::new()).build_http(),
            base: format!("http://127.0.0.1:{port}"),
            auth: HeaderValue::from_str(&auth).expect("ascii"),
        }
    }

    async fn get_json(&self, path_and_query: &str) -> Result<Value> {
        let req = Request::get(format!("{}{path_and_query}", self.base))
            .header(header::AUTHORIZATION, self.auth.clone())
            .body(empty())?;
        let resp = self.client.request(req).await?;
        let status = resp.status();
        let bytes = resp.into_body().collect().await?.to_bytes();
        if !status.is_success() {
            bail!("GET {path_and_query}: {status}");
        }
        Ok(serde_json::from_slice(&bytes)?)
    }
}

pub(crate) struct Ctx {
    pub gate: Arc<Gate>,
    pub up: Upstream,
}

// ---------------------------------------------------------------------------
// accept loop
// ---------------------------------------------------------------------------

pub(crate) async fn run(ep: Arc<Endpoint>, ctx: Arc<Ctx>) -> Result<()> {
    while let Some(incoming) = ep.accept().await {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let conn = match incoming.await {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("incoming connection failed: {e}");
                    return;
                }
            };
            while let Ok((send, recv)) = conn.accept_bi().await {
                let ctx = ctx.clone();
                let conn = conn.clone();
                tokio::spawn(async move {
                    if let Err(e) = stream(ctx, conn, send, recv).await {
                        eprintln!("stream: {e:#}");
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
    send: iroh::endpoint::SendStream,
    mut recv: iroh::endpoint::RecvStream,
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

    let gate = ctx.gate.clone();
    let id = gate.add_conn(&user.name, conn.clone());
    let name = user.name.clone();
    let io = TokioIo::new(tokio::io::join(recv, send));
    let svc = hyper::service::service_fn(move |req| handle(ctx.clone(), name.clone(), req));
    let res = hyper::server::conn::http1::Builder::new()
        .serve_connection(io, svc)
        .with_upgrades()
        .await;
    gate.remove_conn(id);
    res.map_err(Into::into)
}

// ---------------------------------------------------------------------------
// one request
// ---------------------------------------------------------------------------

async fn handle(ctx: Arc<Ctx>, name: String, req: Request<Incoming>) -> Result<Response<Body>, Infallible> {
    let start = Instant::now();
    let mut entry = LogEntry {
        ts: now_ms(),
        user: name.clone(),
        method: req.method().to_string(),
        path: req.uri().path().to_string(),
        status: 0,
        ms: 0,
        note: None,
        prompt: None,
        session: session_id_in(req.uri().path()).map(str::to_string),
    };
    let is_get = req.method() == Method::GET;
    let resp = match route(&ctx, &name, req, &mut entry).await {
        Ok(r) => r,
        Err(e) => {
            entry.note = Some(format!("{e:#}"));
            error(StatusCode::BAD_GATEWAY, &format!("delayed: {e:#}"))
        }
    };
    entry.status = resp.status().as_u16();
    entry.ms = start.elapsed().as_millis() as u64;
    // Reads are frequent and dull; keep writes, prompts, refusals and errors.
    if !is_get || entry.status >= 400 || entry.note.is_some() {
        ctx.gate.log(entry);
    }
    Ok(resp)
}

async fn route(ctx: &Ctx, name: &str, mut req: Request<Incoming>, entry: &mut LogEntry) -> Result<Response<Body>> {
    let gate = &ctx.gate;
    let Some(user) = gate.user(name) else {
        return Ok(deny(entry, StatusCode::FORBIDDEN, "you were removed by the host"));
    };
    if gate.is_blocked(&user) {
        gate.kick(name);
        return Ok(deny(entry, StatusCode::FORBIDDEN, "blocked by the host"));
    }

    let method = req.method().clone();
    let path = req.uri().path().to_string();

    if !user.admin {
        if let Some(why) = forbidden(gate, &user, &method, &path) {
            return Ok(deny(entry, StatusCode::FORBIDDEN, &why));
        }
    }

    // Upgrades (terminal websockets) are passed through as-is once allowed.
    if req.headers().contains_key(header::UPGRADE) {
        return upgrade(ctx, &user, req).await;
    }

    let kind = Kind::of(&method, &path);

    // Bodies we need to read or change.
    let mut body_json: Option<Value> = None;
    if !user.admin || matches!(kind, Kind::Prompt) {
        if matches!(kind, Kind::CreateSession | Kind::SetModel | Kind::PatchSession | Kind::Prompt) {
            let bytes = read_body(req.body_mut()).await?;
            body_json = Some(if bytes.is_empty() {
                json!({})
            } else {
                serde_json::from_slice(&bytes).context("request body is not JSON")?
            });
        }
    }

    if let Some(v) = body_json.as_mut() {
        if let Err(why) = shape_body(&user, kind, v) {
            return Ok(deny(entry, StatusCode::FORBIDDEN, &why));
        }
        if let Kind::Prompt = kind {
            entry.prompt = v
                .get("text")
                .or_else(|| v.get("command"))
                .or_else(|| v.get("prompt"))
                .and_then(Value::as_str)
                .map(|t| t.chars().take(2000).collect());
        }
        if let Kind::CreateSession | Kind::SetModel = kind {
            if let Some(m) = v.get("model").filter(|m| m.is_object()) {
                entry.note = Some(format!("model {}", model_label(m)));
            }
        }
    }

    if let Kind::Prompt = kind {
        if let Verdict::Deny(why) = gate.admit_prompt(&user) {
            return Ok(deny(entry, StatusCode::TOO_MANY_REQUESTS, &why));
        }
    }

    // Build the upstream request.
    let query = req.uri().query().map(str::to_string);
    let query = match (&user.workdir, user.admin) {
        (Some(dir), false) => Some(jail_query(query.as_deref(), &dir.to_string_lossy())),
        _ => query,
    };
    let uri = match &query {
        Some(q) if !q.is_empty() => format!("{}{path}?{q}", ctx.up.base),
        _ => format!("{}{path}", ctx.up.base),
    };
    let (parts, incoming) = req.into_parts();
    let mut up = Request::builder().method(parts.method).uri(uri);
    for (k, val) in parts.headers.iter() {
        if k == header::HOST || k == header::AUTHORIZATION || k == header::CONTENT_LENGTH {
            continue;
        }
        up = up.header(k, val);
    }
    up = up.header(header::AUTHORIZATION, ctx.up.auth.clone());
    let up = match body_json {
        Some(v) => {
            let bytes = serde_json::to_vec(&v)?;
            up.header(header::CONTENT_LENGTH, bytes.len()).body(full(bytes))?
        }
        None => {
            if let Some(len) = parts.headers.get(header::CONTENT_LENGTH) {
                up = up.header(header::CONTENT_LENGTH, len);
            }
            up.body(incoming.map_err(Into::into).boxed())?
        }
    };

    let resp = ctx.up.client.request(up).await.context("OpenCode did not answer")?;
    let ok = resp.status().is_success();

    match kind {
        Kind::CreateSession | Kind::Fork if ok => {
            let (parts, body) = resp.into_parts();
            let bytes = collect_limited(body).await?;
            if let Some(id) = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|v| v.pointer("/data/id").and_then(Value::as_str).map(str::to_string))
            {
                gate.set_owner(&id, &user.name);
                entry.session = Some(id);
            }
            Ok(Response::from_parts(parts, full(bytes)))
        }
        Kind::List if ok && !user.admin => {
            let (mut parts, body) = resp.into_parts();
            let bytes = collect_limited(body).await?;
            let out = match serde_json::from_slice::<Value>(&bytes) {
                Ok(mut v) => {
                    filter_list(gate, &user.name, &mut v);
                    Bytes::from(serde_json::to_vec(&v)?)
                }
                Err(_) => bytes,
            };
            parts.headers.remove(header::CONTENT_LENGTH);
            Ok(Response::from_parts(parts, full(out)))
        }
        Kind::Events if ok && !user.admin => {
            let (parts, body) = resp.into_parts();
            Ok(Response::from_parts(parts, filter_events(body, ctx.gate.clone(), user.name.clone())))
        }
        _ => {
            let (parts, body) = resp.into_parts();
            Ok(Response::from_parts(parts, body.map_err(Into::into).boxed()))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    CreateSession,
    Fork,
    SetModel,
    PatchSession,
    Prompt,
    List,
    Events,
    Other,
}

impl Kind {
    fn of(method: &Method, path: &str) -> Kind {
        let sid = session_id_in(path).is_some();
        match (method, path) {
            (&Method::POST, "/api/session") => Kind::CreateSession,
            (&Method::GET, "/api/event") => Kind::Events,
            (
                &Method::GET,
                "/api/session" | "/api/session/active" | "/api/permission/request" | "/api/form" | "/api/shell",
            ) => Kind::List,
            (&Method::POST, p) if sid && p.ends_with("/fork") => Kind::Fork,
            (&Method::POST, p) if sid && p.ends_with("/model") => Kind::SetModel,
            (&Method::PATCH, p) if sid && p.matches('/').count() == 3 => Kind::PatchSession,
            (&Method::POST, p)
                if sid
                    && ["/prompt", "/command", "/shell", "/generate", "/skill"]
                        .iter()
                        .any(|s| p.ends_with(s)) =>
            {
                Kind::Prompt
            }
            _ => Kind::Other,
        }
    }
}

/// `/api/session/ses_…[/…]` or `/api/experimental/session/ses_…[/…]`.
pub(crate) fn session_id_in(path: &str) -> Option<&str> {
    let rest = path
        .strip_prefix("/api/session/")
        .or_else(|| path.strip_prefix("/api/experimental/session/"))?;
    let id = rest.split('/').next()?;
    id.starts_with("ses").then_some(id)
}

/// Routes a non-admin user may never use, or may use only with a flag.
fn forbidden(gate: &Gate, user: &User, method: &Method, path: &str) -> Option<String> {
    const HOST_ONLY: &[&str] = &[
        "/api/credential",
        "/api/pair",
        "/auth/",
        "/api/config",
        "/api/experimental/config",
        "/api/experimental/integration",
        "/api/experimental/mcp",
        "/api/plugin/update",
        "/api/location/reload",
        "/api/debug",
        "/api/rpc/",
        "/api/experimental/persistent-pty",
        "/api/experimental/session/import",
        "/api/experimental/session/stats",
        "/api/experimental/migration",
        "/api/experimental/generate",
        "/api/experimental/voice",
        "/api/websearch",
        "/doc",
        "/openapi.json",
    ];
    if HOST_ONLY.iter().any(|p| path.starts_with(p))
        || (path.starts_with("/api/integration/") && path.contains("/connect"))
    {
        return Some(format!("{method} {path} is for the host only"));
    }
    let shell_route = path.starts_with("/api/shell")
        || path.starts_with("/api/pty")
        || path.contains("/terminal")
        || (session_id_in(path).is_some() && path.ends_with("/shell"));
    if shell_route && !user.shell {
        return Some("shell and terminal access is off for you".into());
    }
    let file_route = path.starts_with("/api/fs/") || path.starts_with("/api/experimental/fs/");
    if file_route && !user.files {
        return Some("direct file access is off for you".into());
    }
    if let Some(id) = session_id_in(path) {
        if !gate.owns(&user.name, id) {
            return Some("not your session".into());
        }
    }
    None
}

/// Check and adjust a request body for a non-admin user.
fn shape_body(user: &User, kind: Kind, v: &mut Value) -> std::result::Result<(), String> {
    if user.admin {
        return Ok(());
    }
    let obj = v.as_object_mut().ok_or("request body must be a JSON object")?;
    match kind {
        Kind::CreateSession => {
            match obj.get("model").filter(|m| m.is_object()) {
                Some(m) => check_model(user, m)?,
                None => {
                    if let Some(m) = default_model(user) {
                        obj.insert("model".into(), m);
                    } else if !user.models.is_empty() {
                        return Err(format!(
                            "choose a model; allowed: {}",
                            user.models.join(", ")
                        ));
                    }
                }
            }
            if let Some(dir) = &user.workdir {
                obj.insert("location".into(), json!({ "directory": dir }));
            }
            if !user.permissions.is_empty() {
                obj.insert("permissions".into(), Value::Array(user.permissions.clone()));
            }
        }
        Kind::SetModel => {
            let m = obj.get("model").ok_or("missing model")?;
            check_model(user, m)?;
        }
        Kind::PatchSession => {
            if !user.permissions.is_empty() {
                obj.remove("permissions");
            }
        }
        _ => {}
    }
    Ok(())
}

fn check_model(user: &User, m: &Value) -> std::result::Result<(), String> {
    let provider = m.get("providerID").and_then(Value::as_str).unwrap_or("");
    let id = m.get("id").and_then(Value::as_str).unwrap_or("");
    let variant = m.get("variant").and_then(Value::as_str);
    if !user.model_allowed(provider, id) {
        return Err(format!(
            "model {provider}/{id} is not allowed for you; allowed: {}",
            user.models.join(", ")
        ));
    }
    if !user.variant_allowed(variant) {
        return Err(format!(
            "effort `{}` is not allowed for you; allowed: {}",
            variant.unwrap_or("default"),
            user.variants.join(", ")
        ));
    }
    Ok(())
}

/// `default_model`, else the first exact entry of `models`, as a Model.Ref.
fn default_model(user: &User) -> Option<Value> {
    let pick = user
        .default_model
        .clone()
        .or_else(|| user.models.iter().find(|m| !m.contains('*')).cloned())?;
    let (provider, id) = pick.split_once('/')?;
    let mut m = json!({ "providerID": provider, "id": id });
    if let Some(v) = user.variants.iter().find(|v| !v.contains('*')) {
        m["variant"] = json!(v);
    }
    Some(m)
}

fn model_label(m: &Value) -> String {
    let p = m.get("providerID").and_then(Value::as_str).unwrap_or("?");
    let id = m.get("id").and_then(Value::as_str).unwrap_or("?");
    match m.get("variant").and_then(Value::as_str) {
        Some(v) => format!("{p}/{id} ({v})"),
        None => format!("{p}/{id}"),
    }
}

/// Replace any `location…` query parameters with the user's directory.
fn jail_query(query: Option<&str>, dir: &str) -> String {
    let mut parts: Vec<String> = query
        .unwrap_or("")
        .split('&')
        .filter(|kv| !kv.is_empty())
        .filter(|kv| {
            let k = kv.split('=').next().unwrap_or("");
            !(k.starts_with("location") || k.to_ascii_lowercase().starts_with("location%5b"))
        })
        .map(str::to_string)
        .collect();
    parts.push(format!("location%5Bdirectory%5D={}", percent_encode(dir)));
    parts.join("&")
}

/// Keep only list items that belong to the user's sessions.
fn filter_list(gate: &Gate, user: &str, v: &mut Value) {
    let keep = |item: &Value| -> bool {
        let sid = item
            .get("sessionID")
            .and_then(Value::as_str)
            .or_else(|| item.get("id").and_then(Value::as_str).filter(|s| s.starts_with("ses")));
        match sid {
            Some(s) => gate.owns(user, s),
            None => true,
        }
    };
    let arr = match v.get_mut("data") {
        Some(Value::Array(a)) => Some(a),
        Some(Value::Object(o)) => o.get_mut("items").and_then(Value::as_array_mut),
        _ => None,
    };
    if let Some(a) = arr {
        a.retain(keep);
    }
}

/// The session an event is about, if any.
pub(crate) fn event_session(ev: &Value) -> Option<&str> {
    ev.pointer("/data/sessionID")
        .and_then(Value::as_str)
        .or_else(|| ev.pointer("/data/info/sessionID").and_then(Value::as_str))
        .or_else(|| {
            ev.pointer("/durable/aggregateID")
                .and_then(Value::as_str)
                .filter(|s| s.starts_with("ses"))
        })
}

/// Stream server-sent events, dropping those about other people's sessions.
fn filter_events(body: Incoming, gate: Arc<Gate>, user: String) -> Body {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Frame<Bytes>, BoxError>>(64);
    tokio::spawn(async move {
        let mut body = body;
        let mut buf = BytesMut::new();
        while let Some(frame) = body.frame().await {
            let frame = match frame {
                Ok(f) => f,
                Err(e) => {
                    let _ = tx.send(Err(e.into())).await;
                    return;
                }
            };
            let Ok(data) = frame.into_data() else { continue };
            buf.extend_from_slice(&data);
            while let Some(end) = find(&buf, b"\n\n") {
                let block = buf.split_to(end + 2).freeze();
                if event_visible(&gate, &user, &block) && tx.send(Ok(Frame::data(block))).await.is_err() {
                    return;
                }
            }
        }
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|x| (x, rx)) });
    StreamBody::new(stream).boxed()
}

fn event_visible(gate: &Gate, user: &str, block: &[u8]) -> bool {
    let text = String::from_utf8_lossy(block);
    for line in text.lines() {
        if let Some(data) = line.strip_prefix("data:") {
            if let Ok(ev) = serde_json::from_str::<Value>(data.trim_start()) {
                if let Some(sid) = event_session(&ev) {
                    return gate.owns(user, sid);
                }
            }
        }
    }
    true
}

async fn upgrade(ctx: &Ctx, user: &User, mut req: Request<Incoming>) -> Result<Response<Body>> {
    let down = hyper::upgrade::on(&mut req);
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(str::to_string);
    let query = match (&user.workdir, user.admin) {
        (Some(dir), false) => Some(jail_query(query.as_deref(), &dir.to_string_lossy())),
        _ => query,
    };
    let uri = match query {
        Some(q) => format!("{}{path}?{q}", ctx.up.base),
        None => format!("{}{path}", ctx.up.base),
    };
    let mut up = Request::builder().method(req.method().clone()).uri(uri);
    for (k, v) in req.headers() {
        if k != header::HOST && k != header::AUTHORIZATION {
            up = up.header(k, v);
        }
    }
    let up = up.header(header::AUTHORIZATION, ctx.up.auth.clone()).body(empty())?;
    let mut resp = ctx.up.client.request(up).await?;
    if resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        let upstream = hyper::upgrade::on(&mut resp);
        tokio::spawn(async move {
            if let (Ok(a), Ok(b)) = (down.await, upstream.await) {
                let _ = tokio::io::copy_bidirectional(&mut TokioIo::new(a), &mut TokioIo::new(b)).await;
            }
        });
    }
    let (parts, body) = resp.into_parts();
    Ok(Response::from_parts(parts, body.map_err(Into::into).boxed()))
}

// ---------------------------------------------------------------------------
// background: ownership of sub-sessions and usage accounting
// ---------------------------------------------------------------------------

/// Follow OpenCode's own event stream (as the host) to learn about new child
/// sessions and which sessions changed.
pub(crate) async fn watch(ctx: Arc<Ctx>) {
    loop {
        if let Err(e) = watch_once(&ctx).await {
            eprintln!("event watch: {e:#} (retrying)");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn watch_once(ctx: &Ctx) -> Result<()> {
    let req = Request::get(format!("{}/api/event", ctx.up.base))
        .header(header::AUTHORIZATION, ctx.up.auth.clone())
        .body(empty())?;
    let resp = ctx.up.client.request(req).await?;
    if !resp.status().is_success() {
        bail!("{}", resp.status());
    }
    let mut body = resp.into_body();
    let mut buf = BytesMut::new();
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame?.into_data() else { continue };
        buf.extend_from_slice(&data);
        while let Some(end) = find(&buf, b"\n\n") {
            let block = buf.split_to(end + 2);
            for line in String::from_utf8_lossy(&block).lines() {
                let Some(data) = line.strip_prefix("data:") else { continue };
                let Ok(ev) = serde_json::from_str::<Value>(data.trim_start()) else { continue };
                let Some(sid) = event_session(&ev).map(str::to_string) else { continue };
                ctx.gate.mark_dirty(&sid);
                if ctx.gate.owner(&sid).is_none() {
                    let parent = match ev.pointer("/data/parentID").and_then(Value::as_str) {
                        Some(p) => Some(p.to_string()),
                        None => ctx
                            .up
                            .get_json(&format!("/api/session/{sid}"))
                            .await
                            .ok()
                            .and_then(|v| v.pointer("/data/parentID").and_then(Value::as_str).map(str::to_string)),
                    };
                    if let Some(owner) = parent.and_then(|p| ctx.gate.owner(&p)) {
                        ctx.gate.set_owner(&sid, &owner);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Every few seconds: charge new token use to session owners, reload the
/// users file if it changed, and save state.
pub(crate) async fn tick(ctx: Arc<Ctx>) {
    let mut iv = tokio::time::interval(Duration::from_secs(3));
    loop {
        iv.tick().await;
        ctx.gate.reload_if_changed();
        for (sid, owner) in ctx.gate.take_dirty_owned() {
            match ctx.up.get_json(&format!("/api/session/{sid}")).await {
                Ok(v) => {
                    let t = |k: &str| v.pointer(&format!("/data/tokens/{k}")).and_then(Value::as_f64).unwrap_or(0.0);
                    let tokens = (t("input") + t("output") + t("reasoning")) as u64;
                    let usd = v.pointer("/data/cost").and_then(Value::as_f64).unwrap_or(0.0);
                    ctx.gate.record_totals(&sid, &owner, tokens, usd);
                }
                Err(e) => eprintln!("usage for {sid}: {e:#}"),
            }
        }
        ctx.gate.save_if_dirty();
    }
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn deny(entry: &mut LogEntry, status: StatusCode, why: &str) -> Response<Body> {
    entry.note = Some(format!("denied: {why}"));
    error(status, why)
}

pub(crate) fn error(status: StatusCode, msg: &str) -> Response<Body> {
    let body = json!({ "_tag": "DelayedError", "message": msg }).to_string();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(full(body))
        .unwrap()
}

pub(crate) fn full(b: impl Into<Bytes>) -> Body {
    Full::new(b.into()).map_err(|n| match n {}).boxed()
}

fn empty() -> Body {
    Empty::<Bytes>::new().map_err(|n| match n {}).boxed()
}

async fn read_body(b: &mut Incoming) -> Result<Bytes> {
    let mut out = BytesMut::new();
    while let Some(frame) = b.frame().await {
        if let Ok(d) = frame?.into_data() {
            if out.len() + d.len() > MAX_BODY {
                bail!("request body too large");
            }
            out.extend_from_slice(&d);
        }
    }
    Ok(out.freeze())
}

async fn collect_limited(mut b: Incoming) -> Result<Bytes> {
    read_body(&mut b).await
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn base64(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in input.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b64() {
        assert_eq!(base64(b"opencode:x"), "b3BlbmNvZGU6eA==");
        assert_eq!(base64(b"ab"), "YWI=");
    }

    #[test]
    fn sessions_in_paths() {
        assert_eq!(session_id_in("/api/session/ses_1/prompt"), Some("ses_1"));
        assert_eq!(session_id_in("/api/session/ses_1"), Some("ses_1"));
        assert_eq!(session_id_in("/api/experimental/session/ses_2/log"), Some("ses_2"));
        assert_eq!(session_id_in("/api/session/active"), None);
        assert_eq!(session_id_in("/api/session"), None);
    }

    #[test]
    fn kinds() {
        assert_eq!(Kind::of(&Method::POST, "/api/session"), Kind::CreateSession);
        assert_eq!(Kind::of(&Method::POST, "/api/session/ses_1/prompt"), Kind::Prompt);
        assert_eq!(Kind::of(&Method::PATCH, "/api/session/ses_1"), Kind::PatchSession);
        assert_eq!(Kind::of(&Method::POST, "/api/session/ses_1/model"), Kind::SetModel);
        assert_eq!(Kind::of(&Method::GET, "/api/session"), Kind::List);
    }

    #[test]
    fn jail() {
        assert_eq!(
            jail_query(Some("a=1&location%5Bdirectory%5D=%2Fetc&location[x]=y"), "/srv/a b"),
            "a=1&location%5Bdirectory%5D=/srv/a%20b"
        );
        assert_eq!(jail_query(None, "/w"), "location%5Bdirectory%5D=/w");
    }
}
