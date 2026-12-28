import { icon } from "./icons.js";
import { fmtBytes, phaseLabel } from "./format.js";

const core = window.__TAURI__?.core;
const eventApi = window.__TAURI__?.event;

const flux = {
  getState: () => core.invoke("get_state"),
  inspectFiles: () => core.invoke("inspect_files"),
  purge: (ids) => core.invoke("purge_deleted", { ids }),
  add: (inputs) => core.invoke("add_tasks", { inputs }),
  dismiss: (offerId, kind) => core.invoke("dismiss_offer", { offerId, kind }),
  action: (id, kind) => core.invoke("task_action", { id, kind }),
  rename: (id, name) => core.invoke("rename_task", { id, name }),
  updateUrl: (id, url, headers) => core.invoke("update_task_url", { id, url, headers }),
  tune: (id, limit) => core.invoke("tune_task", { id, limit }),
  settings: (settings) => core.invoke("update_settings", { settings }),
  pickFolder: () => core.invoke("pick_folder"),
  openExtension: () => core.invoke("open_extension_dir"),
  registerHost: () => core.invoke("register_browser_host"),
  paste: () => core.invoke("read_clipboard"),
  expandUrls: (lines) => core.invoke("expand_urls", { lines }),
  probeHls: (url, headers) => core.invoke("probe_hls", { url, headers }),
  aboutInfo: () => core.invoke("get_about_info"),
  openExternal: (url) => core.invoke("open_external", { url }),
  onState: (cb) => eventApi.listen("state", (e) => cb(e.payload), { target: "main" }),
  onOpenAbout: (cb) => eventApi.listen("open-about", () => cb(), { target: "main" }),
};

const CAT_META = {
  "软件安装包": { ic: "appWindow", color: "blue" },
  "压缩文件": { ic: "archive", color: "orange" },
  "文档": { ic: "fileText", color: "teal" },
  "视频": { ic: "film", color: "sky" },
  "音乐": { ic: "music", color: "pink" },
  "图片": { ic: "image", color: "green" },
  "其他": { ic: "file", color: "grey" },
};

const STATUS_LABELS = {
  queued: "等待中",
  scheduled: "定时中",
  running: "下载中",
  paused: "已暂停",
  done: "已完成",
  error: "失败",
};

const POST_ACTION_LABELS = {
  none: "无完成后动作",
  shutdown: "完成后关机",
  sleep: "完成后睡眠",
  hibernate: "完成后休眠",
  exit: "完成后退出",
  sound: "完成后提示音",
};

const VIEWS = [
  { key: "all", label: "全部", ic: "list" },
  { key: "running", label: "下载中", ic: "arrowDown" },
  { key: "paused", label: "已暂停", ic: "pauseCircle" },
  { key: "queued", label: "等待中", ic: "clock" },
  { key: "done", label: "已完成", ic: "check" },
  { key: "error", label: "失败", ic: "alert" },
  { key: "deleted", label: "已删除", ic: "trash" },
];

const SORTS = {
  "添加时间": (a, b) => b.created - a.created,
  "优先级": (a, b) => (b.priority - a.priority) || (b.created - a.created),
  "文件名": (a, b) => a.name.localeCompare(b.name, "zh-CN"),
  "大小": (a, b) => (b.total || b.done) - (a.total || a.done),
  "进度": (a, b) => ratioOf(b) - ratioOf(a),
};

const uiState = {
  data: null,
  view: "all",
  sort: "添加时间",
  query: "",
  selected: new Set(),
  inspectId: "",
  bannerError: "",
  files: {},
  busy: new Set(),
};

const rowCache = new Map();
let deferredRender = false;

const setText = (node, text) => {
  if (node && node.textContent !== text) node.textContent = text;
};

const el = (tag, props = {}, ...children) => {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (v == null || v === false) continue;
    if (k === "className") node.className = v;
    else if (k === "textContent") node.textContent = v;
    else if (k.startsWith("on") && typeof v === "function") node.addEventListener(k.slice(2).toLowerCase(), v);
    else if (k === "checked" || k === "disabled" || k === "value") node[k] = v;
    else node.setAttribute(k, v === true ? "" : String(v));
  }
  for (const ch of children.flat()) {
    if (ch == null || ch === false) continue;
    node.append(typeof ch === "string" ? document.createTextNode(ch) : ch);
  }
  if (tag === "button" && !node.textContent.trim() && !node.hasAttribute("aria-label")) {
    node.setAttribute("aria-label", node.title || "关闭");
  }
  return node;
};

const fmtEta = (t) => {
  if (t.status !== "running" || t.phase || !t.speed || !t.total || t.done >= t.total) return "—";
  const sec = Math.ceil((t.total - t.done) / t.speed);
  const h = Math.floor(sec / 3600);
  const m = Math.floor((sec % 3600) / 60);
  const s = sec % 60;
  if (h > 0) return `${h}h ${m}m`;
  if (m > 0) return `${m}m ${s}s`;
  return `${s}s`;
};

const ratioOf = (t) => {
  if (t.status === "done") return 1;
  if (t.total > 0) return Math.min(1, t.done / t.total);
  if (t.parts?.length) return t.parts.reduce((s, p) => s + p, 0) / t.parts.length;
  return 0;
};

const sparklineSvg = (values, cls = "chart") => {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("viewBox", "0 0 120 32");
  svg.setAttribute("preserveAspectRatio", "none");
  svg.setAttribute("aria-hidden", "true");
  svg.classList.add(cls);
  const arr = values && values.length ? values : [0, 0];
  const max = Math.max(1, ...arr);
  const pts = arr.map((v, i) => {
    const x = arr.length === 1 ? 120 : (i / (arr.length - 1)) * 120;
    const y = 29 - (v / max) * 25;
    return `${x.toFixed(1)},${y.toFixed(1)}`;
  });
  const area = document.createElementNS(ns, "polygon");
  area.setAttribute("fill", "currentColor");
  area.setAttribute("fill-opacity", "0.11");
  area.setAttribute("points", `0,31 ${pts.join(" ")} 120,31`);
  const poly = document.createElementNS(ns, "polyline");
  poly.setAttribute("fill", "none");
  poly.setAttribute("stroke", "currentColor");
  poly.setAttribute("stroke-width", "1.6");
  poly.setAttribute("points", pts.join(" "));
  svg.append(area, poly);
  return svg;
};

const runSafe = async (promise) => {
  try {
    uiState.bannerError = "";
    return await promise;
  } catch (e) {
    uiState.bannerError = String(e);
    render();
  }
};

function filteredTasks() {
  if (!uiState.data) return [];
  const q = uiState.query.trim().toLowerCase();
  const deleted = uiState.view === "deleted";
  const list = (deleted ? uiState.data.deleted || [] : uiState.data.tasks).filter((t) => {
    if (uiState.view === "queued" && !(t.status === "queued" || t.status === "scheduled")) return false;
    else if (["running", "paused", "done", "error"].includes(uiState.view) && t.status !== uiState.view) return false;
    else if (!VIEWS.some((v) => v.key === uiState.view) && t.category !== uiState.view) return false;
    if (q && ![t.name, t.url, t.path].some(v => v?.toLowerCase().includes(q))) return false;
    return true;
  });
  list.sort(deleted && uiState.sort === "添加时间" ? (a, b) => b.deletedAt - a.deletedAt : SORTS[uiState.sort]);
  return list;
}

function computeCounts() {
  const counts = { all: 0, queued: 0, running: 0, paused: 0, done: 0, error: 0, deleted: uiState.data?.deleted?.length || 0 };
  for (const t of uiState.data?.tasks || []) {
    counts.all++;
    if (t.status === "queued" || t.status === "scheduled") counts.queued++;
    else if (counts[t.status] != null) counts[t.status]++;
    counts[t.category] = (counts[t.category] || 0) + 1;
  }
  return counts;
}

function applyTheme(theme) {
  const root = document.documentElement;
  if (theme === "light" || theme === "dark") root.setAttribute("data-theme", theme);
  else root.removeAttribute("data-theme");
}

function renderSidebar() {
  const data = uiState.data;
  const counts = computeCounts();
  const categories = [...(data.settings.categories || []).map((c) => c.name), "其他"];
  const nav = el("nav", { "aria-label": "下载视图" });
  for (const v of VIEWS) {
    nav.append(
      el(
        "button",
        {
          "aria-current": uiState.view === v.key ? "page" : null,
          onClick: () => { selectView(v.key); },
        },
        icon(v.ic),
        v.label,
        el("span", { className: "count", textContent: String(counts[v.key] || "") })
      )
    );
  }
  nav.append(el("div", { className: "group-title", textContent: "分类" }));
  for (const cat of categories) {
    const meta = CAT_META[cat] || CAT_META["其他"];
    nav.append(
      el(
        "button",
        {
          "aria-current": uiState.view === cat ? "page" : null,
          onClick: () => { selectView(cat); },
        },
        icon(meta.ic),
        cat,
        el("span", { className: "count", textContent: String(counts[cat] || "") })
      )
    );
  }

  return el(
    "aside",
    { id: "navigation" },
    el("div", { className: "brand", "data-tauri-drag-region": "deep" },
      el("img", { src: "./icon.png", alt: "", width: 20, height: 20, draggable: "false" }), "FluxDown"),
    el("button", { className: "primary add", title: "新建下载任务 (Ctrl+N)", onClick: () => openAddDialog("") },
      icon("plus"), "新建任务", el("kbd", { textContent: "Ctrl+N" })),
    nav,
    el(
      "div",
      { className: "bottom" },
      el(
        "button",
        { onClick: () => openSettingsDialog("integration") },
        icon("puzzle"),
        "浏览器扩展",
        el("small", {
          className: data.integration ? "registered" : "grey",
          textContent: data.integration ? "已连接" : "未注册",
        })
      ),
      el("button", { onClick: () => openSettingsDialog() }, icon("settings"), "设置"),
      el(
        "button",
        { onClick: () => openAboutDialog(), title: "关于 FluxDown 与开源证书 (F1)" },
        icon("info"),
        "关于",
        el("small", { className: "mono-tag", textContent: data.version ? `v${data.version}` : "" })
      )
    )
  );
}

function selectView(view) {
  uiState.selected.clear();
  uiState.view = view;
  uiState.inspectId = "";
  toggleNav(false);
  render();
  if (view === "deleted" || view === "done") refreshFiles();
}

function toggleNav(open) {
  document.getElementById("root").classList.toggle("nav-open", open);
  document.getElementById("nav-toggle")?.setAttribute("aria-expanded", String(open));
}

function renderWindowControls() {
  const win = window.__TAURI__?.window?.getCurrentWindow();
  if (!win) return null;

  const control = (label, glyph, action) => el("button", {
    className: "icon", "aria-label": label, onClick: () => runSafe(action()),
  }, icon(glyph));
  const maximize = control("最大化", "maximize", () => win.toggleMaximize());
  // Windows can change the window state through snapping or a title double-click.
  const syncMaximize = async () => {
    const maximized = await win.isMaximized();
    const label = maximized ? "还原" : "最大化";
    if (maximize.getAttribute("aria-label") === label) return;
    maximize.setAttribute("aria-label", label);
    maximize.replaceChildren(icon(maximized ? "restore" : "maximize"));
  };
  let resizeTimer;
  window.addEventListener("resize", () => {
    clearTimeout(resizeTimer);
    resizeTimer = setTimeout(() => runSafe(syncMaximize()), 80);
  });
  runSafe(syncMaximize());
  return el("div", { className: "window-controls", role: "group", "aria-label": "窗口" },
    control("最小化", "minimize", () => win.minimize()),
    maximize,
    control("关闭", "x", () => win.close()));
}

function renderToolbar() {
  const searchInput = el("input", {
    type: "search",
    id: "task-search",
    placeholder: "搜索任务 (Ctrl+F)",
    "aria-label": "搜索文件名或链接",
    value: uiState.query,
    onInput: (e) => {
      uiState.query = e.target.value;
      render();
    },
  });

  const sortSelect = el(
    "select",
    {
      "aria-label": "排序",
      value: uiState.sort,
      onChange: (e) => {
        uiState.sort = e.target.value;
        render();
      },
    },
    Object.keys(SORTS).map((k) => el("option", { value: k, textContent: k, selected: uiState.sort === k }))
  );
  const bulk = (kind, states) => runSafe(Promise.all(uiState.data.tasks
    .filter((task) => states.includes(task.status))
    .map((task) => flux.action(task.id, kind))));

  return el(
    "header", { className: "toolbar", "data-tauri-drag-region": true },
    el("button", {
      id: "nav-toggle", className: "icon", "aria-label": "导航", "aria-expanded": "false",
      "aria-controls": "navigation", onClick: () => toggleNav(!document.getElementById("root").classList.contains("nav-open")),
    }, icon("menu")),
    el("div", { className: "title-wrap", "data-tauri-drag-region": true },
      el("h1", { "data-tauri-drag-region": true }),
      el("span", { className: "title-count", "data-tauri-drag-region": true })),
    el("label", { className: "search" }, icon("search"), searchInput),
    el("label", { className: "sort" }, icon("sort"), sortSelect),
    el("button", { className: "icon", id: "check-files", title: "检查本地文件与回收站", onClick: refreshFiles }, icon("refresh")),
    el("div", { className: "bulk" },
      el("button", { className: "primary compact-add", "aria-label": "新建任务", onClick: () => openAddDialog("") }, icon("plus")),
      el("button", { className: "quiet", id: "start-all", title: "全部开始",
        onClick: () => bulk("resume", ["paused", "error"]) }, icon("play"), el("span", {}, "全部开始")),
      el("button", { className: "quiet", id: "pause-all", title: "全部暂停",
        onClick: () => bulk("pause", ["running", "queued"]) }, icon("pause"), el("span", {}, "全部暂停"))
    ),
    renderWindowControls()
  );
}

// Reuse native menus so periodic list updates never invalidate an open menu.
const taskMenus = new Map();
let menuTaskId;
async function showTaskMenu(task) {
  const done = task.status === "done";
  menuTaskId = task.id;
  if (!taskMenus.has(done)) {
    const command = (text, kind, enabled = true) => ({
      text, enabled, action: () => runSafe(flux.action(menuTaskId, kind)),
    });
    const menu = await window.__TAURI__.menu.Menu.new({
      items: [
        command("打开文件", "open", done),
        command("打开所在文件夹", "folder"),
        { text: "其他工具", items: [command("共享", "share", done)] },
      ],
    });
    taskMenus.set(done, menu);
  }
  await taskMenus.get(done).popup();
}

function unknownSize(task) {
  return !task.total && task.status !== "done" && !task.parts?.some(p => p > 0);
}

function updateProgress(refs, task) {
  if (!refs) return;
  const pct = Math.round(ratioOf(task) * 100);
  const unknown = unknownSize(task);
  const phase = phaseLabel(task.phase);
  const bytes = fmtBytes(task.done);
  const size = task.total && task.status !== "done" ? `${bytes} / ${fmtBytes(task.total)}`
    : unknown && task.status === "running" ? `已下载 ${bytes}` : bytes;
  setText(refs.sizeEl, task.error || size);
  setText(refs.statusEl, task.status === "running"
    ? phase || (unknown ? "下载中" : `${pct}%`) : fileIssue(task) || STATUS_LABELS[task.status] || task.status);
  setText(refs.partEl, phase && !unknown && task.status === "running"
    ? `${pct}%` : task.parts?.length > 1 ? `${task.parts.length}片` : "");
  const indet = unknown && task.status === "running";
  if (refs.indet !== indet) {
    refs.indet = indet;
    refs.trackEl.classList.toggle("indeterminate", indet);
  }
  const tx = indet ? "" : `scaleX(${pct / 100})`;
  if (refs.tx !== tx) {
    refs.tx = tx;
    refs.barEl.style.transform = tx;
  }
  setText(refs.rateEl, task.speed ? `${fmtBytes(task.speed)}/s` : "—");
  setText(refs.etaEl, fmtEta(task));
}

function renderTaskRow(task) {
  const meta = CAT_META[task.category] || CAT_META["其他"];
  const ext = task.name.match(/\.([a-z0-9]{1,4})$/i)?.[1].toUpperCase();
  const color = ext === "PDF" ? "red" : meta.color;
  const isSelected = uiState.selected.has(task.id);
  const isInspect = uiState.inspectId === task.id;

  const inBin = uiState.files[task.id] === "recycled";
  const pauseOrResume =
    fileIssue(task) ? el("button", {
      className: "icon", title: inBin ? "从回收站还原" : "重新下载", disabled: uiState.busy.has(task.id),
      onClick: (e) => { e.stopPropagation(); applyHistory([task], inBin ? "restore" : "redownload"); },
    }, icon(inBin ? "undo" : "refresh")) : task.status === "done"
      ? el("button", {
          className: "icon",
          title: "打开文件",
          onClick: (e) => { e.stopPropagation(); runSafe(flux.action(task.id, "open")); },
        }, icon("open"))
      : task.status === "running" || task.status === "queued"
        ? el("button", {
            className: "icon",
            title: "暂停",
            onClick: (e) => { e.stopPropagation(); runSafe(flux.action(task.id, "pause")); },
          }, icon("pause"))
        : el("button", {
            className: "icon",
            title: "继续",
            onClick: (e) => { e.stopPropagation(); runSafe(flux.action(task.id, "resume")); },
          }, icon("play"));

  const sizeEl = el("span", { className: task.error ? "file-size red" : "file-size" });
  const statusEl = el("span", { className: "status-text" });
  const partEl = el("span", { className: "part-count" });
  const barEl = el("span");
  const trackEl = el("div", { className: "track" }, barEl);
  const rateEl = el("span", { className: "rate" });
  const etaEl = el("span", { className: "eta" });

  const row = el(
    "div",
    {
      "data-id": task.id,
      className: `row ${task.status} ${isSelected ? "highlight" : ""} ${isInspect ? "active" : ""}`,
      onContextMenu: (e) => {
        e.preventDefault();
        runSafe(showTaskMenu(task));
      },
      onClick: () => {
        uiState.inspectId = isInspect ? "" : task.id;
        render();
      },
    },
    el("input", {
      type: "checkbox",
      checked: isSelected,
      "aria-label": `选择 ${task.name}`,
      onClick: (e) => e.stopPropagation(),
      onChange: (e) => {
        if (e.target.checked) uiState.selected.add(task.id);
        else uiState.selected.delete(task.id);
        render();
      },
    }),
    el(
      "button",
      { className: "file", "aria-expanded": String(isInspect), "aria-label": task.name },
      el("span", { className: `file-icon ${color}`, "aria-hidden": "true" },
        ext ? el("span", { textContent: ext }) : icon(meta.ic)),
      el(
        "span",
        { className: "file-info" },
        el(
          "span",
          { className: "file-title" },
          el("b", { textContent: task.name, title: task.name }),
          task.priority > 0 && el("span", { className: "badge", textContent: "置顶" }),
          task.hasHeaders && el("span", { className: "badge", textContent: "鉴权" })
        ),
        sizeEl
      )
    ),
    el(
      "div",
      { className: "progress" },
      el("div", { className: "status-line" },
        task.status === "done" && icon("check"),
        task.status === "error" && icon("alert"),
        task.status === "scheduled" && icon("clock"),
        statusEl, partEl),
      trackEl
    ),
    rateEl,
    etaEl,
    el(
      "div",
      { className: "actions" },
      pauseOrResume,
      el("button", {
        className: "icon",
        title: "打开所在文件夹",
        onClick: (e) => { e.stopPropagation(); runSafe(flux.action(task.id, "folder")); },
      }, icon("folder")),
      el("button", {
        className: "icon remove",
        title: "移除任务",
        onClick: (e) => { e.stopPropagation(); openRemoveDialog([task]); },
      }, icon("trash"))
    )
  );
  rowCache.set(task.id, { row, sizeEl, statusEl, partEl, trackEl, barEl, rateEl, etaEl, indet: null, tx: null });
  return row;
}

function renderStatistics(task) {
  const pct = Math.round(ratioOf(task) * 100);
  const unknown = unknownSize(task);
  const size = fmtBytes(task.done) + (task.total ? " / " + fmtBytes(task.total) : "");
  const progress = unknown ? `已下载 ${size}` : `${pct}% (${size})`;
  const segs = unknown ? [] : (task.parts?.length ? task.parts : [ratioOf(task)]).map((p) =>
    el("div", { className: "track" }, el("span", { style: `width:${Math.round(p * 100)}%` }))
  );

  return el(
    "div", { className: "statistics" },
    el("div", {}, el("span", { textContent: phaseLabel(task.phase) || "进度" }), el("b", { textContent: progress })),
    el("div", {}, el("span", { textContent: "当前速度" }), el("b", { textContent: task.speed ? `${fmtBytes(task.speed)}/s` : "—" })),
    sparklineSvg(task.history),
    el("div", { className: "segments" }, segs)
  );
}

function renderInspector(task) {
  if (!task) return null;
  return el(
    "section",
    { className: "inspector", "aria-label": "任务详情" },
    el(
      "div",
      { className: "inspector-head" },
      el("h3", { textContent: task.name }),
      el("button", { className: "quiet", onClick: () => openRenameDialog(task) }, icon("edit"), "重命名"),
      task.status !== "done" && el("button", { className: "quiet", onClick: () => openUpdateUrlDialog(task) }, icon("link"), "更新链接"),
      task.status !== "done" && el("button", { className: "quiet", onClick: () => runSafe(flux.action(task.id, "move_top")) }, icon("arrowUp"), "置顶"),
      el("button", { className: "quiet", onClick: () => runSafe(flux.action(task.id, "redownload")) }, icon("refresh"), "重下"),
      el("button", { className: "quiet", onClick: () => openLimitDialog(task) }, icon("gauge"), task.limit ? `${fmtBytes(task.limit)}/s` : "限速"),
      el("button", { className: "icon", onClick: () => { uiState.inspectId = ""; render(); } }, icon("x"))
    ),
    el(
      "div",
      { className: "inspector-body" },
      renderStatistics(task),
      el(
        "div",
        { className: "details" },
        task.status === "scheduled" && el("div", { className: "scheduled-at" }, icon("clock"), `计划于 ${new Date(task.scheduled).toLocaleString()} 开始`),
        el(
          "dl",
          {},
          el("dt", { textContent: "下载地址" }),
          el("dd", {}, el("span", { className: "mono", textContent: task.url })),
          el("dt", { textContent: "保存路径" }),
          el("dd", {}, el("span", { className: "mono", textContent: task.path })),
          el("dt", { textContent: "校验哈希" }),
          el(
            "dd",
            {},
            task.sha256 || task.md5
              ? el("span", { className: "mono", textContent: `MD5: ${task.md5 || "—"} | SHA256: ${task.sha256 || "—"}` })
              : task.status === "done"
                ? el("button", { className: "link", onClick: () => runSafe(flux.action(task.id, "compute_hash")) }, icon("shield"), "按需计算 MD5 / SHA256")
                : el("span", { className: "grey", textContent: task.expectedHash ? `期望: ${task.expectedHash}` : "完成后按需计算" })
          ),
          task.error && el("dt", { textContent: "错误信息" }),
          task.error && el("dd", { className: "red", textContent: task.error })
        )
      )
    )
  );
}

function renderStatusBar(count, selected) {
  const data = uiState.data;
  const activeCount = (data.tasks || []).reduce((n, t) => n + (t.status === "running" ? 1 : 0), 0);
  const summary = selected > 0 ? `已选 ${selected} 项`
    : activeCount > 0 ? `下载中 ${activeCount} · 共 ${count} 项` : `共 ${count} 项`;
  const postSel = el(
    "select",
    {
      "aria-label": "完成后动作",
      value: data.settings.postAction || "none",
      onChange: (e) => runSafe(flux.settings({ ...uiState.data.settings, postAction: e.target.value })),
    },
    Object.entries(POST_ACTION_LABELS).map(([k, label]) =>
      el("option", { value: k, textContent: label, selected: (data.settings.postAction || "none") === k })
    )
  );

  return el(
    "footer",
    { className: "status" },
    el("span", { className: "status-summary", textContent: summary }),
    data.history.some((v) => v > 0) && sparklineSvg(data.history),
    el("strong", {}, icon("arrowDown"), `${fmtBytes(data.speed)}/s`),
    el("span", { className: "space" }),
    data.postActionSeconds && el(
      "button",
      {
        className: "quiet red",
        onClick: () => runSafe(flux.settings({ ...uiState.data.settings, postAction: "none" })),
      },
      icon("power"),
      `${data.postActionSeconds}s 后执行 · 取消`
    ),
    postSel,
    el(
      "button",
      { className: "quiet", onClick: () => openLimitDialog(null) },
      icon("gauge"),
      data.settings.limit ? `${fmtBytes(data.settings.limit)}/s` : "不限速"
    )
  );
}

const rendered = {};

function buildNavKey(tasks, settings, integration, deletedLen, version) {
  let k = `${uiState.view}|${integration}|${deletedLen}|${version || ""}|`;
  for (const c of settings.categories || []) k += `${c.name}:${(c.extensions || []).join(",")};`;
  for (const t of tasks) k += `${t.status[0]}${t.category};`;
  return k;
}

function buildLayoutKey(filter, list, inspectTask) {
  let k = `${filter}|${uiState.bannerError}|${uiState.inspectId}|`;
  for (const id of uiState.selected) k += `${id},`;
  k += "|";
  for (const t of list) {
    k += `${t.id}:${t.status}:${t.name}:${t.category}:${t.priority}:${t.hasHeaders ? 1 : 0}:${t.error || ""}:${uiState.files[t.id] || ""}:${uiState.busy.has(t.id) ? 1 : 0};`;
  }
  if (inspectTask) {
    k += `|${inspectTask.url}|${inspectTask.path}|${inspectTask.limit}|${inspectTask.md5 || ""}|${inspectTask.sha256 || ""}|${inspectTask.expectedHash || ""}|${inspectTask.scheduled}`;
  }
  return k;
}

// A progress event changes numbers and bars. Keep inputs, scroll containers and
// row actions mounted so a live download cannot interrupt typing or a click.
function render() {
  if (!uiState.data) return;
  const root = document.getElementById("root");
  const { tasks, settings, integration } = uiState.data;
  applyTheme(settings.theme);
  const list = filteredTasks();
  const visibleIds = new Set(list.map((t) => t.id));
  const selectedList = list.filter((t) => uiState.selected.has(t.id));
  const inspectTask = list.find((t) => t.id === uiState.inspectId);

  let main = document.getElementById("tasks");
  if (!main) {
    main = el("main", { id: "tasks", tabindex: "-1" }, renderToolbar(), el("div", { className: "content" }));
    root.replaceChildren(el("aside"), el("div", { className: "scrim", onClick: () => toggleNav(false) }), main);
  }
  const sidebar = root.querySelector("aside");
  const navKey = buildNavKey(tasks, settings, integration, uiState.data.deleted?.length || 0, uiState.data.version);
  if (rendered.nav !== navKey) {
    const previous = sidebar.querySelector("[aria-current]")?.offsetTop;
    const next = renderSidebar();
    rendered.nav = navKey;
    const scroll = sidebar.querySelector("nav")?.scrollTop || 0;
    const hadFocus = sidebar.contains(document.activeElement);
    sidebar.replaceWith(next);
    next.querySelector("nav").scrollTop = scroll;
    const current = next.querySelector("[aria-current]");
    if (hadFocus) current?.focus({ preventScroll: true });
    if (current && previous != null && previous !== current.offsetTop && !matchMedia("(prefers-reduced-motion: reduce)").matches) {
      current.animate([{ transform: `translateY(${previous - current.offsetTop}px)` }, { transform: "none" }],
        { duration: 180, easing: "cubic-bezier(.2,.8,.2,1)", pseudoElement: "::before" });
    }
  }
  const label = VIEWS.find(v => v.key === uiState.view)?.label || uiState.view;
  setText(main.querySelector("h1"), uiState.view === "all" ? "全部任务" : label);
  setText(main.querySelector(".title-count"), list.length ? String(list.length) : "");
  const deleted = uiState.view === "deleted";
  main.querySelector(".bulk").hidden = deleted;
  main.querySelector("#check-files").hidden = !deleted && uiState.view !== "done";
  setText(main.querySelector(".sort option"), deleted ? "删除时间" : "添加时间");
  main.querySelector("#start-all").disabled = !tasks.some(t => ["paused", "error"].includes(t.status));
  main.querySelector("#pause-all").disabled = !tasks.some(t => ["running", "queued"].includes(t.status));
  const search = main.querySelector("input[type=search]");
  if (search.value !== uiState.query) search.value = uiState.query;

  const content = main.querySelector(".content");
  const filter = `${uiState.view}|${uiState.query}|${uiState.sort}`;
  const changedView = rendered.filter !== filter;
  const layout = buildLayoutKey(filter, list, inspectTask);
  if (rendered.layout !== layout) {
    const oldList = content.querySelector(".list");
    const scroll = changedView ? 0 : oldList?.scrollTop || 0;
    const focused = document.activeElement;
    const rowId = focused?.closest?.(".row")?.dataset.id;
    const control = focused?.getAttribute?.("aria-label") || focused?.title;
    const openDetails = rendered.inspected !== inspectTask?.id;
    rowCache.clear();
    const body = renderContent(list, visibleIds, selectedList, inspectTask);
    content.replaceChildren(...body);
    rendered.layout = layout;
    rendered.filter = filter;
    rendered.inspected = inspectTask?.id;
    const box = content.querySelector(".list");
    if (box) box.scrollTop = scroll;
    if (control && !focused.isConnected) {
      const area = rowId ? content.querySelector(`[data-id="${CSS.escape(rowId)}"]`) : content;
      area?.querySelector(`[aria-label="${CSS.escape(control)}"],[title="${CSS.escape(control)}"]`)?.focus({ preventScroll: true });
    }
    if (openDetails && inspectTask) {
      content.querySelector(".active")?.scrollIntoView({ block: "nearest" });
      enter(content.querySelector(".inspector"), 5);
    }
    if (changedView && focused !== search) enter(box || content.querySelector(".empty"), 4);
  } else if (inspectTask) {
    content.querySelector(".statistics")?.replaceWith(renderStatistics(inspectTask));
  }
  if (!deleted) {
    for (const task of list) updateProgress(rowCache.get(task.id), task);
  }
  const activeCount = tasks.reduce((n, t) => n + (t.status === "running" ? 1 : 0), 0);
  const footer = main.querySelector(".status");
  const statusKey = `${list.length}/${selectedList.length}/${activeCount}/${settings.limit}/${settings.postAction}/${uiState.data.postActionSeconds || 0}`;
  if (rendered.status !== statusKey) {
    const status = renderStatusBar(list.length, selectedList.length);
    if (footer) footer.replaceWith(status);
    else main.append(status);
    rendered.status = statusKey;
  } else {
    const speed = footer.querySelector("strong");
    setText(speed.lastChild, `${fmtBytes(uiState.data.speed)}/s`);
    const chart = footer.querySelector(".chart");
    if (uiState.data.history.some(v => v > 0)) {
      const next = sparklineSvg(uiState.data.history);
      if (chart) chart.replaceWith(next);
      else speed.before(next);
    } else chart?.remove();
  }

  const offer = uiState.data.offers[0];
  if (offer && !document.querySelector("dialog[open]")) openAddDialog("", offer);
}

function enter(element, y) {
  if (!element || matchMedia("(prefers-reduced-motion: reduce)").matches) return;
  element.animate([{ opacity: 0.45, transform: `translateY(${y}px)` }, { opacity: 1, transform: "none" }],
    { duration: 210, easing: "cubic-bezier(.2,.8,.2,1)" });
}

function renderContent(list, visibleIds, selectedList, inspectTask) {
  const mainChildren = [];
  if (uiState.bannerError) {
    mainChildren.push(
      el(
        "div",
        { className: "banner" },
        el("span", { className: "red", textContent: uiState.bannerError }),
        el("button", { className: "icon", onClick: () => { uiState.bannerError = ""; render(); } }, icon("x"))
      )
    );
  }

  if (uiState.view === "deleted") {
    mainChildren.push(renderDeleted(list, selectedList));
    return mainChildren;
  }
  if (list.length > 0) {
    const commands = selectedList.length > 0 && el(
      "div",
      { className: "commands" },
      el("span", { textContent: `已选 ${selectedList.length} 项` }),
      el("button", { className: "quiet", onClick: () => runSafe(Promise.all(selectedList.map((t) => flux.action(t.id, "resume")))) }, icon("play"), "继续"),
      el("button", { className: "quiet", onClick: () => runSafe(Promise.all(selectedList.map((t) => flux.action(t.id, "pause")))) }, icon("pause"), "暂停"),
      el("button", { className: "quiet", onClick: () => copyExportUrls(selectedList) }, icon("link"), "复制链接"),
      el("button", { className: "quiet red", onClick: () => openRemoveDialog(selectedList) }, icon("trash"), "移除")
    );

    const allChecked = selectedList.length > 0 && selectedList.length === list.length;
    const head = el(
      "div",
      { className: "row table-head" },
      el("input", {
        type: "checkbox",
        checked: allChecked,
        "aria-label": "全选任务",
        onChange: (e) => {
          uiState.selected.clear();
          if (e.target.checked) for (const id of visibleIds) uiState.selected.add(id);
          render();
        },
      }),
      el("span", { textContent: "文件名" }),
      el("span", { textContent: "进度" }),
      el("span", { className: "rate", textContent: "速度" }),
      el("span", { className: "eta", textContent: "剩余时间" }),
      el("span", { textContent: "操作" })
    );

    head.querySelector("input").indeterminate = selectedList.length > 0 && !allChecked;
    const listBox = el("div", { className: "list" }, head, list.map(renderTaskRow));
    mainChildren.push(el("div", { className: "workspace" }, commands, listBox, renderInspector(inspectTask)));
  } else {
    mainChildren.push(
      el("section", { className: "empty" },
        uiState.query
          ? [icon("searchX"), el("h2", { textContent: "未找到匹配的任务" }), el("button", { onClick: () => { uiState.query = ""; render(); } }, "清除搜索")]
          : [el("div", { className: "inbox", "aria-hidden": "true" }, el("span"), el("span"), icon("download")),
             el("h2", { textContent: "暂无下载任务" }),
             el("button", { onClick: () => runSafe(flux.paste().then((txt) => openAddDialog(txt))) }, icon("paste"), "粘贴链接 / 拖拽链接到这里")]
      )
    );
  }
  return mainChildren;
}

function copyExportUrls(tasks) {
  const txt = tasks.map((t) => t.url).join("\n");
  navigator.clipboard?.writeText(txt).catch(() => {});
}

function showModal(buildFn) {
  document.querySelectorAll("dialog").forEach((d) => d.remove());
  const dlg = el("dialog");
  const close = () => {
    dlg.close();
    dlg.remove();
  };
  dlg.addEventListener("cancel", (e) => {
    e.preventDefault();
    close();
  });
  dlg.append(buildFn(close));
  document.body.append(dlg);
  dlg.setAttribute("aria-label", dlg.querySelector("h2").textContent);
  dlg.showModal();
  enter(dlg, 8);
}

function openAddDialog(initialText = "", offer = null) {
  const s = uiState.data.settings;
  showModal((close) => {
    const urlsArea = el("textarea", {
      "aria-label": "下载地址",
      rows: 3,
      placeholder: "每行一个 HTTP/HTTPS 链接，支持通配符如 https://a.b/part_[01-10].zip",
      value: offer ? offer.url : initialText,
    });
    const nameInput = el("input", { type: "text", placeholder: "留空自动从链接或响应头识别", value: offer ? offer.name : "" });
    const folderInput = el("input", { type: "text", value: s.folder });
    const threadsInput = el("input", { type: "number", min: 1, max: 32, value: s.threads });
    const limitInput = el("input", { type: "number", min: 0, placeholder: "KB/s，0 为不限速", value: 0 });
    const schedInput = el("input", { type: "datetime-local" });
    const hashInput = el("input", { type: "text", placeholder: "可选：32 位 MD5 或 64 位 SHA256" });
    const refererInput = el("input", { type: "text", placeholder: "可选 Referer" });
    const uaInput = el("input", { type: "text", placeholder: "可选 User-Agent" });
    const cookieInput = el("input", { type: "text", placeholder: "可选 Cookie" });
    const extraHeadersArea = el("textarea", { rows: 2, placeholder: "额外请求头，每行 Key: Value" });
    const hlsSelect = el("select", { "aria-label": "清晰度", style: "display:none" });
    const rememberCheck = el("input", { type: "checkbox" });
    const errBox = el("div", { role: "alert" });

    const parseHeaders = () => {
      const h = {};
      if (refererInput.value.trim()) h.Referer = refererInput.value.trim();
      if (uaInput.value.trim()) h["User-Agent"] = uaInput.value.trim();
      if (cookieInput.value.trim()) h.Cookie = cookieInput.value.trim();
      for (const line of extraHeadersArea.value.split(/\r?\n/)) {
        const idx = line.indexOf(":");
        if (idx > 0) {
          const k = line.slice(0, idx).trim();
          const v = line.slice(idx + 1).trim();
          if (k && v) h[k] = v;
        }
      }
      return Object.keys(h).length ? h : null;
    };

    const probeBtn = el("button", {
      type: "button",
      className: "link",
      textContent: "探测 m3u8 清晰度",
      onClick: async () => {
        errBox.textContent = "";
        const firstUrl = urlsArea.value.trim().split(/\r?\n/)[0];
        if (!firstUrl) return;
        probeBtn.disabled = true;
        try {
          const variants = await flux.probeHls(firstUrl, parseHeaders());
          hlsSelect.replaceChildren();
          if (!variants.length) {
            errBox.textContent = "该 m3u8 为单清晰度流，将直接下载";
            hlsSelect.style.display = "none";
          } else {
            for (const v of variants) {
              hlsSelect.append(el("option", { value: String(v.index), textContent: `${v.resolution || "自动"} · ${Math.round(v.bandwidth / 1000)} kbps` }));
            }
            hlsSelect.style.display = "block";
          }
        } catch (e) {
          errBox.textContent = String(e);
        } finally {
          probeBtn.disabled = false;
        }
      },
    });

    const form = el(
      "form",
      {
        onSubmit: async (e) => {
          e.preventDefault();
          errBox.textContent = "";
          const rawLines = urlsArea.value.split(/\r?\n/).map((x) => x.trim()).filter(Boolean);
          if (!rawLines.length) {
            errBox.textContent = "请输入至少一个下载地址";
            return;
          }
          try {
            const expanded = offer ? [offer.url] : await flux.expandUrls(rawLines);
            const schedMs = schedInput.value ? new Date(schedInput.value).getTime() : 0;
            const limitBps = Math.max(0, Number(limitInput.value || 0)) * 1024;
            const customHdrs = parseHeaders();
            const hlsVariant = hlsSelect.style.display !== "none" ? Number(hlsSelect.value) : null;
            const inputs = expanded.map((url, idx) => ({
              url,
              name: idx === 0 && expanded.length === 1 && nameInput.value.trim() ? nameInput.value.trim() : null,
              folder: folderInput.value.trim(),
              threads: Number(threadsInput.value || s.threads),
              limit: limitBps,
              scheduled: schedMs > Date.now() ? schedMs : 0,
              expectedHash: expanded.length === 1 && hashInput.value.trim() ? hashInput.value.trim() : null,
              headers: customHdrs,
              offerId: offer ? offer.id : null,
              remember: offer ? rememberCheck.checked : null,
              hlsVariant,
            }));
            await flux.add(inputs);
            close();
          } catch (err) {
            errBox.textContent = String(err);
          }
        },
      },
      el("header", {}, el("h2", { textContent: offer ? `接管来自浏览器的下载` : "新建下载任务" }), el("button", { type: "button", className: "icon", onClick: () => { if (offer) flux.dismiss(offer.id, "fallback"); close(); } }, icon("x"))),
      el(
        "div",
        { className: "fields" },
        el(
          "div",
          {},
          el(
            "div",
            { className: "caption" },
            el("span", { textContent: "下载地址" }),
            !offer && el("button", { type: "button", className: "link", onClick: () => flux.paste().then((t) => { urlsArea.value = t; }) }, icon("paste"), "粘贴"),
            probeBtn
          ),
          urlsArea,
          hlsSelect
        ),
        el(
          "div",
          { className: "columns" },
          el("label", {}, "文件名", nameInput),
          el("label", {}, el("span", { className: "inline-row" }, "保存目录", el("button", { type: "button", className: "link", onClick: async () => { const p = await flux.pickFolder(); if (p) folderInput.value = p; } }, "选择")), folderInput)
        ),
        el(
          "div",
          { className: "columns" },
          el("label", {}, "线程数 (1-32)", threadsInput),
          el("label", {}, "单任务限速 (KB/s)", limitInput)
        ),
        el(
          "div",
          { className: "columns" },
          el("label", {}, "定时启动（可选）", schedInput),
          el("label", {}, "期望哈希 MD5 / SHA256", hashInput)
        ),
        el(
          "details",
          {},
          el("summary", { textContent: "自定义请求头 (Referer / Cookie / UA)" }),
          el("div", { className: "sub-fields" },
            el("label", {}, "Referer", refererInput),
            el("label", {}, "User-Agent", uaInput),
            el("label", {}, "Cookie", cookieInput),
            el("label", {}, "其他请求头", extraHeadersArea)
          )
        ),
        offer && offer.source !== "clipboard" && el("label", { className: "check" }, rememberCheck, "以后直接接管浏览器下载，不再弹窗确认")
      ),
      errBox,
      el(
        "footer",
        {},
        offer && el("button", { type: "button", onClick: () => { flux.dismiss(offer.id, "fallback"); close(); } }, "交回浏览器"),
        el("button", { type: "button", onClick: () => { if (offer) flux.dismiss(offer.id, "cancel"); close(); } }, "取消"),
        el("button", { type: "submit", className: "primary", textContent: "开始下载" })
      )
    );
    return form;
  });
}

const FILE_LABEL = { local: "文件保留", recycled: "在回收站", missing: "文件缺失", changed: "文件已替换", unknown: "无法确认" };
const fileIssue = (t) => t.status === "done" && ["recycled", "missing", "changed"].includes(uiState.files[t.id])
  ? FILE_LABEL[uiState.files[t.id]] : "";

let scan = 0;
async function refreshFiles() {
  const current = ++scan;
  try {
    const files = await flux.inspectFiles();
    if (scan !== current) return;
    uiState.files = files;
  } catch (err) {
    if (scan !== current) return;
    uiState.files = Object.fromEntries((uiState.data.deleted || []).map(t => [t.id, "unknown"]));
    uiState.bannerError = String(err);
  }
  render();
}
window.addEventListener("focus", () => {
  if (uiState.data && ["done", "deleted"].includes(uiState.view)) refreshFiles();
});

async function applyHistory(tasks, kind) {
  const work = tasks.filter(t => !uiState.busy.has(t.id));
  if (!work.length) return;
  for (const t of work) uiState.busy.add(t.id);
  uiState.bannerError = "";
  render();
  const failures = [];
  for (const task of work) {
    try {
      await flux.action(task.id, kind);
      uiState.selected.delete(task.id);
      delete uiState.files[task.id];
    } catch (err) {
      failures.push(`${task.name} · ${err}`);
    } finally {
      uiState.busy.delete(task.id);
    }
  }
  if (failures.length) {
    uiState.bannerError = (failures.length > 1 ? `${failures.length} 项失败，` : "") + failures[0];
  }
  render();
  await refreshFiles();
}

function confirmPurge(tasks) {
  showModal(close => el("form", {
    onSubmit: e => {
      e.preventDefault();
      close();
      const ids = tasks.map(t => t.id);
      runSafe(flux.purge(ids).then(() => {
        for (const id of ids) {
          uiState.selected.delete(id);
          delete uiState.files[id];
        }
        render();
      }));
    },
  },
  el("header", {}, el("h2", {}, "永久清除记录")),
  el("div", { className: "fields" }, el("p", {},
    `清除 ${tasks.length} 条记录后，无法再通过这些记录找回文件或重新下载。本地文件和 Windows 回收站中的文件会保留。`)),
  el("footer", {}, el("button", { type: "button", onClick: close }, "取消"),
    el("button", { type: "submit", className: "danger" }, "清除记录"))));
}

function renderDeleted(list, selected) {
  if (!list.length) return el("section", { className: "empty" }, icon(uiState.query ? "searchX" : "trash"),
    el("h2", {}, uiState.query ? "未找到匹配的记录" : "暂无已删除任务"),
    uiState.query && el("button", { onClick: () => { uiState.query = ""; render(); } }, "清除搜索"));
  const restorable = t => t.status === "done" && ["local", "recycled"].includes(uiState.files[t.id]);
  const recoverable = selected.filter(restorable);
  const busy = selected.some(t => uiState.busy.has(t.id));
  const purge = selected.length ? selected : list;
  const commands = el("div", { className: "commands history-tools" },
    el("span", {}, selected.length ? `已选 ${selected.length} 项` : `共 ${list.length} 条记录`),
    selected.length > 0 && el("button", { className: "quiet", disabled: !recoverable.length || busy,
      onClick: () => applyHistory(recoverable, "restore") }, icon("undo"), `还原 (${recoverable.length})`),
    selected.length > 0 && el("button", { className: "quiet", disabled: busy,
      onClick: () => applyHistory(selected, "redownload") }, icon("refresh"), "重新下载"),
    el("button", { className: "quiet red", disabled: purge.some(t => uiState.busy.has(t.id)),
      onClick: () => confirmPurge(purge) }, icon("trash"), selected.length || uiState.query ? "清除记录" : "清空记录"));
  const all = el("input", { type: "checkbox", checked: selected.length === list.length, "aria-label": "全选已删除任务",
    onChange: e => {
      uiState.selected.clear();
      if (e.target.checked) list.forEach(t => uiState.selected.add(t.id));
      render();
    } });
  all.indeterminate = selected.length > 0 && selected.length !== list.length;
  const head = el("div", { className: "row table-head deleted-row" }, all,
    ...["文件名", "文件状态", "删除时间", "操作"].map(label => el("span", {}, label)));
  const rows = list.map(t => {
    const checked = uiState.selected.has(t.id);
    const pending = uiState.busy.has(t.id);
    const source = t.status === "done" ? uiState.files[t.id] : "partial";
    const label = source === "partial" ? (t.status === "error" ? "下载失败" : "未完成") : FILE_LABEL[source] || "检查中";
    const date = new Date(t.deletedAt);
    const toggle = () => { checked ? uiState.selected.delete(t.id) : uiState.selected.add(t.id); render(); };
    const action = (kind, glyph, title, primary = false) => el("button", {
      className: primary ? "quiet recovery" : "icon", disabled: pending, title, "aria-label": title,
      onClick: e => { e.stopPropagation(); kind === "purge" ? confirmPurge([t]) : applyHistory([t], kind); }
    }, icon(glyph), primary && title);
    const restore = restorable(t);
    const ext = t.name.match(/\.([a-z0-9]{1,4})$/i)?.[1].toUpperCase();
    return el("div", { className: `row deleted-row ${checked ? "highlight" : ""}`, "data-id": t.id, onClick: toggle },
      el("input", { type: "checkbox", checked, "aria-label": `选择 ${t.name}`, onClick: e => e.stopPropagation(), onChange: toggle }),
      el("div", { className: "deleted-file" },
        el("span", { className: "file-icon " + (CAT_META[t.category]?.color || "grey") }, ext || icon("download")),
        el("div", { className: "file-info" },
          el("div", { className: "file-title" }, el("b", { title: t.name }, t.name)),
          el("span", { className: "file-size", title: t.path }, `${fmtBytes(t.done)} · ${t.path}`))),
      el("span", { className: "file-state " + source }, pending ? "处理中" : label),
      el("time", { title: date.toLocaleString(), dateTime: date.toISOString() },
        date.toLocaleString("zh-CN", { month: "2-digit", day: "2-digit", hour: "2-digit", minute: "2-digit", hour12: false })),
      el("div", { className: "actions" },
        restore && action("restore", "undo", "还原", true),
        source && action("redownload", "refresh", "重新下载", !restore),
        action("purge", "x", "清除记录")));
  });
  return el("div", { className: "workspace" }, commands, el("div", { className: "list" }, head, rows));
}


function openRemoveDialog(tasks) {
  showModal((close) => {
    const deleteFile = el("input", { type: "checkbox" });
    const completed = tasks.filter(t => t.status === "done");
    return el(
      "form",
      {
        onSubmit: async (e) => {
          e.preventDefault();
          close();
          await applyHistory(tasks, deleteFile.checked ? "remove_with_file" : "remove");
        },
      },
      el("header", {}, el("h2", { textContent: `移除 ${tasks.length} 个任务` }), el("button", { type: "button", className: "icon", onClick: close }, icon("x"))),
      el(
        "div",
        { className: "fields" },
        el("p", { textContent: tasks.length === 1 ? `将「${tasks[0].name}」移至“已删除”？` : `将选中的 ${tasks.length} 个任务移至“已删除”？` }),
        completed.length < tasks.length && el("p", {}, "未完成任务会停止并清理临时数据，之后可重新下载。"),
        completed.length > 0 && el("label", { className: "check" }, deleteFile, "同时将已完成的本地文件移至 Windows 回收站")
      ),
      el("footer", {}, el("button", { type: "button", onClick: close }, "取消"), el("button", { type: "submit", className: "danger", textContent: "确定移除" }))
    );
  });
}

function openRenameDialog(task) {
  showModal((close) => {
    const input = el("input", { type: "text", value: task.name });
    const err = el("div", { role: "alert" });
    return el(
      "form",
      {
        onSubmit: async (e) => {
          e.preventDefault();
          try {
            await flux.rename(task.id, input.value);
            close();
          } catch (ex) {
            err.textContent = String(ex);
          }
        },
      },
      el("header", {}, el("h2", { textContent: "重命名任务" }), el("button", { type: "button", className: "icon", onClick: close }, icon("x"))),
      el("div", { className: "fields" }, el("label", {}, "新文件名", input)),
      err,
      el("footer", {}, el("button", { type: "button", onClick: close }, "取消"), el("button", { type: "submit", className: "primary", textContent: "保存" }))
    );
  });
}

function openUpdateUrlDialog(task) {
  showModal((close) => {
    const urlInput = el("input", { type: "url", value: task.url });
    const cookieInput = el("input", { type: "text", placeholder: "可选更新 Cookie" });
    const refererInput = el("input", { type: "text", placeholder: "可选更新 Referer" });
    const err = el("div", { role: "alert" });
    return el(
      "form",
      {
        onSubmit: async (e) => {
          e.preventDefault();
          const headers = {};
          if (cookieInput.value.trim()) headers.Cookie = cookieInput.value.trim();
          if (refererInput.value.trim()) headers.Referer = refererInput.value.trim();
          try {
            await flux.updateUrl(task.id, urlInput.value, Object.keys(headers).length ? headers : null);
            close();
          } catch (ex) {
            err.textContent = String(ex);
          }
        },
      },
      el("header", {}, el("h2", { textContent: "更新下载地址" }), el("button", { type: "button", className: "icon", onClick: close }, icon("x"))),
      el(
        "div",
        { className: "fields" },
        el("div", { className: "summary", textContent: "适用于网盘/CDN 签名过期。若新链接返回的文件大小与校验标识一致，将自动保留已下载分片续传。" }),
        el("label", {}, "新下载地址", urlInput),
        el("label", {}, "Cookie（可选）", cookieInput),
        el("label", {}, "Referer（可选）", refererInput)
      ),
      err,
      el("footer", {}, el("button", { type: "button", onClick: close }, "取消"), el("button", { type: "submit", className: "primary", textContent: "更新并续传" }))
    );
  });
}

function openLimitDialog(task) {
  showModal((close) => {
    const curBps = task ? task.limit : uiState.data.settings.limit;
    const input = el("input", { type: "number", min: 0, value: Math.round((curBps || 0) / 1024) });
    const err = el("div", { role: "alert" });
    return el(
      "form",
      {
        onSubmit: async (e) => {
          e.preventDefault();
          const bps = Math.max(0, Number(input.value || 0)) * 1024;
          try {
            if (task) await flux.tune(task.id, bps);
            else await flux.settings({ ...uiState.data.settings, limit: bps });
            close();
          } catch (ex) {
            err.textContent = String(ex);
          }
        },
      },
      el("header", {}, el("h2", { textContent: task ? `单任务限速 · ${task.name}` : "全局限速" }), el("button", { type: "button", className: "icon", onClick: close }, icon("x"))),
      el("div", { className: "fields" }, el("label", {}, "限速上限（KB/s，0 为不限速）", input)),
      err,
      el("footer", {}, el("button", { type: "button", onClick: close }, "取消"), el("button", { type: "submit", className: "primary", textContent: "应用" }))
    );
  });
}

const OSS_CREDITS = [
  { name: "Tauri v2 & Plugins", role: "原生桌面应用框架、对话框、单实例与系统通知", license: "MIT / Apache-2.0", url: "https://github.com/tauri-apps/tauri" },
  { name: "Tokio & Bytes", role: "多线程异步 I/O 运行时、同步原语与零拷贝字节缓冲", license: "MIT", url: "https://github.com/tokio-rs/tokio" },
  { name: "Reqwest & Hyper", role: "异步 HTTP/1.1 & HTTP/2 客户端、连接池与 SOCKS 代理", license: "MIT / Apache-2.0", url: "https://github.com/seanmonstar/reqwest" },
  { name: "Futures-rs", role: "异步并发流与有界任务集调度 (FuturesUnordered)", license: "MIT / Apache-2.0", url: "https://github.com/rust-lang/futures-rs" },
  { name: "Serde & Serde JSON", role: "配置、任务快照与 Native Messaging JSON 序列化", license: "MIT / Apache-2.0", url: "https://github.com/serde-rs/serde" },
  { name: "RustCrypto (SHA2 / MD5 / AES / CBC)", role: "文件完整性校验与 HLS AES-128-CBC 媒体分片解密", license: "MIT / Apache-2.0", url: "https://github.com/RustCrypto" },
  { name: "windows-rs & windows-sys", role: "Windows Win32、DPAPI、WinHTTP、Shell 与回收站 COM 绑定", license: "MIT / Apache-2.0", url: "https://github.com/microsoft/windows-rs" },
  { name: "rust-url & percent-encoding", role: "WHATWG URL 解析、同源校验与编码处理", license: "MIT / Apache-2.0", url: "https://github.com/servo/rust-url" },
  { name: "uuid / base64 / hex", role: "任务唯一标识与二进制编解码工具库", license: "MIT / Apache-2.0", url: "https://github.com/uuid-rs/uuid" },
  { name: "Lucide Icons", role: "界面线性矢量图标集", license: "ISC", url: "https://github.com/lucide-icons/lucide" },
  { name: "Microsoft Edge WebView2", role: "Windows 系统内置 Web 渲染运行时", license: "BSD-style / MS EULA", url: "https://developer.microsoft.com/microsoft-edge/webview2/" },
];

const SHORTCUTS = [
  ["Ctrl + N", "新建下载任务"],
  ["Ctrl + F / /", "聚焦搜索框过滤任务"],
  ["Delete", "移除或永久清除已选记录"],
  ["Esc", "收起侧栏 / 清空搜索 / 关闭详情"],
  ["F1", "打开关于与开源证书"],
];

let cachedAbout = null;

async function openAboutDialog() {
  const fallbackVer = uiState.data?.version || "2.3.0";
  const info = cachedAbout || await flux.aboutInfo().catch(() => ({
    version: fallbackVer,
    author: "Zuck Zhao",
    license: "MIT",
    repository: "https://github.com/zuckzhao1210/fluxdown-rs",
    licenseText: "MIT License\n\nCopyright (c) 2026 Zuck Zhao",
  }));
  cachedAbout = info;

  showModal((close) => {
    const repo = info.repository || "https://github.com/zuckzhao1210/fluxdown-rs";
    const err = el("div", { role: "alert" });
    const openUrl = async (url) => {
      err.textContent = "";
      try {
        await flux.openExternal(url);
      } catch (ex) {
        err.textContent = String(ex);
      }
    };

    const tabs = [
      { key: "overview", label: "概览与快捷键" },
      { key: "license", label: "软件许可证" },
      { key: "credits", label: `开源组件 (${OSS_CREDITS.length})` },
    ];
    let activeTab = "overview";

    const copyBtn = el("button", {
      type: "button",
      className: "quiet",
      onClick: async () => {
        try {
          await navigator.clipboard.writeText(info.licenseText || "");
          copyBtn.lastChild.textContent = "已复制";
          setTimeout(() => { if (copyBtn.isConnected) copyBtn.lastChild.textContent = "复制全文"; }, 1600);
        } catch {
          err.textContent = "无法写入剪贴板";
        }
      },
    }, icon("copy"), "复制全文");

    const panels = {
      overview: el("div", { className: "about-panel", role: "tabpanel" },
        el("div", { className: "spec-grid" },
          el("div", {}, el("span", { textContent: "软件架构" }), el("b", { textContent: "Rust + Tauri v2 (Windows x64)" })),
          el("div", {}, el("span", { textContent: "开源协议" }), el("b", { textContent: `${info.license} License` })),
          el("div", {}, el("span", { textContent: "下载内核" }), el("b", { textContent: "Range 分片窃取 + HLS AES-128" })),
          el("div", {}, el("span", { textContent: "凭据存储" }), el("b", { textContent: "Windows DPAPI 本地加密" }))
        ),
        el("div", { className: "sub-head", textContent: "键盘快捷键" }),
        el("div", { className: "kbd-list" },
          SHORTCUTS.map(([keys, desc]) =>
            el("div", { className: "kbd-row" },
              el("kbd", { textContent: keys }),
              el("span", { textContent: desc })
            )
          )
        )
      ),
      license: el("div", { className: "about-panel", role: "tabpanel", hidden: true },
        el("div", { className: "license-bar" },
          el("span", { textContent: `本软件基于 ${info.license} 许可证开源发布` }),
          copyBtn
        ),
        el("pre", { className: "license-box", tabindex: "0", textContent: (info.licenseText || "").trim() })
      ),
      credits: el("div", { className: "about-panel", role: "tabpanel", hidden: true },
        el("div", { className: "oss-note", textContent: "FluxDown 的构建离不开以下优秀的开源项目（点击名称可在浏览器访问上游仓库）：" }),
        el("div", { className: "oss-list" },
          OSS_CREDITS.map((item) =>
            el("div", { className: "oss-item" },
              el("div", { className: "oss-top" },
                el("button", {
                  type: "button",
                  className: "link oss-link",
                  onClick: () => openUrl(item.url),
                  title: item.url,
                }, item.name, icon("open")),
                el("span", { className: "oss-license", textContent: item.license })
              ),
              el("div", { className: "oss-role", textContent: item.role })
            )
          )
        )
      ),
    };

    const tabButtons = tabs.map((t, idx) =>
      el("button", {
        type: "button",
        role: "tab",
        "aria-selected": String(t.key === activeTab),
        tabindex: t.key === activeTab ? "0" : "-1",
        onClick: () => selectTab(t.key),
        onKeydown: (e) => {
          if (e.key !== "ArrowRight" && e.key !== "ArrowLeft") return;
          e.preventDefault();
          const nextIdx = (idx + (e.key === "ArrowRight" ? 1 : tabs.length - 1)) % tabs.length;
          selectTab(tabs[nextIdx].key);
          tabButtons[nextIdx].focus();
        },
        textContent: t.label,
      })
    );

    function selectTab(next) {
      activeTab = next;
      tabs.forEach((t, i) => {
        const selected = t.key === next;
        tabButtons[i].setAttribute("aria-selected", String(selected));
        tabButtons[i].setAttribute("tabindex", selected ? "0" : "-1");
        panels[t.key].hidden = !selected;
      });
    }

    return el(
      "form",
      { onSubmit: (e) => { e.preventDefault(); close(); } },
      el("header", {},
        el("h2", { textContent: "关于 FluxDown" }),
        el("button", { type: "button", className: "icon", onClick: close }, icon("x"))
      ),
      el("div", { className: "fields about-fields" },
        el("div", { className: "about-hero" },
          el("img", { src: "./icon.png", alt: "FluxDown 图标", width: 38, height: 38 }),
          el("div", { className: "about-title" },
            el("div", { className: "about-name" },
              el("strong", { textContent: "FluxDown" }),
              el("span", { className: "ver-pill", textContent: `v${info.version}` }),
              el("span", { className: "lic-pill", textContent: info.license })
            ),
            el("div", { className: "about-desc", textContent: "轻量、精悍的 Windows 多线程与流媒体下载工具" }),
            el("div", { className: "about-copy", textContent: `Copyright © 2026 ${info.author}` })
          )
        ),
        el("div", { className: "about-links" },
          el("button", { type: "button", className: "quiet", onClick: () => openUrl(repo) }, icon("open"), "GitHub 仓库"),
          el("button", { type: "button", className: "quiet", onClick: () => openUrl(`${repo}/releases`) }, icon("download"), "版本发布"),
          el("button", { type: "button", className: "quiet", onClick: () => openUrl(`${repo}/issues`) }, icon("alert"), "问题反馈"),
          el("button", { type: "button", className: "quiet", onClick: () => openUrl(`${repo}/blob/main/LICENSE`) }, icon("shield"), "开源许可")
        ),
        el("div", { className: "about-tabs", role: "tablist", "aria-label": "关于信息分类" }, tabButtons),
        panels.overview,
        panels.license,
        panels.credits
      ),
      err,
      el("footer", {}, el("button", { type: "submit", className: "primary", textContent: "确定" }))
    );
  });
}

function openSettingsDialog(focusSection = "") {
  const s = uiState.data.settings;
  showModal((close) => {
    const folder = el("input", { type: "text", value: s.folder });
    const autoCategory = el("input", { type: "checkbox", checked: s.autoCategory });
    const threads = el("input", { type: "number", min: 1, max: 32, value: s.threads });
    const concurrent = el("input", { type: "number", min: 1, max: 20, value: s.concurrent });
    const retries = el("input", { type: "number", min: 0, max: 20, value: s.retries });
    const limit = el("input", { type: "number", min: 0, value: Math.round((s.limit || 0) / 1024) });
    const proxy = el("input", { type: "text", value: s.proxy, placeholder: "system / direct / http://... / socks5://..." });
    const theme = el(
      "select",
      { value: s.theme },
      [["system", "跟随系统"], ["light", "浅色"], ["dark", "深色"]].map(([v, t]) =>
        el("option", { value: v, textContent: t, selected: s.theme === v })
      )
    );
    const clipboard = el("input", { type: "checkbox", checked: s.clipboard });
    const clipboardExts = el("input", { type: "text", value: s.clipboardExts, placeholder: "* 或空格分隔后缀如 zip exe mp4" });
    const autoStart = el("input", { type: "checkbox", checked: s.autoStart });
    const notify = el("input", { type: "checkbox", checked: s.notify });
    const confirm = el("input", { type: "checkbox", checked: s.confirm });

    const catInputs = (s.categories || []).map((c) => ({
      name: c.name,
      input: el("input", { type: "text", value: (c.extensions || []).join(" ") }),
    }));

    const regStatus = el("span", {
      className: uiState.data.integration ? "green" : "grey",
      textContent: uiState.data.integration ? "已注册宿主" : "未注册",
    });
    const err = el("div", { role: "alert" });

    const verifyHttps = el("input", {
      type: "checkbox", role: "switch", checked: s.verifyHttps !== false,
      "aria-label": "验证 HTTPS 证书",
    });
    const verificationState = el("span", { className: "verification-state", role: "status" });
    const refreshVerification = () => {
      verificationState.textContent = verifyHttps.checked ? "已开启" : "已关闭 · 不安全";
    };
    verifyHttps.addEventListener("change", refreshVerification);
    refreshVerification();

    const pages = [
      ["general", "常规", "settings", [
        el("label", {}, el("span", { className: "inline-row" }, "默认保存目录", el("button", {
          type: "button", className: "link",
          onClick: async () => { const p = await flux.pickFolder(); if (p) folder.value = p; },
        }, "选择")), folder),
        el("label", {}, "主题外观", theme),
        el("label", { className: "check" }, autoStart, "开机自动静默启动至托盘"),
        el("label", { className: "check" }, notify, "下载完成或失败时发送系统通知"),
      ]],
      ["downloads", "下载", "download", [
        el("div", { className: "columns" }, el("label", {}, "单任务线程数 (1-32)", threads), el("label", {}, "同时下载数 (1-20)", concurrent)),
        el("div", { className: "columns" }, el("label", {}, "重试次数 (0-20)", retries), el("label", {}, "全局限速 (KB/s)", limit)),
      ]],
      ["network", "网络", "shield", [
        el("label", {}, "代理 (system / direct / http:// / socks5://)", proxy),
        el("label", { className: "check verification" }, "验证 HTTPS 证书", verificationState, verifyHttps),
      ]],
      ["categories", "文件分类", "folder", [
        el("label", { className: "check" }, autoCategory, "按文件类型自动归类子目录"),
        ...catInputs.map((c) => el("label", { className: "cat-row" }, el("span", { textContent: c.name }), c.input)),
      ]],
      ["integration", "浏览器扩展", "puzzle", [
        el("label", { className: "check" }, confirm, "浏览器接管下载前弹窗确认"),
        el("div", { className: "summary" }, regStatus, el("span", { className: "space" }),
          el("button", {
            type: "button",
            onClick: async () => {
              try {
                const list = await flux.registerHost();
                regStatus.className = "green";
                regStatus.textContent = `已注册: ${list.join(", ")}`;
              } catch (ex) {
                err.textContent = String(ex);
              }
            },
          }, "一键注册宿主"),
          el("button", { type: "button", onClick: () => runSafe(flux.openExtension()) }, "打开扩展目录")
        ),
      ]],
      ["clipboard", "剪贴板", "paste", [
        el("label", { className: "check" }, clipboard, "监听剪贴板中的下载链接"),
        el("label", {}, "剪贴板匹配后缀（* 为全部链接）", clipboardExts),
      ]],
    ];

    const tabs = pages.map(([id, title, glyph, fields], i) => {
      const tab = el("button", {
        type: "button", id: "tab-" + id, role: "tab", "aria-controls": "page-" + id,
        onClick: () => selectPage(i),
        onKeyDown: (e) => {
          const last = pages.length - 1;
          const next = { ArrowDown: i === last ? 0 : i + 1, ArrowUp: i ? i - 1 : last, Home: 0, End: last }[e.key];
          if (next == null) return;
          e.preventDefault();
          selectPage(next);
          tabs[next].tab.focus();
        },
      }, icon(glyph), title);
      const panel = el("div", {
        id: "page-" + id, role: "tabpanel", "aria-labelledby": tab.id, className: "fields",
      }, el("h3", { textContent: title }), fields);
      panel.addEventListener("invalid", () => selectPage(i), true);
      return { tab, panel };
    });
    function selectPage(index) {
      tabs.forEach(({ tab, panel }, i) => {
        tab.setAttribute("aria-selected", String(i === index));
        tab.tabIndex = i === index ? 0 : -1;
        panel.hidden = i !== index;
      });
    }
    selectPage(Math.max(0, pages.findIndex(([id]) => id === focusSection)));

    return el(
      "form",
      {
        className: "settings-form",
        onSubmit: async (e) => {
          e.preventDefault();
          err.textContent = "";
          try {
            await flux.settings({
              ...s,
              folder: folder.value.trim(),
              autoCategory: autoCategory.checked,
              categories: catInputs.map((c) => ({
                name: c.name,
                extensions: c.input.value.trim().split(/[\s,，;；]+/).filter(Boolean),
              })),
              threads: Number(threads.value),
              concurrent: Number(concurrent.value),
              retries: Number(retries.value),
              limit: Math.max(0, Number(limit.value || 0)) * 1024,
              proxy: proxy.value.trim(),
              verifyHttps: verifyHttps.checked,
              theme: theme.value,
              clipboard: clipboard.checked,
              clipboardExts: clipboardExts.value.trim(),
              autoStart: autoStart.checked,
              notify: notify.checked,
              confirm: confirm.checked,
            });
            close();
          } catch (ex) {
            err.textContent = String(ex);
          }
        },
      },
      el("header", {}, el("h2", { textContent: "设置" }), el("button", { type: "button", className: "icon", onClick: close }, icon("x"))),
      el("div", { className: "settings-body" },
        el("div", { role: "tablist", "aria-label": "设置分类", "aria-orientation": "vertical" }, tabs.map(({ tab }) => tab)),
        tabs.map(({ panel }) => panel)
      ),
      err,
      el("footer", {}, el("button", { type: "button", onClick: close }, "取消"), el("button", { type: "submit", className: "primary", textContent: "保存设置" }))
    );
  });
}

// Drag-and-drop URLs or .txt files onto the window
let dragDepth = 0;
let dropOverlay = null;
window.addEventListener("dragenter", (e) => {
  e.preventDefault();
  dragDepth++;
  if (!dropOverlay) {
    dropOverlay = el("div", { className: "drop-overlay", textContent: "松开即可导入下载链接" });
    document.body.append(dropOverlay);
  }
});
window.addEventListener("dragover", (e) => e.preventDefault());
window.addEventListener("dragleave", () => {
  dragDepth = Math.max(0, dragDepth - 1);
  if (dragDepth === 0 && dropOverlay) {
    dropOverlay.remove();
    dropOverlay = null;
  }
});
window.addEventListener("drop", async (e) => {
  e.preventDefault();
  dragDepth = 0;
  if (dropOverlay) {
    dropOverlay.remove();
    dropOverlay = null;
  }
  const text = e.dataTransfer?.getData("text/uri-list") || e.dataTransfer?.getData("text/plain") || "";
  if (text.trim()) {
    openAddDialog(text.trim());
    return;
  }
  const file = e.dataTransfer?.files?.[0];
  if (file && /\.txt$/i.test(file.name)) {
    const content = await file.text();
    openAddDialog(content.trim());
  }
});

// Utility keyboard shortcuts: Ctrl+N (new), Ctrl+F / '/' (search), Delete (remove), Escape
window.addEventListener("keydown", (e) => {
  const hasDialog = Boolean(document.querySelector("dialog[open]"));
  const inField = e.target?.matches?.("input, textarea, select, [contenteditable]");

  if (e.key === "F1") {
    e.preventDefault();
    openAboutDialog();
    return;
  }
  if (e.key === "Escape" && !hasDialog) {
    if (document.getElementById("root")?.classList.contains("nav-open")) {
      toggleNav(false);
    } else if (uiState.query) {
      uiState.query = "";
      render();
    } else if (uiState.inspectId) {
      uiState.inspectId = "";
      render();
    }
    return;
  }
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "n") {
    e.preventDefault();
    if (uiState.data) openAddDialog("");
    return;
  }
  if (((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "f") || (!inField && !hasDialog && e.key === "/")) {
    const search = document.getElementById("task-search");
    if (search) {
      e.preventDefault();
      search.focus();
      search.select();
    }
    return;
  }
  if (e.key === "Delete" && !inField && !hasDialog && uiState.selected.size > 0 && uiState.data) {
    const selected = filteredTasks().filter((t) => uiState.selected.has(t.id));
    if (!selected.length) return;
    e.preventDefault();
    if (uiState.view === "deleted") confirmPurge(selected);
    else openRemoveDialog(selected);
  }
});

document.addEventListener("visibilitychange", () => {
  if (!document.hidden && deferredRender) {
    deferredRender = false;
    render();
  }
});

async function bootstrap() {
  await flux.onOpenAbout(() => openAboutDialog());
  await flux.onState((snap) => {
    const previous = uiState.data;
    uiState.data = snap;
    if (document.hidden && !snap.offers?.length) {
      deferredRender = true;
      return;
    }
    deferredRender = false;
    render();
    if ((uiState.view === "deleted" && snap.deleted?.length > (previous?.deleted?.length || 0))
        || (uiState.view === "done" && snap.tasks.filter(t => t.status === "done").length >
            (previous?.tasks.filter(t => t.status === "done").length || 0))) {
      refreshFiles();
    }
  });
  uiState.data = await flux.getState();
  render();
}

bootstrap();
