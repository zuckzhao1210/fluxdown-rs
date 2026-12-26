use crate::model::{PostAction, Settings, Task, TaskStatus};
use crate::win::{dpapi_decrypt, dpapi_encrypt};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use uuid::Uuid;

#[derive(Debug, Serialize, Deserialize)]
struct StoredTask {
    #[serde(flatten)]
    task: Task,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sealed_headers: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct StoredState {
    settings: Settings,
    tasks: Vec<StoredTask>,
    // Older versions ignore this field instead of restarting a deleted download.
    #[serde(default)]
    deleted: Vec<StoredTask>,
}

#[derive(Clone)]
struct CachedSecret {
    plain_url: String,
    sealed_url: String,
    plain_headers: Option<String>,
    sealed_headers: Option<String>,
}

pub struct Storage {
    file: PathBuf,
    cache: Mutex<HashMap<String, CachedSecret>>,
}

impl Storage {
    pub fn new(file: PathBuf) -> Self {
        if let Some(parent) = file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        Self {
            file,
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn shrink_idle(&self) {
        self.cache.lock().unwrap().shrink_to_fit();
    }

    pub fn default_path() -> PathBuf {
        let base = std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        base.join("FluxDown").join("state.json")
    }

    pub fn load(&self) -> (Settings, Vec<Task>, HashMap<String, HashMap<String, String>>) {
        let Ok(raw) = fs::read_to_string(&self.file) else {
            return (Settings::default(), Vec::new(), HashMap::new());
        };
        let Ok(state) = serde_json::from_str::<StoredState>(&raw) else {
            return (Settings::default(), Vec::new(), HashMap::new());
        };
        let mut settings = state.settings;
        settings.post_action = PostAction::None;

        let mut tasks = Vec::with_capacity(state.tasks.len() + state.deleted.len());
        let mut headers_map = HashMap::new();
        let mut next_cache = HashMap::new();

        for mut entry in state.tasks.into_iter().chain(state.deleted) {
            let mut t = entry.task;
            let raw_sealed_url = t.url.clone();
            let mut url_ok = false;
            match decrypt_string(&raw_sealed_url) {
                Ok(u) => {
                    t.url = u;
                    url_ok = !raw_sealed_url.is_empty();
                }
                Err(_) => {
                    t.url.clear();
                    if t.status != TaskStatus::Done {
                        t.status = TaskStatus::Error;
                        t.error = Some("无法解密本机保存的下载地址".into());
                    }
                }
            }
            let mut plain_headers = None;
            let mut sealed_headers = None;
            if let Some(sealed) = entry.sealed_headers.take() {
                if let Ok(json) = decrypt_string(&sealed) {
                    if let Ok(hdrs) = serde_json::from_str::<HashMap<String, String>>(&json) {
                        if !hdrs.is_empty() {
                            t.has_headers = true;
                            plain_headers = serde_json::to_string(&hdrs).ok();
                            sealed_headers = Some(sealed);
                            headers_map.insert(t.id.clone(), hdrs);
                        }
                    }
                }
            }
            if url_ok {
                next_cache.insert(
                    t.id.clone(),
                    CachedSecret {
                        plain_url: t.url.clone(),
                        sealed_url: raw_sealed_url,
                        plain_headers,
                        sealed_headers,
                    },
                );
            }
            if t.status == TaskStatus::Running {
                t.status = TaskStatus::Queued;
            }
            t.speed = 0;
            t.history.clear();
            tasks.push(t);
        }

        *self.cache.lock().unwrap() = next_cache;
        tasks.sort_by(|a, b| b.created.cmp(&a.created));
        (settings, tasks, headers_map)
    }

    pub fn save<'a>(
        &self,
        settings: &Settings,
        tasks: impl IntoIterator<Item = &'a Task>,
        headers: &HashMap<String, HashMap<String, String>>,
    ) -> Result<(), String> {
        let mut saved_settings = settings.clone();
        saved_settings.post_action = PostAction::None;

        let mut stored_tasks = Vec::new();
        let mut deleted = Vec::new();
        let mut next_cache = HashMap::new();
        let prev_cache = self.cache.lock().unwrap().clone();

        for t in tasks {
            let mut copy = t.clone();
            if copy.status == TaskStatus::Running {
                copy.status = TaskStatus::Queued;
            }
            copy.speed = 0;
            copy.phase = None;
            copy.history.clear();

            let plain_url = copy.url.clone();
            let cached = prev_cache.get(&copy.id);
            let sealed_url = match cached {
                Some(c) if c.plain_url == plain_url && !c.sealed_url.is_empty() => {
                    c.sealed_url.clone()
                }
                _ => encrypt_string(&plain_url)?,
            };
            copy.url = sealed_url.clone();

            let plain_headers = if let Some(h) = headers.get(&copy.id).filter(|m| !m.is_empty()) {
                Some(serde_json::to_string(h).map_err(|e| e.to_string())?)
            } else {
                None
            };
            let sealed_headers = match (&plain_headers, cached) {
                (None, _) => None,
                (Some(json), Some(c))
                    if c.plain_headers.as_deref() == Some(json.as_str())
                        && c.sealed_headers.is_some() =>
                {
                    c.sealed_headers.clone()
                }
                (Some(json), _) => Some(encrypt_string(json)?),
            };

            next_cache.insert(
                copy.id.clone(),
                CachedSecret {
                    plain_url,
                    sealed_url,
                    plain_headers,
                    sealed_headers: sealed_headers.clone(),
                },
            );

            let list = if copy.deleted_at.is_some() { &mut deleted } else { &mut stored_tasks };
            list.push(StoredTask {
                task: copy,
                sealed_headers,
            });
        }

        let payload = serde_json::to_string(&StoredState {
            settings: saved_settings,
            tasks: stored_tasks,
            deleted,
        })
        .map_err(|e| e.to_string())?;

        atomic_write(&self.file, payload.as_bytes())?;
        *self.cache.lock().unwrap() = next_cache;
        Ok(())
    }
}

fn encrypt_string(plain: &str) -> Result<String, String> {
    let bytes = dpapi_encrypt(plain.as_bytes())?;
    Ok(B64.encode(bytes))
}

fn decrypt_string(encoded: &str) -> Result<String, String> {
    if encoded.is_empty() {
        return Ok(String::new());
    }
    let raw = B64.decode(encoded).map_err(|_| "base64 解码失败".to_string())?;
    let plain = dpapi_decrypt(&raw)?;
    String::from_utf8(plain).map_err(|_| "UTF-8 解码失败".to_string())
}

fn atomic_write(path: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", Uuid::new_v4()));
    fs::write(&tmp, data).map_err(|e| e.to_string())?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AddInput, create_task};
    use std::collections::HashSet;

    #[test]
    fn test_storage_roundtrip_with_dpapi() {
        let dir = std::env::temp_dir().join(format!("flux_store_{}", Uuid::new_v4()));
        let file = dir.join("state.json");
        let store = Storage::new(file.clone());

        let settings = Settings::default();
        let mut used = HashSet::new();
        let mut hdrs = HashMap::new();
        hdrs.insert("Cookie".into(), "sid=secret".into());
        let (task, task_hdrs) = create_task(
            AddInput {
                url: "https://example.com/archive.zip".into(),
                name: None,
                folder: Some(dir.to_string_lossy().into()),
                threads: Some(4),
                limit: None,
                scheduled: None,
                expected_hash: None,
                headers: Some(hdrs),
                offer_id: None,
                remember: None,
                hls_variant: None,
            },
            &settings,
            &mut used,
        )
        .unwrap();

        let mut all_hdrs = HashMap::new();
        all_hdrs.insert(task.id.clone(), task_hdrs);
        store.save(&settings, &[task.clone()], &all_hdrs).unwrap();

        let raw = fs::read_to_string(&file).unwrap();
        assert!(!raw.contains("https://example.com/archive.zip"));
        assert!(!raw.contains("sid=secret"));

        let (_s, loaded_tasks, loaded_hdrs) = store.load();
        assert_eq!(loaded_tasks.len(), 1);
        assert_eq!(loaded_tasks[0].url, "https://example.com/archive.zip");
        assert!(loaded_tasks[0].has_headers);
        assert_eq!(
            loaded_hdrs.get(&task.id).and_then(|m| m.get("Cookie")).map(String::as_str),
            Some("sid=secret")
        );

        // Saving unchanged URL/headers reuses cached DPAPI ciphertext; changing URL invalidates it.
        let before_doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        let sealed_before = before_doc["tasks"][0]["url"].as_str().unwrap().to_owned();
        store.save(&settings, &loaded_tasks, &loaded_hdrs).unwrap();
        let after_doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(after_doc["tasks"][0]["url"].as_str(), Some(sealed_before.as_str()));

        let mut updated = loaded_tasks;
        updated[0].url = "https://example.com/archive_v2.zip".into();
        store.save(&settings, &updated, &loaded_hdrs).unwrap();
        let (_, reloaded, _) = store.load();
        assert_eq!(reloaded[0].url, "https://example.com/archive_v2.zip");

        let _ = fs::remove_dir_all(&dir);
    }
}
