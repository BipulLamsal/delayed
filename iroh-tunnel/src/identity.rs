//! Who a peer is and how to reach it: key files, tickets, the shared-secret token.

use std::{net::SocketAddr, path::Path};

use anyhow::{Context, Result};
use iroh::{endpoint::presets, Endpoint, EndpointAddr, PublicKey, RelayUrl, SecretKey};
use sha2::{Digest, Sha256};

pub(crate) const ALPN: &[u8] = b"delayed/iroh/1";
pub(crate) const TOKEN_LEN: usize = 32;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Ticket {
    pub id: String,
    pub relay: Option<String>,
    pub addrs: Vec<String>,
}

/// `n` random bytes from the OS RNG (via iroh's key generator), as hex.
pub(crate) fn random_hex(n: usize) -> String {
    let mut out = String::new();
    while out.len() < n * 2 {
        out.push_str(&hex::encode(SecretKey::generate().to_bytes()));
    }
    out.truncate(n * 2);
    out
}

pub(crate) fn token_from(secret: &str) -> [u8; TOKEN_LEN] {
    Sha256::digest(secret.as_bytes()).into()
}

pub(crate) fn load_or_create_secret(path: &Path) -> Result<SecretKey> {
    if path.exists() {
        let raw = std::fs::read_to_string(path)?;
        let bytes = hex::decode(raw.trim()).context("bad secret key file (expected hex)")?;
        let arr: [u8; 32] = bytes
            .try_into()
            .map_err(|_| anyhow::anyhow!("secret key file must be 32 bytes"))?;
        Ok(SecretKey::from_bytes(&arr))
    } else {
        let sk = SecretKey::generate();
        write_private(path, &hex::encode(sk.to_bytes()))?;
        Ok(sk)
    }
}

/// Write a file only the current user can read (0600 on Unix; on Windows the
/// default ACL of a file in the user's own folder already does this).
pub(crate) fn write_private(path: &Path, contents: &str) -> Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    use std::io::Write;
    opts.open(path)
        .with_context(|| format!("write {}", path.display()))?
        .write_all(contents.as_bytes())?;
    Ok(())
}

pub(crate) async fn make_endpoint(secret_key_path: &Path) -> Result<Endpoint> {
    let sk = load_or_create_secret(secret_key_path)?;
    let ep = Endpoint::builder(presets::N0)
        .secret_key(sk)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await?;
    ep.online().await;
    Ok(ep)
}

pub(crate) fn ticket_for(ep: &Endpoint) -> Ticket {
    let addr = ep.addr();
    let relay = addr.relay_urls().next().map(|u| u.to_string());
    let addrs = addr.ip_addrs().map(|a| a.to_string()).collect();
    Ticket {
        id: ep.id().to_string(),
        relay,
        addrs,
    }
}

pub(crate) fn addr_from(t: &Ticket) -> Result<EndpointAddr> {
    let id: PublicKey = t.id.parse().context("bad endpoint id in ticket")?;
    let mut addr = EndpointAddr::new(id);
    if let Some(relay) = &t.relay {
        let url: RelayUrl = relay.parse().context("bad relay url in ticket")?;
        addr = addr.with_relay_url(url);
    }
    for ip in &t.addrs {
        let sa: SocketAddr = ip.parse().context("bad ip addr in ticket")?;
        addr = addr.with_ip_addr(sa);
    }
    Ok(addr)
}
