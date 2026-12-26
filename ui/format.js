export function phaseLabel(phase) {
  if (phase?.retrying) return `重试中 · ${phase.retrying}`;
  return { connecting: "连接中", waiting: "等待响应", checking: "核对中" }[phase] || "";
}

export const fmtBytes = (n) => {
  if (!n || n <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let idx = 0;
  let v = n;
  while (v >= 1024 && idx < units.length - 1) {
    v /= 1024;
    idx++;
  }
  return `${v >= 100 || idx === 0 ? v.toFixed(0) : v.toFixed(1)} ${units[idx]}`;
};
