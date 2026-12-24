const {spawnSync}=require('node:child_process'),fs=require('node:fs'),path=require('node:path'),os=require('node:os'),crypto=require('node:crypto');
const ext=path.resolve('extension');
const id=crypto.createHash('sha256').update(Buffer.from(JSON.parse(fs.readFileSync(path.join(ext,'manifest.json'))).key,'base64')).digest('hex').slice(0,32).replace(/./g,c=>String.fromCharCode(97+parseInt(c,16)));
for(const [name,rel] of [['Chrome','Google/Chrome/Application/chrome.exe'],['Edge','Microsoft/Edge/Application/msedge.exe']]){
const exe=[process.env.ProgramFiles,process.env['ProgramFiles(x86)'],process.env.LOCALAPPDATA].filter(Boolean).map(base=>path.join(base,rel)).find(p=>fs.existsSync(p));
if(!exe)continue;
const dir=fs.mkdtempSync(path.join(os.tmpdir(),'33turbo-real-'));
try{
const r=spawnSync(exe,['--headless=new','--no-first-run','--no-default-browser-check','--disable-background-networking','--disable-sync','--user-data-dir='+dir,'--disable-extensions-except='+ext,'--load-extension='+ext,'--virtual-time-budget=1800','--dump-dom','chrome-extension://'+id+'/popup.html'],{encoding:'utf8',timeout:22000,windowsHide:true,maxBuffer:4000000});
const ok=r.stdout?.includes('id="allToggle"') && r.stdout.includes('id="pinNote"');
console.log(name,ok?'MV3 loaded':'MV3 load unverified',r.status);
if(!ok)process.exitCode=1;
}finally{try{fs.rmSync(dir,{recursive:true,force:true,maxRetries:6,retryDelay:250})}catch{}}
}