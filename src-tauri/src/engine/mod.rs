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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use url::Url;

#[derive(Debug, Clone)]
pub enum EngineEvent {
    Ready,
    Retrying(u32),
    StreamProgress {
        verified: u64,
        retained: u64,
        total: u64,
    },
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
    epoch: Instant,
    next_ns: Arc<AtomicU64>,
}

impl RateLimiter {
    pub fn new(initial: u64) -> Self {
        Self {
            rate: Arc::new(AtomicU64::new(initial)),
            epoch: Instant::now(),
            next_ns: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn set(&self, bytes_per_sec: u64) {
        self.rate.store(bytes_per_sec, Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.rate.load(Ordering::Relaxed)
    }

    pub async fn pace(&self, bytes: usize, cancel: &watch::Receiver<bool>) -> Result<(), EngineErr> {
        let mut remaining = bytes;
        while remaining > 0 {
            check_cancel(cancel)?;
            let rate = self.get();
            if rate == 0 {
                return Ok(());
            }
            let slice_cap = ((rate as u128 * 100) / 1000)
                .max(1)
                .min(usize::MAX as u128) as usize;
            let take = remaining.min(slice_cap);
            let cost_ns = ((take as u128 * 1_000_000_000) / rate as u128).max(1) as u64;
            let now_ns = self.epoch.elapsed().as_nanos().min(u64::MAX as u128) as u64;
            let floor_ns = now_ns.saturating_sub(25_000_000);

            let mut cur = self.next_ns.load(Ordering::Relaxed);
            let target_ns = loop {
                let base = cur.max(floor_ns);
                let next = base.saturating_add(cost_ns);
                match self.next_ns.compare_exchange_weak(
                    cur,
                    next,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break next,
                    Err(actual) => cur = actual,
                }
            };

            if target_ns > now_ns {
                let sleep_for = Duration::from_nanos(target_ns - now_ns);
                tokio::select! {
                    _ = tokio::time::sleep(sleep_for) => {}
                    _ = wait_cancel(cancel.clone()) => return Err(EngineErr::Aborted),
                }
            }
            remaining -= take;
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

fn build_client(proxy_url: Option<&str>, verify_https: bool) -> Result<Client, EngineErr> {
    let mut builder = Client::builder()
        .danger_accept_invalid_certs(!verify_https)
        .danger_accept_invalid_hostnames(!verify_https)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .tcp_nodelay(true)
        .http2_adaptive_window(true)
        .pool_idle_timeout(Duration::from_secs(20))
        .pool_max_idle_per_host(16);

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

#[derive(Default, Clone)]
pub struct ClientPool {
    inner: Arc<Mutex<HashMap<(Option<String>, bool), Client>>>,
}

impl ClientPool {
    fn get_or_build(
        &self,
        proxy_url: Option<&str>,
        verify_https: bool,
    ) -> Result<Client, EngineErr> {
        // Never reuse an unchecked TLS connection after verification is re-enabled.
        let key = (proxy_url.map(str::to_owned), verify_https);
        if let Some(c) = self.inner.lock().unwrap().get(&key).cloned() {
            return Ok(c);
        }
        let built = build_client(proxy_url, verify_https)?;
        let mut guard = self.inner.lock().unwrap();
        Ok(guard.entry(key).or_insert_with(|| built).clone())
    }

    pub fn resolve(&self, proxies: &[String], verify_https: bool) -> Result<Vec<Client>, EngineErr> {
        let mut clients = Vec::new();
        for p in proxies {
            if let Ok(c) = self.get_or_build(Some(p), verify_https) {
                clients.push(c);
            }
        }
        if clients.is_empty() {
            clients.push(self.get_or_build(None, verify_https)?);
        }
        Ok(clients)
    }

    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap();
        if !guard.is_empty() {
            guard.clear();
            guard.shrink_to_fit();
        }
    }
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

fn build_preset_headers(custom: &HashMap<String, String>) -> (HeaderMap, HeaderMap) {
    let mut trusted = HeaderMap::with_capacity(custom.len() + 3);
    let mut public = HeaderMap::with_capacity(4);
    trusted.insert("accept-encoding", HeaderValue::from_static("identity"));
    public.insert("accept-encoding", HeaderValue::from_static("identity"));
    for (k, v) in custom {
        if is_blocked_header(k) {
            continue;
        }
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            if is_public_header(k) {
                public.insert(name.clone(), val.clone());
            }
            trusted.insert(name, val);
        }
    }
    (trusted, public)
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
    trusted_headers: HeaderMap,
    public_headers: HeaderMap,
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
    #[cfg(test)]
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
        Self::with_pool(
            &ClientPool::default(),
            proxies,
            true,
            origin_url,
            custom_headers,
            retries,
            browser_file,
            browser_size,
            cancel,
            task_limiter,
            global_limiter,
            event_tx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn with_pool(
        pool: &ClientPool,
        proxies: &[String],
        verify_https: bool,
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
        let clients = pool.resolve(proxies, verify_https)?;
        Ok(Self::from_clients(
            clients,
            origin_url,
            custom_headers,
            retries,
            browser_file,
            browser_size,
            cancel,
            task_limiter,
            global_limiter,
            event_tx,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn from_clients(
        clients: Vec<Client>,
        origin_url: Url,
        custom_headers: HashMap<String, String>,
        retries: u32,
        browser_file: bool,
        browser_size: u64,
        cancel: watch::Receiver<bool>,
        task_limiter: RateLimiter,
        global_limiter: RateLimiter,
        event_tx: tokio::sync::mpsc::UnboundedSender<EngineEvent>,
    ) -> Self {
        let (trusted_headers, public_headers) = build_preset_headers(&custom_headers);
        Self {
            clients,
            origin_url,
            custom_headers,
            trusted_headers,
            public_headers,
            retries,
            browser_file,
            browser_size,
            cancel,
            task_limiter,
            global_limiter,
            announced: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            event_tx,
        }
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
                Err(EngineErr::Retryable(_)) if attempt < self.retries => {
                    attempt += 1;
                    self.backoff(attempt, !self.is_announced()).await?;
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub(super) async fn backoff(&self, attempt: u32, notify: bool) -> Result<(), EngineErr> {
        if notify {
            let _ = self.event_tx.send(EngineEvent::Retrying(attempt));
        }
        let ms = (250u64 << attempt.saturating_sub(1).min(6)).min(5000);
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(ms)) => Ok(()),
            _ = wait_cancel(self.cancel.clone()) => Err(EngineErr::Aborted),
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
            let mut headers = if trusted {
                self.trusted_headers.clone()
            } else {
                self.public_headers.clone()
            };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lock_free_rate_limiter_paces_concurrent_callers_and_cancels() {
        let limiter = RateLimiter::new(100_000); // 100 KB/s
        let (stop_tx, cancel_rx) = watch::channel(false);

        let start = Instant::now();
        let l1 = limiter.clone();
        let c1 = cancel_rx.clone();
        let l2 = limiter.clone();
        let c2 = cancel_rx.clone();
        let (r1, r2) = tokio::join!(l1.pace(8_000, &c1), l2.pace(8_000, &c2));
        assert!(r1.is_ok() && r2.is_ok());
        // 16 KB at 100 KB/s with <=25ms initial burst credit must pace for >= 100ms.
        assert!(start.elapsed() >= Duration::from_millis(100));

        let cancel_start = Instant::now();
        let l3 = limiter.clone();
        let c3 = cancel_rx.clone();
        let waiter = tokio::spawn(async move { l3.pace(500_000, &c3).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        stop_tx.send(true).unwrap();
        let res = waiter.await.unwrap();
        assert!(matches!(res, Err(EngineErr::Aborted)));
        assert!(cancel_start.elapsed() < Duration::from_millis(250));
    }

    #[test]
    fn client_pool_reuses_and_clears_idle_clients() {
        let pool = ClientPool::default();
        let a = pool.resolve(&[], true).unwrap();
        let b = pool.resolve(&[], true).unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(b.len(), 1);
        assert_eq!(pool.inner.lock().unwrap().len(), 1);
        pool.resolve(&[], false).unwrap();
        pool.resolve(&[], true).unwrap();
        assert_eq!(pool.inner.lock().unwrap().len(), 2);
        pool.clear();
        assert!(pool.inner.lock().unwrap().is_empty());
    }
}
