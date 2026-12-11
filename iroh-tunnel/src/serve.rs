//! `serve`: accept iroh connections and pipe each stream to a local TCP service.

use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{bail, Context, Result};
use iroh::endpoint::{RecvStream, SendStream};
use tokio::{io::AsyncWriteExt, net::TcpStream};

use crate::identity::{make_endpoint, ticket_for, TOKEN_LEN};

pub(crate) async fn serve(
    secret_key_path: PathBuf,
    target: SocketAddr,
    token: [u8; TOKEN_LEN],
    ticket_out: PathBuf,
) -> Result<()> {
    let ep = Arc::new(make_endpoint(&secret_key_path).await?);
    let ticket = ticket_for(&ep);
    let json = serde_json::to_string(&ticket)?;
    std::fs::write(&ticket_out, &json)?;

    println!("iroh tunnel: accepting -> {target}");
    println!("ticket file: {}", ticket_out.display());
    println!("TICKET: {json}");

    let ep2 = ep.clone();
    while let Some(incoming) = ep2.accept().await {
        let token = token;
        tokio::spawn(async move {
            let conn = match incoming.await {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("incoming connection failed: {e}");
                    return;
                }
            };
            let remote = conn.remote_id();
            eprintln!("peer connected: {remote}");
            loop {
                match conn.accept_bi().await {
                    Ok((send, recv)) => {
                        tokio::spawn(async move {
                            if let Err(e) = pipe_to_tcp(send, recv, target, token).await {
                                eprintln!("stream error: {e:#}");
                            }
                        });
                    }
                    Err(e) => {
                        eprintln!("peer {remote} disconnected: {e}");
                        break;
                    }
                }
            }
        });
    }
    Ok(())
}

async fn pipe_to_tcp(
    mut send: SendStream,
    mut recv: RecvStream,
    target: SocketAddr,
    token: [u8; TOKEN_LEN],
) -> Result<()> {
    let mut got = [0u8; TOKEN_LEN];
    tokio::time::timeout(Duration::from_secs(10), recv.read_exact(&mut got))
        .await
        .context("timed out waiting for auth token")??;
    if got != token {
        bail!("bad auth token");
    }

    let tcp = TcpStream::connect(target)
        .await
        .with_context(|| format!("connect {target}"))?;
    let (mut tr, mut tw) = tcp.into_split();

    let up = async {
        tokio::io::copy(&mut recv, &mut tw).await?;
        tw.shutdown().await?;
        Ok::<_, anyhow::Error>(())
    };
    let down = async {
        tokio::io::copy(&mut tr, &mut send).await?;
        send.finish()?;
        Ok::<_, anyhow::Error>(())
    };
    let _ = tokio::try_join!(up, down)?;
    Ok(())
}
