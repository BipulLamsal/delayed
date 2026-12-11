//! The host's dashboard on 127.0.0.1: who is connected, what they are asking,
//! how much they used today, and buttons to block or disconnect them.

use std::{convert::Infallible, net::SocketAddr, sync::Arc};

use anyhow::Result;
use bytes::Bytes;
use http_body_util::{BodyExt, StreamBody};
use hyper::{
    body::{Frame, Incoming},
    header, Method, Request, Response, StatusCode,
};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

use crate::{
    gate::Gate,
    proxy::{error, full, Body},
};

const PAGE: &str = include_str!("dashboard.html");

pub(crate) async fn run(addr: SocketAddr, gate: Arc<Gate>) -> Result<()> {
    let listener = TcpListener::bind(addr).await?;
    loop {
        let (tcp, _) = listener.accept().await?;
        let gate = gate.clone();
        tokio::spawn(async move {
            let svc = hyper::service::service_fn(move |req| handle(gate.clone(), addr, req));
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(tcp), svc)
                .await;
        });
    }
}

async fn handle(gate: Arc<Gate>, addr: SocketAddr, req: Request<Incoming>) -> Result<Response<Body>, Infallible> {
    // Only answer requests addressed to us by IP: a web page cannot point a
    // look-alike domain (DNS rebinding) at the dashboard.
    let host_ok = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|h| h == addr.to_string() || h == format!("localhost:{}", addr.port()));
    if !host_ok {
        return Ok(error(StatusCode::FORBIDDEN, "bad Host header"));
    }

    let path = req.uri().path().to_string();
    let resp = match (req.method(), path.as_str()) {
        (&Method::GET, "/") => Response::builder()
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header("content-security-policy", "default-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'")
            .body(full(PAGE))
            .unwrap(),
        (&Method::GET, "/api/state") => json(gate.snapshot()),
        (&Method::GET, "/api/live") => live(&gate),
        (&Method::POST, p) if p.starts_with("/api/users/") => {
            // A custom header forces a CORS preflight, which we never answer,
            // so other sites cannot press these buttons.
            if req.headers().get("x-delayed").is_none() {
                return Ok(error(StatusCode::FORBIDDEN, "missing x-delayed header"));
            }
            let mut it = p["/api/users/".len()..].splitn(2, '/');
            let (name, action) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
            if gate.user(name).is_none() {
                error(StatusCode::NOT_FOUND, "no such user")
            } else {
                match action {
                    "block" => {
                        gate.set_blocked(name, true);
                        gate.save_if_dirty();
                        json(serde_json::json!({"ok": true}))
                    }
                    "unblock" => {
                        gate.set_blocked(name, false);
                        gate.save_if_dirty();
                        json(serde_json::json!({"ok": true}))
                    }
                    "kick" => json(serde_json::json!({"ok": true, "closed": gate.kick(name)})),
                    _ => error(StatusCode::NOT_FOUND, "unknown action"),
                }
            }
        }
        _ => error(StatusCode::NOT_FOUND, "not found"),
    };
    Ok(resp)
}

fn json(v: serde_json::Value) -> Response<Body> {
    Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .body(full(v.to_string()))
        .unwrap()
}

fn live(gate: &Gate) -> Response<Body> {
    let rx = gate.live.subscribe();
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(line) => {
                    let frame: Result<Frame<Bytes>, Box<dyn std::error::Error + Send + Sync>> =
                        Ok(Frame::data(Bytes::from(format!("data: {line}\n\n"))));
                    return Some((frame, rx));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return None,
            }
        }
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-store")
        .body(StreamBody::new(stream).boxed())
        .unwrap()
}
