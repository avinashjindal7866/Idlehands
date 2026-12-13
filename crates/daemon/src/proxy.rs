//! Tiny filtering HTTPS proxy (CONNECT only). L1/L2 jobs get HTTPS_PROXY
//! pointing here, so package installs work but unknown hosts are refused.
//! Note: a process can ignore proxy variables; the OS firewall rules created
//! by `idlehands setup-l2` are the hard enforcement for the L2 user.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// `host` matches an allowlist entry exactly or as a subdomain.
pub fn host_allowed(host: &str, allow: &[String]) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    allow.iter().any(|a| {
        let a = a.to_ascii_lowercase();
        h == a || h.ends_with(&format!(".{a}"))
    })
}

/// Parse "CONNECT host:port HTTP/1.1" → (host, port).
pub fn parse_connect(head: &str) -> Option<(String, u16)> {
    let line = head.lines().next()?;
    let mut parts = line.split_whitespace();
    if parts.next()? != "CONNECT" {
        return None;
    }
    let target = parts.next()?;
    let (host, port) = target.rsplit_once(':')?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    Some((host.to_string(), port.parse().ok()?))
}

pub struct ProxyStats {
    pub blocked: AtomicU64,
    pub allowed: AtomicU64,
}

/// Run the proxy on `listener` until the task is dropped.
pub async fn serve(listener: TcpListener, allow: Arc<Vec<String>>, stats: Arc<ProxyStats>) {
    loop {
        let Ok((mut sock, _)) = listener.accept().await else { continue };
        let allow = allow.clone();
        let stats = stats.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 8192];
            let mut n = 0;
            while n < buf.len() {
                match sock.read(&mut buf[n..]).await {
                    Ok(0) | Err(_) => return,
                    Ok(k) => n += k,
                }
                if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let head = String::from_utf8_lossy(&buf[..n]).to_string();
            let Some((host, port)) = parse_connect(&head) else {
                let _ = sock.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n").await;
                return;
            };
            if !host_allowed(&host, &allow) {
                stats.blocked.fetch_add(1, Ordering::Relaxed);
                tracing::warn!("proxy blocked {host}:{port} (not on the allowlist)");
                let _ = sock.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").await;
                return;
            }
            let Ok(mut up) = TcpStream::connect((host.as_str(), port)).await else {
                let _ = sock.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n").await;
                return;
            };
            stats.allowed.fetch_add(1, Ordering::Relaxed);
            if sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await.is_err() {
                return;
            }
            let _ = tokio::io::copy_bidirectional(&mut sock, &mut up).await;
        });
    }
}

/// Environment variables that point a job at the proxy.
pub fn proxy_env(port: u16, host: &str) -> Vec<(String, String)> {
    let url = format!("http://{host}:{port}");
    ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY"]
        .iter()
        .map(|k| (k.to_string(), url.clone()))
        .chain([("NO_PROXY".to_string(), "localhost,127.0.0.1".to_string()), ("no_proxy".to_string(), "localhost,127.0.0.1".to_string())])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_matches_exact_and_subdomains_only() {
        let allow = vec!["github.com".to_string(), "npmjs.org".to_string()];
        assert!(host_allowed("github.com", &allow));
        assert!(host_allowed("codeload.github.com", &allow));
        assert!(host_allowed("REGISTRY.npmjs.org.", &allow));
        assert!(!host_allowed("evilgithub.com", &allow));
        assert!(!host_allowed("github.com.evil.sh", &allow));
    }

    #[test]
    fn parses_connect_lines() {
        assert_eq!(parse_connect("CONNECT github.com:443 HTTP/1.1\r\nHost: x\r\n\r\n"), Some(("github.com".into(), 443)));
        assert_eq!(parse_connect("CONNECT [::1]:8443 HTTP/1.1\r\n"), Some(("::1".into(), 8443)));
        assert_eq!(parse_connect("GET http://x/ HTTP/1.1\r\n"), None);
    }

    #[tokio::test]
    async fn proxy_blocks_unknown_and_tunnels_allowed() {
        // Upstream echo server on localhost.
        let up = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = up.accept().await.unwrap();
            let mut b = [0u8; 5];
            s.read_exact(&mut b).await.unwrap();
            s.write_all(&b).await.unwrap();
        });
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let stats = Arc::new(ProxyStats { blocked: AtomicU64::new(0), allowed: AtomicU64::new(0) });
        tokio::spawn(serve(l, Arc::new(vec!["localhost".into()]), stats.clone()));

        let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        c.write_all(b"CONNECT evil.sh:443 HTTP/1.1\r\n\r\n").await.unwrap();
        let mut resp = vec![0u8; 64];
        let n = c.read(&mut resp).await.unwrap();
        assert!(String::from_utf8_lossy(&resp[..n]).contains("403"));

        let mut c = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        c.write_all(format!("CONNECT localhost:{up_port} HTTP/1.1\r\n\r\n").as_bytes()).await.unwrap();
        let n = c.read(&mut resp).await.unwrap();
        assert!(String::from_utf8_lossy(&resp[..n]).contains("200"));
        c.write_all(b"hello").await.unwrap();
        let mut echo = [0u8; 5];
        c.read_exact(&mut echo).await.unwrap();
        assert_eq!(&echo, b"hello");
        assert_eq!(stats.blocked.load(Ordering::Relaxed), 1);
        assert_eq!(stats.allowed.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn env_points_at_proxy() {
        let e = proxy_env(9999, "127.0.0.1");
        assert!(e.contains(&("HTTPS_PROXY".into(), "http://127.0.0.1:9999".into())));
        assert!(e.iter().any(|(k, _)| k == "NO_PROXY"));
    }
}
