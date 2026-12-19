import { defaults, eligible, httpUrl, loginHeaders, mediaKind, pathName, RequestLedger, reusable } from "./rules.mjs";
import { ping, transfer } from "./native.mjs";

const ledger = new RequestLedger();
const urls = ["http://*/*", "https://*/*"];
const filter = { urls, types: ["main_frame", "sub_frame", "other", "media", "xmlhttprequest"] };
const settings = () => chrome.storage.local.get(defaults);
const active = new Set();
const determining = new Set();
const mediaKey = tabId => "media:" + tabId;

chrome.runtime.onInstalled.addListener(() => {
  chrome.contextMenus.create({
    id: "fluxdown", title: "使用 FluxDown 下载", contexts: ["link", "video", "audio", "image"],
    targetUrlPatterns: urls
  });
});

async function offer(download, source, referrer, item) {
  const url = httpUrl(download.url);
  const config = await settings();
  const strict = source === "auto" && config.strictReusable === true;
  if (!reusable(url, strict)) return "unsupported";
  if (active.has(url.href)) return "busy";
  active.add(url.href);
  try {
    const headers = await loginHeaders(url, referrer, config, chrome);
    return await transfer(chrome, { type: "offer", source, ...download, url: url.href, headers,
      stream: source === "auto" },
      item, () => determining.has(item?.id));
  } catch {
    return "fallback";
  } finally {
    active.delete(url.href);
  }
}

chrome.contextMenus.onClicked.addListener(async (info, tab) => {
  if (info.menuItemId !== "fluxdown" || tab?.incognito) return;
  const result = await offer({ url: info.linkUrl || info.srcUrl }, "manual", info.pageUrl);
  if (result === "accepted" || result === "cancel") return;
  await chrome.action.setBadgeText({ tabId: tab.id, text: "!" });
  await chrome.storage.session.set({ ["error:" + tab.id]: result });
});

chrome.webRequest.onBeforeRequest.addListener(d => ledger.begin(d), filter);
chrome.webRequest.onErrorOccurred.addListener(d => ledger.chains.delete(d.requestId), filter);
chrome.webRequest.onResponseStarted.addListener(d => {
  if (!ledger.finish(d)) return;
  const kind = mediaKind(d);
  if (kind) remember(d, kind);
}, filter, ["responseHeaders"]);

async function automatic(item) {
  const config = await settings();
  const download = eligible(item, ledger.take(item), config);
  if (download) await offer(download, "auto", item.referrer, item);
}
// onCreated fires before Chrome decodes MIME filenames and applies the page's
// download attribute. Only consume the request once Chrome has chosen a name.
// Delegates that skip onDeterminingFilename report it via onChanged instead.
chrome.downloads.onChanged.addListener(async delta => {
  if (!delta.filename?.current || determining.has(delta.id)) return;
  try {
    const [item] = await chrome.downloads.search({ id: delta.id });
    if (item?.filename && !determining.has(delta.id)) await automatic(item);
  } catch {
    console.warn("FluxDown 未能检查下载文件名");
  }
});
chrome.downloads.onDeterminingFilename.addListener((item, suggest) => {
  // Chrome enters Save As as soon as the last filename listener releases it.
  // Keep the original paused until takeover, cancellation or browser fallback.
  determining.add(item.id);
  const release = () => {
    determining.delete(item.id);
    suggest();
  };
  automatic(item).then(release, release);
  return true;
});

// Session storage survives MV3 worker suspension but never writes media URLs to disk.
async function list(tabId) {
  const key = mediaKey(tabId);
  return (await chrome.storage.session.get(key))[key] || [];
}

let updates = Promise.resolve();
function queueUpdate(operation) {
  updates = updates.then(operation).catch(() => console.warn("FluxDown 视频列表更新失败"));
}
function remember(d, kind) {
  queueUpdate(async () => {
    const items = await list(d.tabId);
    if (items.some(item => item.frameId === d.frameId && item.protected)) return;
    if (items.some(item => item.frameId === d.frameId && item.url === d.url)) return;
    const name = pathName(httpUrl(d.url)) || kind;
    items.unshift({ id: crypto.randomUUID(), frameId: d.frameId, documentId: d.documentId, url: d.url, name, kind });
    await chrome.storage.session.set({ [mediaKey(d.tabId)]: items.slice(0, 40) });
    chrome.tabs.sendMessage(d.tabId, { type: "refresh" }, { frameId: d.frameId }).catch(() => {});
  });
}

function clear(tabId) {
  queueUpdate(() => chrome.storage.session.remove([mediaKey(tabId), "error:" + tabId]));
}
chrome.tabs.onRemoved.addListener(clear);
chrome.tabs.onUpdated.addListener((tabId, change) => {
  if (change.status === "loading") {
    clear(tabId);
    chrome.action.setBadgeText({ tabId, text: "" });
  }
});

async function respond(message, sender) {
  const popup = sender.url === chrome.runtime.getURL("popup.html");
  if (popup && message.type === "ping") return ping(chrome);
  const tabId = popup ? message.tabId : sender.tab?.id;
  if (!Number.isInteger(tabId) || sender.tab?.incognito) return;
  if (!popup && message.type === "protected") {
    queueUpdate(async () => {
      const rows = (await list(tabId)).filter(row => row.frameId !== sender.frameId);
      rows.unshift({ frameId: sender.frameId, protected: true });
      await chrome.storage.session.set({ [mediaKey(tabId)]: rows });
    });
    return updates;
  }
  const items = (await list(tabId)).filter(item => !item.protected && (popup ||
    (item.frameId === sender.frameId && (!item.documentId || item.documentId === sender.documentId))));
  if (message.type === "list") {
    return items.map(({ id, name, kind, url }) => popup ? { id, name, kind } : { id, kind, url });
  }
  if (message.type === "media") {
    const item = items.find(row => row.id === message.id);
    if (!item) return "unsupported";
    const tab = await chrome.tabs.get(tabId);
    if (tab.incognito) return "unsupported";
    return offer({ url: item.url }, "media", tab.url);
  }
}

chrome.runtime.onMessage.addListener((message, sender, reply) => {
  if (sender.id !== chrome.runtime.id) return;
  respond(message, sender).then(reply, () => reply("fallback"));
  return true;
});
