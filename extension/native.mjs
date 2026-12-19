const host = "com.fluxdown.host";

// Only re-read the exact final URL already identified as a browser download.
// The native peer never chooses a target or receives browser session cookies.
async function* browserFile(request, signal) {
  const response = await fetch(request.url, {
    credentials: "include", redirect: "error", cache: "no-store", signal
  });
  if (response.status !== 200 || !response.body) throw Error("附件读取失败");
  const attachment = /^\s*attachment\b/i.test(response.headers.get("content-disposition") || "");
  const type = response.headers.get("content-type") || "";
  if (!attachment && /^(text\/html|application\/(json|xhtml\+xml))\b/i.test(type)) throw Error("返回了登录页");
  const length = Number(response.headers.get("content-length"));
  if (request.size && length && !response.headers.get("content-encoding") && length !== request.size) {
    throw Error("附件长度不符");
  }
  const reader = response.body.getReader();
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) return;
      // Bound the base64 payload well below the 1 MiB native frame limit.
      for (let i = 0; i < value.length; i += 384 * 1024) {
        const part = value.subarray(i, i + 384 * 1024);
        if (part.toBase64) yield part.toBase64();
        else {
          let bytes = "";
          for (let j = 0; j < part.length; j += 8192) bytes += String.fromCharCode(...part.subarray(j, j + 8192));
          yield btoa(bytes);
        }
      }
    }
  } finally { reader.releaseLock(); }
}

// Each transaction owns one native port. A late reply cannot affect another download.
function exchange(api, request, onReady, id, onCommit, onPending) {
  return new Promise(resolve => {
    let port;
    let timer;
    let stream;
    const controller = new AbortController();
    let phase = "waiting";
    function finish(result) {
      if (phase === "closed") return;
      phase = "closed";
      controller.abort();
      clearTimeout(timer);
      if (id != null) api.downloads.onChanged.removeListener(changed);
      port?.disconnect();
      resolve(result);
    }
    function timeout(ms) {
      clearTimeout(timer);
      timer = setTimeout(() => finish("fallback"), ms);
    }
    function changed(delta) {
      if (delta.id !== id || phase !== "waiting") return;
      if (delta.paused?.current === false || delta.state || delta.error ||
          (delta.danger && delta.danger.current !== "safe")) finish("fallback");
    }
    async function receive(message) {
      if (phase === "closed") return;
      if (request.type === "ping") return finish(message?.type === "pong" ? "pong" : "fallback");
      if (message?.type === "pull" && id != null && request.stream && request.source === "auto"
          && (phase === "waiting" || phase === "committed")) {
        timeout(300000);
        stream ??= browserFile(request, controller.signal);
        try {
          const part = await stream.next();
          if (!controller.signal.aborted) port.postMessage({ type: "chunk", data: part.done ? null : part.value });
        } catch {
          if (!controller.signal.aborted) port.postMessage({ type: "chunk", error: true });
        }
        return;
      }
      if (phase === "committed") return finish(message?.type === "accepted" ? "accepted" : "fallback");
      if (message?.type === "fallback" || message?.type === "cancel") return finish(message.type);
      if (phase !== "waiting") return finish("fallback");
      if (message?.type === "pending") {
        onPending?.(() => phase === "waiting" || phase === "preparing",
          () => api.downloads.onChanged.removeListener(changed),
          () => finish("fallback"));
        return timeout(300000);
      }
      if (message?.type !== "ready") return finish("fallback");
      phase = "preparing";
      timeout(10000);
      try {
        if (!await onReady(() => phase === "preparing")) return finish("fallback");
        if (phase !== "preparing") return;
        port.postMessage({ type: "commit" });
        onCommit();
        phase = "committed";
        timeout(stream ? 300000 : 10000);
      } catch {
        finish("fallback");
      }
    }
    try {
      port = api.runtime.connectNative(host);
      port.onDisconnect.addListener(() => {
        void api.runtime.lastError;
        finish("fallback");
      });
      port.onMessage.addListener(receive);
      if (id != null) api.downloads.onChanged.addListener(changed);
      timeout(8000);
      port.postMessage(request);
    } catch {
      finish("fallback");
    }
  });
}

export async function ping(api) {
  return await exchange(api, { type: "ping" }) === "pong";
}

export async function transfer(api, offer, item, determining = () => false) {
  const started = Date.now();
  const downloads = api.downloads;
  const id = item?.id;
  const current = async () => (await downloads.search({ id }))[0];
  const paused = value => value?.state === "in_progress" && value.paused;
  let owned = false;
  let cancellation;
  let deadline;
  let committed = false;
  let result = "fallback";
  async function cancel(active, beforeCancel) {
    const before = await current();
    if (!active() || !paused(before) || before.danger !== "safe") return false;
    beforeCancel?.();
    await downloads.cancel(id);
    // cancel() also resolves for completed or vanished downloads.
    const after = await current();
    return after?.state === "interrupted" && after.error === "USER_CANCELED";
  }
  function pending(active, ignoreOwnCancellation, fallback) {
    if (!item || deadline || offer.source !== "auto") return;
    // Chromium releases the filename callback after 15 s. For a confirmed
    // pending offer, detach a replayable GET before that opens Save As.
    // A quick fallback still resumes the original without any second GET.
    deadline = setTimeout(async () => {
      if (!active() || cancellation || !determining()) return;
      cancellation = cancel(active, ignoreOwnCancellation);
      if (!await cancellation.catch(() => false)) fallback();
    }, Math.max(0, 12000 - (Date.now() - started)));
  }
  try {
    if (item) {
      await downloads.pause(id);
      owned = true;
      const state = await current();
      if (!paused(state) || state.danger !== "safe") return result;
    }
    result = await exchange(api, offer, async active => {
      if (item) {
        cancellation ??= cancel(active);
        if (!await cancellation || !active()) return false;
      }
      return true;
    }, id, () => { committed = true; }, pending);
    return result;
  } catch {
    return result;
  } finally {
    clearTimeout(deadline);
    if (owned && !committed) {
      const cancelled = cancellation && await cancellation.catch(() => false);
      if (result === "cancel") {
        if (!cancelled) await cancel(() => true);
      } else if (cancelled) {
        // A late browser fallback or lost connection leaves no resumable item.
        // byExtensionId prevents this replacement GET from re-entering takeover.
        await downloads.download({ url: item.url });
      } else if (paused(await current())) {
        await downloads.resume(id);
      }
    }
  }
}
