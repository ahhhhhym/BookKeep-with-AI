// 从根目录运行 cargo build --locked --manifest-path src-tauri/Cargo.toml
// 然后运行 node tests/desktop/review-close.mjs。需要空闲的 5273 端口。
// 为每次运行建立独立临时目录并打印路径。仅向本次启动的调试窗口发送关闭请求。
import {createServer} from 'vite';
import {spawn,execFileSync} from 'node:child_process';
import {mkdtempSync} from 'node:fs';
import {tmpdir} from 'node:os';
import path from 'node:path';
import {once} from 'node:events';

async function exercise(api, send) {
  // 保留真实窗口事件、关闭握手与分类查询。仅替换图片和审核数据，避免上传与写入真实交易。
  const ok = data => ({ok:true, data});
  const asset = {id:'fixture', width:300, height:150, version:1, originalRetained:true};
  const url = document.createElement('canvas').toDataURL();
  const approvals = [];
  const decisions = [];
  const resolve = api.windowLifecycle.resolveClose;
  api.windowLifecycle.resolveClose = async input => {
    const result = await resolve(input);
    if (result.ok) decisions.push(input);
    return result;
  };
  let finishSave, finishApproval;
  Object.assign(api.image, {
    select: async () => ok({tokens:['fixture']}),
    import: async () => ok({results:[{asset}]}),
    resource: async () => ok({url}),
    prepare: () => new Promise(done => { finishSave = () => done(ok({...asset,version:2,preparedHash:'test'})); }),
  });
  const current = {amountFen:123, occurredDate:'2026-01-01', occurredTime:null, timePrecision:'date',
    name:'合成样本', merchant:null, categoryId:'cat_other', transactionKind:'expense', amountBasis:'line_payment',groupKey:null};
  const items = Array.from({length:101}, (_,i) => ({
    id:String(i+1), version:1, reviewState:'pending_review', reviewDigest:'test', jobId:'fixture',
    imageAssetId:asset.id, current, proposal:{...current, evidence:[],confidence:null},
    missingFields:[], warnings:[], duplicateMatches:[], blocking:false, highRisk:false
  }));
  api.maintenance.activity = async () => ok(null);
  api.candidate.list = async ({page}) => ok({items:page.cursor ? items.slice(100) : items.slice(0,100),
    counts:{pending_review:101}, totalCount:101, snapshotRevision:1, nextCursor:page.cursor ? null : 'second'});
  api.candidate.approve = input => {
    approvals.push(input.mode);
    return new Promise(done => { finishApproval = () => done(ok({count:1,totalFen:'123'})); });
  };
  const wait = async (read, label) => {
    const start = Date.now();
    while (Date.now()-start < 12000) {
      const value = read();
      if (value) return value;
      await new Promise(r=>setTimeout(r,40));
    }
    throw Error('timeout '+label);
  };
  const find = selector => document.querySelector(selector);
  const click = async selector => (await wait(()=>find(selector+':enabled'),selector)).click();
  const button = async (text, root=document) => (await wait(()=>
    [...root.querySelectorAll('button:enabled')].find(b=>b.textContent.trim()===text),text)).click();
  const closeBusy = async label => {
    const n = decisions.length;
    send('close',label);
    await wait(()=>decisions[n]?.decision==='cancel',label);
    send('pass',label);
  };
  // 通过 Tauri 事件通道投递合成拖放，仍由实际订阅和组件决定是否调用导入。
  let drops = 0;
  api.image.drop = async () => { drops++; return ok({tokens:[]}); };
  const drop = async expected => {
    await window.__TAURI_INTERNALS__.invoke('plugin:event|emit',{
      event:'tauri://drag-drop',payload:{paths:['test-fixture.png']}
    });
    await new Promise(r=>setTimeout(r,120));
    if (drops!==expected) throw Error('drop count '+drops+' expected '+expected);
  };
  const fill = (node,value) => {
    Object.getOwnPropertyDescriptor(Object.getPrototypeOf(node),'value').set.call(node,value);
    node.dispatchEvent(new Event('input',{bubbles:true}));
  };
  await wait(()=>find('[data-nav-item="ai"]'),'app mounted');
  await drop(0);
  await click('[data-nav-item="ai"]');
  await button('选择图片');
  await button('保存处理（仅本地）');
  await wait(()=>finishSave,'prepare');
  await closeBusy('image save');
  finishSave();
  await wait(()=>document.body.textContent.includes('处理图已保存'),'save completed');
  await click('button[aria-controls="ai-review"]');
  await button('加载更多候选');
  const name = await wait(()=>find('#candidate-101 input[data-review-field="name"]:enabled'),'page 2');
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set.call(name,'第二页未保存');
  name.dispatchEvent(new Event('input',{bubbles:true}));
  const first = find('#candidate-1');
  await wait(()=>first.querySelectorAll('input[aria-label^="确认"]:enabled').length===4,'first card ready');
  for (const check of first.querySelectorAll('input[aria-label^="确认"]')) check.click();
  await click('#candidate-1 input[aria-label="加入批量批准"]');
  for (const action of ['批准本笔','预览批量批准']) {
    await button(action,action==='批准本笔'?first:document);
    await button('返回补填');
    await wait(()=>!find('dialog[open]'),'draft prompt closed');
    if (!name.isConnected || name.value!=='第二页未保存' || approvals.length) throw Error('draft or approval changed');
    send('pass',action);
  }
  first.querySelector('button:enabled').focus();
  document.activeElement.dispatchEvent(new KeyboardEvent('keydown',{key:'Enter',ctrlKey:true,bubbles:true}));
  await button('返回补填');
  await wait(()=>!find('dialog[open]'),'shortcut prompt closed');
  if (approvals.length || name.value!=='第二页未保存') throw Error('shortcut bypassed draft guard');
  send('pass','Ctrl+Enter');
  send('close','dirty review');
  await button('继续补填');
  await wait(()=>decisions[1]?.decision==='cancel','cancel close and keep draft');
  send('pass','cancel close and keep draft');
  if (name.value!=='第二页未保存'||!name.isConnected) throw Error('cancel lost draft');
  await button('刷新');
  await button('放弃未保存修改并离开');
  await wait(()=>!name.isConnected && !find('#candidate-101'),'explicit discard');
  await wait(()=>document.querySelectorAll('#candidate-1 input[aria-label^="确认"]:enabled').length===4,'approval ready');
  for (const check of document.querySelectorAll('#candidate-1 input[aria-label^="确认"]')) check.click();
  await button('批准本笔',find('#candidate-1'));
  await button('确认本笔入账');
  await wait(()=>finishApproval,'approve');
  await closeBusy('single approval');
  if (decisions.length!==3 || new Set(decisions.map(d=>d.requestId)).size!==3 || approvals.join()!=='single') throw Error('request mismatch');
  finishApproval();
  await wait(()=>!find('dialog[open]') && find('#candidate-1 button:enabled'),'approval completed');
  await drop(0);
  await click('button[aria-controls="ai-import"]');
  await wait(()=>find('#ai-import:not([hidden]) .import-assets'),'return to import');
  await drop(1);
  await click('button[aria-controls="ai-review"]');
  await wait(()=>find('#candidate-1 button:enabled'),'review mounted');
  await drop(1);
  await click('button[aria-controls="ai-import"]');
  await wait(()=>find('#ai-import:not([hidden]) .import-assets'),'import remounted');
  await drop(2);
  send('pass','active and hidden Tauri drop handlers');

  let revision=1, stale=false, invalidCursor=false;
  const rows=[...items,{...items[0],id:'102'}];
  api.candidate.list=async ({page,reviewStates})=>{
    if (page.cursor && page.cursor!==String(revision)) invalidCursor=true;
    const visible=rows.filter(c=>!reviewStates.length||reviewStates.includes(c.reviewState));
    const offset=page.cursor?100:0;
    const rejected=rows.filter(c=>c.reviewState==='rejected').length;
    return ok({items:visible.slice(offset,offset+100),snapshotRevision:stale&&page.cursor?revision+1:revision,
      counts:{pending_review:rows.length-rejected,rejected,approved:0,deleted:0},
      totalCount:visible.length,nextCursor:visible.length>offset+100?String(revision):null});
  };
  const change = (id,reviewState,patch={})=>{
    const i=rows.findIndex(c=>c.id===id);
    const prev=rows[i];
    rows[i]={...prev,current:{...prev.current,...patch},version:prev.version+1,reviewState};
    revision++;
    return ok(rows[i]);
  };
  api.candidate.reject=async input=>change(input.id,'rejected');
  api.candidate.update=async input=>change(input.id,'pending_review',input.patch);
  const selectCard = async id=>{
    const prefix='#candidate-'+id+' ';
    await wait(()=>document.querySelectorAll(prefix+'input[aria-label^="确认"]:enabled').length===4,'checks '+id);
    for (const check of document.querySelectorAll(prefix+'input[aria-label^="确认"]')) if(!check.checked) check.click();
    await click(prefix+'input[aria-label="加入批量批准"]');
  };
  const segment = async text=>{
    const b=await wait(()=>[...document.querySelectorAll('.review-status button:enabled')].find(b=>b.textContent.startsWith(text)),text);
    b.click();
    await wait(()=>b.getAttribute('aria-pressed')==='true' && !b.disabled,text+' loaded');
  };
  await click('button[aria-controls="ai-review"]');
  await segment('待审核');
  await selectCard(1);
  await button('加载更多候选');
  await selectCard(101);
  await wait(()=>find('.review-toolbar')?.textContent.includes('已选择 2 笔'),'selection across pages');
  let previewIds;
  api.candidate.approve=async input=>{
    if(input.mode!=='preview') throw Error('unexpected commit');
    previewIds=input.items.map(item=>item.id);
    return ok({eligible:rows.filter(row=>previewIds.includes(row.id)),excluded:[],
      count:previewIds.length,totalFen:'246',previewToken:'synthetic'});
  };
  await button('预览批量批准');
  const preview=await wait(()=>find('dialog[aria-label="批量批准预览"][open]'),'batch preview');
  if(previewIds.join()!=='1,101') throw Error('cross-page preview IDs');
  await button('取消',preview);
  await wait(()=>!find('dialog[open]'),'cancel batch preview');
  const draft=find('#candidate-102 input[data-review-field="name"]');
  fill(draft,'保留跨页输入');
  fill(find('#candidate-1 textarea'),'合成拒绝');
  await button('拒绝本笔',find('#candidate-1'));
  await wait(()=>!find('#candidate-1') && find('.review-status').textContent.includes('待审核（101）'),'filtered reject');
  if(!draft.isConnected||draft.value!=='保留跨页输入'||!find('.review-toolbar').textContent.includes('已选择 0 笔')) throw Error('draft or selection after reject');
  const card=find('#candidate-102');
  fill(card.querySelector('textarea'),'测试补填');
  await button('保存补填',card);
  await wait(()=>!card.isConnected && find('#candidate-102 input[data-review-field="name"]:enabled')?.value==='保留跨页输入','rebuild 2 pages');
  if(invalidCursor||document.querySelectorAll('.candidate-card').length!==101) throw Error('stale paging after edit');
  await segment('已拒绝');
  await wait(()=>find('#candidate-1 textarea:enabled'),'rejected card');
  fill(find('#candidate-1 textarea'),'重新审核');
  await button('恢复审核',find('#candidate-1'));
  await wait(()=>!find('#candidate-1')&&find('.review-status').textContent.includes('已拒绝（0）'),'filtered reopen');
  await segment('待审核');
  await selectCard(1);
  stale=true;
  await button('加载更多候选');
  await wait(()=>find('#ai-review [role="alert"]'),'stale response');
  if(find('#candidate-101') || !find('.review-toolbar').textContent.includes('已选择 0 笔')) throw Error('mixed snapshot');
  send('pass','paging, selection, reject, reopen, draft, stale snapshot');

  const sample={id:'test-sample',imageAssetId:asset.id,version:1,reviewStatus:'labelled',annotator:'test',labels:null};
  api.dataset.read=async input=>ok(input.kind==='sample'?{sample,history:[]}:
    {samples:[sample],runs:[],consents:[],versions:[],exports:[],withdrawals:[]});
  await click('[data-nav-item="data"]');
  const advanced=await wait(()=>find('.advanced-disclosure'),'dataset');
  advanced.open=true;
  await button('标注/历史',advanced);
  const area=await wait(()=>find('textarea[aria-label="人工标签JSON"]:enabled'),'label editor');
  area.closest('details').open=true;
  const labelButton=text=>[...advanced.querySelectorAll('button')].find(b=>b.textContent.startsWith(text));
  const fields=['复核人/标注人别名','修订或关联原因'];
  for(const title of fields) fill([...advanced.querySelectorAll('label')].find(l=>l.textContent.startsWith(title)).querySelector('input'),'test');
  await wait(()=>!labelButton('加入一笔').disabled && labelButton('保存人工').disabled,'unlabelled');
  for(const raw of ['null','{}','[null]','[{}]','[','']) {
    fill(area,raw);
    await new Promise(requestAnimationFrame);
    if(!area.isConnected || area.value!==raw || area.getAttribute('aria-invalid')!=='true' ||
       ['加入一笔','保存人工','完成第二次'].some(t=>!labelButton(t).disabled)) throw Error('invalid label accepted '+raw);
  }
  await button('明确标为无交易（空数组）',advanced);
  await wait(()=>area.value==='[]'&&!labelButton('保存人工').disabled&&!labelButton('完成第二次').disabled,'empty truth');
  await button('加入一笔人工真值',advanced);
  await wait(()=>area.value!=='[]' && area.getAttribute('aria-invalid')==='false','valid label');
  send('pass','label validation, unlabelled, explicit empty and valid array');
  send('close','final');
}

if (process.platform !== 'win32') throw Error('此测试需要 Windows 和 WebView2');
const local = mkdtempSync(path.join(tmpdir(),'BookKeepAI-review-'));
const ps = String.raw`C:\Users\Administrator\AppData\Local\Microsoft\WindowsApps\pwsh.exe`;
// 通过本地开发服务器加载场景，不更改应用入口和生产资源。
const server = await createServer({configFile:'vite.config.ts',configLoader:'native',
  cacheDir:path.join(local,'cache'),server:{host:'127.0.0.1',port:5273,strictPort:true},
  plugins:[{name:'test-window',enforce:'pre',transform(code,id){
    if(!id.endsWith('/src/renderer/main.tsx'))return;
    return code+'\nimport { getBridge } from "./lib/bridge";\n'+
      'const notify=(kind,value)=>import.meta.hot.send("batch1",{kind,value});'+
      '('+exercise.toString()+')(getBridge(),notify).catch(e=>notify("fail",String(e)));';
  }}]});
await server.listen();
const app=spawn(path.resolve('src-tauri/target/debug/bookkeepai.exe'),[],{env:{...process.env,LOCALAPPDATA:local},stdio:'inherit'});
console.log('test',local,app.pid);
let complete=false;
let timedOut=false;
const requestClose=()=>execFileSync(ps,['-NoProfile','-Command',
  'if ($PSVersionTable.PSVersion.Major -lt 7 -or $PSVersionTable.PSEdition -ne "Core"){throw "PowerShell"}; $p=Get-Process -Id '+app.pid+'; if ($p.Path -ne (Resolve-Path src-tauri/target/debug/bookkeepai.exe).Path -or !$p.CloseMainWindow()){throw "window"}']);
server.ws.on('batch1',({kind,value})=>{
  console.log(kind,value);
  if(kind==='close'){complete=value==='final';requestClose();}
  if(kind==='fail')requestClose();
});
const timeout=setTimeout(()=>{timedOut=true;console.error('test timeout');requestClose();},65000);
const [code]=await once(app,'exit');
clearTimeout(timeout);
await server.close();
console.log('window exit',code,complete);
process.exitCode = complete && !timedOut && code === 0 ? 0 : 1;
