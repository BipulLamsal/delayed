//! `host`: start the OpenCode server and the gateway together, in one process.

use std::{
    env,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{bail, Context, Result};
use tokio::{
    net::TcpStream,
    process::{Child, Command},
};

use crate::{
    config::Users,
    dashboard,
    gate::Gate,
    identity::{make_endpoint, random_hex, ticket_for, write_private},
    proxy::{self, Ctx, Upstream},
};

pub(crate) struct HostOpts {
    pub secret_key: PathBuf,
    pub port: u16,
    pub opencode: Option<String>,
    pub ticket_out: PathBuf,
    pub users: PathBuf,
    pub dashboard_port: u16,
    pub log: PathBuf,
    pub state: PathBuf,
}

const PASSWORD_FILE: &str = ".server-password";

/// Env wins, else reuse `.server-password`, else generate and save one.
fn host_password() -> Result<String> {
    for var in ["DELAYED_SECRET", "OPENCODE_PASSWORD"] {
        if let Ok(v) = env::var(var) {
            if !v.is_empty() {
                return Ok(v);
            }
        }
    }
    let path = Path::new(PASSWORD_FILE);
    if path.exists() {
        let pw = std::fs::read_to_string(path)?.trim().to_string();
        if !pw.is_empty() {
            return Ok(pw);
        }
    }
    // 128 random bits from the OS RNG (via iroh's key generator), hex.
    let pw = random_hex(16);
    write_private(path, &pw)?;
    Ok(pw)
}

/// Spawn `opencode serve`. On Windows an npm install is `opencode.cmd`, which
/// `Command` does not find by bare name, so try that too.
fn spawn_opencode(bin: Option<&str>, port: u16, password: &str) -> Result<Child> {
    let mut candidates: Vec<&str> = match bin {
        Some(b) => vec![b],
        None => vec!["opencode"],
    };
    if bin.is_none() && cfg!(windows) {
        candidates.push("opencode.cmd");
    }
    let mut last_err = None;
    for c in candidates {
        let res = Command::new(c)
            .args([
                "serve",
                "--hostname",
                "127.0.0.1",
                "--port",
                &port.to_string(),
            ])
            .env("OPENCODE_PASSWORD", password)
            .kill_on_drop(true)
            .spawn();
        match res {
            Ok(child) => return Ok(child),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => last_err = Some(e),
            Err(e) => return Err(e).with_context(|| format!("start {c}")),
        }
    }
    Err(last_err.unwrap())
        .context("`opencode` not found on PATH (install it, or pass --opencode <path>)")
}

pub(crate) async fn host(o: HostOpts) -> Result<()> {
    let password = host_password()?;
    let target: SocketAddr = ([127, 0, 0, 1], o.port).into();

    // Who may connect: delayed.toml if it exists, else one admin using the password.
    let multi = o.users.exists();
    let users = if multi {
        Users::load(&o.users)?
    } else {
        Users::single_admin("owner", &password)
    };
    let user_count = users.all().count();

    println!("starting OpenCode on {target} ...");
    let mut child = spawn_opencode(o.opencode.as_deref(), o.port, &password)?;

    // Wait (up to 60s) for OpenCode to accept connections.
    let mut ready = false;
    for _ in 0..120 {
        if let Some(status) = child.try_wait()? {
            bail!("opencode exited early ({status})");
        }
        if TcpStream::connect(target).await.is_ok() {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    if !ready {
        bail!("OpenCode did not start listening on {target} within 60s");
    }

    let gate = Arc::new(Gate::new(
        users,
        multi.then(|| o.users.clone()),
        o.state.clone(),
        &o.log,
    ));
    let ctx = Arc::new(Ctx {
        gate: gate.clone(),
        up: Upstream::new(o.port, &password),
    });

    let ep = Arc::new(make_endpoint(&o.secret_key).await?);
    let ticket = serde_json::to_string(&ticket_for(&ep))?;
    std::fs::write(&o.ticket_out, &ticket)?;

    let ticket_name = o.ticket_out.display();
    if multi {
        println!(
            "
{user_count} user(s) from {users}. Give each person {ticket_name} and their own token;
on their machine:
  delayed connect --secret <their token>
  opencode --server http://127.0.0.1:4096",
            users = o.users.display()
        );
    } else {
        println!(
            "
Single-user mode (no {users}). On your other machine, with {ticket_name}:
  delayed connect --secret {password}
  opencode --server http://127.0.0.1:4096

To let other people in with their own limits: delayed add-user NAME",
            users = o.users.display()
        );
    }

    let dash = if o.dashboard_port != 0 {
        let addr: SocketAddr = ([127, 0, 0, 1], o.dashboard_port).into();
        println!("\nDashboard (this machine only): http://{addr}");
        Some(tokio::spawn(dashboard::run(addr, gate.clone())))
    } else {
        None
    };
    println!("Requests are logged to {}", o.log.display());
    println!("Stop: Ctrl-C here (stops OpenCode and the tunnel).\n");

    tokio::spawn(proxy::watch(ctx.clone()));
    tokio::spawn(proxy::tick(ctx.clone()));

    let res = tokio::select! {
        r = proxy::run(ep.clone(), ctx.clone()) => r,
        status = child.wait() => Err(anyhow::anyhow!("opencode exited ({})", status?)),
        r = async { match dash { Some(h) => h.await?, None => std::future::pending().await } } => r.context("dashboard"),
        _ = tokio::signal::ctrl_c() => {
            println!("\nstopping ...");
            Ok(())
        }
    };
    let _ = child.kill().await;
    gate.save_if_dirty();
    // Graceful close waits for peers; don't let a silent one hold up exit.
    let _ = tokio::time::timeout(Duration::from_secs(2), ep.close()).await;
    res
}
