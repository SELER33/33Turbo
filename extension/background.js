const NATIVE_HOST = "com.turbodl.host";
const HANDOVER_ALARM = "turbodl-handover-check";
// Record when this Service Worker booted to filter out historical downloads replayed on startup/reinstall.
const SW_BOOT_TIME = Date.now();
const handledDownloadIds = new Set();
const startedHandoverTaskIds = new Set();
// Map<browserDownloadId, { taskId: string, port: number }>
const activeBrowserHandovers = new Map();
let startingEnginePromise = null;
let handoverPollTimer = null;

const SETTINGS_VERSION = 3;

const DEFAULT_SETTINGS = {
  settingsVersion: SETTINGS_VERSION,
  enabled: true,
  autoStartOnDownload: true,
  syncToBrowserDownloads: true,
  port: 17890,
  interceptMode: "all", // "all" (大文件类型，默认) | "domains"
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

function isLocalhostUrl(urlStr) {
  try {
    const host = new URL(urlStr).hostname.toLowerCase();
    return host === "127.0.0.1" || host === "localhost" || host === "::1" || host === "[::1]";
  } catch {
    return false;
  }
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

function sanitizeChromeFilename(name) {
  if (!name) return "download.bin";
  const cleaned = String(name)
    .replace(/[<>:"/\\|?*\x00-\x1f]/g, "_")
    .replace(/^\.+/, "")
    .trim();
  return cleaned || "download.bin";
}

/**
 * Determine whether a chrome.downloads.onCreated item is a brand-new active download
 * rather than a historical download replayed by Chrome/Edge on startup or extension install/reload.
 */
function isFreshActiveDownload(item, nowMs = Date.now(), bootTimeMs = SW_BOOT_TIME) {
  if (!item || typeof item.id !== "number") return false;
  if (item.state !== "in_progress") return false;
  if (item.endTime) return false;
  if (item.paused) return false;

  if (item.startTime) {
    const startedMs = Date.parse(item.startTime);
    if (Number.isFinite(startedMs)) {
      if (nowMs - startedMs > 15_000) return false;
      if (startedMs < bootTimeMs - 3_000) return false;
    }
  }
  return true;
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
  if (startingEnginePromise) {
    return await startingEnginePromise;
  }
  startingEnginePromise = (async () => {
    try {
      const resp = await callNativeHost({ action: "start", port });
      return !!resp.running;
    } finally {
      startingEnginePromise = null;
    }
  })();
  return await startingEnginePromise;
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

async function dispatchToEngine({ url, originalUrl, filename, referer, threads, port, browserHandover }) {
  const cookie = await buildCookieHeader(url);
  const res = await fetch(`${endpointOf(port)}/api/tasks`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      url,
      original_url: originalUrl && originalUrl !== url ? originalUrl : null,
      filename: filename || null,
      threads: threads || 32,
      referer: referer || null,
      cookie: cookie || null,
      user_agent: navigator.userAgent,
      browser_handover: !!browserHandover
    })
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `HTTP ${res.status}`);
  }
  const task = await res.json();
  if (browserHandover) {
    startHandoverWatcher(port);
  }
  return task;
}

function notify(title, message) {
  chrome.notifications.create({
    type: "basic",
    iconUrl: "icons/icon-128.png",
    title,
    message
  });
}

async function triggerBrowserHandover(task, port) {
  if (startedHandoverTaskIds.has(task.id)) return;
  startedHandoverTaskIds.add(task.id);

  const fileUrl = `${endpointOf(port)}/api/tasks/${encodeURIComponent(task.id)}/file`;
  const safeName = sanitizeChromeFilename(task.filename);
  try {
    const dlId = await chrome.downloads.download({
      url: fileUrl,
      filename: safeName,
      conflictAction: "uniquify",
      saveAs: false
    });
    if (typeof dlId === "number") {
      activeBrowserHandovers.set(dlId, { taskId: task.id, port });
    } else {
      throw new Error("未获得有效的浏览器下载 ID");
    }
  } catch (err) {
    console.warn("[TurboDL] 回传至浏览器下载列表失败，直接落盘兜底:", err);
    startedHandoverTaskIds.delete(task.id);
    await fetch(`${endpointOf(port)}/api/tasks/${encodeURIComponent(task.id)}/handover-fallback`, {
      method: "POST"
    }).catch(() => {});
  }
}

async function checkPendingHandovers(portOverride) {
  const settings = await getSettings();
  const port = Number(portOverride) || settings.port;
  try {
    const res = await fetch(`${endpointOf(port)}/api/tasks`);
    if (!res.ok) return false;
    const tasks = await res.json();
    let hasActiveOrHandover = false;
    for (const t of tasks) {
      if (t.status === "queued" || t.status === "running" || t.status === "handover") {
        hasActiveOrHandover = true;
      }
      if (t.status === "handover" && t.handover_pending && !startedHandoverTaskIds.has(t.id)) {
        triggerBrowserHandover(t, port);
      }
    }
    if (!hasActiveOrHandover && activeBrowserHandovers.size === 0) {
      stopHandoverWatcher();
    }
    return hasActiveOrHandover;
  } catch {
    stopHandoverWatcher();
    return false;
  }
}

function startHandoverWatcher(port) {
  if (chrome.alarms) {
    chrome.alarms.create(HANDOVER_ALARM, { periodInMinutes: 0.5 });
  }
  if (handoverPollTimer) return;
  handoverPollTimer = setInterval(() => {
    checkPendingHandovers(port);
  }, 1000);
  checkPendingHandovers(port);
}

function stopHandoverWatcher() {
  if (handoverPollTimer) {
    clearInterval(handoverPollTimer);
    handoverPollTimer = null;
  }
  if (chrome.alarms) {
    chrome.alarms.clear(HANDOVER_ALARM);
  }
}

if (typeof chrome !== "undefined" && chrome.runtime) {
  chrome.runtime.onInstalled.addListener(async () => {
    const cur = await chrome.storage.local.get(null);
    if (cur.enabled === undefined) {
      await chrome.storage.local.set(DEFAULT_SETTINGS);
    } else if ((cur.settingsVersion || 0) < SETTINGS_VERSION) {
      await chrome.storage.local.set({
        settingsVersion: SETTINGS_VERSION,
        interceptMode: cur.settingsVersion < 2 ? "all" : (cur.interceptMode || "all"),
        autoStartOnDownload: true,
        syncToBrowserDownloads: true
      });
    }
    chrome.contextMenus.removeAll(() => {
      chrome.contextMenus.create({
        id: "turbo-dl-link",
        title: "使用 TurboDL 多线程高速下载",
        contexts: ["link"]
      });
    });
  });

  if (chrome.alarms) {
    chrome.alarms.onAlarm.addListener((alarm) => {
      if (alarm.name === HANDOVER_ALARM) {
        checkPendingHandovers();
      }
    });
  }

  chrome.downloads.onChanged.addListener(async (delta) => {
    const meta = activeBrowserHandovers.get(delta.id);
    if (!meta || !delta.state || !delta.state.current) return;

    if (delta.state.current === "complete") {
      activeBrowserHandovers.delete(delta.id);
      let browserPath = null;
      try {
        const found = await chrome.downloads.search({ id: delta.id });
        if (found && found[0] && found[0].filename) {
          browserPath = found[0].filename;
        }
      } catch {}
      await fetch(
        `${endpointOf(meta.port)}/api/tasks/${encodeURIComponent(meta.taskId)}/handover-complete`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({ browser_path: browserPath })
        }
      ).catch(() => {});
      startedHandoverTaskIds.delete(meta.taskId);
      checkPendingHandovers(meta.port);
    } else if (delta.state.current === "interrupted") {
      activeBrowserHandovers.delete(delta.id);
      await fetch(
        `${endpointOf(meta.port)}/api/tasks/${encodeURIComponent(meta.taskId)}/handover-fallback`,
        { method: "POST" }
      ).catch(() => {});
      startedHandoverTaskIds.delete(meta.taskId);
      checkPendingHandovers(meta.port);
    }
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
        stopHandoverWatcher();
        try {
          await fetch(`${endpointOf(port)}/api/shutdown`, { method: "POST" });
          sendResponse({ ok: true });
        } catch {
          const resp = await callNativeHost({ action: "stop", port });
          sendResponse({ ok: true, resp });
        }
      } else if (msg.type === "WATCH_HANDOVER") {
        startHandoverWatcher(port);
        sendResponse({ ok: true });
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
        port: settings.port,
        browserHandover: settings.syncToBrowserDownloads !== false
      });
      notify("TurboDL 已开始高速下载", `${task.filename}（最多 ${task.max_threads} 线程）`);
    } catch (err) {
      notify("TurboDL 启动或派发失败", String(err.message || err));
    }
  });

  chrome.downloads.onCreated.addListener(async (item) => {
    // CRITICAL: Never re-download historical browser items replayed on startup or extension reinstall!
    if (!isFreshActiveDownload(item)) return;
    if (handledDownloadIds.has(item.id)) return;

    const targetUrl = item.finalUrl || item.url;
    if (!targetUrl || (!targetUrl.startsWith("http://") && !targetUrl.startsWith("https://"))) {
      return;
    }
    // CRITICAL: Never intercept TurboDL's own loopback handover stream!
    if (isLocalhostUrl(targetUrl)) return;

    const settings = await getSettings();
    if (!settings.enabled) return;

    // 探测到任何新下载时，直接自动静默启动下载引擎
    let online = await isEngineOnline(settings.port);
    if (!online && settings.autoStartOnDownload) {
      try {
        online = await ensureEngineRunning(settings.port);
      } catch (err) {
        console.warn("[TurboDL] 自动拉起引擎失败，回退浏览器下载:", err);
        return;
      }
    }

    const shouldTakeOver =
      settings.interceptMode === "all"
        ? item.fileSize <= 0 || item.fileSize >= settings.minSizeBytes
        : matchesDomain(targetUrl, settings.domains);

    if (!shouldTakeOver) return;

    handledDownloadIds.add(item.id);
    if (handledDownloadIds.size > 500) {
      const oldest = handledDownloadIds.values().next().value;
      handledDownloadIds.delete(oldest);
    }

    if (!online) return;

    try {
      const task = await dispatchToEngine({
        url: targetUrl,
        originalUrl: item.url || null,
        filename: extractBaseName(item.filename),
        referer: item.referrer || null,
        threads: settings.threads,
        port: settings.port,
        browserHandover: settings.syncToBrowserDownloads !== false
      });
      await chrome.downloads.cancel(item.id).catch(() => {});
      await chrome.downloads.erase({ id: item.id }).catch(() => {});
      notify("TurboDL 已接管高速下载", `${task.filename}（完成后将同步到浏览器下载列表）`);
    } catch (err) {
      console.warn("[TurboDL] 接管失败，回退浏览器下载:", err);
    }
  });
}

if (typeof module !== "undefined" && module.exports) {
  module.exports = { isFreshActiveDownload, matchesDomain, isLocalhostUrl, sanitizeChromeFilename };
}
