//! Port forwarding through the team server: a port a job serves on a teammate's
//! machine (a dev server, a debugger) reachable as `localhost:<port>` on the
//! requester's laptop. Machines never need to reach each other directly.
//!
//!   requester laptop                 team server                    lending machine
//!   localhost:3000 ──ws /connect──►  pairs the two sockets  ◄──ws /accept── 127.0.0.1:3000 (the job)
//!                                    asks via ws /control ───────────────►

use crate::client::Client;
use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use idlehands_proto::TunnelOpen;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// `3000` → (3000, 3000); `8080:3000` → local 8080, remote 3000.
pub fn parse_forward(s: &str) -> Result<(u16, u16)> {
    let parse = |p: &str| p.trim().parse::<u16>().ok().filter(|n| *n > 0);
    match s.split_once(':') {
        None => parse(s).map(|p| (p, p)),
        Some((l, r)) => parse(l).zip(parse(r)),
    }
    .with_context(|| format!("--port {s:?}: use a port like 3000, or LOCAL:REMOTE like 8080:3000"))
}

/// The team server's websocket URL for `path`.
pub fn ws_url(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    let b = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    };
    format!("{b}{path}")
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

async fn open_ws(client: &Client, path: &str) -> Result<Ws> {
    let mut req = ws_url(&client.base(), path).into_client_request()?;
    if let Some(t) = client.token() {
        req.headers_mut().insert("authorization", format!("Bearer {t}").parse()?);
    }
    let (ws, _) = tokio::time::timeout(Duration::from_secs(15), tokio_tungstenite::connect_async(req))
        .await
        .context("team server did not answer")?
        .context("tunnel refused")?;
    Ok(ws)
}

/// Copy bytes both ways between a TCP connection and a tunnel websocket until either side closes.
pub async fn pipe(tcp: TcpStream, ws: Ws) {
    let (mut tr, mut tw) = tcp.into_split();
    let (mut sink, mut stream) = ws.split();
    let up = async {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            match tr.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if sink.send(Message::Binary(buf[..n].to_vec().into())).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = sink.send(Message::Close(None)).await;
    };
    let down = async {
        while let Some(Ok(m)) = stream.next().await {
            match m {
                Message::Binary(b) => {
                    if tw.write_all(&b).await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        let _ = tw.shutdown().await;
    };
    tokio::join!(up, down);
}

/// Requester side: every connection to `listener` reaches `remote` on the machine running `job`.
pub async fn forward_local(client: Client, job: String, listener: TcpListener, remote: u16) {
    loop {
        let Ok((tcp, _)) = listener.accept().await else { continue };
        let (client, job) = (client.clone(), job.clone());
        tokio::spawn(async move {
            match open_ws(&client, &format!("/v1/jobs/{job}/tunnel/connect?port={remote}")).await {
                Ok(ws) => pipe(tcp, ws).await,
                Err(e) => tracing::warn!("port {remote}: {e:#}"),
            }
        });
    }
}

/// Lending side: while `job` runs, open its ports to the requester when asked.
pub async fn serve_job_ports(client: Client, job: String, ports: Vec<u16>) {
    loop {
        match open_ws(&client, &format!("/v1/jobs/{job}/tunnel/control")).await {
            Ok(mut ctl) => {
                while let Some(Ok(m)) = ctl.next().await {
                    let Message::Text(t) = m else { continue };
                    let Ok(open) = serde_json::from_str::<TunnelOpen>(&t) else { continue };
                    if !ports.contains(&open.port) {
                        continue;
                    }
                    let client = client.clone();
                    tokio::spawn(async move {
                        if let Err(e) = accept_one(&client, &open).await {
                            tracing::debug!("tunnel {}: {e:#}", open.conn);
                        }
                    });
                }
            }
            Err(e) => tracing::debug!("tunnel control for {job}: {e:#}"),
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn accept_one(client: &Client, open: &TunnelOpen) -> Result<()> {
    // The job's server may still be starting: give it a few seconds.
    let mut tcp = None;
    for _ in 0..20 {
        if let Ok(t) = TcpStream::connect(("127.0.0.1", open.port)).await {
            tcp = Some(t);
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let Some(tcp) = tcp else { bail!("nothing listens on port {} on this machine", open.port) };
    let ws = open_ws(client, &format!("/v1/tunnel/{}/accept", open.conn)).await?;
    pipe(tcp, ws).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_forward_specs() {
        assert_eq!(parse_forward("3000").unwrap(), (3000, 3000));
        assert_eq!(parse_forward("8080:3000").unwrap(), (8080, 3000));
        for bad in ["", "0", "x", "70000", "1:", ":2", "a:b"] {
            assert!(parse_forward(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn builds_websocket_urls() {
        assert_eq!(ws_url("http://192.168.0.5:8787/", "/v1/x"), "ws://192.168.0.5:8787/v1/x");
        assert_eq!(ws_url("https://team.idlehands.dev", "/v1/x"), "wss://team.idlehands.dev/v1/x");
    }
}
