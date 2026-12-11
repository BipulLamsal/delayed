//! `host`: start the OpenCode server and the tunnel together, in one process.

use std::{
    env,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{bail, Context, Result};
use iroh::SecretKey;
use tokio::{
    net::TcpStream,
    process::{Child, Command},
};

use crate::{
    identity::{token_from, write_private},
    serve::serve,
};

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
    let pw = hex::encode(&SecretKey::generate().to_bytes()[..16]);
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

pub(crate) async fn host(
    secret_key_path: PathBuf,
    port: u16,
    opencode_bin: Option<String>,
    ticket_out: PathBuf,
) -> Result<()> {
    let password = host_password()?;
    let target: SocketAddr = ([127, 0, 0, 1], port).into();

    println!("starting OpenCode on {target} ...");
    let mut child = spawn_opencode(opencode_bin.as_deref(), port, &password)?;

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

    let ticket_name = ticket_out.display();
    println!(
        "
On the other machine, copy {ticket_name} next to the `delayed` binary, then:
  delayed connect --secret {password}

Then, in a second terminal there:
  macOS/Linux:  OPENCODE_PASSWORD={password} opencode --server http://127.0.0.1:{port}
  PowerShell:   $env:OPENCODE_PASSWORD='{password}'; opencode --server http://127.0.0.1:{port}

Stop: Ctrl-C here (stops both OpenCode and the tunnel).
"
    );

    let token = token_from(&password);
    tokio::select! {
        r = serve(secret_key_path, target, token, ticket_out.clone()) => r,
        status = child.wait() => bail!("opencode exited ({})", status?),
        _ = tokio::signal::ctrl_c() => {
            println!("\nstopping ...");
            let _ = child.kill().await;
            Ok(())
        }
    }
}
