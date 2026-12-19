use crate::engine::output::{CheckpointMeta, Output};
use crate::engine::{
    assert_status, check_cancel, content_length, fingerprint, header_str, is_encoded,
    parse_content_range, wait_cancel, EngineErr, EngineEvent, HttpCtx,
};
use aes::Aes128;
use cbc::Decryptor;
use cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore};
use url::Url;

type Aes128CbcDec = Decryptor<Aes128>;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HlsVariantInfo {
    pub index: usize,
    pub bandwidth: u64,
    pub resolution: String,
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct ByteSpan {
    pub start: u64,
    pub end: u64,
}

#[derive(Debug, Clone)]
pub struct HlsKey {
    pub uri: Url,
    pub iv: Option<[u8; 16]>,
}

#[derive(Debug, Clone)]
pub struct HlsSegment {
    pub seq: u64,
    pub url: Url,
    pub range: Option<ByteSpan>,
    pub key: Option<HlsKey>,
}

#[derive(Debug, Clone)]
pub struct ParsedMediaPlaylist {
    pub segments: Vec<HlsSegment>,
    pub mp4: bool,
    pub ended: bool,
    pub target_duration: u64,
}

#[derive(Debug, Clone)]
struct VariantEntry {
    url: Url,
    bandwidth: u64,
    resolution: String,
    audio: Option<String>,
}

pub fn parse_attribute(line: &str, key: &str) -> Option<String> {
    let body = line.split_once(':')?.1;
    let mut rest = body;
    while !rest.is_empty() {
        rest = rest.trim_start_matches(|c: char| c == ',' || c.is_whitespace());
        let Some((k, after_eq)) = rest.split_once('=') else {
            break;
        };
        let (val, next) = if let Some(quoted) = after_eq.strip_prefix('"') {
            if let Some(end_q) = quoted.find('"') {
                (&quoted[..end_q], &quoted[end_q + 1..])
            } else {
                (quoted, "")
            }
        } else if let Some(comma) = after_eq.find(',') {
            (&after_eq[..comma], &after_eq[comma + 1..])
        } else {
            (after_eq, "")
        };
        if k.trim().eq_ignore_ascii_case(key) {
            return Some(val.trim().to_string());
        }
        rest = next;
    }
    None
}

fn parse_hex_iv(raw: &str) -> Result<[u8; 16], EngineErr> {
    let s = raw
        .trim()
        .strip_prefix("0x")
        .or_else(|| raw.trim().strip_prefix("0X"))
        .unwrap_or(raw.trim());
    let decoded = hex::decode(s).map_err(|_| EngineErr::Fatal("HLS 密钥 IV 无效".into()))?;
    if decoded.len() > 16 {
        return Err(EngineErr::Fatal("HLS 密钥 IV 长度无效".into()));
    }
    let mut iv = [0u8; 16];
    let offset = 16 - decoded.len();
    iv[offset..].copy_from_slice(&decoded);
    Ok(iv)
}

pub fn parse_media_playlist(lines: &[String], base: &Url) -> Result<ParsedMediaPlaylist, EngineErr> {
    let mut segments = Vec::new();
    let mut next_range: Option<String> = None;
    let mut current_key: Option<HlsKey> = None;
    let mut mp4 = false;
    let mut seq: u64 = 0;
    let mut ended = false;
    let mut target_duration = 4u64;

    let parse_span = |uri: &str, span: Option<&str>, prev: Option<&HlsSegment>| -> Result<(Url, Option<ByteSpan>, bool), EngineErr> {
        let url = base
            .join(uri)
            .map_err(|_| EngineErr::Fatal("HLS 分片地址无效".into()))?;
        let path_l = url.path().to_ascii_lowercase();
        let is_mp4 = path_l.ends_with(".m4s")
            || path_l.ends_with(".mp4")
            || path_l.ends_with(".cmfv")
            || path_l.ends_with(".cmfa");
        let Some(sp) = span else {
            return Ok((url, None, is_mp4));
        };
        let (len_s, off_s) = match sp.split_once('@') {
            Some((l, o)) => (l, Some(o)),
            None => (sp, None),
        };
        let len: u64 = len_s
            .trim()
            .parse()
            .map_err(|_| EngineErr::Fatal("HLS 分片范围无效".into()))?;
        let start = if let Some(o) = off_s {
            o.trim()
                .parse::<u64>()
                .map_err(|_| EngineErr::Fatal("HLS 分片范围无效".into()))?
        } else if let Some(p) = prev {
            if p.url == url {
                p.range
                    .as_ref()
                    .map(|r| r.end + 1)
                    .ok_or_else(|| EngineErr::Fatal("HLS 分片范围无效".into()))?
            } else {
                return Err(EngineErr::Fatal("HLS 分片范围无效".into()));
            }
        } else {
            return Err(EngineErr::Fatal("HLS 分片范围无效".into()));
        };
        if len == 0 {
            return Err(EngineErr::Fatal("HLS 分片范围无效".into()));
        }
        Ok((
            url,
            Some(ByteSpan {
                start,
                end: start + len - 1,
            }),
            is_mp4,
        ))
    };

    for line in lines {
        if line.starts_with("#EXT-X-MEDIA-SEQUENCE:") {
            if let Some(v) = line.split_once(':').and_then(|(_, r)| r.trim().parse::<u64>().ok()) {
                seq = v;
            }
        } else if line.starts_with("#EXT-X-TARGETDURATION:") {
            if let Some(v) = line.split_once(':').and_then(|(_, r)| r.trim().parse::<u64>().ok()) {
                target_duration = v.max(2);
            }
        } else if line.starts_with("#EXT-X-KEY:") || line.starts_with("#EXT-X-SESSION-KEY:") {
            let method = parse_attribute(line, "METHOD").unwrap_or_default().to_ascii_uppercase();
            if method == "NONE" {
                current_key = None;
            } else if method == "AES-128" {
                let uri_s = parse_attribute(line, "URI")
                    .ok_or_else(|| EngineErr::Fatal("HLS 加密缺少密钥 URI".into()))?;
                let uri = base
                    .join(&uri_s)
                    .map_err(|_| EngineErr::Fatal("HLS 密钥地址无效".into()))?;
                let iv = match parse_attribute(line, "IV") {
                    Some(raw) => Some(parse_hex_iv(&raw)?),
                    None => None,
                };
                current_key = Some(HlsKey { uri, iv });
            } else {
                return Err(EngineErr::Fatal("不支持 SAMPLE-AES 或 DRM 保护的 HLS".into()));
            }
        } else if line.starts_with("#EXT-X-MAP:") {
            mp4 = true;
            let uri = parse_attribute(line, "URI")
                .ok_or_else(|| EngineErr::Fatal("缺少 HLS 初始化分片".into()))?;
            let span = parse_attribute(line, "BYTERANGE");
            let (url, range, _) = parse_span(&uri, span.as_deref(), segments.last())?;
            segments.push(HlsSegment {
                seq,
                url,
                range,
                key: current_key.clone(),
            });
        } else if line.starts_with("#EXT-X-BYTERANGE:") {
            next_range = line.split_once(':').map(|(_, r)| r.trim().to_string());
        } else if line == "#EXT-X-ENDLIST" {
            ended = true;
        } else if !line.starts_with('#') {
            let (url, range, is_mp4) = parse_span(line, next_range.as_deref(), segments.last())?;
            mp4 = mp4 || is_mp4;
            next_range = None;
            segments.push(HlsSegment {
                seq,
                url,
                range,
                key: current_key.clone(),
            });
            seq += 1;
        }
    }

    if segments.is_empty() {
        return Err(EngineErr::Fatal("HLS 列表没有媒体分片".into()));
    }
    Ok(ParsedMediaPlaylist {
        segments,
        mp4,
        ended,
        target_duration,
    })
}

pub fn parse_master_variants(lines: &[String], base: &Url) -> Result<Vec<HlsVariantInfo>, EngineErr> {
    let entries = extract_variants(lines, base)?;
    Ok(entries
        .into_iter()
        .enumerate()
        .map(|(index, v)| HlsVariantInfo {
            index,
            bandwidth: v.bandwidth,
            resolution: v.resolution,
            url: v.url.into(),
        })
        .collect())
}

fn extract_variants(lines: &[String], base: &Url) -> Result<Vec<VariantEntry>, EngineErr> {
    let mut entries = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if !line.starts_with("#EXT-X-STREAM-INF:") {
            continue;
        }
        let Some(uri) = lines.get(i + 1) else {
            return Err(EngineErr::Fatal("缺少 HLS 媒体列表地址".into()));
        };
        if uri.starts_with('#') {
            return Err(EngineErr::Fatal("缺少 HLS 媒体列表地址".into()));
        }
        let url = base
            .join(uri)
            .map_err(|_| EngineErr::Fatal("HLS 子列表地址无效".into()))?;
        let bandwidth = parse_attribute(line, "BANDWIDTH")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let resolution = parse_attribute(line, "RESOLUTION").unwrap_or_default();
        let audio = parse_attribute(line, "AUDIO");
        entries.push(VariantEntry {
            url,
            bandwidth,
            resolution,
            audio,
        });
    }

    let muxed: Vec<VariantEntry> = entries
        .into_iter()
        .filter(|v| {
            let Some(ref group) = v.audio else {
                return true;
            };
            !lines.iter().any(|l| {
                l.starts_with("#EXT-X-MEDIA:")
                    && parse_attribute(l, "GROUP-ID").as_deref() == Some(group.as_str())
                    && parse_attribute(l, "URI").is_some()
            })
        })
        .collect();
    Ok(muxed)
}

pub fn decrypt_aes128(data: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Result<Vec<u8>, EngineErr> {
    let mut buf = data.to_vec();
    let dec = Aes128CbcDec::new_from_slices(key, iv)
        .map_err(|_| EngineErr::Fatal("AES-128 初始化失败".into()))?;
    let plain = dec
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|_| EngineErr::Fatal("HLS 分片 AES-128 解密失败".into()))?;
    Ok(plain.to_vec())
}

async fn fetch_playlist_text(http: &HttpCtx, url: &Url) -> Result<(Url, Vec<String>), EngineErr> {
    http.retry(|| async {
        let opened = http.open(url, None, None).await?;
        assert_status(&opened.response)?;
        if opened.response.status().as_u16() != 200 {
            return Err(EngineErr::Fatal("HLS 列表不完整".into()));
        }
        http.announce()?;
        let final_url = opened.final_url;
        let bytes = opened
            .response
            .bytes()
            .await
            .map_err(|_| EngineErr::Retryable("读取 HLS 列表失败".into()))?;
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<String> = text
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if lines.first().map(String::as_str) != Some("#EXTM3U") {
            return Err(EngineErr::Fatal("HLS 列表格式无效".into()));
        }
        Ok((final_url, lines))
    })
    .await
}

async fn resolve_media_playlist(
    http: &HttpCtx,
    variant_pick: Option<usize>,
) -> Result<(Url, ParsedMediaPlaylist, String), EngineErr> {
    let mut current = http.origin_url.clone();
    let mut visited = HashSet::new();
    while visited.insert(current.to_string()) {
        let (base, lines) = fetch_playlist_text(http, &current).await?;
        let has_stream_inf = lines.iter().any(|l| l.starts_with("#EXT-X-STREAM-INF:"));
        if !has_stream_inf {
            let parsed = parse_media_playlist(&lines, &base)?;
            let joined = lines.join("\n");
            let key = fingerprint(&["hls-v2", http.origin_url.as_str(), base.as_str(), &joined]);
            return Ok((base, parsed, key));
        }
        let mut muxed = extract_variants(&lines, &base)?;
        if muxed.is_empty() {
            return Err(EngineErr::Fatal("暂不支持音视频分离的 HLS 列表".into()));
        }
        muxed.sort_by(|a, b| b.bandwidth.cmp(&a.bandwidth));
        let chosen = variant_pick
            .and_then(|idx| muxed.get(idx))
            .unwrap_or(&muxed[0]);
        current = chosen.url.clone();
    }
    Err(EngineErr::Fatal("HLS 列表循环引用".into()))
}

pub async fn probe_hls_variants(http: &HttpCtx) -> Result<Vec<HlsVariantInfo>, EngineErr> {
    let (base, lines) = fetch_playlist_text(http, &http.origin_url).await?;
    let mut list = parse_master_variants(&lines, &base)?;
    list.sort_by(|a, b| b.bandwidth.cmp(&a.bandwidth));
    for (i, v) in list.iter_mut().enumerate() {
        v.index = i;
    }
    Ok(list)
}

async fn fetch_key_bytes(
    http: &HttpCtx,
    cache: &Mutex<HashMap<String, [u8; 16]>>,
    key_url: &Url,
) -> Result<[u8; 16], EngineErr> {
    {
        let g = cache.lock().await;
        if let Some(k) = g.get(key_url.as_str()) {
            return Ok(*k);
        }
    }
    let bytes = http
        .retry(|| async {
            let opened = http.open(key_url, None, None).await?;
            assert_status(&opened.response)?;
            opened
                .response
                .bytes()
                .await
                .map_err(|_| EngineErr::Retryable("读取 HLS 密钥失败".into()))
        })
        .await?;
    if bytes.len() != 16 {
        return Err(EngineErr::Fatal("HLS 密钥长度无效".into()));
    }
    let mut arr = [0u8; 16];
    arr.copy_from_slice(&bytes);
    cache.lock().await.insert(key_url.to_string(), arr);
    Ok(arr)
}

async fn fetch_segment(
    http: &HttpCtx,
    seg: &HlsSegment,
    key_cache: &Mutex<HashMap<String, [u8; 16]>>,
) -> Result<Vec<u8>, EngineErr> {
    let raw = http
        .retry(|| async {
            let range_hdr = seg
                .range
                .as_ref()
                .map(|r| format!("bytes={}-{}", r.start, r.end));
            let opened = http
                .open(&seg.url, range_hdr.as_deref(), None)
                .await?;
            assert_status(&opened.response)?;
            let code = opened.response.status().as_u16();
            let br = parse_content_range(&opened.response);
            if let Some(ref want) = seg.range {
                if code != 206
                    || br.map_or(true, |r| r.start != want.start || r.end != want.end)
                {
                    return Err(EngineErr::Fatal("HLS 分片范围不匹配".into()));
                }
            } else if code != 200 || !header_str(&opened.response, "content-range").is_empty() {
                return Err(EngineErr::Fatal("HLS 分片范围不匹配".into()));
            }
            if is_encoded(&opened.response) {
                return Err(EngineErr::Fatal("HLS 分片编码无效".into()));
            }
            let expected = seg
                .range
                .as_ref()
                .map(|r| r.end - r.start + 1)
                .or_else(|| content_length(&opened.response));
            let bytes = opened
                .response
                .bytes()
                .await
                .map_err(|_| EngineErr::Retryable("HLS 分片下载中断".into()))?;
            if bytes.is_empty() {
                return Err(EngineErr::Retryable("HLS 分片为空".into()));
            }
            if let Some(exp) = expected {
                if bytes.len() as u64 != exp {
                    return Err(EngineErr::Retryable("HLS 分片不完整".into()));
                }
            }
            http.pace(bytes.len()).await?;
            Ok(bytes.to_vec())
        })
        .await?;

    if let Some(ref key_info) = seg.key {
        let key_bytes = fetch_key_bytes(http, key_cache, &key_info.uri).await?;
        let iv = key_info.iv.unwrap_or_else(|| {
            let mut out = [0u8; 16];
            out[8..].copy_from_slice(&seg.seq.to_be_bytes());
            out
        });
        decrypt_aes128(&raw, &key_bytes, &iv)
    } else {
        Ok(raw)
    }
}

pub async fn download_hls(
    http: &HttpCtx,
    out: &Output,
    variant_pick: Option<usize>,
) -> Result<(), EngineErr> {
    let (media_url, playlist, key) = resolve_media_playlist(http, variant_pick).await?;
    let _ = http
        .event_tx
        .send(EngineEvent::Format(if playlist.mp4 { "mp4" } else { "ts" }.into()));

    if !playlist.ended {
        return download_hls_live(http, out, &media_url, playlist).await;
    }

    let total_segs = playlist.segments.len();
    let (mut next_index, mut offset) = match out.load_meta() {
        Some(meta)
            if meta.key == key
                && meta.hls_index <= total_segs
                && meta.hls_offset <= out.temp_len() =>
        {
            out.set_len(meta.hls_offset)?;
            (meta.hls_index, meta.hls_offset)
        }
        _ => {
            out.reset()?;
            (0usize, 0u64)
        }
    };

    let _ = http.event_tx.send(EngineEvent::Progress {
        done: offset,
        total: 0,
        parts: vec![next_index as f32 / total_segs as f32],
    });

    let parallel = http.clients.len().max(1);
    let _ = parallel;
    let key_cache = Arc::new(Mutex::new(HashMap::new()));
    let sem = Arc::new(Semaphore::new(16.min(total_segs.max(1))));

    struct FlushState {
        next_idx: usize,
        offset: u64,
        ready: BTreeMap<usize, Vec<u8>>,
        last_emit: Instant,
    }
    let flush_state = Arc::new(Mutex::new(FlushState {
        next_idx: next_index,
        offset,
        ready: BTreeMap::new(),
        last_emit: Instant::now(),
    }));
    let out_ptr = Arc::new(OutHlsProxy(out as *const Output));
    let fatal: Arc<Mutex<Option<EngineErr>>> = Arc::new(Mutex::new(None));

    let mut handles = Vec::new();
    for idx in next_index..total_segs {
        if *http.cancel.borrow() || fatal.lock().await.is_some() {
            break;
        }
        let Ok(permit) = sem.clone().acquire_owned().await else {
            break;
        };
        let seg = playlist.segments[idx].clone();
        let http = http.clone();
        let key_cache = key_cache.clone();
        let flush_state = flush_state.clone();
        let out_ptr = out_ptr.clone();
        let fatal = fatal.clone();
        let key_clone = key.clone();

        handles.push(tokio::spawn(async move {
            let _permit = permit;
            match fetch_segment(&http, &seg, &key_cache).await {
                Ok(data) => {
                    let mut st = flush_state.lock().await;
                    st.ready.insert(idx, data);
                    loop {
                        let next_idx = st.next_idx;
                        let Some(buf) = st.ready.remove(&next_idx) else {
                            break;
                        };
                        let len = buf.len() as u64;
                        if let Err(e) = out_ptr.write_at(st.offset, buf).await {
                            *fatal.lock().await = Some(e);
                            return;
                        }
                        st.offset += len;
                        st.next_idx += 1;
                    }
                    if st.last_emit.elapsed().as_millis() >= 100 {
                        st.last_emit = Instant::now();
                        let _ = http.event_tx.send(EngineEvent::Progress {
                            done: st.offset,
                            total: 0,
                            parts: vec![st.next_idx as f32 / total_segs as f32],
                        });
                        let meta = CheckpointMeta {
                            key: key_clone,
                            total: 0,
                            validator: String::new(),
                            chunks: Vec::new(),
                            hls_index: st.next_idx,
                            hls_offset: st.offset,
                        };
                        let _ = out_ptr.save_checkpoint(&meta, false).await;
                    }
                }
                Err(e) => {
                    let mut f = fatal.lock().await;
                    if f.is_none() {
                        *f = Some(e);
                    }
                }
            }
        }));
    }

    for h in handles {
        let _ = h.await;
    }

    let st = flush_state.lock().await;
    next_index = st.next_idx;
    offset = st.offset;
    let meta = CheckpointMeta {
        key,
        total: 0,
        validator: String::new(),
        chunks: Vec::new(),
        hls_index: next_index,
        hls_offset: offset,
    };
    out.save_checkpoint(&meta, true).await?;

    if let Some(e) = fatal.lock().await.take() {
        return Err(e);
    }
    check_cancel(&http.cancel)?;
    out.set_len(offset)?;
    let _ = http.event_tx.send(EngineEvent::Progress {
        done: offset,
        total: offset,
        parts: vec![1.0],
    });
    Ok(())
}

async fn download_hls_live(
    http: &HttpCtx,
    out: &Output,
    media_url: &Url,
    initial: ParsedMediaPlaylist,
) -> Result<(), EngineErr> {
    out.reset()?;
    let key_cache = Arc::new(Mutex::new(HashMap::new()));
    let mut seen_seqs = HashSet::new();
    let mut offset = 0u64;
    let mut current = initial;

    loop {
        for seg in &current.segments {
            if *http.cancel.borrow() {
                // Live recording stopped by user: finalize recorded bytes cleanly if > 0
                if offset > 0 {
                    out.set_len(offset)?;
                    let _ = http.event_tx.send(EngineEvent::Progress {
                        done: offset,
                        total: offset,
                        parts: vec![1.0],
                    });
                    return Ok(());
                }
                return Err(EngineErr::Aborted);
            }
            if !seen_seqs.insert(seg.seq) {
                continue;
            }
            let data = fetch_segment(http, seg, &key_cache).await?;
            let len = data.len() as u64;
            out.write_at(offset, data).await?;
            offset += len;
            let _ = http.event_tx.send(EngineEvent::Progress {
                done: offset,
                total: 0,
                parts: vec![0.5],
            });
        }
        if current.ended {
            break;
        }
        let poll_secs = (current.target_duration / 2).max(2);
        let rx = http.cancel.clone();
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(poll_secs)) => {}
            _ = wait_cancel(rx) => {
                if offset > 0 {
                    out.set_len(offset)?;
                    let _ = http.event_tx.send(EngineEvent::Progress {
                        done: offset,
                        total: offset,
                        parts: vec![1.0],
                    });
                    return Ok(());
                }
                return Err(EngineErr::Aborted);
            }
        }
        let (base, lines) = fetch_playlist_text(http, media_url).await?;
        current = parse_media_playlist(&lines, &base)?;
    }
    out.set_len(offset)?;
    let _ = http.event_tx.send(EngineEvent::Progress {
        done: offset,
        total: offset,
        parts: vec![1.0],
    });
    Ok(())
}

struct OutHlsProxy(*const Output);
unsafe impl Send for OutHlsProxy {}
unsafe impl Sync for OutHlsProxy {}

impl OutHlsProxy {
    async fn write_at(&self, offset: u64, data: Vec<u8>) -> Result<(), EngineErr> {
        unsafe { &*self.0 }.write_at(offset, data).await
    }
    async fn save_checkpoint(&self, meta: &CheckpointMeta, force: bool) -> Result<(), EngineErr> {
        unsafe { &*self.0 }.save_checkpoint(meta, force).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncryptMut;

    #[test]
    fn test_parse_hls_media_and_aes128() {
        let base = Url::parse("https://cdn.example.com/hls/index.m3u8").unwrap();
        let lines: Vec<String> = [
            "#EXTM3U",
            "#EXT-X-MEDIA-SEQUENCE:10",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"",
            "#EXTINF:5.0,",
            "seg0.ts",
            "#EXT-X-BYTERANGE:1024@0",
            "seg1.ts",
            "#EXT-X-ENDLIST",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();

        let parsed = parse_media_playlist(&lines, &base).unwrap();
        assert!(parsed.ended);
        assert_eq!(parsed.segments.len(), 2);
        assert_eq!(parsed.segments[0].seq, 10);
        assert_eq!(
            parsed.segments[0].key.as_ref().unwrap().uri.as_str(),
            "https://cdn.example.com/hls/key.bin"
        );
        assert_eq!(parsed.segments[1].range.as_ref().unwrap().end, 1023);

        let key = [7u8; 16];
        let iv = [3u8; 16];
        let plain = b"hello fluxdown hls segment";
        let mut buf = vec![0u8; 64];
        buf[..plain.len()].copy_from_slice(plain);
        let enc = cbc::Encryptor::<Aes128>::new_from_slices(&key, &iv)
            .unwrap()
            .encrypt_padded_mut::<Pkcs7>(&mut buf, plain.len())
            .unwrap()
            .to_vec();
        let dec = decrypt_aes128(&enc, &key, &iv).unwrap();
        assert_eq!(dec, plain);
    }

    #[test]
    fn test_parse_master_variants() {
        let base = Url::parse("https://cdn.example.com/master.m3u8").unwrap();
        let lines: Vec<String> = [
            "#EXTM3U",
            "#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360",
            "low/index.m3u8",
            "#EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720",
            "high/index.m3u8",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let vars = parse_master_variants(&lines, &base).unwrap();
        assert_eq!(vars.len(), 2);
        assert_eq!(vars[1].resolution, "1280x720");
    }
}
