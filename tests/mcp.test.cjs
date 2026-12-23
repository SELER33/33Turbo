const test = require('node:test');
const assert = require('node:assert/strict');
const {spawnSync} = require('node:child_process');
const path = require('node:path');
const exe = path.resolve(process.env.CARGO_TARGET_DIR || 'target',process.env.TEST_PROFILE || 'debug','Turbo-DL.exe');

function rpc(lines){
  const input = lines.map(l=>typeof l==='string'?l:JSON.stringify({jsonrpc:'2.0',...l})).join('\n')+'\n';
  const r=spawnSync(exe,['mcp'],{input,encoding:'utf8',timeout:10000,windowsHide:true});
  if(r.error) throw r.error;
  assert.equal(r.status,0,r.stderr);
  return r.stdout.trim().split(/\r?\n/).map(l=>JSON.parse(l));
}
test('Real stdio process negotiates MCP and exposes six tools without replying to notifications',()=>{
  const replies=rpc([{id:1,method:'initialize',params:{protocolVersion:'2025-03-26',capabilities:{},clientInfo:{name:'local-test',version:'1'}}},
    {method:'notifications/initialized'},{id:'p',method:'ping'},{id:3,method:'tools/list'}]);
  assert.deepEqual(replies.map(r=>r.id),[1,'p',3]);
  assert.equal(replies[0].result.protocolVersion,'2025-03-26');
  assert.equal(replies[0].result.serverInfo.name,'33turbo');
  assert.deepEqual(replies[1].result,{});
  assert.deepEqual(replies[2].result.tools.map(t=>t.name).sort(),
    ['control_task','download_batch','download_file','inspect_media','list_tasks','speedtest']);
});
test('Malformed JSON and unknown methods do not terminate the stream',()=>{
  const [bad,unknown,ping]=rpc(['{',{id:1,method:'invalid'},{id:2,method:'ping'}]);
  assert.equal(bad.error.code,-32700);
  assert.equal(unknown.error.code,-32601);
  assert.deepEqual(ping.result,{});
});
test('Tool calls reject non-HTTP downloads before starting an engine',()=>{
  const [reply]=rpc([{id:7,method:'tools/call',params:{name:'download_file',arguments:{url:'file:///invalid'}}}]);
  assert.equal(reply.id,7);
  assert.equal(reply.result.isError,true);
  assert.match(reply.result.content[0].text,/http/i);
});
