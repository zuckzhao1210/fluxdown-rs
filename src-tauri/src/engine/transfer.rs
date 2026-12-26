use crate::bridge::{Ticket, TicketEvent, TicketReply};
use crate::engine::hls::download_hls;
use crate::engine::output::{CheckpointMeta, ChunkState, Output};
use crate::engine::{
    assert_status, check_cancel, content_length, fingerprint, header_str, is_encoded,
    parse_content_range, validator, EngineErr, EngineEvent, HttpCtx,
};
use crate::model::{parse_content_disposition, sanitize_filename};
use futures_util::{stream::FuturesUnordered, StreamExt};
use reqwest::Response;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const WRITE_BATCH: usize = 512 * 1024;
const MIN_CHUNK_SIZE: u64 = 1024 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

struct ActiveChunk {
    start: u64,
    current: Arc<AtomicU64>,
    end: Arc<AtomicU64>,
    claimed: Option<(Instant, u64)>,
    done: bool,
}

pub struct RangeScheduler {
    chunks: Vec<ActiveChunk>,
    key: String,
    total: u64,
    validator: String,
}

impl RangeScheduler {
    fn from_initial(key: String, total: u64, validator: String, threads: u32) -> Self {
        let parallel = threads.clamp(1, 32) as u64;
        let max_by_size = (total / MIN_CHUNK_SIZE).max(1);
        let count = parallel.min(max_by_size);
        let base = total / count;
        let rem = total % count;
        let mut chunks = Vec::with_capacity(count as usize);
        let mut cursor = 0u64;
        for i in 0..count {
            let size = base + u64::from(i < rem);
            let start = cursor;
            let end = start + size;
            cursor = end;
            chunks.push(ActiveChunk {
                start,
                current: Arc::new(AtomicU64::new(start)),
                end: Arc::new(AtomicU64::new(end)),
                claimed: None,
                done: false,
            });
        }
        Self {
            chunks,
            key,
            total,
            validator,
        }
    }

    fn from_checkpoint(mut meta: CheckpointMeta, new_key: String) -> Option<Self> {
        if meta.chunks.is_empty() || meta.total == 0 {
            return None;
        }
        let mut chunks = Vec::with_capacity(meta.chunks.len());
        // A stolen suffix is appended after the original ranges, also in older checkpoints.
        meta.chunks.sort_unstable_by_key(|c| c.start);
        let mut expected = 0u64;
        for c in meta.chunks {
            if c.start != expected || c.current < c.start || c.current > c.end {
                return None;
            }
            expected = c.end;
            chunks.push(ActiveChunk {
                start: c.start,
                current: Arc::new(AtomicU64::new(c.current)),
                end: Arc::new(AtomicU64::new(c.end)),
                claimed: None,
                done: c.current == c.end,
            });
        }
        if expected != meta.total {
            return None;
        }
        Some(Self {
            chunks,
            key: new_key,
            total: meta.total,
            validator: meta.validator,
        })
    }

    fn claim_next(
        &mut self,
        latency: Duration,
    ) -> Option<(usize, u64, Arc<AtomicU64>, Arc<AtomicU64>)> {
        if let Some((idx, c)) = self
            .chunks
            .iter_mut()
            .enumerate()
            .find(|(_, c)| !c.done && c.claimed.is_none())
        {
            let cur = c.current.load(Ordering::Acquire);
            if cur >= c.end.load(Ordering::Acquire) {
                c.done = true;
            } else {
                c.claimed = Some((Instant::now(), cur));
                return Some((idx, c.start, c.current.clone(), c.end.clone()));
            }
        }

        // Prefer the longest estimated tail. Avoid another request when it would
        // take longer to open than the time saved by splitting the transfer.
        let mut best = None;
        let mut longest = 0.0;
        for (idx, c) in self.chunks.iter().enumerate() {
            let Some((started, initial)) = c.claimed else {
                continue;
            };
            // A freshly opened connection has no meaningful rate sample yet.
            if started.elapsed() < PROGRESS_INTERVAL {
                continue;
            }
            let cur = c.current.load(Ordering::Acquire);
            let end = c.end.load(Ordering::Acquire);
            let rem = end.saturating_sub(cur);
            if rem < MIN_CHUNK_SIZE {
                continue;
            }
            let elapsed = started.elapsed().as_secs_f64();
            let received = cur.saturating_sub(initial);
            // One uncommitted write batch may already be on its way to disk.
            let rate = received.max(WRITE_BATCH as u64) as f64 / elapsed;
            let seconds = rem as f64 / rate;
            if seconds > longest && seconds > 2.0 * latency.as_secs_f64() {
                best = Some((idx, cur, end));
                longest = seconds;
            }
        }
        let (victim_idx, cur, old_end) = best?;
        let mid = cur + (old_end - cur) / 2;
        self.chunks[victim_idx].end.store(mid, Ordering::Release);

        let new_idx = self.chunks.len();
        let current = Arc::new(AtomicU64::new(mid));
        let end = Arc::new(AtomicU64::new(old_end));
        self.chunks.push(ActiveChunk {
            start: mid,
            current: current.clone(),
            end: end.clone(),
            claimed: Some((Instant::now(), mid)),
            done: false,
        });
        Some((new_idx, mid, current, end))
    }

    fn release(&mut self, idx: usize) {
        if let Some(c) = self.chunks.get_mut(idx) {
            c.claimed = None;
            if c.current.load(Ordering::Acquire) >= c.end.load(Ordering::Acquire) {
                c.done = true;
            }
        }
    }

    fn snapshot(&self) -> (u64, Vec<f32>, CheckpointMeta) {
        let mut done = 0u64;
        let mut parts = Vec::with_capacity(self.chunks.len());
        let mut saved = Vec::with_capacity(self.chunks.len());
        for c in &self.chunks {
            let cur = c.current.load(Ordering::Acquire);
            let end = c.end.load(Ordering::Acquire);
            let span = end.saturating_sub(c.start);
            let completed = cur.saturating_sub(c.start).min(span);
            done += completed;
            parts.push(if span == 0 {
                1.0
            } else {
                completed as f32 / span as f32
            });
            saved.push(ChunkState {
                start: c.start,
                current: cur.min(end),
                end,
            });
        }
        saved.sort_unstable_by_key(|c| c.start);
        let meta = CheckpointMeta {
            key: self.key.clone(),
            total: self.total,
            validator: self.validator.clone(),
            chunks: saved,
            hls_index: 0,
            hls_offset: 0,
        };
        (done, parts, meta)
    }
}

pub struct TransferJob {
    pub path: PathBuf,
    pub threads: u32,
    pub expected_hash: Option<String>,
    pub hls_variant: Option<usize>,
    pub has_custom_name: bool,
    pub ticket: Option<Ticket>,
}

pub async fn run_transfer(http: HttpCtx, job: TransferJob) {
    let mut out = Output::new(job.path.clone());
    if let Err(e) = out.prepare(None) {
        let _ = http.event_tx.send(EngineEvent::Error(e.to_string()));
        return;
    }

    let res = execute_transfer(&http, &mut out, &job).await;
    match res {
        Ok(true) => {
            match out.publish(job.expected_hash.as_deref(), &http.cancel).await {
                Ok((size, md5, sha256)) => {
                    let _ = http.event_tx.send(EngineEvent::Done { size, md5, sha256 });
                }
                Err(EngineErr::Aborted) => {
                    let _ = http.event_tx.send(EngineEvent::Stopped);
                }
                Err(e) => {
                    let _ = http.event_tx.send(EngineEvent::Error(crate::engine::sanitize_error(&e)));
                }
            }
        }
        Ok(false) => {
            out.close();
            let _ = http.event_tx.send(EngineEvent::Stopped);
        }
        Err(EngineErr::Aborted) => {
            out.close();
            let _ = http.event_tx.send(EngineEvent::Stopped);
        }
        Err(e) => {
            out.close();
            let _ = http.event_tx.send(EngineEvent::Error(crate::engine::sanitize_error(&e)));
        }
    }
}

async fn execute_transfer(
    http: &HttpCtx,
    out: &mut Output,
    job: &TransferJob,
) -> Result<bool, EngineErr> {
    let result = download_http(http, out, job).await;
    match result {
        Ok(()) => Ok(true),
        Err(EngineErr::Aborted) => Ok(false),
        Err(err) => {
            if !http.is_announced() && http.browser_file {
                if let Some(ref ticket) = job.ticket {
                    if ticket.stream {
                        browser_stream_download(http, out, ticket).await?;
                        return Ok(true);
                    }
                }
            }
            Err(err)
        }
    }
}

fn is_hls_response(resp: &Response, final_url: &url::Url) -> bool {
    let path_lower = final_url.path().to_ascii_lowercase();
    if path_lower.ends_with(".m3u8") {
        return true;
    }
    let ctype = header_str(resp, "content-type").to_ascii_lowercase();
    ctype.contains("mpegurl")
}

fn maybe_emit_filename(http: &HttpCtx, resp: &Response, final_url: &url::Url, job: &TransferJob) {
    if job.has_custom_name {
        return;
    }
    let disp = header_str(resp, "content-disposition");
    if let Some(raw_name) = parse_content_disposition(disp) {
        let clean = sanitize_filename(final_url.as_str(), Some(&raw_name));
        if !clean.is_empty() {
            let _ = http.event_tx.send(EngineEvent::Filename(clean));
        }
    }
}

enum ProbeOutcome {
    Stream(Response),
    Hls,
    Full,
    Ranges {
        final_url: url::Url,
        trusted: bool,
        total: u64,
        token: String,
    },
}

async fn download_http(
    http: &HttpCtx,
    out: &mut Output,
    job: &TransferJob,
) -> Result<(), EngineErr> {
    if http
        .origin_url
        .path()
        .to_ascii_lowercase()
        .ends_with(".m3u8")
    {
        return download_hls(http, out, job.hls_variant).await;
    }

    let probe = http
        .retry(|| async {
            // Generated GitHub archives ignore Range. Start their actual GET immediately.
            let archive = http.origin_url.host_str() == Some("codeload.github.com")
                && matches!(
                    http.origin_url.path_segments().and_then(|mut p| p.nth(2)),
                    Some("zip" | "tar.gz" | "legacy.zip" | "legacy.tar.gz")
                );
            let range = (!archive).then_some("bytes=0-0");
            let opened = http.open(&http.origin_url, range, None).await?;
            let code = opened.response.status().as_u16();
            if range.is_some() && matches!(code, 400 | 403 | 405 | 416 | 501) {
                return Ok(ProbeOutcome::Full);
            }
            assert_status(&opened.response)?;
            maybe_emit_filename(http, &opened.response, &opened.final_url, job);
            if is_hls_response(&opened.response, &opened.final_url) {
                return Ok(ProbeOutcome::Hls);
            }
            if code == 200 {
                return Ok(ProbeOutcome::Stream(opened.response));
            }
            let br = parse_content_range(&opened.response);
            let encoded = is_encoded(&opened.response);
            match br {
                Some(r) if !encoded && r.start == 0 && r.end == 0 && r.total.is_some() => {
                    let token = validator(&opened.response);
                    let final_url = opened.final_url;
                    let trusted = opened.trusted;
                    let total = r.total.unwrap();
                    let _ = tokio::time::timeout(
                        Duration::from_millis(400),
                        opened.response.bytes(),
                    )
                    .await;
                    http.announce()?;
                    Ok(ProbeOutcome::Ranges {
                        final_url,
                        trusted,
                        total,
                        token,
                    })
                }
                _ => Ok(ProbeOutcome::Full),
            }
        })
        .await?;

    match probe {
        ProbeOutcome::Stream(response) => single_stream(http, out, Some(response)).await,
        ProbeOutcome::Hls => download_hls(http, out, job.hls_variant).await,
        ProbeOutcome::Ranges {
            final_url,
            trusted,
            total,
            token,
        } => {
            match download_ranges(http, out, &final_url, trusted, total, &token, job.threads).await
            {
                Ok(()) => Ok(()),
                Err(EngineErr::FullDownloadRequired) => single_stream(http, out, None).await,
                Err(e) => Err(e),
            }
        }
        ProbeOutcome::Full => single_stream(http, out, None).await,
    }
}

// Coalesce network frames before crossing the blocking file-I/O boundary.
// Never buffer more than one write per range. Only published writes advance
// checkpoint positions, including on interrupted responses.
struct BufferedBody {
    response: Response,
    pending: bytes::Bytes,
    failed: bool,
}

impl BufferedBody {
    fn new(response: Response) -> Self {
        Self {
            response,
            pending: bytes::Bytes::new(),
            failed: false,
        }
    }

    async fn read(&mut self, http: &HttpCtx, remaining: u64) -> Result<bytes::Bytes, EngineErr> {
        let capacity = remaining.min(WRITE_BATCH as u64) as usize;
        let mut buf = Vec::new();
        let start = Instant::now();
        while buf.len() < capacity {
            check_cancel(&http.cancel)?;
            if self.pending.is_empty() {
                if self.failed {
                    return Err(EngineErr::Retryable("传输中断，响应数据不完整".into()));
                }
                // Flush a short burst even if the next network frame stalls.
                let read = tokio::select! {
                    result = self.response.chunk() => result,
                    _ = crate::engine::wait_cancel(http.cancel.clone()) => return Err(EngineErr::Aborted),
                    _ = tokio::time::sleep_until((start + PROGRESS_INTERVAL).into()), if !buf.is_empty() => break,
                };
                match read {
                    Ok(Some(data)) => self.pending = data,
                    Ok(None) => break,
                    Err(_) => {
                        self.failed = true;
                        if !buf.is_empty() {
                            break;
                        }
                        continue;
                    }
                }
            }
            let n = self.pending.len().min(capacity - buf.len());
            http.pace(n).await?;
            if buf.is_empty() {
                if n >= 64 * 1024 || n == capacity {
                    return Ok(self.pending.split_to(n));
                }
                buf.reserve_exact(capacity);
            }
            buf.extend_from_slice(&self.pending.split_to(n));
            if start.elapsed() >= PROGRESS_INTERVAL {
                break;
            }
        }
        Ok(buf.into())
    }
}

#[derive(Default)]
struct StreamCursor {
    verified: u64,
    retained: u64,
    total: Option<u64>,
    identity: Option<(url::Url, String)>,
}

impl StreamCursor {
    fn report(&self, http: &HttpCtx) {
        let _ = http.event_tx.send(EngineEvent::StreamProgress {
            verified: self.verified,
            retained: self.retained,
            total: self.total.unwrap_or(0),
        });
    }

    fn suffix_total(&self, resp: &Response) -> Option<u64> {
        let (url, etag) = self.identity.as_ref()?;
        let range = parse_content_range(resp)?;
        let total = range.total?;
        (resp.status().as_u16() == 206
            && resp.url() == url
            && !is_encoded(resp)
            && header_str(resp, "etag") == etag
            && range.start == self.verified
            && range.end.checked_add(1) == Some(total)
            && self.total.is_none_or(|old| old == total))
        .then_some(total)
    }

    async fn reopen(&mut self, http: &HttpCtx) -> Result<Response, EngineErr> {
        // Only splice a suffix onto bytes from the same URL and strong ETag.
        let partial = self.verified > 0 && self.total != Some(self.verified);
        if let Some((_, etag)) = self.identity.as_ref().filter(|_| partial) {
            let range = format!("bytes={}-", self.verified);
            let resp = http
                .open(&http.origin_url, Some(&range), Some(etag))
                .await?
                .response;
            match resp.status().as_u16() {
                200 => return Ok(resp),
                206 => {
                    if let Some(total) = self.suffix_total(&resp) {
                        self.total = Some(total);
                        self.retained = self.retained.min(total);
                        return Ok(resp);
                    }
                }
                400 | 403 | 405 | 412 | 416 | 501 => {}
                _ => assert_status(&resp)?,
            }
        }
        let full = http.open(&http.origin_url, None, None).await?.response;
        if full.status().as_u16() == 206 {
            return Err(EngineErr::Fatal("服务器返回了不完整的文件".into()));
        }
        Ok(full)
    }

    async fn receive(
        &mut self,
        http: &HttpCtx,
        out: &Output,
        first: Option<Response>,
    ) -> Result<(), EngineErr> {
        let resp = match first {
            Some(resp) => resp,
            None => self.reopen(http).await?,
        };
        assert_status(&resp)?;
        if resp.status().as_u16() == 200 {
            if !header_str(&resp, "content-range").is_empty() {
                return Err(EngineErr::Fatal("服务器返回了不完整的文件".into()));
            }
            let token = header_str(&resp, "etag");
            self.identity = (!is_encoded(&resp)
                && token.len() >= 2
                && token.starts_with('"')
                && token.ends_with('"'))
            .then(|| (resp.url().clone(), token.to_owned()));
            self.total = if is_encoded(&resp) {
                None
            } else {
                content_length(&resp)
            };
            if let Some(total) = self.total {
                out.check_space(total)?;
            }
            self.verified = 0;
            // A preallocated multi-range file can contain holes, never count it as a prefix.
            if out.meta_path.exists() {
                out.reset()?;
            }
            self.retained = out.temp_len().min(self.total.unwrap_or(u64::MAX));
        }
        http.announce()?;
        self.report(http);
        let mut last_emit = Instant::now();
        let mut body = BufferedBody::new(resp);
        loop {
            let chunk = body.read(http, u64::MAX).await?;
            if chunk.is_empty() {
                break;
            }
            let next = self.verified + chunk.len() as u64;
            if self.total.is_some_and(|size| next > size) {
                return Err(EngineErr::Retryable("响应超出文件长度".into()));
            }
            let overlap = (self.retained.min(next) - self.verified) as usize;
            let mut skip = overlap;
            if overlap > 0
                && !out
                    .matches_at(self.verified, chunk.slice(..overlap))
                    .await?
            {
                // The representation changed. Only the already compared prefix is valid.
                out.set_len(self.verified)?;
                self.retained = self.verified;
                skip = 0;
            }
            if skip < chunk.len() {
                out.write_at(self.verified + skip as u64, chunk.slice(skip..))
                    .await?;
            }
            self.verified = next;
            self.retained = self.retained.max(next);
            if last_emit.elapsed() >= PROGRESS_INTERVAL {
                self.report(http);
                last_emit = Instant::now();
            }
        }
        if self.total.is_some_and(|expected| self.verified != expected) {
            return Err(EngineErr::Retryable("文件长度不符".into()));
        }
        out.set_len(self.verified)?;
        self.retained = self.verified;
        self.total = Some(self.verified);
        self.report(http);
        Ok(())
    }
}

async fn single_stream(
    http: &HttpCtx,
    out: &Output,
    mut first: Option<Response>,
) -> Result<(), EngineErr> {
    let mut cursor = StreamCursor::default();
    let mut attempt = 0;
    loop {
        check_cancel(&http.cancel)?;
        match cursor.receive(http, out, first.take()).await {
            Err(EngineErr::Retryable(_)) if attempt < http.retries => {
                if cursor.retained > 0 {
                    cursor.report(http);
                }
                attempt += 1;
                http.backoff(attempt, true).await?;
            }
            result => {
                if result.is_err() && cursor.retained > 0 {
                    cursor.report(http);
                }
                return result;
            }
        }
    }
}

struct Concurrency {
    max: usize,
    target: usize,
    sampled: Instant,
    bytes: u64,
    rate: Option<f64>,
    cooling: bool,
}

impl Concurrency {
    fn new(threads: u32, bytes: u64) -> Self {
        let max = threads.clamp(1, 32) as usize;
        Self {
            max,
            target: max.min(4),
            sampled: Instant::now(),
            bytes,
            rate: None,
            cooling: false,
        }
    }

    // Change admission only. Never interrupt a range that is already writing.
    fn busy(&mut self) {
        self.target = (self.target / 2).max(1);
        self.cooling = true;
    }

    fn sample(&mut self, done: u64, elapsed: Duration) {
        let rate = done.saturating_sub(self.bytes) as f64 / elapsed.as_secs_f64();
        if self.cooling {
            self.cooling = false;
        } else if rate > 0.0 {
            match self.rate {
                Some(prev) if rate < prev * 0.8 => self.target = (self.target - 1).max(1),
                Some(prev) if rate <= prev * 1.05 => {}
                _ => self.target = (self.target * 2).min(self.max),
            }
        }
        self.rate = Some(rate);
        self.bytes = done;
        self.sampled = Instant::now();
    }
}

struct RangeSource<'a> {
    http: &'a HttpCtx,
    final_url: &'a url::Url,
    token: &'a str,
    total: u64,
    direct: AtomicBool,
    busy: AtomicBool,
    aborted: AtomicBool,
    latency_us: AtomicU64,
}

impl RangeSource<'_> {
    async fn open(&self, start: u64, end: u64) -> Result<Response, EngineErr> {
        let range = format!("bytes={start}-{}", end - 1);
        let if_range = (!self.token.is_empty()).then_some(self.token);
        let mut direct = self.direct.load(Ordering::Relaxed);
        loop {
            let url = if direct {
                self.final_url
            } else {
                &self.http.origin_url
            };
            let started = Instant::now();
            let result = self.http.open(url, Some(&range), if_range).await;
            match result {
                Err(EngineErr::Aborted) => return Err(EngineErr::Aborted),
                Err(e) if !direct => return Err(e),
                Err(_) => {}
                Ok(opened) => {
                    let resp = opened.response;
                    let code = resp.status().as_u16();
                    if matches!(code, 429 | 503) {
                        self.busy.store(true, Ordering::Relaxed);
                    }
                    let expired = direct && matches!(code, 401 | 403 | 404 | 410);
                    if !expired && !matches!(code, 403 | 416) {
                        assert_status(&resp)?;
                    }
                    let valid = code == 206
                        && !is_encoded(&resp)
                        && parse_content_range(&resp).is_some_and(|r| {
                            r.start == start && r.end == end - 1 && r.total == Some(self.total)
                        })
                        && validator(&resp) == self.token;
                    if valid {
                        self.latency_us
                            .store(started.elapsed().as_micros() as u64, Ordering::Relaxed);
                        return Ok(resp);
                    }
                    if !direct {
                        return Err(EngineErr::FullDownloadRequired);
                    }
                }
            }
            // Expiring signed links must be refreshed through the original redirect chain.
            self.direct.store(false, Ordering::Relaxed);
            direct = false;
        }
    }

    async fn fetch(
        &self,
        out: &Output,
        idx: usize,
        current: Arc<AtomicU64>,
        end: Arc<AtomicU64>,
    ) -> (usize, Result<(), EngineErr>) {
        let result = self
            .http
            .retry(|| async {
                if self.aborted.load(Ordering::Relaxed) {
                    return Err(EngineErr::Aborted);
                }
                let mut read_pos = current.load(Ordering::Acquire);
                let bound = end.load(Ordering::Acquire);
                if read_pos >= bound {
                    return Ok(());
                }
                let mut body = BufferedBody::new(self.open(read_pos, bound).await?);
                let mut inflight: Option<tokio::task::JoinHandle<Result<u64, EngineErr>>> = None;
                let mut loop_err: Option<EngineErr> = None;

                while read_pos < end.load(Ordering::Acquire) {
                    if self.aborted.load(Ordering::Relaxed) {
                        loop_err = Some(EngineErr::Aborted);
                        break;
                    }
                    let rem = end.load(Ordering::Acquire).saturating_sub(read_pos);
                    if rem == 0 {
                        break;
                    }
                    match body.read(self.http, rem).await {
                        Ok(data) if data.is_empty() => {
                            loop_err = Some(EngineErr::Retryable("分段数据不完整".into()));
                            break;
                        }
                        Ok(data) => {
                            if let Some(prev) = inflight.take() {
                                match prev.await {
                                    Ok(Ok(committed)) => current.store(committed, Ordering::Release),
                                    Ok(Err(e)) => {
                                        loop_err = Some(e);
                                        break;
                                    }
                                    Err(e) => {
                                        loop_err = Some(EngineErr::Fatal(format!("写入任务异常: {e}")));
                                        break;
                                    }
                                }
                            }
                            let cur_end = end.load(Ordering::Acquire);
                            if read_pos >= cur_end {
                                break;
                            }
                            let allowed = (cur_end - read_pos) as usize;
                            let slice = if data.len() > allowed {
                                data.slice(..allowed)
                            } else {
                                data
                            };
                            let write_pos = read_pos;
                            read_pos += slice.len() as u64;
                            match out.spawn_write_at(write_pos, slice) {
                                Ok(h) => inflight = Some(h),
                                Err(e) => {
                                    loop_err = Some(e);
                                    break;
                                }
                            }
                        }
                        Err(e) => {
                            loop_err = Some(e);
                            break;
                        }
                    }
                }

                if let Some(prev) = inflight.take() {
                    match prev.await {
                        Ok(Ok(committed)) => current.store(committed, Ordering::Release),
                        Ok(Err(e)) if loop_err.is_none() => loop_err = Some(e),
                        Err(e) if loop_err.is_none() => {
                            loop_err = Some(EngineErr::Fatal(format!("写入任务异常: {e}")));
                        }
                        _ => {}
                    }
                }

                match loop_err {
                    Some(e) => Err(e),
                    None => Ok(()),
                }
            })
            .await;
        (idx, result)
    }
}

async fn download_ranges(
    http: &HttpCtx,
    out: &Output,
    final_url: &url::Url,
    trusted: bool,
    total: u64,
    token: &str,
    threads: u32,
) -> Result<(), EngineErr> {
    let key = if token.is_empty() {
        String::new()
    } else {
        fingerprint(&[
            "range-v2",
            http.origin_url.as_str(),
            final_url.as_str(),
            token,
            &total.to_string(),
        ])
    };

    let restored = out.load_meta().and_then(|meta| {
        let same_key = !key.is_empty() && meta.key == key;
        let url_updated_match = !token.is_empty() && meta.validator == token && meta.total == total;
        if (same_key || url_updated_match) && out.temp_len() <= total {
            RangeScheduler::from_checkpoint(meta, key.clone())
        } else {
            None
        }
    });

    let scheduler = if let Some(s) = restored {
        s
    } else {
        out.check_space(total)?;
        out.reset()?;
        out.set_len(total)?;
        RangeScheduler::from_initial(key, total, token.to_string(), threads)
    };

    let (init_done, init_parts, init_meta) = scheduler.snapshot();
    let _ = http.event_tx.send(EngineEvent::Progress {
        done: init_done,
        total,
        parts: init_parts,
    });
    out.save_checkpoint(&init_meta, true).await?;

    let source = RangeSource {
        http,
        final_url,
        token,
        total,
        // Returning to the original host through an untrusted redirect must
        // never restore the headers stripped earlier in the chain.
        direct: AtomicBool::new(
            final_url != &http.origin_url
                && (trusted || !crate::engine::same_origin(final_url, &http.origin_url)),
        ),
        busy: AtomicBool::new(false),
        aborted: AtomicBool::new(false),
        latency_us: AtomicU64::new(0),
    };
    let mut control = Concurrency::new(threads, init_done);
    let mut scheduler = scheduler;
    // All requests borrow the output. Drain in-flight writes before saving
    // the final checkpoint, closing the file or falling back to one stream.
    let mut active = FuturesUnordered::new();
    let mut error = None;
    let mut tick = tokio::time::interval(PROGRESS_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if source.busy.swap(false, Ordering::Relaxed) {
            control.busy();
        }
        while error.is_none() && !*http.cancel.borrow() && active.len() < control.target {
            let latency = Duration::from_micros(source.latency_us.load(Ordering::Relaxed));
            let Some((idx, _, current, end)) = scheduler.claim_next(latency) else {
                break;
            };
            active.push(source.fetch(out, idx, current, end));
        }
        if active.is_empty() {
            break;
        }
        tokio::select! {
            Some((idx, result)) = active.next() => {
                scheduler.release(idx);
                if let Err(e) = result {
                    source.aborted.store(true, Ordering::Relaxed);
                    error.get_or_insert(e);
                } else if control.rate.is_none() && !control.cooling {
                    control.target = (control.target + 1).min(control.max);
                }
            }
            _ = tick.tick(), if error.is_none() => {
                let (done, parts, meta) = scheduler.snapshot();
                let elapsed = control.sampled.elapsed();
                if elapsed >= Duration::from_millis(200) {
                    control.sample(done, elapsed);
                }
                let _ = http.event_tx.send(EngineEvent::Progress {done, total, parts});
                let _ = out.save_checkpoint(&meta, false).await;
            }
        }
    }

    let (done, parts, meta) = scheduler.snapshot();
    out.save_checkpoint(&meta, true).await?;
    let _ = http
        .event_tx
        .send(EngineEvent::Progress { done, total, parts });
    if let Some(err) = error {
        return Err(err);
    }
    check_cancel(&http.cancel)?;
    Ok(())
}

fn request_chunk(ticket: &Ticket) -> Result<(), EngineErr> {
    ticket
        .reply_tx
        .send(TicketReply::Pull)
        .map_err(|_| EngineErr::Fatal("浏览器连接已断开".into()))
}

async fn receive_chunk(
    http: &HttpCtx,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<TicketEvent>,
) -> Result<Vec<u8>, EngineErr> {
    loop {
        let event = tokio::select! {
            chunk = rx.recv() => chunk,
            _ = crate::engine::wait_cancel(http.cancel.clone()) => return Err(EngineErr::Aborted),
        };
        match event {
            Some(TicketEvent::Chunk(Some(bytes))) => return Ok(bytes),
            Some(TicketEvent::Chunk(None)) => {
                return Err(EngineErr::Fatal("浏览器读取附件失败".into()));
            }
            Some(TicketEvent::Lost) | None => {
                return Err(EngineErr::Fatal("浏览器连接已断开".into()));
            }
            Some(TicketEvent::Commit) => continue,
        }
    }
}

async fn browser_stream_download(
    http: &HttpCtx,
    out: &Output,
    ticket: &Ticket,
) -> Result<(), EngineErr> {
    let total = http.browser_size;
    let mut rx = ticket.event_rx.lock().await;

    request_chunk(ticket)?;
    let first = receive_chunk(http, &mut rx).await?;
    if first.is_empty() || (total > 0 && first.len() as u64 > total) {
        return Err(EngineErr::Fatal("浏览器附件长度不符".into()));
    }

    http.announce()?;
    // Chrome rejects pulls while it is cancelling the paused original download.
    let confirmation = tokio::select! {
        event = rx.recv() => event,
        _ = crate::engine::wait_cancel(http.cancel.clone()) => return Err(EngineErr::Aborted),
    };
    match confirmation {
        Some(TicketEvent::Commit) => {}
        Some(TicketEvent::Lost) | None => {
            return Err(EngineErr::Fatal("浏览器连接已断开".into()));
        }
        Some(TicketEvent::Chunk(_)) => {
            return Err(EngineErr::Fatal("浏览器未确认接管".into()));
        }
    }
    out.reset()?;

    let mut done = 0u64;
    let mut cur = first;
    let mut last_emit = Instant::now();
    while !cur.is_empty() {
        check_cancel(&http.cancel)?;
        if total > 0 && done + cur.len() as u64 > total {
            return Err(EngineErr::Fatal("浏览器附件长度不符".into()));
        }
        http.pace(cur.len()).await?;
        let n = cur.len() as u64;
        // The browser accepts pulls only after Commit. Keep one pull in flight
        // while the previous frame is written and always await that write.
        request_chunk(ticket)?;
        out.write_at(done, cur).await?;
        done += n;
        if last_emit.elapsed().as_millis() >= 100 {
            last_emit = Instant::now();
            let ratio = if total > 0 {
                done as f32 / total as f32
            } else {
                0.0
            };
            let _ = http.event_tx.send(EngineEvent::Progress {
                done,
                total,
                parts: vec![ratio],
            });
        }
        cur = receive_chunk(http, &mut rx).await?;
    }

    if total > 0 && done != total {
        return Err(EngineErr::Fatal("浏览器附件长度不符".into()));
    }
    let _ = http.event_tx.send(EngineEvent::Progress {
        done,
        total: done,
        parts: vec![1.0],
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::RateLimiter;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::{mpsc, watch};

    async fn replay_responses(
        responses: Vec<&'static str>,
        expected: &[u8],
    ) -> (Vec<String>, Vec<EngineEvent>) {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/archive", server.local_addr().unwrap());
        let serve = tokio::spawn(async move {
            let mut requests = Vec::new();
            for response in responses {
                let (socket, _) = server.accept().await.unwrap();
                let mut io = BufReader::new(socket);
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    assert!(io.read_line(&mut request).await.unwrap() > 0);
                }
                requests.push(request.to_lowercase());
                io.get_mut().write_all(response.as_bytes()).await.unwrap();
                io.get_mut().shutdown().await.unwrap();
            }
            requests
        });
        let path = std::env::temp_dir().join(format!("flux-stream-{}.bin", uuid::Uuid::new_v4()));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_cancel, cancel) = watch::channel(false);
        let http = HttpCtx::new(
            &[],
            url.parse().unwrap(),
            HashMap::new(),
            2,
            false,
            0,
            cancel,
            RateLimiter::new(0),
            RateLimiter::new(0),
            tx,
        )
        .unwrap();
        let job = TransferJob {
            path: path.clone(),
            threads: 8,
            expected_hash: None,
            hls_variant: None,
            has_custom_name: true,
            ticket: None,
        };
        let requests = tokio::time::timeout(Duration::from_secs(6), async {
            run_transfer(http, job).await;
            serve.await.unwrap()
        })
        .await
        .unwrap();
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let EngineEvent::Error(err) = &ev {
                panic!("{err}");
            }
            events.push(ev);
        }
        assert!(matches!(events.last(), Some(EngineEvent::Done { .. })));
        let data = std::fs::read(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(data, expected);
        (requests, events)
    }

    const CUT: &str = "HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Length: 6\r\n\r\nabc";

    #[tokio::test]
    async fn interrupted_single_resumes_verified_suffix() {
        let (req, events) = replay_responses(vec![
            CUT,
            "HTTP/1.1 206 Partial Content\r\nETag: \"v1\"\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\n\r\ndef",
        ], b"abcdef").await;
        assert!(req[1].contains("range: bytes=3-\r\n"));
        assert!(req[1].contains("if-range: \"v1\""));
        assert!(events
            .iter()
            .any(|ev| matches!(ev, EngineEvent::Retrying(1))));
    }

    #[tokio::test]
    async fn ignored_resume_range_reuses_full_response() {
        let (req, events) = replay_responses(
            vec![CUT, "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabcdef"],
            b"abcdef",
        )
        .await;
        assert!(req[1].contains("range: bytes=3-\r\n"));
        assert!(events.iter().any(|ev| matches!(
            ev,
            EngineEvent::StreamProgress {
                verified: 0,
                retained: 3,
                total: 6
            }
        )));
    }

    #[tokio::test]
    async fn wrong_resume_offset_never_splices_the_response() {
        let (req, _) = replay_responses(vec![
            CUT,
            "HTTP/1.1 206 Partial Content\r\nETag: \"v1\"\r\nContent-Range: bytes 2-5/6\r\nContent-Length: 4\r\n\r\noops",
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabcdef",
        ], b"abcdef").await;
        assert!(!req[2].contains("range:"));
    }

    #[tokio::test]
    async fn changed_validator_discards_suffix_and_replaces_shorter_file() {
        let (req, _) = replay_responses(vec![
            CUT,
            "HTTP/1.1 206 Partial Content\r\nETag: \"v2\"\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\n\r\nxyz",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nxy",
        ], b"xy").await;
        assert!(!req[2].contains("range:"));
    }

    #[tokio::test]
    async fn chunked_replay_retains_prefix_without_trusting_weak_etag() {
        let (req, events) = replay_responses(
            vec![
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nETag: W/\"v1\"\r\n\r\n3\r\nabc\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6\r\nabcdef\r\n0\r\n\r\n",
        ],
            b"abcdef",
        )
        .await;
        assert!(!req[1].contains("range:"));
        assert!(events.iter().any(|ev| matches!(
            ev,
            EngineEvent::StreamProgress {
                verified: 0,
                retained: 3,
                total: 0
            }
        )));
    }

    #[tokio::test]
    async fn short_burst_is_written_before_server_resumes_and_pause_interrupts_stall() {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/slow", server.local_addr().unwrap());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (stop, cancel) = watch::channel(false);
        let http = HttpCtx::new(
            &[],
            url.parse().unwrap(),
            HashMap::new(),
            1,
            false,
            0,
            cancel,
            RateLimiter::new(0),
            RateLimiter::new(0),
            tx,
        )
        .unwrap();
        let path = std::env::temp_dir().join(format!("flux-stall-{}.bin", uuid::Uuid::new_v4()));
        let transfer = tokio::spawn(run_transfer(
            http,
            TransferJob {
                path: path.clone(),
                threads: 1,
                expected_hash: None,
                hls_variant: None,
                has_custom_name: true,
                ticket: None,
            },
        ));
        tokio::time::timeout(Duration::from_secs(4), async {
            let (mut socket, _) = server.accept().await.unwrap();
            socket.readable().await.unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n")
                .await
                .unwrap();
            loop {
                if let EngineEvent::StreamProgress {
                    verified: 3,
                    total: 0,
                    ..
                } = rx.recv().await.unwrap()
                {
                    break;
                }
            }
            stop.send(true).unwrap();
            transfer.await.unwrap();
        })
        .await
        .unwrap();
        assert!(!path.exists());
        assert_eq!(
            std::fs::read(Output::new(path.clone()).temp_path).unwrap(),
            b"abc"
        );
        crate::engine::output::cleanup(&path);
    }

    #[tokio::test]
    async fn browser_stream_waits_for_commit_before_second_pull() {
        let (reply_tx, mut replies) = mpsc::unbounded_channel();
        let (events, event_rx) = mpsc::unbounded_channel();
        let ticket = Ticket {
            offer: crate::model::Offer {
                id: "test".into(),
                name: "test.pdf".into(),
                url: "https://example.test/test.pdf".into(),
                source: "auto".into(),
                size: 6,
            },
            headers: HashMap::new(),
            stream: true,
            reply_tx,
            event_rx: Arc::new(tokio::sync::Mutex::new(event_rx)),
        };
        let (tx, mut engine) = mpsc::unbounded_channel();
        let (_cancel, cancel_rx) = watch::channel(false);
        let http = HttpCtx::new(
            &[], ticket.offer.url.parse().unwrap(), HashMap::new(), 0, true,
            ticket.offer.size, cancel_rx, RateLimiter::new(0), RateLimiter::new(0), tx,
        ).unwrap();
        let path = std::env::temp_dir().join(format!("flux_{}.pdf", uuid::Uuid::new_v4()));
        let mut out = Output::new(path);
        out.prepare(None).unwrap();
        let browser = async {
            assert!(matches!(replies.recv().await, Some(TicketReply::Pull)));
            events.send(TicketEvent::Chunk(Some(b"abc".to_vec()))).unwrap();
            assert!(matches!(engine.recv().await, Some(EngineEvent::Ready)));
            // While Chrome cancels the paused original it rejects any further pull.
            tokio::select! {
                reply = replies.recv() => panic!("premature reply: {reply:?}"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
            events.send(TicketEvent::Commit).unwrap();
            for chunk in [b"def".to_vec(), Vec::new()] {
                assert!(matches!(replies.recv().await, Some(TicketReply::Pull)));
                events.send(TicketEvent::Chunk(Some(chunk))).unwrap();
            }
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(browser_stream_download(&http, &out, &ticket), browser)
        }).await.unwrap();
        result.unwrap();
        out.close();
        let data = std::fs::read(&out.temp_path).unwrap();
        std::fs::remove_file(&out.temp_path).unwrap();
        assert_eq!(data, b"abcdef");
    }

    #[test]
    fn test_work_stealing_scheduler() {
        let mut sched =
            RangeScheduler::from_initial("k".into(), 10 * 1024 * 1024, "\"v\"".into(), 4);
        assert_eq!(sched.chunks.len(), 4);
        let (i0, _, c0, _) = sched.claim_next(Duration::ZERO).unwrap();
        let (i1, _, _, _) = sched.claim_next(Duration::ZERO).unwrap();
        let (i2, _, _, _) = sched.claim_next(Duration::ZERO).unwrap();
        let (i3, _, _, _) = sched.claim_next(Duration::ZERO).unwrap();
        assert_eq!((i0, i1, i2, i3), (0, 1, 2, 3));
        // Advance c0 partially. Idle workers can split a remaining range.
        c0.store(100, Ordering::Release);
        assert!(sched.claim_next(Duration::ZERO).is_none());
        sched.chunks[0].claimed = Some((Instant::now() - Duration::from_secs(1), 0));
        assert!(sched.claim_next(Duration::from_secs(10)).is_none());
        let stolen = sched.claim_next(Duration::ZERO);
        assert!(stolen.is_some());
        assert_eq!(sched.chunks.len(), 5);
        let (done, _, mut meta) = sched.snapshot();
        assert_eq!(done, 100);
        assert!(meta
            .chunks
            .windows(2)
            .all(|pair| pair[0].end == pair[1].start));
        // A pre-upgrade checkpoint may have the stolen suffix at the end.
        let suffix = meta.chunks.remove(1);
        meta.chunks.push(suffix);
        let resumed = RangeScheduler::from_checkpoint(meta, "key".into()).unwrap();
        assert_eq!(resumed.snapshot().0, done);
    }

    #[test]
    fn concurrency_tracks_throughput_and_overload_within_user_limit() {
        let mut c = Concurrency::new(12, 0);
        for (bytes, target) in [(100, 8), (240, 12), (380, 12), (430, 11)] {
            c.sample(bytes, Duration::from_secs(1));
            assert_eq!(c.target, target);
        }
        c.busy();
        c.sample(600, Duration::from_secs(1));
        assert_eq!(c.target, 5);
        c.sample(900, Duration::from_secs(1));
        assert_eq!(c.target, 10);
        let mut single = Concurrency::new(1, 0);
        single.busy();
        single.sample(100, Duration::from_secs(1));
        single.sample(500, Duration::from_secs(1));
        assert_eq!(single.target, 1);
    }

    async fn spawn_mock_server(payload: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let data = payload.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = sock.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    if path == "/redir" {
                        let resp = "HTTP/1.1 302 Found\r\nLocation: /range\r\nContent-Length: 0\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }
                    if path == "/single" {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Disposition: attachment; filename=\"renamed.bin\"\r\n\r\n",
                            data.len()
                        );
                        let _ = sock.write_all(head.as_bytes()).await;
                        let _ = sock.write_all(&data).await;
                        return;
                    }
                    // /range or /range_new (same validator for update_url resume test)
                    let range_line = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split_once(':').map(|(_, v)| v.trim().to_string()));
                    if let Some(r) = range_line.and_then(|v| v.strip_prefix("bytes=").map(str::to_string)) {
                        if let Some((s_str, e_str)) = r.split_once('-') {
                            let s: usize = s_str.parse().unwrap_or(0);
                            let e: usize = e_str.parse().unwrap_or(data.len() - 1).min(data.len() - 1);
                            let slice = &data[s..=e];
                            let head = format!(
                                "HTTP/1.1 206 Partial Content\r\nETag: \"v1\"\r\nContent-Disposition: attachment; filename=\"range.bin\"\r\nContent-Range: bytes {s}-{e}/{}\r\nContent-Length: {}\r\n\r\n",
                                data.len(),
                                slice.len()
                            );
                            let _ = sock.write_all(head.as_bytes()).await;
                            let _ = sock.write_all(slice).await;
                            return;
                        }
                    }
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Length: {}\r\n\r\n",
                        data.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&data).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn test_local_http_range_single_redirect_and_hash() {
        let payload: Vec<u8> = (0..(2 * 1024 * 1024 + 123))
            .map(|i| (i % 251) as u8)
            .collect();
        let expected_sha = hex::encode(Sha256::digest(&payload));
        let base = spawn_mock_server(payload.clone()).await;
        let dir = std::env::temp_dir().join(format!("flux_it_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1) Redirect -> 206 multi-range + on-demand hash verification
        let dest1 = dir.join("out1.bin");
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        let (_ctx_cancel, cancel_rx) = watch::channel(false);
        let http1 = HttpCtx::new(
            &[],
            url::Url::parse(&format!("{base}/redir")).unwrap(),
            HashMap::new(),
            2,
            false,
            0,
            cancel_rx,
            RateLimiter::new(0),
            RateLimiter::new(0),
            tx1,
        )
        .unwrap();
        run_transfer(
            http1,
            TransferJob {
                path: dest1.clone(),
                threads: 4,
                expected_hash: Some(expected_sha.clone()),
                hls_variant: None,
                has_custom_name: false,
                ticket: None,
            },
        )
        .await;

        let mut got_done = false;
        let mut got_filename = None;
        while let Ok(ev) = rx1.try_recv() {
            match ev {
                EngineEvent::Filename(name) => got_filename = Some(name),
                EngineEvent::Done { size, sha256, .. } => {
                    assert_eq!(size, payload.len() as u64);
                    assert_eq!(sha256.as_deref(), Some(expected_sha.as_str()));
                    got_done = true;
                }
                EngineEvent::Error(e) => panic!("unexpected error: {e}"),
                _ => {}
            }
        }
        assert!(got_done);
        assert_eq!(got_filename.as_deref(), Some("range.bin"));
        assert_eq!(std::fs::read(&dest1).unwrap(), payload);

        // 2) Single-stream 200 without expected_hash -> skips hash computation
        let dest2 = dir.join("out2.bin");
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        let (_c2, cancel_rx2) = watch::channel(false);
        let http2 = HttpCtx::new(
            &[],
            url::Url::parse(&format!("{base}/single")).unwrap(),
            HashMap::new(),
            1,
            false,
            0,
            cancel_rx2,
            RateLimiter::new(0),
            RateLimiter::new(0),
            tx2,
        )
        .unwrap();
        run_transfer(
            http2,
            TransferJob {
                path: dest2.clone(),
                threads: 4,
                expected_hash: None,
                hls_variant: None,
                has_custom_name: false,
                ticket: None,
            },
        )
        .await;
        let mut got_single_done = false;
        while let Ok(ev) = rx2.try_recv() {
            if let EngineEvent::Done { size, md5, sha256 } = ev {
                assert_eq!(size, payload.len() as u64);
                assert!(md5.is_none() && sha256.is_none());
                got_single_done = true;
            }
        }
        assert!(got_single_done);
        assert_eq!(std::fs::read(&dest2).unwrap(), payload);

        // 3) update_url resume: pre-create valid partial checkpoint for /range, resume via /range_new
        let dest3 = dir.join("out3.bin");
        let part3 = dir.join("out3.bin.part");
        let meta3 = dir.join("out3.bin.part.json");
        std::fs::write(&part3, &payload).unwrap();
        let half = payload.len() as u64 / 2;
        let cp = CheckpointMeta {
            key: "old_url_key".into(),
            total: payload.len() as u64,
            validator: "\"v1\"".into(),
            chunks: vec![
                ChunkState {
                    start: 0,
                    current: half,
                    end: half,
                },
                ChunkState {
                    start: half,
                    current: half,
                    end: payload.len() as u64,
                },
            ],
            hls_index: 0,
            hls_offset: 0,
        };
        std::fs::write(&meta3, serde_json::to_vec(&cp).unwrap()).unwrap();
        let (tx3, mut rx3) = mpsc::unbounded_channel();
        let (_c3, cancel_rx3) = watch::channel(false);
        let http3 = HttpCtx::new(
            &[],
            url::Url::parse(&format!("{base}/range_new")).unwrap(),
            HashMap::new(),
            1,
            false,
            0,
            cancel_rx3,
            RateLimiter::new(0),
            RateLimiter::new(0),
            tx3,
        )
        .unwrap();
        run_transfer(
            http3,
            TransferJob {
                path: dest3.clone(),
                threads: 2,
                expected_hash: None,
                hls_variant: None,
                has_custom_name: true,
                ticket: None,
            },
        )
        .await;
        let mut got_resume_done = false;
        while let Ok(ev) = rx3.try_recv() {
            if let EngineEvent::Done { size, .. } = ev {
                assert_eq!(size, payload.len() as u64);
                got_resume_done = true;
            }
        }
        assert!(got_resume_done);
        assert_eq!(std::fs::read(&dest3).unwrap(), payload);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
