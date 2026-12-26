// The queue owns history transitions. Shell calls run outside the queue lock and
// reserve their destinations until the file identity has been checked again.
use crate::engine::output::cleanup;
use crate::model::{now_ms, unique_file, Task, TaskStatus};
use crate::queue::QueueState;
use crate::recycle;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

impl QueueState {
    pub(crate) fn archive(&mut self, id: &str, discard: bool) -> Result<(), String> {
        let idx = self
            .tasks
            .iter()
            .position(|t| t.id == id)
            .ok_or("任务不存在")?;
        let mut task = self.tasks.remove(idx);
        task.phase = None;
        task.speed = 0;
        task.history.clear();
        let unfinished = task.status != TaskStatus::Done;
        let path = task.path.clone();
        if !discard {
            task.deleted_at = Some(now_ms());
            self.deleted.insert(0, task.clone());
        }
        // Save the recovery record before releasing partial files or calling Explorer.
        if let Err(err) = self.persist() {
            if !discard {
                self.deleted.remove(0);
            }
            task.deleted_at = None;
            self.tasks.insert(idx, task);
            return Err(format!("保存删除记录失败：{err}"));
        }
        if discard {
            self.headers.remove(id);
        }
        if unfinished {
            cleanup(Path::new(&path));
        }
        self.post_action_at = None;
        self.dirty = true;
        Ok(())
    }

    pub(crate) fn finish_removal(&mut self, id: &str, discard: bool) {
        if let Err(error) = self.archive(id, discard) {
            if let Some(t) = self.tasks.iter_mut().find(|t| t.id == id) {
                if t.status != TaskStatus::Done {
                    t.status = TaskStatus::Paused;
                }
                t.error = Some(error);
            }
            self.dirty = true;
        }
    }

    pub(crate) fn purge_deleted(&mut self, ids: &HashSet<String>) -> Result<(), String> {
        if ids.iter().any(|id| self.file_jobs.contains_key(id)) {
            return Err("所选记录正在处理文件，请稍后重试".into());
        }
        // Commit the entire selection once. Ignore stale IDs already restored elsewhere.
        let kept = self.deleted.iter().filter(|task| !ids.contains(&task.id));
        self.store
            .save(&self.settings, self.tasks.iter().chain(kept), &self.headers)?;
        self.deleted.retain(|task| {
            if !ids.contains(&task.id) {
                return true;
            }
            self.headers.remove(&task.id);
            false
        });
        self.dirty = true;
        Ok(())
    }

    pub(crate) fn redownload(&mut self, id: &str) -> Result<(), String> {
        if self.active.contains_key(id) {
            return Err("请先暂停正在进行的任务".into());
        }
        let deleted = self.deleted.iter().position(|t| t.id == id);
        let old = self
            .deleted
            .iter()
            .chain(&self.tasks)
            .find(|t| t.id == id)
            .ok_or("任务不存在")?;
        let unfinished = deleted.is_none() && old.status != TaskStatus::Done;
        let original = PathBuf::from(&old.path);
        let mut next = old.clone();
        if !unfinished || original.exists() {
            let parent = original.parent().ok_or("下载目录无效")?;
            let name = original
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or("文件名无效")?;
            let target = unique_file(parent, name, &mut self.reserved());
            set_path(&mut next, &target);
        }
        next.deleted_at = None;
        next.keep_name = true;
        next.file_id = None;
        next.created = now_ms();
        next.scheduled = 0;
        next.priority = 0;
        next.done = 0;
        next.total = 0;
        next.parts.clear();
        next.speed = 0;
        next.phase = None;
        next.history.clear();
        next.md5 = None;
        next.sha256 = None;
        next.error = None;
        next.status = TaskStatus::Queued;
        self.reinstate(next)?;
        if unfinished {
            cleanup(&original);
        }
        self.post_action_at = None;
        self.pump();
        Ok(())
    }

    fn reinstate(&mut self, next: Task) -> Result<(), String> {
        let id = &next.id;
        if let Some(index) = self.deleted.iter().position(|t| &t.id == id) {
            let old = self.deleted.remove(index);
            self.tasks.insert(0, next);
            if let Err(e) = self.persist() {
                self.tasks.remove(0);
                self.deleted.insert(index, old);
                return Err(e);
            }
        } else {
            let index = self
                .tasks
                .iter()
                .position(|t| &t.id == id)
                .ok_or("任务不存在")?;
            let old = std::mem::replace(&mut self.tasks[index], next);
            if let Err(e) = self.persist() {
                self.tasks[index] = old;
                return Err(e);
            }
        }
        self.dirty = true;
        Ok(())
    }
}

fn set_path(t: &mut Task, path: &Path) {
    t.path = path.to_string_lossy().into_owned();
    t.name = path.file_name().unwrap().to_string_lossy().into_owned();
}

// Check the actual file at the time of the operation. The UI's last scan may be stale.
pub async fn file_action(
    state: Arc<Mutex<QueueState>>,
    id: &str,
    kind: &str,
) -> Result<(), String> {
    let restoring = kind == "restore";
    let (mut task, target, occupied) = {
        let mut g = state.lock().await;
        if g.file_jobs.contains_key(id) {
            return Err("正在处理文件".into());
        }
        if kind == "remove_with_file" {
            if !g
                .tasks
                .iter()
                .any(|t| t.id == id && t.status == TaskStatus::Done)
            {
                return g.control_task(id, "remove");
            }
            g.archive(id, false)?;
        }
        let task = g
            .deleted
            .iter()
            .chain(&g.tasks)
            .find(|t| t.id == id && t.status == TaskStatus::Done)
            .ok_or("找不到已完成记录")?
            .clone();
        let path = Path::new(&task.path);
        let mut used = g.reserved();
        let occupied = g
            .tasks
            .iter()
            .any(|t| t.id != id && t.path.eq_ignore_ascii_case(&task.path))
            || g.file_jobs.values().any(|v| v == path);
        if task.deleted_at.is_none() {
            for suffix in ["", ".part", ".part.json", ".part.segs"] {
                used.remove(&format!("{}{suffix}", task.path.to_ascii_lowercase()));
            }
        }
        let target = if restoring {
            unique_file(
                path.parent().ok_or("原目录无效")?,
                path.file_name()
                    .and_then(|s| s.to_str())
                    .ok_or("文件名无效")?,
                &mut used,
            )
        } else {
            path.to_owned()
        };
        g.file_jobs.insert(id.to_owned(), target.clone());
        (task, target, occupied)
    };
    let original = PathBuf::from(&task.path);
    let identity = task.file_id.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<PathBuf, String> {
        let key = identity
            .as_deref()
            .ok_or("无法确认原文件身份，请重新下载")?;
        let local = recycle::stamp(&original).as_deref() == Some(key);
        if restoring {
            if local && !occupied {
                return Ok(original);
            }
            if local {
                return Err("原文件已由其他任务使用".into());
            }
            recycle::restore(key, &target)?;
            Ok(target)
        } else {
            if occupied {
                return Err("原路径已由其他任务使用，未移动文件".into());
            }
            if local {
                recycle::recycle(&original, key)?;
            } else if original.try_exists().map_err(|e| e.to_string())? {
                return Err("原路径文件已变化，未移动文件".into());
            }
            Ok(original)
        }
    })
    .await;
    let mut g = state.lock().await;
    g.file_jobs.remove(id);
    let path = result.map_err(|e| format!("文件操作失败：{e}"))??;
    if restoring {
        set_path(&mut task, &path);
        task.deleted_at = None;
        task.error = None;
        task.phase = None;
        task.speed = 0;
        if let Err(err) = g.reinstate(task) {
            // The shell move already completed. Keep the actual path for a retry.
            if let Some(t) = g.deleted.iter_mut().find(|t| t.id == id) {
                set_path(t, &path);
            } else if let Some(t) = g.tasks.iter_mut().find(|t| t.id == id) {
                set_path(t, &path);
            }
            return Err(format!(
                "文件已还原到 {}，保存任务失败：{err}",
                path.display()
            ));
        }
    }
    Ok(())
}

pub fn inspect(files: Vec<(String, String, Option<String>)>) -> HashMap<String, &'static str> {
    let mut result = HashMap::new();
    let mut pending = Vec::new();
    let mut wanted = HashSet::new();
    for (id, path, key) in files {
        let path = Path::new(&path);
        let Some(key) = key else {
            result.insert(
                id,
                if matches!(path.try_exists(), Ok(false)) {
                    "missing"
                } else {
                    "unknown"
                },
            );
            continue;
        };
        if recycle::stamp(path).as_deref() == Some(&key) {
            result.insert(id, "local");
        } else {
            wanted.insert(key.clone());
            pending.push((id, key, path.try_exists()));
        }
    }
    if pending.is_empty() {
        return result;
    }
    let found = recycle::available(&wanted);
    for (id, key, exists) in pending {
        let status = match (&found, exists) {
            (Ok(bin), _) if bin.contains(&key) => "recycled",
            (Err(_), _) | (_, Err(_)) => "unknown",
            (_, Ok(true)) => "changed",
            _ => "missing",
        };
        result.insert(id, status);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::EngineEvent;
    use crate::storage::Storage;
    use tokio::sync::mpsc;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("flux-history-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn queue(&self) -> QueueState {
            let (tx, _) = mpsc::unbounded_channel();
            let mut q = QueueState::new(
                Storage::new(self.0.join("state.json")),
                self.0.join("manifest.json"),
                tx,
            );
            q.exiting = true; // deterministic assertions before the scheduler starts
            q
        }
        fn task(&self, q: &mut QueueState) -> String {
            let input = serde_json::from_value(serde_json::json!({
                "url":"https://example.com/archive.zip?secret=hidden",
                "headers":{"Cookie":"private-header"},
                "threads":3,"folder":self.0,"name":"archive.zip"
            }))
            .unwrap();
            q.add_tasks(vec![input], None).unwrap();
            q.tasks[0].id.clone()
        }
        fn complete(&self, q: &mut QueueState, id: &str) {
            std::fs::write(self.0.join("archive.zip"), b"old").unwrap();
            q.handle_engine_event(
                id,
                EngineEvent::Done {
                    size: 3,
                    md5: None,
                    sha256: None,
                },
            );
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn history_survives_restart_and_restores_without_network() {
        let f = Fixture::new();
        let mut q = f.queue();
        let id = f.task(&mut q);
        f.complete(&mut q, &id);
        q.control_task(&id, "remove").unwrap();
        assert!(q.snapshot().tasks.is_empty());
        let raw = std::fs::read_to_string(f.0.join("state.json")).unwrap();
        assert!(!raw.contains("private-header") && !raw.contains("secret=hidden"));
        let state = Arc::new(Mutex::new(f.queue()));
        assert_eq!(state.lock().await.deleted.len(), 1);
        file_action(state.clone(), &id, "restore").await.unwrap();
        let mut q = state.lock().await;
        assert!(q.deleted.is_empty());
        assert_eq!(q.tasks[0].status, TaskStatus::Done);
        assert_eq!(q.headers[&id]["Cookie"], "private-header");
        q.control_task(&id, "remove").unwrap();
        q.purge_deleted(&HashSet::from([id.clone()])).unwrap();
        assert!(!q.headers.contains_key(&id));
        assert!(f.queue().deleted.is_empty());
        assert_eq!(std::fs::read(f.0.join("archive.zip")).unwrap(), b"old");
    }

    #[test]
    fn missing_and_replaced_files_redownload_without_overwrite() {
        for replaced in [true, false] {
            let f = Fixture::new();
            let mut q = f.queue();
            let id = f.task(&mut q);
            f.complete(&mut q, &id);
            let path = f.0.join("archive.zip");
            q.control_task(&id, "remove").unwrap();
            std::fs::remove_file(&path).unwrap();
            if replaced {
                std::fs::write(&path, b"another").unwrap();
            }
            let mut q = f.queue();
            let state = inspect(vec![(
                id.clone(),
                q.deleted[0].path.clone(),
                q.deleted[0].file_id.clone(),
            )]);
            assert_eq!(state[&id], if replaced { "changed" } else { "missing" });
            q.control_task(&id, "redownload").unwrap();
            assert!(q.deleted.is_empty());
            assert_eq!(q.tasks[0].status, TaskStatus::Queued);
            assert_eq!(q.tasks[0].threads, 3);
            assert!(q.tasks[0].keep_name);
            assert_eq!(q.tasks[0].done, 0);
            assert_eq!(
                q.tasks[0].name,
                if replaced {
                    "archive (1).zip"
                } else {
                    "archive.zip"
                }
            );
            if replaced {
                assert_eq!(std::fs::read(path).unwrap(), b"another");
            }
        }
    }

    #[test]
    fn partial_cleanup_and_restart_from_zero() {
        let f = Fixture::new();
        let mut q = f.queue();
        let id = f.task(&mut q);
        let part = f.0.join("archive.zip.part");
        std::fs::write(&part, b"part").unwrap();
        q.tasks[0].done = 4;
        q.tasks[0].status = TaskStatus::Running;
        q.finish_removal(&id, false);
        assert!(!part.exists());
        let mut q = f.queue();
        assert!(q.tasks.is_empty());
        assert_eq!(q.deleted[0].done, 4);
        q.control_task(&id, "redownload").unwrap();
        assert_eq!(q.tasks[0].done, 0);
        assert_eq!(q.tasks[0].status, TaskStatus::Queued);
        q.update_task_url(&id, "https://other.example.org/file.zip", None)
            .unwrap();
        assert!(!q.headers.contains_key(&id));
    }

    #[test]
    fn migration_loads_legacy_history_without_requeuing() {
        let f = Fixture::new();
        let mut q = f.queue();
        let id = f.task(&mut q);
        f.complete(&mut q, &id);
        let p = f.0.join("state.json");
        let mut doc: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
        doc.as_object_mut().unwrap().remove("deleted");
        let record = doc["tasks"][0].as_object_mut().unwrap();
        record.remove("fileId");
        record.remove("keepName");
        std::fs::write(&p, serde_json::to_vec(&doc).unwrap()).unwrap();
        let q = f.queue();
        assert!(q.deleted.is_empty());
        assert_eq!(q.tasks[0].status, TaskStatus::Done);
        assert!(q.tasks[0].file_id.is_some());
    }

    #[tokio::test]
    #[ignore = "uses Windows Recycle Bin for an isolated test download"]
    async fn recycle_restart_and_restore_same_name() {
        let f = Fixture::new();
        let mut q = f.queue();
        let id = f.task(&mut q);
        f.complete(&mut q, &id);
        file_action(Arc::new(Mutex::new(q)), &id, "remove_with_file")
            .await
            .unwrap();
        let original = f.0.join("archive.zip");
        assert!(!original.exists());
        std::fs::write(&original, b"unrelated").unwrap();
        let state = Arc::new(Mutex::new(f.queue()));
        file_action(state.clone(), &id, "restore").await.unwrap();
        let q = f.queue();
        assert!(q.deleted.is_empty());
        assert_eq!(q.tasks[0].status, TaskStatus::Done);
        assert_eq!(q.tasks[0].name, "archive (1).zip");
        assert_eq!(std::fs::read(&q.tasks[0].path).unwrap(), b"old");
        assert_eq!(std::fs::read(original).unwrap(), b"unrelated");
    }

    #[tokio::test]
    async fn remove_running_then_redownload_from_history() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let f = Fixture::new();
        let mut q = f.queue();
        let id = f.task(&mut q);
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        q.tasks[0].url = format!("http://{}/a", server.local_addr().unwrap());
        q.settings.proxy = "direct".into();
        q.exiting = false;
        let (tx, mut events) = mpsc::unbounded_channel();
        q.engine_tx = tx;
        q.pump();
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            let mut buf = [0u8; 2048];
            let (mut first, _) = server.accept().await.unwrap();
            first.read(&mut buf).await.unwrap();
            first
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\npar")
                .await
                .unwrap();
            while q.tasks[0].done == 0 {
                let (_, ev) = events.recv().await.unwrap();
                q.handle_engine_event(&id, ev);
            }
            q.control_task(&id, "remove").unwrap();
            while !q.active.is_empty() {
                let (_, ev) = events.recv().await.unwrap();
                q.handle_engine_event(&id, ev);
            }
            assert!(q.tasks.is_empty());
            assert_eq!(q.deleted[0].done, 3);
            assert!(!f.0.join("archive.zip.part").exists());
            q.control_task(&id, "redownload").unwrap();
            let (mut second, _) = server.accept().await.unwrap();
            second.read(&mut buf).await.unwrap();

            second
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\nnewfile")
                .await
                .unwrap();
            while !q.active.is_empty() {
                let (_, ev) = events.recv().await.unwrap();
                q.handle_engine_event(&id, ev);
            }
        })
        .await
        .unwrap();
        assert_eq!(q.tasks[0].status, TaskStatus::Done);
        assert!(q.deleted.is_empty());
        assert_eq!(std::fs::read(&q.tasks[0].path).unwrap(), b"newfile");
    }

    #[test]
    fn failed_persistence_keeps_original_and_partial() {
        let f = Fixture::new();
        let mut q = f.queue();
        let id = f.task(&mut q);
        let part = f.0.join("archive.zip.part");
        std::fs::write(&part, b"part").unwrap();
        q.store = Storage::new(f.0.clone());
        assert!(q.control_task(&id, "remove").is_err());
        assert_eq!(q.tasks.len(), 1);
        assert!(q.deleted.is_empty());
        assert!(part.exists());
    }

    #[tokio::test]
    async fn late_collision_at_publish_preserves_external_file() {
        let f = Fixture::new();
        let dest = f.0.join("new.zip");
        let mut out = crate::engine::output::Output::new(dest.clone());
        out.prepare(None).unwrap();
        out.write_at(0, b"download").await.unwrap();
        std::fs::write(&dest, b"other").unwrap();
        let (_tx, rx) = tokio::sync::watch::channel(false);
        assert!(out.publish(None, &rx).await.is_err());
        assert_eq!(std::fs::read(dest).unwrap(), b"other");
    }
}
