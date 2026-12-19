use crate::model::{sanitize_filename, validate_http_url, Offer};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, Mutex, Notify};
use tokio::time::{timeout, Duration};
use uuid::Uuid;

#[derive(Debug, Deserialize)]
struct PipeMessage {
    #[serde(rename = "type")]
    kind: String,
    source: Option<String>,
    url: Option<String>,
    name: Option<String>,
    size: Option<u64>,
    headers: Option<HashMap<String, serde_json::Value>>,
    stream: Option<bool>,
    #[serde(default, deserialize_with = "present_data")]
    data: Option<serde_json::Value>,
    error: Option<bool>,
}

// The extension sends explicit null at EOF. Only a missing field means no data.
fn present_data<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    serde_json::Value::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone)]
pub enum TicketReply {
    Ready,
    Pull,
    Accepted,
    Cancel(Option<String>),
    Fallback(Option<String>),
}

#[derive(Debug)]
pub enum TicketEvent {
    Commit,
    Chunk(Option<Vec<u8>>),
    Lost,
}

#[derive(Clone)]
pub struct Ticket {
    pub offer: Offer,
    pub headers: HashMap<String, String>,
    pub stream: bool,
    pub reply_tx: mpsc::UnboundedSender<TicketReply>,
    pub event_rx: Arc<Mutex<mpsc::UnboundedReceiver<TicketEvent>>>,
}

pub struct IncomingOffer {
    pub ticket: Ticket,
}

pub struct BridgeHandle {
    descriptor: PathBuf,
    pipe_id: String,
    shutdown: Arc<Notify>,
}

impl Drop for BridgeHandle {
    fn drop(&mut self) {
        self.shutdown.notify_waiters();
        if let Ok(existing) = fs::read_to_string(&self.descriptor) {
            if existing == self.pipe_id {
                let _ = fs::remove_file(&self.descriptor);
            }
        }
    }
}

pub fn bridge_descriptor_path() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    base.join("FluxDown").join("bridge")
}

#[cfg(windows)]
pub fn start_bridge(offer_tx: mpsc::UnboundedSender<IncomingOffer>) -> Result<BridgeHandle, String> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let pipe_id = format!("fluxdown-{}", Uuid::new_v4());
    let pipe_path = format!(r"\\.\pipe\{pipe_id}");
    let descriptor = bridge_descriptor_path();
    if let Some(parent) = descriptor.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    let first_server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&pipe_path)
        .map_err(|e| format!("创建命名管道失败: {e}"))?;
    fs::write(&descriptor, &pipe_id).map_err(|e| format!("写入桥接描述失败: {e}"))?;

    let shutdown = Arc::new(Notify::new());
    let shutdown_loop = shutdown.clone();
    let pipe_path_loop = pipe_path.clone();

    tokio::spawn(async move {
        let mut server = first_server;
        loop {
            tokio::select! {
                _ = shutdown_loop.notified() => break,
                res = server.connect() => {
                    if res.is_err() {
                        break;
                    }
                    let conn = server;
                    let tx = offer_tx.clone();
                    tokio::spawn(async move {
                        handle_pipe_client(conn, tx).await;
                    });
                    match ServerOptions::new().create(&pipe_path_loop) {
                        Ok(next) => server = next,
                        Err(_) => break,
                    }
                }
            }
        }
    });

    Ok(BridgeHandle {
        descriptor,
        pipe_id,
        shutdown,
    })
}

#[cfg(not(windows))]
pub fn start_bridge(_offer_tx: mpsc::UnboundedSender<IncomingOffer>) -> Result<BridgeHandle, String> {
    Ok(BridgeHandle {
        descriptor: bridge_descriptor_path(),
        pipe_id: String::new(),
        shutdown: Arc::new(Notify::new()),
    })
}

#[cfg(windows)]
async fn handle_pipe_client(
    mut stream: tokio::net::windows::named_pipe::NamedPipeServer,
    offer_tx: mpsc::UnboundedSender<IncomingOffer>,
) {
    use base64::{engine::general_purpose::STANDARD as B64, Engine as _};

    let Ok(Some(first_raw)) = read_frame(&mut stream).await else {
        return;
    };
    let Ok(msg) = serde_json::from_slice::<PipeMessage>(&first_raw) else {
        let _ = write_reply(&mut stream, "fallback", Some("无法接收请求")).await;
        return;
    };

    if msg.kind == "ping" {
        let _ = write_reply(&mut stream, "pong", None).await;
        return;
    }

    let source = msg.source.as_deref().unwrap_or("");
    if msg.kind != "offer" || !matches!(source, "manual" | "auto" | "media") {
        let _ = write_reply(&mut stream, "fallback", Some("不支持的接管类型")).await;
        return;
    }

    let Ok(url) = validate_http_url(msg.url.as_deref().unwrap_or("")) else {
        let _ = write_reply(&mut stream, "fallback", Some("无效链接")).await;
        return;
    };

    let mut clean_headers = HashMap::new();
    if let Some(hdrs) = msg.headers {
        for (k, v) in hdrs {
            let Some(val) = v.as_str() else {
                let _ = write_reply(&mut stream, "fallback", Some("请求头无效")).await;
                return;
            };
            let lower = k.to_ascii_lowercase();
            if !matches!(
                lower.as_str(),
                "cookie" | "referer" | "user-agent" | "accept" | "accept-language"
            ) || val.contains(['\r', '\n'])
            {
                let _ = write_reply(&mut stream, "fallback", Some("请求头非法")).await;
                return;
            }
            if lower == "cookie" && !url.starts_with("https:") {
                let _ = write_reply(&mut stream, "fallback", Some("非 HTTPS 拒绝 Cookie")).await;
                return;
            }
            clean_headers.insert(k, val.to_string());
        }
    }

    let offer = Offer {
        id: Uuid::new_v4().to_string(),
        name: sanitize_filename(&url, msg.name.as_deref()),
        url,
        source: source.to_string(),
        size: msg.size.unwrap_or(0),
    };

    let (reply_tx, mut reply_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let ticket = Ticket {
        offer,
        headers: clean_headers,
        stream: source == "auto" && msg.stream == Some(true),
        reply_tx,
        event_rx: Arc::new(Mutex::new(event_rx)),
    };

    if write_reply(&mut stream, "pending", None).await.is_err() {
        return;
    }
    if offer_tx.send(IncomingOffer { ticket }).is_err() {
        let _ = write_reply(&mut stream, "fallback", Some("应用未就绪")).await;
        return;
    }

    let mut finished = false;
    loop {
        tokio::select! {
            reply = reply_rx.recv() => {
                match reply {
                    Some(TicketReply::Ready) => {
                        if write_reply(&mut stream, "ready", None).await.is_err() {
                            break;
                        }
                    }
                    Some(TicketReply::Pull) => {
                        if write_reply(&mut stream, "pull", None).await.is_err() {
                            break;
                        }
                    }
                    Some(TicketReply::Accepted) => {
                        let _ = write_reply(&mut stream, "accepted", None).await;
                        finished = true;
                        break;
                    }
                    Some(TicketReply::Cancel(reason)) => {
                        let _ = write_reply(&mut stream, "cancel", reason.as_deref()).await;
                        finished = true;
                        break;
                    }
                    Some(TicketReply::Fallback(reason)) => {
                        let _ = write_reply(&mut stream, "fallback", reason.as_deref()).await;
                        finished = true;
                        break;
                    }
                    None => {
                        let _ = write_reply(&mut stream, "fallback", None).await;
                        finished = true;
                        break;
                    }
                }
            }
            frame = read_frame(&mut stream) => {
                let Ok(Some(bytes)) = frame else {
                    break;
                };
                let Ok(ev) = serde_json::from_slice::<PipeMessage>(&bytes) else {
                    let _ = write_reply(&mut stream, "fallback", Some("无法解析消息")).await;
                    break;
                };
                if ev.kind == "commit" {
                    let _ = event_tx.send(TicketEvent::Commit);
                } else if ev.kind == "chunk" {
                    if ev.error == Some(true) {
                        let _ = event_tx.send(TicketEvent::Chunk(None));
                    } else if let Some(serde_json::Value::String(b64)) = ev.data {
                        match B64.decode(b64) {
                            Ok(decoded) => { let _ = event_tx.send(TicketEvent::Chunk(Some(decoded))); }
                            Err(_) => { let _ = event_tx.send(TicketEvent::Chunk(None)); }
                        }
                    } else if matches!(ev.data, Some(serde_json::Value::Null)) {
                        let _ = event_tx.send(TicketEvent::Chunk(Some(Vec::new())));
                    } else {
                        let _ = event_tx.send(TicketEvent::Chunk(None));
                    }
                } else {
                    break;
                }
            }
        }
    }

    if !finished {
        let _ = event_tx.send(TicketEvent::Lost);
    }
}

async fn read_frame<R: AsyncReadExt + Unpin>(reader: &mut R) -> Result<Option<Vec<u8>>, std::io::Error> {
    let mut head = [0u8; 4];
    match timeout(Duration::from_secs(310), reader.read_exact(&mut head)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Ok(Err(e)) => return Err(e),
        Err(_) => return Ok(None),
    }
    let len = u32::from_le_bytes(head) as usize;
    if !(2..=1_048_576).contains(&len) {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "frame too big"));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(Some(buf))
}

async fn write_reply<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    kind: &str,
    reason: Option<&str>,
) -> Result<(), std::io::Error> {
    let payload = match reason {
        Some(r) => serde_json::json!({ "type": kind, "reason": r }),
        None => serde_json::json!({ "type": kind }),
    };
    let data = serde_json::to_vec(&payload).unwrap_or_default();
    let head = (data.len() as u32).to_le_bytes();
    writer.write_all(&head).await?;
    writer.write_all(&data).await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_eof_is_distinct_from_missing_chunk_data() {
        let eof: PipeMessage = serde_json::from_str(r#"{"type":"chunk","data":null}"#).unwrap();
        let missing: PipeMessage = serde_json::from_str(r#"{"type":"chunk"}"#).unwrap();
        assert_eq!(eof.data, Some(serde_json::Value::Null));
        assert_eq!(missing.data, None);
    }
}
