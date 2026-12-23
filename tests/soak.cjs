const {spawn,execFileSync}=require('node:child_process');
const {createInterface}=require('node:readline');
const {once}=require('node:events');
const {setTimeout:delay}=require('node:timers/promises');
const assert=require('node:assert/strict');
const path=require('node:path');
const seconds=Number(process.argv[2]||3600);
if(!(seconds>=60&&seconds<=86400))throw Error('duration must be 60–86400 seconds');
const file=path.resolve(process.env.CARGO_TARGET_DIR||'target','debug','Turbo-DL.exe');
const child=spawn(file,['mcp'],{windowsHide:true});
const lines=createInterface({input:child.stdout})[Symbol.asyncIterator]();
const sample=()=>Number(execFileSync('powershell.exe',['-NoProfile','-Command','(Get-Process -Id '+child.pid+').PrivateMemorySize64'],{windowsHide:true,encoding:'utf8'}).trim());
(async()=>{
 const start=Date.now();let count=0;const samples=[];
 const watchdog=setTimeout(()=>child.kill(),(seconds+45)*1000);
 try{
 while(Date.now()-start<seconds*1000){
 for(let i=0;i<100;i++){
 const id=++count;
 child.stdin.write(JSON.stringify({jsonrpc:'2.0',id,method:i%3===0?'tools/list':'ping'})+'\n');
 const r=JSON.parse((await lines.next()).value);assert.equal(r.id,id);
 if(i%3===0)assert.equal(r.result.tools.length,6);
 }
 if(!samples.length||Date.now()-samples.at(-1).time>=15000)samples.push({time:Date.now(),memory:sample()});
 await delay(150);
 }
 const end=sample(),baseline=samples[0].memory;
 console.log({seconds,count,baseline,end,peak:Math.max(...samples.map(s=>s.memory),end)});
 assert.ok(end-baseline<32*1024*1024,'Private memory growth exceeds 32 MiB');
 }finally{clearTimeout(watchdog);child.stdin.end();if(child.exitCode===null&&child.signalCode===null)await once(child,'exit');}
})().catch(e=>{console.error(e.message);process.exitCode=1});
