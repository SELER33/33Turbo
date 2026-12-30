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
    smallFilesInBrowser: false,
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
      // Let the original request reveal its size without a second GET or HEAD.
      if (!cfg.enabled || !cfg.preClickIntercept || cfg.smallFilesInBrowser) return;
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
})();
