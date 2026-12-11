//! Delayed — TCP over iroh.
//!
//! `host` starts the OpenCode server and the tunnel together (what most people
//! want on the machine with the Claude login). `serve` accepts iroh connections
//! and pipes each QUIC stream to a local TCP service (the OpenCode server).
//! `connect` listens on a local TCP port and pipes each connection to the peer
//! over iroh. Both sides must share a secret; the ticket only says *where* the
//! peer is, the secret is what gets you in.

mod config;
mod connect;
mod dashboard;
mod gate;
mod host;
mod identity;
mod proxy;
mod relay;
mod serve;

use std::{net::SocketAddr, path::PathBuf};

use anyhow::Result;
use clap::{Parser, Subcommand};

use identity::token_from;

/// Use this machine's OpenCode from another machine, over iroh.
#[derive(Parser)]
#[command(name = "delayed", version, arg_required_else_help = true)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start OpenCode and the tunnel together (run this on the host).
    ///
    /// Claude Agent models (`claude-agent/*`) run this machine's Claude Code
    /// login, so run `claude auth login` here before sharing those.
    ///
    /// Password comes from DELAYED_SECRET or OPENCODE_PASSWORD, else
    /// .server-password (created on first run).
    Host {
        /// Port OpenCode listens on (127.0.0.1 only).
        #[arg(long, default_value_t = 4096)]
        port: u16,
        /// Path to the opencode binary, if it is not on PATH.
        #[arg(long, value_name = "PATH")]
        opencode: Option<String>,
        /// Where to write the ticket for the other machine.
        #[arg(long, default_value = "iroh-ticket.json")]
        ticket_out: PathBuf,
        /// This machine's iroh key file.
        #[arg(long, default_value = ".iroh-secret")]
        secret_key: PathBuf,
        /// People allowed in, and their limits. Without it, only you (with the password).
        #[arg(long, default_value = "delayed.toml")]
        users: PathBuf,
        /// Port of the dashboard on 127.0.0.1 (0 turns it off).
        #[arg(long, default_value_t = 4100)]
        dashboard_port: u16,
        /// Request log (JSON lines).
        #[arg(long, default_value = "delayed-log.jsonl")]
        log: PathBuf,
        /// Usage and session ownership, kept across restarts.
        #[arg(long, default_value = "delayed-state.json")]
        state: PathBuf,
    },

    /// Add a person to delayed.toml with a new token, and print the token.
    AddUser {
        /// Their name (letters, digits, '-', '_', '.').
        name: String,
        #[arg(long, default_value = "delayed.toml")]
        users: PathBuf,
    },

    /// Listen locally and forward to the host over iroh (run this on the other machine).
    Connect {
        /// Your token from the host (or the host password in single-user mode).
        #[arg(long, env = "DELAYED_SECRET", hide_env_values = true)]
        secret: String,
        /// Ticket: the host id, JSON, @file or a file path.
        #[arg(long, default_value = "@iroh-ticket.json")]
        ticket: String,
        /// Local address to listen on.
        #[arg(long, default_value = "127.0.0.1:4096")]
        listen: SocketAddr,
        /// This machine's iroh key file (must differ from the host's).
        #[arg(long, default_value = ".iroh-secret-client")]
        secret_key: PathBuf,
    },

    /// Serve an Anthropic-compatible model API over iroh (the other machine's
    /// OpenCode keeps its own tools, files and builds).
    ///
    /// Backed by this machine's Claude Code login (`claude auth login`) or
    /// ANTHROPIC_API_KEY. Friends connect with `delayed connect` and point a
    /// custom provider at http://127.0.0.1:4097. Nothing runs on this machine
    /// except the model request.
    Relay {
        /// This machine's iroh key file.
        #[arg(long, default_value = ".iroh-secret")]
        secret_key: PathBuf,
        /// Where to write the ticket for the other machine.
        #[arg(long, default_value = "iroh-ticket.json")]
        ticket_out: PathBuf,
        /// People allowed in, their tokens, models and limits.
        #[arg(long, default_value = "delayed.toml")]
        users: PathBuf,
        /// Request log (JSON lines).
        #[arg(long, default_value = "delayed-relay-log.jsonl")]
        log: PathBuf,
        /// Usage and block state, kept across restarts.
        #[arg(long, default_value = "delayed-relay-state.json")]
        state: PathBuf,
        /// Also serve plain HTTP here (requires x-api-key). Useful for testing.
        #[arg(long)]
        listen: Option<SocketAddr>,
        /// Port of the dashboard on 127.0.0.1 (0 turns it off).
        #[arg(long, default_value_t = 0)]
        dashboard_port: u16,
        /// Anthropic API base URL.
        #[arg(long, default_value = "https://api.anthropic.com")]
        upstream: String,
        /// Claude Code credentials file (default: ~/.claude/.credentials.json).
        #[arg(long)]
        credentials: Option<PathBuf>,
    },

    /// Tunnel only, to a server you started yourself.
    Serve {
        /// Shared secret clients must present.
        #[arg(long, env = "DELAYED_SECRET", hide_env_values = true)]
        secret: String,
        /// Local service to forward to.
        #[arg(long, default_value = "127.0.0.1:4096")]
        target: SocketAddr,
        /// Where to write the ticket for the other machine.
        #[arg(long, default_value = "iroh-ticket.json")]
        ticket_out: PathBuf,
        /// This machine's iroh key file.
        #[arg(long, default_value = ".iroh-secret")]
        secret_key: PathBuf,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Host {
            port,
            opencode,
            ticket_out,
            secret_key,
            users,
            dashboard_port,
            log,
            state,
        } => {
            host::host(host::HostOpts {
                secret_key,
                port,
                opencode,
                ticket_out,
                users,
                dashboard_port,
                log,
                state,
            })
            .await
        }
        Cmd::AddUser { name, users } => {
            let token = config::add_user(&users, &name)?;
            println!("added {name} to {}", users.display());
            println!("their token (send it privately): {token}");
            println!("edit {} to set their models and limits; a running host picks it up.", users.display());
            Ok(())
        }
        Cmd::Connect {
            secret,
            ticket,
            listen,
            secret_key,
        } => connect::connect(secret_key, listen, ticket, token_from(&secret)).await,
        Cmd::Relay {
            secret_key,
            ticket_out,
            users,
            log,
            state,
            listen,
            dashboard_port,
            upstream,
            credentials,
        } => {
            relay::relay(relay::RelayOpts {
                secret_key,
                ticket_out,
                users,
                log,
                state,
                listen,
                dashboard_port,
                upstream,
                credentials,
            })
            .await
        }
        Cmd::Serve {
            secret,
            target,
            ticket_out,
            secret_key,
        } => serve::serve(secret_key, target, token_from(&secret), ticket_out).await,
    }
}
