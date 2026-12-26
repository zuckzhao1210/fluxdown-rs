import { fmtBytes, phaseLabel } from "./format.js";

const panel = document.getElementById("progress");
const arc = document.getElementById("arc");
const filename = document.getElementById("filename");
const extension = document.getElementById("extension");
const speed = document.getElementById("speed");
const size = document.getElementById("size");
const percent = document.getElementById("percent");
const counter = document.getElementById("counter");
let current;
let transition;

function setText(element, value) {
  if (element.textContent !== value) element.textContent = value;
}

function paint(task) {
  if (!task) {
    panel.hidden = true;
    current = undefined;
    return;
  }
  document.documentElement.dataset.theme = task.theme;
  if (current !== task.id) {
    clearTimeout(transition);
    panel.classList.add("switching");
    transition = setTimeout(() => panel.classList.remove("switching"), 240);
    current = task.id;
  }
  const suffix = task.name.match(/\.[a-z0-9]{1,8}$/i)?.[0] || "";
  setText(filename, task.name.slice(0, task.name.length - suffix.length));
  setText(extension, suffix);
  setText(speed, phaseLabel(task.phase) || (task.speed ? fmtBytes(task.speed) + "/s" : "下载中"));
  setText(size, fmtBytes(task.done) + (task.total ? " / " + fmtBytes(task.total) : ""));
  setText(counter, task.count > 1 ? task.index + " / " + task.count : "");

  const known = task.ratio != null;
  const value = Math.min(100, Math.max(0, task.ratio * 100));
  panel.classList.toggle("indeterminate", !known);
  arc.style.strokeDashoffset = known ? String(100 - value) : "";
  arc.style.visibility = known && value === 0 ? "hidden" : "";
  percent.hidden = !known;
  setText(percent, known ? Math.floor(value) + "%" : "");
  panel.hidden = false;
}

const events = window.__TAURI__.event;
await events.listen("progress-frame", event => paint(event.payload), { target: "progress" });
await events.emit("progress-ready");
