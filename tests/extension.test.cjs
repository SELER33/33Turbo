const test = require('node:test');
const assert = require('node:assert/strict');
const vm = require('node:vm');
const fs = require('node:fs');
const path = require('node:path');
const read = file => fs.readFileSync(path.join(__dirname, '..', file), 'utf8');
const release = 'https://github.com/SELER33/33Turbo/releases/latest';
const installer = release + '/download/33Turbo.exe';
const bg = require('../extension/background.js');
const url = 'https://cdn.example.org/a.zip';

test('Repository, issue and release links point directly to 33Turbo', () => {
  for (const file of ['extension/popup.html','extension/popup.js','PRIVACY.md','README.md','README.en.md']) {
    assert.doesNotMatch(read(file), /github\.com\/SELER33\/turbo-dl\b/i);
  }
  assert.ok(read('extension/popup.html').includes('href="' + release + '"'));
  assert.ok(read('PRIVACY.md').includes('https://github.com/SELER33/33Turbo/issues'));
});
test('Embedded extension has matching version and both locale dictionaries', () => {
  const manifest = JSON.parse(read('extension/manifest.json'));
  assert.equal(manifest.version, read('Cargo.toml').match(/^version = "([^"]+)"/m)[1]);
  assert.equal(manifest.manifest_version, 3);
  const [en, zh] = ['en','zh_CN'].map(locale => JSON.parse(read('extension/_locales/'+locale+'/messages.json')));
  assert.deepEqual(Object.keys(en).sort(), Object.keys(zh).sort());
  for (const [,key] of JSON.stringify(manifest).matchAll(/__MSG_(\w+)__/g)) {
    for (const dict of [en,zh]) assert.ok(dict[key].message.trim());
  }
});
test('Media detection recognizes playlists and ignores loopback', () => {
  assert.equal(bg.detectMediaKind(url+'.m3u8?x=1','',0).kind,'hls');
  assert.equal(bg.detectMediaKind(url,'application/dash+xml',0).kind,'dash');
  assert.equal(bg.detectMediaKind('http://127.0.0.1/a.mpd','',0),null);
  assert.equal(bg.parseTotalFromContentRange('bytes 0-1023/4096'),4096);
});
test('Domain rules require a hostname boundary', () => {
  assert.equal(bg.matchesDomain(url,['example.org']),true);
  assert.equal(bg.matchesDomain('https://badexample.org/a',['example.org']),false);
});

function worker(verdict) {
  const log = [];
  const event = () => ({addListener(fn){this.fire=fn;}});
  const downloads = {onCreated:event(),onChanged:event()};
  for (const op of ['pause','resume','cancel','erase']) downloads[op] = async () => log.push(op);
  const chrome = {downloads, runtime:{id:'self',onMessage:event(),onInstalled:event()},
    contextMenus:{onClicked:event()},notifications:{create(){}},
    storage:{local:{get:async()=>({enabled:true,interceptMode:'all',minSizeBytes:0})}}};
  const ctx = vm.createContext({chrome, URL, console, setTimeout, clearTimeout});
  vm.runInContext(read('extension/background.js'),ctx);
  // Only substitute external engine I/O. Execute the real onCreated and probe logic.
  ctx.isEngineOnline = async()=>{log.push('online');return true;};
  ctx.dispatchToEngine = async()=>{log.push('dispatch');return {id:'t',filename:'a.zip'};};
  ctx.authFetch = async(port,route,opts)=>{
    log.push(opts?.method || 'probe');
    return {ok:true,json:async()=>verdict};
  };
  return {log,ctx,run: (props={})=>downloads.onCreated.fire({id:7,state:'in_progress',url,fileSize:1024,...props})};
}
test('POST, installer, local, paused and stale downloads stay in Chrome', async()=>{
  const w=worker();
  await w.run({url:installer});
  await w.run({url:'http://localhost/a.zip'});
  await w.run({paused:true});
  await w.run({startTime:new Date(Date.now()-60000).toISOString()});
  w.ctx.recordRequestMethod(url,'POST');
  await w.run();
  assert.deepEqual(w.log,[]);
});
test('A confirmed takeover cancels Chrome once, after the probe',async()=>{
  const w=worker({downloaded:1});
  await w.run(); await w.run();
  assert.deepEqual(w.log,['pause','online','dispatch','probe','cancel','erase']);
});
test('A failed probe deletes the engine task and resumes Chrome',async()=>{
  const w=worker({status:'failed'});
  await w.run();
  assert.deepEqual(w.log,['pause','online','dispatch','probe','DELETE','resume']);
});

function popup(fail) {
  const actions=[], handlers={};
  const chrome={runtime:{lastError:fail?{message:'blocked'}:null},
    downloads:{download(opts,cb){actions.push(opts.url);cb();}},
    storage:{local:{get:()=>new Promise(()=>{})}}}; // Hold startup refresh outside the click test.
  const document={querySelectorAll:()=>[],getElementById:id=>({
    addEventListener:(name,fn)=>{handlers[id+':'+name]=fn;}
  })};
  const ctx=vm.createContext({document,chrome,window:{open:u=>actions.push(u)},URL,
    clearTimeout(){},setTimeout(){}});
  vm.runInContext(read('extension/popup.js'),ctx);
  return {ctx,actions,click:handlers['downloadEngineBtn:click']};
}
test('Popup downloads the correct executable and falls back only on error',()=>{
  for(const fail of [false,true]){
    const p=popup(fail);p.click();
    assert.deepEqual(p.actions,fail?[installer,release]:[installer]);
  }
});
test('Batch input preserves padding and removes duplicates and comments',()=>{
  const p=popup(false);
  assert.deepEqual([...p.ctx.parseBatchUrls('# ignore\nhttps://a.test/[01-02]\nhttps://a.test/02\nfile:///x')],
    ['https://a.test/01','https://a.test/02']);
});
test('Content script ignores untrusted clicks and falls back on failed handoff',()=>{
  let click;
  const actions=[];
  const document={readyState:'loading',addEventListener(name,fn){if(name==='click')click=fn;}};
  const chrome={runtime:{sendMessage(msg,cb){actions.push(msg.type);cb({handled:false});}}};
  vm.runInNewContext(read('extension/content.js'),{document,chrome,URL,
    location:new URL('https://example.org/'),setTimeout:fn=>fn()});
  const anchor={href:url,dataset:{},getAttribute:()=>null,hasAttribute:()=>false,click:()=>actions.push('native')};
  const event={button:0,target:{closest:()=>anchor},preventDefault:()=>actions.push('prevent'),stopPropagation(){}};
  click({...event,isTrusted:false});
  assert.deepEqual(actions,[]);
  click({...event,isTrusted:true});
  assert.deepEqual(actions,['prevent','PRE_INTERCEPT_CLICK','native']);
});

test('An unconfirmed probe must never erase the native download',async()=>{
 const w=worker({status:'running',total_size:4096,downloaded:0});
 let paused=false;
 w.ctx.authFetch=async(_p,route)=>{
  if(route.endsWith('/pause'))paused=true;
  return {ok:true,json:async()=>({status:paused?'paused':'running',downloaded:0})};
 };
 let tick=0;w.ctx.Date={now:()=>tick+=500,parse:Date.parse};
 w.ctx.setTimeout=fn=>fn();
 await w.run();
 assert.equal(w.log.at(-1),'resume');
 assert.ok(!w.log.includes('cancel')&&!w.log.includes('erase'));
});

test('Late bytes at timeout preserve the engine job and never start a second download',async()=>{
 const w=worker({});w.ctx.setTimeout=fn=>fn();
 w.ctx.verifyEngineTakeover=async()=>'timeout';
 w.ctx.authFetch=async(_p,route,opts)=>{
  w.log.push(route);assert.notEqual(opts.method,'DELETE');
  return {ok:true,json:async()=>({status:'paused',downloaded:1024,resumable:true})};
 };
 await w.run();
 assert.deepEqual(w.log.slice(-3),['/api/tasks/t/resume','cancel','erase']);
 assert.ok(!w.log.includes('resume'));
});

test('Queued and rate-limited work needs a durable acknowledgement, including reused tasks',async()=>{
 for(const state of [{status:'queued'},{status:'running',retry_seconds:5}]){
  for(const reused of [true,false]){
   const w=worker(state);
   w.ctx.dispatchToEngine=async()=>({id:'prior',reused});
   w.ctx.authFetch=async(_p,route,opts)=>{
    w.log.push(route);
    if(opts?.method==='POST')assert.equal(route,'/api/tasks/prior/confirm-queue');
    return {ok:true,json:async()=>route.endsWith('/confirm-queue')?{saved:true}:state};
   };
   await w.run();
   assert.deepEqual(w.log,['pause','online','/api/tasks/prior','/api/tasks/prior/confirm-queue','cancel','erase']);
  }
 }
});
test('Unconfirmed queue persistence never cancels the original or deletes a reused task',async()=>{
 const w=worker({status:'queued'});
 let tick=0;w.ctx.Date={now:()=>tick+=1000};w.ctx.setTimeout=fn=>fn();
 w.ctx.dispatchToEngine=async()=>({id:'prior',reused:true});
 await w.run();
 assert.ok(w.log.includes('POST'));
 assert.ok(!w.log.some(v=>['cancel','resume','DELETE','erase'].includes(v)));
});
test('First bytes after 2.5s and intermittent poll failures stay in the engine',async()=>{
 const w=worker({});let tick=0,attempts=0;
 w.ctx.Date={now:()=>tick};w.ctx.setTimeout=(fn,ms)=>{tick+=ms;fn()};
 w.ctx.authFetch=async()=>{
  if(++attempts<=2)throw Error('unavailable');
  return {ok:true,json:async()=>({status:'running',downloaded:tick>=2500?100:0})};
 };
 await w.run();assert.ok(tick>=2500);assert.deepEqual(w.log.slice(-2),['cancel','erase']);
});
test('A trusted static link is dispatched before the browser with the actual sender',async()=>{
 const w=worker({downloaded:1});
 let params;w.ctx.dispatchToEngine=async p=>{params=p;return {id:'t'}};
 const reply=await new Promise(resolve=>w.ctx.chrome.runtime.onMessage.fire(
  {type:'PRE_INTERCEPT_CLICK',url},{tab:{id:3},url:'https://example.org/'},resolve));
 assert.equal(reply.handled,true);
 assert.equal(params.browserHandover,false);assert.equal(params.referer,'https://example.org/');
});
test('Small file exception honors the strict 1 MiB boundary and unknown sizes',async()=>{
 for(const [size,enabled,take] of [[1023,true,false],[1048575,true,false],[1048576,true,true],[-1,true,true],[10,false,true]]){
  const w=worker({downloaded:1});
  w.ctx.chrome.storage.local.get=async()=>({smallFilesInBrowser:enabled});
  await w.run({fileSize:-1,totalBytes:size,url:'https://example.org/download?id=3'});
  assert.equal(w.log.includes('dispatch'),take);
 }
});
test('The pre-click option defers to the actual browser response for size and URL refresh',async()=>{
 for(const small of [true,false]){
  const w=worker({downloaded:1});
  w.ctx.chrome.storage.local.get=async()=>({smallFilesInBrowser:small,pendingUrlRefresh:small?null:{expiresAt:Date.now()+10000}});
  const response=await new Promise(resolve=>w.ctx.chrome.runtime.onMessage.fire(
    {type:'PRE_INTERCEPT_CLICK',url},{tab:{id:1},url:'https://example.org/'},resolve));
  assert.equal(response.handled,false);assert.deepEqual(w.log,[]);
 }
});
test('Cold start pauses first, transient offline health and status recover without native fallback',async()=>{
 const w=worker({downloaded:1});let count=0;
 w.ctx.setTimeout=fn=>fn();
 w.ctx.isEngineOnline=async()=>++count===3;
 w.ctx.ensureEngineRunning=async()=>{w.log.push('starting');return false};
 await w.run();
 assert.deepEqual(w.log,['pause','starting','dispatch','probe','cancel','erase']);
});
test('A signed replacement waits for new bytes, not the previous progress',async()=>{
 const w=worker({});let tick=0;
 w.ctx.Date={now:()=>tick};w.ctx.setTimeout=(fn,ms)=>{tick+=ms;fn()};
 w.ctx.authFetch=async()=>({ok:true,json:async()=>({status:'running',downloaded:tick<12000?512:513})});
 assert.equal(await w.ctx.verifyEngineTakeover(1,'t',25000,512),'ok');assert.ok(tick>=12000);
});
test('A POST redirect stays native and cross-origin credentials are not reused',async()=>{
 const w=worker({downloaded:1}),target='https://other.example.org/object';
 w.ctx.recordRequestMethod(url,'POST',3);
 w.ctx.recordRequestHeaders(url,[{name:'Authorization',value:'private'}],3);
 w.ctx.recordRequestMethod(target,'GET',3);
 await w.run({finalUrl:target});assert.deepEqual(w.log,[]);
 assert.deepEqual(Object.keys(w.ctx.getCapturedRequestContext(target,url).extraHeaders),[]);
});
test('Disabled fallback, interrupted status checks and partial downloads never start a second copy',async()=>{
 for(const mode of ['disabled','poll','partial','stopped']){
  const w=worker({status:mode==='stopped'?'paused':'failed',resumable:mode==='partial'});
  if(mode==='poll')w.ctx.authFetch=async()=>{throw Error('offline')};
  if(mode==='disabled')w.ctx.chrome.storage.local.get=async()=>({browserFallback:false});
  await w.run();
  assert.ok(!w.log.some(x=>['resume','DELETE','erase'].includes(x)));
 }
});

test('Cancellation failure retains the paused record without restarting a second transfer', async () => {
  const w = worker({downloaded:1});
  w.ctx.chrome.downloads.cancel = async () => { throw Error('refused'); };
  await w.run();
  assert.ok(w.log.includes('probe'));
  assert.ok(!w.log.some(op=>['DELETE','resume','erase'].includes(op)));
});

test('A restarted worker acknowledges a completed browser delivery without re-downloading', async () => {
  const w = worker({});
  const removed = [];
  w.ctx.chrome.storage.session = {get:async () => ({'delivery:t':45}), remove:async k => removed.push(k)};
  w.ctx.chrome.downloads.search = async ({id}) => [{id,state:'complete',filename:'a.zip'}];
  assert.equal(await w.ctx.reconcileHandover('t',17890), true);
  assert.deepEqual(w.log,['POST']);
  assert.deepEqual(removed,['delivery:t']);
});

test('Updates compare numeric stable versions and respect opt-out', async () => {
  const {ctx} = worker({});
  assert.ok(ctx.newerVersion('1.10.0','1.9.9'));
  for (const v of ['1.3.0','1.2.9','2.0.0-beta','../2.0.0']) assert.ok(!ctx.newerVersion(v,'1.3.0'));
  ctx.chrome.storage.local.get = async () => ({autoUpdate:false});
  await ctx.checkUpdate(false);
});

test('Show the installer only before a completed download or successful host detection',async()=>{
 for(const state of ['new','failed','downloaded','installed','remembered']){
  const {ctx}=popup(false);
  const hidden={};
  ctx.document.getElementById=id=>({classList:{toggle:(_,value)=>{hidden[id]=value;}}});
  ctx.chrome.storage.local.get=async()=>({engineObtained:state==='remembered'});
  ctx.chrome.storage.local.set=async()=>{};
  ctx.chrome.runtime.sendNativeMessage=async()=>({ok:state==='installed',running:false});
  ctx.chrome.downloads.search=async query=>{
    assert.equal(query.state,'complete');
    assert.ok(new RegExp(query.urlRegex).test(installer));
    return state==='downloaded'?[{}]:[];
  };
  await ctx.detectEngine();
  for(const id of ['downloadEngineBtn','installHint'])assert.equal(hidden[id],!['new','failed'].includes(state));
 }
});

test('CDN selection ignores unrelated hosts and falls back when all probes fail', async () => {
  const source = read('extension/background.js');
  const seen = [];
  const choose = vm.runInNewContext(source.slice(source.indexOf('async function chooseMediaSource')) + '\nchooseMediaSource', {
    URL, AbortController, setTimeout, clearTimeout, fetch: async (url, options) => {
      seen.push(url);
      assert.equal(options.credentials, 'omit');
      return new Response(new Uint8Array([1]), {status: url.includes('good.') ? 206 : 503});
    }
  });
  const main='https://main.bilivideo.com/v', good='https://good.bilivideo.com/v';
  assert.equal(await choose(main,['https://evilbilivideo.com/v',good]),good);
  assert.deepEqual(seen,[main,good]);
  assert.equal(await choose(main,['https://bad.bilivideo.cn/v']),main);
});

test('Friendly hints and technical details never disclose URL parameters',()=>{
 const {ctx}=popup(false);
 assert.equal(ctx.taskErrorCode('HTTP 错误 403 Forbidden https://example.com/?key=PRIVATE'),'HTTP 403');
 assert.equal(ctx.taskErrorCode('os error 5'),'Win32 5');
 assert.equal(ctx.taskErrorCode('net::ERR_CONNECTION_RESET'),'ERR_CONNECTION_RESET');
 assert.equal(ctx.taskErrorCode('https://example.com/HTTP403?key=PRIVATE'),'');
 assert.equal(ctx.taskErrorCode('连接超时'),'');
 assert.match(ctx.friendlyError('HTTP 429'),/限制/);
 assert.match(ctx.friendlyError('HTTP 403'),/原网页/);
 assert(!ctx.diagnostic('HTTP 403 https://example.com/?key=PRIVATE').includes('PRIVATE'));
 assert.doesNotMatch(read('extension/popup.js'),/addEventListener\("keydown"/);
 assert(!JSON.parse(read('extension/manifest.json')).side_panel);
});
test('Unconfirmed probe removal cannot silently restart a second transfer',async()=>{
 const w=worker({status:'failed'});
 w.ctx.removeProbe=async()=>false;
 w.ctx.recoverProbe=async()=>w.log.push('recover');
 await w.run();assert.deepEqual(w.log.slice(-1),['recover']);assert(!w.log.includes('resume'));
});

test('Start all sends one request to the scheduler, independent of display order',async()=>{
 const {ctx}=popup(false);
 const requests=[];
 ctx.apiFetch=async(route,opts)=>{requests.push([route,opts.method]);return {ok:true,json:async()=>({skipped:0})};};
 ctx.refresh=async()=>{};
 ctx.sendBg=async()=>{};
 ctx.updateControls([{id:'b',status:'paused'},{id:'a',status:'paused'}]);
 await ctx.bulk(false);
 assert.deepEqual(requests,[['/api/tasks/resume-all','POST']]);
});

test('Direct video folders group only matching titles and label the available quality',()=>{
  const {ctx}=popup(false);
  const items=['720p/film','1080p/film','1080p/other'].map(path=>({
    kind:'video',filename:path.split('/')[1]+'.mp4',url:'https://example.org/'+path+'.mp4'
  }));
  assert.equal(JSON.stringify(ctx.groupVideos(items)),'[[0,1],[2]]');
  assert.equal(ctx.sourceQuality(items[0]),'720p');
  assert.equal(ctx.sourceQuality({url:'https://example.org/file?token=1080p'}),'');
});

test('Episode IDs stay distinct while explicit quality variants share a row',()=>{
 const {ctx}=popup(false);
 const clips=['episode=1&quality=720','episode=2&quality=720','quality=1080&episode=1'].map(q=>({
   kind:'video',filename:'play.mp4',referer:'https://course.example',url:'https://cdn.example/play.mp4?'+q
 }));
 assert.equal(JSON.stringify(ctx.groupVideos(clips)),'[[0,2],[1]]');
 assert.equal(ctx.sourceQuality(clips[2]),'1080p');
 assert.match(ctx.readableName(clips[2],{height:1080,format:'MP4'},true),/第1集_1080p\.mp4$/);
});
test('Manifest length is not the movie length and error responses stay out of the list',()=>{
 const h='https://cdn.example/v.m3u8';
 assert.equal(bg.detectMediaKind(h,'text/html; charset=utf-8',4096),null);
 assert.equal(bg.detectMediaKind(h,'application/x-mpegURL',4096).size,0);
 assert.equal(bg.detectMediaKind('https://cdn.example/x','application/dash+xml',2048).size,0);
 assert.equal(bg.detectMediaKind('blob:https://cdn.example/abc','video/mp4',4096),null);
 const {ctx}=popup(false);
 ctx.document.getElementById=id=>({value:id==='minSize'?'1':''});
 const media={kind:'hls',url:h,size:4096};
 assert(ctx.passesFilters(media,ctx.mediaFacts(media)));
 assert(!ctx.passesFilters({kind:'video'},{size:4096}));
 vm.runInContext('hlsInspectCache.set("https://cdn.example/v.m3u8",{info:{total_duration_secs:8,variants:[{resolution:"1920x1080",codecs:"avc1.420,mp4a",frame_rate:60,bandwidth:2000000}]}})',ctx);
 const facts=ctx.mediaFacts(media);
 assert.equal(facts.size,2000000); assert.equal(facts.height,1080);
 assert.equal(facts.codec,'H.264');assert.equal(facts.fps,60);assert.equal(facts.sound,'yes');
});
test('Pair separate tracks only for the same video and frame, keep unmatched tracks visible',()=>{
 const tracks=[['dash-video','a-1-30080'],['dash-audio','b-1-30280'],['dash-audio','a-1-30280']]
   .map(([kind,id])=>({key:id,kind,url:'https://cdn.bilivideo.com/'+id+'.m4s',frame:1,size:1000}));
 const rows=bg.buildDisplayMediaList(tracks);
 assert.equal(rows.length,2);assert.equal(rows[0].audioUrl,tracks[2].url);assert.equal(rows[1].url,tracks[1].url);
 tracks[2].frame=2;
 assert(!bg.buildDisplayMediaList(tracks).some(x=>x.kind==='av-mp4'));
});
function mediaWorker(){
 const context=vm.createContext({URL,console,TextDecoder,TextEncoder,setTimeout:()=>1,clearTimeout(){},AbortController,Response});
 vm.runInContext(read('extension/background.js'),context);
 context.rows=()=>vm.runInContext('[...(tabMediaMap.get(1)?.values()||[])]',context);
 return context;
}
test('Late player reporting cannot revive an error page, duplicate network events or leak into the next page',()=>{
 const ctx=mediaWorker(),page='https://course.example/lesson',url=page+'.m3u8';
 const sender={tab:{id:1,url:page},url:page,frameId:0};
 ctx.siteChanged(1,page);
 ctx.recordDetectedMedia(1,url,'application/x-mpegURL',1024);
 ctx.recordDetectedMedia(1,url,'application/x-mpegURL',1024);
 assert.equal(ctx.rows().length,1);
 ctx.playerReport({items:[],blob:{active:true,duration:81,title:'Episode one'}},sender);
 assert.equal(ctx.rows()[0].duration,81); assert.equal(ctx.rows()[0].active,true);
 ctx.recordDetectedMedia(1,url,'text/html',200,0,{status:403});
 ctx.playerReport({items:[{url,kind:'video'}]},sender);
 assert.equal(ctx.rows().length,0);
 ctx.recordDetectedMedia(1,url,'application/x-mpegURL',1024);
 ctx.siteChanged(1,page+'?episode=2');
 assert.equal(ctx.rows().length,0);
 vm.runInContext('mediaExcluded=["course.example"]',ctx);
 ctx.recordDetectedMedia(1,url,'application/x-mpegURL',1024);
 assert.equal(ctx.rows().length,0);
});
test('Deep inspection caps same-site byte checks and skips query links, private hosts and other sites',async()=>{
 const ctx=mediaWorker();
 ctx.siteChanged(1,'https://course.example/watch');
 const requests=[];
 ctx.fetch=async (url,opts)=>{
   requests.push({url,opts});return new Response('#EXTM3U\n#EXTINF:2,\nseg.ts\n',{status:206});
 };
 for(const url of [...Array.from({length:6},(_,i)=>'https://course.example/video/'+i),
    'https://course.example/video?signature=x','https://example.org/video','https://127.0.0.1/video']){
    ctx.recordDetectedMedia(1,url,'application/octet-stream',2048,0,{type:'xmlhttprequest',get:true,time:Date.now()});
 }
 assert.equal(requests.length,0);
 await ctx.deepProbe(1);
 assert.equal(requests.length,4);
 for(const {url,opts} of requests){
   assert.match(url,/^https:\/\/course\.example\/video\/\d$/);
   assert.equal(opts.headers.Range,'bytes=0-2047');assert.equal(opts.credentials,'omit');assert.equal(opts.redirect,'error');
 }
 assert.equal(ctx.rows().length,4);assert(ctx.rows().every(r=>r.kind==='hls'));
});
test('Cache pressure protects the playing video and active manifests',()=>{
 const ctx=mediaWorker(), url='https://course.example/watch';
 ctx.playerReport({items:[{url,kind:'video',player:true,active:true}]},{tab:{id:1,url},url,frameId:0});
 for(let i=0;i<180;i++)ctx.recordDetectedMedia(1,url+'/'+i+'.jpg','image/jpeg',512000);
 assert.equal(ctx.rows().length,128);assert(ctx.rows().some(m=>m.active&&m.url===url));
});

test('quality inspection retries once and never dispatches the master on failure',async()=>{
 for(const recover of [false,true]){
  const {ctx}=popup(false);
  ctx.document.getElementById=id=>({value:id==='qualityPref'?'720':''});
  let tries=0,download;
  ctx.sendBg=async msg=>{
   if(msg.type==='DOWNLOAD_MEDIA'){download=msg.url;return {};}
   tries++;
   if(!recover)throw Error('HTTP 503');
   return {info:{variants:[{height:1080,url:'https://example.org/high.m3u8'},{height:720,url:'https://example.org/low.m3u8'}]}};
  };
  await vm.runInContext(`renderMediaList=updateStreamRow=showToast=()=>{};
   detectedMediaItems=[{url:'https://example.org/master.m3u8',filename:'choose.m3u8',kind:'hls'}];
   hlsInspectCache.set(detectedMediaItems[0].url,{error:'HTTP 503'});
   downloadMedia({dataset:{idx:0,mact:'download'}},true)`,ctx);
  assert.equal(tries,1);
  assert.equal(download,recover?'https://example.org/low.m3u8':undefined);
 }
});
