use crate::bridge::{IncomingOffer, Ticket, TicketEvent, TicketReply};
use crate::engine::output::compute_file_hashes;
use crate::engine::transfer::{run_transfer, TransferJob};
use crate::engine::{ClientPool, EngineEvent, HttpCtx, RateLimiter};
use crate::model::{
    create_task, match_category, now_ms, reserve_paths, sanitize_custom_headers, sanitize_filename,
    unique_file, validate_http_url, validate_proxy_url, validate_settings, AddInput, Offer,
    PostAction, Settings, StateSnapshot, Task, TaskStatus, TransferPhase,
};
use crate::storage::Storage;
use crate::win::{
    registered_host, resolve_system_proxy, run_post_action,
    set_autostart, trim_process_memory, write_zone_identifier,
};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch, Mutex};
use url::Url;

pub struct ActiveJob {
    stream_offset: Option<u64>,
    last_progress: Instant,
    cancel_tx: watch::Sender<bool>,
    task_limiter: RateLimiter,
    stop_kind: Option<String>,
}

pub struct QueueState {
    pub store: Storage,
    pub settings: Settings,
    pub tasks: Vec<Task>,
    pub deleted: Vec<Task>,
    pub file_jobs: HashMap<String, PathBuf>,
    pub headers: HashMap<String, HashMap<String, String>>,
    pub pending: HashMap<String, (Offer, Ticket)>,
    pub tickets: HashMap<String, Ticket>,
    pub active: HashMap<String, ActiveJob>,
    pub last_done: HashMap<String, u64>,
    pub client_pool: ClientPool,
    pub global_limiter: RateLimiter,
    pub history: Vec<u64>,
    pub speed: u64,
    pub sample_at: Instant,
    pub idle_since: Option<Instant>,
    pub compacted: bool,
    pub integration: bool,
    pub post_action_at: Option<u64>,
    pub exiting: bool,
    pub dirty: bool,
    pub manifest_path: PathBuf,
    pub engine_tx: mpsc::UnboundedSender<(String, EngineEvent)>,
}

impl QueueState {
    pub fn new(
        store: Storage,
        manifest_path: PathBuf,
        engine_tx: mpsc::UnboundedSender<(String, EngineEvent)>,
    ) -> Self {
        let (settings, tasks, headers) = store.load();
        let (mut deleted, mut tasks): (Vec<_>, Vec<_>) =
            tasks.into_iter().partition(|t| t.deleted_at.is_some());
        deleted.sort_by_key(|t| std::cmp::Reverse(t.deleted_at));
        // Migrate completed downloads saved before file identities were recorded.
        for t in &mut tasks {
            if t.status == TaskStatus::Done && t.file_id.is_none()
                && fs::metadata(&t.path).is_ok_and(|m| m.len() == t.done) {
                t.file_id = crate::recycle::stamp(Path::new(&t.path));
            }
        }
        let integration = registered_host(&manifest_path);
        let global_limiter = RateLimiter::new(settings.limit);
        Self {
            store,
            settings,
            tasks,
            deleted,
            file_jobs: HashMap::new(),
            headers,
            pending: HashMap::new(),
            tickets: HashMap::new(),
            active: HashMap::new(),
            last_done: HashMap::new(),
            client_pool: ClientPool::default(),
            global_limiter,
            history: Vec::new(),
            speed: 0,
            sample_at: Instant::now(),
            idle_since: Some(Instant::now()),
            compacted: false,
            integration,
            post_action_at: None,
            exiting: false,
            dirty: true,
            manifest_path,
            engine_tx,
        }
    }

    pub fn snapshot(&self) -> StateSnapshot {
        let offers = self.pending.values().map(|(o, _)| o.clone()).collect();
        let post_action_seconds = self.post_action_at.map(|target| {
            let now = now_ms();
            if target > now {
                ((target - now) + 999) / 1000
            } else {
                1
            }
        });
        StateSnapshot {
            version: env!("CARGO_PKG_VERSION"),
            tasks: self.tasks.clone(),
            deleted: self.deleted.clone(),
            settings: self.settings.clone(),
            offers,
            history: self.history.clone(),
            speed: self.speed,
            integration: self.integration,
            post_action_seconds,
            post_action_kind: self.settings.post_action,
        }
    }

    pub fn save_disk(&self) {
        let _ = self.persist();
    }

    pub(crate) fn persist(&self) -> Result<(), String> {
        self.store.save(&self.settings, self.tasks.iter().chain(&self.deleted), &self.headers)
    }

    pub(crate) fn reserved(&self) -> std::collections::HashSet<String> {
        let mut used = reserve_paths(&self.tasks);
        for path in self.file_jobs.values() {
            let path = path.to_string_lossy().to_ascii_lowercase();
            used.insert(format!("{path}.part"));
            used.insert(format!("{path}.part.json"));
            used.insert(format!("{path}.part.segs"));
            used.insert(path);
        }
        used
    }

    pub fn receive_offer(&mut self, incoming: IncomingOffer) -> Result<bool, String> {
        let ticket = incoming.ticket;
        if self.exiting {
            let _ = ticket.reply_tx.send(TicketReply::Fallback(None));
            return Ok(false);
        }
        let offer = ticket.offer.clone();
        if !self.settings.confirm && offer.source != "clipboard" {
            let input = AddInput {
                url: offer.url.clone(),
                name: Some(offer.name.clone()),
                folder: None,
                threads: None,
                limit: None,
                scheduled: None,
                expected_hash: None,
                headers: if ticket.headers.is_empty() {
                    None
                } else {
                    Some(ticket.headers.clone())
                },
                offer_id: None,
                remember: None,
                hls_variant: None,
            };
            self.add_tasks(vec![input], Some(ticket))?;
            return Ok(false);
        }
        let id = offer.id.clone();
        self.pending.insert(id, (offer, ticket));
        self.dirty = true;
        Ok(true)
    }

    pub fn add_clipboard_offer(&mut self, url: String, name: String) -> bool {
        if self.pending.values().any(|(o, _)| o.url == url) {
            return false;
        }
        let id = uuid::Uuid::new_v4().to_string();
        let offer = Offer {
            id: id.clone(),
            name,
            url,
            source: "clipboard".into(),
            size: 0,
        };
        let (reply_tx, _rx) = mpsc::unbounded_channel();
        let (_etx, erx) = mpsc::unbounded_channel();
        let dummy = Ticket {
            offer: offer.clone(),
            headers: HashMap::new(),
            stream: false,
            reply_tx,
            event_rx: Arc::new(Mutex::new(erx)),
        };
        self.pending.insert(id, (offer, dummy));
        self.dirty = true;
        true
    }

    pub fn dismiss_offer(&mut self, offer_id: &str, kind: &str) {
        if let Some((_, ticket)) = self.pending.remove(offer_id) {
            if kind == "cancel" {
                let _ = ticket.reply_tx.send(TicketReply::Cancel(None));
            } else {
                let _ = ticket.reply_tx.send(TicketReply::Fallback(None));
            }
            self.dirty = true;
        }
    }

    pub fn add_tasks(
        &mut self,
        inputs: Vec<AddInput>,
        direct_ticket: Option<Ticket>,
    ) -> Result<(), String> {
        if inputs.is_empty() {
            return Err("请输入下载地址".into());
        }
        let mut used = self.reserved();
        let mut ticket = direct_ticket;
        let mut remember_auto = false;

        if ticket.is_none() {
            if let Some(ref oid) = inputs[0].offer_id {
                let Some((offer, tk)) = self.pending.remove(oid) else {
                    return Err("请求已结束".into());
                };
                if inputs.len() != 1 || inputs[0].url.trim() != offer.url {
                    let _ = tk.reply_tx.send(TicketReply::Fallback(None));
                    return Err("请求已失效".into());
                }
                if inputs[0].remember == Some(true) {
                    remember_auto = true;
                }
                if offer.source != "clipboard" {
                    ticket = Some(tk);
                }
            }
        }

        let mut added = Vec::with_capacity(inputs.len());
        for mut item in inputs {
            if let Some(ref tk) = ticket {
                if item.headers.is_none() && !tk.headers.is_empty() {
                    item.headers = Some(tk.headers.clone());
                }
            }
            let (mut task, hdrs) = create_task(item, &self.settings, &mut used)?;
            if let Some(ref tk) = ticket {
                if task.status == TaskStatus::Scheduled {
                    return Err("接管任务需要立即启动".into());
                }
                task.total = tk.offer.size;
            }
            added.push((task, hdrs));
        }

        if let Some(tk) = ticket {
            let tid = added[0].0.id.clone();
            self.tickets.insert(tid, tk);
        }

        for (task, hdrs) in added {
            let id = task.id.clone();
            if !hdrs.is_empty() {
                self.headers.insert(id, hdrs);
            }
            self.tasks.insert(0, task);
        }

        if remember_auto {
            self.settings.confirm = false;
        }
        self.save_disk();
        self.pump();
        self.dirty = true;
        Ok(())
    }

    pub fn pump(&mut self) {
        if self.exiting || self.active.len() >= self.settings.concurrent as usize {
            return;
        }
        let now = now_ms();
        let has_eligible = self.tasks.iter().any(|t| {
            !self.active.contains_key(&t.id)
                && (t.status == TaskStatus::Queued
                    || (t.status == TaskStatus::Scheduled && t.scheduled <= now))
        });
        if !has_eligible {
            return;
        }
        let mut eligible: Vec<(usize, i64, u64)> = self
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                !self.active.contains_key(&t.id)
                    && (t.status == TaskStatus::Queued
                        || (t.status == TaskStatus::Scheduled && t.scheduled <= now))
            })
            .map(|(idx, t)| (idx, t.priority, t.created))
            .collect();

        eligible.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)));

        for (idx, _, _) in eligible {
            if self.active.len() >= self.settings.concurrent as usize {
                break;
            }
            self.start_task(idx);
        }
    }

    pub fn compact_idle(&mut self) {
        if !self.active.is_empty() {
            return;
        }
        self.client_pool.clear();
        self.history.clear();
        self.history.shrink_to_fit();
        self.last_done.clear();
        self.last_done.shrink_to_fit();
        for t in self.tasks.iter_mut().chain(&mut self.deleted) {
            t.history.clear();
            t.history.shrink_to_fit();
            if t.status == TaskStatus::Done {
                t.parts.clear();
                t.parts.shrink_to_fit();
            }
        }
        self.tasks.shrink_to_fit();
        self.deleted.shrink_to_fit();
        self.headers.shrink_to_fit();
        self.tickets.shrink_to_fit();
        self.active.shrink_to_fit();
        self.file_jobs.shrink_to_fit();
        self.store.shrink_idle();
        trim_process_memory();
        self.compacted = true;
    }

    fn resolve_proxies_for(&self, url: &str) -> Result<Vec<String>, String> {
        match self.settings.proxy.as_str() {
            "direct" => Ok(Vec::new()),
            "system" => Ok(resolve_system_proxy(url)),
            custom => Ok(vec![validate_proxy_url(custom)?]),
        }
    }

    fn start_task(&mut self, idx: usize) {
        let (id, raw_url, task_limit, task_threads, task_path, expected_hash, hls_variant) = {
            let task = &mut self.tasks[idx];
            task.status = TaskStatus::Running;
            task.phase = None;
            task.error = None;
            task.speed = 0;
            (
                task.id.clone(),
                task.url.clone(),
                task.limit,
                task.threads,
                task.path.clone(),
                task.expected_hash.clone(),
                task.hls_variant,
            )
        };
        self.last_done.remove(&id);

        let url = match Url::parse(&raw_url) {
            Ok(u) => u,
            Err(_) => {
                self.tasks[idx].status = TaskStatus::Error;
                self.tasks[idx].error = Some("无效的下载地址".into());
                self.dirty = true;
                return;
            }
        };

        let proxies = match self.resolve_proxies_for(url.as_str()) {
            Ok(p) => p,
            Err(e) => {
                self.tasks[idx].status = TaskStatus::Error;
                self.tasks[idx].error = Some(e);
                self.dirty = true;
                return;
            }
        };

        let ticket = self.tickets.get(&id).cloned();
        let headers = self.headers.get(&id).cloned().unwrap_or_default();
        let browser_file = ticket.as_ref().is_some_and(|tk| tk.offer.source == "auto")
            || headers.keys().any(|k| k.eq_ignore_ascii_case("cookie"));
        let browser_size = ticket.as_ref().map_or(0, |tk| tk.offer.size);

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let task_limiter = RateLimiter::new(task_limit);
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();

        let http = match HttpCtx::with_pool(
            &self.client_pool,
            &proxies,
            self.settings.verify_https,
            url,
            headers,
            self.settings.retries,
            browser_file,
            browser_size,
            cancel_rx,
            task_limiter.clone(),
            self.global_limiter.clone(),
            ev_tx,
        ) {
            Ok(c) => c,
            Err(e) => {
                self.tasks[idx].status = TaskStatus::Error;
                self.tasks[idx].error = Some(e.to_string());
                self.dirty = true;
                return;
            }
        };

        let job = TransferJob {
            path: PathBuf::from(&task_path),
            threads: task_threads,
            expected_hash,
            hls_variant,
            has_custom_name: self.tasks[idx].keep_name,
            ticket,
        };

        let job_id = id.clone();
        self.tasks[idx].phase = Some(TransferPhase::Connecting);
        let forward = self.engine_tx.clone();
        tokio::spawn(async move {
            while let Some(ev) = ev_rx.recv().await {
                let _ = forward.send((job_id.clone(), ev));
            }
        });
        tokio::spawn(run_transfer(http, job));

        self.active.insert(
            id,
            ActiveJob {
                stream_offset: None,
                last_progress: Instant::now(),
                cancel_tx,
                task_limiter,
                stop_kind: None,
            },
        );
        self.idle_since = None;
        self.compacted = false;
        self.dirty = true;
    }

    pub fn handle_engine_event(
        &mut self,
        id: &str,
        ev: EngineEvent,
    ) -> Option<(String, String)> {
        let mut notify_msg: Option<(String, String)> = None;
        match ev {
            EngineEvent::Retrying(n) => {
                if let Some(t) = self.tasks.iter_mut().find(|t| t.id == id) {
                    t.phase = Some(TransferPhase::Retrying(n));
                    t.speed = 0;
                    self.dirty = true;
                }
            }
            EngineEvent::StreamProgress {
                verified,
                retained,
                total,
            } => {
                if let Some(job) = self.active.get_mut(id) {
                    if job.stream_offset.is_none_or(|previous| verified < previous) {
                        self.last_done.insert(id.to_owned(), verified);
                    }
                    job.stream_offset = Some(verified);
                    job.last_progress = Instant::now();
                }
                if let Some(t) = self.tasks.iter_mut().find(|t| t.id == id) {
                    t.done = retained;
                    t.total = total;
                    t.phase = (verified < retained).then_some(TransferPhase::Checking);
                    t.parts = vec![if total > 0 {
                        retained as f32 / total as f32
                    } else {
                        0.0
                    }];
                    self.dirty = true;
                }
            }
            EngineEvent::Progress { done, total, parts } => {
                if let Some(t) = self.tasks.iter_mut().find(|x| x.id == id) {
                    if t.done != done
                        || matches!(
                            t.phase,
                            Some(TransferPhase::Connecting | TransferPhase::Retrying(_))
                        )
                    {
                        t.phase = None;
                        if let Some(job) = self.active.get_mut(id) {
                            job.last_progress = Instant::now();
                        }
                    }
                    t.done = done;
                    if total > 0 {
                        t.total = total;
                    }
                    t.parts = parts;
                    self.dirty = true;
                }
            }
            EngineEvent::Filename(new_name) => {
                let used = self.reserved();
                let mut used_mut = used;
                if let Some(t) = self.tasks.iter_mut().find(|x| x.id == id) {
                    if !new_name.eq_ignore_ascii_case(&t.name) && t.done == 0 {
                        let old_path = PathBuf::from(&t.path);
                        let dir = old_path.parent().unwrap_or_else(|| Path::new(&self.settings.folder));
                        let dest = unique_file(dir, &new_name, &mut used_mut);
                        let old_part = format!("{}.part", t.path);
                        let new_part = format!("{}.part", dest.to_string_lossy());
                        let _ = fs::rename(&old_part, &new_part);
                        t.name = dest.file_name().and_then(|s| s.to_str()).unwrap_or(&new_name).to_string();
                        t.path = dest.to_string_lossy().into_owned();
                        t.category = match_category(&t.name, &self.settings.categories);
                        self.dirty = true;
                    }
                }
            }
            EngineEvent::Format(ext) => {
                let mut used = self.reserved();
                if let Some(t) = self.tasks.iter_mut().find(|x| x.id == id) {
                    if !t.name.to_ascii_lowercase().ends_with(&format!(".{ext}")) {
                        let stem = Path::new(&t.name)
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("video");
                        let next_name = format!("{stem}.{ext}");
                        let old_path = PathBuf::from(&t.path);
                        let dir = old_path.parent().unwrap_or_else(|| Path::new(&self.settings.folder));
                        let dest = unique_file(dir, &next_name, &mut used);
                        let _ = fs::rename(format!("{}.part", t.path), format!("{}.part", dest.to_string_lossy()));
                        let _ = fs::rename(
                            format!("{}.part.json", t.path),
                            format!("{}.part.json", dest.to_string_lossy()),
                        );
                        t.name = dest.file_name().and_then(|s| s.to_str()).unwrap_or(&next_name).to_string();
                        t.path = dest.to_string_lossy().into_owned();
                        t.category = match_category(&t.name, &self.settings.categories);
                        self.dirty = true;
                    }
                }
            }
            EngineEvent::Ready => {
                // Keep the ticket until Done/Error so streamed takeovers can still be answered.
                if let Some(tk) = self.tickets.get(id).cloned() {
                    let _ = tk.reply_tx.send(TicketReply::Ready);
                    // A browser stream holds the receiver and consumes Commit itself;
                    // its completion is acknowledged by the Done handler.
                    if let Ok(mut rx) = tk.event_rx.clone().try_lock_owned() {
                        let reply_tx = tk.reply_tx.clone();
                        let engine_tx = self.engine_tx.clone();
                        let tid = id.to_string();
                        tokio::spawn(async move {
                            match rx.recv().await {
                                Some(TicketEvent::Commit) => {
                                    let _ = reply_tx.send(TicketReply::Accepted);
                                }
                                _ => {
                                    let _ = engine_tx.send((tid, EngineEvent::TakeoverLost));
                                }
                            }
                        });
                    }
                }
            }
            EngineEvent::TakeoverLost => {
                // The browser kept its own download (fallback, timeout or disconnect):
                // drop our duplicate transfer.
                self.tickets.remove(id);
                if let Some(job) = self.active.get_mut(id) {
                    if job.stop_kind.as_deref() != Some("remove") {
                        job.stop_kind = Some("discard".into());
                    }
                    let _ = job.cancel_tx.send(true);
                }
                self.dirty = true;
            }
            EngineEvent::Done { size, md5, sha256 } => {
                let stop = self.active.remove(id).and_then(|a| a.stop_kind);
                self.last_done.remove(id);
                if let Some(tk) = self.tickets.remove(id) {
                    let _ = tk.reply_tx.send(TicketReply::Accepted);
                }
                if let Some(t) = self.tasks.iter_mut().find(|x| x.id == id) {
                    write_zone_identifier(Path::new(&t.path));
                    t.status = TaskStatus::Done;
                    t.file_id = crate::recycle::stamp(Path::new(&t.path));
                    t.phase = None;
                    t.done = size;
                    t.total = size;
                    t.speed = 0;
                    t.md5 = md5;
                    t.sha256 = sha256;
                    t.parts = vec![1.0; t.parts.len().max(1)];
                    notify_msg = Some(("下载完成".into(), t.name.clone()));
                }
                if matches!(stop.as_deref(), Some("remove" | "discard")) {
                    self.finish_removal(id, stop.as_deref() == Some("discard"));
                    notify_msg = None;
                } else {
                    self.save_disk();
                    self.check_post_action_trigger();
                }
                self.pump();
                self.dirty = true;
            }
            EngineEvent::Stopped => {
                let stop_kind = self.active.remove(id).and_then(|a| a.stop_kind);
                self.last_done.remove(id);
                if let Some(tk) = self.tickets.remove(id) {
                    let _ = tk.reply_tx.send(TicketReply::Fallback(None));
                }
                if matches!(stop_kind.as_deref(), Some("remove" | "discard")) {
                    self.finish_removal(id, stop_kind.as_deref() == Some("discard"));
                } else if let Some(t) = self.tasks.iter_mut().find(|x| x.id == id) {
                    t.status = if self.exiting {
                        TaskStatus::Queued
                    } else {
                        TaskStatus::Paused
                    };
                    t.phase = None;
                    t.speed = 0;
                    self.save_disk();
                }
                self.pump();
                self.dirty = true;
            }
            EngineEvent::Error(msg) => {
                let stop_kind = self.active.remove(id).and_then(|a| a.stop_kind);
                self.last_done.remove(id);
                if let Some(tk) = self.tickets.remove(id) {
                    let _ = tk.reply_tx.send(TicketReply::Fallback(Some(msg.clone())));
                }
                if matches!(stop_kind.as_deref(), Some("remove" | "discard")) {
                    self.finish_removal(id, stop_kind.as_deref() == Some("discard"));
                } else if let Some(t) = self.tasks.iter_mut().find(|x| x.id == id) {
                    t.status = TaskStatus::Error;
                    t.phase = None;
                    t.speed = 0;
                    t.error = Some(msg.clone());
                    notify_msg = Some(("下载失败".into(), format!("{} · {}", t.name, msg)));
                    self.save_disk();
                }
                self.pump();
                self.dirty = true;
            }
        }
        notify_msg
    }

    pub fn control_task(&mut self, id: &str, kind: &str) -> Result<(), String> {
        if self.file_jobs.contains_key(id) {
            return Err("正在处理文件".into());
        }
        if kind == "redownload" {
            return self.redownload(id);
        }
        let idx = self
            .tasks
            .iter()
            .position(|t| t.id == id)
            .ok_or_else(|| "任务不存在".to_string())?;

        match kind {
            "move_top" => {
                let max_prio = self.tasks.iter().map(|t| t.priority).max().unwrap_or(0);
                self.tasks[idx].priority = max_prio + 1;
                self.save_disk();
                self.pump();
                self.dirty = true;
                return Ok(());
            }
            "pause" => {
                if let Some(job) = self.active.get_mut(id) {
                    job.stop_kind.get_or_insert_with(|| "pause".into());
                    let _ = job.cancel_tx.send(true);
                } else if self.tasks[idx].status != TaskStatus::Done {
                    self.tasks[idx].status = TaskStatus::Paused;
                    self.tasks[idx].speed = 0;
                    self.save_disk();
                    self.dirty = true;
                }
                return Ok(());
            }
            "resume" => {
                if self.active.contains_key(id) || self.tasks[idx].status == TaskStatus::Done {
                    return Ok(());
                }
                self.tasks[idx].status = TaskStatus::Queued;
                self.tasks[idx].error = None;
                self.save_disk();
                self.pump();
                self.dirty = true;
                return Ok(());
            }
            "remove" => {
                if let Some(job) = self.active.get_mut(id) {
                    job.stop_kind = Some(kind.into());
                    let _ = job.cancel_tx.send(true);
                } else {
                    self.archive(id, false)?;
                }
                return Ok(());
            }
            _ => return Err("未知任务操作".into()),
        }
    }

    pub fn rename_task(&mut self, id: &str, new_name: &str) -> Result<(), String> {
        let clean = sanitize_filename("https://local.invalid/file", Some(new_name));
        if clean.is_empty() {
            return Err("文件名无效".into());
        }
        let mut used = self.reserved();
        let t = self
            .tasks
            .iter_mut()
            .find(|x| x.id == id)
            .ok_or_else(|| "任务不存在".to_string())?;
        if self.active.contains_key(id) || self.file_jobs.contains_key(id) {
            return Err("请先暂停任务再重命名".into());
        }
        let old_path = PathBuf::from(&t.path);
        if t.status == TaskStatus::Done && t.file_id.is_some() && crate::recycle::stamp(&old_path) != t.file_id {
            return Err("原文件已变化，请先检查文件状态".into());
        }
        let dir = old_path.parent().unwrap_or_else(|| Path::new(&self.settings.folder));
        let dest = unique_file(dir, &clean, &mut used);
        if old_path.exists() {
            fs::rename(&old_path, &dest).map_err(|e| format!("重命名失败: {e}"))?;
        }
        let old_part = PathBuf::from(format!("{}.part", t.path));
        if old_part.exists() {
            let _ = fs::rename(&old_part, format!("{}.part", dest.to_string_lossy()));
        }
        let old_meta = PathBuf::from(format!("{}.part.json", t.path));
        if old_meta.exists() {
            let _ = fs::rename(&old_meta, format!("{}.part.json", dest.to_string_lossy()));
        }
        t.name = dest.file_name().and_then(|s| s.to_str()).unwrap_or(&clean).to_string();
        t.keep_name = true;
        t.path = dest.to_string_lossy().into_owned();
        t.category = match_category(&t.name, &self.settings.categories);
        self.save_disk();
        self.dirty = true;
        Ok(())
    }

    pub fn update_task_url(
        &mut self,
        id: &str,
        new_url: &str,
        headers: Option<HashMap<String, String>>,
    ) -> Result<(), String> {
        if self.active.contains_key(id) {
            return Err("请先暂停任务再更新链接".into());
        }
        let valid = validate_http_url(new_url)?;
        let clean_hdrs = sanitize_custom_headers(headers)?;
        let t = self
            .tasks
            .iter_mut()
            .find(|x| x.id == id)
            .ok_or_else(|| "任务不存在".to_string())?;
        if t.status == TaskStatus::Done {
            return Err("已完成任务无需更新链接".into());
        }
        if Url::parse(&t.url).ok().zip(Url::parse(&valid).ok())
            .is_none_or(|(old, new)| !crate::engine::same_origin(&old, &new)) {
            self.headers.remove(id);
            t.has_headers = false;
        }
        t.url = valid;
        t.error = None;
        if !clean_hdrs.is_empty() {
            t.has_headers = true;
            self.headers.insert(id.to_string(), clean_hdrs);
        }
        t.status = TaskStatus::Queued;
        self.save_disk();
        self.pump();
        self.dirty = true;
        Ok(())
    }

    pub fn tune_task(&mut self, id: &str, limit: u64) -> Result<(), String> {
        let t = self
            .tasks
            .iter_mut()
            .find(|x| x.id == id)
            .ok_or_else(|| "任务不存在".to_string())?;
        t.limit = limit;
        if let Some(job) = self.active.get(id) {
            job.task_limiter.set(limit);
        }
        self.save_disk();
        self.dirty = true;
        Ok(())
    }

    pub fn update_settings(&mut self, next: Settings, exe_path: &Path) -> Result<(), String> {
        let validated = validate_settings(next)?;
        if validated.auto_start != self.settings.auto_start {
            set_autostart(validated.auto_start, exe_path)?;
        }
        self.global_limiter.set(validated.limit);
        if validated.post_action == PostAction::None {
            self.post_action_at = None;
        }
        self.settings = validated;
        self.save_disk();
        self.pump();
        self.dirty = true;
        Ok(())
    }

    fn check_post_action_trigger(&mut self) {
        if self.exiting || self.settings.post_action == PostAction::None || !self.pending.is_empty() {
            return;
        }
        if self.tasks.is_empty() || self.tasks.iter().any(|t| t.status != TaskStatus::Done) {
            return;
        }
        match self.settings.post_action {
            PostAction::Sound => {
                run_post_action(PostAction::Sound);
                self.settings.post_action = PostAction::None;
            }
            PostAction::Exit => {
                self.post_action_at = Some(now_ms() + 3_000);
            }
            PostAction::Shutdown | PostAction::Sleep | PostAction::Hibernate => {
                self.post_action_at = Some(now_ms() + 60_000);
            }
            PostAction::None => {}
        }
        self.dirty = true;
    }

    pub fn tick(&mut self) -> Option<PostAction> {
        if self.exiting {
            return None;
        }
        self.pump();

        let elapsed = self.sample_at.elapsed().as_secs_f64().max(0.05);
        self.sample_at = Instant::now();

        if !self.active.is_empty() || self.speed > 0 {
            self.idle_since = None;
            self.compacted = false;
            let mut total_speed = 0u64;
            for t in &mut self.tasks {
                if let Some(job) = self.active.get(&t.id) {
                    // Count wire progress independently of the retained prefix during replay.
                    let offset = job.stream_offset.unwrap_or(t.done);
                    let prev = self
                        .last_done
                        .insert(t.id.clone(), offset)
                        .unwrap_or(offset);
                    let spd = ((offset.saturating_sub(prev)) as f64 / elapsed).round() as u64;
                    if job.last_progress.elapsed() >= Duration::from_secs(3)
                        && !matches!(t.phase, Some(TransferPhase::Retrying(_)))
                    {
                        t.phase = Some(TransferPhase::Waiting);
                    }
                    t.speed = spd;
                    total_speed += spd;
                    if t.history.len() >= 60 {
                        t.history.remove(0);
                    }
                    t.history.push(spd);
                }
            }
            self.speed = total_speed;
            if self.history.len() >= 60 {
                self.history.remove(0);
            }
            self.history.push(total_speed);
            self.dirty = true;
        } else if !self.compacted {
            let since = *self.idle_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_secs(15) {
                self.compact_idle();
            }
        }

        if let Some(target_ms) = self.post_action_at {
            if !self.pending.is_empty()
                || self.settings.post_action == PostAction::None
                || self.tasks.iter().any(|t| t.status != TaskStatus::Done)
            {
                self.post_action_at = None;
                self.dirty = true;
                return None;
            }
            self.dirty = true;
            if now_ms() >= target_ms {
                let action = self.settings.post_action;
                self.post_action_at = None;
                self.settings.post_action = PostAction::None;
                return Some(action);
            }
        }
        None
    }
}

pub async fn compute_hash_for_task(
    state: Arc<Mutex<QueueState>>,
    id: String,
) -> Result<(), String> {
    let path = {
        let g = state.lock().await;
        let t = g
            .tasks
            .iter()
            .find(|x| x.id == id)
            .ok_or_else(|| "任务不存在".to_string())?;
        if t.status != TaskStatus::Done {
            return Err("仅已完成任务可计算校验值".into());
        }
        if t.file_id.is_some() && crate::recycle::stamp(Path::new(&t.path)) != t.file_id {
            return Err("原文件已变化，请先检查文件状态".into());
        }
        PathBuf::from(&t.path)
    };
    let (_tx, cancel_rx) = watch::channel(false);
    let (_sz, md5_hex, sha_hex) = compute_file_hashes(&path, &cancel_rx)
        .await
        .map_err(|e| e.to_string())?;
    let mut g = state.lock().await;
    if let Some(t) = g.tasks.iter_mut().find(|x| x.id == id && x.status == TaskStatus::Done && Path::new(&x.path) == path) {
        t.md5 = Some(md5_hex);
        t.sha256 = Some(sha_hex);
        g.save_disk();
        g.dirty = true;
    }
    Ok(())
}

pub fn make_simple_http_ctx(
    settings: &Settings,
    url: &Url,
    headers: HashMap<String, String>,
) -> Result<HttpCtx, String> {
    let proxies = match settings.proxy.as_str() {
        "direct" => Vec::new(),
        "system" => resolve_system_proxy(url.as_str()),
        custom => vec![validate_proxy_url(custom)?],
    };
    let (_tx, cancel_rx) = watch::channel(false);
    let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
    HttpCtx::with_pool(
        &ClientPool::default(),
        &proxies,
        settings.verify_https,
        url.clone(),
        headers,
        settings.retries,
        false,
        0,
        cancel_rx,
        RateLimiter::new(0),
        RateLimiter::new(0),
        ev_tx,
    )
    .map_err(|e| e.to_string())
}

/// Locate `extension/` and `bridge/`. Release layout mirrors the original app:
/// `<dir>\FluxDown.exe` + `<dir>\resources\{bridge,extension}`, because
/// FluxDownHost.exe verifies the pipe server is `..\..\FluxDown.exe` next to itself.
pub fn resolve_resource_paths() -> (PathBuf, PathBuf, PathBuf) {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let dev_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let roots = [exe_dir.join("resources"), exe_dir, dev_root];
    let pick = |name: &str| {
        roots
            .iter()
            .map(|r| r.join(name))
            .find(|p| p.exists())
            .unwrap_or_else(|| roots[0].join(name))
    };
    let ext_dir = pick("extension");
    let bridge_dir = pick("bridge");
    let manifest_path = bridge_dir.join("com.fluxdown.host.json");
    let host_exe = bridge_dir.join("FluxDownHost.exe");
    (ext_dir, manifest_path, host_exe)
}

pub async fn wait_shutdown(state: Arc<Mutex<QueueState>>) {
    let (pending_ids, active_txs) = {
        let mut g = state.lock().await;
        g.exiting = true;
        let p_ids: Vec<String> = g.pending.keys().cloned().collect();
        for id in &p_ids {
            if let Some((_, tk)) = g.pending.remove(id) {
                let _ = tk.reply_tx.send(TicketReply::Fallback(None));
            }
        }
        let txs: Vec<_> = g.active.values().map(|a| a.cancel_tx.clone()).collect();
        (p_ids, txs)
    };
    let _ = pending_ids;
    for tx in active_txs {
        let _ = tx.send(true);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let empty = {
            let g = state.lock().await;
            g.active.is_empty() && g.file_jobs.is_empty()
        };
        if empty {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let g = state.lock().await;
    g.save_disk();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_idle_releases_transient_buffers_and_client_pool() {
        let dir = std::env::temp_dir().join(format!("flux_idle_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut q = QueueState::new(
            Storage::new(dir.join("state.json")),
            dir.join("manifest.json"),
            tx,
        );
        q.exiting = true;
        let _ = q.client_pool.resolve(&[], true).unwrap();
        q.history = vec![1024; 60];
        q.last_done.insert("t1".into(), 512);
        let input = AddInput {
            url: "https://example.com/a.bin".into(),
            name: Some("a.bin".into()),
            folder: Some(dir.to_string_lossy().into()),
            threads: Some(4),
            limit: None,
            scheduled: None,
            expected_hash: None,
            headers: None,
            offer_id: None,
            remember: None,
            hls_variant: None,
        };
        q.add_tasks(vec![input], None).unwrap();
        q.tasks[0].status = TaskStatus::Done;
        q.tasks[0].parts = vec![1.0; 16];
        q.tasks[0].history = vec![2048; 60];

        q.compact_idle();
        assert!(q.compacted);
        assert_eq!(q.history.capacity(), 0);
        assert_eq!(q.last_done.capacity(), 0);
        assert_eq!(q.tasks[0].history.capacity(), 0);
        assert_eq!(q.tasks[0].parts.capacity(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
