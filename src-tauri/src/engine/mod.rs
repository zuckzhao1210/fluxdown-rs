#[cfg(test)]
mod benchmark;
pub mod hls;
pub mod output;
pub mod transfer;

use crate::model::normalize_expected_hash;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Proxy, Response};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{watch, Mutex};
use url::Url;

#[derive(Debug, Clone)]
pub enum EngineEvent {
    Ready,
    Filename(String),
    Format(String),
    Progress {
        done: u64,
        total: u64,
        parts: Vec<f32>,
    },
    Done {
        size: u64,
        md5: Option<String>,
        sha256: Option<String>,
    },
    Stopped,
    Error(String),
    /// Browser side abandoned the takeover before committing (queue-internal).
    TakeoverLost,
}

#[derive(Clone)]
pub struct RateLimiter {
    rate: Arc<AtomicU64>,
    state: Arc<Mutex<Instant>>,
}

impl RateLimiter {
    pub fn new(initial: u64) -> Self {
        Self {
            rate: Arc::new(AtomicU64::new(initial)),
            state: Arc::new(Mutex::new(Instant::now())),
        }
    }

    pub fn set(&self, bytes_per_sec: u64) {
        self.rate.store(bytes_per_sec, Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    pub async fn pace(&self, bytes: usize, cancel: &watch::Receiver<bool>) -> Result<(), EngineErr> {
        let mut remaining = bytes as f64;
        while remaining > 0.0 {
            check_cancel(cancel)?;
            let rate = self.get();
            if rate == 0 {
                return Ok(());
            }
            let delay_ms = (remaining * 1000.0 / rate as f64).min(200.0).max(1.0);
            let mut guard = self.state.lock().await;
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(*guard);
            let target_dur = Duration::from_secs_f64(delay_ms / 1000.0);
            if elapsed < target_dur {
                let sleep_for = target_dur - elapsed;
                let rx = cancel.clone();
                tokio::select! {
                    _ = tokio::time::sleep(sleep_for) => {}
                    _ = wait_cancel(rx) => return Err(EngineErr::Aborted),
                }
            }
            let after = Instant::now();
            let used_secs = after.saturating_duration_since(now).as_secs_f64().max(delay_ms / 1000.0);
            *guard = after;
            remaining -= used_secs * rate as f64;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum EngineErr {
    Aborted,
    Retryable(String),
    Fatal(String),
    FullDownloadRequired,
}

impl std::fmt::Display for EngineErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Aborted => write!(f, "任务已暂停"),
            Self::Retryable(s) | Self::Fatal(s) => write!(f, "{s}"),
            Self::FullDownloadRequired => write!(f, "需要回退单连接下载"),
        }
    }
}

pub fn check_cancel(cancel: &watch::Receiver<bool>) -> Result<(), EngineErr> {
    if *cancel.borrow() {
        Err(EngineErr::Aborted)
    } else {
        Ok(())
    }
}

/// Resolves once cancellation is requested. Never resolves if the sender is gone,
/// so a dropped controller cannot be mistaken for a pause request.
pub async fn wait_cancel(mut rx: watch::Receiver<bool>) {
    if rx.wait_for(|v| *v).await.is_err() {
        std::future::pending::<()>().await;
    }
}

pub fn build_client(proxy_url: Option<&str>) -> Result<Client, EngineErr> {
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(32);

    if let Some(p) = proxy_url {
        let proxy = Proxy::all(p).map_err(|_| EngineErr::Fatal("代理地址无效".into()))?;
        builder = builder.proxy(proxy);
    } else {
        builder = builder.no_proxy();
    }

    builder
        .build()
        .map_err(|e| EngineErr::Fatal(format!("初始化网络引擎失败: {e}")))
}

const BLOCKED_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "connection",
    "transfer-encoding",
    "upgrade",
    "expect",
    "accept-encoding",
    "range",
    "te",
    "trailer",
];

fn is_blocked_header(k: &str) -> bool {
    let lower = k.to_ascii_lowercase();
    BLOCKED_HEADERS.contains(&lower.as_str())
        || lower.starts_with("if-")
        || lower.starts_with("proxy-")
}

fn is_public_header(k: &str) -> bool {
    matches!(
        k.to_ascii_lowercase().as_str(),
        "accept" | "accept-language" | "user-agent"
    )
}

pub struct OpenedResponse {
    pub response: Response,
    pub final_url: Url,
    pub trusted: bool,
}

#[derive(Clone)]
pub struct HttpCtx {
    pub clients: Vec<Client>,
    pub origin_url: Url,
    pub custom_headers: HashMap<String, String>,
    pub retries: u32,
    pub browser_file: bool,
    pub browser_size: u64,
    pub cancel: watch::Receiver<bool>,
    pub task_limiter: RateLimiter,
    pub global_limiter: RateLimiter,
    announced: Arc<std::sync::atomic::AtomicBool>,
    pub event_tx: tokio::sync::mpsc::UnboundedSender<EngineEvent>,
}

impl HttpCtx {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        proxies: &[String],
        origin_url: Url,
        custom_headers: HashMap<String, String>,
        retries: u32,
        browser_file: bool,
        browser_size: u64,
        cancel: watch::Receiver<bool>,
        task_limiter: RateLimiter,
        global_limiter: RateLimiter,
        event_tx: tokio::sync::mpsc::UnboundedSender<EngineEvent>,
    ) -> Result<Self, EngineErr> {
        let mut clients = Vec::new();
        for p in proxies {
            if let Ok(c) = build_client(Some(p)) {
                clients.push(c);
            }
        }
        if clients.is_empty() {
            clients.push(build_client(None)?);
        }
        Ok(Self {
            clients,
            origin_url,
            custom_headers,
            retries,
            browser_file,
            browser_size,
            cancel,
            task_limiter,
            global_limiter,
            announced: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            event_tx,
        })
    }

    pub fn is_announced(&self) -> bool {
        self.announced.load(Ordering::Acquire)
    }

    pub fn announce(&self) -> Result<(), EngineErr> {
        check_cancel(&self.cancel)?;
        if !self.announced.swap(true, Ordering::AcqRel) {
            let _ = self.event_tx.send(EngineEvent::Ready);
        }
        check_cancel(&self.cancel)?;
        Ok(())
    }

    pub async fn pace(&self, len: usize) -> Result<(), EngineErr> {
        self.task_limiter.pace(len, &self.cancel).await?;
        self.global_limiter.pace(len, &self.cancel).await?;
        Ok(())
    }

    pub async fn retry<F, Fut, T>(&self, mut op: F) -> Result<T, EngineErr>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T, EngineErr>>,
    {
        let mut attempt = 0u32;
        loop {
            check_cancel(&self.cancel)?;
            match op().await {
                Ok(v) => return Ok(v),
                Err(EngineErr::Aborted) => return Err(EngineErr::Aborted),
                Err(EngineErr::Retryable(msg)) if attempt < self.retries => {
                    let ms = (250u64.saturating_mul(1u64 << attempt.min(6))).min(5000);
                    attempt += 1;
                    let rx = self.cancel.clone();
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(ms)) => {}
                        _ = wait_cancel(rx) => return Err(EngineErr::Aborted),
                    }
                    let _ = msg;
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub async fn open(
        &self,
        start_url: &Url,
        range: Option<&str>,
        if_range: Option<&str>,
    ) -> Result<OpenedResponse, EngineErr> {
        let mut last_err = None;
        for client in &self.clients {
            match self.open_with_client(client, start_url, range, if_range).await {
                Ok(ok) => return Ok(ok),
                Err(EngineErr::Aborted) => return Err(EngineErr::Aborted),
                Err(e @ EngineErr::Fatal(_)) => return Err(e),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| EngineErr::Retryable("无法连接下载服务器或代理".into())))
    }

    async fn open_with_client(
        &self,
        client: &Client,
        start_url: &Url,
        range: Option<&str>,
        if_range: Option<&str>,
    ) -> Result<OpenedResponse, EngineErr> {
        let mut current = start_url.clone();
        let mut trusted = same_origin(&current, &self.origin_url);

        for _ in 0..=10 {
            check_cancel(&self.cancel)?;
            let mut headers = HeaderMap::new();
            headers.insert("accept-encoding", HeaderValue::from_static("identity"));
            for (k, v) in &self.custom_headers {
                if is_blocked_header(k) || (!trusted && !is_public_header(k)) {
                    continue;
                }
                if let (Ok(name), Ok(val)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_str(v),
                ) {
                    headers.insert(name, val);
                }
            }
            if let Some(r) = range {
                if let Ok(v) = HeaderValue::from_str(r) {
                    headers.insert("range", v);
                }
            }
            if let Some(ir) = if_range {
                if let Ok(v) = HeaderValue::from_str(ir) {
                    headers.insert("if-range", v);
                }
            }

            let req = client.get(current.clone()).headers(headers);
            let rx = self.cancel.clone();
            let resp = tokio::select! {
                res = req.send() => res.map_err(|_| EngineErr::Retryable("无法连接下载服务器或代理".into()))?,
                _ = wait_cancel(rx) => return Err(EngineErr::Aborted),
            };

            let code = resp.status().as_u16();
            if matches!(code, 301 | 302 | 303 | 307 | 308) {
                let loc = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| EngineErr::Fatal("重定向缺少目标地址".into()))?;
                let next = current
                    .join(loc)
                    .map_err(|_| EngineErr::Fatal("重定向地址无效".into()))?;
                if !matches!(next.scheme(), "http" | "https") {
                    return Err(EngineErr::Fatal("重定向协议不受支持".into()));
                }
                trusted = trusted && same_origin(&next, &self.origin_url);
                current = next;
                continue;
            }

            if self.browser_file {
                let disp = header_str(&resp, "content-disposition");
                let ctype = header_str(&resp, "content-type").to_ascii_lowercase();
                let is_attach = disp.to_ascii_lowercase().starts_with("attachment");
                if !is_attach
                    && (ctype.starts_with("text/html")
                        || ctype.starts_with("application/xhtml+xml")
                        || ctype.starts_with("application/json"))
                {
                    return Err(EngineErr::Fatal("服务器未返回原文件，请使用浏览器下载".into()));
                }
            }

            return Ok(OpenedResponse {
                response: resp,
                final_url: current,
                trusted,
            });
        }
        Err(EngineErr::Fatal("重定向次数过多".into()))
    }
}

pub fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

pub fn header_str<'a>(resp: &'a Response, key: &str) -> &'a str {
    resp.headers()
        .get(key)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("")
}

pub fn content_length(resp: &Response) -> Option<u64> {
    let raw = header_str(resp, "content-length");
    if raw.is_empty() {
        return None;
    }
    raw.parse::<u64>().ok()
}

pub fn validator(resp: &Response) -> String {
    let etag = header_str(resp, "etag");
    if etag.starts_with('"') && etag.ends_with('"') && etag.len() >= 2 {
        return etag.to_string();
    }
    header_str(resp, "last-modified").to_string()
}

pub fn is_encoded(resp: &Response) -> bool {
    let enc = header_str(resp, "content-encoding").to_ascii_lowercase();
    !enc.is_empty() && enc != "identity"
}

pub fn assert_status(resp: &Response) -> Result<(), EngineErr> {
    let code = resp.status().as_u16();
    if code == 200 || code == 206 {
        return Ok(());
    }
    if matches!(code, 408 | 425 | 429) || code >= 500 {
        Err(EngineErr::Retryable(format!("HTTP {code}")))
    } else {
        Err(EngineErr::Fatal(format!("HTTP {code}")))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
    pub total: Option<u64>,
}

pub fn parse_content_range(resp: &Response) -> Option<ByteRange> {
    let raw = header_str(resp, "content-range");
    let rest = raw.strip_prefix("bytes ")?.trim();
    let (span, total_s) = rest.split_once('/')?;
    let (start_s, end_s) = span.split_once('-')?;
    let start: u64 = start_s.parse().ok()?;
    let end: u64 = end_s.parse().ok()?;
    if start > end {
        return None;
    }
    let total = if total_s == "*" {
        None
    } else {
        let t: u64 = total_s.parse().ok()?;
        if t <= end {
            return None;
        }
        Some(t)
    };
    if let Some(len) = content_length(resp) {
        if len != end - start + 1 {
            return None;
        }
    }
    Some(ByteRange { start, end, total })
}

pub fn fingerprint(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update([0u8]);
    }
    hex::encode(h.finalize())
}

pub fn sanitize_error(err: &EngineErr) -> String {
    let raw = err.to_string();
    let mut out = String::with_capacity(raw.len());
    for word in raw.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        if word.starts_with("http://") || word.starts_with("https://") {
            out.push_str("[URL]");
        } else {
            out.push_str(word);
        }
    }
    out.chars().take(350).collect()
}

pub fn verify_hash(expected: Option<&str>, md5_hex: &str, sha256_hex: &str) -> Result<(), EngineErr> {
    let Ok(Some(norm)) = normalize_expected_hash(expected) else {
        return Ok(());
    };
    if norm == md5_hex || norm == sha256_hex {
        Ok(())
    } else {
        Err(EngineErr::Fatal("文件哈希校验失败".into()))
    }
}
