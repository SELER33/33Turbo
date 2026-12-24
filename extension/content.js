// 33Turbo lightweight pre-click interceptor (zero shortcuts, zero UI clutter).
// Intercepts high-confidence static file links before Chrome sends the first GET,
// preventing one-time signed URLs from being consumed before the Rust engine connects.
(() => {
  const STATIC_DOWNLOAD_EXTS = [
    ".tar.gz", ".tar.xz", ".tar.bz2", ".tar.zst",
    ".zip", ".7z", ".rar", ".tgz", ".gz", ".xz", ".bz2", ".zst",
    ".iso", ".img", ".dmg", ".vhd", ".vhdx",
    ".exe", ".msi", ".msix", ".apk", ".xapk", ".deb", ".rpm", ".pkg", ".appimage",
    ".bin", ".gguf", ".safetensors", ".ckpt", ".onnx", ".whl"
  ];
  const WEB_VIEW_PATH_RE = /\/(blob|tree|commit|commits|pull|issues|wiki|edit)\//i;

  let cfg = {
    enabled: true,
    preClickIntercept: true,
    interceptMode: "all",
    domains: [],
    blacklistDomains: [],
    excludeExtensions: [".torrent", ".html", ".htm", ".m3u8"]
  };

  function syncSettings() {
    try {
      chrome.storage.local.get(cfg, (res) => {
        if (!chrome.runtime.lastError && res) {
          cfg = { ...cfg, ...res };
        }
      });
    } catch {}
  }

  syncSettings();
  try {
    chrome.storage.onChanged.addListener((changes, area) => {
      if (area !== "local") return;
      for (const key of Object.keys(cfg)) {
        if (changes[key]) cfg[key] = changes[key].newValue;
      }
    });
  } catch {}

  function matchesHostList(hostname, list) {
    if (!hostname || !Array.isArray(list)) return false;
    const h = hostname.toLowerCase();
    return list.some((d) => {
      const clean = String(d || "").trim().toLowerCase();
      return clean && (h === clean || h.endsWith("." + clean));
    });
  }

  function isLocalHost(hostname) {
    const h = (hostname || "").toLowerCase();
    return h === "127.0.0.1" || h === "localhost" || h === "::1" || h === "[::1]";
  }

  function hasExtension(pathname, extList) {
    const low = (pathname || "").toLowerCase();
    return (extList || []).some((raw) => {
      const ext = String(raw || "").trim().toLowerCase();
      if (!ext) return false;
      const dotted = ext.startsWith(".") ? ext : "." + ext;
      return low.endsWith(dotted);
    });
  }

  function isHighConfidenceDownloadLink(a, url) {
    if (url.protocol !== "http:" && url.protocol !== "https:") return false;
    if (isLocalHost(url.hostname)) return false;
    if (url.origin === location.origin && url.pathname === location.pathname && url.search === location.search) {
      return false;
    }
    if (matchesHostList(location.hostname, cfg.blacklistDomains) || matchesHostList(url.hostname, cfg.blacklistDomains)) {
      return false;
    }
    if (hasExtension(url.pathname, cfg.excludeExtensions)) {
      return false;
    }
    if (cfg.interceptMode === "domains" && !matchesHostList(url.hostname, cfg.domains)) {
      return false;
    }
    if (a.hasAttribute("download")) {
      return true;
    }
    if (WEB_VIEW_PATH_RE.test(url.pathname)) {
      return false;
    }
    return hasExtension(url.pathname, STATIC_DOWNLOAD_EXTS);
  }

  function triggerNativeFallback(a) {
    a.dataset.turbodlBypass = "1";
    try {
      a.click();
    } finally {
      setTimeout(() => {
        delete a.dataset.turbodlBypass;
      }, 0);
    }
  }

  let lastInterceptUrl = "";
  let lastInterceptAt = 0;

  document.addEventListener(
    "click",
    (e) => {
      // Security: ignore synthetic script-dispatched clicks (e.g. malicious page calling a.click())
      if (!e.isTrusted) return;
      if (!cfg.enabled || !cfg.preClickIntercept) return;
      if (e.defaultPrevented || e.button !== 0 || e.ctrlKey || e.shiftKey || e.metaKey || e.altKey) {
        return;
      }
      const a = e.target && e.target.closest ? e.target.closest("a[href]") : null;
      if (!a || a.dataset.turbodlBypass === "1") return;

      let url;
      try {
        url = new URL(a.href, location.href);
      } catch {
        return;
      }

      if (!isHighConfidenceDownloadLink(a, url)) return;

      const now = Date.now();
      if (url.href === lastInterceptUrl && now - lastInterceptAt < 500) {
        e.preventDefault();
        e.stopPropagation();
        return;
      }
      lastInterceptUrl = url.href;
      lastInterceptAt = now;

      e.preventDefault();
      e.stopPropagation();

      const explicitName = (a.getAttribute("download") || "").trim() || null;
      try {
        chrome.runtime.sendMessage(
          {
            type: "PRE_INTERCEPT_CLICK",
            url: url.href,
            filename: explicitName,
            referer: location.href
          },
          (resp) => {
            if (chrome.runtime.lastError || !resp || !resp.handled) {
              triggerNativeFallback(a);
            }
          }
        );
      } catch {
        triggerNativeFallback(a);
      }
    },
    true
  );

  // Bilibili page-level playinfo scanner: extracts all available DASH qualities + best audio track
  // directly from the page's embedded `window.__playinfo__` JSON (zero extra network calls).
  function scanBilibiliPlayinfo() {
    if (!/(^|\.)bilibili\.com$/i.test(location.hostname)) return;
    try {
      const scripts = document.scripts || [];
      let playinfo = null;
      for (let i = 0; i < scripts.length; i++) {
        const txt = scripts[i].textContent || "";
        const idx = txt.indexOf("window.__playinfo__=");
        if (idx === -1) continue;
        const jsonPart = txt.slice(idx + "window.__playinfo__=".length).trim().replace(/;$/, "");
        try {
          playinfo = JSON.parse(jsonPart);
          break;
        } catch {}
      }
      const dash = playinfo && playinfo.data && playinfo.data.dash;
      if (!dash || !Array.isArray(dash.video) || !Array.isArray(dash.audio) || !dash.audio.length) {
        return;
      }

      const bestAudio = dash.audio
        .slice()
        .sort((a, b) => (b.bandwidth || 0) - (a.bandwidth || 0))[0];
      const audioUrl = bestAudio && (bestAudio.baseUrl || bestAudio.base_url);
      if (!audioUrl) return;

      const qualityMap = {
        127: "8K 超高清",
        126: "杜比视界",
        125: "HDR 真彩",
        120: "4K 超清",
        116: "1080P 60帧",
        112: "1080P 高码率",
        80: "1080P 高清",
        64: "720P 高清",
        32: "480P 清晰",
        16: "360P 流畅"
      };
      const codecName = (v) => {
        if (v.codecid === 7 || /avc1/i.test(v.codecs || "")) return "H.264";
        if (v.codecid === 12 || /hev1|hvc1/i.test(v.codecs || "")) return "HEVC";
        if (v.codecid === 13 || /av01/i.test(v.codecs || "")) return "AV1";
        return "";
      };

      // Pick best codec per quality id (prefer H.264/AVC for widest player compatibility)
      const byQuality = new Map();
      for (const v of dash.video) {
        const vUrl = v.baseUrl || v.base_url;
        if (!vUrl || !v.id) continue;
        const prev = byQuality.get(v.id);
        const isAvc = v.codecid === 7 || /avc1/i.test(v.codecs || "");
        const prevAvc = prev && (prev.codecid === 7 || /avc1/i.test(prev.codecs || ""));
        if (!prev || (isAvc && !prevAvc) || (isAvc === prevAvc && (v.bandwidth || 0) > (prev.bandwidth || 0))) {
          byQuality.set(v.id, v);
        }
      }

      const cleanTitle = (document.title || "bilibili_video")
        .replace(/_哔哩哔哩_bilibili$/i, "")
        .replace(/[<>:"/\\|?*\x00-\x1f]/g, "_")
        .trim() || "bilibili_video";
      const dur = Number(dash.duration) || 0;
      const items = [];
      for (const v of Array.from(byQuality.values()).sort((a, b) => (b.id || 0) - (a.id || 0))) {
        const vUrl = v.baseUrl || v.base_url;
        const qName = qualityMap[v.id] || `${v.height || ""}P`;
        const codec = codecName(v);
        const estBytes = dur > 0 ? Math.round((((v.bandwidth || 0) + (bestAudio.bandwidth || 0)) / 8) * dur) : 0;
        items.push({
          key: `bili-pi:${location.pathname}:${v.id}`,
          url: vUrl,
          audioUrl,
          groupTitle: cleanTitle + "|" + location.pathname,
          backups: v.backupUrl || v.backup_url,
          audioOptions: dash.audio.slice().sort((a,b)=>(b.bandwidth||0)-(a.bandwidth||0)).filter(a => a.baseUrl || a.base_url).map(a => ({
            url: a.baseUrl || a.base_url, backups: a.backupUrl || a.backup_url,
            label: [a.bandwidth ? Math.round(a.bandwidth / 1000) + " kbps" : "音轨 " + a.id, a.codecs].filter(Boolean).join(" ")
          })),
          kind: "av-mp4",
          label: codec ? `有声 MP4 · ${qName} (${codec})` : `有声 MP4 · ${qName}`,
          quality: qName,
          filename: `${cleanTitle}_${qName}.mp4`,
          size: estBytes,
          referer: location.href,
          extraHeaders: { origin: "https://www.bilibili.com" }
        });
      }

      if (items.length > 0) {
        chrome.runtime.sendMessage({ type: "REPORT_PAGE_MEDIA", items }).catch?.(() => {});
      }
    } catch {}
  }

  if (/(^|\.)bilibili\.com$/i.test(location.hostname)) {
    let scanTimer;
    document.addEventListener("loadedmetadata",()=>{
      clearTimeout(scanTimer);
      scanTimer=setTimeout(scanBilibiliPlayinfo,350);
    },true);
  }
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", () => setTimeout(scanBilibiliPlayinfo, 300), { once: true });
  } else {
    setTimeout(scanBilibiliPlayinfo, 300);
  }
})();
