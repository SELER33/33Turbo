const test=require('node:test');
const assert=require('node:assert/strict');
const fs=require('node:fs'),os=require('node:os'),path=require('node:path');
const {spawnSync}=require('node:child_process');
const {pathToFileURL}=require('node:url');
const {setTimeout:delay}=require('node:timers/promises');
for(const [name,rel] of [['Chrome','Google/Chrome/Application/chrome.exe'],['Edge','Microsoft/Edge/Application/msedge.exe']]){
 test(name+' renders actual popup markup and exercises download, fallback and batch controls',async t=>{
 const exe=[process.env.ProgramFiles,process.env['ProgramFiles(x86)'],process.env.LOCALAPPDATA].filter(Boolean).map(base=>path.join(base,rel)).find(p=>fs.existsSync(p));
 if(!exe){if(process.env.REQUIRE_BROWSERS)assert.fail(name+' missing');return t.skip('not installed');}
 const dir=fs.mkdtempSync(path.join(os.tmpdir(),'33turbo-browser-'));
 t.after(async()=>{await delay(600);fs.rmSync(dir,{force:true,recursive:true,maxRetries:15,retryDelay:250});});
 const ext=path.resolve(__dirname,'../extension');
 for(const f of ['popup.js','popup.css','detector.js'])fs.copyFileSync(path.join(ext,f),path.join(dir,f));
 const html=fs.readFileSync(path.join(ext,'popup.html'),'utf8').replace('<script src="popup.js"></script>',`
 <script>
 const calls=[];
 window.chrome=window.chrome||{};
 chrome.storage={local:{get:()=>new Promise(()=>{})}};
 chrome.runtime={};
 chrome.downloads={download:(o,cb)=>{calls.push(o.url);cb()}};
 window.open=u=>calls.push(u);
 </script>
 <script src="popup.js"></script>
 <script>
 const btn=document.getElementById('downloadEngineBtn');
 btn.click(); chrome.runtime.lastError={message:"blocked"};btn.click();
 const urls=parseBatchUrls("https://example.org/[01-03].zip");
 document.getElementById('batchModeBtn').click();
 const base="https://github.com/SELER33/33Turbo/releases/latest";
 detectedMediaItems=[1080,720].map(p=>({kind:"av-mp4",url:"https://example.org/"+p,filename:"film_"+p+"p.mp4",label:"MP4",audioOptions:[{label:"128 kbps",url:"a"},{label:"64 kbps",url:"b"}]}));
 renderMediaList();
 const choose=field=>{const el=document.querySelector('[data-choice="'+field+'"]');el.value="1";el.dispatchEvent(new Event("change",{bubbles:true}));};
 choose("source");choose("audio");
 const ok=document.querySelectorAll("#mediaList .task").length===1&&document.querySelector("#mediaList button").dataset.idx==="1"&&tracksFor(detectedMediaItems[1]).ai===1;
 updateControls([{status:"running"}]);
 const all=document.getElementById("allToggle"), speed=document.getElementById("speedTestBtn");
 const placed=all.getBoundingClientRect().left>=speed.getBoundingClientRect().right&&all.textContent.includes("暂停");
 updateControls([{status:"paused"}]);
 if(placed&&all.textContent.includes("开始")&&ok&&calls.length===3&&calls[0]===base+"/download/33Turbo.exe"&&calls[2]===base&&urls.length===3&&urls[2].endsWith("03.zip")&&document.getElementById('batchUrls').getClientRects().length)document.body.dataset.smoke="passed";
 (async()=>{
   engineOnline=true;cachedEngineConfig={};engineKnown=true;
   chrome.runtime.getManifest=()=>({version:"1.6.0"});
   chrome.storage.local.set=async()=>{};
   const queue=["a","b","c"];
   apiFetch=async (route,opts)=>{
     if(route.endsWith("/move")){
       const {target,after}=JSON.parse(opts.body);
       const [id]=queue.splice(queue.indexOf(route.split("/")[3]),1);
       queue.splice(queue.indexOf(target)+Number(after),0,id);
     }
     return {ok:true,json:async()=>route==="/api/tasks"?queue.map(id=>({id,status:id==="c"?"paused":"queued",filename:id+".zip",downloaded:0})):route==="/api/health"?{version:"1.6.0"}:null};
   };
   await refresh();
   const rows=[...document.querySelectorAll("[data-queued]")];
   if(!rows[2].querySelector('[data-act="priority"]') || !rows[2].querySelector('[data-act="resume"]'))return;
   const dt=new DataTransfer();
   const fire=(node,type,y)=>node.dispatchEvent(new DragEvent(type,{bubbles:true,cancelable:true,clientY:y,dataTransfer:dt}));
   fire(rows[2].querySelector(".queue-grip"),"dragstart",0);
   const y=rows[0].getBoundingClientRect().top+1;
   fire(rows[0],"dragover",y);
   if(!rows[0].classList.contains("drop-before"))return;
   await refresh();
   if(!rows[2].isConnected)return;
   fire(rows[0],"drop",y);
   await Promise.resolve();await refresh();
   const controls=[...document.querySelectorAll(".btn-mini.control")];
   if(queue.join("")==="cab" && document.querySelector("[data-queued]").dataset.queued==="c" &&
      controls.length>=10 && controls.every(el=>getComputedStyle(el).backgroundColor!=="rgba(0, 0, 0, 0)")) document.body.dataset.queue="passed";
   const sent=[];
   sendBg=async msg=>{
     if(msg.type==="DOWNLOAD_MEDIA"){sent.push(msg);return {ok:true};}
     const variants=[1080,720].map(height=>({height,label:height+"p",url:msg.url+"/"+height,id:"v"+height}));
     return {info:{variants}};
   };
   detectedMediaItems=["hls","dash","video"].map(kind=>({kind,label:kind,filename:kind+".mp4",url:"https://example.org/"+kind}));
   byId("mediaTabBtn").click();
   renderMediaList();
   await Promise.all([...hlsInspectCache.values()].map(entry=>entry.pending));
   const rowsForVideo=()=>[...document.querySelectorAll('#mediaList [data-choice="video"]')];
   if(rowsForVideo().length!==2 || !document.querySelector('#mediaList [data-choice="source"]:disabled'))return;
   choose("video");
   byId("qualityPref").value="1080";
   byId("qualityPref").onchange();
   if(rowsForVideo().map(el=>el.value).join(",")!=="1,0")return;
   mediaBoxes().slice(0,2).forEach(b=>b.click());
   await byId("downloadPicked").onclick();
   if(sent[0]?.manifestKind!=="hls" || sent[1]?.manifestKind!=="dash")return;
   if(sent.length!==2 || sent[0].url!=="https://example.org/hls/720" || sent[1].variantId!=="v1080")return;
   rowsForVideo()[0].value="-1";
   rowsForVideo()[0].dispatchEvent(new Event("change",{bubbles:true}));
   if(rowsForVideo()[0].value==="0")document.body.dataset.qualities="passed";
   byId("minSize").value="10";
   detectedMediaItems[0].size=4096;
   detectedMediaItems[2].size=3000;
   renderMediaList();
   if(mediaBoxes().length!==2)return;
   byId("resetFilters").click();
   detectedMediaItems[2].active=true;
   renderMediaList();
   if(!byId("mediaList").firstElementChild.classList.contains("playing"))return;
   byId("filterMore").click();
   if(byId("mediaMore").hidden || byId("mediaList").scrollWidth>byId("mediaList").clientWidth+1)return;
   document.body.dataset.filters="passed";
 })();
 </script>
 <a href="https://cdn.example/demo.mp4">deep</a>
 <div id="embedded"></div>
 <script type="application/ld+json">{"@type":"VideoObject","contentUrl":"https://cdn.example/movie"}</script>
 <script>
 const records=[];
 let deep;
 chrome.runtime.id="test";
 chrome.runtime.onMessage={addListener(fn){deep=fn}};
 chrome.runtime.sendMessage=async msg=>{records.push(...msg.items)};
 chrome.storage.local.get=async()=>({mediaExcluded:[]});
 chrome.storage.onChanged={addListener(){}};
 byId("embedded").attachShadow({mode:"open"}).innerHTML='<a href="https://cdn.example/a.mpd">media</a>';
 </script>
 <script src="detector.js"></script>
 <script>
 deep({type:"SCAN_MEDIA_FRAME",deep:true},{id:"test"},()=>{
   if(["demo.mp4","movie","a.mpd"].every(s=>records.some(x=>x.url.endsWith(s))))document.body.dataset.discovery="passed";
 });
 </script>`);
 const file=path.join(dir,'test.html');fs.writeFileSync(file,html);
 const r=spawnSync(exe,['--headless=new','--no-first-run','--no-default-browser-check','--disable-background-networking','--disable-sync','--disable-extensions','--user-data-dir='+path.join(dir,'profile'),'--dump-dom',pathToFileURL(file).href],{encoding:'utf8',timeout:35000,windowsHide:true,maxBuffer:4*1024*1024});
 assert.equal(r.status,0,r.error?.message||r.stderr.slice(-240));
 assert.ok(r.stdout.trim(),name+' returned no test page');
 assert.ok(r.stdout.includes('data-discovery="passed"'),'Page discovery failed in '+name);
 assert.ok(r.stdout.includes('data-filters="passed"'),'Filters and active video failed in '+name);
 assert.ok(r.stdout.includes('data-queue="passed"'),'Queue drag failed in '+name);
 assert.ok(r.stdout.includes('data-qualities="passed"'),'Individual media quality selection failed in '+name);
 assert.ok(r.stdout.includes('data-smoke="passed"'),'Popup assertions failed in '+name);
 });
}
