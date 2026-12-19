import { defaults, httpUrl, normalizeDomains } from "./rules.mjs";

const $ = id => document.getElementById(id);
const send = data => chrome.runtime.sendMessage(data);
const result = {
  fallback: "未能交给 FluxDown 下载", cancel: "已取消", accepted: "已交给 FluxDown",
  busy: "正在处理该链接", unsupported: "此链接不支持接管"
};
send({ type: "ping" }).then(online => {
  $("status").classList.toggle("online", online === true);
  $("status").textContent = online === true ? "已连接" : "未连接";
});
const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
const tabId = tab.id;
const page = httpUrl(tab.url);
const config = await chrome.storage.local.get(defaults);
const enabled = $("enabled");
enabled.checked = config.enabled;
enabled.disabled = false;
enabled.onchange = () => chrome.storage.local.set({ enabled: enabled.checked });

if (page?.protocol === "https:" && !tab.incognito) {
  const login = $("login");
  const access = { permissions: ["cookies"] };
  $("site").textContent = page.host;
  $("loginRow").hidden = false;
  login.checked = config.login.includes(page.origin) && await chrome.permissions.contains(access);
  login.disabled = false;
  login.onchange = async () => {
    login.disabled = true;
    try {
      if (login.checked && !await chrome.permissions.request(access)) {
        login.checked = false;
        $("feedback").textContent = "未获得 Cookie 权限";
        return;
      }
      const origins = new Set((await chrome.storage.local.get(defaults)).login);
      if (login.checked) origins.add(page.origin);
      else origins.delete(page.origin);
      await chrome.storage.local.set({ login: [...origins] });
      if (!origins.size) await chrome.permissions.remove(access);
      $("feedback").textContent = "";
    } finally {
      login.disabled = false;
    }
  };
}
for (const key of ["types", "allow", "exclude"]) $(key).value = config[key];
const form = document.querySelector("form");
form.oninput = () => { $("saved").textContent = ""; };
form.onsubmit = async event => {
  event.preventDefault();
  try {
    await chrome.storage.local.set({
      types: $("types").value.trim(),
      allow: normalizeDomains($("allow").value),
      exclude: normalizeDomains($("exclude").value)
    });
    $("saved").textContent = "已保存";
  } catch (error) {
    $("saved").textContent = error.message;
  }
};

async function showMedia() {
  const list = await send({ type: "list", tabId });
  const container = $("media");
  container.replaceChildren();
  $("count").textContent = list.length || "";
  container.classList.toggle("empty", !list.length);
  if (!list.length) container.textContent = "未检测到视频";
  for (const item of list) {
    const row = document.createElement("div");
    row.className = "video";
    const kind = document.createElement("b");
    kind.textContent = item.kind;
    const name = document.createElement("span");
    name.textContent = item.name;
    const button = document.createElement("button");
    button.textContent = "下载";
    button.onclick = async () => {
      button.disabled = true;
      $("feedback").textContent = "等待确认";
      const code = await send({ type: "media", tabId, id: item.id });
      $("feedback").textContent = result[code];
      button.disabled = false;
    };
    row.append(kind, name, button);
    container.append(row);
  }
}
chrome.storage.session.onChanged.addListener(changes => {
  if (changes["media:" + tabId]) showMedia();
});
const errorKey = "error:" + tabId;
const error = (await chrome.storage.session.get(errorKey))[errorKey];
if (error) {
  $("feedback").textContent = result[error];
  await chrome.action.setBadgeText({ tabId, text: "" });
  await chrome.storage.session.remove(errorKey);
}
await showMedia();
