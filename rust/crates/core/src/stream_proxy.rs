//! Local loopback HTTP proxy for googlevideo streams that need bounded Range chunks.
//!
//! WEB_REMIX `signatureCipher` URLs (after EJS solving) serve at most a few hundred
//! KiB per HTTP request and reject open-ended/missing Range headers. libmpv/ffmpeg
//! expects a normal seekable URL, so the resolver registers the upstream URL here
//! and hands the player a local `http://127.0.0.1:<port>/stream/<id>` URL. The proxy
//! translates every client Range request into bounded upstream Range chunks
//! (256 KiB each, safely under googlevideo's per-request cap) and streams the bytes
//! back as one normal `206 Partial Content` response.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::header::{ACCEPT, CONTENT_RANGE, RANGE, USER_AGENT};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const CHROME_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
/// Bounded upstream chunk size. 256 KiB is accepted by googlevideo WEB_REMIX
/// URLs where >= 768 KiB / whole-file ranges can return HTTP 403.
pub const UPSTREAM_CHUNK_BYTES: u64 = 256 * 1024;
const DEFAULT_TOTAL_BYTES: u64 = 10_000_000;
const MAX_REQUEST_HEAD: usize = 32 * 1024;
const MAX_ROUTES: usize = 2048;

#[derive(Clone, Debug)]
struct ProxyRoute {
    upstream: String,
    total: u64,
    mime: String,
}

#[derive(Clone)]
pub struct StreamProxy {
    addr: SocketAddr,
    client: reqwest::Client,
    routes: Arc<Mutex<HashMap<String, ProxyRoute>>>,
    next_id: Arc<AtomicU64>,
}

impl StreamProxy {
    pub async fn start(client: reqwest::Client) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("binding local stream proxy")?;
        let addr = listener.local_addr().context("local stream proxy address")?;
        let proxy = Self {
            addr,
            client,
            routes: Arc::new(Mutex::new(HashMap::new())),
            next_id: Arc::new(AtomicU64::new(1)),
        };
        let routes = proxy.routes.clone();
        let client = proxy.client.clone();
        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let routes = routes.clone();
                        let client = client.clone();
                        tokio::spawn(async move {
                            let _ = handle_connection(stream, routes, client).await;
                        });
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(proxy)
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Registers an upstream URL and returns its local proxy URL.
    pub fn register(&self, upstream: &str, total: Option<u64>, mime: &str) -> String {
        // 0 means "discover from upstream Content-Range on first request".
        let total = total.filter(|t| *t > 0).unwrap_or(0);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut routes) = self.routes.lock() {
            if routes.len() >= MAX_ROUTES {
                routes.clear();
            }
            routes.insert(
                id.to_string(),
                ProxyRoute {
                    upstream: upstream.to_string(),
                    total,
                    mime: mime.to_string(),
                },
            );
        }
        format!("http://127.0.0.1:{}/stream/{}", self.addr.port(), id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestedRange {
    pub start: u64,
    pub end: u64,
    pub partial: bool,
}

/// Parses an optional `Range: bytes=start-end` / `bytes=start-` header against `total`.
pub fn parse_requested_range(header: Option<&str>, total: u64) -> Result<RequestedRange, ()> {
    if total == 0 {
        return Err(());
    }
    let Some(value) = header.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(RequestedRange {
            start: 0,
            end: total - 1,
            partial: false,
        });
    };
    let Some(rest) = value.strip_prefix("bytes=") else {
        return Ok(RequestedRange {
            start: 0,
            end: total - 1,
            partial: true,
        });
    };
    let first = rest.split(',').next().unwrap_or("").trim();
    let Some((start_str, end_str)) = first.split_once('-') else {
        return Err(());
    };
    let start = start_str.trim().parse::<u64>().map_err(|_| ())?;
    if start >= total {
        return Err(());
    }
    let end = if end_str.trim().is_empty() {
        total - 1
    } else {
        end_str
            .trim()
            .parse::<u64>()
            .map_err(|_| ())?
            .min(total - 1)
    };
    if end < start {
        return Err(());
    }
    Ok(RequestedRange {
        start,
        end,
        partial: true,
    })
}

async fn handle_connection(
    mut stream: TcpStream,
    routes: Arc<Mutex<HashMap<String, ProxyRoute>>>,
    client: reqwest::Client,
) -> Result<()> {
    let mut head = Vec::with_capacity(1024);
    let mut buf = [0u8; 1024];
    loop {
        if head.len() > MAX_REQUEST_HEAD {
            return Ok(());
        }
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        head.extend_from_slice(&buf[..n]);
        if head.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&head);
    let mut lines = text.split("\r\n");
    let Some(request_line) = lines.next() else {
        return Ok(());
    };
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    let route_id = path
        .strip_prefix("/stream/")
        .unwrap_or("")
        .split('?')
        .next()
        .unwrap_or("");
    let mut route = {
        let guard = routes.lock().map_err(|_| anyhow::anyhow!("proxy routes poisoned"))?;
        guard.get(route_id).cloned()
    };
    let Some(mut route) = route.take() else {
        write_simple_response(&mut stream, 404, "Not Found", "text/plain", b"").await?;
        return Ok(());
    };
    let range_header = lines.find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim().eq_ignore_ascii_case("range") {
            Some(value.trim().to_string())
        } else {
            None
        }
    });
    if route.total == 0 {
        route.total = match discover_total(&client, &route.upstream).await {
            Ok(total) => total,
            Err(_) => DEFAULT_TOTAL_BYTES,
        };
        if let Ok(mut guard) = routes.lock() {
            if let Some(existing) = guard.get_mut(route_id) {
                existing.total = route.total;
            }
        }
    }
    let requested = match parse_requested_range(range_header.as_deref(), route.total) {
        Ok(range) => range,
        Err(()) => {
            let headers = format!(
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                route.total
            );
            let _ = stream.write_all(headers.as_bytes()).await;
            return Ok(());
        }
    };
    if method.eq_ignore_ascii_case("HEAD") {
        let mut headers = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
            route.mime,
            requested.end - requested.start + 1,
            requested.start,
            requested.end,
            route.total
        );
        if !requested.partial {
            headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                route.mime,
                requested.end - requested.start + 1
            );
        }
        let _ = stream.write_all(headers.as_bytes()).await;
        return Ok(());
    }
    if !method.eq_ignore_ascii_case("GET") {
        write_simple_response(&mut stream, 405, "Method Not Allowed", "text/plain", b"").await?;
        return Ok(());
    }

    let first_end = requested
        .start
        .saturating_add(UPSTREAM_CHUNK_BYTES - 1)
        .min(requested.end);
    let first = fetch_upstream_chunk(&client, &route.upstream, requested.start, first_end).await;
    let first = match first {
        Ok(response) => response,
        Err(_) => {
            write_simple_response(&mut stream, 502, "Bad Gateway", "text/plain", b"").await?;
            return Ok(());
        }
    };
    let response_head = if requested.partial {
        format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
            route.mime,
            requested.end - requested.start + 1,
            requested.start,
            requested.end,
            route.total
        )
    } else {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
            route.mime,
            requested.end - requested.start + 1
        )
    };
    stream.write_all(response_head.as_bytes()).await?;

    let first_len = first_end - requested.start + 1;
    let mut written = stream_upstream_body(first, &mut stream, first_len).await?;
    let mut offset = requested.start + written;
    while offset <= requested.end {
        let chunk_end = offset
            .saturating_add(UPSTREAM_CHUNK_BYTES - 1)
            .min(requested.end);
        let want = chunk_end - offset + 1;
        let response = match fetch_upstream_chunk(&client, &route.upstream, offset, chunk_end).await
        {
            Ok(response) => response,
            Err(_) => break,
        };
        let got = stream_upstream_body(response, &mut stream, want).await?;
        if got == 0 {
            break;
        }
        written += got;
        offset = offset.saturating_add(got);
        if got < want {
            break;
        }
    }
    let _ = written;
    let _ = stream.shutdown().await;
    Ok(())
}

async fn discover_total(client: &reqwest::Client, upstream: &str) -> Result<u64> {
    let response = client
        .get(upstream)
        .header(USER_AGENT, CHROME_UA)
        .header(ACCEPT, "*/*")
        .header(RANGE, "bytes=0-0")
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .context("upstream total discovery failed")?;
    if response.status().as_u16() != 206 && !response.status().is_success() {
        return Err(anyhow::anyhow!("upstream discovery HTTP {}", response.status()));
    }
    let value = response
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("upstream discovery missing Content-Range"))?;
    let Some((_, total)) = value.trim().rsplit_once('/') else {
        return Err(anyhow::anyhow!("invalid upstream Content-Range"));
    };
    let total = total
        .trim()
        .parse::<u64>()
        .map_err(|_| anyhow::anyhow!("unknown upstream total"))?;
    if total == 0 {
        return Err(anyhow::anyhow!("upstream returned zero total"));
    }
    Ok(total)
}

async fn fetch_upstream_chunk(
    client: &reqwest::Client,
    upstream: &str,
    start: u64,
    end: u64,
) -> Result<reqwest::Response> {
    let response = client
        .get(upstream)
        .header(USER_AGENT, CHROME_UA)
        .header(ACCEPT, "*/*")
        .header(RANGE, format!("bytes={start}-{end}"))
        .timeout(Duration::from_secs(25))
        .send()
        .await
        .context("upstream chunk request failed")?;
    let status = response.status();
    if status.as_u16() != 206 && !status.is_success() {
        eprintln!("[stream-proxy] upstream range {start}-{end} HTTP {status}");
        return Err(anyhow::anyhow!("upstream chunk HTTP {status}"));
    }
    Ok(response)
}

async fn stream_upstream_body(
    mut response: reqwest::Response,
    stream: &mut TcpStream,
    limit: u64,
) -> Result<u64> {
    let mut written = 0u64;
    while written < limit {
        match response.chunk().await.context("reading upstream chunk body")? {
            Some(chunk) => {
                let take = (limit - written).min(chunk.len() as u64) as usize;
                stream.write_all(&chunk[..take]).await?;
                written += take as u64;
            }
            None => break,
        }
    }
    Ok(written)
}

async fn write_simple_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    if !body.is_empty() {
        let _ = stream.write_all(body).await;
    }
    let _ = stream.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_range_variants_and_clamps_end() {
        assert_eq!(
            parse_requested_range(None, 1000),
            Ok(RequestedRange { start: 0, end: 999, partial: false })
        );
        assert_eq!(
            parse_requested_range(Some("bytes=0-2047"), 1000),
            Ok(RequestedRange { start: 0, end: 999, partial: true })
        );
        assert_eq!(
            parse_requested_range(Some("bytes=100-"), 1000),
            Ok(RequestedRange { start: 100, end: 999, partial: true })
        );
        assert_eq!(
            parse_requested_range(Some("bytes=100-199"), 1000),
            Ok(RequestedRange { start: 100, end: 199, partial: true })
        );
        assert!(parse_requested_range(Some("bytes=1000-"), 1000).is_err());
        assert!(parse_requested_range(Some("bytes=10-5"), 1000).is_err());
        assert!(parse_requested_range(Some("items=0-1"), 1000).is_ok());
    }
}
