const {test}=require('node:test');
const assert=require('node:assert/strict');
const {spawn}=require('node:child_process');
const {once}=require('node:events');
const http=require('node:http');
const fs=require('node:fs');
const os=require('node:os');
const path=require('node:path');
const crypto=require('node:crypto');
const {setTimeout:delay}=require('node:timers/promises');
const exe=path.resolve(process.env.CARGO_TARGET_DIR||'target','debug','Turbo-DL.exe');
async function until(fn){
 for(let i=0;i<180;i++){const v=await fn();if(v)return v;await delay(100);}
 throw Error('condition timed out');
}
async function fixture(t){
 const dir=fs.mkdtempSync(path.join(os.tmpdir(),'33turbo-e2e-'));
 const root=path.join(dir,'.turbo-dl'),out=path.join(dir,'Downloads');
 fs.mkdirSync(root);fs.mkdirSync(out);
 const env={...process.env,TURBO_TEST_HOME:dir};
 const hits={};
 let payload;

 function track(scale,marker){
  function field(n,...pairs){const b=Buffer.alloc(n);for(const [i,v]of pairs)b.writeUInt32BE(v,i);return b;}
  function box(kind,...parts){const b=Buffer.concat(parts);return Buffer.concat([field(4,[0,b.length+8]),Buffer.from(kind),b]);}
  const ftyp=box("ftyp",Buffer.from("iso5\x00\x00\x00\x01iso5dash"));
  const trak=box("trak",box("tkhd",field(84,[12,1])),box("mdia",box("mdhd",field(24,[12,scale]))));
  const moov=box("moov",box("mvhd",field(100,[12,1000],[16,4000],[96,2])),trak,box("mvex",box("trex",field(24,[4,1],[8,1]))));
  const moof=box("moof",box("mfhd",field(8,[4,1])),box("traf",box("tfhd",field(8,[4,1])),box("tfdt",field(8))));
  return Buffer.concat([ftyp,moov,moof,box("mdat",Buffer.alloc(64,marker))]);
 }
 const source=http.createServer((req,res)=>{
 const key=req.url.split('?')[0];hits[key]=(hits[key]||0)+1;
 if(key==='/early-flush.bin'){
  const mb=1024*1024,total=128*mb;
  const start=Number(req.headers.range?.match(/^bytes=(\d+)-/)?.[1]||0);
  const headers={'Content-Length':total-start,'Accept-Ranges':'bytes',ETag:'"large-v1"'};
  if(start){
   hits.resumeOffset=start;
   headers['Content-Range']='bytes '+start+'-'+(total-1)+'/'+total;
  }
  res.writeHead(start?206:200,headers);
  // Stall the first connection after passing the Windows background flush threshold.
  const end=start?total:72*mb;
  const block=Buffer.alloc(mb);
  let pos=start;
  function pump(){
   if(!res.destroyed && pos<end){
    const index=Math.floor(pos/mb);
    block.fill(index);
    const chunk=block.subarray(pos%mb);
    pos+=chunk.length;
    return res.write(chunk,pump);
   }
   if(start)res.end();
  }
  pump();
  return;
 }
 if(key.startsWith('/dropped-')){
  const count=hits[key], chunked=key==='/dropped-chunked';
  hits.requests ??= [];
  hits.requests.push({range:req.headers.range,time:Date.now()});
  if(key==='/dropped-wait' && count===2){
   res.writeHead(503,{'Retry-After':'2'});
   return res.end();
  }
  const headers={ETag:key==='/dropped-changed'&&count>1?'"v2"':'"v1"'};
  if(key!=='/dropped-silent') headers['Accept-Ranges']='none';
  if(!chunked) headers['Content-Length']=4*1024*1024;
  res.writeHead(200,headers);
  if(count===1||key==='/dropped-always'){
   res.write(Buffer.alloc(1024*1024,1));
   return setTimeout(()=>res.destroy(),120);
  }
  // A second full response must never be appended to the old prefix.
  return res.end(Buffer.alloc(chunked?512*1024:4*1024*1024,2));
 }
 if(key.startsWith('/ranges-')){
  const large=key==='/ranges-long-tail';
  payload ??= crypto.randomBytes((large?24:8)*1024*1024);
  const range=req.headers.range?.match(/^bytes=(\d+)-(\d*)$/);
  if(range && key==='/ranges-backoff' && !hits.refused){
   hits.refused=Date.now();
   res.writeHead(503,{'Retry-After':'1'}); return res.end();
  }
  if(range && hits.refused) hits.retry ??= Date.now();
  if(range && req.headers['if-range']!=='"p1"') hits.missingValidator=true;
  const start=Number(range?.[1]||0), end=Number(range?.[2]||payload.length-1);
  if(range?.[2]) hits.bounded=(hits.bounded||0)+1;
  const headers={'Content-Length':end-start+1,'Accept-Ranges':'bytes',ETag:'"p1"'};
  if(range) headers['Content-Range']='bytes '+start+'-'+(end+(key==='/ranges-wrong'?1:0))+'/'+payload.length;
  res.writeHead(range?206:200,headers);
  hits.digest ??= crypto.createHash('sha256').update(payload).digest('hex');
  let pos=start;
  const tick=setInterval(()=>{
   const next=Math.min(pos+(large?131072:32768),end+1);
   res.write(payload.subarray(pos,next));pos=next;
   if(pos>end){clearInterval(tick);res.end();}
  },12);
  res.once('close',()=>clearInterval(tick));
  return;
 }
 if(key==='/probe-timeout' && req.headers.range) return;
 if(key==='/stripe-m1'||key==='/stripe-m2'||key==='/stripe-poison'){
  hits.stripeBuf ??= crypto.randomBytes(4*1024*1024);
  const full = key==='/stripe-poison' ? (()=>{const c=Buffer.from(hits.stripeBuf);c[c.length-1]^=0xff;return c;})() : hits.stripeBuf;
  hits.stripeHash ??= crypto.createHash('sha256').update(hits.stripeBuf).digest('hex');
  const range=req.headers.range?.match(/^bytes=(\d+)-(\d*)$/);
  const start=Number(range?.[1]||0), end=Number(range?.[2]||full.length-1);
  const headers={'Content-Length':end-start+1,'Accept-Ranges':'bytes',ETag:key==='/stripe-m2'?'"m2"':'"m1"'};
  if(range) headers['Content-Range']='bytes '+start+'-'+end+'/'+full.length;
  res.writeHead(range?206:200,headers);
  let pos=start;
  const tick=setInterval(()=>{
   if(res.destroyed){clearInterval(tick);return;}
   const next=Math.min(pos+65536,end+1);
   res.write(full.subarray(pos,next));pos=next;
   if(pos>end){clearInterval(tick);res.end();}
  },30);
  res.once('close',()=>clearInterval(tick));
  return;
 }
 if(key==='/wrong-source') return res.end(Buffer.alloc(131072,9));
 if(key==='/progress.m3u8')return res.end('#EXTM3U\n#EXT-X-TARGETDURATION:2\n'+[1,2,3,4,5,6].map(i=>'#EXTINF:2,\n/s'+i+'.ts\n').join('')+'#EXT-X-ENDLIST\n');
 if(key==='/live.m3u8')return res.end('#EXTM3U\n#EXT-X-PLAYLIST-TYPE:EVENT\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\n/s1.ts\n');
 if(key==='/two.mpd'||key==='/gap.mpd')return res.end('<MPD type="static" mediaPresentationDuration="PT4S">'+[1,2].map(n=>'<Period start="PT'+((n-1)*(key==='/gap.mpd'?3:2))+'S" duration="PT2S"><AdaptationSet mimeType="video/mp2t"><Representation id="v'+n+'" bandwidth="30000" width="640" height="480"><SegmentList timescale="1" duration="2"><SegmentURL media="/s'+n+'.ts"/></SegmentList></Representation></AdaptationSet></Period>').join('')+'</MPD>');
 if(key==='/jump.m3u8'){res.writeHead(302,{Location:'http://127.0.0.1:'+hits.blockedPort+'/blocked'});return res.end();}
 if(key==='/jump'){hits.sourceCredentials=!!req.headers.cookie && !!req.headers.authorization && !req.headers.referer?.includes('private');res.writeHead(302,{Location:'/land'});return res.end();}
 if(key==='/land' && (req.headers.cookie||req.headers.authorization||req.headers.referer))hits.leak=true;
 if(key==='/h.m3u8'||key==='/playlist/hls')return res.end('#EXTM3U\n#EXT-X-TARGETDURATION:2\n'+[1,2,3,4].map(i=>'#EXTINF:2,\n/s'+i+'.ts\n').join('')+'#EXT-X-ENDLIST\n');
 if(key==='/d.mpd'||key==='/playlist/dash')return res.end('<MPD type="static" mediaPresentationDuration="PT8S"><Period><AdaptationSet mimeType="video/mp4" frameRate="60000/1000"><SegmentTemplate timescale="1" duration="2" media="/s$Number$.ts" startNumber="1"/><Representation id="v1" bandwidth="30000" width="640" height="480"/></AdaptationSet></Period></MPD>');
 if(key==='/a.m4s')return res.end(track(48000,34));
 if(key==='/v.m4s')return setTimeout(()=>res.end(track(1000,17)),1300);
 if(key==='/order-hold')return setTimeout(()=>res.end('hold'),6000).unref();
 if(key==='/no-range'){
  const n=8*1024*1024;
  res.writeHead(200,{'Accept-Ranges':'none','Content-Length':n});
  res.write(Buffer.alloc(n/2,1));
  return setTimeout(()=>res.end(Buffer.alloc(n/2,2)),1100);
 }
 if(key==='/bad'){res.writeHead(404);return res.end();}
 if(key.startsWith('/s')){return setTimeout(()=>res.end(Buffer.alloc(2048,Number(key[2]))),250);}
 if(key==='/throttle'&&hits[key]===1){res.writeHead(429,{'Retry-After':'2'});return res.end();}
 if(key==='/repl-orig'||key==='/repl-good'||key==='/repl-noval'){
  const data=Buffer.alloc(131072,0x33);
  const range=req.headers.range;
  const headers={'Accept-Ranges':'bytes'};
  if(key!=='/repl-noval')headers.ETag='"repl-v1"';
  if(range&&range.startsWith('bytes=')){
   const [a,b]=range.slice(6).split('-');
   const s=Number(a),e=b?Math.min(Number(b),data.length-1):data.length-1;
   headers['Content-Range']=`bytes ${s}-${e}/${data.length}`;
   headers['Content-Length']=e-s+1;
   res.writeHead(206,headers);
   const end=Math.min(e+1,data.length);
   if(key==='/repl-orig'&&s===0){res.write(data.subarray(0,16384));return setTimeout(()=>res.end(data.subarray(16384,end)),1500).unref();}
   return res.end(data.subarray(s,end));
  }
  headers['Content-Length']=data.length;
  res.writeHead(200,headers);
  if(key==='/repl-orig'){res.write(data.subarray(0,16384));return setTimeout(()=>res.end(data.subarray(16384)),1500).unref();}
  return res.end(data);
 }
 const bytes=Buffer.alloc(131072,77);
 res.writeHead(200,{'Content-Length':bytes.length});res.end(bytes);
 });
 source.listen(0,'127.0.0.1');await once(source,'listening');
 const url='http://127.0.0.1:'+source.address().port;env.TURBO_TEST_PUBLIC_ORIGIN=url;
 const temp=http.createServer();temp.listen(0,'127.0.0.1');await once(temp,'listening');
 const port=temp.address().port;await new Promise(r=>temp.close(r));
 fs.writeFileSync(path.join(root,'config.json'),JSON.stringify({download_dir:out,port,proxy_mode:'none'}));
 let child,token;
 function startProc(args,opts={}){return spawn(exe,args,{env,windowsHide:true,cwd:dir,...opts});}
 async function api(route,body,method){
 const r=await fetch('http://127.0.0.1:'+port+'/api/'+route,{method:method||(body?'POST':'GET'),headers:{Authorization:'Bearer '+token,'Content-Type':'application/json'},body:body?JSON.stringify(body):undefined,signal:AbortSignal.timeout(4000)});
 if(!r.ok)throw Error(route+' HTTP '+r.status+' '+await r.text());const data=await r.text();return data?JSON.parse(data):null;
 }
 async function stop(){if(child&&child.exitCode===null&&child.signalCode===null){const done=once(child,'exit');child.kill();await done;}}
 async function start(){
 child=startProc(['serve','--port',String(port),'--dir',out]);
 await until(async()=>{try{token=fs.readFileSync(path.join(root,'session.token'),'utf8');return (await api('health')).ok;}catch{return false;}});
 }
 async function cli(args,input,options){
 const proc=startProc(args,options);let stdout='',err='';proc.stdout.on('data',c=>stdout+=c);proc.stderr.on('data',c=>err+=c);
 proc.stdin.end(input);
 const timer=setTimeout(()=>proc.kill(),20000);
 const [code]=await once(proc,'exit');clearTimeout(timer);assert.equal(code,0,err);return stdout;
 }
 t.after(async()=>{await stop();source.closeAllConnections();source.close();fs.rmSync(dir,{recursive:true,force:true,maxRetries:8,retryDelay:100});});
 await start();
 return {api,stop,start,out,root,hits,url,cli,env,port,startProc};
}
for(const [manifest,kind,pause] of [['h.m3u8','hls',false],['h.m3u8','hls',true],['d.mpd','dash',true]]){
 test(kind+(pause?' pause and restart':' interrupted restart')+' validates cached fragments and repairs only corrupt data',{timeout:45000},async t=>{
 const f=await fixture(t);
 const req={url:f.url+'/'+manifest,threads:1};
 const {id}=await f.api('tasks',req);
 assert.equal((await f.api('tasks',req)).id,id);
 const cache=path.join(f.out,'.turbodl-'+kind+'-'+id);
 const fragments=()=>fs.existsSync(cache)?fs.readdirSync(cache).filter(x=>x.endsWith('.seg.verified')&&!x.includes('init')).sort():[];
 await until(()=>fragments().length>=2);
 if(pause){await f.api('tasks/'+id+'/pause',{});await until(async()=> (await f.api('tasks/'+id)).status==='paused');}
 await f.stop();
 const saved=fragments();assert.ok(saved.length>=2);
 fs.writeFileSync(path.join(cache,saved[1].replace('.verified','')),Buffer.alloc(2048,0));
 await f.start();
 assert.equal((await f.api('tasks/'+id)).status,'paused');
 await f.api('tasks/'+id+'/resume',{});
 const done=await until(async()=>{const s=await f.api('tasks/'+id);if(s.status==='failed')throw Error(s.error);return s.status==='finished'&&s;});
 assert.equal(f.hits['/s1.ts'],1);assert.equal(f.hits['/s2.ts'],2);
 assert.deepEqual(fs.readFileSync(done.save_path),Buffer.concat([1,2,3,4].map(i=>Buffer.alloc(2048,i))));
 assert.equal(fs.existsSync(cache),false);
 });
}
test('MCP real engine download, progress, list, batch, control and directory restriction',{timeout:40000},async t=>{
 const f=await fixture(t);
 const rpc=async(name,args,extra={})=>{
 const line=JSON.stringify({jsonrpc:'2.0',id:1,method:'tools/call',params:{name,arguments:args,_meta:{progressToken:'test'}}});
 const s=await f.cli(['mcp','--port',String(f.port)],line+'\n',{env:{...f.env,...extra}});
 const messages=s.trim().split(/\r?\n/).map(x=>JSON.parse(x));
 return {messages,result:messages.at(-1).result};
 };
 const file=await rpc('download_file',{url:f.url+'/f.bin',wait:true,save_dir:'ai'});
 assert.equal(file.result.isError,false,file.result.content[0].text);
 assert.equal(file.messages[0].method,'notifications/progress');
 const info=JSON.parse(file.result.content[0].text);assert.equal(fs.statSync(info.save_path).size,131072);
 assert.equal((await rpc('list_tasks',{})).result.isError,false);
 assert.equal((await rpc('inspect_media',{url:f.url+'/h.m3u8'})).result.isError,false);
 const batch=await rpc('download_batch',{urls:[f.url+'/a',f.url+'/b']});
 const summary=JSON.parse(batch.result.content[0].text);assert.equal(summary.count,2);
 const controlled=await rpc('control_task',{task_ids:summary.tasks.map(x=>x.task_id),action:'delete'});
 assert.ok(JSON.parse(controlled.result.content[0].text).tasks.every(x=>!x.ok));
 const speed=await rpc('speedtest',{wait:false},{TURBO_TEST_SPEED_URL:f.url+'/benchmark'});
 assert.equal(speed.result.isError,false);await until(()=>f.hits['/benchmark']>0);
 await f.api('speedtest/stop',{});
 assert.equal((await rpc('control_task',{task_id:info.task_id,action:'delete'})).result.isError,true);
 for(const url of ['http://127.0.0.1:1','http://[::1]','http://169.254.169.254','http://192.168.1.1'])assert.equal((await rpc('download_file',{url})).result.isError,true);
 assert.equal((await rpc('download_file',{url:f.url+'/denied',save_dir:'../unsafe'})).result.isError,true);
 assert.equal((await rpc('download_file',{url:f.url+'/denied'},{TURBO_MCP_READONLY:'1'})).result.isError,true);
 assert.equal(f.hits['/denied'],undefined);
});
test('HLS reports progress before the last segment is dispatched and preserves order',async t=>{
 const f=await fixture(t);
 const {id}=await f.api('tasks',{url:f.url+'/progress.m3u8',threads:1});
 await until(async()=> (await f.api('tasks/'+id)).downloaded>0);
 assert.equal(f.hits['/s6.ts'],undefined);
 const done=await until(async()=>{const s=await f.api('tasks/'+id);return s.status==='finished'&&s;});
 assert.deepEqual(fs.readFileSync(done.save_path),Buffer.concat([1,2,3,4,5,6].map(i=>Buffer.alloc(2048,i))));
});
test('A configured speed limit remains effective during adaptive transfer',{timeout:20000},async t=>{
 const f=await fixture(t), start=Date.now();
 const {id}=await f.api('tasks',{url:f.url+'/ranges-capped',threads:16,speed_limit_bps:2*1024*1024});
 const done=await until(async()=>{const s=await f.api('tasks/'+id);if(s.status==='failed')throw Error(s.error);return s.status==='finished'&&s;});
 assert.ok(Date.now()-start>=3950);
 assert.equal(crypto.createHash('sha256').update(fs.readFileSync(done.save_path)).digest('hex'),f.hits.digest);
});
test('Single source serves a tail larger than 8 MiB with one Range request',async t=>{
 const f=await fixture(t);
 const {id}=await f.api('tasks',{url:f.url+'/ranges-long-tail',threads:2});
 const done=await until(async()=>{const s=await f.api('tasks/'+id);if(s.status==='failed')throw Error(s.error);return s.status==='finished'&&s;});
 assert.equal(f.hits['/ranges-long-tail'],2);
 assert.equal(f.hits.bounded,undefined);
 assert.equal(f.hits.missingValidator,undefined);
 assert.equal(crypto.createHash('sha256').update(fs.readFileSync(done.save_path)).digest('hex'),f.hits.digest);
});
test('Adaptive ranges survive a real pause, restart and resume without overlapping writes',{timeout:30000},async t=>{
 const f=await fixture(t);
 const {id}=await f.api('tasks',{url:f.url+'/ranges-file',threads:8});
 await until(()=>f.hits.bounded>0);
 await f.api('tasks/'+id+'/pause',{});
 const paused=await until(async()=>{const s=await f.api('tasks/'+id);return s.status==='paused'&&s;});
 assert.ok(paused.resumable && paused.downloaded>0);
 await f.stop();await f.start();
 await f.api('tasks/'+id+'/resume',{});
 const done=await until(async()=>{const s=await f.api('tasks/'+id);if(s.status==='failed')throw Error(s.error);return s.status==='finished'&&s;});
 assert.equal(f.hits.missingValidator,undefined);
 assert.equal(crypto.createHash('sha256').update(fs.readFileSync(done.save_path)).digest('hex'),f.hits.digest);
});
test('Large file pauses past early flush, reopens after restart and delivers every block', {timeout:45000},async t=>{
 const f=await fixture(t);
 const {id}=await f.api('tasks',{url:f.url+'/early-flush.bin',threads:1});
 await until(async()=> (await f.api('tasks/'+id)).downloaded>=68*1024*1024);
 await f.api('tasks/'+id+'/pause',{});
 const paused=await until(async()=>{const r=await f.api('tasks/'+id);return r.status==='paused'&&r;});
 assert.ok(paused.resumable);
 await f.stop();await f.start();
 await f.api('tasks/'+id+'/resume',{});
 const done=await until(async()=>{
  const row=await f.api('tasks/'+id);
  if(row.status==='failed')throw Error(row.error);
  return row.status==='finished'&&row;
 });
 assert.equal(f.hits['/early-flush.bin'],2);
 assert.ok(f.hits.resumeOffset>64*1024*1024 && f.hits.resumeOffset<=paused.downloaded);
 const actual=crypto.createHash('sha256'), expected=crypto.createHash('sha256');
 for await(const chunk of fs.createReadStream(done.save_path))actual.update(chunk);
 const block=Buffer.alloc(1024*1024);
 for(let i=0;i<128;i++)expected.update(block.fill(i));
 assert.equal(actual.digest('hex'),expected.digest('hex'));
});
test('Three competing downloads respect each task limit and deliver separate verified files',async t=>{
 const f=await fixture(t);
 const jobs=await Promise.all([1,2,3].map(threads=>f.api('tasks',{url:f.url+'/ranges-'+threads,filename:threads+'.bin',threads})));
 const done=await Promise.all(jobs.map(({id},i)=>until(async()=>{
  const s=await f.api('tasks/'+id);
  if(s.status==='failed')throw Error(s.error);
  assert.ok(s.active_threads<=i+1);
  return s.status==='finished'&&s;
 })));
 assert.equal(f.hits['/ranges-1'],1);
 assert.equal(new Set(done.map(s=>s.save_path)).size,3);
 for(const item of done){
  assert.equal(crypto.createHash('sha256').update(fs.readFileSync(item.save_path)).digest('hex'),f.hits.digest);
 }
});
test('Split HTTP 503 waits for Retry-After then delivers the exact file',{timeout:25000},async t=>{
 const f=await fixture(t);
 const {id}=await f.api('tasks',{url:f.url+'/ranges-backoff',threads:8});
 const done=await until(async()=>{const s=await f.api('tasks/'+id);if(s.status==='failed')throw Error(s.error);return s.status==='finished'&&s;});
 assert.ok(f.hits.retry-f.hits.refused>=990);
 assert.equal(crypto.createHash('sha256').update(fs.readFileSync(done.save_path)).digest('hex'),f.hits.digest);
});
test('Range with invalid final byte cannot be published',async t=>{
 const f=await fixture(t);
 const {id}=await f.api('tasks',{url:f.url+'/ranges-wrong',filename:'bad.bin',threads:4});
 await until(async()=> (await f.api('tasks/'+id)).status==='failed');
 assert.ok(!fs.existsSync(path.join(f.out,'bad.bin')));
});
test('A slow mirror probe is still available when the fastest source fails SHA-256',async t=>{
 const f=await fixture(t);
 const sum=crypto.createHash('sha256').update(Buffer.alloc(131072,77)).digest('hex');
 const dest=path.join(f.out,'fallback.bin');
 await f.cli(['get',f.url+'/wrong-source','--mirror',f.url+'/probe-timeout','--sha256',sum,'--no-proxy','-o',dest]);
 assert.equal(f.hits['/probe-timeout'],2);
 assert.equal(crypto.createHash('sha256').update(fs.readFileSync(dest)).digest('hex'),sum);
});
test('CLI mirror selection, SHA-256, throttled retry and log privacy',{timeout:35000},async t=>{
 const f=await fixture(t);
 const sum=crypto.createHash('sha256').update(Buffer.alloc(131072,77)).digest('hex');
 const dest=path.join(f.out,'ok.bin');
 await f.cli(['get',f.url+'/bad','--mirror',f.url+'/good','--sha256',sum,'--no-proxy','-o',dest]);
 assert.equal(fs.statSync(dest).size,131072);
 const started=Date.now();
 const {id}=await f.api('tasks',{url:f.url+'/throttle?signature=DO_NOT_RECORD',cookie:'private=DO_NOT_RECORD'});
 await until(async()=> (await f.api('tasks/'+id)).status==='finished');
 assert.ok(Date.now()-started>=1950);
 assert.ok(f.hits['/throttle']>=2);
 for(const name of ['history.json','engine.log'])if(fs.existsSync(path.join(f.root,name)))assert.ok(!fs.readFileSync(path.join(f.root,name),'utf8').includes('DO_NOT_RECORD'));
});

test('dual-track engine restarts with completed audio and remuxes both tracks',{timeout:30000},async t=>{
 const f=await fixture(t);
 const {id}=await f.api('tasks',{url:f.url+'/v.m4s',audio_url:f.url+'/a.m4s',threads:2});
 const dir=path.join(f.out,'.turbodl-av-'+id);
 await until(()=>fs.existsSync(path.join(dir,id+'-a.complete.verified')));
 await f.stop();await f.start();
 await f.api('tasks/'+id+'/resume',{});
 const done=await until(async()=>{const task=await f.api('tasks/'+id);if(task.status==='failed')throw Error(task.error);return task.status==='finished'&&task;});
 const data=fs.readFileSync(done.save_path);assert.ok(data.includes(Buffer.alloc(64,17))&&data.includes(Buffer.alloc(64,34)));
 assert.equal(f.hits['/a.m4s'],1);
 assert.ok(!fs.existsSync(dir));
});
test('signed playlist needs reauthorization and reuses verified cache after URL refresh',{timeout:30000},async t=>{
 const f=await fixture(t);
 const {id}=await f.api('tasks',{url:f.url+'/h.m3u8?sig=OLD_PRIVATE',threads:1});
 const cache=path.join(f.out,'.turbodl-hls-'+id);
 await until(()=>fs.existsSync(path.join(cache,'000000.seg.verified')));
 await f.stop();
 assert.ok(!fs.readFileSync(path.join(f.root,'checkpoints','media-v1',id+'.json'),'utf8').includes('OLD_PRIVATE'));
 await f.start();
 assert.equal((await f.api('tasks/'+id)).url_expired,true);
 assert.equal((await f.api('tasks/resume-all',{})).skipped,1);
 assert.equal((await f.api('tasks/'+id)).status,'paused');
 await f.api('tasks/'+id+'/replace-url',{url:f.url+'/h.m3u8?sig=UPDATED'});
 await until(async()=> (await f.api('tasks/'+id)).status==='finished');
 assert.equal(f.hits['/s1.ts'],1);
});

test('setup-ai detects all clients, checks live MCP stdio and restores original configuration',{timeout:45000},async t=>{
 const f=await fixture(t);
 const home=path.dirname(f.root);
 const configs=['.codex/config.toml','.gemini/config/mcp_config.json','.cursor/mcp.json','.claude.json','.dsh/cordis.patch.yml'];
 for(const file of configs){
  const p=path.join(home,file);
  fs.mkdirSync(path.dirname(p),{recursive:true});
  fs.writeFileSync(p,file.endsWith('json')?'{"preserve":true}':'');
 }
 await f.cli(['setup-ai']);
 for(const file of configs)assert.match(fs.readFileSync(path.join(home,file),'utf8'),/Turbo-DL[.]exe/);
 const diagnostic=await f.cli(['setup-ai','--check']);
 assert.match(diagnostic,/6 tools OK/);
 await f.cli(['setup-ai','--uninstall']);
 for(const file of configs)assert.equal(fs.readFileSync(path.join(home,file),'utf8'),file.endsWith('json')?'{"preserve":true}':'');
});
test('canceling paused media removes only its owned cache',{timeout:20000},async t=>{
 const f=await fixture(t);
 const {id}=await f.api('tasks',{url:f.url+'/h.m3u8',threads:1});
 const cache=path.join(f.out,'.turbodl-hls-'+id);
 await until(()=>fs.existsSync(path.join(cache,'000000.seg.verified')));
 await f.api('tasks/'+id+'/pause',{});
 await until(async()=> (await f.api('tasks/'+id)).status==='paused');
 const other=path.join(f.out,'unrelated.tmp');fs.writeFileSync(other,'untouched');
 await f.api('tasks/'+id+'/cancel',{});
 await until(()=>!fs.existsSync(cache));
 assert.equal(fs.readFileSync(other,'utf8'),'untouched');
 assert.equal(fs.existsSync(path.join(f.root,'checkpoints','media-v1',id+'.json')),false);
});

test('one owner across ports, shared native and MCP clients, busy shutdown protection',async t=>{
 const f=await fixture(t);
 const token=()=>fs.readFileSync(path.join(f.root,'session.token'),'utf8');
 const original=token();
 const other=String(f.port===17891?17892:17891);
 await Promise.all([other, String(f.port), other].map(port=>f.cli(['serve','--port',port],'')));
 assert.equal(token(),original);
 const msg=Buffer.from(JSON.stringify({action:'status',port:Number(other)}));
 const len=Buffer.alloc(4);len.writeUInt32LE(msg.length);
 const answer=await f.cli(['--native-host'],Buffer.concat([len,msg]));
 const reply=JSON.parse(answer.slice(4));
 assert.equal(reply.port,f.port);
 assert.equal(reply.token,original);
 const task=await f.api('tasks',{url:f.url+'/v.m4s'});
 await assert.rejects(f.api('shutdown',{}),/409/);
 const rpc={jsonrpc:'2.0',id:1,method:'tools/call',params:{name:'list_tasks',arguments:{}}};
 const response=await f.cli(['mcp','--port',other],JSON.stringify(rpc)+'\n');
 assert.equal(JSON.parse(response).result.isError,false);assert.ok(!response.includes(task.id));
 assert.equal(token(),original);
 await f.stop();
 await f.start();
 assert.notEqual(token(),original);
});

test('simultaneous cold starts elect one engine and allow idle shutdown',async t=>{
 const f=await fixture(t);
 await f.stop();
 const candidates=[f.port,f.port,f.port===17892?17893:17892];
 const children=candidates.map(p=>f.startProc(['serve','--port',String(p)]));
 t.after(()=>children.forEach(p=>{if(p.exitCode===null)p.kill();}));
 await until(()=>children.filter(p=>p.exitCode===0).length===2);
 const port=fs.readFileSync(path.join(f.root,'engine.port'),'utf8');
 const token=fs.readFileSync(path.join(f.root,'session.token'),'utf8');
 const owner=children.find(p=>p.exitCode===null);
 assert.equal(String(candidates[children.indexOf(owner)]),port);
 const result=await fetch('http://127.0.0.1:'+port+'/api/shutdown',{method:'POST',headers:{Authorization:'Bearer '+token}});
 assert.equal(result.status,200);
 await until(()=>owner.exitCode===0);
});

test('Verified mirrors deliver exact bytes and reject corrupted files before completion',async t=>{
 const f=await fixture(t), bytes=Buffer.alloc(131072,77),sha256=crypto.createHash('sha256').update(bytes).digest('hex');
 const req={url:f.url+'/bad',mirrors:[f.url+'/good'],sha256,filename:'verified.bin'};
 await assert.rejects(f.api('tasks',{...req,cookie:'secret'}),/400/);
 await assert.rejects(f.api('tasks',{...req,sha256:null}),/400/);
 const {id}=await f.api('tasks',req);
 await until(async()=> (await f.api('tasks/'+id)).status==='finished');
 assert.deepEqual(fs.readFileSync(path.join(f.out,req.filename)),bytes);
 assert.equal((await f.api('tasks/'+id+'/hash',{},'POST')).sha256,sha256);
 const bad=await f.api('tasks',{url:f.url+'/good',filename:'wrong.bin',sha256:'0'.repeat(64)});
 await until(async()=> (await f.api('tasks/'+bad.id)).status==='failed');
 assert(!fs.existsSync(path.join(f.out,'wrong.bin')));
 await delay(250);await f.stop();await f.start();
 assert.equal((await f.api('tasks/'+bad.id)).expected_sha256,'0'.repeat(64));
 await assert.rejects(f.api('tasks/'+bad.id+'/browser-retry',{}),/409/);
 assert(fs.readdirSync(f.out).some(n=>n.endsWith('.invalid')));
});
test('Real native host frames reach the shared test service',async t=>{
 const f=await fixture(t),p=f.startProc(['--native-host']);
 const msg=Buffer.from(JSON.stringify({action:'status',port:f.port})),len=Buffer.alloc(4);len.writeUInt32LE(msg.length);
 const data=[];p.stdout.on('data',b=>data.push(b));p.stdin.end(Buffer.concat([len,msg]));
 await once(p,'exit');const reply=JSON.parse(Buffer.concat(data).subarray(4));
 assert(reply.running&&reply.port===f.port&&reply.token);
});

test('Classified downloads land in a local folder and share the reported memory budget',async t=>{
 const f=await fixture(t), config=await f.api('config');
 const limit=(await f.api('health')).connection_budget;
 assert(limit>=4&&limit<=64);
 await f.api('config',{...config,classify:true});
 const {id}=await f.api('tasks',{url:f.url+'/file.zip',filename:'sample.zip',browser_handover:true});
 await until(async()=> (await f.api('tasks/'+id)).status==='finished');
 assert.deepEqual(fs.readFileSync(path.join(f.out,'压缩包','sample.zip')),Buffer.alloc(131072,77));
});

test('Extension waits for durable queue acknowledgement, deduplicates and delivers the actual file',{timeout:25000},async t=>{
 const f=await fixture(t);
 const vm=require('node:vm'),log=[],event=()=>({addListener(fn){this.fire=fn;}});
 const downloads={onCreated:event(),onChanged:event()};
 for(const op of ['pause','cancel','resume','erase']) downloads[op]=async()=>log.push(op);
 const chrome={downloads,runtime:{id:'self',onMessage:event(),onInstalled:event()},
  contextMenus:{onClicked:event()},notifications:{create(){}},storage:{
   local:{get:async()=>({port:f.port})},
   session:{get:async()=>({engineSessionToken:fs.readFileSync(path.join(f.root,'session.token'),'utf8').trim()})}
  }};
 const ctx=vm.createContext({chrome,URL,console,setTimeout,clearTimeout,AbortSignal,AbortController,navigator:{userAgent:'Test'},
  fetch:async(url,opts)=>{
    const target=new URL(url);
    assert.equal(target.origin,'http://127.0.0.1:'+f.port);
    if(target.pathname==='/api/tasks' && opts.method==='POST'){
     const data=JSON.parse(opts.body);
     assert.equal(data.browser_handover,false);
     assert.equal(data.url,'https://cdn.example.org/attachment?id=1');
     data.url=f.url+'/plain';opts={...opts,body:JSON.stringify(data)};
    }
    const r=await fetch(url,opts);
    if(target.pathname.endsWith('/confirm-queue') && (await r.clone().json()).saved) log.push('saved');
    return r;
  }});
 vm.runInContext(fs.readFileSync(path.resolve(__dirname,'../extension/background.js'),'utf8'),ctx);
 ctx.startHandoverWatcher=()=>{};
 await f.api('config',{...await f.api('config'),max_concurrent_tasks:1});
 const hold=await f.api('tasks',{url:f.url+'/order-hold'});
 for(const id of [88,89])await downloads.onCreated.fire({id,state:'in_progress',url:'https://cdn.example.org/attachment?id=1',filename:'payload.bin',totalBytes:131072});
 assert.deepEqual(log,['pause','saved','cancel','erase','pause','saved','cancel','erase']);
 const pending=(await f.api('tasks')).filter(t=>t.status==='queued');
 assert.equal(pending.length,1);
 await f.api('tasks/'+hold.id+'/cancel',{});
 const done=await until(async()=>{const row=await f.api('tasks/'+pending[0].id);return row.status==='finished'&&row});
 assert.equal(f.hits['/plain'],1);assert.deepEqual(fs.readFileSync(done.save_path),Buffer.alloc(131072,77));
});

for(const mode of ['none','silent','chunked','changed','always']){
 test('Interrupted body without Range support: '+mode,{timeout:20000},async t=>{
  const f=await fixture(t);
  const {id}=await f.api('tasks',{url:f.url+'/dropped-'+mode,threads:1});
  const done=await until(async()=>{
   const row=await f.api('tasks/'+id);
   return ['finished','failed'].includes(row.status)&&row;
  });
  const requests=f.hits.requests;
  assert.equal(requests.length,['silent','always'].includes(mode)?3:2);
  assert.ok(requests[1].time-requests[0].time>=500);
  assert.ok(!requests[0].range && !requests.at(-1).range);
  if(mode==='silent') assert.match(requests[1].range,/^bytes=1048576-/);
  else assert.ok(requests.every(r=>!r.range));
  if(['changed','always'].includes(mode)){
   assert.equal(done.status,'failed');
   assert.equal(fs.existsSync(done.save_path),false);
   assert.ok(!fs.readdirSync(f.out).some(x=>x.endsWith('.turbodl')));
   return;
  }
  assert.equal(done.status,'finished',done.error);
  assert.equal(done.handover_pending,false);
  assert.equal(done.supports_range,false);
  assert.deepEqual(fs.readFileSync(done.save_path),Buffer.alloc(mode==='chunked'?512*1024:4*1024*1024,2));
 });
}
test('A full restart respects Retry-After and never uses a partial request',async t=>{
 const f=await fixture(t);
 const {id}=await f.api('tasks',{url:f.url+'/dropped-wait',threads:32});
 const row=await until(async()=>{
  const result=await f.api('tasks/'+id);
  if(result.status==='failed')throw Error(result.error);
  return result.status==='finished'&&result;
 });
 assert.equal(f.hits.requests.length,3);
 assert.ok(f.hits.requests.every(r=>!r.range));
 assert.ok(f.hits.requests[2].time-f.hits.requests[1].time>=1900);
 assert.deepEqual(fs.readFileSync(row.save_path),Buffer.alloc(4*1024*1024,2));
});
test('Cancel during a non-range retry wait prevents another request',async t=>{
 const f=await fixture(t);
 const {id}=await f.api('tasks',{url:f.url+'/dropped-always',threads:32});
 await until(async()=> (await f.api('tasks/'+id)).retry_seconds>0);
 await f.api('tasks/'+id+'/cancel',{});
 await delay(850);
 assert.equal(f.hits.requests.length,1);
 assert.ok(!fs.readdirSync(f.out).some(x=>x.endsWith('.turbodl')));
});
test('Non-range server keeps a single transfer and direct output, browser retry requires failed HTTP', {timeout:25000},async t=>{
 const f=await fixture(t);
 const {id}=await f.api('tasks',{url:f.url+'/no-range',threads:32});
 const done=await until(async()=>{const row=await f.api('tasks/'+id);return row.status==='finished'&&row});
 assert.equal(done.supports_range,false);
 assert.equal(f.hits['/no-range'],1);
 assert.equal(done.handover_pending,false);
 assert.deepEqual(fs.readFileSync(done.save_path),Buffer.concat([Buffer.alloc(4194304,1),Buffer.alloc(4194304,2)]));
 await assert.rejects(f.api('tasks/'+id+'/browser-retry',{}),/409/);
 const failed=await f.api('tasks',{url:f.url+'/bad'});
 await until(async()=> (await f.api('tasks/'+failed.id)).status==='failed');
 assert.equal((await f.api('tasks/'+failed.id+'/browser-retry',{})).url,f.url+'/bad');
});

test('Confirm a real HTTP 429 wait and verify the resumed payload', {timeout:25000},async t=>{
 const f=await fixture(t);
 const {id}=await f.api('tasks',{url:f.url+'/throttle',threads:4});
 await until(async()=> (await f.api('tasks/'+id)).retry_seconds>0);
 assert.equal((await f.api('tasks/'+id+'/confirm-queue',{})).saved,true);
 const done=await until(async()=>{const row=await f.api('tasks/'+id);return row.status==='finished'&&row});
 assert.equal(f.hits['/throttle'],2);
 assert.deepEqual(fs.readFileSync(done.save_path),Buffer.alloc(131072,77));
});

test('Queue moves alter actual start order and reject stale targets', {timeout:25000},async t=>{
 const f=await fixture(t);
 await f.api('config',{...await f.api('config'),max_concurrent_tasks:1});
 const ids=[];
 for(const key of ['hold','a','b','c'])ids.push((await f.api('tasks',{url:f.url+'/order-'+key})).id);
 const [hold,a,b,c]=ids;
 assert.equal((await f.api('tasks/'+hold+'/confirm-queue',{})).saved,false);
 assert.equal((await f.api('tasks/'+a+'/confirm-queue',{})).saved,true);
 await assert.rejects(f.api('tasks/'+a+'/browser-retry',{}),/409/);
 const move=(id,target,after)=>f.api('tasks/'+id+'/move',{target,after});
 const order=async()=> (await f.api('tasks')).filter(x=>x.status==='queued').map(x=>x.id);
 await move(c,a,false);
 assert.deepEqual(await order(),[c,a,b]);
 await move(a,b,true);
 await assert.rejects(move(hold,c,true),/409/);
 await assert.rejects(move(b,b,true),/409/);
 await assert.rejects(move(c,'missing',false),/409/);
 assert.deepEqual(await order(),[c,b,a]);
 await f.api('tasks/'+hold+'/cancel', {});
 await until(async()=> (await f.api('tasks/'+a)).status==='finished');
 assert.deepEqual(Object.keys(f.hits).filter(k=>/^\/order-[abc]$/.test(k)),['/order-c','/order-b','/order-a']);
});

test('MCP owner can list and delete only own tasks, browser sees both', {timeout:20000},async t=>{
 const f=await fixture(t),url=f.url+'/owner';
 const blocked=http.createServer((req,res)=>{f.hits.privateHit=true;res.end('unexpected');});
 blocked.listen(0,'127.0.0.1');await once(blocked,'listening');f.hits.blockedPort=blocked.address().port;
 t.after(()=>{blocked.closeAllConnections();blocked.close();});
 const browser=await f.api('tasks',{url});
 const child=f.startProc(['mcp','--port',String(f.port)]);
 try {
 const lines=require('node:readline').createInterface({input:child.stdout})[Symbol.asyncIterator]();
 let id=0;
 async function call(name,args={}){
  child.stdin.write(JSON.stringify({jsonrpc:'2.0',id:++id,method:'tools/call',params:{name,arguments:args}})+'\n');
  return JSON.parse((await lines.next()).value).result;
 }
 const own=JSON.parse((await call('download_file',{url,wait:true})).content[0].text).task_id;
 assert.ok(own&&own!==browser.id);
 assert.deepEqual(JSON.parse((await call('list_tasks')).content[0].text).tasks.map(x=>x.task_id),[own]);
 assert.ok((await f.api('tasks')).some(x=>x.id===own));
 assert.equal((await call('control_task',{task_id:browser.id,action:'delete'})).isError,true);
 assert.equal((await call('control_task',{task_id:own,action:'delete'})).isError,false);
 assert.equal((await call('download_batch',{urls:[url,'http://localhost/private']})).isError,true);
 assert.equal((await call('inspect_media',{url:'http://127.0.0.1:1/no.m3u8'})).isError,true);
 assert.equal((await call('inspect_media',{url:f.url+'/jump.m3u8'})).isError,true);
 assert.ok(f.hits['/jump.m3u8']);assert.equal(f.hits.privateHit,undefined);
 }finally{const exited=once(child,'exit');child.stdin.end();await exited;}
});

test('redirect removes login headers and private referrer, file reaches disk',async t=>{
 const f=await fixture(t);
 const {id}=await f.api('tasks',{url:f.url+'/jump',cookie:'sid=DO_NOT_RECORD',referer:f.url+'/private?token=DO_NOT_RECORD',extra_headers:{authorization:'Bearer DO_NOT_RECORD'}});
 await until(async()=> (await f.api('tasks/'+id)).status==='finished');
 assert.ok(f.hits.sourceCredentials);
 assert.ok(f.hits['/land']);
 assert.equal(f.hits.leak,undefined);
 assert.equal(fs.statSync((await f.api('tasks/'+id)).save_path).size,131072);
});

test('legacy signed checkpoint migrates to DPAPI and survives a second startup',async t=>{
 const f=await fixture(t);
 await f.stop();
 const id=crypto.randomUUID(),temp=path.join(f.out,'legacy.bin.turbodl'),url=f.url+'/legacy?signature=DO_NOT_RECORD';
 fs.writeFileSync(temp,Buffer.alloc(1024));
 const file=path.join(f.root,'checkpoints',id+'.json');
 fs.mkdirSync(path.dirname(file),{recursive:true});
 fs.writeFileSync(file,JSON.stringify({task_id:id,url,effective_url:url,save_dir:f.out,total_size:131072,supports_range:true,downloaded:1024,max_threads:1,filename:'legacy.bin',temp_path:temp,final_path:path.join(f.out,'legacy.bin'),segments:[{id:0,start:0,end:131072,done:1024,state:'downloading'}]}));
 for(let i=0;i<2;i++){
  if(i)await f.stop();
  await f.start();
  assert.equal((await f.api('tasks/'+id)).status,'paused');
  const blob=fs.readFileSync(file);
  assert.ok(blob.toString('ascii',0,15).startsWith('33Turbo-DPAPI-1'));
  assert.ok(!blob.includes('DO_NOT_RECORD'));
 }
});

test('Paused and waiting jobs share one persistent order, resume-all starts in order', {timeout:30000},async t=>{
 const f=await fixture(t);
 await f.api('config',{...await f.api('config'),max_concurrent_tasks:1});
 const add=async key=>(await f.api('tasks',{url:f.url+'/order-'+key+'?signature=PRIVATE_QUEUE_VALUE',cookie:'sid=PRIVATE_QUEUE_VALUE'})).id;
 const hold=await add('hold'),a=await add('a'),b=await add('b'),c=await add('c');
 assert.equal((await f.api('tasks/'+b+'/confirm-queue',{})).saved,true);
 const removed=await add('removed');
 await f.api('tasks/'+removed+'/pause',{});
 await f.api('tasks/'+removed,null,'DELETE');
 const op=(id,action,body={})=>f.api('tasks/'+id+'/'+action,body);
 const queue=async()=> (await f.api('tasks')).filter(t=>['queued','paused'].includes(t.status));
 const order=async()=> (await queue()).map(t=>t.id);
 await op(c,'pause');
 await op(c,'move',{target:a,after:false});
 assert.deepEqual(await order(),[c,a,b]);
 await op(b,'move',{target:c,after:true});
 assert.deepEqual(await order(),[c,b,a]);
 await op(a,'pause');await op(a,'priority');
 assert.deepEqual(await order(),[a,c,b]);
 assert.deepEqual((await queue()).map(t=>t.status),['paused','paused','queued']);
 await assert.rejects(op(a,'move',{target:hold,after:false}),/409/);
 assert.equal(f.hits['/order-a'],undefined);
 const saved=fs.readFileSync(path.join(f.root,'checkpoints','queue-v1.bin'));
 assert.ok(saved.toString('ascii',0,15).startsWith('33Turbo-DPAPI-1'));
 assert.ok(!saved.includes('PRIVATE_QUEUE_VALUE'));
 await f.stop();await f.start();
 assert.deepEqual(await order(),[hold,a,c,b]);
 await f.api("tasks/"+hold,null,"DELETE");
 assert.deepEqual(await order(),[a,c,b]);
 assert.ok((await queue()).every(t=>t.status==='paused'));
 await op(b,'move',{target:a,after:false});
 await f.stop();await f.start();
 assert.deepEqual(await order(),[b,a,c]);
 assert.equal(f.hits['/order-b'],undefined);
 assert.equal((await f.api('tasks/resume-all',{})).skipped,0);
 await until(async()=> (await f.api('tasks/'+c)).status==='finished');
 assert.deepEqual(Object.keys(f.hits).filter(k=>/^\/order-[abc]$/.test(k)),['/order-b','/order-a','/order-c']);
 for(const id of [a,b,c])assert.deepEqual(fs.readFileSync((await f.api('tasks/'+id)).save_path),Buffer.alloc(131072,77));
 await f.stop();await f.start();
 assert.deepEqual(await order(),[]);
});

test('Extensionless HLS and DASH save the actual media bytes with the selected handler', {timeout:30000},async t=>{
 const f=await fixture(t);
 for (const kind of ['hls','dash']) {
   const url=f.url+'/playlist/'+kind;
   const info=await f.api(kind+'/inspect',{url});
   assert.ok(info.total_duration_secs>=8);
   if(kind==='dash') assert.equal(info.variants[0].frame_rate,60);
   const {id}=await f.api('tasks',{url,manifest_kind:kind,filename:'lesson_'+kind,threads:2});
   const done=await until(async()=>{
     const state=await f.api('tasks/'+id);
     if(state.status==='failed')throw Error(state.error);
     return state.status==='finished' && state;
   });
   assert.equal(fs.statSync(done.save_path).size,8192);
   assert.deepEqual(fs.readFileSync(done.save_path),Buffer.concat([1,2,3,4].map(i=>Buffer.alloc(2048,i))));
 }
});

test('complete DASH periods in order, reject gaps and unfinished HLS', {timeout:60000},async t=>{
 const f=await fixture(t);
 for(const file of ['two.mpd','gap.mpd','live.m3u8']){
  const {id}=await f.api('tasks',{url:f.url+'/'+file,threads:1});
  const done=await until(async()=>{const row=await f.api('tasks/'+id);return ['finished','failed'].includes(row.status)&&row;});
  if(file==='two.mpd'){
   assert.equal(done.status,'finished',done.error);
   assert.deepEqual(fs.readFileSync(done.save_path),Buffer.concat([Buffer.alloc(2048,1),Buffer.alloc(2048,2)]));
  }else{
   assert.equal(done.status,'failed');
   assert.match(done.error,/直播尚未结束|多个节目段/);
  }
 }
 assert.equal(f.hits['/s1.ts'],1);
 assert.equal(f.hits['/s2.ts'],1);
});

test('replace-url rejects missing validator and resumes cleanly with matching strong ETag and bytes', {timeout:30000}, async t=>{
 const f=await fixture(t);
 const {id}=await f.api('tasks',{url:f.url+'/repl-orig',threads:1});
 await until(async()=> (await f.api('tasks/'+id)).downloaded>=16384);
 await f.api('tasks/'+id+'/pause',{});
 await until(async()=> (await f.api('tasks/'+id)).status==='paused');
 await assert.rejects(f.api('tasks/'+id+'/replace-url',{url:f.url+'/repl-noval'}),/ETag|版本标识/);
 await f.api('tasks/'+id+'/replace-url',{url:f.url+'/repl-good'});
 const done=await until(async()=>{const row=await f.api('tasks/'+id);if(row.status==='failed')throw Error(row.error);return row.status==='finished'&&row;});
 assert.deepEqual(fs.readFileSync(done.save_path),Buffer.alloc(131072,0x33));
});

test('Multi-mirror striped download pulls from both healthy mirrors and verifies SHA-256', {timeout:35000}, async t=>{
 const f=await fixture(t);
 // First trigger one request? No, generate deterministic hash cleanly via server route probe:
 const dest=path.join(f.out,'striped.bin');
 // Pre-compute hash by fetching mirror list? Better: read via HTTP once before calling CLI.
 const full=Buffer.from(await (await fetch(f.url+'/stripe-m1')).arrayBuffer());
 const sum=crypto.createHash('sha256').update(full).digest('hex');
 f.hits['/stripe-m1']=0; f.hits['/stripe-m2']=0;
 await f.cli(['get',f.url+'/stripe-m1','--mirror',f.url+'/stripe-m2','--sha256',sum,'--no-proxy','-t','8','-o',dest]);
 assert.ok(f.hits['/stripe-m1']>=2,'mirror 1 should handle probe + data range: '+f.hits['/stripe-m1']);
 assert.ok(f.hits['/stripe-m2']>=2,'mirror 2 should handle probe + data range: '+f.hits['/stripe-m2']);
 assert.equal(crypto.createHash('sha256').update(fs.readFileSync(dest)).digest('hex'),sum);
});

test('Poisoned-tail mirror triggers SHA-256 quarantine and falls back to clean mirror', {timeout:35000}, async t=>{
 const f=await fixture(t);
 const full=Buffer.from(await (await fetch(f.url+'/stripe-m2')).arrayBuffer());
 const sum=crypto.createHash('sha256').update(full).digest('hex');
 const dest=path.join(f.out,'recovered.bin');
 await f.cli(['get',f.url+'/stripe-poison','--mirror',f.url+'/stripe-m2','--sha256',sum,'--no-proxy','-t','4','-o',dest]);
 assert.equal(crypto.createHash('sha256').update(fs.readFileSync(dest)).digest('hex'),sum);
});
