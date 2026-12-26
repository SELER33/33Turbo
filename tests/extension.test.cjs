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
  assert.deepEqual(w.log,['online','pause','dispatch','probe','cancel','erase']);
});
test('A failed probe deletes the engine task and resumes Chrome',async()=>{
  const w=worker({status:'failed'});
  await w.run();
  assert.deepEqual(w.log,['online','pause','dispatch','probe','DELETE','resume']);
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
 await w.run();
 assert.equal(w.log.at(-1),'resume');
 assert.ok(!w.log.includes('cancel')&&!w.log.includes('erase'));
});

test('Queued work never cancels Chrome or deletes a reused engine task', async () => {
  const first = worker({status:'queued', downloaded:0});
  await first.run();
  assert.deepEqual(first.log, ['online','pause','dispatch','probe','DELETE','resume']);
  const reused = worker({status:'queued'});
  reused.ctx.dispatchToEngine = async () => ({id:'prior', reused:true});
  await reused.run();
  assert.deepEqual(reused.log, ['online','pause','probe','resume']);
});

test('Cancellation failure retains the browser record', async () => {
  const w = worker({downloaded:1});
  w.ctx.chrome.downloads.cancel = async () => { throw Error('refused'); };
  await w.run();
  assert.deepEqual(w.log.slice(-2), ['DELETE','resume']);
  assert.ok(!w.log.includes('erase'));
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
