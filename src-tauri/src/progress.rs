use crate::{model::TaskStatus, AppCtx};
use serde::Serialize;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use tauri::{
    AppHandle, Emitter, Listener, PhysicalPosition, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
};
use tokio::{sync::Notify, time::Instant};

const PERIOD: Duration = Duration::from_secs(4);
const IDLE_DESTROY: Duration = Duration::from_secs(15);
const LABEL: &str = "progress";

#[derive(Default)]
pub struct Overlay {
    wake: Notify,
    ready: AtomicBool,
}

impl Overlay {
    pub fn changed(&self) {
        self.wake.notify_one();
    }
}

#[derive(Default)]
struct Rotation {
    current: String,
    index: usize,
    deadline: Option<Instant>,
}

impl Rotation {
    // Preserve the selected ID through reordering. If it leaves the queue, its
    // successor takes its slot immediately and gets a full display interval.
    fn select(&mut self, ids: &[&str], now: Instant) -> Option<usize> {
        if ids.is_empty() {
            *self = Self::default();
            return None;
        }
        let current = ids.iter().position(|id| *id == self.current);
        let mut index = current.unwrap_or(self.index % ids.len());
        if ids.len() == 1 {
            self.deadline = None;
        } else if current.is_none() || self.deadline.is_none() {
            self.deadline = Some(now + PERIOD);
        } else if let Some(deadline) = self.deadline {
            if now >= deadline {
                index = (index + 1) % ids.len();
                self.deadline = Some(now + PERIOD);
            }
        }
        if current != Some(index) {
            self.current = ids[index].to_owned();
        }
        self.index = index;
        Some(index)
    }
}

#[derive(Clone, PartialEq, Serialize)]
struct Frame {
    phase: Option<crate::model::TransferPhase>,
    id: String,
    name: String,
    done: u64,
    total: u64,
    speed: u64,
    ratio: Option<f64>,
    index: usize,
    count: usize,
    theme: String,
}

fn frame(queue: &crate::queue::QueueState, rotation: &mut Rotation) -> Option<Frame> {
    let active: Vec<_> = queue
        .tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Running)
        .collect();
    let ids: Vec<_> = active.iter().map(|t| t.id.as_str()).collect();
    let index = rotation.select(&ids, Instant::now())?;
    let task = active[index];
    let ratio = if task.total > 0 {
        Some(task.done as f64 / task.total as f64)
    } else {
        // HLS supplies fractional segment progress. Ordinary streams with an
        // unknown length report a zero placeholder until EOF.
        task.parts
            .first()
            .copied()
            .filter(|p| *p > 0.0)
            .map(f64::from)
    };
    Some(Frame {
        phase: task.phase,
        id: task.id.clone(),
        name: task.name.clone(),
        done: task.done,
        total: task.total,
        speed: task.speed,
        ratio,
        index: index + 1,
        count: active.len(),
        theme: queue.settings.theme.clone(),
    })
}

fn create(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    let window = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("progress.html".into()))
        .title("FluxDown · 下载进度")
        .inner_size(328.0, 80.0)
        .visible(false)
        .focused(false)
        .focusable(false)
        .decorations(false)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        .closable(false)
        .shadow(false)
        .transparent(true)
        .skip_taskbar(true)
        .always_on_top(true)
        .disable_drag_drop_handler()
        .build()?;
    if let Some(monitor) = window.primary_monitor()? {
        let area = monitor.work_area();
        let margin = (12.0 * monitor.scale_factor()).round() as i32;
        let size = window.outer_size()?;
        window.set_position(PhysicalPosition::new(
            area.position.x + (area.size.width as i32 - size.width as i32 - margin).max(0),
            area.position.y + (area.size.height as i32 - size.height as i32 - margin).max(0),
        ))?;
    }
    Ok(window)
}

pub fn start(app: AppHandle, ctx: Arc<AppCtx>) {
    let listener = ctx.clone();
    app.listen("progress-ready", move |_| {
        listener.progress.ready.store(true, Ordering::Release);
        listener.progress.changed();
    });

    // Coalesce engine events and read the live queue after waking. Never call
    // the OS window APIs while holding the download queue lock.
    tauri::async_runtime::spawn(async move {
        let mut rotation = Rotation::default();
        let mut window: Option<WebviewWindow> = None;
        let mut previous: Option<Frame> = None;
        let mut destroy_at: Option<Instant> = None;
        loop {
            if ctx.exiting.load(Ordering::Acquire) {
                break;
            }
            let next = {
                let queue = ctx.queue.lock().await;
                frame(&queue, &mut rotation)
            };
            if next.is_some() {
                destroy_at = None;
            }
            if window.is_none() && next.is_some() {
                ctx.progress.ready.store(false, Ordering::Release);
                match create(&app) {
                    Ok(w) => {
                        window = Some(w);
                        // A short transfer may already be finished by the time
                        // WebView2 starts. Read the live queue again before showing.
                        rotation = Rotation::default();
                        continue;
                    }
                    Err(err) => {
                        eprintln!("创建下载进度浮窗失败: {err}");
                        return;
                    }
                }
            }
            if let Some(w) = &window {
                if ctx.progress.ready.load(Ordering::Acquire) && next != previous {
                    let result = if next.is_none() {
                        destroy_at = Some(Instant::now() + IDLE_DESTROY);
                        w.hide()
                            .and_then(|_| app.emit_to(LABEL, "progress-frame", &next))
                    } else {
                        app.emit_to(LABEL, "progress-frame", &next).and_then(|_| {
                            if previous.is_none() {
                                w.show()
                            } else {
                                Ok(())
                            }
                        })
                    };
                    match result {
                        Ok(()) => {
                            if previous.is_none() && rotation.deadline.is_some() {
                                rotation.deadline = Some(Instant::now() + PERIOD);
                            }
                            previous = next.clone();
                        }
                        Err(err) => eprintln!("更新下载进度浮窗失败: {err}"),
                    }
                }
            }
            if next.is_none() {
                if let Some(at) = destroy_at {
                    if Instant::now() >= at {
                        ctx.progress.ready.store(false, Ordering::Release);
                        if let Some(w) = window.take() {
                            let _ = w.destroy();
                        }
                        previous = None;
                        destroy_at = None;
                        crate::win::trim_process_memory();
                    }
                }
            }
            let next_timer = match (rotation.deadline, destroy_at) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            if let Some(deadline) = next_timer {
                tokio::select! {
                    _ = ctx.progress.wake.notified() => {}
                    _ = tokio::time::sleep_until(deadline) => {}
                }
            } else {
                ctx.progress.wake.notified().await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_without_resetting_on_updates_and_wraps() {
        let mut r = Rotation::default();
        let start = Instant::now();
        let ids = ["a", "b", "c"];
        for tick in 0..=125 {
            let now = start + Duration::from_millis(tick * 100);
            assert_eq!(r.select(&ids, now), Some((tick as usize / 40) % 3));
        }
    }

    #[test]
    fn preserves_selection_and_stops_when_idle() {
        let mut r = Rotation::default();
        let t = Instant::now();
        assert_eq!(r.select(&[], t), None);
        assert_eq!(r.select(&["a"], t), Some(0));
        assert_eq!(r.deadline, None);
        assert_eq!(r.select(&["b", "a"], t), Some(1));
        assert_eq!(r.select(&["b", "a"], t + PERIOD), Some(0));
        assert_eq!(r.select(&["a", "c"], t + PERIOD), Some(0));
        assert_eq!(r.current, "a");
        assert_eq!(r.select(&["c"], t + PERIOD), Some(0));
        assert!(r.deadline.is_none());
        assert_eq!(r.select(&[], t + PERIOD), None);
        assert_eq!(r.select(&["x", "y"], t + PERIOD * 3), Some(0));
    }
}
