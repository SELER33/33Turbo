// Optional local-only Chrome control. The profile, downloads and DevTools
// endpoint belong to this test process, never the user's running browser.
const fs = require('node:fs');
const path = require('node:path');
const {spawn} = require('node:child_process');
const {once} = require('node:events');
const {setTimeout:delay} = require('node:timers/promises');
const assert = require('node:assert/strict');

module.exports = async function launch(root) {
  const binary = process.env.BENCH_CHROME || [
    process.env.ProgramFiles, process.env['ProgramFiles(x86)'], process.env.LOCALAPPDATA
  ].filter(Boolean).map(p=>path.join(p,'Google/Chrome/Application/chrome.exe')).find(p=>fs.existsSync(p));
  assert.ok(binary && path.isAbsolute(binary) && fs.existsSync(binary),'Set BENCH_CHROME to a Chrome executable');
  const profile = path.join(root,'chrome-profile');
  const portFile = path.join(profile,'DevToolsActivePort');
  const child = spawn(binary,[
    '--headless=new','--user-data-dir='+profile,'--remote-debugging-port=0',
    '--remote-debugging-address=127.0.0.1','--no-first-run','--no-default-browser-check',
    '--disable-background-networking','--disable-sync','--disable-component-update',
    '--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1','about:blank'
  ],{windowsHide:true,stdio:'ignore'});
  const exit = once(child,'exit');
  let ws,seq=0,current;
  const pending = new Map();
  function send(method,params={},sessionId) {
    return new Promise((resolve,reject)=>{
      const id=++seq;
      const timer=setTimeout(()=>{pending.delete(id);reject(Error('Timeout: '+method));},10000);
      pending.set(id,{resolve,reject,timer});
      ws.send(JSON.stringify({id,method,params,sessionId}));
    });
  }
  async function close(){
    if(ws?.readyState===WebSocket.OPEN){
      ws.send(JSON.stringify({id:++seq,method:'Browser.close'}));
      ws.close();
    }
    if(child.exitCode===null && child.signalCode===null){
      const timer=setTimeout(()=>child.kill(),4000);
      try{await exit;}finally{clearTimeout(timer);}
    }
  }
  try{
    for(let i=0;i<150&&!fs.existsSync(portFile)&&child.exitCode===null;i++)await delay(100);
    const [port,endpoint]=fs.readFileSync(portFile,'utf8').trim().split(/\r?\n/);
    assert.match(port,/^\d+$/);
    assert.match(endpoint,/^\/devtools\/browser\/[\da-f-]+$/i);
    ws=new WebSocket('ws://127.0.0.1:'+port+endpoint);
    ws.addEventListener('message',({data})=>{
      const msg=JSON.parse(data);
      const p=pending.get(msg.id);
      if(p){
        pending.delete(msg.id);clearTimeout(p.timer);
        if(msg.error)p.reject(Error(msg.error.message));else p.resolve(msg.result);
      }
      if(!current)return;
      if(msg.method==='Browser.downloadWillBegin' && msg.params.url===current.url)current.guid=msg.params.guid;
      if(msg.method==='Browser.downloadProgress' && msg.params.guid===current.guid){
        if(msg.params.state==='completed')current.resolve(performance.now());
        if(msg.params.state==='canceled')current.reject(Error('Chrome canceled the download'));
      }
    });
    await once(ws,'open');
    const {product}=await send('Browser.getVersion');
    await send('Browser.setDownloadBehavior',{behavior:'allow',downloadPath:root,eventsEnabled:true});
    const {targetId}=await send('Target.createTarget',{url:'about:blank'});
    const {sessionId}=await send('Target.attachToTarget',{targetId,flatten:true});
    return {product,close,download:async url=>{
      assert.match(url,/^http:\/\/127\.0\.0\.1:\d+\/file\.bin$/);
      let timer;
      const done=new Promise((resolve,reject)=>{
        current={url,resolve,reject};
        timer=setTimeout(()=>reject(Error('Chrome download timeout')),75000);
      });
      try{
        const start=performance.now();
        const [end]=await Promise.all([done,send('Page.navigate',{url},sessionId)]);
        return {start,elapsed:end-start};
      }finally{clearTimeout(timer);current=null;}
    }};
  }catch(e){await close();throw e;}
};
