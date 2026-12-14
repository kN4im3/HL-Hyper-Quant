//! HTTP CONNECT tunnelling for WebSocket connections.
//!
//! reqwest honours `HTTPS_PROXY` by itself; tokio-tungstenite does not, so WebSocket
//! connections tunnel through the proxy here. Only `http://` proxies are supported.

use base64::Engine;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Parsed `http://[user:pass@]host:port` proxy address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpProxy {
    pub host_port: String,
    /// Value for `Proxy-Authorization`, if the URL carries credentials.
    pub authorization: Option<String>,
}

impl HttpProxy {
    pub fn parse(url: &str) -> Option<Self> {
        let rest = url.trim().strip_prefix("http://")?;
        let rest = rest.split('/').next().unwrap_or(rest);
        let (auth, host) = match rest.rsplit_once('@') {
            Some((auth, host)) => (Some(auth), host),
            None => (None, rest),
        };
        if host.is_empty() {
            return None;
        }
        let host_port = if host.contains(':') { host.to_owned() } else { format!("{host}:80") };
        let authorization =
            auth.map(|a| format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(a.as_bytes())));
        Some(Self { host_port, authorization })
    }

    /// Proxy for `target_host` from `HTTPS_PROXY` / `https_proxy`, unless `NO_PROXY` excludes it.
    pub fn from_env(target_host: &str) -> Option<Self> {
        let no_proxy = std::env::var("NO_PROXY").or_else(|_| std::env::var("no_proxy")).unwrap_or_default();
        if no_proxy_matches(&no_proxy, target_host) {
            return None;
        }
        let url = std::env::var("HTTPS_PROXY").or_else(|_| std::env::var("https_proxy")).ok()?;
        Self::parse(&url)
    }

    /// Open a TCP tunnel to `target` (`host:port`) through the proxy.
    pub async fn connect(&self, target: &str) -> std::io::Result<TcpStream> {
        let mut stream = TcpStream::connect(&self.host_port).await?;
        stream.set_nodelay(true)?;
        let mut req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
        if let Some(auth) = &self.authorization {
            req.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await?;

        // Read the response head byte by byte so nothing after it is consumed.
        let mut head = Vec::with_capacity(256);
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if head.len() > 8192 {
                return Err(std::io::Error::other("proxy response head too large"));
            }
            if stream.read(&mut byte).await? == 0 {
                return Err(std::io::Error::other("proxy closed the connection during CONNECT"));
            }
            head.push(byte[0]);
        }
        let status_line = String::from_utf8_lossy(&head);
        let status_line = status_line.lines().next().unwrap_or_default();
        let ok = status_line.split_whitespace().nth(1).is_some_and(|code| code.starts_with('2'));
        if !ok {
            return Err(std::io::Error::other(format!("proxy refused CONNECT {target}: {status_line}")));
        }
        Ok(stream)
    }
}

/// `NO_PROXY` semantics: comma-separated hosts; `*` matches all; `example.com` and
/// `.example.com` match the domain and its subdomains. IP ranges are matched only exactly.
fn no_proxy_matches(no_proxy: &str, host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    no_proxy.split(',').map(|e| e.trim().to_ascii_lowercase()).filter(|e| !e.is_empty()).any(|e| {
        if e == "*" {
            return true;
        }
        let domain = e.trim_start_matches("*.").trim_start_matches('.');
        host == domain || host.ends_with(&format!(".{domain}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proxy_urls() {
        let p = HttpProxy::parse("http://127.0.0.1:33289").unwrap();
        assert_eq!(p.host_port, "127.0.0.1:33289");
        assert!(p.authorization.is_none());
        let p = HttpProxy::parse("http://user:pa:ss@proxy.local:8080/").unwrap();
        assert_eq!(p.host_port, "proxy.local:8080");
        assert_eq!(p.authorization.unwrap(), "Basic dXNlcjpwYTpzcw==");
        assert_eq!(HttpProxy::parse("http://proxy.local").unwrap().host_port, "proxy.local:80");
        assert!(HttpProxy::parse("socks5://127.0.0.1:1080").is_none());
    }

    #[test]
    fn no_proxy_rules() {
        let np = "localhost,127.0.0.1,.svc.cluster.local,example.com";
        assert!(no_proxy_matches(np, "127.0.0.1"));
        assert!(no_proxy_matches(np, "api.example.com"));
        assert!(no_proxy_matches(np, "example.com"));
        assert!(no_proxy_matches(np, "x.svc.cluster.local"));
        assert!(!no_proxy_matches(np, "api.hyperliquid.xyz"));
        assert!(!no_proxy_matches(np, "notexample.com"));
        assert!(no_proxy_matches("*", "anything"));
    }
}
