//! `connect`: listen on a local TCP port and pipe each connection to the peer over iroh.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result};
use iroh::{Endpoint, EndpointAddr};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
};

use crate::identity::{addr_from, make_endpoint, Ticket, ALPN, TOKEN_LEN};

pub(crate) async fn connect(
    secret_key_path: PathBuf,
    listen: SocketAddr,
    ticket_arg: String,
    token: [u8; TOKEN_LEN],
) -> Result<()> {
    let raw = if let Some(p) = ticket_arg.strip_prefix('@') {
        std::fs::read_to_string(p)?
    } else if Path::new(&ticket_arg).exists() {
        std::fs::read_to_string(&ticket_arg)?
    } else {
        ticket_arg.clone()
    };
    let raw = raw.trim();
    // A bare endpoint id is enough: iroh's address lookup finds the host's
    // current relay and addresses from it.
    let ticket: Ticket = if raw.starts_with('{') {
        serde_json::from_str(raw).context("bad ticket JSON")?
    } else {
        Ticket {
            id: raw.to_string(),
            relay: None,
            addrs: Vec::new(),
        }
    };
    let addr = addr_from(&ticket)?;

    let ep = Arc::new(make_endpoint(&secret_key_path).await?);
    let listener = TcpListener::bind(listen).await?;
    println!("iroh tunnel: http://{listen} -> peer {}", ticket.id);
    println!("leave this running; Ctrl-C to close the tunnel");

    loop {
        let (tcp, _peer) = listener.accept().await?;
        let ep = ep.clone();
        let addr = addr.clone();
        tokio::spawn(async move {
            if let Err(e) = bridge(ep, addr, tcp, token).await {
                eprintln!("local connection error: {e:#}");
            }
        });
    }
}

async fn bridge(
    ep: Arc<Endpoint>,
    addr: EndpointAddr,
    tcp: TcpStream,
    token: [u8; TOKEN_LEN],
) -> Result<()> {
    let conn = ep.connect(addr, ALPN).await?;
    let (mut send, mut recv) = conn.open_bi().await?;
    send.write_all(&token).await?;

    let (mut tr, mut tw) = tcp.into_split();
    let up = async {
        tokio::io::copy(&mut tr, &mut send).await?;
        send.finish()?;
        Ok::<_, anyhow::Error>(())
    };
    let down = async {
        tokio::io::copy(&mut recv, &mut tw).await?;
        tw.shutdown().await?;
        Ok::<_, anyhow::Error>(())
    };
    let _ = tokio::try_join!(up, down)?;
    conn.close(0u32.into(), b"done");
    Ok(())
}
