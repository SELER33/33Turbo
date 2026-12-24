const NATIVE_HOST = "com.turbodl.host";
const nativeFallback = new Map();
async function resumeOriginal(id) {
  try {
    await chrome.downloads.resume(id);
    if (chrome.downloads.search) {
      const [item] = await chrome.downloads.search({ id });
      if (!item || item.paused || item.state === "interrupted") throw Error("paused");
    }
    notify("已交还浏览器", "请在浏览器下载列表查看进度。");
  } catch {
    notify("浏览器未能自动继续", "请从下载列表手动继续，或返回来源页重新获取链接。");
  }
}

async function removeProbe(port, id) {
  for (let attempt = 0; attempt < 2; attempt++) {
    try {
      const res = await authFetch(port, "/api/tasks/" + encodeURIComponent(id), {
        method: "DELETE", signal: globalThis.AbortSignal?.timeout(2500)
      });
      if (res.ok || res.status === 404) return true;
    } catch {}
  }
  notify("引擎清理未确认", "请检查扩展中的下载任务，避免重复下载。");
  return false;
}

async function recoverProbe(port,taskId,id) {
  // Retain the paused browser copy until the engine has stopped or completed.
  try {
    const path="/api/tasks/"+encodeURIComponent(taskId);
    const stopped=await authFetch(port,path+"/pause",{method:"POST",signal:AbortSignal.timeout(2000)});
    if(stopped.status===404) { await resumeOriginal(id); return; }
    if(stopped.ok) for(let round=0;round<8;round++){
      await new Promise(resolve=>setTimeout(resolve,150));
      const check=await authFetch(port,path,{signal:AbortSignal.timeout(1500)});
      if(check.status===404 || (check.ok && ["paused","cancelled","failed"].includes((await check.json()).status))){
        await resumeOriginal(id);return;
      }
    }
  } catch {}
  notify("请检查下载进度","浏览器已保留原任务。若扩展没有继续下载，请在浏览器下载列表点继续。");
}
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
let enginePort = 0;

const SETTINGS_VERSION = 5;

const DEFAULT_SETTINGS = {
  completion: true,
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
  if (/\.(pdf|docx?|xlsx?|pptx?|epub)$/i.test(lowPath)) return {kind:"doc",label:"文档",size:effectiveSize};
  if (effectiveSize >= 131072 && /\.(png|jpe?g|webp|avif)$/i.test(lowPath)) return {kind:"image",label:"图片",size:effectiveSize};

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
  function streamGroup(item) {
    try { return new URL(item.url).pathname.match(/^(.*)-1-\d+\.m4s$/i)?.[1]; }
    catch { return null; }
  }

  // Already-paired av-mp4 items (e.g. from Bilibili playinfo)
  const seenKeys = new Set();
  for (const item of rawItems) {
    if (item.kind === "av-mp4") {
      seenKeys.add(item.key);
      paired.push(item);
    }
  }

  // Auto-pair sniffed DASH video.m4s + best audio.m4s into one-click 有声 MP4!
  if (videos.length > 0 && audios.length) {
    for (const v of videos) {
      if (paired.some(item => item.url === v.url)) continue;
      const group = streamGroup(v);
      const matches = audios.filter(a => group ? streamGroup(a) === group : audios.length === 1)
        .sort((a,b) => (b.size || 0) - (a.size || 0));
      const bestAudio = matches[0];
      if (!bestAudio) { paired.push(v); continue; }
      const k = `paired:${v.key}`;
      if (seenKeys.has(k)) continue;
      seenKeys.add(k);
      paired.push({
        key: k,
        url: v.url,
        audioUrl: bestAudio.url,
        groupTitle: group,
        quality: v.quality,
        audioOptions: matches.map((a, i) => ({
          url: a.url, label: "音轨 " + (i + 1) + (a.size ? " · " + (a.size / 1048576).toFixed(1) + " MB" : "")
        })),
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
    if (item.kind === "image" || item.kind === "doc" || item.kind === "dash" || item.kind === "hls" || item.kind === "video" || item.kind === "audio") {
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
    chrome.action.setTitle?.({tabId,title:count ? "33Turbo · 本页 "+count+" 个资源" : "33Turbo"});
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
  return `http://127.0.0.1:${enginePort || port || 17890}`;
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

async function saveSessionToken(token, port) {
  enginePort = token ? Number(port) || 0 : 0;
  cachedSessionToken = token || "";
  try {
    if (chrome.storage && chrome.storage.session) {
      if (cachedSessionToken) {
        await chrome.storage.session.set({ engineSessionToken: cachedSessionToken, enginePort });
      } else {
        await chrome.storage.session.remove(["engineSessionToken","enginePort"]);
      }
    }
  } catch {}
}

async function getSessionToken(port, forceRefresh = false) {
  if (!forceRefresh) {
    if (cachedSessionToken) return cachedSessionToken;
    try {
      if (chrome.storage && chrome.storage.session) {
        const s = await chrome.storage.session.get(["engineSessionToken","enginePort"]);
        if (s && s.engineSessionToken) {
          enginePort = s.enginePort || 0;
          cachedSessionToken = s.engineSessionToken;
          return cachedSessionToken;
        }
      }
    } catch {}
  }
  try {
    const resp = await callNativeHost({ action: "token", port });
    if (resp && resp.token) {
      await saveSessionToken(resp.token, resp.port);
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
  let res = await doReq(token).catch(async err => {
    await getSessionToken(port, true);
    throw err;
  });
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

function newerVersion(candidate, current) {
  const stable = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/;
  if (!stable.test(candidate) || !stable.test(current)) return false;
  const parts = current.split(".").map(Number);
  const diff = candidate.split(".").map((n, i) => Number(n) - parts[i]);
  return diff.find(n => n !== 0) > 0;
}

async function checkUpdate(manual) {
  const { autoUpdate = true } = await chrome.storage.local.get("autoUpdate");
  if (!manual && !autoUpdate) return;
  const { port } = await getSettings();
  if (!await isEngineOnline(port)) return "请先启动引擎";
  const health = await (await authFetch(port, "/api/health")).json();
  const response = await fetch("https://api.github.com/repos/SELER33/33Turbo/releases/latest", {
    credentials: "omit", cache: "no-store", signal: AbortSignal.timeout(12000)
  });
  if (!response.ok) throw Error("无法检查 GitHub 发行版");
  const release = await response.json();
  const target = release.tag_name?.replace(/^v/, "");
  if (!newerVersion(target, health.version)) return "已是最新稳定版";
  if (newerVersion(target.split(".")[0] + ".0.0", chrome.runtime.getManifest().version))
    return "请先升级浏览器扩展";
  if (!["33Turbo.exe", "33Turbo.exe.sig"].every(name => release.assets?.some(a => a.name === name)))
    return "新版正在发布，等待签名";
  const result = await authFetch(port, "/api/update/" + target, { method: "POST" });
  if (result.status === 409) {
    chrome.alarms.create("turbo-retry", { delayInMinutes: 10 });
    return "任务进行中，已启用自动更新时将在 10 分钟后重试";
  }
  if (!result.ok) return "请下载最新版引擎并运行一次";
  return "正在验证新版，成功后将自动重启引擎";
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
        await saveSessionToken(resp.token, resp.port);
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
  task.reused = res.status === 200;
  startHandoverWatcher(port);
  return task;
}

// Wait briefly (<= 1.8s) to verify the engine's first packet succeeds before cancelling Chrome's download.
// If the site rejects the engine (e.g. WAF 403 / one-time token 410), returns "failed" so we can seamlessly resume Chrome!
async function verifyEngineTakeover(port, taskId, timeoutMs = 1800, initialBytes = 0) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    await new Promise((r) => setTimeout(r, 120));
    try {
      const res = await authFetch(port, `/api/tasks/${encodeURIComponent(taskId)}`, { signal: globalThis.AbortSignal?.timeout(Math.max(1, deadline - Date.now())) });
      if (!res.ok) return "failed";
      const t = await res.json();
      if (t.status === "queued") return "waiting";
      if (t.status === "failed" || t.status === "cancelled" || t.status === "paused") return "failed";
      if (
        t.downloaded > initialBytes ||
        t.status === "finished" ||
        t.status === "handover"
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

let lastNotice = "";
let lastNoticeAt = 0;
function notify(title, message) {
  if (lastNotice===title && Date.now()-lastNoticeAt<2200)return;
  lastNotice=title;lastNoticeAt=Date.now();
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

async function reconcileHandover(taskId, port) {
  const key = "delivery:" + taskId;
  const saved = await chrome.storage.session.get(key);
  const id = saved[key] ?? [...activeBrowserHandovers].find(([, info]) => info.taskId === taskId)?.[0];
  if (!Number.isInteger(id)) return false;
  const [item] = await chrome.downloads.search({ id });
  if (item?.state === "in_progress") {
    activeBrowserHandovers.set(id, { taskId, port });
    startedHandoverTaskIds.add(taskId);
    return true;
  }
  const complete = item?.state === "complete";
  const route = complete ? "handover-complete" : "handover-fallback";
  const res = await authFetch(port, "/api/tasks/" + encodeURIComponent(taskId) + "/" + route, {
    method: "POST", headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ browser_path: item?.filename || null })
  });
  if (res.ok || res.status === 404) {
    await chrome.storage.session.remove(key);
    activeBrowserHandovers.delete(id);
    startedHandoverTaskIds.delete(taskId);
  }
  return true;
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
      await chrome.storage.session.set({ ["delivery:" + task.id]: dlId }).catch(() => {});
      await reconcileHandover(task.id, port).catch(() => {});
    } else {
      throw new Error("未获得有效的浏览器下载 ID");
    }
  } catch (err) {
    console.warn("[33Turbo] 回传至浏览器下载列表失败，直接落盘兜底:");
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
    for (const [id, meta] of activeBrowserHandovers) {
      if (!tasks.some(t => t.id === meta.taskId && t.status === "handover")) {
        activeBrowserHandovers.delete(id);
        startedHandoverTaskIds.delete(meta.taskId);
        await chrome.storage.session.remove("delivery:" + meta.taskId);
      }
    }
    const {activeIds=[]}=await chrome.storage.session.get({activeIds:[]});
    const previous={activeIds};
    const completed=tasks.filter(t=>t.status==="finished" && previous.activeIds.includes(t.id));
    if(settings.completion && completed.length)notify("下载完成",completed.length===1?completed[0].filename:completed.length+" 个文件已保存");
    const live = tasks.filter(t=>["running","queued","handover"].includes(t.status));
    const ids=live.map(t=>t.id);
    if(ids.join()!==previous.activeIds.join())await chrome.storage.session.set({activeIds:ids});
    const total = live.reduce((n,t)=>n+(t.total_size||0),0);
    const done = live.reduce((n,t)=>n+(t.downloaded||0),0);
    const text = live.length ? (total && live.every(t=>t.total_size) ? Math.min(99,Math.floor(done*100/total))+"%" : "↓"+live.length)
      : tasks.some(t=>t.status==="failed") ? "!" : tasks.some(t=>t.status==="paused") ? "Ⅱ" : tasks.some(t=>t.status==="finished") ? "✓" : "";
    chrome.action?.setBadgeText({text});
    chrome.action?.setBadgeBackgroundColor({color:text==="!"?"#bc4242":"#137669"});
    let hasActiveOrHandover = false;
    for (const t of tasks) {
      if (t.status === "queued" || t.status === "running" || t.status === "handover") {
        hasActiveOrHandover = true;
      }
      if (t.status === "handover" && t.handover_pending) {
        if (!await reconcileHandover(t.id, port) && t.handover_token) await triggerBrowserHandover(t, port);
      }
    }
    if (!hasActiveOrHandover && activeBrowserHandovers.size === 0) {
      stopHandoverWatcher();
    }
    return hasActiveOrHandover;
  } catch {
    if (handoverPollTimer) clearInterval(handoverPollTimer);
    handoverPollTimer = null;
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
    chrome.alarms.get("turbo-update").then(alarm => {
      if (!alarm) chrome.alarms.create("turbo-update", { delayInMinutes: 2, periodInMinutes: 360 });
    });
    chrome.alarms.onAlarm.addListener((alarm) => {
      if (alarm.name === "turbo-update" || alarm.name === "turbo-retry") checkUpdate(false).catch(() => {});
      if (alarm.name === HANDOVER_ALARM) {
        checkPendingHandovers();
      }
    });
  }

  chrome.downloads.onChanged.addListener(async (delta) => {
    if (!delta.state || delta.state.current === "in_progress") return;
    if (delta.state.current === "complete" && !activeBrowserHandovers.has(delta.id)) {
      const [item] = await chrome.downloads.search({ id: delta.id }).catch(() => []);
      if (item?.byExtensionId === chrome.runtime.id &&
          item.url === "https://github.com/SELER33/33Turbo/releases/latest/download/33Turbo.exe") {
        await chrome.storage.local.set({ engineObtained: true });
        return;
      }
    }
    const meta = activeBrowserHandovers.get(delta.id);
    if (meta) await reconcileHandover(meta.taskId, meta.port).catch(() => {});
  });

  chrome.runtime.onMessage.addListener((msg, _sender, sendResponse) => {
    if (!msg || !msg.type) return false;
    (async () => {
      const settings = await getSettings();
      const port = Number(msg.port) || settings.port;
      if (msg.type === "REPAIR_HOST") {
        if (_sender.url !== chrome.runtime.getURL("popup.html")) throw Error("请从扩展面板修复");
        const resp = await callNativeHost({ action: "repair", port });
        await saveSessionToken(resp.token || "", resp.port);
        sendResponse({ ok: true, resp });
      } else if (msg.type === "CHECK_UPDATE") {
        if (_sender.url !== chrome.runtime.getURL("popup.html")) throw Error("请从扩展面板更新");
        sendResponse({ ok: true, message: await checkUpdate(true) });
      } else if (msg.type === "START_ENGINE") {
        const resp = await callNativeHost({ action: "start", port });
        if (resp && resp.token) {
          await saveSessionToken(resp.token, resp.port);
        }
        sendResponse({ ok: true, resp });
      } else if (msg.type === "GET_TOKEN") {
        const token = await getSessionToken(port, !!msg.force);
        sendResponse({ ok: true, token, port: enginePort });
      } else if (msg.type === "STOP_ENGINE") {
        try {
          const r = await authFetch(port, "/api/shutdown", { method: "POST" });
          if (r.status === 409) {
            sendResponse({ ok:false, error:"共享引擎正忙，请先完成或暂停下载并停止测速" });
            return;
          }
          if (!r.ok) throw Error("停止失败");
          stopHandoverWatcher();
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
          origin: /^https?:\/\//.test(msg.referer) ? new URL(msg.referer).origin : null,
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
          url: await chooseMediaSource(msg.url, msg.backups),
          originalUrl: msg.url,
          audioUrl: await chooseMediaSource(msg.audioUrl || null, msg.audioBackups),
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
          if (verdict !== "ok") {
            if (!task.reused && !await removeProbe(port, task.id)) {
              const outcome=await verifyEngineTakeover(port,task.id,1500);
              if(outcome==="ok"||outcome==="waiting"){sendResponse({ok:true,handled:true,taskId:task.id});return;}
              nativeFallback.set(url,Date.now()+5000);
              sendResponse({ok:true,handled:false});return;
            }
            nativeFallback.set(url, Date.now() + 5000);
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
    for (const [url, expiry] of nativeFallback) {
      if (expiry < Date.now()) nativeFallback.delete(url);
      else if (url === targetUrl || url === item.url) {
        nativeFallback.delete(url);
        return;
      }
    }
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
    const source = item.referrer || reqCtx.referer;
    if (pendingRefresh && !reqCtx.isPost && (!pendingRefresh.origin ||
        (source && URL.canParse(source) && pendingRefresh.origin === new URL(source).origin))) {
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
        const refreshPort = pendingRefresh.port || settings.port;
        const verdict = await verifyEngineTakeover(refreshPort, resumed.id, 1800, resumed.downloaded || 0);
        if (verdict !== "ok") {
          await authFetch(refreshPort, "/api/tasks/" + encodeURIComponent(resumed.id) + "/pause", { method: "POST" });
          notify("换链未确认", "浏览器继续下载，原任务保留。");
          return;
        }
        await chrome.downloads.cancel(item.id);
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
    if (reqCtx.isPost || (item.canResume === false && item.bytesReceived > 0)) {
      // POST form downloads cannot be replayed safely as GET; let Chrome finish natively without error.
      return;
    }

    // 探测到任何新下载时，直接自动静默启动下载引擎
    let online = await isEngineOnline(settings.port);
    if (!online && settings.autoStartOnDownload) {
      try {
        online = await ensureEngineRunning(settings.port);
      } catch (err) {
        console.warn("[33Turbo] 自动拉起引擎失败，回退浏览器下载:");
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
    try { await chrome.downloads.pause(item.id); } catch { return; }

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
      if (verdict !== "ok") {
        if (!task.reused && !await removeProbe(settings.port, task.id)) {
          await recoverProbe(settings.port,task.id,item.id); return;
        }
        await resumeOriginal(item.id);
        return;
      }

      try {
        await chrome.downloads.cancel(item.id);
      } catch {
        if (!task.reused && !await removeProbe(settings.port, task.id)) {
          await recoverProbe(settings.port,task.id,item.id); return;
        }
        await resumeOriginal(item.id);
        return;
      }
      await chrome.downloads.erase({ id: item.id }).catch(() => {});
      const hint = !useHandover
        ? "完成后直接落盘到下载目录"
        : maxBytes > 0
          ? "≤1GB 同步浏览器列表，>1GB 直接落盘"
          : "完成后同步到浏览器下载列表";
      notify("33Turbo 已接管高速下载", `${task.filename}（${hint}）`);
    } catch (err) {
      console.warn("[33Turbo] 接管失败，自动恢复浏览器下载:");
      await resumeOriginal(item.id);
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

// Only race site-provided HTTPS CDN alternatives. Never forward cookies or follow redirects.
async function chooseMediaSource(primary, backups) {
  if (!Array.isArray(backups) || !backups.length) return primary;
  const allowed = raw => {
    try {
      const u = new URL(raw);
      return u.protocol === "https:" && !u.username && !u.password && !u.port &&
        /(^|\.)bilivideo\.(com|cn)$/i.test(u.hostname);
    } catch { return false; }
  };
  if (!allowed(primary)) return primary;
  const urls = [...new Set([primary, ...backups.filter(allowed)])].slice(0, 4);
  if (urls.length < 2) return primary;
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 3000);
  try {
    return await Promise.any(urls.map(async url => {
      const r = await fetch(url, { headers: { Range: "bytes=0-1023" }, credentials: "omit",
        redirect: "error", signal: controller.signal, cache: "no-store" });
      if (![200, 206].includes(r.status) || /text\/|json/i.test(r.headers.get("content-type") || "") ||
          !(await r.body.getReader().read()).value?.length) throw Error("unavailable");
      return url;
    }));
  } catch { return primary; }
  finally { clearTimeout(timer); controller.abort(); }
}
