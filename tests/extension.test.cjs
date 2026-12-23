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
