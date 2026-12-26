// Runs in each permitted document's isolated world, without replacing site APIs.
(() => {
  const MAX_RESULTS = 96;
  const blocked = hosts => {
    const top = location.ancestorOrigins?.[location.ancestorOrigins.length - 1];
    let parent="";
    try { if (top) parent=new URL(top).hostname; } catch {}
    return hosts.includes(location.hostname) || hosts.includes(parent);
  };
  let enabled = false;
  let timer, observer;
  let page = location.href;
  let navigationStart = 0;
  function updatePage() {
    if (page===location.href) return;
    page=location.href;
    navigationStart=performance.now();
  }
  const thumbs = new WeakMap();
  const samples = new WeakMap();
  const fps = new WeakMap();
  const mediaSelector = "video,audio";
  const extension = /\.(?:m3u8?|mpd|mp4|m4v|mkv|mov|webm|flv|ogv|mp3|wav|aac|m4a|opus|flac|ogg)(?:[?#]|$)/i;
  const http = raw => {
    if (!raw || typeof raw !== "string" || raw.length > 8192) return "";
    try {
      const u = new URL(raw, document.baseURI);
      if (!/^https?:$/.test(u.protocol) || u.username || u.password) return "";
      u.hash = "";
      return u.href;
    } catch { return ""; }
  };
  function post(items, blob) {
    if (!enabled || (!items.length && !blob)) return;
    return chrome.runtime.sendMessage({type:"REPORT_PAGE_MEDIA", items, blob, page:location.href}).catch(()=>{});
  }
  let coverBudget = 0;
  function cover(el) {
    if (el.tagName !== "VIDEO" || !el.videoWidth || el.readyState < 2) return "";
    const cached = thumbs.get(el);
    if (cached?.src === el.currentSrc) return cached.data;
    if (coverBudget<=0) return "";
    coverBudget--;
    let data = "";
    try {
      const canvas = document.createElement("canvas");
      canvas.width = 144;
      canvas.height = Math.max(1, Math.min(108, Math.round(144 * el.videoHeight / el.videoWidth)));
      canvas.getContext("2d").drawImage(el, 0, 0, canvas.width, canvas.height);
      data = canvas.toDataURL("image/webp", 0.62);
    } catch { /* A cross-origin player may not expose its pixels. */ }
    thumbs.set(el,{src:el.currentSrc,data});
    return data;
  }
  function metadata(el) {
    const active = !el.paused && !el.ended;
    const kind = el.tagName === "AUDIO" ? "audio" : "video";
    const audio = el.audioTracks?.length || el.webkitAudioDecodedByteCount>0 ? "yes" :
      el.audioTracks && el.readyState>=2 && kind==="video" ? "no" : "";
    return {
      title: (el.title || el.getAttribute("aria-label") || document.title).slice(0,140),
      duration: Number.isFinite(el.duration) ? el.duration : 0,
      width: el.videoWidth || 0, height: el.videoHeight || 0, active,
      audio, kind, cover: cover(el), player: true, fps:fps.get(el)
    };
  }

  // Use explicit media declarations. Do not read cookies, page variables or executable scripts.
  function collect(deep) {
    if (!enabled) return;
    updatePage();
    const items = new Map();
    coverBudget = 6;
    let blob;
    function add(raw, info = {}, type = "") {
      const url = http(raw);
      if (!url || items.size >= MAX_RESULTS) return;
      const old = items.get(url);
      if (old && !info.active) return;
      items.set(url, {...info,url,type});
    }
    const roots = [document];
    if (deep) {
      let budget = 6000;
      for (const root of roots) {
        const walk = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
        for (let el; budget > 0 && (el=walk.nextNode()); budget--) {
          if (el.shadowRoot && roots.length < 32) roots.push(el.shadowRoot);
        }
        if (!budget) break;
      }
    }
    let limit = 1500;
    for (const root of roots) {
      for (const el of root.querySelectorAll(mediaSelector)) {
        if (--limit < 0 || items.size >= MAX_RESULTS) break;
        const url = el.currentSrc || el.getAttribute("src");
        const meta = metadata(el);
        if (url?.startsWith("blob:")) {
          if (!blob || meta.active) blob = meta;
        } else add(url,meta,el.getAttribute("type"));
        for (const src of el.querySelectorAll("source[src]")) {
          add(src.src,{kind:meta.kind,title:meta.title,quality:src.getAttribute("label") || src.getAttribute("size") || ""},src.type);
        }
      }
      if (!deep) continue;
      for (const el of root.querySelectorAll('a[href],meta[property^="og:video"],meta[property^="og:audio"],[data-src],[data-video-url],[data-hls],[data-mpd],link[as="video"],link[as="audio"],[itemprop="contentUrl"]')) {
        if (--limit < 0 || items.size >= MAX_RESULTS) break;
        const raw = el.dataset.videoUrl || el.dataset.hls || el.dataset.mpd || el.dataset.src || el.content || el.href;
        if (!raw || (el.tagName==="META" && /:(?:width|height|type)$/.test(el.getAttribute("property")||""))) continue;
        const type = el.dataset.hls ? "application/x-mpegurl" : el.dataset.mpd ? "application/dash+xml" : el.type || "";
        const property = el.getAttribute("property") || "";
        const typed = /^og:(video|audio)(?::(?:url|secure_url))?$/.exec(property)?.[1];
        if (typed || extension.test(raw) || /^(video|audio)\//i.test(type) || el.dataset.hls || el.dataset.mpd || el.dataset.videoUrl) {
          add(raw, {title:(el.title || el.getAttribute("aria-label") || "").slice(0,140),kind:typed || (el.dataset.videoUrl ? "video" : "")},type);
        }
      }
      // Match URL literals in inline player configuration. Never execute site scripts.
      let textBudget = 512 * 1024;
      for (const tag of root.querySelectorAll("script:not([src])")) {
        if (items.size>=MAX_RESULTS || textBudget<=0 || --limit<=0) break;
        if (tag.type?.includes("json")) continue;
        const text = (tag.textContent || "").slice(0,textBudget);
        textBudget-=text.length;
        if (!/m3u8|\.mpd|\.mp4|\.webm|\.m4a|\.mp3/i.test(text)) continue;
        const cleaned=text.replace(/\\\//g,"/").replace(/\\u0026/ig,"&").replace(/\\u002f/ig,"/");
        for (const match of cleaned.matchAll(/["']((?:https?:\/\/|\/)[^"'<>{}\s]{1,4096})["']/gi)) {
          if (--limit<=0 || items.size>=MAX_RESULTS) break;
          if (extension.test(match[1])) add(match[1]);
        }
      }
      let bytes = 0;
      for (const tag of root.querySelectorAll('script[type="application/ld+json"],script[type="application/json"]')) {
        if (--limit < 0 || (bytes+=tag.textContent.length)>524288) break;
        try {
          const stack = [JSON.parse(tag.textContent)];
          while (stack.length && --limit > 0 && items.size<MAX_RESULTS) {
            const obj = stack.pop();
            if (!obj || typeof obj!=="object") continue;
            const mediaType = String(obj["@type"] || obj.type || "");
            for (const [name,v] of Object.entries(obj)) {
              if (--limit < 0) break;
              if (v && typeof v==="object") { stack.push(v); continue; }
              if (!/^(?:contentUrl|file|src|url|hls|dash|playUrl|videoUrl|audioUrl|manifestUrl)$/i.test(name) || typeof v!=="string") continue;
              const typed = /^(?:VideoObject|AudioObject)$/i.test(mediaType) && name === "contentUrl";
              if (extension.test(v) || typed) add(v,{kind:typed ? (/audio/i.test(mediaType)?"audio":"video") : "",title:String(obj.name || obj.title || "").slice(0,140)},obj.encodingFormat);
            }
          }
        } catch {}
      }
    }
    if (deep) for (const entry of performance.getEntriesByType("resource").slice(-400).reverse()) {
      if (entry.startTime<navigationStart || entry.responseStatus >= 400) continue;
      if (extension.test(entry.name) || /^(?:audio|video)$/.test(entry.initiatorType))
        add(entry.name, {kind:entry.initiatorType, fromTiming:true},entry.contentType);
    }
    return post([...items.values()],blob);
  }
  function schedule() {
    if (!enabled || timer) return;
    timer = setTimeout(()=>{
      timer=null;
      if (!enabled) return;
      collect(false);
    }, 180);
  }
  function start() {
    if (observer || !enabled) return;
    observer = new MutationObserver(changes=>{
      if (timer) return;
      for (const ch of changes) {
        if (ch.target.matches?.("video,audio,source") ||
            [...ch.addedNodes].some(node=>node.matches?.("video,audio,source") || node.querySelector?.(mediaSelector))) {
          schedule();
          break;
        }
      }
    });
    observer.observe(document,{subtree:true,childList:true,attributes:true,attributeFilter:["src"]});
    schedule();
    scanBilibiliPlayinfo();
  }
  function configure(sites) {
    enabled = !blocked(sites || []);
    if (!enabled) { observer?.disconnect(); observer=null; clearTimeout(timer); timer=null; }
    else if (document.readyState!=="loading") start();
  }
  for (const ev of ["loadedmetadata","loadeddata","playing","pause","ended","emptied","resize"]) {
    document.addEventListener(ev,e=>{
      if (!enabled || !e.target.matches?.(mediaSelector)) return;
      const el=e.target;
      if (ev==="emptied") {thumbs.delete(el);fps.delete(el);samples.delete(el);}
      // Two bounded samples of decoded frames. No polling while idle or listening to audio.
      if (ev==="playing" && el.tagName==="VIDEO" && el.getVideoPlaybackQuality && !samples.has(el) && !fps.has(el)) {
        const sample={src:el.currentSrc,t:el.currentTime,n:el.getVideoPlaybackQuality().totalVideoFrames};
        samples.set(el,sample);
        setTimeout(()=>{
          if (samples.get(el)!==sample) return;
          samples.delete(el);
          if (!enabled || !el.isConnected || el.paused || sample.src!==el.currentSrc) return;
          const seconds=el.currentTime-sample.t;
          if (seconds<0.75 || Math.abs(seconds-1.6*el.playbackRate)>0.5) return;
          const rate=(el.getVideoPlaybackQuality().totalVideoFrames-sample.n)/seconds;
          if (rate>=5 && rate<=240) { fps.set(el,Math.round(rate)); schedule(); }
        },1600);
      }
      schedule();
    },true);
  }
  document.addEventListener("DOMContentLoaded",start,{once:true});
  window.addEventListener("pageshow",schedule);
  window.addEventListener("popstate",schedule);
  chrome.storage.local.get({mediaExcluded:[]}).then(cfg=>configure(cfg.mediaExcluded));
  chrome.storage.onChanged.addListener((changes, area)=>{
    if (area==="local" && changes.mediaExcluded) configure(changes.mediaExcluded.newValue);
  });
  chrome.runtime.onMessage.addListener((msg, sender, reply)=>{
    if (msg.type!=="SCAN_MEDIA_FRAME" || sender.id!==chrome.runtime.id) return;
    if (enabled) {
      Promise.all([collect(!!msg.deep), scanBilibiliPlayinfo()]).then(()=>reply({ok:true}),()=>reply({ok:false}));
      return true;
    }
    reply({ok:false});
  });
  // Bilibili page-level playinfo scanner: extracts all available DASH qualities + best audio track
  // directly from the page's embedded `window.__playinfo__` JSON (zero extra network calls).
  function scanBilibiliPlayinfo() {
    if (!enabled || !/(^|\.)bilibili\.com$/i.test(location.hostname)) return;
    try {
      const scripts = document.scripts || [];
      let playinfo = null;
      for (let i = 0; i < Math.min(120,scripts.length); i++) {
        const txt = scripts[i].textContent || "";
        if (txt.length>2097152) continue;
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
        if (items.length>=32) break;
        const vUrl = v.baseUrl || v.base_url;
        const qName = qualityMap[v.id] || `${v.height || ""}P`;
        const codec = codecName(v);
        const estBytes = dur > 0 ? Math.round((((v.bandwidth || 0) + (bestAudio.bandwidth || 0)) / 8) * dur) : 0;
        items.push({
          key: `bili-pi:${location.pathname}:${v.id}`,
          url: vUrl,
          audioUrl,
          groupTitle: cleanTitle + "|" + location.pathname + "|" + new URLSearchParams(location.search).get("p"),
          backups: v.backupUrl || v.backup_url,
          audioOptions: dash.audio.slice().sort((a,b)=>(b.bandwidth||0)-(a.bandwidth||0)).filter(a => a.baseUrl || a.base_url).slice(0,16).map(a => ({
            url: a.baseUrl || a.base_url, bandwidth: a.bandwidth, backups: a.backupUrl || a.backup_url,
            label: [a.bandwidth ? Math.round(a.bandwidth / 1000) + " kbps" : "音轨 " + a.id, a.codecs].filter(Boolean).join(" ")
          })),
          kind: "av-mp4",
          label: codec ? `有声 MP4 · ${qName} (${codec})` : `有声 MP4 · ${qName}`,
          quality: qName,
          title: cleanTitle, duration: dur, width: v.width, height: v.height, fps: v.frameRate || v.frame_rate,
          codecs: v.codecs, bandwidth: v.bandwidth, audio: "yes",
          filename: `${cleanTitle}_${qName}.mp4`,
          size: estBytes,
          referer: location.href,
          extraHeaders: { origin: "https://www.bilibili.com" }
        });
      }

      if (items.length > 0) {
        return post(items);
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
})();
