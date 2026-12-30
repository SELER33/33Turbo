const SETTINGS_VERSION = 6;
const ONE_GIB = 1024 * 1024 * 1024;

const DEFAULTS = {
  completion: true,
  settingsVersion: SETTINGS_VERSION,
  enabled: true,
  autoStartOnDownload: true,
  preClickIntercept: true,
  syncToBrowserDownloads: false,
  smallFilesInBrowser: false,
  browserFallback: true,
  takeoverCounts: {},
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

let currentPort = 17890;
let engineOnline = false;
let engineVersion = "";
let engineBusy = false;
let cachedEngineConfig = null;
let speedTestRunning = false;
let speedTestDismissed = false;
let openReplaceBoxTaskId = null;
let taskFilter = "all";
let taskSearchQuery = "";
let batchModeOpen = false;
let cachedAuthToken = "";
let activeTabHost = "";
let activeTabId = null;
let activeTabTitle = "";
let currentBlacklist = [];
let detectedMediaItems = [];
const hlsInspectCache = new Map(); // url -> { loading, error, info }

const endpoint = () => `http://127.0.0.1:${currentPort}`;

async function getAuthToken(force = false) {
  if (!force && cachedAuthToken) return cachedAuthToken;
  try {
    const resp = await sendBg({ type: "GET_TOKEN", port: currentPort, force });
    currentPort = resp.port || currentPort;
    cachedAuthToken = resp.token || "";
    return cachedAuthToken;
  } catch {
    return "";
  }
}

async function apiFetch(path, options = {}) {
  let token = await getAuthToken(false);
  const doReq = (tok) => {
    const headers = { ...(options.headers || {}) };
    if (tok) headers.Authorization = `Bearer ${tok}`;
    return fetch(`${endpoint()}${path}`, { ...options, headers });
  };
  let res = await doReq(token).catch(async err => {
    if (token) await getAuthToken(true);
    throw err;
  });
  if (res.status === 401) {
    token = await getAuthToken(true);
    if (token) {
      res = await doReq(token);
    }
  }
  return res;
}

const fmtBytes = (b) => {
  if (!b || b <= 0) return "0 B";
  const u = ["B", "KB", "MB", "GB", "TB"];
  const i = Math.min(Math.floor(Math.log(b) / Math.log(1024)), u.length - 1);
  return (b / Math.pow(1024, i)).toFixed(i === 0 ? 0 : 2) + " " + u[i];
};

const esc = (s) =>
  String(s ?? "").replace(/[&<>"']/g, (m) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[m]));

const ALLOWED_TASK_STATUSES = new Set(["queued", "running", "paused", "handover", "finished", "failed", "cancelled"]);
const ALLOWED_SEG_STATES = new Set(["pending", "connecting", "downloading", "finished", "error"]);
const ALLOWED_MEDIA_KINDS = new Set(["hls", "dash", "av-mp4", "video", "audio"]);

const safeClassToken = (val, allowed, fallback) => {
  const s = String(val || "").toLowerCase();
  return allowed.has(s) ? s : fallback;
};

const safeInt = (val) => {
  const n = Number(val);
  return Number.isFinite(n) ? Math.max(0, Math.floor(n)) : 0;
};

const byId = id => document.getElementById(id);
let latestTasks = [], refreshDelay = 3000, verifiedDownloads = false;
const checkedMedia = new Set();
byId("recentDirs").onchange=e=>{if(e.target.value)byId("cfgDir").value=e.target.value;};
byId("defaults").onclick=async()=>{
  mediaChoices.clear();
  await chrome.storage.local.set({...DEFAULTS,qualityPref:""});
  await loadExtensionSettings();showToast("已恢复扩展偏好，保留保存位置和引擎设置");
};
byId("qualityPref").onchange=()=>{
  chrome.storage.local.set({qualityPref:byId("qualityPref").value});renderMediaList();
};
function preferred(items) {
  const cap=Number(byId("qualityPref").value);
  if(!cap)return 0;
  const entries=items.map((x,i)=>{
    const s=String(x.resolution||sourceQuality(x)||x.filename||x.label||"");
    const height=x.height||(/8k/i.test(s)?4320:/4k/i.test(s)?2160:Number(s.match(/(?:x|^|[^0-9])([0-9]{3,4})(?:p|$)/i)?.[1]));
    return {i,height};
  }).filter(v=>v.height).sort((a,b)=>b.height-a.height);
  return (entries.find(v=>v.height<=cap)||entries.at(-1))?.i??0;
}
function friendlyError(raw) {
  const s = String(raw);
  const mediaTip = s.match(/(?:直播尚未结束|此视频分成多个节目段|视频缺少片段)[^\n]*/);
  if (mediaTip) return mediaTip[0];
  if(/native messaging|host not found|offline/i.test(s))return "未连接下载服务，请在设置里点「修复连接」。";
  for (const [pattern, tip] of [
    [/文件版本|文件可能已更新|文件总大小|分段偏移|分段不完整/, "网站上的文件可能已变化，请重新下载。"],
    [/重命名|占用它的程序|移动暂存/, "请关闭正在使用这个文件的程序，再点重试。"],
    [/返回了网页/, "请先登录原网站，再从原网页重新下载。"],
    [/429|503|限流/, "网站暂时限制下载，请稍后再试。"],
    [/401|登录/, "请先登录原网站，再重新点击下载。"],
    [/403|410|过期/, "网站拒绝了请求，链接可能已过期。请回原网页重新获取。"],
    [/404/, "网站找不到这个文件，请检查链接。"],
    [/SHA-256|校验失败/, "文件与预期不符，请核对校验值和下载地址。"],
    [/空间不足|磁盘已满|os error 112/i, "保存位置空间不足，请清理磁盘或更换目录。"],
    [/权限|denied|os error 5/i, "无法写入这个位置，请在设置中选择其他目录。"],
    [/timeout|超时|connect|network|断开|reset/i, "网络连接中断，请检查网络后重试。"],
    [/native messaging|host not found|offline/i, "未连接下载服务，请在设置里点「修复连接」。"],
    [/DRM|Widevine/i, "网站保护了这段视频，无法下载。"]
  ]) if (pattern.test(s)) return tip;
  return /HTTP|error|failed|exception|os error|rust|panic|[a-z]{6,}/i.test(s) ?
    "下载未完成，请重试。将鼠标停在这里可查看具体原因。" : s;
}
// Only copy codes, never links, paths, request headers or arbitrary server text.
function taskErrorCode(raw) {
  const text = String(raw || "").replace(/\b[\w+.-]+:\/\/[^\s]+/gi, " ");
  const http = text.match(/\bHTTP(?:\/\d(?:\.\d)?)?\s*(?:错误|状态码?|error|status(?: code)?)?\s*[:：]?\s*([45]\d{2})(?!\d)/i)
    || text.match(/^\s*([45]\d{2})(?:\s|$)/);
  if (http) return "HTTP " + http[1];
  const os = text.match(/\b(?:os error|win32(?: error)?|WSA error)\s*[:=]?\s*(\d{1,10})\b/i);
  if (os) return "Win32 " + os[1];
  const hex = text.match(/(?:\bHRESULT|\bWindows error|\bos error|错误码)\s*[:=：]?\s*(0x[0-9a-f]{8})\b/i);
  if (hex) return hex[1];
  const native = text.match(/\b(?:ERR_(?:CONNECTION_RESET|CONNECTION_REFUSED|TIMED_OUT|NAME_NOT_RESOLVED|NETWORK_CHANGED|INTERNET_DISCONNECTED)|ECONNRESET|ETIMEDOUT|ECONNREFUSED|ENOTFOUND|EACCES|ENOSPC|EPIPE)\b/i);
  return native ? native[0].toUpperCase() : "";
}

function taskErrorMarkup(error) {
  if (!error) return "";
  const code = taskErrorCode(error);
  const copy = code
    ? `<button type="button" class="btn-mini control" data-act="diagnose" data-code="${esc(code)}" title="复制错误码 ${esc(code)}">复制错误码</button>`
    : '<span class="no-error-code">未提供错误码</span>';
  return `<div class="task-err" title="${esc(diagnostic(error))}"><span>${esc(friendlyError(error))}${code ? `<code class="error-code">${esc(code)}</code>` : ""}</span>${copy}</div>`;
}

function diagnostic(s) {
  const line = String(s).replace(/[\u0000-\u001f\u007f]/g, " ");
  if (/:\/\/|[?]|cookie|authorization|bearer |token|signature|password|passwd|credential|api[-_]?key|secret|session|referer|[a-z]:\\|\\\\|\/(users|home)\/|(?:sid|auth|sig|key|pwd)=/i.test(line)) {
    return (line.match(/HTTP(?: 错误)? *[0-9]{3}|SHA-256|DNS|TLS|os error [0-9]+|timeout/gi)||[]).join(" ") || "为保护隐私，已隐藏链接和登录信息";
  }
  return line.slice(0, 1024);
}
function updateControls(tasks) {
  latestTasks = tasks;
  const active = tasks.some(t => ["running","queued"].includes(t.status));
  refreshDelay = active || tasks.some(t => t.status === "handover") ? 850 : 4000;
  const b = byId("allToggle");
  b.textContent = active ? "Ⅱ 全部暂停" : "▶ 全部开始";
  b.disabled = !active && !tasks.some(t => t.status === "paused" && !t.url_expired);
  byId("retryAll").disabled = !tasks.some(t => t.status === "failed" && !t.url_expired);
}
async function bulk(retry) {
  const tasks = latestTasks.slice();
  const pause = tasks.some(t => ["running","queued"].includes(t.status));
  const action = retry ? "retry" : pause ? "pause" : "resume";
  if(action==="pause"){
    try {
      const r=await apiFetch("/api/tasks/pause-all",{method:"POST"});
      if(!r.ok)throw Error();
      showToast("已停止排队，正在保存下载进度。");
    }catch{showToast("未能确认暂停，请查看任务列表并检查下载服务是否已更新。",true);}
    await refresh();
    return;
  }
  if (action === "resume") {
    try {
      const res = await apiFetch("/api/tasks/resume-all",{method:"POST"});
      if (!res.ok) throw Error();
      const {skipped} = await res.json();
      if (skipped) showToast(skipped+" 个任务暂时不能继续，请查看任务提示。",true);
      sendBg({type:"WATCH_HANDOVER",port:currentPort}).catch(()=>{});
    } catch {
      showToast("未能确认下载是否开始，请检查下载服务是否已更新。",true);
    }
    await refresh();
    return;
  }
  const states = ["failed"];
  let failed = 0;
  for (const status of states) for (const t of tasks.filter(t => t.status === status && !t.url_expired)) {
    try {
      if (!(await apiFetch("/api/tasks/"+encodeURIComponent(t.id)+"/"+action,{method:"POST"})).ok) failed++;
    } catch { failed++; }
  }
  if (failed) showToast(failed+" 个任务未能切换，请查看任务列表",true);
  if (action !== "pause") sendBg({type:"WATCH_HANDOVER",port:currentPort}).catch(()=>{});
  await refresh();
}
byId("allToggle").onclick = () => bulk(false);
byId("retryAll").onclick = () => bulk(true);
byId("sortTasks").onchange = () => refresh();
byId("closePin").onclick = () => {byId("pinNote").hidden=true;chrome.storage.local.set({pinHidden:true});};
chrome.action?.getUserSettings?.().then(async s => {
  if (!s.isOnToolbar && !(await chrome.storage.local.get("pinHidden")).pinHidden) byId("pinNote").hidden=false;
}).catch(()=>{});
byId("importTxt").onchange = async e => {
  const f=e.target.files[0]; if(!f)return;
  if(f.size>1048576)return showToast("请选择小于 1 MB 的文本文件",true);
  setBatchMode(true,await f.text());updateBatchCount();e.target.value="";
};
byId("exportTxt").onclick = () => {
  const text=latestTasks.map(t=>t.url).filter(u=>/^https?:/.test(u)).map(u=>u.split(/[?#]/)[0]).join("\n");
  const link=document.createElement("a");
  link.href=URL.createObjectURL(new Blob([text],{type:"text/plain"}));link.download="33Turbo.txt";link.click();
  setTimeout(()=>URL.revokeObjectURL(link.href),1000);
};
byId("mediaList").addEventListener("change",e=>{
  if(e.target.matches(".pickMedia")) {
    const key=e.target.dataset.key;
    if(e.target.checked)checkedMedia.add(key);else checkedMedia.delete(key);
  }
});
function mediaBoxes(){return [...document.querySelectorAll("#mediaList .pickMedia")].filter(b=>!b.disabled && !b.closest(".task").hidden);}
for(const mode of ["all","invert","none"])byId("choose-"+mode).onclick=()=>{
  for(const b of mediaBoxes())if(mode==="invert"||b.checked!==(mode==="all"))b.click();
};
byId("mediaFilter").onchange=byId("minSize").oninput=()=>renderMediaList();
byId("downloadPicked").onclick=async()=>{
  const boxes=mediaBoxes().filter(b=>b.checked);
  if(!boxes.length)return showToast("请先勾选要下载的内容");
  mediaBatch=true;
  byId("downloadPicked").disabled=true;
  let count=0;
  try {
    for(const b of boxes) if(await downloadMedia(b.closest(".task").querySelector('[data-mact="download"]'),true)) {
      checkedMedia.delete(b.dataset.key);b.checked=false;count++;
    }
  } finally {mediaBatch=false;releaseDeferred();renderMediaList();byId("downloadPicked").disabled=false;showToast("已提交 "+count+" 项，未提交 "+(boxes.length-count)+" 项");}
};

let toastTimer = null;
function showToast(msg, isErr = false) {
  const el = document.getElementById("toast");
  el.title = isErr ? diagnostic(msg) : "";
  el.textContent = isErr ? friendlyError(msg) : msg;
  el.className = isErr ? "toast err" : "toast";
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => el.classList.add("hidden"), 3200);
}

function sendBg(msg) {
  return new Promise((resolve, reject) => {
    chrome.runtime.sendMessage(msg, (resp) => {
      if (chrome.runtime.lastError) {
        reject(new Error(chrome.runtime.lastError.message));
        return;
      }
      if (!resp || !resp.ok) {
        reject(new Error(resp?.error || "操作失败"));
        return;
      }
      resolve(resp);
    });
  });
}

let engineKnown = false;

function showInstaller(visible) {
  for (const id of ["downloadEngineBtn", "installHint"]) {
    document.getElementById(id).classList.toggle("hidden", !visible || engineKnown);
  }
}

function rememberEngine() {
  if (engineKnown) return;
  engineKnown = true;
  showInstaller(false);
  chrome.storage.local.set({ engineObtained: true }).catch(() => {});
}

async function detectEngine() {
  const { engineObtained } = await chrome.storage.local.get("engineObtained");
  if (engineObtained) {
    engineKnown = true;
    showInstaller(false);
    return;
  }
  try {
    const response = await chrome.runtime.sendNativeMessage("com.turbodl.host", { action: "status" });
    if (response?.ok) return rememberEngine();
  } catch {}
  try {
    const matches = await chrome.downloads.search({
      state: "complete", urlRegex: "^https://github[.]com/SELER33/33Turbo/releases/(latest/download|download/[^/]+)/33Turbo[.]exe([?].*)?$",
      limit: 1
    });
    if (matches.length) return rememberEngine();
  } catch {}
  showInstaller(true);
}

detectEngine().catch(() => showInstaller(true));
chrome.storage.onChanged?.addListener((changes, area) => {
  if (area === "local" && changes.engineObtained?.newValue) {
    engineKnown = true;
    showInstaller(false);
  }
});

function updateEngineHeaderUI(online, subText) {
  if (online) rememberEngine();
  const justConnected = online && !engineOnline;
  engineOnline = online;
  if (justConnected) scanVisibleStreams();
  const pill = document.getElementById("enginePill");
  const btn = document.getElementById("toggleEngineBtn");
  const sub = document.getElementById("subStatus");
  const offlineBox = document.getElementById("offlineBox");
  const hint = document.getElementById("cfgEngineHint");

  if (engineBusy) {
    pill.textContent = "处理中";
    pill.className = "pill busy";
    btn.disabled = true;
    return;
  }

  btn.disabled = false;
  if (online) {
    pill.textContent = "运行中";
    pill.className = "pill online";
    btn.textContent = "⏹ 停止";
    btn.className = "btn-stop";
    sub.textContent = subText || `127.0.0.1:${currentPort} · 后台静默运行`;
    offlineBox.classList.add("hidden");
    hint.textContent = "🟢 引擎在线 · 实时同步";
    setEngineConfigInputsDisabled(false);
  } else {
    pill.textContent = "未启动";
    pill.className = "pill offline";
    btn.textContent = "▶ 启动引擎";
    btn.className = "btn-start";
    sub.textContent = "点击右侧按钮一键后台启动";
    offlineBox.classList.remove("hidden");
    hint.textContent = "⚪ 请先启动引擎后修改";
    setEngineConfigInputsDisabled(true);
  }
}

function setEngineConfigInputsDisabled(disabled) {
  for (const id of ["cfgDir", "cfgThreads", "cfgConcurrent", "cfgSpeed", "cfgProxyMode", "cfgCustomProxy"]) {
    document.getElementById(id).disabled = disabled;
  }
}

function isHostInList(host, list) {
  const h = (host || "").toLowerCase();
  return (list || []).some((d) => {
    const clean = String(d || "").trim().toLowerCase();
    return clean && (h === clean || h.endsWith("." + clean));
  });
}

function renderSiteQuickBar() {
  const bar = document.getElementById("siteQuickBar");
  if (!activeTabHost) {
    bar.classList.add("hidden");
    return;
  }
  const blocked = isHostInList(activeTabHost, currentBlacklist);
  bar.classList.remove("hidden");
  bar.classList.toggle("blocked", blocked);
  document.getElementById("siteHostText").textContent = blocked
    ? `${activeTabHost}（已设为浏览器原生下载）`
    : `当前站点：${activeTabHost}`;
  const btn = document.getElementById("toggleSiteBtn");
  btn.textContent = blocked ? "✅ 恢复接管" : "🚫 此网站不接管";
  btn.className = blocked ? "btn-mini primary" : "btn-mini warn";
}

async function detectActiveTabHost() {
  try {
    const tabs = await chrome.tabs.query({ active: true, currentWindow: true });
    const tab = tabs && tabs[0];
    activeTabId = tab && typeof tab.id === "number" ? tab.id : null;
    activeTabTitle = (tab && tab.title ? tab.title : "").replace(/[<>:"/\\|?*\x00-\x1f]/g, "_").trim();
    const rawUrl = tab && tab.url;
    if (!rawUrl || (!rawUrl.startsWith("http://") && !rawUrl.startsWith("https://"))) {
      activeTabHost = "";
    } else {
      const h = new URL(rawUrl).hostname.toLowerCase();
      activeTabHost = h === "127.0.0.1" || h === "localhost" || h === "::1" ? "" : h;
    }
  } catch {
    activeTabId = null;
    activeTabHost = "";
  }
  renderSiteQuickBar();
  refreshTabMedia();
}

function fmtDuration(sec) {
  if (!sec || sec <= 0) return "";
  const s = Math.round(sec);
  if(s<60) return s+"秒";
  const m = Math.floor(s / 60);
  const r = s % 60;
  return m >= 60 ? `${Math.floor(m / 60)}h${m % 60}m` : `${m}分${r}秒`;
}

const mediaChoices = new Map();
function sourceQuality(item) {
  const token = /(?:^|[._ /-])(\d{3,4}p|[48]k)(?=$|[._ /-])/i;
  let fromUrl = "";
  try {
    const query=new URL(item.url).searchParams;
    for (const name of ["quality","resolution","height","res","definition"]) {
      const q=query.get(name);
      if (q && /^(?:\d{3,4}p?|[48]k)$/i.test(q)) {fromUrl=/^\d+$/.test(q)?q+"p":q;break;}
    }
  } catch {}
  const q=item.quality || item.filename?.match(token)?.[1] || item.url?.split("?")[0].match(token)?.[1] || fromUrl;
  return /^\d{3,4}$/.test(q) ? q+"p" : String(q);
}

const mediaKeys = new Map();
let nextMediaId=0;
function identity(m) {
  if (!["video","av-mp4","dash-video"].includes(m.kind)) return m.url;
  if (m.groupTitle) return JSON.stringify([m.kind,m.frame,m.referer,m.groupTitle]);
  const q=sourceQuality(m);
  if (!q) return m.url;
  try {
    const u=new URL(m.url);
    const name=(m.filename || "").replace(/[._ -]?(?:\d{3,4}p|[48]k)(?=\.\w+$)/i,"");
    const dir=u.origin+u.pathname.slice(0,u.pathname.lastIndexOf("/"))
      .replace(/\/(?:\d{3,4}p|[48]k)(?=\/|$)/ig,"/{quality}");
    // Keep all unknown parameters. A different episode must never become a quality option.
    for (const k of [...u.searchParams.keys()]) {
      if (/^(?:quality|resolution|height|res|definition)$/i.test(k)) u.searchParams.delete(k);
    }
    u.searchParams.sort();
    return JSON.stringify([m.kind,m.frame,m.referer,dir,name,u.search]);
  } catch { return m.url; }
}
function mediaKey(m) {
  const group=identity(m);
  if (!mediaKeys.has(group)) mediaKeys.set(group,String(++nextMediaId));
  return mediaKeys.get(group);
}
function groupVideos(items) {
  const groups=new Map();
  items.forEach((m,i)=>{
    const key=identity(m);
    if (!groups.has(key)) groups.set(key,[]);
    groups.get(key).push(i);
  });
  return [...groups.values()];
}

function picker(title, field, labels, chosen, idx) {
  if (!labels.length || (field === "audio" && labels.length < 2)) return "";
  const single = labels.length === 1;
  const reset = field !== "audio" && !single ? '<option value="-1">跟随统一画质</option>' : "";
  return '<label style="display:block;margin:6px 0">' + title +
    ' <select style="max-width:75%" data-choice="' + field + '" data-idx="' + idx + '"' + (single ? ' disabled' : '') + '>' + reset +
    labels.map((label, i) => '<option value="' + i + '"' + (i === chosen ? ' selected' : '') +
      '>' + esc(label) + '</option>').join("") + '</select></label>';
}

function tracksFor(item) {
  const info = hlsInspectCache.get(item.url)?.info;
  const state = mediaChoices.get(item.url) || {};
  const vi = info?.variants?.[state.video] ? state.video : preferred(info?.variants || []);
  const variant = info?.variants?.[vi];
  const audio = variant?.audio_options || info?.audio_options || item.audioOptions || [];
  const ai = audio[state.audio] ? state.audio :
    Math.max(0, audio.findIndex(a => a.url && a.url === (variant?.audio_url || item.audioUrl)));
  return { vi, ai, audio, variant };
}

document.getElementById("mediaList").addEventListener("change", e => {
  const { choice, idx } = e.target.dataset;
  if (!choice) return;
  const value = Number(e.target.value);
  if (choice === "source") {
    const indices = groupVideos(detectedMediaItems).find(g => g.includes(Number(idx)));
    if (!indices) return;
    const key="group:"+mediaKey(detectedMediaItems[idx]);
    if (value===-1) mediaChoices.delete(key);
    else if(indices[value]!=null) mediaChoices.set(key,detectedMediaItems[indices[value]].url);
  } else {
    const url = detectedMediaItems[idx].url;
    const state = choice === "video" ? {} : mediaChoices.get(url) || {};
    if (value === -1) delete state[choice];
    else state[choice] = value;
    mediaChoices.set(url, state);
  }
  renderMediaList();
});

function isStream(item) {
  return item.kind === "hls" || item.kind === "dash";
}

function mediaOptions(item, idx) {
  const { vi, ai, audio } = tracksFor(item);
  const sound = picker("音质或音轨", "audio", audio.map(a => a.label), ai, idx);
  if (!isStream(item)) return sound;
  const entry = hlsInspectCache.get(item.url);
  if (entry?.pending) return picker("视频画质", "video", ["正在读取可用画质…"], 0, idx);
  if (!entry?.info) {
    const error = entry?.error;
    return '<div class="stream-read"><span>视频画质</span><button class="btn-mini" data-mact="inspect" data-idx="' + idx + '">' +
      (error ? "重新读取画质" : "查看可用画质") + '</button></div>' +
      (error ? '<div class="task-err" title="' + esc(diagnostic(error)) + '">' + esc(friendlyError(error)) + '</div>' : "");
  }
  const info = entry.info;
  if (info.drm_protected) return '<div class="task-err">此视频受版权保护，无法下载。</div>';
  const labels = (info.variants || []).map((v,i) => v.label || v.resolution || (v.height ? v.height + "p" : "画质 " + (i+1)));
  if (!labels.length) labels.push("当前画质");
  if (labels.length === 1) labels[0] += " · 只检测到这一档";
  const details = info.segment_count ? '<div class="muted-small">' +
    esc([safeInt(info.segment_count) + " 片", fmtDuration(info.total_duration_secs), info.encrypted ? "AES-128 自动解密" : "", "." + (info.suggested_ext || "mp4")].filter(Boolean).join(" · ")) + '</div>' : "";
  return picker("视频画质", "video", labels, vi, idx) + sound + details;
}

function updateStreamRow(item) {
  for (const row of byId("mediaList").querySelectorAll("[data-options]")) {
    const idx = Number(row.dataset.options);
    if (detectedMediaItems[idx]?.url === item.url) row.innerHTML = mediaOptions(item, idx);
  }
}

async function inspectStream(item) {
  const existing = hlsInspectCache.get(item.url);
  if (existing?.pending) return existing.pending;
  const entry = {};
  hlsInspectCache.set(item.url, entry);
  entry.pending = sendBg({
    type: item.kind === "dash" ? "INSPECT_DASH" : "INSPECT_HLS",
    url: item.url, referer: item.referer, extraHeaders: item.extraHeaders, port: currentPort
  }).then(resp => {
    if (!resp.info) throw new Error("无法读取画质");
    entry.info = resp.info;
  }).catch(err => { entry.error = String(err.message || err); })
    .finally(() => {
      delete entry.pending;
      if (hlsInspectCache.get(item.url)===entry) renderMediaList();
    });
  updateStreamRow(item);
  return entry.pending;
}

// Only inspect streams in view, with at most two background requests at once.
function scanVisibleStreams() {
  const pane = byId("tab-media");
  if (!engineOnline || !pane.classList.contains("active")) return;
  const bounds = pane.getBoundingClientRect();
  let slots = 2 - [...hlsInspectCache.values()].filter(e => e.pending).length;
  for (const row of pane.querySelectorAll("[data-options]")) {
    if (slots <= 0) break;
    const item = detectedMediaItems[row.dataset.options];
    if (!item || !isStream(item) || item.declaredOnly || hlsInspectCache.has(item.url)) continue;
    const rect = row.closest(".task").getBoundingClientRect();
    if (rect.bottom <= bounds.top || rect.top >= bounds.bottom) continue;
    slots--;
    inspectStream(item);
  }
}
byId("tab-media").addEventListener("scroll", scanVisibleStreams, { passive: true });

function frameRate(value) {
  const [a,b=1]=String(value||"").split("/").map(Number);
  const n=a/b;
  return Number.isFinite(n) && n>0 && n<=1000 ? Math.round(n*100)/100 : 0;
}
function mediaFacts(item) {
  const {variant:v,audio,ai}=tracksFor(item);
  const info=hlsInspectCache.get(item.url)?.info;
  const duration=Number(info?.total_duration_secs || item.duration) || 0;
  const label=String(sourceQuality(item));
  const height=Number(v?.height || v?.resolution?.match(/x(\d+)/i)?.[1] ||
    (/8k/i.test(label)?4320:/4k/i.test(label)?2160:label.match(/(\d{3,4})p/i)?.[1]) || item.height) || 0;
  const fps=frameRate(v?.frame_rate || item.fps);
  const sampledFps=!v?.frame_rate && item.sampledFps;
  const c=String(v?.codecs || item.codecs || item.contentType || "");
  const codec=/av01|av1\b/i.test(c)?"AV1":/avc1|avc3|h\.?264/i.test(c)?"H.264":/hev1|hvc1|h\.?265|hevc/i.test(c)?"HEVC":/vp09|vp9/i.test(c)?"VP9":"";
  const ext=(item.filename||"").match(/\.(mp4|m4v|mov|webm|flv|mkv|avi|mp3|m4a|wav|ogg|opus|flac|aac|pdf|png|webp|jpg|jpeg|avif)$/i)?.[1];
  const type=(item.contentType || "").split("/")[1];
  const format=(isStream(item)?item.kind:item.kind==="av-mp4"?"mp4":ext ||
    (type==="mpeg" && item.kind==="audio"?"mp3":type==="mp4" && item.kind==="audio"?"m4a":
    /^(mp4|webm|wav|ogg|flac|aac)$/i.test(type)?type:"")).toUpperCase();
  const audioRate=Number(audio[ai]?.bandwidth || 0);
  const bits=Number(v?.bandwidth || item.bandwidth || 0);
  const est=duration && bits ? Math.round(duration*(bits+(item.kind==="hls"?0:audioRate))/8) : 0;
  const size=isStream(item) ? est : item.kind==="av-mp4" ? est || item.size : item.size;
  const sound=item.kind==="dash-video" || (!v && item.audio==="no" && !item.audioUrl) || (info?.has_audio===false && !/mp4a|opus|ac-3/i.test(c)) ? "no" :
    item.kind==="audio" || item.kind==="dash-audio" || item.audioUrl || item.audio==="yes" || audio.length ||
    info?.has_audio || /mp4a|opus|ac-3/i.test(c) ? "yes":"unknown";
  return {duration,height,fps,sampledFps,codec,format,size:size||0,estimated:!!est || item.kind==="av-mp4",sound};
}
function readableName(m, facts, forDownload=false) {
  const base=(m.filename || "").replace(/[<>:"/\\|?*\x00-\x1f\u202a-\u202e\u2066-\u2069]/g,"_");
  const generic=/^(?:play(?:list)?|index|master|stream|manifest|download|file|video|audio|[0-9a-f-]{12,})(?:\.\w+)?$/i.test(base);
  if (m.kind==="doc" || m.kind==="image") return base;
  const episode=(() => {
    try {
      const p=new URL(m.url).searchParams;
      const value=p.get("episode") || p.get("ep");
      return value && /^\d{1,5}$/.test(value) ? "第"+value+"集" : "";
    } catch {return "";}
  })();
  const title=((m.title && (m.title!==activeTabTitle || generic || isStream(m))) ? m.title :
    ((generic || isStream(m) || m.kind==="av-mp4") && activeTabTitle) || base || m.title || "媒体")
    .replace(/[<>:"/\\|?*\x00-\x1f\u202a-\u202e\u2066-\u2069]/g,"_").trim().slice(0,125);
  if (!forDownload) return title + (episode && !title.includes(episode)?" · "+episode:"");
  if (!isStream(m) && m.kind!=="av-mp4" && base && !generic && /\.\w{2,5}$/.test(base)) return base;
  const stem=title.replace(/\.(?:m3u8?|mpd|mp4|m4s|webm|m4a|mp3|mkv|flv|mov)$/i,"");
  const quality=facts.height && !stem.toLowerCase().includes(facts.height+"p") ? facts.height+"p" : "";
  const name=[stem,episode&&!stem.includes(episode)?episode:"",quality].filter(Boolean).join("_");
  if (isStream(m)) return name;
  const ext=facts.format || base.match(/\.(mp4|m4s|mkv|mp3|m4a|mov|webm)$/i)?.[1];
  return ext ? name+"."+ext.toLowerCase() : base || name;
}
function noiseReason(m,linked) {
  if (m.active) return "";
  if (linked.has(m.url)) return "已包含在其他画质中";
  if (m.noise && !m.player) return "可能是短片或分片";
  try {
    if (/(^|[\/_.-])(?:adverts?|ads?|preroll|midroll|sponsor|preview|trailer)(?:[\/_.-]|$)/i.test(new URL(m.url).pathname)) return "可能是广告或预览";
  } catch {}
  return "";
}
function factsText(m,f) {
  const sound = ["image","doc","audio","dash-audio"].includes(m.kind) ? "" :
    m.kind==="av-mp4" ? "自动合成有声视频" : f.sound==="no" ? "仅画面" : f.sound==="yes" ? "有声" : "声音未知";
  return [f.format||m.label,fmtDuration(f.duration),f.height && f.height+"p",f.fps && (f.sampledFps?"约 ":"")+f.fps+" 帧/秒",f.codec,
    f.size ? (f.estimated?"约 ":"")+fmtBytes(f.size) : "大小未知",sound].filter(Boolean).join(" · ");
}
function passesFilters(m,f) {
  const type=["audio","dash-audio","doc","image"].includes(m.kind)?m.kind.replace("dash-",""):"video";
  const eq=(id,v)=>!byId(id).value || byId(id).value===v;
  const min=Number(byId("minDuration").value),max=Number(byId("maxDuration").value);
  return eq("mediaFilter",type) && eq("soundFilter",f.sound) &&
    (!byId("formatFilter").value || byId("formatFilter").value.toUpperCase()===f.format) &&
    (!f.size || f.size>=Number(byId("minSize").value)*1048576) &&
    (!f.duration || (f.duration>=min && (!max || f.duration<=max))) &&
    (!byId("minHeight").value || !f.height || f.height>=Number(byId("minHeight").value));
}

let showNoise=false, mediaOff=false;
function renderMediaList() {
  const list=byId("mediaList");
  const linked=new Set();
  for (const entry of hlsInspectCache.values()) for (const v of entry.info?.variants || []) {
    if (v.url) linked.add(v.url);
    if (v.audio_url) linked.add(v.audio_url);
  }
  const groups=groupVideos(detectedMediaItems);
  byId("mediaTabBtn").textContent="🎬 本页媒体"+(groups.length?" ("+groups.length+")":"");
  const selectedRows=groups.map(indices=>{
    const first=detectedMediaItems[indices[0]];
    const selected=mediaChoices.get("group:"+mediaKey(first));
    const idx=indices.find(i=>detectedMediaItems[i].url===selected) ??
      indices[preferred(indices.map(i=>detectedMediaItems[i]))];
    const m=detectedMediaItems[idx];
    const active=indices.some(i=>detectedMediaItems[i].active);
    const facts=mediaFacts(m);
    return {m,facts,indices,idx,active,noise:active?"":noiseReason(m,linked)};
  }).filter(({m,facts})=>passesFilters(m,facts));
  const order=byId("mediaOrder").value;
  const rank=x=>order==="ts"?x.m.ts:order==="active"?Number(x.active):x.facts[order];
  selectedRows.sort((a,b)=>Number(!!a.noise)-Number(!!b.noise) || rank(b)-rank(a));
  const hidden=selectedRows.filter(x=>x.noise).length;
  const visible=selectedRows.filter(x=>!x.noise || showNoise);
  byId("toggleNoise").hidden=!hidden;
  byId("toggleNoise").textContent=(showNoise?"收起":"展开")+" "+hidden+" 项疑似广告、片段或重复来源";
  byId("mediaSummary").textContent=mediaOff?"本站已暂停嗅探":groups.length?
    "显示 "+visible.length+" / "+groups.length+" 项":"请先在网页播放视频";
  byId("scanMedia").disabled=mediaOff || scanBusy || activeTabId===null;
  byId("siteMedia").hidden=!activeTabHost;
  byId("siteMedia").textContent=mediaOff?"开启本站嗅探":"暂停本站嗅探";
  const empty=mediaOff?"已清空本站媒体记录。开启后，重新播放即可查找。":hidden && !visible.length?
    "有些来源可能是广告或短片，点下方按钮查看。":groups.length?"没有符合筛选条件的资源。":"先播放几秒，找不到时点「深度嗅探」。";
  list.innerHTML=visible.map(({m,idx,indices,facts:f,noise,active})=>{
    const key=mediaKey(m);
    const srcPicker=["video","av-mp4","dash-video"].includes(m.kind)?picker("视频画质","source",indices.map((i,n)=>{
      const x=detectedMediaItems[i],q=sourceQuality(x) || (x.height ? x.height+"p" : "");
      if (indices.length===1) return (q || "当前画质")+" · 只检测到这一档";
      return (q || "视频 "+(n+1))+(x.size?" · 约 "+fmtBytes(x.size):"");
    }),indices.indexOf(idx),idx):"";
    const label=readableName(m,f);
    let host="";
    try { host=new URL(m.url).hostname; } catch {}
    const img=/^data:image\/(webp|png|jpeg);base64,[a-z0-9+/=]+$/i.test(m.cover) && m.cover.length<48000 ?
      '<img class="poster" alt="" src="'+m.cover+'">':"";
    const disabled=hlsInspectCache.get(m.url)?.info?.drm_protected ? " disabled":"";
    return `<div class="task${active?" playing":""}">
      <div class="media-info">
        <input type="checkbox" class="pickMedia" data-key="${key}" aria-label="选择资源" ${checkedMedia.has(key)?"checked":""}${disabled}>
        ${img}<div class="media-title">
          <strong title="${esc(label)}">${active?'<span class="playing-mark">正在播放</span>':""}${esc(label)}</strong>
          <small>${esc(factsText(m,f))}</small>
        </div>
      </div>
      ${srcPicker}<div data-options="${idx}">${mediaOptions(m,idx)}</div>
      <div class="media-bottom"><span class="media-host" title="${esc(host)}">${esc(noise||host)}</span>
        <div class="actions">
          ${m.kind==="av-mp4" && m.audioUrl ? '<button class="btn-mini" data-mact="audio" data-idx="'+idx+'">只下音频</button>' : ""}
          <button class="btn-mini primary" data-mact="download" data-idx="${idx}"${disabled}>${disabled?"受保护":m.kind==="av-mp4"?"下载有声 MP4":"下载"}</button>
        </div>
      </div>
    </div>`;
  }).join("") || '<div class="empty">'+empty+'</div>';
  scanVisibleStreams();
}

let scanBusy=false, mediaPage="", revision=0, mediaPort=null, mediaBatch=false, refreshDeferred=false;
function mediaNotice(msg) {
  byId("mediaNote").textContent=msg;
  byId("mediaNote").hidden=!msg;
}
function watchMedia() {
  if (activeTabId===null || mediaPort || !chrome.runtime.connect) return;
  const port=chrome.runtime.connect({name:"media"});
  mediaPort=port;
  port.onMessage.addListener(()=>{
    if (scanBusy || mediaBatch) {refreshDeferred=true;return;}
    refreshTabMedia();
  });
  port.onDisconnect.addListener(()=>{
    mediaPort=null;
    if (document.visibilityState==="visible") setTimeout(()=>{watchMedia();refreshTabMedia();},750);
  });
  port.postMessage({tabId:activeTabId});
}
function releaseDeferred() {
  if (refreshDeferred && !scanBusy && !mediaBatch) {refreshDeferred=false;refreshTabMedia();}
}
async function refreshTabMedia(deep=false) {
  if (mediaBatch) {refreshDeferred=true;return;}
  if (activeTabId===null) {detectedMediaItems=[];renderMediaList();return;}
  watchMedia();
  const ticket=++revision;
  const before=detectedMediaItems.length;
  try {
    const resp=await sendBg({type:deep===true?"SCAN_TAB_MEDIA":"GET_TAB_MEDIA",tabId:activeTabId});
    if(ticket!==revision) return;
    if (resp.page && mediaPage!==resp.page) {
      mediaPage=resp.page;
      activeTabHost=new URL(resp.page).hostname;
      mediaChoices.clear(); checkedMedia.clear(); hlsInspectCache.clear(); mediaKeys.clear();
      showNoise=false;mediaNotice("");
    }
    if (resp.title) activeTabTitle=resp.title;
    mediaOff=!!resp.excluded;
    if (mediaOff) mediaNotice("");
    detectedMediaItems=Array.isArray(resp.items)?resp.items:[];
    const urls=new Set(detectedMediaItems.map(m=>m.url));
    for(const url of hlsInspectCache.keys()) if(!urls.has(url)) hlsInspectCache.delete(url);
    const groups=new Set(detectedMediaItems.map(identity));
    for (const [name,id] of mediaKeys) if(!groups.has(name)) {
      checkedMedia.delete(id);mediaKeys.delete(name);mediaChoices.delete("group:"+id);
    }
    for (const key of mediaChoices.keys()) if(!key.startsWith("group:")&&!urls.has(key))mediaChoices.delete(key);
    if(deep===true) mediaNotice(!resp.scanned?"请刷新网页，再点「深度嗅探」。":
      detectedMediaItems.length>before?"发现新来源，选好画质后点下载。":"已检查本页。若仍未找到，请播放视频或切换画质后重试。");
    renderMediaList();
  } catch(err) {mediaNotice("暂时无法读取本页媒体，请刷新网页后重试。");}
}
byId("scanMedia").onclick=async()=>{
  if(scanBusy || mediaOff || mediaBatch) return;
  scanBusy=true;
  byId("scanMedia").disabled=true;
  mediaNotice("正在检查播放器、嵌入页面和已加载的媒体…");
  try {await refreshTabMedia(true);}
  finally {scanBusy=false;byId("scanMedia").disabled=mediaOff;releaseDeferred();}
};
byId("siteMedia").onclick=async()=>{
  if(!activeTabHost) return;
  const {mediaExcluded}=await chrome.storage.local.get({mediaExcluded:[]});
  const sites=new Set(mediaExcluded);
  if(mediaOff) sites.delete(activeTabHost);else sites.add(activeTabHost);
  await chrome.storage.local.set({mediaExcluded:[...sites]});
  mediaNotice("");await refreshTabMedia();
};
byId("filterMore").onclick=()=>{
  const panel=byId("mediaMore");
  panel.hidden=!panel.hidden;
  byId("filterMore").setAttribute("aria-expanded",String(!panel.hidden));
  scanVisibleStreams();
};
byId("toggleNoise").onclick=()=>{showNoise=!showNoise;renderMediaList();};
const filterIds=["mediaFilter","minSize","minHeight","soundFilter","formatFilter","minDuration","maxDuration"];
for (const id of [...filterIds,"mediaOrder"]) byId(id).onchange=renderMediaList;
byId("resetFilters").onclick=()=>{for(const id of filterIds) byId(id).value="";renderMediaList();};

async function loadExtensionSettings() {
  const s = { ...DEFAULTS, ...(await chrome.storage.local.get(DEFAULTS)) };
  currentPort = Number(s.port) || 17890;
  currentBlacklist = Array.isArray(s.blacklistDomains) ? s.blacklistDomains : [];
  byId("completion").checked=s.completion;
  document.getElementById("enabled").checked = !!s.enabled;
  const prefs=await chrome.storage.local.get({dirs:[],qualityPref:""});
  byId("qualityPref").value=prefs.qualityPref;
  if (detectedMediaItems.length) renderMediaList();
  for(const d of prefs.dirs)byId("recentDirs").add(new Option(d,d));
  document.getElementById("autoStartOnDownload").checked = s.autoStartOnDownload !== false;
  document.getElementById("preClickIntercept").checked = s.preClickIntercept !== false;
  byId("syncToBrowserDownloads").checked = s.syncToBrowserDownloads === true;
  byId("smallFilesInBrowser").checked = !!s.smallFilesInBrowser;
  byId("browserFallback").checked = s.browserFallback !== false;
  const labels={ok:"本机已接管",saved:"队列已保存",reused:"已有相同任务",small:"小文件",protected:"需要浏览器处理",
    excluded:"按设置跳过",offline:"下载服务未连接",timeout:"等待超时",unknown:"状态待确认",failed:"接管失败",
    refresh:"换链接未成功",partial:"保留了下载进度",manual:"手动改用浏览器",stopped:"已停止",rejected:"未接受任务",
    cancel:"浏览器未能取消",unpausable:"浏览器无法暂停",attachment:"其中网站指定为附件"};
  byId("takeoverStats").textContent=Object.entries(labels).filter(([key])=>s.takeoverCounts[key])
    .map(([key,label])=>label+" "+s.takeoverCounts[key]+" 次").join(" · ") || "还没有接管记录。";
  document.getElementById("directWriteOver1GB").checked = s.directWriteOver1GB !== false;
  updateHandoverSubToggle();
  document.getElementById("interceptMode").value = s.interceptMode;
  document.getElementById("domains").value = (s.domains || []).join("\n");
  document.getElementById("blacklistDomains").value = currentBlacklist.join("\n");
  document.getElementById("excludeExtensions").value = (s.excludeExtensions || DEFAULTS.excludeExtensions).join(", ");
  document.getElementById("extPort").value = currentPort;
  document.getElementById("manualThreads").value = s.threads || 32;
  document.getElementById("extIdInfo").textContent = `扩展 ID: ${chrome.runtime.id} · Native Host: com.turbodl.host`;
  await detectActiveTabHost();
}

async function loadEngineConfig() {
  try {
    const cfg = await apiFetch("/api/config").then((r) => (r.ok ? r.json() : Promise.reject()));
    cachedEngineConfig = cfg;
    byId("classify").checked=!!cfg.classify;
    document.getElementById("cfgDir").value = cfg.download_dir || "";
    document.getElementById("cfgThreads").value = cfg.default_threads || 32;
    document.getElementById("cfgConcurrent").value = cfg.max_concurrent_tasks || 3;
    document.getElementById("cfgSpeed").value = cfg.speed_limit_bps ? (cfg.speed_limit_bps / 1048576).toFixed(1) : 0;
    document.getElementById("cfgProxyMode").value = cfg.proxy_mode || "system";
    document.getElementById("cfgCustomProxy").value = cfg.custom_proxy || "";
    toggleCustomProxyVisibility();
  } catch {
    cachedEngineConfig = null;
  }
}

function toggleCustomProxyVisibility() {
  const mode = document.getElementById("cfgProxyMode").value;
  document.getElementById("customProxyWrap").classList.toggle("hidden", mode !== "custom");
}

function updateHandoverSubToggle() {
  const syncOn = document.getElementById("syncToBrowserDownloads").checked;
  const sub = document.getElementById("directWriteOver1GB");
  const row = document.getElementById("directOver1GBRow");
  sub.disabled = !syncOn;
  row.classList.toggle("dimmed", !syncOn);
}

async function refreshUrlCaptureBanner() {
  const banner = document.getElementById("refreshBanner");
  const { pendingUrlRefresh } = await chrome.storage.local.get("pendingUrlRefresh");
  if (!pendingUrlRefresh || Date.now() > pendingUrlRefresh.expiresAt) {
    banner.classList.add("hidden");
    return;
  }
  const remainSec = Math.max(1, Math.round((pendingUrlRefresh.expiresAt - Date.now()) / 1000));
  document.getElementById("refreshBannerText").textContent =
    `🔄 等待捕获新链接续传「${pendingUrlRefresh.filename}」（剩余 ${remainSec}s，去网页重击下载即可）`;
  banner.classList.remove("hidden");
}

function expandWildcardUrl(raw) {
  const m = raw.match(/\[(\d+)-(\d+)\]/);
  if (!m) return [raw];
  const startStr = m[1];
  const endStr = m[2];
  const start = parseInt(startStr, 10);
  const end = parseInt(endStr, 10);
  if (Number.isNaN(start) || Number.isNaN(end) || end < start || end - start > 199) {
    return [raw];
  }
  const pad = startStr.length;
  const out = [];
  for (let i = start; i <= end; i++) {
    const token = String(i).padStart(pad, "0");
    out.push(raw.replace(m[0], token));
  }
  return out;
}

function parseBatchUrls(text) {
  const lines = String(text || "").split(/\r?\n/);
  const seen = new Set();
  const urls = [];
  for (const line of lines) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith("#")) continue;
    // Extract http(s):// URL if surrounded by extra text
    const match = trimmed.match(/https?:\/\/\S+/i);
    if (!match) continue;
    const expanded = expandWildcardUrl(match[0]);
    for (const u of expanded) {
      if (!seen.has(u)) {
        seen.add(u);
        urls.push(u);
      }
    }
  }
  return urls;
}

function setBatchMode(open, initialText = null) {
  batchModeOpen = open;
  document.getElementById("batchWrap").classList.toggle("hidden", !open);
  document.getElementById("singleUrlRow").classList.toggle("hidden", open);
  document.getElementById("manualName").classList.toggle("hidden", open);
  if (open) {
    const ta = document.getElementById("batchUrls");
    if (initialText !== null) {
      ta.value = initialText;
    }
    updateBatchCount();
    ta.focus();
  }
}

function updateBatchCount() {
  const urls = parseBatchUrls(document.getElementById("batchUrls").value);
  document.getElementById("batchCount").textContent = `已识别 ${urls.length} 条有效链接`;
}

function renderSegments(t) {
  const totalSize = Number(t.total_size) || 0;
  const downloaded = Number(t.downloaded) || 0;
  if (totalSize <= 0) {
    const w = t.status === "finished" ? 100 : 35;
    return `<div class="seg-bar seg-${t.status === "finished" ? "finished" : "downloading"}" style="left:0;width:${w}%"></div>`;
  }
  if (!Array.isArray(t.segments) || t.segments.length === 0) {
    const w = Math.max(0, Math.min(100, (downloaded / totalSize) * 100));
    return `<div class="seg-bar seg-downloading" style="left:0;width:${w.toFixed(3)}%"></div>`;
  }
  return t.segments
    .map((s) => {
      const left = Math.max(0, Math.min(100, ((Number(s.start) || 0) / totalSize) * 100));
      const width = Math.max(0.5, Math.min(100, ((Number(s.done) || 0) / totalSize) * 100));
      const segState = safeClassToken(s.state, ALLOWED_SEG_STATES, "pending");
      return `<div class="seg-bar seg-${segState}" style="left:${left.toFixed(3)}%;width:${width.toFixed(3)}%"></div>`;
    })
    .join("");
}

let previousRows=[], lastFileCheck=0;
const savedFiles=new Map();
let dragging = null, moving = false, queueRevision = 0;
const queueList = byId("taskList");
function clearQueueMarker() {
  queueList.querySelectorAll(".drop-before,.drop-after").forEach(el => el.classList.remove("drop-before","drop-after"));
}
function finishQueueDrag() {
  clearQueueMarker();
  dragging?.classList.remove("dragging");
  dragging = null;
}
function queueTarget(e) {
  const row = e.target.closest("[data-queued]");
  if (!dragging || !row || row === dragging) return null;
  const r = row.getBoundingClientRect();
  return {row,after:e.clientY >= r.top+r.height/2};
}
queueList.addEventListener("dragstart", e => {
  const handle = e.target.closest(".queue-grip");
  if (!handle || moving) return;
  dragging = handle.closest("[data-queued]");
  queueRevision++;
  e.dataTransfer.effectAllowed = "move";
  e.dataTransfer.setData("application/x-33turbo-queue", dragging.dataset.queued);
  dragging.classList.add("dragging");
});
queueList.addEventListener("dragover", e => {
  if (!dragging) return;
  clearQueueMarker();
  const dest = queueTarget(e);
  if (!dest) return;
  e.preventDefault();
  e.dataTransfer.dropEffect = "move";
  dest.row.classList.add(dest.after ? "drop-after" : "drop-before");
});
queueList.addEventListener("dragend",finishQueueDrag);
queueList.addEventListener("drop", async e => {
  const dest = queueTarget(e);
  if (!dest) return;
  e.preventDefault();
  const id = dragging.dataset.queued;
  moving = true;
  finishQueueDrag();
  try {
    const res = await apiFetch("/api/tasks/"+encodeURIComponent(id)+"/move", {
      method:"POST",headers:{"Content-Type":"application/json"},
      body:JSON.stringify({target:dest.row.dataset.queued,after:dest.after})
    });
    if (res.ok) showToast("已调整下载顺序");
    else if (res.status === 409) showToast("未能确认顺序，请查看列表后重试。",true);
    else showToast("未能调整顺序，请检查下载引擎版本。",true);
  } catch {
    showToast("未能确认下载顺序，请查看刷新后的队列。",true);
  } finally {
    moving = false;
    queueRevision++;
    refresh();
  }
});
byId("queueView").onclick = () => { byId("sortTasks").value = ""; refresh(); };

async function refresh() {
  if (moving || dragging) return;
  const revision = queueRevision;
  refreshUrlCaptureBanner();
  const listEl = document.getElementById("taskList");
  const summaryEl = document.getElementById("taskSummary");
  try {
    const ctrl = new AbortController();
    const timer = setTimeout(() => ctrl.abort(), 900);
    const healthRes = await apiFetch("/api/health", { signal: ctrl.signal });
    clearTimeout(timer);
    if (!healthRes.ok) throw new Error("offline");

    const health = await healthRes.json();
    engineVersion=health.version || "";
    verifiedDownloads = !!health.connection_budget;
    byId("taskSummary").title="本机共享连接上限 "+(health.connection_budget||64);
    const ext = chrome.runtime.getManifest().version;
    const mismatch = ext.split(".")[0] !== health.version.split(".")[0];
    document.getElementById("versions").textContent = "扩展 " + ext + " · 引擎 " + health.version +
      (mismatch ? " · 主版本不一致，请升级" : ext !== health.version ? " · 有版本差异" : "");
    const wasOffline = !engineOnline;
    if (wasOffline) {
      apiFetch("/api/update-status").then(r => r.ok ? r.text() : "").then(text => {
        const [version, state] = text.split(" ");
        const states = { installed: "更新完成", checking: "正在使用当前引擎下载更新", fallback: "正在使用系统下载更新", waiting: "等待空闲",
          deferred: "暂未更新，请稍后重试", rollback: "已回滚", repair: "请重新安装引擎" };
        if (states[state]) document.getElementById("updateResult").textContent = version + " · " + states[state];
      }).catch(() => {});
    }
    const [tasks, stSnap] = await Promise.all([
      (async()=>{
        const check=Date.now()-lastFileCheck>10000;
        const r=await apiFetch("/api/tasks",check?{headers:{"X-33Turbo-Check-Files":"1"}}:{});
        const items=await r.json();
        if(check){savedFiles.clear();lastFileCheck=Date.now();}
        for(const t of items){
          if(t.status!=="finished")continue;
          if(check)savedFiles.set(t.id,t.file_exists);
          else if(savedFiles.has(t.id))t.file_exists=savedFiles.get(t.id);
        }
        return items;
      })(),
      apiFetch("/api/speedtest").then((r) => (r.ok ? r.json() : null)).catch(() => null)
    ]);
    if (moving || dragging || revision !== queueRevision) return;
    updateControls(tasks);
    renderSpeedTest(stSnap);
    const running = tasks.filter((t) => t.status === "running");
    const queued = tasks.filter((t) => t.status === "queued");
    const finished = tasks.filter((t) => t.status === "finished");
    const totalSpeed = running.reduce((acc, t) => acc + (t.speed_bps || 0), 0);
    const totalThreads = running.reduce((acc, t) => acc + (t.active_threads || 0), 0);

    const subText =
      running.length > 0
        ? `${fmtBytes(totalSpeed)}/s · ${totalThreads} 并发连接`
        : `待命 · 127.0.0.1:${currentPort}`;
    updateEngineHeaderUI(true, subText);
    if (wasOffline || !cachedEngineConfig) {
      loadEngineConfig();
    }

    const qPart = queued.length > 0 ? ` · 排队 ${queued.length}` : "";
    summaryEl.textContent = `运行 ${running.length}${qPart} · 完成 ${finished.length} · 共 ${tasks.length}`;

    byId("queueHint").hidden = true;
    if (!tasks.length) {
      listEl.innerHTML = '<div class="empty">引擎已就绪。在上方粘贴链接（支持多行批量导入），或在网页直接点击下载。</div>';
      return;
    }

    const q = taskSearchQuery.trim().toLowerCase();
    const filteredTasks = tasks.filter((t) => {
      if (taskFilter === "active") {
        if (!["running", "queued", "paused", "handover"].includes(t.status)) return false;
      } else if (taskFilter === "finished") {
        if (t.status !== "finished") return false;
      }
      if (q) {
        const hay = `${t.filename || ""} ${t.url || ""} ${t.save_path || ""}`.toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });

    const sort=byId("sortTasks").value;
    const inQueue = t => t.status === "queued" || t.status === "paused";
    const queuedRows = filteredTasks.filter(inQueue);
    const draggable = !sort && queuedRows.length > 1;
    byId("queueHint").hidden = queuedRows.length < 2;
    byId("queueView").hidden = !sort;
    byId("queueText").textContent = sort ? "点右侧按钮，可调整暂停和等待任务的顺序。" : "按住 ⠿ 上下拖动。调整顺序不会开始下载。";
    const positions = new Map(tasks.filter(inQueue).map((t,i)=>[t.id,i+1]));
    if(sort)filteredTasks.sort((a,b)=>sort==="status"?a.status.localeCompare(b.status):(b[sort]||0)-(a[sort]||0));
    if (!filteredTasks.length) {
      listEl.innerHTML = '<div class="empty">当前筛选/搜索条件下没有匹配的任务。</div>';
      return;
    }

    // Preserve typed URL if user has an inline replace-url input open
    const activeInput = document.querySelector(".replace-url-input");
    const preservedDraft = activeInput ? activeInput.value : "";
    const wasFocused = activeInput && document.activeElement === activeInput;

    const stLabel = { queued: "排队", running: "下载中", paused: "已暂停", handover: "正在保存", finished: "已保存", failed: "失败", cancelled: "已取消" };
    if(listEl.querySelector(".task-err:hover"))return;
    const rows = filteredTasks
      .map((t) => {
        const pct = t.total_size ? ((t.downloaded / t.total_size) * 100).toFixed(1) + "%" : t.status === "finished" ? "100%" : "未知";
        const rangeTxt = t.supports_range === false ? "单线程" : t.supports_range === true ? "206 多线程" : "探测中";
        const hasReferer = t.referer && (t.referer.startsWith("http://") || t.referer.startsWith("https://"));
        const canReplace = (t.status === "paused" || t.status === "failed") && t.resumable;
        const showReplaceBox = openReplaceBoxTaskId === t.id && canReplace;
        const protoBadge =
          t.protocol === "HTTP/2"
            ? `<span class="proto-tag" title="已自动回退至 HTTP/2">H2</span>`
            : t.protocol && t.protocol.startsWith("DASH")
              ? `<span class="m-tag m-dash" title="${esc(t.protocol)}">${esc(t.protocol)}</span>`
              : t.protocol && t.protocol.startsWith("HLS")
                ? `<span class="m-tag m-hls" title="${esc(t.protocol)}">HLS</span>`
                : t.protocol && (t.protocol.startsWith("MP4") || t.protocol.includes("合流") || t.protocol.includes("合成"))
                  ? `<span class="m-tag m-av-mp4" title="${esc(t.protocol)}">${esc(t.protocol)}</span>`
                  : "";
        const missingBadge = t.status === "finished" && t.file_exists === false ? `<span class="missing-tag" title="本地文件已移动或删除">文件已移动或删除</span>` : "";
        const avgTxt = t.status === "finished" && t.avg_speed_bps ? `均速 ${fmtBytes(t.avg_speed_bps)}/s · ` : "";
        const safeStatus = safeClassToken(t.status, ALLOWED_TASK_STATUSES, "failed");
        const saving=t.status==="running" && t.total_size>0 && t.downloaded===t.total_size && !t.active_threads;
        const safeId = esc(t.id);
        const segCount = Array.isArray(t.segments) ? t.segments.length : 0;
        const activeT = safeInt(t.active_threads);
        const maxT = safeInt(t.max_threads);
        return `
          <div class="task" data-state="${safeStatus}" ${inQueue(t) ? 'data-queued="'+safeId+'"' : ""}>
            ${safeStatus==="finished" ? `<div class="saved-name" dir="auto" title="${esc(t.filename)}">${esc(t.filename)}</div>` : ""}
            <div class="task-head">
              <div class="task-title">
                ${inQueue(t) && draggable ? '<button type="button" draggable="true" class="btn-mini queue-grip" title="按住并上下拖动，调整下载顺序" aria-label="拖动调整下载顺序">⠿</button>' : ""}
                <span class="st-tag st-${safeStatus}">${esc(saving?"正在保存":stLabel[safeStatus] || safeStatus)}${inQueue(t) ? " · 第 "+positions.get(t.id)+" 位" : ""}</span>
                ${protoBadge}${missingBadge}
                ${safeStatus!=="finished" ? `<span class="task-name" title="${esc(t.filename)}">${esc(t.filename)}</span>` : ""}
              </div>
              <div class="actions">
                ${safeStatus === "queued" ? `<button class="btn-mini primary" data-act="start-now" data-id="${safeId}" title="现在开始，仍受共享连接上限限制">立即开始</button><button class="btn-mini" data-act="priority" data-id="${safeId}">排最前</button><button class="btn-mini warn" data-act="pause" data-id="${safeId}">暂停</button><button class="btn-mini danger" data-act="cancel" data-id="${safeId}">取消</button>` : ""}
                ${safeStatus === "running" ? `<button class="btn-mini warn" data-act="pause" data-id="${safeId}">暂停</button><button class="btn-mini danger" data-act="cancel" data-id="${safeId}">取消</button>` : ""}
                ${safeStatus === "paused" ? `<button class="btn-mini" data-act="priority" data-id="${safeId}" title="移到最前面，仍保持暂停">排最前</button>` : ""}
                ${safeStatus === "paused" && !t.url_expired ? `<button class="btn-mini primary" data-act="resume" data-id="${safeId}">继续</button>` : ""}
                ${canReplace && hasReferer ? `<button class="btn-mini primary" data-act="auto-refresh-url" data-id="${safeId}" data-name="${esc(t.filename)}" data-url="${esc(t.referer)}" title="打开原网页并自动捕获新链接从断点继续">🔄 换链续传</button>` : ""}
                ${canReplace ? `<button class="btn-mini" data-act="toggle-replace" data-id="${safeId}" title="手动粘贴新直链从断点续传">贴新链</button>` : ""}
                ${safeStatus === "paused" ? `<button class="btn-mini danger" data-act="cancel" data-id="${safeId}">取消</button>` : ""}
                ${(safeStatus === "failed" || safeStatus === "cancelled") && !canReplace && hasReferer && t.url_expired ? `<button class="btn-mini primary" data-act="open-referer" data-url="${esc(t.referer)}">来源页</button>` : ""}
                ${(safeStatus === "failed" || safeStatus === "cancelled") && !t.url_expired ? `<button class="btn-mini" data-act="retry" data-id="${safeId}">重试</button>` : ""}
                ${safeStatus === "failed" && !t.url_expired && t.browser_retry_allowed ? `<button class="btn-mini" data-act="browser-retry" data-id="${safeId}">用浏览器下载</button>` : ""}
                ${safeStatus === "finished" ? `${t.file_exists !== false ? `<button class="btn-mini" data-act="open-file" data-id="${safeId}">打开</button><button class="btn-mini" data-act="hash" data-id="${safeId}">校验</button>` : ""}<button class="btn-mini" data-act="open" data-id="${safeId}" title="打开保存位置并把文件夹带到最前面">文件夹</button>` : ""}
                <button class="btn-mini" data-act="delete" data-id="${safeId}">删除</button>
              </div>
            </div>
            ${t.expected_sha256 && safeStatus==="finished" ? '<span class="muted-small">文件校验通过</span>' : ""}
            <div class="bar-wrap">${renderSegments(t)}</div>
            <div class="task-meta">
              <span>${esc(fmtBytes(t.downloaded))} / ${t.total_size ? esc(fmtBytes(t.total_size)) : "?"} (${esc(pct)})</span>
              <span>${safeStatus === "running" && t.retry_seconds ? "网站限流，"+safeInt(t.retry_seconds)+" 秒后重试" : safeStatus === "running" ? `${esc(fmtBytes(t.speed_bps))}/s · ${activeT} 个连接${t.speed_bps && t.total_size > t.downloaded ? " · 约剩 " + fmtDuration((t.total_size-t.downloaded)/t.speed_bps) : ""}` : safeStatus === "queued" ? "等待其他任务完成" : t.resumable ? `已保留断点缓存 · ${segCount}片` : `${esc(avgTxt)}${esc(rangeTxt)} · ${segCount}片`}</span>
            </div>
            ${taskErrorMarkup(t.error)}
            ${showReplaceBox ? `
              <div class="replace-box">
                <input class="replace-url-input" data-id="${safeId}" placeholder="粘贴新的有效直链，点击续传..." value="${esc(preservedDraft)}" />
                <button class="btn-mini primary" data-act="submit-replace" data-id="${safeId}">续传</button>
              </div>
            ` : ""}
          </div>
        `;
      });
    // Only replace changed rows. Keep the current scroll offset and input selection.
    const oldScroll=listEl.scrollTop;
    const selection=wasFocused?[activeInput.selectionStart,activeInput.selectionEnd]:null;
    if(listEl.children.length!==rows.length || listEl.querySelector(".empty"))listEl.innerHTML=rows.join("");
    else rows.forEach((html,i)=>{if(html!==previousRows[i])listEl.children[i].outerHTML=html;});
    previousRows=rows;
    listEl.scrollTop=oldScroll;
    if (wasFocused) {
      const restored = document.querySelector(".replace-url-input");
      if (restored) {
        restored.focus({preventScroll:true});
        restored.setSelectionRange(...selection);
      }
    }
  } catch {
    if (moving || dragging || revision !== queueRevision) return;
    byId("queueHint").hidden=true;
    updateEngineHeaderUI(false);
    renderSpeedTest(null);
    summaryEl.textContent = "引擎未启动";
    listEl.innerHTML = "";
  }
}

function renderSpeedTest(st) {
  const btn = document.getElementById("speedTestBtn");
  const bar = document.getElementById("speedTestBar");
  if (!st || st.phase === "idle") {
    speedTestRunning = false;
    btn.textContent = "🚀 测速";
    btn.className = "corner-chip";
    bar.classList.add("hidden");
    return;
  }

  speedTestRunning = !!st.running;
  if (speedTestRunning) {
    speedTestDismissed = false;
    btn.textContent = "⏹ 停测";
    btn.className = "corner-chip testing";
  } else {
    btn.textContent = "🚀 测速";
    btn.className = "corner-chip";
  }

  if (speedTestDismissed && !speedTestRunning) {
    bar.classList.add("hidden");
    return;
  }

  bar.classList.remove("hidden");
  const titleEl = document.getElementById("stTitle");
  const nodeEl = document.getElementById("stNode");
  const speedEl = document.getElementById("stSpeed");
  const fillEl = document.getElementById("stProgFill");
  const detailEl = document.getElementById("stDetail");

  nodeEl.textContent = st.node || "";
  const pct = st.duration_ms > 0 ? Math.min(100, (st.elapsed_ms / st.duration_ms) * 100) : 0;

  if (st.phase === "probing") {
    titleEl.textContent = "探测测速节点";
    speedEl.textContent = "...";
    fillEl.style.width = "12%";
    detailEl.textContent = "正在建立 HTTP/1.1 连接...";
  } else if (st.phase === "testing") {
    titleEl.textContent = "多线程测速中";
    speedEl.textContent = `${fmtBytes(st.current_bps)}/s`;
    fillEl.style.width = `${Math.max(8, pct).toFixed(1)}%`;
    detailEl.textContent = `均速 ${fmtBytes(st.avg_bps)}/s · 峰值 ${fmtBytes(st.peak_bps)}/s · ${st.active_threads}T · 已测 ${fmtBytes(st.downloaded_bytes)} (${(st.elapsed_ms / 1000).toFixed(1)}s)`;
  } else if (st.phase === "done") {
    titleEl.textContent = "测速完成";
    speedEl.textContent = `${fmtBytes(st.avg_bps)}/s`;
    fillEl.style.width = "100%";
    detailEl.textContent = `平均 ${fmtBytes(st.avg_bps)}/s · 峰值 ${fmtBytes(st.peak_bps)}/s · 共拉取 ${fmtBytes(st.downloaded_bytes)}（未写盘）`;
  } else {
    titleEl.textContent = "测速失败";
    speedEl.textContent = "--";
    fillEl.style.width = "0%";
    detailEl.textContent = st.error ? friendlyError(st.error) : "无法连接测速节点";
  }
}

async function startEngine() {
  if (engineBusy) return;
  engineBusy = true;
  updateEngineHeaderUI(false);
  const errBox = document.getElementById("nativeErrBox");
  errBox.classList.add("hidden");
  try {
    const res = await sendBg({ type: "START_ENGINE", port: currentPort });
    if (res && res.resp && res.resp.token) {
      currentPort = res.resp.port || currentPort;
      cachedAuthToken = res.resp.token;
    }
    showToast("下载引擎已在后台静默启动（无黑窗）");
  } catch (err) {
    const msg = String(err.message || err);
    errBox.textContent = /native messaging host not found/i.test(msg)
      ? "找不到本机引擎。请在固定目录重新运行 33Turbo.exe，或到设置中重新下载。"
      : "启动失败：" + msg;
    errBox.classList.remove("hidden");
    showToast("启动引擎失败", true);
  } finally {
    engineBusy = false;
    await refresh();
  }
}

async function stopEngine() {
  if (engineBusy) return;
  engineBusy = true;
  updateEngineHeaderUI(true);
  try {
    await sendBg({ type: "STOP_ENGINE", port: currentPort });
    cachedAuthToken = "";
    cachedEngineConfig = null;
    showToast("下载引擎已停止");
  } catch (err) {
    showToast(`停止失败：${err.message || err}`, true);
  } finally {
    engineBusy = false;
    await refresh();
  }
}

// Tab switching
for (const tabBtn of document.querySelectorAll(".tab")) {
  tabBtn.addEventListener("click", () => {
    document.querySelectorAll(".tab").forEach((b) => b.classList.remove("active"));
    document.querySelectorAll(".tab-pane").forEach((p) => p.classList.remove("active"));
    tabBtn.classList.add("active");
    document.getElementById(`tab-${tabBtn.dataset.tab}`).classList.add("active");
    if (tabBtn.dataset.tab === "media") scanVisibleStreams();
  });
}

document.getElementById("refreshMediaBtn").addEventListener("click", refreshTabMedia);
document.getElementById("clearMediaBtn").addEventListener("click", async () => {
  if (activeTabId === null) return;
  await sendBg({ type: "CLEAR_TAB_MEDIA", tabId: activeTabId }).catch(() => {});
  hlsInspectCache.clear();
  mediaChoices.clear();
  refreshTabMedia();
});

document.getElementById("mediaList").addEventListener("click", async (e) => {
  const btn = e.target.closest("button[data-mact]");
  if (!btn) return;
  await downloadMedia(btn,false);
});
async function downloadMedia(btn,batch){
  const idx = parseInt(btn.dataset.idx, 10);
  const item = detectedMediaItems[idx];
  if (!item) return;

  if (btn.dataset.mact === "inspect") return inspectStream(item);
  if (isStream(item)) {
    const entry = hlsInspectCache.get(item.url);
    if (entry?.pending) await entry.pending;
    const needsChoice = byId("qualityPref").value || mediaChoices.has(item.url);
    if (!entry && needsChoice) await inspectStream(item);
    if (hlsInspectCache.get(item.url)?.error && needsChoice) {
      await inspectStream(item);
      if (!hlsInspectCache.get(item.url)?.info) {
        showToast("暂时读不到画质，下载还没开始。请稍后再试。", true);
        return false;
      }
    }
    if (hlsInspectCache.get(item.url)?.info?.drm_protected) {
      showToast("此视频受版权保护，无法下载。"); return false;
    }
  }
  const { variant: selectedTrack, audio, ai } = tracksFor(item);
  const act = btn.dataset.mact === "download" && selectedTrack
    ? (item.kind === "dash" ? "dl-dash-variant" : "dl-variant") : btn.dataset.mact;
  let targetUrl = item.url;
  let audioUrl = item.audioUrl || null;
  let variantId = null;
  let suggestedName = readableName(item,mediaFacts(item),true);
  if (act === "dl-variant") {
    const vidx = tracksFor(item).vi;
    const insp = hlsInspectCache.get(item.url);
    const variant = insp?.info?.variants?.[vidx];
    if (!variant) return;
    targetUrl = variant.url;
    audioUrl = variant.audio_url || null;

  } else if (act === "dl-dash-variant") {
    const vidx = tracksFor(item).vi;
    const insp = hlsInspectCache.get(item.url);
    const variant = insp?.info?.variants?.[vidx];
    if (!variant) return;
    variantId = audio[ai] ? "tracks:" + JSON.stringify([variant.id, audio[ai].id]) : variant.id;

  }

  const expected=item.kind==="dash" ? /\.mpd$/i : /\.m3u8?$/i;
  const extensionless=isStream(item) && (!expected.test(new URL(targetUrl).pathname) ||
    (audioUrl && !expected.test(new URL(audioUrl).pathname)));
  if (extensionless && /^1\.[0-5]\./.test(engineVersion)) {
    showToast("此视频需要新版引擎。请在设置里检查更新后重试。");return false;
  }
  const onlyAudio=act==="audio";
  if(onlyAudio){
    targetUrl=audio[ai]?.url||audioUrl;
    suggestedName=(suggestedName||"audio").replace(/\.[^.]+$/,"")+".m4a";
    audioUrl=null;
  }
  try {
    await sendBg({
      type: "DOWNLOAD_MEDIA",
      url: targetUrl,
      audioUrl: onlyAudio?null:audio[ai]?.url || audioUrl,
      backups: onlyAudio?audio[ai]?.backups:item.backups,
      audioBackups: audio[ai]?.backups,
      variantId,
      manifestKind: isStream(item) ? item.kind : null,
      filename: suggestedName,
      referer: item.referer,
      extraHeaders: new URL(targetUrl).origin===new URL(item.url).origin ? item.extraHeaders : null,
      port: currentPort
    });
    if(batch)return true;
    showToast(
      audioUrl || (item.kind === "dash" && audio.length)
        ? "已开始下载，完成后会自动把画面和声音合成一个视频"
        : "已开始下载，可在「下载任务」查看进度"
    );
    // Switch to Tasks tab automatically so user sees live progress immediately!
    document.querySelectorAll(".tab").forEach((b) => b.classList.toggle("active", b.dataset.tab === "tasks"));
    document.querySelectorAll(".tab-pane").forEach((p) => p.classList.toggle("active", p.id === "tab-tasks"));
    refresh();
  } catch (err) {
    showToast(`启动媒体下载失败：${err.message || err}`, true);
  }
}

document.getElementById("toggleSiteBtn").addEventListener("click", async () => {
  if (!activeTabHost) return;
  const blocked = isHostInList(activeTabHost, currentBlacklist);
  if (blocked) {
    currentBlacklist = currentBlacklist.filter((d) => {
      const clean = String(d || "").trim().toLowerCase();
      return clean && activeTabHost !== clean && !activeTabHost.endsWith("." + clean);
    });
    showToast(`已恢复接管 ${activeTabHost}`);
  } else {
    currentBlacklist = [...currentBlacklist, activeTabHost];
    showToast(`已将 ${activeTabHost} 设为不接管（改走浏览器原生下载）`);
  }
  document.getElementById("blacklistDomains").value = currentBlacklist.join("\n");
  await chrome.storage.local.set({ blacklistDomains: currentBlacklist });
  renderSiteQuickBar();
});

document.getElementById("toggleEngineBtn").addEventListener("click", () => {
  if (engineOnline) stopEngine();
  else startEngine();
});
const updateChoice = document.getElementById("autoUpdate");
chrome.storage.local.get("autoUpdate").then(({ autoUpdate = true }) => { updateChoice.checked = autoUpdate; });
updateChoice.addEventListener("change", () => chrome.storage.local.set({ autoUpdate: updateChoice.checked }));
document.getElementById("checkUpdate").addEventListener("click", async () => {
  const output = document.getElementById("updateResult");
  output.textContent = "正在检查…";
  try {
    output.textContent = (await sendBg({ type: "CHECK_UPDATE" })).message;
  } catch (err) { output.textContent = err.message; }
});
document.getElementById("reinstall").addEventListener("click", () => document.getElementById("downloadEngineBtn").click());
document.getElementById("repairHost").addEventListener("click", async () => {
  try {
    const result = await sendBg({ type: "REPAIR_HOST", port: currentPort });
    currentPort = result.resp.port || currentPort;
    cachedAuthToken = result.resp.token || "";
    await refresh();
    showToast(engineOnline ? "连接已恢复" : "请重新运行 33Turbo.exe");
  } catch { showToast("请下载并运行最新版 33Turbo.exe 修复注册", true); }
});
document.getElementById("bigStartBtn").addEventListener("click", startEngine);
document.getElementById("downloadEngineBtn").addEventListener("click", () => {
  const directUrl = "https://github.com/SELER33/33Turbo/releases/latest/download/33Turbo.exe";
  if (chrome.downloads && chrome.downloads.download) {
    chrome.downloads.download(
      { url: directUrl, filename: "33Turbo.exe", conflictAction: "uniquify", saveAs: false },
      () => {
        if (chrome.runtime.lastError) {
          window.open("https://github.com/SELER33/33Turbo/releases/latest", "_blank", "noopener");
        } else {
          showToast("正在下载 33Turbo.exe，完成后点击右上角运行一次即可安装");
        }
      }
    );
  } else {
    window.open(directUrl, "_blank", "noopener");
  }
});
document.getElementById("cfgProxyMode").addEventListener("change", toggleCustomProxyVisibility);
document.getElementById("syncToBrowserDownloads").addEventListener("change", updateHandoverSubToggle);
document.getElementById("cancelRefreshBtn").addEventListener("click", async () => {
  await sendBg({ type: "CANCEL_URL_REFRESH" }).catch(() => {});
  refreshUrlCaptureBanner();
});

document.getElementById("batchModeBtn").addEventListener("click", () => {
  const existing = document.getElementById("manualUrl").value.trim();
  setBatchMode(true, existing ? existing + "\n" : "");
});
document.getElementById("batchCancelBtn").addEventListener("click", () => setBatchMode(false));
document.getElementById("batchUrls").addEventListener("input", updateBatchCount);

// Auto-expand into batch mode if user pastes multi-line URLs into the single input
document.getElementById("manualUrl").addEventListener("paste", (e) => {
  const pasted = (e.clipboardData || window.clipboardData)?.getData("text") || "";
  if (/[\r\n]/.test(pasted.trim()) && /https?:\/\//i.test(pasted)) {
    e.preventDefault();
    setBatchMode(true, pasted.trim());
  }
});

document.getElementById("batchGoBtn").addEventListener("click", async () => {
  const urls = parseBatchUrls(document.getElementById("batchUrls").value);
  if (!urls.length) {
    showToast("未识别到有效的 http:// 或 https:// 链接", true);
    return;
  }
  const threads = Math.max(1, Math.min(64, parseInt(document.getElementById("manualThreads").value, 10) || 32));
  try {
    if (!engineOnline) {
      await startEngine();
      if (!engineOnline) return;
    }
    const syncBrowser = document.getElementById("syncToBrowserDownloads").checked;
    const directOver1GB = document.getElementById("directWriteOver1GB").checked;
    if(!confirmDuplicates(urls))return;
    const res = await apiFetch("/api/tasks/batch", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        urls,
        threads,
        browser_handover: syncBrowser,
        handover_max_bytes: directOver1GB ? ONE_GIB : 0
      })
    });
    if (!res.ok) {
      const e = await res.json().catch(() => ({}));
      showToast(e.error || "批量创建任务失败", true);
      return;
    }
    const data = await res.json();
    sendBg({ type: "WATCH_HANDOVER", port: currentPort }).catch(() => {});
    document.getElementById("batchUrls").value = "";
    setBatchMode(false);
    showToast(`已批量入队 ${data.count || urls.length} 个任务（按最大并发数排队）`);
    refresh();
  } catch (err) {
    showToast(`批量请求失败：${err.message || err}`, true);
  }
});

document.getElementById("filterPills").addEventListener("click", (e) => {
  const pill = e.target.closest("button[data-filter]");
  if (!pill) return;
  taskFilter = pill.dataset.filter;
  document.querySelectorAll("#filterPills .fpill").forEach((b) => b.classList.toggle("active", b === pill));
  refresh();
});

document.getElementById("taskSearch").addEventListener("input", (e) => {
  taskSearchQuery = e.target.value || "";
  refresh();
});

function confirmDuplicates(urls){
  const requested=new Set(urls);
  const matches=latestTasks.filter(t=>requested.has(t.url) && (t.status==="paused" || (t.status==="finished" && t.file_exists!==false)));
  if(!matches.length)return true;
  return window.confirm("列表中已有相同链接的暂停任务或已保存文件。仍要重新下载吗？点取消可回到列表继续或打开文件。");
}
document.getElementById("goBtn").addEventListener("click", async () => {
  const urlInput = document.getElementById("manualUrl");
  const nameInput = document.getElementById("manualName");
  const url = urlInput.value.trim();
  if (!url || !confirmDuplicates([url])) return;
  const filename = nameInput.value.trim() || null;
  const threads = Math.max(1, Math.min(64, parseInt(document.getElementById("manualThreads").value, 10) || 32));

  try {
    if (!engineOnline) {
      await startEngine();
      if (!engineOnline) return;
    }
    const syncBrowser = document.getElementById("syncToBrowserDownloads").checked;
    const directOver1GB = document.getElementById("directWriteOver1GB").checked;
    const hash=byId("expectedHash").value.trim();
    const sources=byId("sources").value.trim();
    if((hash || sources) && !verifiedDownloads) return showToast("请先在设置中更新下载引擎，再使用校验功能",true);
    if((hash || sources) && !/^[0-9a-f]{64}$/i.test(hash))return showToast("请填入发布者提供的 64 位文件校验值",true);
    const res = await apiFetch("/api/tasks", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        url,
        filename,
        threads,
        sha256: byId("expectedHash").value.trim() || null,
        mirrors: byId("sources").value.split(/\s+/).filter(Boolean),
        speed_limit_bps: Math.round(Number(byId("taskCap").value)*1048576)||undefined,
        user_agent: navigator.userAgent,
        browser_handover: syncBrowser,
        handover_max_bytes: directOver1GB ? ONE_GIB : 0
      })
    });
    if (!res.ok) {
      const e = await res.json().catch(() => ({}));
      showToast(e.error || "创建任务失败", true);
      return;
    }
    sendBg({ type: "WATCH_HANDOVER", port: currentPort }).catch(() => {});
    byId("expectedHash").value = byId("sources").value = byId("taskCap").value = "";
    urlInput.value = "";
    nameInput.value = "";
    showToast("已开始多线程高速下载");
    refresh();
  } catch (err) {
    showToast(`请求失败：${err.message || err}`, true);
  }
});

document.getElementById("clearFinishedBtn").addEventListener("click", async () => {
  if (!engineOnline) return;
  await apiFetch("/api/tasks/clear", { method: "POST" }).catch(() => {});
  refresh();
});

document.getElementById("speedTestBtn").addEventListener("click", async () => {
  try {
    if (speedTestRunning) {
      await apiFetch("/api/speedtest/stop", { method: "POST" });
      refresh();
      return;
    }
    if (!engineOnline) {
      await startEngine();
      if (!engineOnline) return;
    }
    speedTestDismissed = false;
    await apiFetch("/api/speedtest/start", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({})
    });
    refresh();
  } catch (err) {
    showToast(`测速启动失败：${err.message || err}`, true);
  }
});

document.getElementById("stCloseBtn").addEventListener("click", async () => {
  speedTestDismissed = true;
  if (speedTestRunning && engineOnline) {
    await apiFetch("/api/speedtest/stop", { method: "POST" }).catch(() => {});
  }
  document.getElementById("speedTestBar").classList.add("hidden");
});

document.getElementById("taskList").addEventListener("click", async (e) => {
  const btn = e.target.closest("button[data-act]");
  if (!btn) return;
  const { id, act, url, name } = btn.dataset;
  if(act==="delete" || act==="cancel"){
    const t=latestTasks.find(t=>t.id===id);
    if(t && (t.resumable || ["running","handover","paused"].includes(t.status)) &&
      !window.confirm("确定要"+(act==="delete"?"删除":"取消")+"这个任务吗？已下载的进度会被清除，之后需要重新下载。"))return;
  }
  if (act === "diagnose") {
    const code = btn.dataset.code;
    if (!code) return;
    try {
      await navigator.clipboard.writeText(code);
      showToast("已复制错误码 " + code);
    } catch {
      showToast("无法复制，请手动选中下方错误码。", true);
    }
    return;
  }
  if(act==="priority"){
    const r=await apiFetch("/api/tasks/"+encodeURIComponent(id)+"/priority",{method:"POST"});
    if(r.ok) byId("sortTasks").value="";
    showToast(r.ok?"已排到最前面":"未能确认顺序，请查看任务列表。",!r.ok);
    await refresh();
    return;
  }
  if(act==="hash"){
    btn.disabled=true;
    showToast("正在读取本地文件…");
    try {
      const r=await apiFetch("/api/tasks/"+encodeURIComponent(id)+"/hash",{method:"POST"});
      if(!r.ok)throw Error();
      byId("hashResult").value=(await r.json()).sha256;
      byId("hashPanel").hidden=false;
      byId("closeHash").onclick=()=>byId("hashPanel").hidden=true;
      byId("copyHash").onclick=()=>navigator.clipboard.writeText(byId("hashResult").value).then(()=>showToast("已复制")).catch(()=>byId("hashResult").select());
    } catch {showToast("无法读取文件，请检查它是否已移动",true);}
    return;
  }
  if (act === "open-referer" && url) {
    chrome.tabs.create({ url });
    return;
  }
  if (act === "auto-refresh-url") {
    try {
      await sendBg({ type: "START_URL_REFRESH", taskId: id, filename: name, referer: url, port: currentPort });
      refreshUrlCaptureBanner();
    } catch (err) {
      showToast(`启动捕获失败：${err.message || err}`, true);
    }
    return;
  }
  if (act === "toggle-replace") {
    openReplaceBoxTaskId = openReplaceBoxTaskId === id ? null : id;
    refresh();
    return;
  }
  if (act === "submit-replace") {
    const input = document.querySelector(`.replace-url-input[data-id="${id}"]`);
    const newUrl = input ? input.value.trim() : "";
    if (!newUrl) return;
    try {
      const res = await apiFetch(`/api/tasks/${id}/replace-url`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ url: newUrl, user_agent: navigator.userAgent })
      });
      if (!res.ok) {
        const body = await res.json().catch(() => ({}));
        showToast(body.error || `换链失败 (HTTP ${res.status})`, true);
      } else {
        openReplaceBoxTaskId = null;
        sendBg({ type: "WATCH_HANDOVER", port: currentPort }).catch(() => {});
        showToast("已验证新链接，正在从断点续传");
      }
    } catch (err) {
      showToast(`换链请求失败：${err.message || err}`, true);
    }
    refresh();
    return;
  }
  try {
    let res = null;
    if (act === "browser-retry") {
      btn.disabled = true;
      try {
        await sendBg({type:"BROWSER_RETRY",taskId:id});
        showToast("已交给浏览器重新下载，原任务仍保留。");
      } finally { btn.disabled = false; }
      return;
    }
    if (act === "pause") res = await apiFetch(`/api/tasks/${id}/pause`, { method: "POST" });
    else if (act === "start-now") {
      res = await apiFetch(`/api/tasks/${id}/start-now`, { method: "POST" });
      if (res.ok) showToast("已插队立即开始下载");
    } else if (act === "resume") {
      res = await apiFetch(`/api/tasks/${id}/resume`, { method: "POST" });
      if (res.ok) {
        sendBg({ type: "WATCH_HANDOVER", port: currentPort }).catch(() => {});
        showToast("已恢复断点续传");
      }
    } else if (act === "cancel") res = await apiFetch(`/api/tasks/${id}/cancel`, { method: "POST" });
    else if (act === "retry") {
      res = await apiFetch(`/api/tasks/${id}/retry`, { method: "POST" });
      if (res.ok) {
        sendBg({ type: "WATCH_HANDOVER", port: currentPort }).catch(() => {});
        showToast("已重新发起下载");
      }
    } else if (act === "open-file") res = await apiFetch(`/api/tasks/${id}/open-file`, { method: "POST" });
    else if (act === "open") res = await apiFetch(`/api/tasks/${id}/open-folder`, { method: "POST" });
    else if (act === "delete") res = await apiFetch(`/api/tasks/${id}`, { method: "DELETE" });

    if (res && !res.ok) {
      const body = await res.json().catch(() => ({}));
      showToast(body.error || `操作失败 (HTTP ${res.status})`, true);
    }
  } catch (err) {
    showToast(`请求失败：${err.message || err}`, true);
  }
  refresh();
});



document.getElementById("saveAllBtn").addEventListener("click", async () => {
  const enabled = document.getElementById("enabled").checked;
  const autoStartOnDownload = document.getElementById("autoStartOnDownload").checked;
  const preClickIntercept = document.getElementById("preClickIntercept").checked;
  const syncToBrowserDownloads = document.getElementById("syncToBrowserDownloads").checked;
  const directWriteOver1GB = document.getElementById("directWriteOver1GB").checked;
  const interceptMode = document.getElementById("interceptMode").value;
  const domains = document
    .getElementById("domains")
    .value.split(/\r?\n/)
    .map((d) => d.trim().toLowerCase())
    .filter(Boolean);
  const blacklistDomains = document
    .getElementById("blacklistDomains")
    .value.split(/\r?\n/)
    .map((d) => d.trim().toLowerCase())
    .filter(Boolean);
  const excludeExtensions = document
    .getElementById("excludeExtensions")
    .value.split(/[,，\s]+/)
    .map((x) => x.trim().toLowerCase())
    .filter(Boolean)
    .map((x) => (x.startsWith(".") ? x : "." + x));
  const port = Math.max(1024, Math.min(65535, parseInt(document.getElementById("extPort").value, 10) || 17890));
  const threads = Math.max(1, Math.min(64, parseInt(document.getElementById("cfgThreads").value, 10) || 32));
  const maxConcurrent = Math.max(1, Math.min(10, parseInt(document.getElementById("cfgConcurrent").value, 10) || 3));

  currentPort = port;
  currentBlacklist = blacklistDomains;
  document.getElementById("manualThreads").value = threads;
  await chrome.storage.local.set({
    settingsVersion: SETTINGS_VERSION,
    completion:byId("completion").checked,
    enabled,
    autoStartOnDownload,
    preClickIntercept,
    smallFilesInBrowser: byId("smallFilesInBrowser").checked,
    browserFallback: byId("browserFallback").checked,
    syncToBrowserDownloads,
    directWriteOver1GB,
    interceptMode,
    domains,
    blacklistDomains,
    excludeExtensions,
    port,
    threads
  });
  renderSiteQuickBar();

  if (engineOnline && cachedEngineConfig) {
    const nextCfg = {
      ...cachedEngineConfig,
      classify:byId("classify").checked,
      port,
      download_dir: document.getElementById("cfgDir").value.trim(),
      default_threads: threads,
      max_concurrent_tasks: maxConcurrent,
      speed_limit_bps: Math.round((parseFloat(document.getElementById("cfgSpeed").value) || 0) * 1048576),
      proxy_mode: document.getElementById("cfgProxyMode").value,
      custom_proxy: document.getElementById("cfgCustomProxy").value.trim()
    };
    const res = await apiFetch("/api/config", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(nextCfg)
    });
    if (!res.ok) {
      const e = await res.json().catch(() => ({}));
      showToast(e.error || "扩展设置已保存，但引擎配置保存失败", true);
      return;
    }
    cachedEngineConfig = await res.json();
    const {dirs=[]}=await chrome.storage.local.get("dirs");
    await chrome.storage.local.set({dirs:[...new Set([cachedEngineConfig.download_dir,...dirs])].slice(0,6)});
  }
  showToast("全部设置已保存");
  refresh();
});

loadExtensionSettings().then(() => {
  async function tick(){ if(!document.hidden)await refresh();setTimeout(tick,refreshDelay); }
  tick();
});
