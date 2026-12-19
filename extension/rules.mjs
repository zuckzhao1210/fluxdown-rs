export const defaults = {
  enabled: true,
  types: "*",
  allow: "",
  exclude: "",
  login: [],
  strictReusable: false
};

function words(value) {
  return value.toLowerCase().split(/[\s,，;；]+/).filter(Boolean);
}

export function httpUrl(value) {
  try {
    const url = new URL(value);
    if (!["http:", "https:"].includes(url.protocol) || url.username || url.password) return null;
    url.hash = "";
    return url;
  } catch {
    return null;
  }
}

export function allowed(url, settings) {
  const host = url.hostname.replace(/\.$/, "");
  const matches = rule => {
    const domain = rule.replace(/^\*?\.|\.$/g, "");
    return host === domain || host.endsWith("." + domain);
  };
  const allow = words(settings.allow);
  return (!allow.length || allow.some(matches)) && !words(settings.exclude).some(matches);
}

export function normalizeDomains(value) {
  return [...new Set(words(value).map(rule => {
    const url = httpUrl("https://" + rule.replace(/^\*?\./, ""));
    if (!url || url.pathname !== "/" || url.search || url.port || url.hostname.includes("*")) {
      throw new Error("域名格式无效");
    }
    return url.hostname;
  }))].join(" ");
}

// GET alone is insufficient for strictly single-use URLs; allow standard signed CDN URLs by default.
export function reusable(url, strict = false) {
  if (!url) return false;
  const singleUse = /(?:one[-_]?time|single[-_]?use|nonce|(?:^|[-_])otp(?:$|[-_]))/i;
  const signedMarker = /(?:one[-_]?time|single[-_]?use|nonce|token|ticket|signature|signed|expires|credential|auth|(?:^|[-_])(?:key|sig|code|otp)(?:$|[-_]))/i;
  const queryPattern = strict ? signedMarker : singleUse;
  if ([...url.searchParams.keys()].some(key => queryPattern.test(key))) return false;
  try {
    const pathPattern = strict
      ? /(?:one[-_]?time|single[-_]?use|\/once\/|\/token\/|\/ticket\/)/i
      : /(?:one[-_]?time|single[-_]?use|\/once\/)/i;
    return !pathPattern.test(decodeURIComponent(url.pathname));
  } catch {
    return false;
  }
}

export function pathName(url) {
  try {
    return decodeURIComponent(url.pathname.split("/").pop()).split(/[\\/]/).pop();
  } catch {
    return "";
  }
}

function attachmentName(disposition) {
  const encoded = /;\s*filename\*\s*=\s*UTF-8'[^']*'([^;]+)/i.exec(disposition);
  if (encoded) {
    try { return decodeURIComponent(encoded[1].trim()); } catch { /* use fallback filename */ }
  }
  const plain = /;\s*filename\s*=\s*(?:"([^"]+)"|([^;]+))/i.exec(disposition);
  return (plain?.[1] || plain?.[2] || "").trim();
}

export function eligible(item, request, settings) {
  if (!settings.enabled || item.state !== "in_progress" || item.paused ||
      item.danger !== "safe" || item.byExtensionId || item.incognito || !request?.get) return null;
  const url = httpUrl(item.finalUrl || item.url);
  const original = httpUrl(item.url);
  const strict = settings.strictReusable === true;
  if (!reusable(url, strict) || !reusable(original, strict) || original.href !== request.start ||
      request.final !== url.href || !allowed(url, settings) || !allowed(original, settings)) return null;
  const name = (item.filename || request.name || "").split(/[\\/]/).pop() || pathName(url) || "download";
  const suffix = name.match(/\.([^./]+)$/)?.[1]?.toLowerCase();
  const types = words(settings.types);
  if (!types.includes("*") && !types.includes("*.*") &&
      (!suffix || !types.some(type => type.replace(/^\*?\./, "") === suffix))) return null;
  if (!request.attachment && /^(?:text\/html|application\/(?:json|xhtml\+xml))\b/i.test(item.mime)) return null;
  return { url: url.href, name, ...(item.totalBytes > 0 && { size: item.totalBytes }) };
}

export function mediaKind(details) {
  if (details.method !== "GET" || details.tabId < 0 || details.incognito ||
      ![200, 206].includes(details.statusCode)) return null;
  const url = httpUrl(details.url);
  if (!reusable(url)) return null;
  const mime = details.responseHeaders?.find(h => h.name.toLowerCase() === "content-type")
    ?.value?.split(";")[0].trim().toLowerCase();
  if (/\.m3u8$/i.test(url.pathname) && (!mime || /mpegurl|octet-stream|text\/plain/.test(mime))) return "HLS";
  if (mime === "video/mp4") return "MP4";
  if (mime === "video/webm") return "WebM";
  if (mime && mime !== "application/octet-stream") return null;
  if (/\.mp4$/i.test(url.pathname)) return "MP4";
  if (/\.webm$/i.test(url.pathname)) return "WebM";
  return null;
}

export async function loginHeaders(url, referrer, settings, api) {
  if (url.protocol !== "https:" || !settings.login.includes(url.origin) ||
      !await api.permissions.contains({ permissions: ["cookies"] })) return;
  const cookies = await api.cookies.getAll({ url: url.href });
  const headers = { "User-Agent": navigator.userAgent };
  if (cookies.length) headers.Cookie = cookies.map(c => c.name + "=" + c.value).join("; ");
  const page = httpUrl(referrer);
  if (page?.origin === url.origin) headers.Referer = page.origin + page.pathname;
  return headers;
}

// DownloadItem lacks the HTTP method and request ID. Only claim an unambiguous,
// recent response and remember the method across any intervening redirects.
export class RequestLedger {
  chains = new Map();
  responses = new Map();

  begin(d) {
    const url = httpUrl(d.url);
    const chain = this.chains.get(d.requestId) || { start: url?.href, get: true };
    chain.get &&= d.method === "GET" && !d.incognito && reusable(url);
    this.chains.set(d.requestId, chain);
  }

  finish(d) {
    const chain = this.chains.get(d.requestId);
    this.chains.delete(d.requestId);
    const final = httpUrl(d.url)?.href;
    if (!chain || !final) return;
    const previous = this.responses.get(final);
    const ambiguous = previous && d.timeStamp - previous.time < 10000;
    const get = chain.get && d.method === "GET" && d.statusCode === 200 && !ambiguous;
    const disposition = d.responseHeaders?.find(h => h.name.toLowerCase() === "content-disposition")?.value || "";
    const attachment = /^\s*attachment\b/i.test(disposition);
    this.responses.set(final, { start: chain.start, final, get, time: d.timeStamp,
      attachment, name: attachment ? attachmentName(disposition) : "" });
    if (this.responses.size > 512) this.responses.delete(this.responses.keys().next().value);
    return chain.get;
  }

  peek(item) {
    const key = httpUrl(item.finalUrl || item.url)?.href;
    const request = this.responses.get(key);
    if (request && Date.now() - request.time < 10000) return request;
  }

  take(item) {
    const request = this.peek(item);
    if (request) this.responses.delete(request.final);
    return request;
  }
}
