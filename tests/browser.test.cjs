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
 for(const f of ['popup.js','popup.css'])fs.copyFileSync(path.join(ext,f),path.join(dir,f));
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
 </script>`);
 const file=path.join(dir,'test.html');fs.writeFileSync(file,html);
 const r=spawnSync(exe,['--headless=new','--no-first-run','--no-default-browser-check','--disable-background-networking','--disable-sync','--disable-extensions','--user-data-dir='+path.join(dir,'profile'),'--dump-dom',pathToFileURL(file).href],{encoding:'utf8',timeout:35000,windowsHide:true,maxBuffer:4*1024*1024});
 assert.equal(r.status,0,r.error?.message||r.stderr.slice(-240));
 assert.ok(r.stdout.includes('data-smoke="passed"'),'Popup assertions failed in '+name);
 });
}
