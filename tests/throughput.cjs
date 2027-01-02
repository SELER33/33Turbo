// Local, real-file A/B benchmark. Use optimized test builds with debug assertions
// enabled so TURBO_TEST_HOME isolates configuration and checkpoints on Windows.
const {spawn} = require('node:child_process');
const {once} = require('node:events');
const {setTimeout: delay} = require('node:timers/promises');
const {performance} = require('node:perf_hooks');
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const http = require('node:http');
const crypto = require('node:crypto');
const assert = require('node:assert/strict');
const MiB = 1024 * 1024;
const cases = {
  perStream: {size:24, rate:2, latency:30},
  large: {size:96, rate:16, latency:60},
  uneven: {size:12, rate:3, latency:40, slow:0.375},
  longRTT: {size:16, rate:4, latency:120},
  shared: {size:16, total:8, latency:30},
  single: {size:4, rate:4, latency:25, noRange:true},
  fast: {size:96, latency:0},
  tiny: {size:1/8, latency:0},
  hls: {size:8, latency:20, pieces:64},
  dash: {size:8, latency:20, pieces:64, dash:true},
  mirrors: {size:1, latency:20, mirror:true},
  local_1GiB: {size:1024, latency:0},
  weak_66_35: {size:66.35, latency:220, rate:2},
  veryWeak: {size:4, latency:220, rate:0.125},
};
function hash(bytes) { return crypto.createHash('sha256').update(bytes).digest('hex'); }
async function fileHash(file) {
  const h = crypto.createHash('sha256');
  for await (const chunk of fs.createReadStream(file,{highWaterMark:MiB})) h.update(chunk);
  return h.digest('hex');
}
async function run(exe, name, data, expected, root, round) {
  const c = cases[name], n = Math.round(c.size * MiB);
  const out = path.join(root, c.pieces ? 'out.ts' : 'out.bin');
  let requests = 0, open = 0, peak = 0, sent = 0, first, lastClose;
  const server = http.createServer(async (req, res) => {
    res.on('error', () => {});
    if (req.url === '/unresponsive.bin') return;
    if (req.url === '/file.mpd') {
      return res.end('<MPD type="static" mediaPresentationDuration="PT'+c.pieces+'S"><Period>'+
        '<AdaptationSet mimeType="video/mp2t"><Representation id="v" bandwidth="30000" width="640" height="480">'+
        '<SegmentList timescale="1" duration="1">'+
        Array.from({length:c.pieces},(_,i)=>'<SegmentURL media="'+i+'.ts"/>').join('')+
        '</SegmentList></Representation></AdaptationSet></Period></MPD>');
    }
    if (req.url === '/file.m3u8') {
      return res.end('#EXTM3U\n#EXT-X-TARGETDURATION:1\n' +
        Array.from({length:c.pieces}, (_,i) => '#EXTINF:1,\n'+i+'.ts\n').join('') + '#EXT-X-ENDLIST\n');
    }
    const r = req.headers.range?.match(/^bytes=(\d+)-(\d*)$/);
    const start = c.pieces ? Number(req.url.slice(1,-3)) * (n/c.pieces) : Number(r?.[1] || 0);
    const end = c.pieces ? start + n/c.pieces : r?.[2] ? Number(r[2])+1 : n;
    first ??= performance.now();
    requests++; peak = Math.max(peak, ++open);
    const rate = (requests === 2 && c.slow) || c.rate;
    res.on('close', () => {open--;lastClose=performance.now();});
    if (c.latency) await delay(c.latency);
    if (res.destroyed) return;
    const headers = {'Content-Length':end-start,'Accept-Ranges':c.noRange?'none':'bytes',ETag:'"v1"'};
    if (r) headers['Content-Range'] = 'bytes '+start+'-'+(end-1)+'/'+n;
    if(typeof exe==='object')headers['Content-Disposition']='attachment; filename="out.bin"';
    res.writeHead(r?206:200, headers);
    res.flushHeaders();
    let last = performance.now(), credit = 0;
    for(let i=start; i<end && !res.destroyed;) {
      if (c.rate || c.total) {
        await delay(10);
        if (res.destroyed) break;
        const now = performance.now();
        credit += (now-last) * (rate || c.total/Math.max(1,open)) * MiB / 1000;
        last = now;
      } else credit = 65536;
      const count = Math.min(end-i, Math.floor(credit));
      const ok = res.write(data.subarray(i,i+count));
      sent += count; i += count; credit -= count;
      if (!ok && !res.destroyed) await new Promise(resolve => {
        const done = () => { res.off('drain',done);res.off('close',done);resolve(); };
        res.once('drain',done);res.once('close',done);
      });
    }
    res.end();
  });
  server.listen(0,'127.0.0.1');
  await once(server,'listening');
  try {
    const origin = 'http://127.0.0.1:'+server.address().port;
    const url = origin+(c.dash?'/file.mpd':c.pieces?'/file.m3u8':'/file.bin');
    const extra = c.mirror ? ['--mirror',origin+'/unresponsive.bin','--sha256',expected] : [];
    const threads = Number(process.env.BENCH_THREADS || 32);
    assert.ok(Number.isInteger(threads) && threads>=1 && threads<=64);
    let start, elapsed, stderr = '';
    if(typeof exe==='object'){
      assert.ok(!c.pieces&&!c.mirror,'Chrome reference supports ordinary HTTP files only');
      ({start,elapsed}=await exe.download(url));
    }else{
      start = performance.now();
      const child = spawn(exe,['get',url,'-o',c.dash?path.join(root,'out.mp4'):out,'-t',String(threads),'--no-proxy',...extra],{
        cwd:root, env:{...process.env,TURBO_TEST_HOME:root,TURBO_TEST_TIMING:'1'}, windowsHide:true,timeout:45000});
      child.stderr.on('data',b=>stderr+=b);
      child.stdout.resume();
      const closed=once(child,'close');
      const [code] = await once(child,'exit');
      elapsed = performance.now()-start;
      await closed;
      assert.equal(code,0,stderr);
      assert.doesNotMatch(stderr,/TURBO_TEST_MOVE_CONFLICT/);
    }
    const ms = Math.round(elapsed);
    assert.equal(fs.statSync(out).size,n);
    assert.equal(await fileHash(out),expected);
    assert.ok(requests>0 && sent>=n, 'Server transfer counters incomplete');
    if(c.noRange) assert.equal(requests,1);
    fs.unlinkSync(out);
    const phases=stderr.match(/TURBO_PHASE_US (\d+) (\d+) (\d+) (\d+)/);
    const [toLastQueueMs,drainMs,syncMs,verifyPublishMs]=phases?phases.slice(1).map(s=>Number(s)/1000):[];
    const row={round,name,exe:typeof exe==='object'?exe.product:path.basename(exe),ms,
      threads:typeof exe==='object'?null:threads,requests,peak,sentMiB:+(sent/MiB).toFixed(3),
      firstRequestMs:Math.round(first-start),lastCloseMs:lastClose&&Math.round(lastClose-start),
      toLastQueueMs,drainMs,syncMs,verifyPublishMs,
      sentBytes:sent,bytes:n,MiBs:n*1000/(MiB*elapsed),sha256:expected};
    console.log(JSON.stringify(row));
    return row;
  } finally { server.closeAllConnections(); server.close(); }
}
function checkGates(rows){
  const median=(name,field)=>{
    const a=rows.filter(r=>r.name===name).map(r=>r[field]).sort((a,b)=>a-b);
    assert.ok(a.length>=3,'Need at least three runs for '+name);
    return (a[Math.floor((a.length-1)/2)]+a[Math.floor(a.length/2)])/2;
  };
  const win = process.platform==='win32';
  assert.ok(win||process.platform==='linux','No thresholds for this platform');
  const checks=[
    ['1 GiB GET median',median('local_1GiB','requests'),'<=',12],
    ['1 GiB MiB/s median',median('local_1GiB','MiBs'),'>=',win?650:396],
    ['Weak MiB/s median',median('weak_66_35','MiBs'),'>=',win?23.5:10.2],
    ...rows.filter(r=>r.name==='fast').map(r=>['Fast GET #'+r.round,r.requests,'<=',4]),
    ...rows.filter(r=>r.name==='shared').map(r=>['Shared sent MiB #'+r.round,r.sentBytes/MiB,'<=',16.3])
  ];
  const bad=checks.filter(([,v,op,limit])=>op==='>='?v<limit:v>limit);
  console.error(JSON.stringify({platform:process.platform,checks,bad}));
  assert.equal(bad.length,0,'Candidate did not meet all performance gates');
}
async function main() {
  const exes = process.argv.slice(2).map(v=>v==='@chrome'?v:path.resolve(v));
  assert.ok(exes.length,'Pass one or more optimized test executables');
  const gate=process.env.GATES==='1', candidate=exes.at(-1);
  const names = process.env.CASES?.split(',') || Object.keys(cases).filter(k=>gate||!['local_1GiB','weak_66_35','veryWeak'].includes(k));
  const rounds=Number(process.env.ROUNDS||3);
  assert.ok(Number.isInteger(rounds) && rounds>0);
  if(gate){
    assert.ok(rounds>=3);
    for(const key of ['local_1GiB','weak_66_35','fast','shared']) assert.ok(names.includes(key),key);
  }
  const data = crypto.randomBytes(Math.round(Math.max(...names.map(k=>cases[k].size))*MiB));
  const hashes=new Map(names.map(k=>[k,hash(data.subarray(0,Math.round(cases[k].size*MiB)))]));
  const rows=[];
  const root = fs.mkdtempSync(path.join(os.tmpdir(),'33turbo-throughput-'));
  let chrome;
  try {
    if(exes.includes('@chrome')){
      assert.notEqual(candidate,'@chrome','Put the candidate CLI last');
      chrome=await require('./benchmark-chrome.cjs')(root);
      exes[exes.indexOf('@chrome')]=chrome;
    }
    for(let i=0;i<rounds;i++){
      for(const name of names) for(const exe of exes) {
        const row=await run(exe,name,data,hashes.get(name),root,i+1);
        if(exe===candidate) rows.push(row);
      }
      if(exes.length===2)exes.reverse();
      else exes.push(exes.shift());
    }
    if(gate)checkGates(rows);
  } finally {
    await chrome?.close();
    fs.rmSync(root,{recursive:true,force:true,maxRetries:10,retryDelay:150});
  }
}
main().catch(e=>{console.error(e); process.exitCode=1;});
