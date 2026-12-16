const NATIVE_HOST = "com.turbodl.host";

const DEFAULT_SETTINGS = {
  enabled: true,
  autoStartOnDownload: true,
  port: 17890,
  interceptMode: "domains", // "domains" | "all"
  domains: [
    "github.com",
    "githubusercontent.com",
    "release-assets.githubusercontent.com",
    "objects.githubusercontent.com",
    "github-releases.githubusercontent.com"
  ],
  minSizeBytes: 1024 * 1024, // 1 MiB (used in "all" mode)
  threads: 32
};

async function getSettings() {
  const stored = await chrome.storage.local.get(DEFAULT_SETTINGS);
  const s = { ...DEFAULT_SETTINGS, ...stored };
  s.port = Number(s.port) || 17890;
  return s;
}

function endpointOf(port) {
  return `http://127.0.0.1:${port || 17890}`;
}

function matchesDomain(urlStr, domains) {
  try {
    const host = new URL(urlStr).hostname.toLowerCase();
    return domains.some((d) => {
      const clean = d.trim().toLowerCase();
      return clean && (host === clean || host.endsWith("." + clean));
    });
  } catch {
    return false;
  }
}

async function isEngineOnline(port) {
  try {
    const ctrl = new AbortController();
    const timer = setTimeout(() => ctrl.abort(), 700);
    const res = await fetch(`${endpointOf(port)}/api/health`, { signal: ctrl.signal });
    clearTimeout(timer);
    return res.ok;
  } catch {
    return false;
  }
}

function callNativeHost(payload) {
  return new Promise((resolve, reject) => {
    chrome.runtime.sendNativeMessage(NATIVE_HOST, payload, (response) => {
      if (chrome.runtime.lastError) {
        reject(new Error(chrome.runtime.lastError.message));
        return;
      }
      if (!response || response.ok === false) {
        reject(new Error(response?.error || "本地宿主机返回错误"));
        return;
      }
      resolve(response);
    });
  });
}

async function ensureEngineRunning(port) {
  if (await isEngineOnline(port)) return true;
  const resp = await callNativeHost({ action: "start", port });
  return !!resp.running;
}

async function buildCookieHeader(url) {
  try {
    const cookies = await chrome.cookies.getAll({ url });
    if (!cookies || cookies.length === 0) return "";
    return cookies.map((c) => `${c.name}=${c.value}`).join("; ");
  } catch {
    return "";
  }
}

function extractBaseName(pathStr) {
  if (!pathStr) return null;
  const parts = pathStr.replace(/\\/g, "/").split("/");
  const last = parts[parts.length - 1];
  return last && last.trim() ? last.trim() : null;
}

async function dispatchToEngine({ url, filename, referer, threads, port }) {
  const cookie = await buildCookieHeader(url);
  const res = await fetch(`${endpointOf(port)}/api/tasks`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      url,
      filename: filename || null,
      threads: threads || 32,
      referer: referer || null,
      cookie: cookie || null,
      user_agent: navigator.userAgent
    })
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `HTTP ${res.status}`);
  }
  return await res.json();
}

function notify(title, message) {
  chrome.notifications.create({
    type: "basic",
    iconUrl: "icons/icon-128.png",
    title,
    message
  });
}

chrome.runtime.onInstalled.addListener(async () => {
  const cur = await chrome.storage.local.get(null);
  if (cur.enabled === undefined) {
    await chrome.storage.local.set(DEFAULT_SETTINGS);
  }
  chrome.contextMenus.removeAll(() => {
    chrome.contextMenus.create({
      id: "turbo-dl-link",
      title: "使用 TurboDL 多线程高速下载",
      contexts: ["link"]
    });
  });
});

chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
  if (!msg || !msg.type) return false;
  (async () => {
    const settings = await getSettings();
    const port = Number(msg.port) || settings.port;
    if (msg.type === "START_ENGINE") {
      const resp = await callNativeHost({ action: "start", port });
      sendResponse({ ok: true, resp });
    } else if (msg.type === "STOP_ENGINE") {
      try {
        await fetch(`${endpointOf(port)}/api/shutdown`, { method: "POST" });
        sendResponse({ ok: true });
      } catch {
        const resp = await callNativeHost({ action: "stop", port });
        sendResponse({ ok: true, resp });
      }
    } else {
      sendResponse({ ok: false, error: "未知消息类型" });
    }
  })().catch((err) => {
    sendResponse({ ok: false, error: String(err.message || err) });
  });
  return true;
});

chrome.contextMenus.onClicked.addListener(async (info, tab) => {
  if (info.menuItemId !== "turbo-dl-link" || !info.linkUrl) return;
  const settings = await getSettings();
  try {
    await ensureEngineRunning(settings.port);
    const task = await dispatchToEngine({
      url: info.linkUrl,
      filename: null,
      referer: tab?.url || info.pageUrl || null,
      threads: settings.threads,
      port: settings.port
    });
    notify("TurboDL 已开始高速下载", `${task.filename}（最多 ${task.max_threads} 线程）`);
  } catch (err) {
    notify("TurboDL 启动或派发失败", String(err.message || err));
  }
});

chrome.downloads.onCreated.addListener(async (item) => {
  const targetUrl = item.finalUrl || item.url;
  if (!targetUrl || (!targetUrl.startsWith("http://") && !targetUrl.startsWith("https://"))) {
    return;
  }

  const settings = await getSettings();
  if (!settings.enabled) return;

  const shouldTakeOver =
    settings.interceptMode === "all"
      ? item.fileSize <= 0 || item.fileSize >= settings.minSizeBytes
      : matchesDomain(targetUrl, settings.domains);

  if (!shouldTakeOver) return;

  let online = await isEngineOnline(settings.port);
  if (!online && settings.autoStartOnDownload) {
    try {
      online = await ensureEngineRunning(settings.port);
    } catch (err) {
      console.warn("[TurboDL] 自动拉起引擎失败，回退浏览器下载:", err);
      return;
    }
  }
  if (!online) return;

  try {
    const task = await dispatchToEngine({
      url: targetUrl,
      filename: extractBaseName(item.filename),
      referer: item.referrer || null,
      threads: settings.threads,
      port: settings.port
    });
    await chrome.downloads.cancel(item.id).catch(() => {});
    await chrome.downloads.erase({ id: item.id }).catch(() => {});
    notify("TurboDL 已接管高速下载", `${task.filename}（最多 ${task.max_threads} 并发连接）`);
  } catch (err) {
    console.warn("[TurboDL] 接管失败，回退浏览器下载:", err);
  }
});
