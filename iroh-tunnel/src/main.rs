//! Delayed — TCP over iroh.
//!
//! `host` starts the OpenCode server and the tunnel together (what most people
//! want on the machine with the Claude login). `serve` accepts iroh connections
//! and pipes each QUIC stream to a local TCP service (the OpenCode server).
//! `connect` listens on a local TCP port and pipes each connection to the peer
//! over iroh. Both sides must share a secret; the ticket only says *where* the
//! peer is, the secret is what gets you in.

mod connect;
mod host;
mod identity;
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
    },

    /// Listen locally and forward to the host over iroh (run this on the other machine).
    Connect {
        /// Shared secret: the password `delayed host` printed.
        #[arg(long, env = "DELAYED_SECRET", hide_env_values = true)]
        secret: String,
        /// Ticket: JSON, @file or a file path.
        #[arg(long, default_value = "@iroh-ticket.json")]
        ticket: String,
        /// Local address to listen on.
        #[arg(long, default_value = "127.0.0.1:4096")]
        listen: SocketAddr,
        /// This machine's iroh key file (must differ from the host's).
        #[arg(long, default_value = ".iroh-secret-client")]
        secret_key: PathBuf,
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
        } => host::host(secret_key, port, opencode, ticket_out).await,
        Cmd::Connect {
            secret,
            ticket,
            listen,
            secret_key,
        } => connect::connect(secret_key, listen, ticket, token_from(&secret)).await,
        Cmd::Serve {
            secret,
            target,
            ticket_out,
            secret_key,
        } => serve::serve(secret_key, target, token_from(&secret), ticket_out).await,
    }
}
