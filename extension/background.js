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

const SETTINGS_VERSION = 6;

const DEFAULT_SETTINGS = {
  completion: true,
  settingsVersion: SETTINGS_VERSION,
  enabled: true,
  autoStartOnDownload: true,
  preClickIntercept: true,
  syncToBrowserDownloads: false,
  browserFallback: true,
  smallFilesInBrowser: false,
  directWriteOver1GB: true,
  port: 17890,
  interceptMode: "all",
  domains: [
    "github.com",
    "githubusercontent.com",
    "release-assets.githubusercontent.com",
    "objects.githubusercontent.com",
    "github-releases.githubusercontent.com"
  ],
  blacklistDomains: [],
  excludeExtensions: [".torrent", ".html", ".htm", ".m3u8"],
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
const MEDIA_STORAGE_KEY = "turbodlTabMediaV2";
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
      let budget = 1800000;
      const recent = [...tabMediaMap.entries()].reverse();
      for (const [tid, bucket] of recent) {
        if (bucket.size > 0) {
          // No image bytes or request headers in the session snapshot.
          const snapshot=[];
          for (const {cover,extraHeaders,...item} of [...bucket.values()].reverse()) {
            const bytes=JSON.stringify(item).length;
            if (bytes > budget) continue;
            budget-=bytes;
            snapshot.push(item);
          }
          if (snapshot.length) obj[String(tid)]=snapshot.reverse();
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
  if (!/^https?:$/.test(u.protocol) || u.username || u.password ||
      /^(?:text\/html|application\/(?:json|xhtml\+xml)|text\/javascript)$/.test(ct)) return null;
  if (/\.(pdf|docx?|xlsx?|pptx?|epub)$/i.test(lowPath)) return {kind:"doc",label:"文档",size:effectiveSize};
  if (effectiveSize >= 131072 && /\.(png|jpe?g|webp|avif)$/i.test(lowPath)) return {kind:"image",label:"图片",size:effectiveSize};

  // HLS playlist (.m3u8 / mpegurl)
  if (
    /\.m3u8?$/.test(lowPath) || /^(?:audio|application)\/(?:x-)?mpegurl$/.test(ct) ||
    ct === "application/vnd.apple.mpegurl"
  ) {
    return { kind: "hls", label: "HLS", size: 0 };
  }

  // MPEG-DASH manifest (.mpd / application/dash+xml)
  if (lowPath.endsWith(".mpd") || ct === "application/dash+xml") {
    return { kind: "dash", label: "DASH", size: 0 };
  }

  // Bilibili / DASH full-track .m4s (separated video & audio streams fetched via Range requests)
  if (lowPath.endsWith(".m4s")) {
    const isBiliHost = /(?:^|\.)(?:bilivideo\.(?:cn|com)|hdslb\.com)$/.test(host) || /-1-\d+\.m4s$/i.test(lowPath);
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
    /\.(?:mp4|ogv|m4v|3gp|avi)$/.test(lowPath) ||
    lowPath.endsWith(".webm") ||
    lowPath.endsWith(".flv") ||
    lowPath.endsWith(".mkv") ||
    lowPath.endsWith(".mov")
  ) {
    return { kind:"video", label:"视频", size:effectiveSize, noise:effectiveSize > 0 && effectiveSize < 128*1024 };
  }

  // Direct audio streams
  if (
    ct.startsWith("audio/") ||
    /\.(?:mp3|aac|opus|oga)$/.test(lowPath) ||
    lowPath.endsWith(".m4a") ||
    lowPath.endsWith(".flac") ||
    lowPath.endsWith(".ogg") ||
    lowPath.endsWith(".wav")
  ) {
    return { kind:"audio", label:"音频", size:effectiveSize, noise:effectiveSize > 0 && effectiveSize < 64*1024 };
  }

  return null;
}

function buildDisplayMediaList(rawItems) {
  const paired = [];
  const videos = rawItems.filter((x) => x.kind === "dash-video");
  const audios = rawItems.filter((x) => x.kind === "dash-audio");
  function streamGroup(item) {
    try {
      const u = new URL(item.url);
      const path = u.pathname.match(/^(.*)-1-\d+\.m4s$/i)?.[1];
      const site = /(^|\.)bilivideo\.(cn|com)$/i.test(u.hostname) ? "bilivideo" : u.origin;
      return path && JSON.stringify([site,item.frame,item.referer,path]);
    }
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
  const matched = new Set(paired.flatMap(m=>[m.audioUrl,...(m.audioOptions || []).map(a=>a.url)]));
  if (videos.length > 0 && audios.length) {
    for (const v of videos) {
      if (paired.some(item => item.url === v.url)) continue;
      const group = streamGroup(v);
      const matches = audios.filter(a => group && streamGroup(a) === group &&
        (!a.duration || !v.duration || Math.abs(a.duration-v.duration)<2))
        .sort((a,b) => (b.size || 0) - (a.size || 0));
      const bestAudio = matches[0];
      if (!bestAudio) { paired.push(v); continue; }
      for (const a of matches) matched.add(a.url);
      const k = `paired:${v.key}`;
      if (seenKeys.has(k)) continue;
      seenKeys.add(k);
      paired.push({
        ...v, key:k, audio:"yes",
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
        referer: v.referer || bestAudio.referer || null,
        extraHeaders: v.extraHeaders || {},
        ts: Math.max(v.ts || 0, bestAudio.ts || 0)
      });
    }
  } else {
    // If only video or only audio arrived so far, still show it so user sees detection works
    for (const v of videos) paired.push(v);
  }
  for (const a of audios) if (!matched.has(a.url)) paired.push(a);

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
    chrome.action.setTitle?.({tabId,title:count ? "33Turbo · 本页 "+count+" 个资源" : "33Turbo"})?.catch(()=>{});
  } catch {}
}

// A URL is the identity until a site explicitly identifies renditions of the same asset.
// Signed query parameters are not interchangeable with episode or track identifiers.
const tabSites = new Map();
const rejectedMedia = new Map();
const probeCandidates = new Map();
const dirtyTabs = new Set();
const mediaCapacity = typeof navigator !== "undefined" && navigator.deviceMemory <= 4 ? 64 : 128;
let mediaExcluded = [];
let notifyTimer;
const mediaViews = new Map();
const mediaReady = typeof chrome !== "undefined" && chrome.storage?.local
  ? chrome.storage.local.get({mediaExcluded:[]}).then(r=>{ mediaExcluded = r.mediaExcluded || []; })
  : Promise.resolve();

function changedMedia(tabId) {
  dirtyTabs.add(tabId);
  if (notifyTimer) return;
  notifyTimer = setTimeout(()=>{
    notifyTimer = null;
    for (const id of dirtyTabs) {
      updateTabMediaBadge(id);
      for (const port of mediaViews.get(id) || []) {
        try { port.postMessage({tabId:id}); } catch {}
      }
    }
    dirtyTabs.clear();
    schedulePersistTabMedia();
  },220);
}
function resetMedia(id, forgetSite = false) {
  const hadEntries=tabMediaMap.delete(id);
  rejectedMedia.delete(id);
  probeCandidates.delete(id);
  if (forgetSite) tabSites.delete(id);
  if (hadEntries) changedMedia(id);
}
function siteChanged(id, page, fresh = false) {
  const prev = tabSites.get(id);
  tabSites.set(id,page);
  if (fresh || (prev && page !== prev)) resetMedia(id);
}
function excludedMedia(id, page) {
  if (!mediaExcluded.length) return false;
  return [tabSites.get(id),page].some(s=>{
    try { return mediaExcluded.includes(new URL(s).hostname); } catch { return false; }
  });
}
function normalizeSource(url) {
  try {
    if (!url || url.length > 8192) return "";
    const u = new URL(url);
    if (!/^https?:$/.test(u.protocol) || u.username || u.password || isLocalhostUrl(url)) return "";
    u.hash = "";
    return u.href;
  } catch { return ""; }
}
function mediaDedupKey(raw, kind) {
  const u = new URL(raw);
  if (["dash-video","dash-audio","av-mp4"].includes(kind) && /-1-\d+\.m4s$/i.test(u.pathname)
      && /(^|\.)bilivideo\.(com|cn)$/i.test(u.hostname)) return "bili:" + u.pathname;
  return raw;
}
function storeMedia(id, item) {
  const bucket = tabMediaMap.get(id) || new Map();
  const key = mediaDedupKey(item.url, item.kind);
  const old = bucket.get(key);
  if (old?.kind === "av-mp4" && item.kind !== "av-mp4") {
    // Preserve the richer playlist, including the matching audio URL.
    if (!item.player) return;
    item = {...old, active:item.active, cover:item.cover || old.cover, player:true};
  }
  if (old?.network && !item.network && item.kind !== "av-mp4") {
    item.kind = old.kind;
    item.label = old.label;
    item.declaredOnly = false;
  }
  if (old && old.url !== item.url) bucket.delete(key);
  const prev = bucket.get(key);
  const row = {...prev,...item,key,ts:Date.now()};
  if (prev?.network && !item.network && prev.referer) row.referer=prev.referer;
  row.size = Math.max(prev?.size || 0,item.size || 0);
  for (const prop of ["quality","title","width","height","duration","fps","codecs","cover","audio","referer"]) {
    if (!row[prop] && prev?.[prop]) row[prop]=prev[prop];
  }
  if (item.active) {
    for (const m of bucket.values()) if (m.frame === row.frame && m.url !== row.url) m.active=false;
  }
  bucket.delete(key);
  bucket.set(key,row);
  tabMediaMap.delete(id);
  tabMediaMap.set(id,bucket);
  // Prefer playing media, manifests and complete tracks over images and short clips.
  if (bucket.size > mediaCapacity) {
    const rank = m => m.active ? 5 : m.player ? 4 : /^(hls|dash|av-mp4)$/.test(m.kind) ? 3 :
      m.noise ? 0 : /^(doc|image)$/.test(m.kind) ? 1 : 2;
    let victim;
    for (const m of bucket.values()) if (!victim || rank(m)<rank(victim)) victim=m;
    bucket.delete(victim.key);
  }
  changedMedia(id);
}
function rememberBounded(index,id,key,data) {
  const rows = index.get(id) || new Map();
  rows.delete(key);
  rows.set(key,data);
  if (rows.size>64) rows.delete(rows.keys().next().value);
  index.set(id,rows);
}
function wasRejected(id,url) {
  return (rejectedMedia.get(id)?.get(url) || 0)>Date.now()-120000;
}
function isFragment(url) {
  return /(?:^|\/)(?:chunk|frag(?:ment)?|seg(?:ment)?|init|part)[-_.]?\d*[^/]*\.(?:mp4|aac|ts|m4s|cmfv|cmfa)$/i.test(new URL(url).pathname);
}
function recordDetectedMedia(tabId, raw, contentType, contentLength, totalRangeSize = 0, meta = {}) {
  const url = normalizeSource(raw);
  if (!url || tabId<0 || excludedMedia(tabId,meta.page)) return;
  if (meta.type==="image" && /\/favicon(?:\.ico)?$/i.test(new URL(url).pathname)) return;
  const ct = String(contentType || "").toLowerCase().split(";")[0].trim();
  if (meta.status===204 || meta.status >= 400 || /^(text\/html|application\/(?:xhtml\+xml|json)|text\/javascript)$/.test(ct)) {
    if (meta.status===204 || meta.status >= 400 || /\.(m3u8?|mpd|mp4|m4s|webm|mov|mp3|m4a)(\?|$)/i.test(url) || meta.type==="media" || tabMediaMap.get(tabId)?.has(url)) {
      rememberBounded(rejectedMedia,tabId,url,Date.now());
      for (const [key,m] of tabMediaMap.get(tabId) || []) if (m.url===url) {
        tabMediaMap.get(tabId).delete(key); changedMedia(tabId);
      }
      probeCandidates.get(tabId)?.delete(url);
    }
    return;
  }
  rejectedMedia.get(tabId)?.delete(url);
  const size = totalRangeSize || contentLength || 0;
  let detected = detectMediaKind(url,ct,contentLength,totalRangeSize);
  if (!detected && meta.disposition) {
    const match = meta.disposition.match(/filename\*?=(?:UTF-8'')?["']?([^;"']+)/i);
    if (match) detected=detectMediaKind("https://file.invalid/"+encodeURIComponent(match[1]),ct,contentLength,totalRangeSize);
  }
  if (!detected && (!ct || /octet-stream|plain|xml/.test(ct)) && ["media","xmlhttprequest"].includes(meta.type)
      && !/\.(ts|m4s|cmfv|cmfa|m4f)$/i.test(new URL(url).pathname)
      && (meta.type==="media" || /(?:manifest|playlist|master|m3u8|playback|stream|video|audio|dash|hls)/i.test(url))) {
    rememberBounded(probeCandidates,tabId,url,{...meta,size});
  }
  if (!detected) return;
  const context = getCapturedRequestContext(url,null,tabId);
  if (context.isPost) return;
  const stream = detected.kind==="hls" || detected.kind==="dash";
  storeMedia(tabId,{
    url,...detected,size:stream ? 0 : detected.size,contentType:ct,network:true,declaredOnly:false,frame:meta.frame || 0,
    filename:inferMediaName(url,detected.kind),referer:context.referer || meta.page || null,
    extraHeaders:context.extraHeaders,noise:isFragment(url) || !!detected.noise
  });
}

function playerReport(msg,sender) {
  const id=sender.tab?.id;
  const frame=sender.frameId || 0;
  if (!Number.isInteger(id) || id<0 || !sender.tab.url || excludedMedia(id,sender.tab.url)) return;
  if (frame===0 && msg.page && msg.page!==sender.tab.url) return;
  if (!tabSites.has(id)) tabSites.set(id,sender.tab.url);
  const page = sender.url || sender.tab.url;
  const bili = matchesDomain(page,["bilibili.com"]);
  for (const raw of (Array.isArray(msg.items) ? msg.items : []).slice(0,96)) {
    const url=normalizeSource(raw?.url);
    if (!url || wasRejected(id,url) || getCapturedRequestContext(url,null,id).isPost) continue;
    const paired = bili && raw.kind==="av-mp4" && normalizeSource(raw.audioUrl);
    const detected = detectMediaKind(url,raw.type,raw.size || 0);
    const kind = paired ? "av-mp4" : detected?.kind || (["audio","video"].includes(raw.kind) ? raw.kind : "");
    if (!kind || (!detected && /\.(?:m4s|ts|cmfa|cmfv)$/i.test(new URL(url).pathname) && !paired)) continue;
    const meta = {url,kind,frame,referer:page,filename:inferMediaName(url,kind),
      declaredOnly:true,
      label:detected?.label || (kind==="audio"?"音频":"视频"),
      title:raw.title,quality:raw.quality,duration:raw.duration,width:raw.width,height:raw.height,
      cover:raw.cover,audio:raw.audio,noise:isFragment(url),fps:raw.fps,sampledFps:!!raw.fps && raw.player};
    if (raw.player) Object.assign(meta,{player:true,active:raw.active});
    if (paired) {
      Object.assign(meta,{audioUrl:paired,groupTitle:raw.groupTitle,filename:raw.filename,label:raw.label,
        audioOptions:raw.audioOptions?.filter(a=>normalizeSource(a.url)).slice(0,32),size:raw.size,
        extraHeaders:{origin:new URL(page).origin},bandwidth:raw.bandwidth,codecs:raw.codecs,
        backups:raw.backups,fps:raw.fps});
    }
    storeMedia(id,meta);
  }
  if (!msg.blob) return;
  const rows=[...(tabMediaMap.get(id)?.values() || [])].filter(m=>m.frame===frame && !m.noise);
  const manifests=rows.filter(m=>["hls","dash"].includes(m.kind));
  const candidates=manifests.length ? manifests : rows.filter(m=>["video","av-mp4","dash-video"].includes(m.kind));
  // Blob URLs are local to the player. Never manufacture a downloadable URL or guess between videos.
  if (candidates.length===1) {
    const m=candidates[0], b=msg.blob;
    storeMedia(id,{...m,player:true,active:b.active,title:m.title||b.title,duration:b.duration,
      width:b.width,height:b.height,cover:b.cover,audio:b.audio||m.audio,fps:b.fps,sampledFps:!!b.fps});
  }
}

function sniffPrefix(bytes) {
  const s = new TextDecoder().decode(bytes.subarray(0,2048)).trimStart();
  if (/^#EXTM3U(?:\s|$)/.test(s)) return "application/vnd.apple.mpegurl";
  if (/^(?:<\?xml[^>]*>\s*)?(?:<!--[\s\S]*?-->\s*)*<MPD[\s>]/i.test(s)) return "application/dash+xml";
  if (String.fromCharCode(...bytes.slice(4,8))==="ftyp") return "video/mp4";
  if (s.startsWith("ID3")) return "audio/mpeg";
  if (s.startsWith("fLaC")) return "audio/flac";
  if (bytes[0]===26 && bytes[1]===69 && bytes[2]===223 && bytes[3]===163) return "video/webm";
  return "";
}
const probing = new Set();
async function deepProbe(id) {
  if (probing.has(id)) return;
  const site=tabSites.get(id);
  if (!site || excludedMedia(id)) return;
  probing.add(id);
  try {
    let remaining=4;
    for (const [url,meta] of [...(probeCandidates.get(id) || [])].reverse()) {
      if (site!==tabSites.get(id) || excludedMedia(id) || remaining<=0) break;
      const u=new URL(url);
      // Only recheck a small number of previously successful, same-origin GETs.
      if (u.origin!==new URL(site).origin || u.protocol!=="https:" || u.search || u.port ||
          !/^[a-z0-9.-]+\.[a-z]{2,}$/i.test(u.hostname) || /\.(?:lan|local|localhost|internal)$/i.test(u.hostname) ||
          !meta.get || meta.time<Date.now()-120000 || wasRejected(id,url)) continue;
      remaining--;
      const controller=new AbortController();
      const timer=setTimeout(()=>controller.abort(),1500);
      try {
        const res=await fetch(url,{signal:controller.signal,headers:{Range:"bytes=0-2047"},
          credentials:"omit",redirect:"error",referrerPolicy:"no-referrer"});
        if (![200,206].includes(res.status) || !res.body) continue;
        const read=res.body.getReader();
        const bytes=new Uint8Array(2048);
        let n=0;
        while (n<bytes.length) {
          const {value,done}=await read.read();
          if (done) break;
          const part=value.subarray(0,bytes.length-n);
          bytes.set(part,n); n+=part.length;
        }
        await read.cancel().catch(()=>{});
        const type=sniffPrefix(bytes.subarray(0,n));
        if (type && site===tabSites.get(id)) {
          recordDetectedMedia(id,url,type,meta.size,0,meta);
          probeCandidates.get(id)?.delete(url);
        }
      } catch {} finally { clearTimeout(timer); controller.abort(); }
    }
  } finally { probing.delete(id); }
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

function recordRequestMethod(url, method, tabId) {
  if (!url || isLocalhostUrl(url)) return;
  const now = Date.now();
  recentRequestMeta.set(url, {method:(method || "GET").toUpperCase(), tabId, extraHeaders:{}, referer:null, ts:now});
  if (recentRequestMeta.size > 320) pruneRecentRequests(now);
}

function recordRequestHeaders(url, requestHeaders, tabId) {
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
  prev.tabId = tabId;
  prev.ts = now;
  recentRequestMeta.set(url, prev);
  if (recentRequestMeta.size > 320) pruneRecentRequests(now);
}

function getCapturedRequestContext(url, fallbackUrl, tabId) {
  const now = Date.now();
  const fresh = key => {
    const hit = recentRequestMeta.get(key);
    return hit && now-hit.ts <= 30000 && (tabId==null || hit.tabId===tabId) ? hit : null;
  };
  const hit = fresh(url), original = fallbackUrl && fresh(fallbackUrl);
  // Do not replay a form submission or borrow credentials from a redirect's origin.
  return {
    isPost: [hit,original].some(r=>r && r.method !== "GET" && r.method !== "HEAD"),
    extraHeaders: hit?.extraHeaders || {},
    referer: hit?.referer || null,
    size: hit?.size || 0,
    attachment: !!hit?.attachment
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
    const timer = setTimeout(()=>reject(Error("连接本机下载服务超时")),12000);
    chrome.runtime.sendNativeMessage(NATIVE_HOST, payload, (response) => {
      clearTimeout(timer);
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
  manifestKind,
  filename,
  referer,
  extraHeaders,
  threads,
  port,
  browserHandover,
  handoverMaxBytes
}) {
  const cookie = await buildCookieHeader(url);
  const res = await submitTask(port, "/api/tasks", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({
      url,
      original_url: originalUrl && originalUrl !== url ? originalUrl : null,
      audio_url: audioUrl || null,
      variant_id: variantId || null,
      manifest_kind: manifestKind || null,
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
  const task = await res.json().catch(uncertainSubmission);
  task.reused = res.status === 200;
  startHandoverWatcher(port);
  return task;
}

// Store only aggregate reason counts. Never persist request URLs, names or headers here.
let statsWrite = Promise.resolve();
function countTakeover(reason) {
  if (!chrome.storage?.local?.set) return;
  statsWrite = statsWrite.then(async () => {
    const {takeoverCounts = {}} = await chrome.storage.local.get("takeoverCounts");
    takeoverCounts[reason] = (Number(takeoverCounts[reason]) || 0) + 1;
    await chrome.storage.local.set({takeoverCounts});
  }).catch(()=>{});
}

function uncertainSubmission() {
  throw Object.assign(Error("暂时无法确认任务状态，请先查看任务列表。"),{uncertain:true});
}
async function submitTask(port,route,opts) {
  const timeout = route.endsWith("/replace-url") ? 90000 : 15000;
  return authFetch(port,route,{...opts,signal:globalThis.AbortSignal?.timeout(timeout)}).catch(uncertainSubmission);
}
const delayProbe = ms => new Promise(resolve=>setTimeout(resolve,ms));
async function readyForDownload(settings) {
  const port = settings.port;
  if (await isEngineOnline(port)) return true;
  if (!settings.autoStartOnDownload) return false;
  if (await ensureEngineRunning(port).catch(()=>false)) return true;
  for (const ms of [250,600,1100]) {
    await delayProbe(ms);
    if (await isEngineOnline(port)) return true;
  }
  return false;
}

// Keep the original paused while first-byte, protocol and server retries are in flight.
// Only a verified queue write can substitute for received payload bytes.
async function verifyEngineTakeover(port, taskId, timeoutMs = 10000, initialBytes = 0) {
  const path = "/api/tasks/"+encodeURIComponent(taskId);
  const start = Date.now();
  let deadline = start + timeoutMs, failures = 0, polls = 0;
  while (Date.now() < deadline) {
    await delayProbe(++polls <= 4 ? 120 : 400);
    try {
      const res = await authFetch(port,path,{signal:globalThis.AbortSignal?.timeout(2400)});
      if (!res.ok) throw Error("status unavailable");
      const t = await res.json();
      if (t.status === "finished" || t.status === "handover") return "ok";
      if (t.status === "paused" || t.status === "cancelled") return "stopped";
      if (t.status === "failed") return t.resumable || t.downloaded>initialBytes ? "partial" : "failed";
      if (t.downloaded > initialBytes) return "ok";
      if (t.status === "queued" || t.retry_seconds > 0) {
        const saved = await authFetch(port,path+"/confirm-queue",{method:"POST",signal:globalThis.AbortSignal?.timeout(2500)});
        if (saved.ok && (await saved.json()).saved === true) return "saved";
        deadline = Math.max(deadline,start+25000);
      }
      failures = 0;
    } catch {
      if (++failures >= 4) return "unknown";
    }
  }
  return "timeout";
}

function accepted(verdict) { return verdict==="ok" || verdict==="saved"; }

// A first byte may arrive between the last poll and the timeout. Pause first
// and wait for the final byte count before removing any unconfirmed new job.
async function settleTimeout(port,id) {
  const path = "/api/tasks/"+encodeURIComponent(id);
  const request = (suffix="",method="GET") => authFetch(port,path+suffix,{
    method, signal:globalThis.AbortSignal?.timeout(2000)
  });
  try {
    const stopped = await request("/pause","POST");
    for(let n=0;n<10;n++){
      await delayProbe(180);
      const res = await request();
      if(!res.ok) return "unknown";
      const t = await res.json();
      if(t.status==="finished" || t.status==="handover") return "ok";
      if(t.status==="failed") return t.downloaded || t.resumable ? "partial" : "timeout";
      if(t.status==="paused" && stopped.ok){
        if(!t.downloaded && !t.resumable) return "timeout";
        if(t.downloaded>0 && (await request("/resume","POST")).ok) return "ok";
        return "partial";
      }
    }
  } catch {}
  return "unknown";
}

function rememberNative(url) {
  if (nativeFallback.size >= 100) nativeFallback.delete(nativeFallback.keys().next().value);
  nativeFallback.set(url,Date.now()+30000);
}

async function handleDirectClick(msg, sender, settings) {
  const url = typeof msg.url==="string" ? msg.url.trim() : "";
  const tabId=sender?.tab?.id;
  const pass = {ok:true,handled:false};
  if (!Number.isInteger(tabId) || tabId<0 || !/^https?:\/\//i.test(url) || !settings.enabled ||
      !settings.preClickIntercept || settings.smallFilesInBrowser || isLocalhostUrl(url) ||
      isBlacklisted(url,sender.url,settings.blacklistDomains) ||
      isExcludedExtension(url,msg.filename,settings.excludeExtensions) ||
      (settings.interceptMode==="domains" && !matchesDomain(url,settings.domains))) return pass;
  // URL replacement must see the actual redirected response, never create a new job here.
  if (await getPendingUrlRefresh()) return pass;
  const ctx = getCapturedRequestContext(url,null,tabId);
  if (ctx.isPost) return pass;
  const keep = {ok:true,handled:true};
  const fallback = reason => {
    countTakeover(reason);
    if (!settings.browserFallback) {
      notify("下载还没开始","请检查下载服务，或在扩展设置中允许浏览器继续下载。");
      return keep;
    }
    rememberNative(url);
    return pass;
  };
  if (!await readyForDownload(settings)) return fallback("offline");
  let task;
  try {
    task = await dispatchToEngine({
      url, originalUrl:url, filename:msg.filename || null, referer:sender.url || null,
      extraHeaders:ctx.extraHeaders, threads:settings.threads,port:settings.port,
      browserHandover:settings.syncToBrowserDownloads===true,
      handoverMaxBytes:settings.directWriteOver1GB!==false ? ONE_GIB : 0
    });
  } catch (err) {
    if (err.uncertain) {
      notify("正在确认下载","请先查看扩展任务列表，避免重复下载。");
      countTakeover("unknown");return keep;
    }
    return fallback("rejected");
  }
  let verdict = await verifyEngineTakeover(settings.port,task.id);
  if (verdict==="timeout" && !task.reused && settings.browserFallback) verdict=await settleTimeout(settings.port,task.id);
  if (accepted(verdict) || task.reused || verdict==="stopped") {
    countTakeover(task.reused?"reused":verdict);
    if (verdict!=="stopped") notify(task.reused?"已在任务列表中":"33Turbo 已接管下载",task.filename || "请在扩展中查看进度。");
    return {...keep,taskId:task.id};
  }
  if (!settings.browserFallback || verdict==="unknown" || verdict==="partial" || !await removeProbe(settings.port,task.id)) {
    countTakeover(verdict);
    notify("请查看扩展里的任务","下载未确认，已保留任务。请在扩展中查看进度或重试。");
    return keep;
  }
  return fallback(verdict);
}

async function replaceTaskUrlInEngine({ taskId, url, originalUrl, referer, extraHeaders, port }) {
  const cookie = await buildCookieHeader(url);
  const res = await submitTask(port, `/api/tasks/${encodeURIComponent(taskId)}/replace-url`, {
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
  const task = await res.json().catch(uncertainSubmission);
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
          siteChanged(details.tabId,details.url,true);
        }
        recordRequestMethod(details.url, details.method, details.tabId);
      },
      { urls: ["http://*/*", "https://*/*"] }
    );
    try {
      chrome.webRequest.onBeforeSendHeaders.addListener(
        (details) => {
          recordRequestHeaders(details.url, details.requestHeaders, details.tabId);
        },
        { urls: ["http://*/*", "https://*/*"] },
        ["requestHeaders", "extraHeaders"]
      );
    } catch {
      chrome.webRequest.onBeforeSendHeaders.addListener(
        (details) => {
          recordRequestHeaders(details.url, details.requestHeaders, details.tabId);
        },
        { urls: ["http://*/*", "https://*/*"] },
        ["requestHeaders"]
      );
    }
    chrome.webRequest.onHeadersReceived.addListener(
      (details) => {
        if (!details.responseHeaders) return;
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
        if (details.method !== "GET" || (details.statusCode>=300 && details.statusCode<400 && details.statusCode!==304)) return;
        const disposition = details.responseHeaders.find(h=>h.name?.toLowerCase()==="content-disposition")?.value;
        const request = recentRequestMeta.get(details.url);
        if (request && request.tabId === details.tabId && [200,206].includes(details.statusCode)) {
          request.size = crTotal || (details.statusCode === 200 ? cl : 0);
          request.attachment = /^\s*attachment\b/i.test(disposition || "");
        }
        if (details.tabId < 0) return;
        const id = details.tabId;
        const meta = {frame:details.frameId,type:details.type,status:details.statusCode,
          page:details.initiator,disposition,get:true,time:Date.now()};
        const page=tabSites.get(id);
        Promise.all([hydrateTabMediaStore(),mediaReady]).then(async()=>{
          if (mediaExcluded.length && !tabSites.has(id)) {
            const tab = await chrome.tabs.get(id).catch(()=>null);
            if (!tab?.url) return;
            tabSites.set(id,tab.url);
          }
          if (page && page!==tabSites.get(id)) return;
          recordDetectedMedia(id,details.url,ct,cl,crTotal,meta);
        });
      },
      { urls: ["http://*/*", "https://*/*"] },
      ["responseHeaders"]
    );
  }

  chrome.runtime.onConnect?.addListener(port=>{
    if (port.name!=="media" || port.sender?.url!==chrome.runtime.getURL("popup.html")) return;
    let current;
    port.onMessage.addListener(({tabId})=>{
      if (!Number.isInteger(tabId) || tabId<0) return;
      current?.delete(port);
      current=mediaViews.get(tabId) || new Set();
      current.add(port);
      mediaViews.set(tabId,current);
    });
    port.onDisconnect.addListener(()=>{
      current?.delete(port);
      for (const [id,set] of mediaViews) if (!set.size) mediaViews.delete(id);
    });
  });
  chrome.storage.onChanged?.addListener((changes,area)=>{
    if (area!=="local" || !changes.mediaExcluded) return;
    mediaExcluded=changes.mediaExcluded.newValue || [];
    for (const id of tabSites.keys()) if (excludedMedia(id)) resetMedia(id);
  });
  chrome.tabs?.onRemoved?.addListener(id=>resetMedia(id,true));
  chrome.tabs?.onUpdated?.addListener((id,info)=>{
    if (!info.url) return;
    siteChanged(id,info.url);
    if (!excludedMedia(id)) chrome.tabs.sendMessage(id,{type:"SCAN_MEDIA_FRAME"}).catch(()=>{});
  });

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
        syncToBrowserDownloads: false,
        browserFallback: cur.browserFallback !== false,
        smallFilesInBrowser: cur.smallFilesInBrowser === true,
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
      if (["INSPECT_HLS","INSPECT_DASH","DOWNLOAD_MEDIA"].includes(msg.type) &&
          _sender.url!==chrome.runtime.getURL("popup.html")) throw Error("请从扩展面板选择媒体");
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
        await Promise.all([hydrateTabMediaStore(),mediaReady]);
        playerReport(msg,_sender);
        sendResponse({ok:true});
      } else if (["GET_TAB_MEDIA","SCAN_TAB_MEDIA","CLEAR_TAB_MEDIA"].includes(msg.type)) {
        if (_sender.url!==chrome.runtime.getURL("popup.html")) throw Error("请从扩展面板查看");
        const tab = await chrome.tabs.get(msg.tabId);
        await Promise.all([hydrateTabMediaStore(),mediaReady]);
        if (tab.url) siteChanged(tab.id,tab.url);
        const excluded = excludedMedia(tab.id,tab.url);
        if (excluded || msg.type==="CLEAR_TAB_MEDIA") {
          resetMedia(tab.id);
          sendResponse({ok:true,items:[],excluded});
          return;
        }
        let scanned=true;
        if (msg.type==="SCAN_TAB_MEDIA") {
          try {
            const result = await chrome.tabs.sendMessage(tab.id,{type:"SCAN_MEDIA_FRAME",deep:true});
            scanned = !!result?.ok;
          }
          catch { scanned=false; }
          await deepProbe(tab.id);
        }
        const bucket=tabMediaMap.get(tab.id);
        const items=buildDisplayMediaList([...(bucket?.values() || [])]);
        sendResponse({ok:true,items,scanned,page:tab.url,title:tab.title});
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
          manifestKind: msg.manifestKind,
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
        sendResponse(await handleDirectClick(msg, _sender, settings));
      } else if (msg.type==="BROWSER_RETRY") {
        if (_sender.url!==chrome.runtime.getURL("popup.html")) throw Error("请从扩展面板重试");
        const res = await authFetch(settings.port,"/api/tasks/"+encodeURIComponent(msg.taskId)+"/browser-retry",{method:"POST"});
        if (!res.ok) throw Error("此任务需要本机下载，请点重试或回到原网页。");
        const {url} = await res.json();
        if (!/^https?:\/\//i.test(url) || isLocalhostUrl(url)) throw Error("请回到原网页重新下载。");
        await chrome.downloads.download({url,conflictAction:"uniquify",saveAs:false});
        countTakeover("manual");
        sendResponse({ok:true});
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

    const pending = await getPendingUrlRefresh();
    const source = item.referrer || reqCtx.referer;
    const refresh = pending && (!pending.origin || (source && URL.canParse(source) && pending.origin===new URL(source).origin));
    if (!settings.enabled && !refresh) return;
    if (reqCtx.isPost || (item.canResume===false && item.bytesReceived>0)) {
      countTakeover("protected");return;
    }
    if (isBlacklisted(targetUrl,source,settings.blacklistDomains) ||
        isExcludedExtension(targetUrl,extractBaseName(item.filename),settings.excludeExtensions) ||
        (!refresh && settings.interceptMode==="domains" && !matchesDomain(targetUrl,settings.domains))) {
      countTakeover("excluded");return;
    }
    const size = [item.totalBytes,item.fileSize,reqCtx.size].find(v=>v>0);
    if (!refresh && settings.smallFilesInBrowser && size && size<1024*1024) {
      countTakeover("small");return;
    }
    handledDownloadIds.add(item.id);
    if (handledDownloadIds.size>500) handledDownloadIds.delete(handledDownloadIds.values().next().value);
    // Pause before native-host startup and URL validation. Keep the original for rollback.
    try { await chrome.downloads.pause(item.id); } catch { countTakeover("unpausable");return; }
    const port = refresh ? pending.port || settings.port : settings.port;
    const fallback = async reason => {
      countTakeover(reason);
      if (settings.browserFallback) return resumeOriginal(item.id);
      notify("已保留浏览器中的任务","请在扩展查看下载进度，或到浏览器下载列表点继续。");
    };
    let task;
    try {
      if (!await readyForDownload({...settings,port})) return fallback("offline");
      const params = {url:targetUrl,originalUrl:item.url || null,referer:source || null,
        extraHeaders:reqCtx.extraHeaders,port};
      if (refresh) {
        await chrome.storage.local.remove("pendingUrlRefresh");
        task=await replaceTaskUrlInEngine({...params,taskId:pending.taskId});
      } else {
        task=await dispatchToEngine({...params,
          filename:extractBaseName(item.filename),threads:settings.threads,
          browserHandover:settings.syncToBrowserDownloads===true,
          handoverMaxBytes:settings.directWriteOver1GB!==false?ONE_GIB:0
        });
      }
    } catch(err) {
      if (err.uncertain) {
        countTakeover("unknown");
        notify("下载状态暂时无法确认","已暂停浏览器任务，请先查看扩展中的进度。");
        return;
      }
      return fallback(refresh?"refresh":"rejected");
    }
    let verdict=await verifyEngineTakeover(port,task.id,refresh?25000:10000,refresh?task.downloaded||0:0);
    if (verdict==="timeout" && !refresh && !task.reused && settings.browserFallback) verdict=await settleTimeout(port,task.id);
    if (accepted(verdict)) {
      try { await chrome.downloads.cancel(item.id); }
      catch {
        countTakeover("cancel");
        notify("已由本机处理","请不要重复启动浏览器中的任务。");return;
      }
      await chrome.downloads.erase({id:item.id}).catch(()=>{});
      countTakeover(task.reused?"reused":verdict);
      if (reqCtx.attachment) countTakeover("attachment");
      notify(refresh?"已继续原来的下载":task.reused?"已有相同的下载":verdict==="saved"?"已加入本机队列":"33Turbo 已接管下载",
        task.filename || "请在扩展中查看进度。");
      return;
    }
    if (verdict==="unknown" || verdict==="stopped" || verdict==="partial" || task.reused || !settings.browserFallback) {
      countTakeover(task.reused?"reused":verdict);
      notify("浏览器任务已暂停","请先查看扩展中的下载进度，避免重复下载。");return;
    }
    if (refresh) {
      countTakeover("refresh");
      return recoverProbe(port,task.id,item.id);
    }
    if (!await removeProbe(port,task.id)) return recoverProbe(port,task.id,item.id);
    return fallback(verdict);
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
