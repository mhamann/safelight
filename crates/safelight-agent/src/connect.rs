//! Reaching the server: directly (the machine is on the network or tailnet already), or
//! through a Tailscale node embedded in the agent, joined with an auth key. The embedded
//! node needs no Tailscale app on this computer and carries only the agent's traffic,
//! so a tagged key plus an ACL can let it reach the Safelight server and nothing else.
//!
//! Either way the agent makes the TCP connection itself and TLS (for `https://` servers,
//! e.g. `tailscale serve`'s certificate) and the WebSocket ride on top.

use std::path::PathBuf;
#[cfg(feature = "tailnet")]
use std::time::Duration;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// Joining the tailnet with an embedded node (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tailnet {
    /// The node's keys (its identity on the tailnet), kept beside the agent settings.
    pub key_file: PathBuf,
    /// What the node is called on the tailnet.
    pub hostname: String,
}

/// A byte stream to the server, however it was reached.
pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

pub type Socket = WebSocketStream<MaybeTlsStream<Box<dyn Io>>>;

/// `host` and port of a `ws://`/`wss://` URL.
fn host_port(url: &str) -> anyhow::Result<(String, u16)> {
    let uri: tokio_tungstenite::tungstenite::http::Uri = url.parse()?;
    let host = uri
        .host()
        .context("no host in the server address")?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let port = uri
        .port_u16()
        .unwrap_or(if uri.scheme_str() == Some("wss") {
            443
        } else {
            80
        });
    Ok((host, port))
}

/// Open a WebSocket to `url` (with an `Authorization` header when `bearer` is given).
pub async fn open(
    url: &str,
    bearer: Option<&str>,
    tailnet: Option<&Tailnet>,
) -> Result<Socket, tokio_tungstenite::tungstenite::Error> {
    use tokio_tungstenite::tungstenite::Error;
    let mut request = url.into_client_request()?;
    if let Some(token) = bearer {
        request.headers_mut().insert(
            "Authorization",
            format!("Bearer {token}")
                .parse()
                .map_err(|e| Error::Io(std::io::Error::other(format!("{e}"))))?,
        );
    }
    let stream = tcp(url, tailnet)
        .await
        .map_err(|e| Error::Io(std::io::Error::other(format!("{e:#}"))))?;
    let (ws, _) =
        tokio_tungstenite::client_async_tls_with_config(request, stream, None, None).await?;
    Ok(ws)
}

async fn tcp(url: &str, tailnet: Option<&Tailnet>) -> anyhow::Result<Box<dyn Io>> {
    let (host, port) = host_port(url)?;
    match tailnet {
        None => {
            let stream = tokio::net::TcpStream::connect((host.as_str(), port))
                .await
                .with_context(|| format!("connecting to {host}:{port}"))?;
            stream.set_nodelay(true)?;
            Ok(Box::new(stream))
        }
        #[cfg(feature = "tailnet")]
        Some(t) => embedded::connect(t, &host, port).await,
        #[cfg(not(feature = "tailnet"))]
        Some(_) => bail!(
            "this build of Safelight can't join a tailnet itself (built without the `tailnet` feature)"
        ),
    }
}

/// Join the tailnet now (with `auth_key` the first time), reporting problems with the key
/// before anything else is attempted.
pub async fn join(tailnet: &Tailnet, auth_key: Option<String>) -> anyhow::Result<()> {
    #[cfg(feature = "tailnet")]
    {
        embedded::device(tailnet, auth_key).await.map(|_| ())
    }
    #[cfg(not(feature = "tailnet"))]
    {
        let _ = (tailnet, auth_key);
        bail!(
            "this build of Safelight can't join a tailnet itself (built without the `tailnet` feature)"
        )
    }
}

#[cfg(feature = "tailnet")]
mod embedded {
    use super::*;

    /// One node per process, shared by every connection (and kept alive: sockets stop
    /// working when the last handle goes).
    static DEVICE: tokio::sync::OnceCell<tailscale::Device> = tokio::sync::OnceCell::const_new();

    pub async fn device(
        tailnet: &Tailnet,
        auth_key: Option<String>,
    ) -> anyhow::Result<&'static tailscale::Device> {
        DEVICE
            .get_or_try_init(|| async {
                if let Some(dir) = tailnet.key_file.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                let mut config = tailscale::Config::default_with_key_file(&tailnet.key_file)
                    .await
                    .context("reading the tailnet keys")?;
                config.requested_hostname = Some(tailnet.hostname.clone());
                config.client_name = Some(concat!("safelight-agent/", env!("CARGO_PKG_VERSION")).into());
                let device = tailscale::Device::new(&config, auth_key)
                    .await
                    .context("starting the tailnet node")?;
                match tokio::time::timeout(Duration::from_secs(60), device.is_authorized()).await {
                    Err(_) => bail!("couldn't reach Tailscale's coordination server within a minute"),
                    Ok(Err(e)) => bail!("joining the tailnet: {e}"),
                    Ok(Ok(tailscale::AuthState::Authorized)) => {}
                    Ok(Ok(tailscale::AuthState::NotAuthorized(_))) => bail!(
                        "the tailnet didn't accept this computer: pair again with a fresh auth key (--tailscale-key)"
                    ),
                }
                tracing::info!("joined the tailnet as {}", tailnet.hostname);
                Ok(device)
            })
            .await
    }

    pub async fn connect(tailnet: &Tailnet, host: &str, port: u16) -> anyhow::Result<Box<dyn Io>> {
        let device = device(tailnet, None).await?;
        // The server by its tailnet name (MagicDNS isn't available to embedded nodes), or
        // an address given directly.
        let ip: std::net::IpAddr = match host.parse() {
            Ok(ip) => ip,
            Err(_) => {
                let peer = tokio::time::timeout(Duration::from_secs(30), device.peer_by_name(host))
                    .await
                    .map_err(|_| anyhow::anyhow!("the tailnet didn't list {host} in time"))??
                    .with_context(|| {
                        format!(
                            "{host} isn't visible on the tailnet from here (does the key's ACL let it reach the Safelight server?)"
                        )
                    })?;
                peer.tailnet_address.ipv4.addr().into()
            }
        };
        let stream = device
            .tcp_connect(std::net::SocketAddr::new(ip, port))
            .await
            .with_context(|| format!("connecting to {host} ({ip}) over the tailnet"))?;
        Ok(Box::new(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_and_ports_come_from_the_url() {
        assert_eq!(
            host_port("wss://a.tail1.ts.net:8443/agent/ws").unwrap(),
            ("a.tail1.ts.net".into(), 8443)
        );
        assert_eq!(
            host_port("wss://a.ts.net/agent/ws").unwrap(),
            ("a.ts.net".into(), 443)
        );
        assert_eq!(
            host_port("ws://10.0.0.2/agent/ws").unwrap(),
            ("10.0.0.2".into(), 80)
        );
        assert_eq!(
            host_port("ws://[::1]:7420/x").unwrap(),
            ("::1".into(), 7420)
        );
    }
}
