(() => {
  let candidates = [];
  let selected;
  let video;
  let frame;
  let protectedMedia = false;
  const host = document.createElement("div");
  host.style.cssText = "all:initial!important;position:fixed!important;z-index:2147483647!important";
  const root = host.attachShadow({ mode: "closed" });
  const button = document.createElement("button");
  button.type = "button";
  button.textContent = "下载视频";
  button.style.cssText = "color:white;background:#0067d9;border:1px solid #ffffff50;border-radius:6px;padding:7px 13px;box-shadow:0 2px 8px #0003;cursor:pointer;font:600 13px/18px 'Microsoft YaHei UI',sans-serif;white-space:nowrap";
  root.append(button);

  function hide() {
    host.remove();
    video = selected = undefined;
  }
  function encrypted() {
    protectedMedia = true;
    hide();
    chrome.runtime.sendMessage({ type: "protected" }).catch(() => {});
  }
  document.addEventListener("encrypted", encrypted, true);

  function locate(event) {
    frame = null;
    if (protectedMedia || !candidates.length || event.target === host) return;
    const videos = document.querySelectorAll("video");
    video = [...videos].find(v => {
      const rect = v.getBoundingClientRect();
      return rect.left <= event.clientX && rect.right >= event.clientX &&
        rect.top <= event.clientY && rect.bottom >= event.clientY && v.currentSrc;
    });
    if (!video) return hide();
    if (video.mediaKeys) return encrypted();
    selected = candidates.find(row => row.url === video.currentSrc);
    if (!selected && video.currentSrc.startsWith("blob:")) {
      selected = candidates.find(row => row.kind === "HLS");
    }
    if (!selected) return hide();
    const rect = video.getBoundingClientRect();
    host.style.setProperty("top", Math.max(0, rect.top) + 10 + "px", "important");
    host.style.setProperty("left", Math.min(innerWidth, rect.right) - 100 + "px", "important");
    if (!host.isConnected) document.documentElement.append(host);
  }
  button.onclick = async event => {
    if (!event.isTrusted || !selected || !video?.isConnected || video.mediaKeys || protectedMedia) return;
    event.stopPropagation();
    button.disabled = true;
    button.textContent = "等待确认";
    const code = await chrome.runtime.sendMessage({ type: "media", id: selected.id }).catch(() => "fallback");
    button.textContent = ({ accepted: "已接管", cancel: "已取消", busy: "处理中" })[code] || "接管失败";
    setTimeout(() => {
      button.textContent = "下载视频";
      button.disabled = false;
    }, 1600);
  };
  document.addEventListener("pointermove", event => {
    if (candidates.length && !frame) frame = requestAnimationFrame(() => locate(event));
  }, true);
  document.addEventListener("pointerleave", hide);
  document.addEventListener("scroll", hide, true);
  window.addEventListener("resize", hide);
  async function refresh() {
    const rows = await chrome.runtime.sendMessage({ type: "list" }).catch(() => []);
    candidates = Array.isArray(rows) ? rows : [];
    if (!candidates.length) hide();
  }
  chrome.runtime.onMessage.addListener(message => {
    if (message.type === "refresh") refresh();
  });
  refresh();
})();
