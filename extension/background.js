const NATIVE_HOST = "com.turbodl.host";
const HANDOVER_ALARM = "turbodl-handover-check";
const ONE_GIB = 1024 * 1024 * 1024;
// Record when this Service Worker booted to filter out historical downloads replayed on startup/reinstall.
const SW_BOOT_TIME = Date.now();
const handledDownloadIds = new Set();
const startedHandoverTaskIds = new Set();
// Map<browserDownloadId, { taskId: string, port: number }>
const activeBrowserHandovers = new Map();
let startingEnginePromise = null;
let handoverPollTimer = null;
let cachedSessionToken = "";

const SETTINGS_VERSION = 5;

const DEFAULT_SETTINGS = {
  settingsVersion: SETTINGS_VERSION,
  enabled: true,
  autoStartOnDownload: true,
  preClickIntercept: true,
  syncToBrowserDownloads: true,
  directWriteOver1GB: true,
  port: 17890,
  interceptMode: "all", // "all" (大文件类型，默认) | "domains"
  domains: [
    "github.com",
    "githubusercontent.com",
    "release-assets.githubusercontent.com",
    "objects.githubusercontent.com",
    "github-releases.githubusercontent.com"
  ],
  blacklistDomains: [],
  excludeExtensions: [".torrent", ".html", ".htm", ".m3u8"],
  minSizeBytes: 1024 * 1024, // 1 MiB (used in "all" mode)
  threads: 32
};

// Short-lived in-memory cache of browser request methods & anti-hotlink headers (never persisted to disk).
const CAPTURED_HEADER_WHITELIST = new Set([
  "origin",
  "accept",
  "accept-language",
  "sec-fetch-site",
  "sec-fetch-mode",
  "sec-fetch-dest",
  "sec-ch-ua",
  "sec-ch-ua-mobile",
  "sec-ch-ua-platform",
  "authorization",
  "x-requested-with"
]);
const recentRequestMeta = new Map(); // url -> { method, extraHeaders, referer, ts }
const tabMediaMap = new Map(); // tabId -> Map<dedupKey, MediaItem>
const MEDIA_STORAGE_KEY = "turbodlTabMediaV1";
let mediaHydrated = false;
let mediaHydratePromise = null;
let mediaPersistTimer = null;

async function hydrateTabMediaStore() {
  if (mediaHydrated) return;
  if (mediaHydratePromise) return mediaHydratePromise;
  mediaHydratePromise = (async () => {
    try {
      if (typeof chrome !== "undefined" && chrome.storage && chrome.storage.session) {
        const res = await chrome.storage.session.get(MEDIA_STORAGE_KEY);
        const raw = res && res[MEDIA_STORAGE_KEY];
        if (raw && typeof raw === "object") {
          for (const [tidStr, entries] of Object.entries(raw)) {
            const tid = Number(tidStr);
            if (!Number.isFinite(tid) || !Array.isArray(entries)) continue;
            let bucket = tabMediaMap.get(tid);
            if (!bucket) {
              bucket = new Map();
              tabMediaMap.set(tid, bucket);
            }
            for (const item of entries) {
              if (item && item.key && !bucket.has(item.key)) {
                bucket.set(item.key, item);
              }
            }
          }
        }
      }
    } catch {}
    mediaHydrated = true;
  })();
  return mediaHydratePromise;
}

function schedulePersistTabMedia() {
  if (typeof chrome === "undefined" || !chrome.storage || !chrome.storage.session) return;
  if (mediaPersistTimer) return;
  mediaPersistTimer = setTimeout(() => {
    mediaPersistTimer = null;
    try {
      const obj = {};
      for (const [tid, bucket] of tabMediaMap.entries()) {
        if (bucket.size > 0) {
          obj[String(tid)] = Array.from(bucket.values()).slice(-30);
        }
      }
      chrome.storage.session.set({ [MEDIA_STORAGE_KEY]: obj }).catch(() => {});
    } catch {}
  }, 180);
}

function inferMediaName(urlStr, fallbackKind) {
  try {
    const u = new URL(urlStr);
    const last = decodeURIComponent(u.pathname.split("/").filter(Boolean).pop() || "");
    if (last && last.length <= 120) return last;
  } catch {}
  if (fallbackKind === "hls") return "stream.m3u8";
  if (fallbackKind === "dash") return "manifest.mpd";
  if (fallbackKind === "audio" || fallbackKind === "dash-audio") return "audio.m4s";
  return "video.mp4";
}

function parseTotalFromContentRange(headerVal) {
  if (!headerVal) return 0;
  const m = /\/(\d+)\s*$/.exec(String(headerVal));
  return m ? parseInt(m[1], 10) || 0 : 0;
}

function inferBiliQualityLabel(pathname) {
  const m = /-1-(\d+)\.m4s$/i.exec(pathname || "");
  if (!m) return "";
  const id = parseInt(m[1], 10);
  if (id === 30120 || id === 100026 || id === 100027 || id === 100028) return "4K 超清";
  if (id === 30112 || id === 30116 || id === 100025) return "1080P 高码率";
  if (id === 30080 || id === 100024 || id === 30077) return "1080P 高清";
  if (id === 30064 || id === 100023 || id === 30066) return "720P 高清";
  if (id === 30032 || id === 100022 || id === 30033) return "480P 清晰";
  if (id === 30016 || id === 30011) return "360P 流畅";
  return "";
}

function isBiliAudioM4s(pathname) {
  const m = /-1-(\d+)\.m4s$/i.exec(pathname || "");
  if (!m) return false;
  const id = parseInt(m[1], 10);
  return id >= 30200 && id < 30300;
}

function detectMediaKind(urlStr, contentType, contentLength, totalRangeSize = 0) {
  if (!urlStr || isLocalhostUrl(urlStr)) return null;
  let u;
  try {
    u = new URL(urlStr);
  } catch {
    return null;
  }
  const lowPath = u.pathname.toLowerCase();
  const host = u.hostname.toLowerCase();
  const ct = String(contentType || "").toLowerCase().split(";")[0].trim();
  const effectiveSize = totalRangeSize > 0 ? totalRangeSize : contentLength;

  // HLS playlist (.m3u8 / mpegurl)
  if (
    lowPath.endsWith(".m3u8") ||
    ct === "application/vnd.apple.mpegurl" ||
    ct === "application/x-mpegurl" ||
    ct === "audio/mpegurl"
  ) {
    return { kind: "hls", label: "HLS", size: effectiveSize };
  }

  // MPEG-DASH manifest (.mpd / application/dash+xml)
  if (lowPath.endsWith(".mpd") || ct === "application/dash+xml") {
    return { kind: "dash", label: "DASH", size: effectiveSize };
  }

  // Bilibili / DASH full-track .m4s (separated video & audio streams fetched via Range requests)
  if (lowPath.endsWith(".m4s")) {
    const isBiliHost =
      host.includes("bilivideo.") ||
      host.includes("hdslb.") ||
      host.includes("akamaized.") ||
      /-1-\d+\.m4s$/i.test(lowPath);
    if (isBiliHost) {
      if (isBiliAudioM4s(lowPath)) {
        return { kind: "dash-audio", label: "音频轨", size: effectiveSize };
      }
      const q = inferBiliQualityLabel(lowPath);
      return {
        kind: "dash-video",
        label: q ? `B站 ${q}` : "B站视频轨",
        quality: q || "视频流",
        size: effectiveSize
      };
    }
    // Non-Bilibili short HLS fMP4 fragments stay filtered to avoid clutter
    return null;
  }

  // Skip raw HLS MPEG-TS chunk fragments (.ts)
  if (lowPath.endsWith(".ts") || ct === "video/mp2t") {
    return null;
  }

  // Direct video streams
  if (
    ct.startsWith("video/") ||
    lowPath.endsWith(".mp4") ||
    lowPath.endsWith(".webm") ||
    lowPath.endsWith(".flv") ||
    lowPath.endsWith(".mkv") ||
    lowPath.endsWith(".mov")
  ) {
    if (effectiveSize > 0 && effectiveSize < 128 * 1024) return null;
    return { kind: "video", label: "视频", size: effectiveSize };
  }

  // Direct audio streams
  if (
    ct.startsWith("audio/") ||
    lowPath.endsWith(".mp3") ||
    lowPath.endsWith(".m4a") ||
    lowPath.endsWith(".flac") ||
    lowPath.endsWith(".ogg") ||
    lowPath.endsWith(".wav")
  ) {
    if (effectiveSize > 0 && effectiveSize < 64 * 1024) return null;
    return { kind: "audio", label: "音频", size: effectiveSize };
  }

  return null;
}

function buildDisplayMediaList(rawItems) {
  const paired = [];
  const videos = rawItems.filter((x) => x.kind === "dash-video");
  const audios = rawItems.filter((x) => x.kind === "dash-audio");
  const bestAudio = audios.slice().sort((a, b) => (b.size || 0) - (a.size || 0))[0] || null;

  // Already-paired av-mp4 items (e.g. from Bilibili playinfo)
  const seenKeys = new Set();
  for (const item of rawItems) {
    if (item.kind === "av-mp4") {
      seenKeys.add(item.key);
      paired.push(item);
    }
  }

  // Auto-pair sniffed DASH video.m4s + best audio.m4s into one-click 有声 MP4!
  if (videos.length > 0 && bestAudio) {
    for (const v of videos) {
      const k = `paired:${v.key}`;
      if (seenKeys.has(k)) continue;
      seenKeys.add(k);
      paired.push({
        key: k,
        url: v.url,
        audioUrl: bestAudio.url,
        kind: "av-mp4",
        label: v.quality ? `有声 MP4 · ${v.quality}` : "有声 MP4",
        filename: v.filename,
        size: (v.size || 0) + (bestAudio.size || 0),
        referer: v.referer || bestAudio.referer || "https://www.bilibili.com/",
        extraHeaders: v.extraHeaders || {},
        ts: Math.max(v.ts || 0, bestAudio.ts || 0)
      });
    }
  } else {
    // If only video or only audio arrived so far, still show it so user sees detection works
    for (const v of videos) paired.push(v);
    for (const a of audios) paired.push(a);
  }

  for (const item of rawItems) {
    if (item.kind === "dash" || item.kind === "hls" || item.kind === "video" || item.kind === "audio") {
      paired.push(item);
    }
  }

  paired.sort((a, b) => {
    const rank = (k) => (k === "av-mp4" ? 0 : k === "dash" ? 1 : k === "hls" ? 2 : k === "video" ? 3 : 4);
    const dr = rank(a.kind) - rank(b.kind);
    if (dr !== 0) return dr;
    return (b.size || 0) - (a.size || 0) || (b.ts || 0) - (a.ts || 0);
  });
  return paired;
}

function updateTabMediaBadge(tabId) {
  if (typeof chrome === "undefined" || !chrome.action || tabId < 0) return;
  const bucket = tabMediaMap.get(tabId);
  const display = bucket ? buildDisplayMediaList(Array.from(bucket.values())) : [];
  const count = display.length;
  try {
    chrome.action.setBadgeText({ tabId, text: count > 0 ? String(Math.min(count, 99)) : "" });
    if (count > 0) {
      chrome.action.setBadgeBackgroundColor({ tabId, color: "#2563eb" });
    }
  } catch {}
}

function mediaDedupKey(urlStr, kind) {
  try {
    const u = new URL(urlStr);
    if (kind === "dash-video" || kind === "dash-audio") {
      // Deduplicate repeated Range chunk requests of the exact same Bilibili .m4s stream
      return `${kind}:${u.pathname}`;
    }
  } catch {}
  return `${kind}:${urlStr}`;
}

function recordDetectedMedia(tabId, urlStr, contentType, contentLength, totalRangeSize = 0) {
  if (typeof tabId !== "number" || tabId < 0) return;
  const detected = detectMediaKind(urlStr, contentType, contentLength, totalRangeSize);
  if (!detected) return;
  let bucket = tabMediaMap.get(tabId);
  if (!bucket) {
    bucket = new Map();
    tabMediaMap.set(tabId, bucket);
  }
  const reqCtx = getCapturedRequestContext(urlStr, null);
  const key = mediaDedupKey(urlStr, detected.kind);
  const prev = bucket.get(key);
  const bestSize = Math.max(detected.size || 0, prev?.size || 0);
  bucket.set(key, {
    key,
    url: urlStr,
    kind: detected.kind,
    label: detected.label,
    quality: detected.quality || prev?.quality || "",
    filename: prev?.filename || inferMediaName(urlStr, detected.kind),
    size: bestSize,
    contentType: contentType || prev?.contentType || "",
    referer: reqCtx.referer || prev?.referer || null,
    extraHeaders: Object.keys(reqCtx.extraHeaders || {}).length ? reqCtx.extraHeaders : (prev?.extraHeaders || {}),
    ts: Date.now()
  });
  while (bucket.size > 40) {
    const oldest = bucket.keys().next().value;
    bucket.delete(oldest);
  }
  updateTabMediaBadge(tabId);
  schedulePersistTabMedia();
}

function pruneRecentRequests(now = Date.now()) {
  for (const [k, v] of recentRequestMeta) {
    if (now - v.ts > 30_000) recentRequestMeta.delete(k);
  }
  while (recentRequestMeta.size > 300) {
    const oldest = recentRequestMeta.keys().next().value;
    recentRequestMeta.delete(oldest);
  }
}

function recordRequestMethod(url, method) {
  if (!url || isLocalhostUrl(url)) return;
  const now = Date.now();
  const prev = recentRequestMeta.get(url) || { method: "GET", extraHeaders: {}, referer: null, ts: now };
  prev.method = (method || "GET").toUpperCase();
  prev.ts = now;
  recentRequestMeta.set(url, prev);
  if (recentRequestMeta.size > 320) pruneRecentRequests(now);
}

function recordRequestHeaders(url, requestHeaders) {
  if (!url || !Array.isArray(requestHeaders) || isLocalhostUrl(url)) return;
  const now = Date.now();
  const prev = recentRequestMeta.get(url) || { method: "GET", extraHeaders: {}, referer: null, ts: now };
  const extra = {};
  for (const h of requestHeaders) {
    if (!h || !h.name || !h.value) continue;
    const low = h.name.toLowerCase();
    if (low === "referer") {
      prev.referer = h.value;
    } else if (CAPTURED_HEADER_WHITELIST.has(low)) {
      extra[low] = h.value;
    }
  }
  prev.extraHeaders = extra;
  prev.ts = now;
  recentRequestMeta.set(url, prev);
  if (recentRequestMeta.size > 320) pruneRecentRequests(now);
}

function getCapturedRequestContext(url, fallbackUrl) {
  const now = Date.now();
  const hit = recentRequestMeta.get(url) || (fallbackUrl ? recentRequestMeta.get(fallbackUrl) : null);
  if (!hit || now - hit.ts > 30_000) {
    return { isPost: false, extraHeaders: {}, referer: null };
  }
  return {
    isPost: hit.method && hit.method !== "GET" && hit.method !== "HEAD",
    extraHeaders: hit.extraHeaders || {},
    referer: hit.referer || null
  };
}

function isExcludedExtension(urlStr, filename, excludeExtensions) {
  if (!Array.isArray(excludeExtensions) || excludeExtensions.length === 0) return false;
  const targets = [];
  if (filename) targets.push(String(filename).toLowerCase());
  try {
    targets.push(new URL(urlStr).pathname.toLowerCase());
  } catch {}
  return excludeExtensions.some((raw) => {
    const ext = String(raw || "").trim().toLowerCase();
    if (!ext) return false;
    const dotted = ext.startsWith(".") ? ext : "." + ext;
    return targets.some((t) => t.endsWith(dotted));
  });
}

function isBlacklisted(urlStr, referrerStr, blacklistDomains) {
  if (!Array.isArray(blacklistDomains) || blacklistDomains.length === 0) return false;
  if (matchesDomain(urlStr, blacklistDomains)) return true;
  if (referrerStr && matchesDomain(referrerStr, blacklistDomains)) return true;
  return false;
}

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

async function saveSessionToken(token) {
  cachedSessionToken = token || "";
  try {
    if (chrome.storage && chrome.storage.session) {
      if (cachedSessionToken) {
        await chrome.storage.session.set({ engineSessionToken: cachedSessionToken });
      } else {
        await chrome.storage.session.remove("engineSessionToken");
      }
    }
  } catch {}
}

async function getSessionToken(port, forceRefresh = false) {
  if (!forceRefresh) {
    if (cachedSessionToken) return cachedSessionToken;
    try {
      if (chrome.storage && chrome.storage.session) {
        const s = await chrome.storage.session.get("engineSessionToken");
        if (s && s.engineSessionToken) {
          cachedSessionToken = s.engineSessionToken;
          return cachedSessionToken;
        }
      }
    } catch {}
  }
  try {
    const resp = await callNativeHost({ action: "token", port });
    if (resp && resp.token) {
      await saveSessionToken(resp.token);
      return resp.token;
    }
    if (resp && !resp.running) {
      await saveSessionToken("");
    }
  } catch {}
  return "";
}

async function authFetch(port, path, options = {}) {
  let token = await getSessionToken(port, false);
  const doReq = (tok) => {
    const headers = { ...(options.headers || {}) };
    if (tok) headers.Authorization = `Bearer ${tok}`;
    return fetch(`${endpointOf(port)}${path}`, { ...options, headers });
  };
  let res = await doReq(token);
  if (res.status === 401) {
    token = await getSessionToken(port, true);
    if (token) {
      res = await doReq(token);
    }
  }
  return res;
}

async function isEngineOnline(port) {
  try {
    const ctrl = new AbortController();
    const timer = setTimeout(() => ctrl.abort(), 900);
    const res = await authFetch(port, "/api/health", { signal: ctrl.signal });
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
      if (resp && resp.token) {
        await saveSessionToken(resp.token);
      }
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

async function dispatchToEngine({
  url,
  originalUrl,
  audioUrl,
  variantId,
  filename,
  referer,
  extraHeaders,
  threads,
  port,
  browserHandover,
  handoverMaxBytes
}) {
  const cookie = await buildCookieHeader(url);
  const res = await authFetch(port, "/api/tasks", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      url,
      original_url: originalUrl && originalUrl !== url ? originalUrl : null,
      audio_url: audioUrl || null,
      variant_id: variantId || null,
      filename: filename || null,
      threads: threads || 32,
      referer: referer || null,
      cookie: cookie || null,
      extra_headers: extraHeaders && Object.keys(extraHeaders).length ? extraHeaders : null,
      user_agent: navigator.userAgent,
      browser_handover: !!browserHandover,
      handover_max_bytes: typeof handoverMaxBytes === "number" ? handoverMaxBytes : ONE_GIB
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

// Wait briefly (<= 1.8s) to verify the engine's first packet succeeds before cancelling Chrome's download.
// If the site rejects the engine (e.g. WAF 403 / one-time token 410), returns "failed" so we can seamlessly resume Chrome!
async function verifyEngineTakeover(port, taskId, timeoutMs = 1800) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    await new Promise((r) => setTimeout(r, 120));
    try {
      const res = await authFetch(port, `/api/tasks/${encodeURIComponent(taskId)}`);
      if (!res.ok) return "failed";
      const t = await res.json();
      if (t.status === "failed") return "failed";
      if (
        t.downloaded > 0 ||
        (t.total_size && t.total_size > 0) ||
        t.status === "finished" ||
        t.status === "handover" ||
        t.status === "queued"
      ) {
        return "ok";
      }
    } catch {
      return "failed";
    }
  }
  return "timeout";
}

async function replaceTaskUrlInEngine({ taskId, url, originalUrl, referer, extraHeaders, port }) {
  const cookie = await buildCookieHeader(url);
  const res = await authFetch(port, `/api/tasks/${encodeURIComponent(taskId)}/replace-url`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      url,
      original_url: originalUrl && originalUrl !== url ? originalUrl : null,
      referer: referer || null,
      cookie: cookie || null,
      extra_headers: extraHeaders && Object.keys(extraHeaders).length ? extraHeaders : null,
      user_agent: navigator.userAgent
    })
  });
  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || `HTTP ${res.status}`);
  }
  const task = await res.json();
  startHandoverWatcher(port);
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

async function getPendingUrlRefresh() {
  const { pendingUrlRefresh } = await chrome.storage.local.get("pendingUrlRefresh");
  if (!pendingUrlRefresh) return null;
  if (Date.now() > pendingUrlRefresh.expiresAt) {
    await chrome.storage.local.remove("pendingUrlRefresh");
    return null;
  }
  return pendingUrlRefresh;
}

async function triggerBrowserHandover(task, port) {
  if (startedHandoverTaskIds.has(task.id)) return;
  startedHandoverTaskIds.add(task.id);

  const tokenQ = task.handover_token ? `?token=${encodeURIComponent(task.handover_token)}` : "";
  const fileUrl = `${endpointOf(port)}/api/tasks/${encodeURIComponent(task.id)}/file${tokenQ}`;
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
    console.warn("[33Turbo] 回传至浏览器下载列表失败，直接落盘兜底:", err);
    startedHandoverTaskIds.delete(task.id);
    await authFetch(port, `/api/tasks/${encodeURIComponent(task.id)}/handover-fallback`, {
      method: "POST"
    }).catch(() => {});
  }
}

async function checkPendingHandovers(portOverride) {
  const settings = await getSettings();
  const port = Number(portOverride) || settings.port;
  try {
    const res = await authFetch(port, "/api/tasks");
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
  hydrateTabMediaStore();

  if (chrome.webRequest) {
    chrome.webRequest.onBeforeRequest.addListener(
      (details) => {
        if (details.type === "main_frame" && details.tabId >= 0) {
          tabMediaMap.delete(details.tabId);
          updateTabMediaBadge(details.tabId);
          schedulePersistTabMedia();
        }
        recordRequestMethod(details.url, details.method);
        if (details.tabId >= 0 && details.url && /\.m3u8(\?|#|$)/i.test(details.url)) {
          hydrateTabMediaStore().then(() =>
            recordDetectedMedia(details.tabId, details.url, "application/vnd.apple.mpegurl", 0, 0)
          );
        } else if (details.tabId >= 0 && details.url && /\.mpd(\?|#|$)/i.test(details.url)) {
          hydrateTabMediaStore().then(() =>
            recordDetectedMedia(details.tabId, details.url, "application/dash+xml", 0, 0)
          );
        }
      },
      { urls: ["http://*/*", "https://*/*"] }
    );
    try {
      chrome.webRequest.onBeforeSendHeaders.addListener(
        (details) => {
          recordRequestHeaders(details.url, details.requestHeaders);
        },
        { urls: ["http://*/*", "https://*/*"] },
        ["requestHeaders", "extraHeaders"]
      );
    } catch {
      chrome.webRequest.onBeforeSendHeaders.addListener(
        (details) => {
          recordRequestHeaders(details.url, details.requestHeaders);
        },
        { urls: ["http://*/*", "https://*/*"] },
        ["requestHeaders"]
      );
    }
    chrome.webRequest.onHeadersReceived.addListener(
      (details) => {
        if (details.tabId < 0 || !details.responseHeaders) return;
        let ct = "";
        let cl = 0;
        let crTotal = 0;
        for (const h of details.responseHeaders) {
          if (!h || !h.name) continue;
          const low = h.name.toLowerCase();
          if (low === "content-type") ct = h.value || "";
          else if (low === "content-length") cl = parseInt(h.value || "0", 10) || 0;
          else if (low === "content-range") crTotal = parseTotalFromContentRange(h.value);
        }
        hydrateTabMediaStore().then(() =>
          recordDetectedMedia(details.tabId, details.url, ct, cl, crTotal)
        );
      },
      { urls: ["http://*/*", "https://*/*"] },
      ["responseHeaders"]
    );
  }

  if (chrome.tabs && chrome.tabs.onRemoved) {
    chrome.tabs.onRemoved.addListener((tabId) => {
      tabMediaMap.delete(tabId);
      schedulePersistTabMedia();
    });
  }

  if (chrome.tabs && chrome.tabs.onUpdated) {
    chrome.tabs.onUpdated.addListener((tabId, changeInfo) => {
      // Clear stale media when Bilibili SPA switches to another BV video without full page reload
      if (changeInfo.url && /bilibili\.com\/(video|bangumi)\//i.test(changeInfo.url)) {
        tabMediaMap.delete(tabId);
        updateTabMediaBadge(tabId);
        schedulePersistTabMedia();
      }
    });
  }

  chrome.runtime.onInstalled.addListener(async () => {
    const cur = await chrome.storage.local.get(null);
    if (cur.enabled === undefined) {
      await chrome.storage.local.set(DEFAULT_SETTINGS);
    } else if ((cur.settingsVersion || 0) < SETTINGS_VERSION) {
      await chrome.storage.local.set({
        settingsVersion: SETTINGS_VERSION,
        interceptMode: (cur.settingsVersion || 0) < 2 ? "all" : (cur.interceptMode || "all"),
        autoStartOnDownload: cur.autoStartOnDownload !== false,
        preClickIntercept: cur.preClickIntercept !== false,
        syncToBrowserDownloads: cur.syncToBrowserDownloads !== false,
        directWriteOver1GB: cur.directWriteOver1GB !== false,
        blacklistDomains: Array.isArray(cur.blacklistDomains) ? cur.blacklistDomains : [],
        excludeExtensions: Array.isArray(cur.excludeExtensions)
          ? cur.excludeExtensions
          : DEFAULT_SETTINGS.excludeExtensions
      });
    }
    chrome.contextMenus.removeAll(() => {
      chrome.contextMenus.create({
        id: "turbo-dl-link",
        title: (chrome.i18n && chrome.i18n.getMessage("ctxDownload")) || "使用 33Turbo 多线程高速下载",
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
      await authFetch(
        meta.port,
        `/api/tasks/${encodeURIComponent(meta.taskId)}/handover-complete`,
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
      await authFetch(
        meta.port,
        `/api/tasks/${encodeURIComponent(meta.taskId)}/handover-fallback`,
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
        if (resp && resp.token) {
          await saveSessionToken(resp.token);
        }
        sendResponse({ ok: true, resp });
      } else if (msg.type === "GET_TOKEN") {
        const token = await getSessionToken(port, !!msg.force);
        sendResponse({ ok: true, token });
      } else if (msg.type === "STOP_ENGINE") {
        stopHandoverWatcher();
        try {
          const r = await authFetch(port, "/api/shutdown", { method: "POST" });
          if (!r.ok) throw new Error(`HTTP ${r.status}`);
          await saveSessionToken("");
          sendResponse({ ok: true });
        } catch {
          const resp = await callNativeHost({ action: "stop", port });
          await saveSessionToken("");
          sendResponse({ ok: true, resp });
        }
      } else if (msg.type === "WATCH_HANDOVER") {
        startHandoverWatcher(port);
        sendResponse({ ok: true });
      } else if (msg.type === "START_URL_REFRESH") {
        const pending = {
          taskId: msg.taskId,
          filename: msg.filename || "文件",
          port,
          expiresAt: Date.now() + 180_000
        };
        await chrome.storage.local.set({ pendingUrlRefresh: pending });
        if (msg.referer && (msg.referer.startsWith("http://") || msg.referer.startsWith("https://"))) {
          chrome.tabs.create({ url: msg.referer });
        }
        notify(
          "33Turbo 等待捕获新链接",
          `请在原网页重新点击下载「${pending.filename}」，将自动从原进度继续下载！`
        );
        sendResponse({ ok: true, pending });
      } else if (msg.type === "CANCEL_URL_REFRESH") {
        await chrome.storage.local.remove("pendingUrlRefresh");
        sendResponse({ ok: true });
      } else if (msg.type === "REPORT_PAGE_MEDIA") {
        await hydrateTabMediaStore();
        const tid = _sender && _sender.tab && typeof _sender.tab.id === "number" ? _sender.tab.id : -1;
        if (tid >= 0 && Array.isArray(msg.items) && msg.items.length > 0) {
          let bucket = tabMediaMap.get(tid);
          if (!bucket) {
            bucket = new Map();
            tabMediaMap.set(tid, bucket);
          }
          for (const item of msg.items) {
            if (!item || !item.url || !item.key) continue;
            bucket.set(item.key, {
              ...item,
              ts: Date.now()
            });
          }
          updateTabMediaBadge(tid);
          schedulePersistTabMedia();
        }
        sendResponse({ ok: true });
      } else if (msg.type === "GET_TAB_MEDIA") {
        await hydrateTabMediaStore();
        const bucket = tabMediaMap.get(msg.tabId);
        const raw = bucket ? Array.from(bucket.values()) : [];
        const items = buildDisplayMediaList(raw);
        sendResponse({ ok: true, items });
      } else if (msg.type === "CLEAR_TAB_MEDIA") {
        await hydrateTabMediaStore();
        if (typeof msg.tabId === "number") {
          tabMediaMap.delete(msg.tabId);
          updateTabMediaBadge(msg.tabId);
          schedulePersistTabMedia();
        }
        sendResponse({ ok: true });
      } else if (msg.type === "INSPECT_HLS" || msg.type === "INSPECT_DASH") {
        const online = await ensureEngineRunning(port);
        if (!online) throw new Error("本地下载引擎未就绪");
        const cookie = await buildCookieHeader(msg.url);
        const apiPath = msg.type === "INSPECT_DASH" ? "/api/dash/inspect" : "/api/hls/inspect";
        const res = await authFetch(port, apiPath, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            url: msg.url,
            referer: msg.referer || null,
            cookie: cookie || null,
            extra_headers: msg.extraHeaders && Object.keys(msg.extraHeaders).length ? msg.extraHeaders : null,
            user_agent: navigator.userAgent
          })
        });
        const data = await res.json().catch(() => ({}));
        if (!res.ok) throw new Error(data.error || `HTTP ${res.status}`);
        sendResponse({ ok: true, info: data });
      } else if (msg.type === "DOWNLOAD_MEDIA") {
        const online = await ensureEngineRunning(port);
        if (!online) throw new Error("本地下载引擎未就绪");
        const useHandover = settings.syncToBrowserDownloads !== false;
        const maxBytes = settings.directWriteOver1GB !== false ? ONE_GIB : 0;
        const task = await dispatchToEngine({
          url: msg.url,
          originalUrl: msg.url,
          audioUrl: msg.audioUrl || null,
          variantId: msg.variantId || null,
          filename: msg.filename || null,
          referer: msg.referer || null,
          extraHeaders: msg.extraHeaders || {},
          threads: settings.threads,
          port,
          browserHandover: useHandover,
          handoverMaxBytes: maxBytes
        });
        notify(
          msg.audioUrl || /\.mpd(\?|#|$)/i.test(msg.url)
            ? "33Turbo 已开始下载并合成有声 MP4"
            : "33Turbo 已开始下载媒体流",
          `${task.filename}`
        );
        sendResponse({ ok: true, task });
      } else if (msg.type === "PRE_INTERCEPT_CLICK") {
        // Zero-consumption pre-click takeover from content.js for static direct file links
        const url = typeof msg.url === "string" ? msg.url.trim() : "";
        const validSenderTab = !!(sender && sender.tab && typeof sender.tab.id === "number" && sender.tab.id >= 0);
        const validScheme = url.startsWith("http://") || url.startsWith("https://");
        if (
          !validSenderTab ||
          !validScheme ||
          !settings.enabled ||
          settings.preClickIntercept === false ||
          isLocalhostUrl(url) ||
          isBlacklisted(url, msg.referer, settings.blacklistDomains) ||
          isExcludedExtension(url, msg.filename, settings.excludeExtensions)
        ) {
          sendResponse({ ok: true, handled: false });
          return;
        }
        let online = await isEngineOnline(port);
        if (!online && settings.autoStartOnDownload) {
          online = await ensureEngineRunning(port).catch(() => false);
        }
        if (!online) {
          sendResponse({ ok: true, handled: false });
          return;
        }
        try {
          const useHandover = settings.syncToBrowserDownloads !== false;
          const maxBytes = settings.directWriteOver1GB !== false ? ONE_GIB : 0;
          const task = await dispatchToEngine({
            url,
            originalUrl: url,
            filename: msg.filename || null,
            referer: msg.referer || null,
            extraHeaders: {},
            threads: settings.threads,
            port,
            browserHandover: useHandover,
            handoverMaxBytes: maxBytes
          });
          const verdict = await verifyEngineTakeover(port, task.id, 1800);
          if (verdict === "failed") {
            await authFetch(port, `/api/tasks/${encodeURIComponent(task.id)}`, { method: "DELETE" }).catch(() => {});
            sendResponse({ ok: true, handled: false });
            return;
          }
          notify("33Turbo 已直连接管高速下载", `${task.filename}（零二次消耗）`);
          sendResponse({ ok: true, handled: true, taskId: task.id });
        } catch {
          sendResponse({ ok: true, handled: false });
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
        originalUrl: info.linkUrl,
        filename: null,
        referer: tab?.url || info.pageUrl || null,
        threads: settings.threads,
        port: settings.port,
        browserHandover: settings.syncToBrowserDownloads !== false,
        handoverMaxBytes: settings.directWriteOver1GB !== false ? ONE_GIB : 0
      });
      notify("33Turbo 已开始高速下载", `${task.filename}（最多 ${task.max_threads} 线程）`);
    } catch (err) {
      notify("33Turbo 启动或派发失败", String(err.message || err));
    }
  });

  chrome.downloads.onCreated.addListener(async (item) => {
    if (!isFreshActiveDownload(item)) return;
    if (handledDownloadIds.has(item.id)) return;

    const targetUrl = item.finalUrl || item.url;
    if (!targetUrl || (!targetUrl.startsWith("http://") && !targetUrl.startsWith("https://"))) {
      return;
    }
    if (isLocalhostUrl(targetUrl)) return;
    // Never intercept our own companion installer download (33Turbo.exe)
    if (
      /^https:\/\/github\.com\/SELER33\/(turbo-dl|33Turbo)\/releases\/.*\/(33Turbo|Turbo-DL|turbo-dl)\.exe(\?|#|$)/i.test(targetUrl) ||
      (item.byExtensionId && item.byExtensionId === chrome.runtime.id)
    ) {
      return;
    }

    const settings = await getSettings();
    const reqCtx = getCapturedRequestContext(targetUrl, item.url);

    // Priority 0: Check if user clicked「🔄 换链续传」and we are waiting to capture a fresh signed URL!
    const pendingRefresh = await getPendingUrlRefresh();
    if (pendingRefresh) {
      handledDownloadIds.add(item.id);
      await chrome.storage.local.remove("pendingUrlRefresh");
      try {
        const online = await ensureEngineRunning(pendingRefresh.port || settings.port);
        if (!online) throw new Error("本地下载引擎未就绪");
        const resumed = await replaceTaskUrlInEngine({
          taskId: pendingRefresh.taskId,
          url: targetUrl,
          originalUrl: item.url || null,
          referer: item.referrer || reqCtx.referer || null,
          extraHeaders: reqCtx.extraHeaders,
          port: pendingRefresh.port || settings.port
        });
        await chrome.downloads.cancel(item.id).catch(() => {});
        await chrome.downloads.erase({ id: item.id }).catch(() => {});
        notify(
          "33Turbo 换链续传已启动",
          `已捕获新链接，正在接着原断点继续下载「${resumed.filename}」！`
        );
        return;
      } catch (err) {
        notify("33Turbo 换链续传失败", String(err.message || err));
        return;
      }
    }

    if (!settings.enabled) return;

    // Respect site blacklist, excluded file extensions, and POST-form downloads seamlessly
    if (isBlacklisted(targetUrl, item.referrer || reqCtx.referer, settings.blacklistDomains)) {
      return;
    }
    if (isExcludedExtension(targetUrl, extractBaseName(item.filename), settings.excludeExtensions)) {
      return;
    }
    if (reqCtx.isPost) {
      // POST form downloads cannot be replayed safely as GET; let Chrome finish natively without error.
      return;
    }

    // 探测到任何新下载时，直接自动静默启动下载引擎
    let online = await isEngineOnline(settings.port);
    if (!online && settings.autoStartOnDownload) {
      try {
        online = await ensureEngineRunning(settings.port);
      } catch (err) {
        console.warn("[33Turbo] 自动拉起引擎失败，回退浏览器下载:", err);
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

    // Probe-before-cancel: pause Chrome's download first, let TurboDL verify first packet,
    // and seamlessly resume Chrome if the server rejects TurboDL (anti-bot 403 / one-time token 410).
    await chrome.downloads.pause(item.id).catch(() => {});

    try {
      const useHandover = settings.syncToBrowserDownloads !== false;
      const maxBytes = settings.directWriteOver1GB !== false ? ONE_GIB : 0;
      const task = await dispatchToEngine({
        url: targetUrl,
        originalUrl: item.url || null,
        filename: extractBaseName(item.filename),
        referer: item.referrer || reqCtx.referer || null,
        extraHeaders: reqCtx.extraHeaders,
        threads: settings.threads,
        port: settings.port,
        browserHandover: useHandover,
        handoverMaxBytes: maxBytes
      });

      const verdict = await verifyEngineTakeover(settings.port, task.id, 1800);
      if (verdict === "failed") {
        await authFetch(settings.port, `/api/tasks/${encodeURIComponent(task.id)}`, {
          method: "DELETE"
        }).catch(() => {});
        await chrome.downloads.resume(item.id).catch(() => {});
        notify(
          "已自动交还浏览器原生下载",
          "该站点触发防盗链或一次性链接校验，已无缝恢复浏览器继续下载。"
        );
        return;
      }

      await chrome.downloads.cancel(item.id).catch(() => {});
      await chrome.downloads.erase({ id: item.id }).catch(() => {});
      const hint = !useHandover
        ? "完成后直接落盘到下载目录"
        : maxBytes > 0
          ? "≤1GB 同步浏览器列表，>1GB 直接落盘"
          : "完成后同步到浏览器下载列表";
      notify("33Turbo 已接管高速下载", `${task.filename}（${hint}）`);
    } catch (err) {
      console.warn("[33Turbo] 接管失败，自动恢复浏览器下载:", err);
      await chrome.downloads.resume(item.id).catch(() => {});
    }
  });
}

if (typeof module !== "undefined" && module.exports) {
  module.exports = {
    isFreshActiveDownload,
    matchesDomain,
    isLocalhostUrl,
    sanitizeChromeFilename,
    isBlacklisted,
    isExcludedExtension,
    recordRequestMethod,
    recordRequestHeaders,
    getCapturedRequestContext,
    detectMediaKind,
    buildDisplayMediaList,
    parseTotalFromContentRange
  };
}
