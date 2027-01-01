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
};
function hash(bytes) { return crypto.createHash('sha256').update(bytes).digest('hex'); }
async function run(exe, name, data, root, round) {
  const c = cases[name], n = c.size * MiB;
  const out = path.join(root, c.pieces ? 'out.ts' : 'out.bin');
  const expected = hash(data.subarray(0,n));
  let requests = 0, open = 0, peak = 0, sent = 0;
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
    requests++; peak = Math.max(peak, ++open);
    const rate = (requests === 2 && c.slow) || c.rate;
    res.on('close', () => open--);
    if (c.latency) await delay(c.latency);
    if (res.destroyed) return;
    const headers = {'Content-Length':end-start,'Accept-Ranges':c.noRange?'none':'bytes',ETag:'"v1"'};
    if (r) headers['Content-Range'] = 'bytes '+start+'-'+(end-1)+'/'+n;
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
    const start = performance.now();
    const child = spawn(exe,['get',url,'-o',c.dash?path.join(root,'out.mp4'):out,'-t','32','--no-proxy',...extra],{
      cwd:root, env:{...process.env,TURBO_TEST_HOME:root}, windowsHide:true,timeout:45000});
    let stderr = '';
    child.stderr.on('data',b=>stderr+=b);
    child.stdout.resume();
    const [code] = await once(child,'exit');
    const ms = Math.round(performance.now()-start);
    assert.equal(code,0,stderr);
    assert.equal(fs.statSync(out).size,n);
    assert.equal(hash(fs.readFileSync(out)),expected);
    if(c.noRange) assert.equal(requests,1);
    fs.unlinkSync(out);
    console.log(JSON.stringify({round,name,exe:path.basename(exe),ms,requests,peak,sentMiB:+(sent/MiB).toFixed(2)}));
  } finally { server.closeAllConnections(); server.close(); }
}
async function main() {
  const exes = process.argv.slice(2).map(v=>path.resolve(v));
  assert.ok(exes.length,'Pass one or more optimized test executables');
  const names = process.env.CASES?.split(',') || Object.keys(cases);
  const data = crypto.randomBytes(Math.max(...names.map(k=>cases[k].size))*MiB);
  const root = fs.mkdtempSync(path.join(os.tmpdir(),'33turbo-throughput-'));
  try {
    for(let i=0;i<Number(process.env.ROUNDS||3);i++){
      for(const name of names) for(const exe of exes) await run(exe,name,data,root,i+1);
      exes.reverse();
    }
  } finally { fs.rmSync(root,{recursive:true,force:true,maxRetries:5}); }
}
main().catch(e=>{console.error(e); process.exitCode=1;});
