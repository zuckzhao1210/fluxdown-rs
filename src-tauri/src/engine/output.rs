use crate::engine::{check_cancel, verify_hash, EngineErr};
use crate::win::free_disk_space;
use md5::Md5;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::watch;
use uuid::Uuid;

#[cfg(windows)]
use std::os::windows::fs::FileExt;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkState {
    pub start: u64,
    pub current: u64,
    pub end: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointMeta {
    pub key: String,
    pub total: u64,
    pub validator: String,
    pub chunks: Vec<ChunkState>,
    #[serde(default)]
    pub hls_index: usize,
    #[serde(default)]
    pub hls_offset: u64,
}

pub struct Output {
    pub final_path: PathBuf,
    pub temp_path: PathBuf,
    pub meta_path: PathBuf,
    file: Option<Arc<File>>,
    last_save: Mutex<Instant>,
}

impl Output {
    pub fn new(final_path: PathBuf) -> Self {
        let s = final_path.to_string_lossy().into_owned();
        let temp_path = PathBuf::from(format!("{s}.part"));
        let meta_path = PathBuf::from(format!("{s}.part.json"));
        Self {
            final_path,
            temp_path,
            meta_path,
            file: None,
            last_save: Mutex::new(Instant::now() - std::time::Duration::from_secs(60)),
        }
    }

    pub fn prepare(&mut self, expected_total: Option<u64>) -> Result<(), EngineErr> {
        if self.final_path.exists() {
            return Err(EngineErr::Fatal("目标文件已存在".into()));
        }
        if let Some(parent) = self.final_path.parent() {
            fs::create_dir_all(parent).map_err(|e| EngineErr::Fatal(format!("创建目录失败: {e}")))?;
            if let (Some(total), Some(avail)) = (expected_total, free_disk_space(parent)) {
                let needed = total.saturating_add(16 * 1024 * 1024);
                if avail < needed {
                    return Err(EngineErr::Fatal("磁盘剩余空间不足".into()));
                }
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&self.temp_path)
            .map_err(|e| EngineErr::Fatal(format!("打开临时文件失败: {e}")))?;

        self.file = Some(Arc::new(file));
        Ok(())
    }

    pub fn set_len(&self, size: u64) -> Result<(), EngineErr> {
        let file = self
            .file
            .as_ref()
            .ok_or_else(|| EngineErr::Fatal("临时文件未打开".into()))?;
        file.set_len(size)
            .map_err(|e| EngineErr::Fatal(format!("调整文件大小失败: {e}")))
    }

    pub fn reset(&self) -> Result<(), EngineErr> {
        let _ = fs::remove_file(&self.meta_path);
        self.set_len(0)
    }

    pub fn load_meta(&self) -> Option<CheckpointMeta> {
        let raw = fs::read_to_string(&self.meta_path).ok()?;
        serde_json::from_str(&raw).ok()
    }

    pub fn temp_len(&self) -> u64 {
        self.file
            .as_ref()
            .and_then(|f| f.metadata().ok())
            .map(|m| m.len())
            .unwrap_or(0)
    }

    pub async fn write_at(&self, offset: u64, data: impl AsRef<[u8]> + Send + 'static) -> Result<(), EngineErr> {
        if data.as_ref().is_empty() {
            return Ok(());
        }
        let file = self
            .file
            .as_ref()
            .ok_or_else(|| EngineErr::Fatal("临时文件未打开".into()))?
            .clone();

        tokio::task::spawn_blocking(move || write_all_at(&file, offset, data.as_ref()))
            .await
            .map_err(|e| EngineErr::Fatal(format!("写入任务异常: {e}")))?
    }

    pub async fn save_checkpoint(&self, meta: &CheckpointMeta, force: bool) -> Result<(), EngineErr> {
        if !force {
            let mut guard = self.last_save.lock().unwrap();
            if guard.elapsed().as_secs() < 5 {
                return Ok(());
            }
            *guard = Instant::now();
        } else {
            *self.last_save.lock().unwrap() = Instant::now();
        }

        let json = serde_json::to_vec(meta).map_err(|e| EngineErr::Fatal(e.to_string()))?;
        let meta_path = self.meta_path.clone();
        let file = self.file.clone();

        tokio::task::spawn_blocking(move || {
            if force {
                if let Some(f) = file {
                    let _ = f.sync_data();
                }
            }
            let tmp = meta_path.with_extension(format!("json.{}.tmp", Uuid::new_v4()));
            fs::write(&tmp, &json).map_err(|e| EngineErr::Fatal(format!("保存进度失败: {e}")))?;
            if let Err(e) = fs::rename(&tmp, &meta_path) {
                let _ = fs::remove_file(&tmp);
                return Err(EngineErr::Fatal(format!("更新进度文件失败: {e}")));
            }
            Ok(())
        })
        .await
        .map_err(|e| EngineErr::Fatal(e.to_string()))?
    }

    pub fn close(&mut self) {
        if let Some(f) = self.file.take() {
            let _ = f.sync_data();
        }
    }

    pub async fn publish(
        &mut self,
        expected_hash: Option<&str>,
        cancel: &watch::Receiver<bool>,
    ) -> Result<(u64, Option<String>, Option<String>), EngineErr> {
        check_cancel(cancel)?;
        let need_hash = expected_hash.map(str::trim).is_some_and(|s| !s.is_empty());

        let (size, md5_opt, sha_opt) = if need_hash {
            self.close();
            let (sz, md5_hex, sha_hex) = compute_file_hashes(&self.temp_path, cancel).await?;
            if let Err(e) = verify_hash(expected_hash, &md5_hex, &sha_hex) {
                let _ = fs::remove_file(&self.meta_path);
                return Err(e);
            }
            (sz, Some(md5_hex), Some(sha_hex))
        } else {
            let sz = self.temp_len();
            self.close();
            (sz, None, None)
        };

        check_cancel(cancel)?;
        if fs::hard_link(&self.temp_path, &self.final_path).is_err() {
            if fs::rename(&self.temp_path, &self.final_path).is_err() {
                fs::copy(&self.temp_path, &self.final_path)
                    .map_err(|e| EngineErr::Fatal(format!("保存最终文件失败: {e}")))?;
            }
        }
        cleanup(&self.final_path);
        Ok((size, md5_opt, sha_opt))
    }
}

pub fn cleanup(final_path: &Path) {
    let s = final_path.to_string_lossy();
    let _ = fs::remove_file(format!("{s}.part"));
    let _ = fs::remove_file(format!("{s}.part.json"));
    let _ = fs::remove_dir_all(format!("{s}.part.segs"));
}

#[cfg(windows)]
fn write_all_at(file: &File, mut offset: u64, mut buf: &[u8]) -> Result<(), EngineErr> {
    while !buf.is_empty() {
        let written = file
            .seek_write(buf, offset)
            .map_err(|e| EngineErr::Fatal(format!("写入临时文件失败: {e}")))?;
        if written == 0 {
            return Err(EngineErr::Fatal("写入临时文件失败".into()));
        }
        offset += written as u64;
        buf = &buf[written..];
    }
    Ok(())
}

#[cfg(not(windows))]
fn write_all_at(file: &File, mut offset: u64, mut buf: &[u8]) -> Result<(), EngineErr> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        let written = file
            .write_at(buf, offset)
            .map_err(|e| EngineErr::Fatal(format!("写入临时文件失败: {e}")))?;
        if written == 0 {
            return Err(EngineErr::Fatal("写入临时文件失败".into()));
        }
        offset += written as u64;
        buf = &buf[written..];
    }
    Ok(())
}

pub async fn compute_file_hashes(
    path: &Path,
    cancel: &watch::Receiver<bool>,
) -> Result<(u64, String, String), EngineErr> {
    let path = path.to_path_buf();
    let cancel = cancel.clone();
    tokio::task::spawn_blocking(move || {
        let mut file =
            File::open(&path).map_err(|e| EngineErr::Fatal(format!("打开文件计算校验失败: {e}")))?;
        let mut sha = Sha256::new();
        let mut md5 = Md5::new();
        let mut buf = vec![0u8; 1024 * 1024];
        let mut total = 0u64;
        loop {
            if *cancel.borrow() {
                return Err(EngineErr::Aborted);
            }
            let n = file
                .read(&mut buf)
                .map_err(|e| EngineErr::Fatal(format!("读取文件校验失败: {e}")))?;
            if n == 0 {
                break;
            }
            sha.update(&buf[..n]);
            md5.update(&buf[..n]);
            total += n as u64;
        }
        Ok((total, hex::encode(md5.finalize()), hex::encode(sha.finalize())))
    })
    .await
    .map_err(|e| EngineErr::Fatal(e.to_string()))?
}
