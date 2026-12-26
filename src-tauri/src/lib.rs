pub mod bridge;
pub mod engine;
mod history;
pub mod model;
mod progress;
pub mod queue;
mod recycle;
#[cfg(windows)]
mod share;
pub mod storage;
pub mod win;

use crate::bridge::{start_bridge, BridgeHandle};
use crate::engine::hls::{probe_hls_variants, HlsVariantInfo};
use crate::engine::EngineEvent;
use crate::model::{
    expand_wildcard_url, matches_clipboard_filter, sanitize_custom_headers, sanitize_filename,
    validate_http_url, AddInput, PostAction, Settings, StateSnapshot,
};
use crate::queue::{
    compute_hash_for_task, make_simple_http_ctx, resolve_resource_paths, wait_shutdown,
    QueueState,
};
use crate::storage::Storage;
use crate::win::{
    clipboard_sequence, get_clipboard_text, open_path, open_url, register_host, registered_host,
    reveal_in_folder, run_post_action,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_notification::NotificationExt;
use tokio::sync::{mpsc, Mutex};
use url::Url;

struct AppCtx {
    queue: Arc<Mutex<QueueState>>,
    ext_dir: std::path::PathBuf,
    manifest_path: std::path::PathBuf,
    host_exe: std::path::PathBuf,
    last_clipboard: Mutex<String>,
    last_clip_seq: AtomicU32,
    main_visible: AtomicBool,
    progress: progress::Overlay,
    exiting: AtomicBool,
}

fn show_main_window(app: &AppHandle) {
    let ctx = app.state::<Arc<AppCtx>>().inner().clone();
    let was_hidden = !ctx.main_visible.swap(true, Ordering::AcqRel);
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
    if was_hidden {
        let app_h = app.clone();
        tauri::async_runtime::spawn(async move {
            let snap = ctx.queue.lock().await.snapshot();
            let _ = app_h.emit_to("main", "state", &snap);
        });
    }
}

fn push_snapshot(app: &AppHandle, snap: &StateSnapshot) {
    let ctx = app.state::<Arc<AppCtx>>();
    if ctx.main_visible.load(Ordering::Acquire) {
        let _ = app.emit_to("main", "state", snap);
    }
    ctx.progress.changed();
}

fn send_notify(app: &AppHandle, enabled: bool, title: &str, body: &str) {
    if !enabled {
        return;
    }
    let _ = app.notification().builder().title(title).body(body).show();
}

#[tauri::command]
async fn get_state(ctx: State<'_, Arc<AppCtx>>) -> Result<StateSnapshot, String> {
    let g = ctx.queue.lock().await;
    Ok(g.snapshot())
}

#[tauri::command]
async fn add_tasks(
    app: AppHandle,
    ctx: State<'_, Arc<AppCtx>>,
    inputs: Vec<AddInput>,
) -> Result<(), String> {
    let snap = {
        let mut g = ctx.queue.lock().await;
        g.add_tasks(inputs, None)?;
        g.dirty = false;
        g.snapshot()
    };
    push_snapshot(&app, &snap);
    Ok(())
}

#[tauri::command]
async fn dismiss_offer(
    app: AppHandle,
    ctx: State<'_, Arc<AppCtx>>,
    offer_id: String,
    kind: String,
) -> Result<(), String> {
    let snap = {
        let mut g = ctx.queue.lock().await;
        g.dismiss_offer(&offer_id, &kind);
        g.dirty = false;
        g.snapshot()
    };
    push_snapshot(&app, &snap);
    Ok(())
}

#[tauri::command]
async fn purge_deleted(
    app: AppHandle,
    ctx: State<'_, Arc<AppCtx>>,
    ids: std::collections::HashSet<String>,
) -> Result<(), String> {
    let snap = {
        let mut g = ctx.queue.lock().await;
        g.purge_deleted(&ids)?;
        g.dirty = false;
        g.snapshot()
    };
    push_snapshot(&app, &snap);
    Ok(())
}

#[tauri::command]
async fn inspect_files(ctx: State<'_, Arc<AppCtx>>) -> Result<HashMap<String, &'static str>, String> {
    let files = {
        let g = ctx.queue.lock().await;
        g.tasks.iter().chain(&g.deleted)
            .filter(|t| t.status == model::TaskStatus::Done)
            .map(|t| (t.id.clone(), t.path.clone(), t.file_id.clone()))
            .collect()
    };
    tokio::task::spawn_blocking(move || history::inspect(files)).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn task_action(
    app: AppHandle,
    ctx: State<'_, Arc<AppCtx>>,
    id: String,
    kind: String,
) -> Result<(), String> {
    if matches!(kind.as_str(), "restore" | "remove_with_file") {
        let result = history::file_action(ctx.queue.clone(), &id, &kind).await;
        let snap = ctx.queue.lock().await.snapshot();
        push_snapshot(&app, &snap);
        return result;
    }
    if matches!(kind.as_str(), "open" | "folder" | "share") {
        // Shell handlers can wait on Explorer or an external application.
        let path = {
            let queue = ctx.queue.lock().await;
            let task = queue.tasks.iter().find(|t| t.id == id).ok_or("任务不存在")?;
            if kind != "folder" && task.status != crate::model::TaskStatus::Done {
                return if kind == "open" { Ok(()) } else { Err("文件尚未下载完成".into()) };
            }
            let path = std::path::PathBuf::from(&task.path);
            if kind != "folder" && task.file_id.is_some() && recycle::stamp(&path) != task.file_id {
                return Err("原文件已移动、被替换或清理，请在已完成中检查文件".into());
            }
            path
        };
        if kind == "share" {
            #[cfg(windows)]
            return share::show(&app, path).await;
            #[cfg(not(windows))]
            return Err("当前系统不支持文件共享".into());
        }
        return tokio::task::spawn_blocking(move || {
            if kind == "folder" { reveal_in_folder(&path) } else { open_path(&path) }
        })
        .await
        .map_err(|e| format!("文件操作失败: {e}"))?;
    }
    if kind == "compute_hash" {
        compute_hash_for_task(ctx.queue.clone(), id).await?;
        let snap = {
            let mut g = ctx.queue.lock().await;
            g.dirty = false;
            g.snapshot()
        };
        push_snapshot(&app, &snap);
        return Ok(());
    }
    let snap = {
        let mut g = ctx.queue.lock().await;
        g.control_task(&id, &kind)?;
        g.dirty = false;
        g.snapshot()
    };
    push_snapshot(&app, &snap);
    Ok(())
}

#[tauri::command]
async fn rename_task(
    app: AppHandle,
    ctx: State<'_, Arc<AppCtx>>,
    id: String,
    name: String,
) -> Result<(), String> {
    let snap = {
        let mut g = ctx.queue.lock().await;
        g.rename_task(&id, &name)?;
        g.dirty = false;
        g.snapshot()
    };
    push_snapshot(&app, &snap);
    Ok(())
}

#[tauri::command]
async fn update_task_url(
    app: AppHandle,
    ctx: State<'_, Arc<AppCtx>>,
    id: String,
    url: String,
    headers: Option<HashMap<String, String>>,
) -> Result<(), String> {
    let snap = {
        let mut g = ctx.queue.lock().await;
        g.update_task_url(&id, &url, headers)?;
        g.dirty = false;
        g.snapshot()
    };
    push_snapshot(&app, &snap);
    Ok(())
}

#[tauri::command]
async fn tune_task(
    app: AppHandle,
    ctx: State<'_, Arc<AppCtx>>,
    id: String,
    limit: u64,
) -> Result<(), String> {
    let snap = {
        let mut g = ctx.queue.lock().await;
        g.tune_task(&id, limit)?;
        g.dirty = false;
        g.snapshot()
    };
    push_snapshot(&app, &snap);
    Ok(())
}

#[tauri::command]
async fn update_settings(
    app: AppHandle,
    ctx: State<'_, Arc<AppCtx>>,
    settings: Settings,
) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let prev_clip = { ctx.queue.lock().await.settings.clipboard };
    let next_clip = settings.clipboard;
    if next_clip != prev_clip {
        let text = if next_clip {
            get_clipboard_text().unwrap_or_default().trim().to_string()
        } else {
            String::new()
        };
        *ctx.last_clipboard.lock().await = text;
    }
    let snap = {
        let mut g = ctx.queue.lock().await;
        g.update_settings(settings, &exe)?;
        g.dirty = false;
        g.snapshot()
    };
    push_snapshot(&app, &snap);
    Ok(())
}

#[tauri::command]
async fn pick_folder(app: AppHandle) -> Result<Option<String>, String> {
    let picked = app.dialog().file().blocking_pick_folder();
    Ok(picked.map(|p| p.to_string()))
}

#[tauri::command]
async fn open_extension_dir(ctx: State<'_, Arc<AppCtx>>) -> Result<(), String> {
    open_path(&ctx.ext_dir)
}

#[tauri::command]
async fn register_browser_host(
    app: AppHandle,
    ctx: State<'_, Arc<AppCtx>>,
) -> Result<Vec<String>, String> {
    let browsers = register_host(&ctx.manifest_path, &ctx.host_exe)?;
    let snap = {
        let mut g = ctx.queue.lock().await;
        g.integration = registered_host(&ctx.manifest_path);
        g.dirty = false;
        g.snapshot()
    };
    push_snapshot(&app, &snap);
    Ok(browsers)
}

#[tauri::command]
async fn read_clipboard() -> Result<String, String> {
    Ok(get_clipboard_text().unwrap_or_default())
}

#[tauri::command]
fn expand_urls(lines: Vec<String>) -> Vec<String> {
    lines
        .into_iter()
        .flat_map(|line| expand_wildcard_url(&line))
        .collect()
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct AboutInfo {
    version: &'static str,
    author: &'static str,
    license: &'static str,
    repository: &'static str,
    license_text: &'static str,
}

#[tauri::command]
fn get_about_info() -> AboutInfo {
    AboutInfo {
        version: env!("CARGO_PKG_VERSION"),
        author: env!("CARGO_PKG_AUTHORS"),
        license: env!("CARGO_PKG_LICENSE"),
        repository: env!("CARGO_PKG_REPOSITORY"),
        license_text: include_str!("../../LICENSE"),
    }
}

#[tauri::command]
async fn open_external(url: String) -> Result<(), String> {
    let parsed = Url::parse(url.trim()).map_err(|_| "链接格式无效".to_string())?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return Err("仅允许打开 HTTPS 外部链接".into());
    }
    let clean = parsed.to_string();
    tokio::task::spawn_blocking(move || open_url(&clean))
        .await
        .map_err(|e| format!("打开外部链接失败: {e}"))?
}

#[tauri::command]
async fn probe_hls(
    ctx: State<'_, Arc<AppCtx>>,
    url: String,
    headers: Option<HashMap<String, String>>,
) -> Result<Vec<HlsVariantInfo>, String> {
    let valid = validate_http_url(&url)?;
    let parsed = Url::parse(&valid).map_err(|e| e.to_string())?;
    let clean_hdrs = sanitize_custom_headers(headers)?;
    let settings = ctx.queue.lock().await.settings.clone();
    let http = make_simple_http_ctx(&settings, &parsed, clean_hdrs)?;
    probe_hls_variants(&http).await.map_err(|e| e.to_string())
}

/// Headless maintenance commands used by the installer. Returns an exit code when handled.
pub fn run_cli() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (_ext, manifest_path, host_exe) = resolve_resource_paths();
    if args.iter().any(|a| a == "--register-host") {
        return Some(match register_host(&manifest_path, &host_exe) {
            Ok(list) => {
                println!("registered: {}", list.join(", "));
                0
            }
            Err(e) => {
                eprintln!("{e}");
                1
            }
        });
    }
    if args.iter().any(|a| a == "--unregister-host") {
        crate::win::unregister_host(&manifest_path);
        return Some(0);
    }
    None
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 4))
        .unwrap_or(2);
    let _runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(32)
        .thread_keep_alive(Duration::from_secs(15))
        .enable_all()
        .build()
        .ok();
    if let Some(ref rt) = _runtime {
        tauri::async_runtime::set(rt.handle().clone());
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            if !argv.iter().any(|s| s == "--from-browser") {
                show_main_window(app);
            }
        }))
        .setup(|app| {
            let handle = app.handle().clone();
            let (ext_dir, manifest_path, host_exe) = resolve_resource_paths();

            let (offer_tx, mut offer_rx) = mpsc::unbounded_channel();
            let (engine_tx, mut engine_rx) = mpsc::unbounded_channel::<(String, EngineEvent)>();

            let store = Storage::new(Storage::default_path());
            let mut queue_state = QueueState::new(store, manifest_path.clone(), engine_tx);
            let init_clip = if queue_state.settings.clipboard {
                get_clipboard_text().unwrap_or_default().trim().to_string()
            } else {
                String::new()
            };
            // The synchronous setup hook may restore queued downloads. Their
            // engine and event-forwarding tasks need the Tauri Tokio runtime.
            tauri::async_runtime::block_on(async { queue_state.pump() });

            let init_seq = clipboard_sequence();
            let ctx = Arc::new(AppCtx {
                queue: Arc::new(Mutex::new(queue_state)),
                ext_dir,
                manifest_path,
                host_exe,
                last_clipboard: Mutex::new(init_clip),
                last_clip_seq: AtomicU32::new(init_seq),
                main_visible: AtomicBool::new(false),
                progress: progress::Overlay::default(),
                exiting: AtomicBool::new(false),
            });
            app.manage(ctx.clone());
            progress::start(handle.clone(), ctx.clone());

            let _bridge_guard: Option<BridgeHandle> = tauri::async_runtime::block_on(async {
                start_bridge(offer_tx).ok()
            });
            if let Some(bg) = _bridge_guard {
                app.manage(Mutex::new(Some(bg)));
            }

            // Tray setup
            let open_i = MenuItem::with_id(app, "open", "打开 FluxDown", true, None::<&str>)?;
            let pause_all_i = MenuItem::with_id(app, "pause_all", "全部暂停", true, None::<&str>)?;
            let resume_all_i = MenuItem::with_id(app, "resume_all", "全部继续", true, None::<&str>)?;
            let sep = PredefinedMenuItem::separator(app)?;
            let about_i = MenuItem::with_id(app, "about", "关于 FluxDown", true, None::<&str>)?;
            let quit_i = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
            let tray_menu = Menu::with_items(
                app,
                &[&open_i, &pause_all_i, &resume_all_i, &sep, &about_i, &quit_i],
            )?;

            let icon = app.default_window_icon().cloned();
            let mut tray_builder = TrayIconBuilder::new()
                .menu(&tray_menu)
                .tooltip("FluxDown")
                .on_menu_event(|app, event| {
                    let ctx = app.state::<Arc<AppCtx>>().inner().clone();
                    match event.id.as_ref() {
                        "open" => show_main_window(app),
                        "about" => {
                            show_main_window(app);
                            let _ = app.emit_to("main", "open-about", ());
                        }
                        "pause_all" => {
                            let app_h = app.clone();
                            tauri::async_runtime::spawn(async move {
                                let snap = {
                                    let mut g = ctx.queue.lock().await;
                                    let ids: Vec<String> = g
                                        .tasks
                                        .iter()
                                        .filter(|t| matches!(t.status, crate::model::TaskStatus::Queued | crate::model::TaskStatus::Running))
                                        .map(|t| t.id.clone())
                                        .collect();
                                    for id in ids {
                                        let _ = g.control_task(&id, "pause");
                                    }
                                    g.dirty = false;
                                    g.snapshot()
                                };
                                push_snapshot(&app_h, &snap);
                            });
                        }
                        "resume_all" => {
                            let app_h = app.clone();
                            tauri::async_runtime::spawn(async move {
                                let snap = {
                                    let mut g = ctx.queue.lock().await;
                                    let ids: Vec<String> = g
                                        .tasks
                                        .iter()
                                        .filter(|t| t.status == crate::model::TaskStatus::Paused)
                                        .map(|t| t.id.clone())
                                        .collect();
                                    for id in ids {
                                        let _ = g.control_task(&id, "resume");
                                    }
                                    g.dirty = false;
                                    g.snapshot()
                                };
                                push_snapshot(&app_h, &snap);
                            });
                        }
                        "quit" => {
                            app.exit(0);
                        }
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_main_window(tray.app_handle());
                    }
                });
            if let Some(ic) = icon {
                tray_builder = tray_builder.icon(ic);
            }
            let _tray = tray_builder.build(app)?;

            // Show window on startup unless launched with --tray / --from-browser
            let args: Vec<String> = std::env::args().collect();
            let hidden = args.iter().any(|a| a == "--tray" || a == "--from-browser");
            if !hidden {
                show_main_window(&handle);
            }

            // Offer listener
            let ctx_offer = ctx.clone();
            let app_offer = handle.clone();
            tauri::async_runtime::spawn(async move {
                while let Some(incoming) = offer_rx.recv().await {
                    let (need_show, snap) = {
                        let mut g = ctx_offer.queue.lock().await;
                        let show = g.receive_offer(incoming).unwrap_or(false);
                        g.dirty = false;
                        (show, g.snapshot())
                    };
                    if need_show {
                        show_main_window(&app_offer);
                    }
                    push_snapshot(&app_offer, &snap);
                }
            });

            // Engine events listener with batch draining and 80ms progress throttling
            let ctx_ev = ctx.clone();
            let app_ev = handle.clone();
            tauri::async_runtime::spawn(async move {
                const COALESCE: Duration = Duration::from_millis(80);
                let mut last_push = Instant::now() - COALESCE;
                let mut pending_push = false;

                loop {
                    let first = if pending_push {
                        let deadline = tokio::time::Instant::from_std(last_push + COALESCE);
                        tokio::select! {
                            ev = engine_rx.recv() => match ev {
                                Some(item) => Some(item),
                                None => break,
                            },
                            _ = tokio::time::sleep_until(deadline) => None,
                        }
                    } else {
                        match engine_rx.recv().await {
                            Some(item) => Some(item),
                            None => break,
                        }
                    };

                    let mut batch = Vec::with_capacity(16);
                    if let Some(item) = first {
                        batch.push(item);
                        while batch.len() < 128 {
                            match engine_rx.try_recv() {
                                Ok(next) => batch.push(next),
                                Err(_) => break,
                            }
                        }
                    }

                    let mut notifications = Vec::new();
                    let mut urgent = batch.is_empty(); // timer flush
                    let (notify_enabled, snap_opt) = {
                        let mut g = ctx_ev.queue.lock().await;
                        for (id, ev) in batch {
                            if !matches!(
                                ev,
                                EngineEvent::Progress { .. } | EngineEvent::StreamProgress { .. }
                            ) {
                                urgent = true;
                            }
                            if let Some(n) = g.handle_engine_event(&id, ev) {
                                notifications.push(n);
                            }
                        }
                        let enabled = g.settings.notify;
                        let should_push = (g.dirty || pending_push)
                            && (urgent || last_push.elapsed() >= COALESCE);
                        let snap = if should_push {
                            g.dirty = false;
                            pending_push = false;
                            last_push = Instant::now();
                            if ctx_ev.main_visible.load(Ordering::Acquire) {
                                Some(g.snapshot())
                            } else {
                                app_ev.state::<Arc<AppCtx>>().progress.changed();
                                None
                            }
                        } else {
                            if g.dirty {
                                g.dirty = false;
                                pending_push = true;
                                app_ev.state::<Arc<AppCtx>>().progress.changed();
                            }
                            None
                        };
                        (enabled, snap)
                    };

                    for (title, body) in notifications {
                        send_notify(&app_ev, notify_enabled, &title, &body);
                    }
                    if let Some(snap) = snap_opt {
                        push_snapshot(&app_ev, &snap);
                    }
                }
            });

            // 1s tick + zero-alloc clipboard sequence check + post-action timer
            let ctx_tick = ctx.clone();
            let app_tick = handle.clone();
            tauri::async_runtime::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(1));
                loop {
                    interval.tick().await;
                    if ctx_tick.exiting.load(Ordering::Acquire) {
                        break;
                    }
                    // Fast clipboard sequence check avoids OpenClipboard + String alloc when unchanged
                    let cur_seq = clipboard_sequence();
                    let prev_seq = ctx_tick.last_clip_seq.swap(cur_seq, Ordering::Relaxed);
                    if cur_seq != prev_seq {
                        let (clip_on, clip_exts) = {
                            let g = ctx_tick.queue.lock().await;
                            (g.settings.clipboard, g.settings.clipboard_exts.clone())
                        };
                        if clip_on {
                            if let Some(raw) = get_clipboard_text() {
                                let trimmed = raw.trim().to_string();
                                let mut prev = ctx_tick.last_clipboard.lock().await;
                                if trimmed != *prev && !trimmed.is_empty() {
                                    *prev = trimmed.clone();
                                    if !trimmed.contains(char::is_whitespace)
                                        && matches_clipboard_filter(&trimmed, &clip_exts)
                                    {
                                        if let Ok(valid) = validate_http_url(&trimmed) {
                                            let name = sanitize_filename(&valid, None);
                                            let added = ctx_tick
                                                .queue
                                                .lock()
                                                .await
                                                .add_clipboard_offer(valid, name);
                                            if added {
                                                show_main_window(&app_tick);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    let (action_due, snap_opt) = {
                        let mut g = ctx_tick.queue.lock().await;
                        let action = g.tick();
                        let snap = if g.dirty {
                            g.dirty = false;
                            if ctx_tick.main_visible.load(Ordering::Acquire) {
                                Some(g.snapshot())
                            } else {
                                app_tick.state::<Arc<AppCtx>>().progress.changed();
                                None
                            }
                        } else {
                            None
                        };
                        (action, snap)
                    };
                    if let Some(snap) = snap_opt {
                        push_snapshot(&app_tick, &snap);
                    }
                    if let Some(action) = action_due {
                        if action == PostAction::Exit {
                            app_tick.exit(0);
                        } else {
                            run_post_action(action);
                        }
                    }
                }
            });

            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }
            if let WindowEvent::CloseRequested { api, .. } = event {
                let ctx = window.app_handle().state::<Arc<AppCtx>>().inner().clone();
                if !ctx.exiting.load(Ordering::Acquire) {
                    api.prevent_close();
                    ctx.main_visible.store(false, Ordering::Release);
                    let _ = window.hide();
                    let app_h = window.app_handle().clone();
                    tauri::async_runtime::spawn(async move {
                        let snap = {
                            let mut g = ctx.queue.lock().await;
                            let ids: Vec<String> = g.pending.keys().cloned().collect();
                            for id in ids {
                                g.dismiss_offer(&id, "fallback");
                            }
                            if g.active.is_empty() {
                                g.compact_idle();
                            }
                            g.dirty = false;
                            g.snapshot()
                        };
                        push_snapshot(&app_h, &snap);
                    });
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_state,
            add_tasks,
            dismiss_offer,
            task_action,
            inspect_files,
            purge_deleted,
            rename_task,
            update_task_url,
            tune_task,
            update_settings,
            pick_folder,
            open_extension_dir,
            register_browser_host,
            read_clipboard,
            expand_urls,
            probe_hls,
            get_about_info,
            open_external,
        ])
        .build(tauri::generate_context!())
        .expect("error while building FluxDown")
        .run(|app, event| {
            if let tauri::RunEvent::ExitRequested { api, .. } = event {
                let ctx = app.state::<Arc<AppCtx>>().inner().clone();
                if !ctx.exiting.swap(true, Ordering::AcqRel) {
                    api.prevent_exit();
                    if let Some(bg) = app.try_state::<Mutex<Option<BridgeHandle>>>() {
                        tauri::async_runtime::block_on(async {
                            *bg.lock().await = None;
                        });
                    }
                    let app_h = app.clone();
                    tauri::async_runtime::spawn(async move {
                        wait_shutdown(ctx.queue.clone()).await;
                        app_h.exit(0);
                    });
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn about_info_embeds_package_metadata_and_mit_license() {
        let info = get_about_info();
        assert_eq!(info.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(info.license, "MIT");
        assert!(info.license_text.contains("MIT License"));
        assert!(info.repository.starts_with("https://"));
    }
}
