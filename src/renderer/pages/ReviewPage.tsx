import {reviewFieldErrors,reviewFieldNames,type ReviewField} from '../../shared/review-validation';
import { useCallback, useEffect, useRef, useState, type JSX } from 'react';
import type { ReviewCandidate, ReviewList, ReviewUpdate, ApprovalItem, ApprovalInput, ApprovalPreview, EditableFields } from '../../shared/review';
import type { CategoryView } from '../../shared/entities';
import { parseAmountYuanToFen, formatFenToYuan } from '../../shared/amount';
import { call,BridgeError } from '../lib/bridge';
import { describeError } from '../lib/messages';
import { formatAmountFen } from '../lib/format';
import { EmptyState, Notice, PageHeader, Panel } from '../components/ui';
import { ImagePreview } from '../components/ImagePreview';
import { Modal } from '../components/Modal';
import { SlidingSegments } from '../components/SlidingSegments';
import type { LeaveGuard } from '../components/ExpenseEditor';
import type { Evidence } from '../../shared/candidate';
import type { NavId } from '../../shared/nav';

const fieldNames={amount:'实付金额',date:'实际日期及时间精度',name:'购买物或服务名称',category:'分类'} as const;
const PROPOSAL_LABELS: Record<string, string> = {
  amountFen: '实付金额', occurredDate: '实际日期', name: '购买物或服务名称',
  categoryId: '分类', occurredTime: '精确时间', merchant: '商户',
  transactionKind: '交易状态', amountBasis: '实付口径', groupKey: '付款组',
};
const emptyChecks=()=>({amount:false,date:false,name:false,category:false});
const statusNames={pending_review:'待审核',rejected:'已拒绝',approved:'已入账',deleted:'已删除'};
const reasonNames:Record<string,string>={REVIEW_INCOMPLETE:'字段缺失或尚未逐项核对',DUPLICATE_UNRESOLVED:'重复疑点尚未处理',NON_EXPENSE:'尚未核实为真实支出',TOTAL_DETAIL_AMBIGUOUS:'合计与明细须先明确并拒绝重复项',CATEGORY_DISABLED:'分类已停用',REVIEW_STALE:'候选或账本已变化，请重新核对',STATE_CONFLICT:'状态已变化',VERSION_CONFLICT:'版本已变化，请重新读取'};
const humanReason=(s:string)=>reasonNames[s]??(s.startsWith('WARNING:')?'仍有字段疑点需要核实':s);

export function ReviewPage({registerGuard,onNavigate}:{registerGuard?:(g:LeaveGuard)=>void;onNavigate?:(id:NavId)=>void}):JSX.Element {
  const [data,setData]=useState<ReviewList|null>(null),[categories,setCategories]=useState<CategoryView[]>([]);
  const [error,setError]=useState<string|null>(null),[message,setMessage]=useState('');
  const [loading,setLoading]=useState(false),[busy,setBusy]=useState(false);
  const [filter,setFilter]=useState<'all'|ReviewCandidate['reviewState']>('all');
  const [selected,setSelected]=useState<Record<string,ApprovalItem>>({});
  const [preview,setPreview]=useState<ApprovalPreview|null>(null),[single,setSingle]=useState<{item:ApprovalItem;candidate:ReviewCandidate;categoryName:string}|null>(null);
  const [leave,setLeave]=useState<(()=>void)|null>(null);
  useEffect(()=>{const cancel=()=>setLeave(null);window.addEventListener('bookkeep:close-cancelled',cancel);return()=>window.removeEventListener('bookkeep:close-cancelled',cancel);},[]);
  const [effort,setEffort]=useState<Record<string,unknown>|null>(null);
  const focusedJob=useRef<string|null>(null);
  useEffect(()=>{
    const send=(event:'focus'|'interaction'|'blur')=>{const jobId=focusedJob.current;if(jobId)void call(a=>a.maintenance.activity({jobId,event})).catch(()=>undefined);};
    const interact=(e:Event)=>{if(e.isTrusted && document.hasFocus() && !document.hidden){const element=e.target instanceof Element?e.target.closest('[data-review-job]'):null;const jobId=element?.getAttribute('data-review-job');if(jobId){const previous=focusedJob.current;if(previous&&previous!==jobId)void call(a=>a.maintenance.activity({jobId:previous,event:'blur'})).catch(()=>undefined);focusedJob.current=jobId;void call(a=>a.maintenance.activity({jobId,event:'interaction'})).catch(()=>undefined);}}};
    const blur=()=>send('blur'),focus=()=>send(document.hidden?'blur':'focus');
    document.addEventListener('pointerdown',interact);document.addEventListener('keydown',interact);document.addEventListener('input',interact);window.addEventListener('blur',blur);window.addEventListener('focus',focus);document.addEventListener('visibilitychange',focus);
    return ()=>{send('blur');document.removeEventListener('pointerdown',interact);document.removeEventListener('keydown',interact);document.removeEventListener('input',interact);window.removeEventListener('blur',blur);window.removeEventListener('focus',focus);document.removeEventListener('visibilitychange',focus);};
  },[]);
  const [draftGeneration,setDraftGeneration]=useState(0);
  const dirty=useRef(new Set<string>()),approvalInFlight=useRef(false),intent=useRef<{payload:string;id:string}|null>(null);
  const readSequence = useRef(0);
  const load = useCallback(async (previous?: ReviewList, visibleCount = 100) => {
    const sequence = ++readSequence.current;
    setLoading(true);
    if (!previous) setSelected({});
    const read = (cursor: string | null) => call(a => a.candidate.list({
      jobId: null, page: {limit: 100, cursor}, reviewStates: filter === 'all' ? [] : [filter],
    }));
    const append = (base: ReviewList, page: ReviewList): ReviewList => {
      const ids = new Set(base.items.map(item => item.id));
      if (!Number.isSafeInteger(base.snapshotRevision) || base.snapshotRevision !== page.snapshotRevision ||
          base.totalCount !== page.totalCount || !page.items.length || page.items.some(item => ids.has(item.id)) ||
          (page.nextCursor !== null && page.nextCursor === base.nextCursor)) {
        throw new BridgeError('SNAPSHOT_STALE', null);
      }
      return {...page, items: [...base.items, ...page.items]};
    };
    try {
      const [page, cats] = await Promise.all([read(previous?.nextCursor ?? null), call(a => a.category.list())]);
      if (sequence !== readSequence.current) return;
      let next = previous ? append(previous, page) : page;
      // 写入后从首页沿新游标重新读取，完整取得可见范围后再发布。
      while (next.nextCursor && next.items.length < visibleCount) {
        next = append(next, await read(next.nextCursor));
        if (sequence !== readSequence.current) return;
      }
      setData(next);
      setCategories(cats.categories);
      setError(null);
    } catch (failure) {
      if (sequence !== readSequence.current) return;
      setSelected({});
      setData(old => old && {...old, nextCursor: null});
      setError(describeError(failure));
    } finally {
      if (sequence === readSequence.current) setLoading(false);
    }
  }, [filter]);
  useEffect(() => {
    void load();
    return () => { ++readSequence.current; };
  }, [load]);
  useEffect(() => {
    registerGuard?.((next, onBlocked) => {
      if (approvalInFlight.current || leave) {
        onBlocked?.();
        return;
      }
      if (dirty.current.size) setLeave(() => next);
      else next();
    });
    return () => registerGuard?.(null);
  }, [registerGuard, leave]);
  const changeDirty=useCallback((id:string,value:boolean)=>{if(value)dirty.current.add(id);else dirty.current.delete(id);},[]);
  const select = useCallback((id: string, item: ApprovalItem | null) => setSelected(old => {
    if (item && !old[id] && Object.keys(old).length >= 100) return old;
    const next = {...old};
    if (item) next[id] = item;
    else delete next[id];
    return next;
  }), []);
  const changed = useCallback((v: ReviewCandidate) => {
    dirty.current.delete(v.id);
    setSelected({});
    setData(old => {
      if (!old) return old;
      const before = old.items.find(i => i.id === v.id);
      if (!before) return old;
      const counts = {...old.counts};
      if (before.reviewState !== v.reviewState) {
        counts[before.reviewState]--;
        counts[v.reviewState]++;
      }
      const items = old.items.map(i => i.id === v.id ? v : i)
        .filter(i => filter === 'all' || i.reviewState === filter);
      return {...old, counts, items, totalCount: filter === 'all' ? old.totalCount : counts[filter], nextCursor: null};
    });
    // 其他卡片的输入保存在本地，等最后一笔保存后再重建分页，避免卸载草稿。
    if (!dirty.current.size) void load(undefined, data?.items.length);
  }, [data, filter, load]);
  const refresh=()=>{const go=()=>{dirty.current.clear();void load();};if(dirty.current.size)setLeave(()=>go);else go();};
  const [blockedDraft, setBlockedDraft] = useState<string | null>(null);
  // 批准后会重新加载第一页。先处理所有已加载页的补填，不能只检查待批准的卡片。
  const hasUnsavedDraft = () => {
    const first = dirty.current.values().next();
    if (first.done) return false;
    setBlockedDraft(first.value);
    return true;
  };
  const returnToDraft = () => {
    const id = blockedDraft;
    setBlockedDraft(null);
    requestAnimationFrame(() => document.getElementById(`candidate-${id}`)?.scrollIntoView({block:'start'}));
  };
  const approve=async(input:ApprovalInput)=>{
    if (approvalInFlight.current || loading || hasUnsavedDraft()) return;
    approvalInFlight.current=true;setBusy(true);setError(null);
    try {
      const finishing=input.mode==='single'?data?.items.filter(c=>c.id===input.id)??[]:input.mode==='commit'?preview?.eligible??[]:[];
      await Promise.all([...new Set(finishing.map(c=>c.jobId))].map(jobId=>call(a=>a.maintenance.activity({jobId,event:'interaction'})).catch(()=>undefined)));
      const payload=JSON.stringify(input);if(intent.current?.payload!==payload)intent.current={payload,id:crypto.randomUUID()};
      const result=await call(a=>a.candidate.approve(input,{mutationId:intent.current!.id}));
      if('eligible' in result)setPreview(result);
      else {setMessage(result.alreadyApproved?'这笔候选已入账，未新增记录。':`已入账${result.count}笔，合计${formatAmountFen(Number(result.totalFen))}。`);setPreview(null);setSingle(null);intent.current=null;await load(undefined, data?.items.length);window.dispatchEvent(new Event('bookkeep:committed'));}
     }catch(e){setError(describeError(e));setPreview(null);setSingle(null);setSelected({});
      const id=input.mode==='single'?input.id:e instanceof BridgeError?(e.payload?.details.affectedIds as string[]|undefined)?.[0]:undefined;
      const field=e instanceof BridgeError?e.fieldErrors[0]?.path.split('.').at(-1):undefined;
      if(field)try{const cats=await call(a=>a.category.list());setCategories(cats.categories);}catch{/* Keep the actual approval failure. */}
      window.dispatchEvent(new CustomEvent('bookkeep:review-invalidated',{detail:{id,field}}));
    }finally{approvalInFlight.current=false;setBusy(false);}
  };
  const cancelReview=(jobs:string[])=>{for(const jobId of new Set(jobs))void call(a=>a.maintenance.activity({jobId,event:'cancel'})).catch(()=>undefined);};
  const openSingle=(item:ApprovalItem)=>{
    if(approvalInFlight.current||busy||loading||single||preview||leave||document.querySelector('dialog[open]')||hasUnsavedDraft())return;
    const candidate=data?.items.find(c=>c.id===item.id);
    if(!candidate||candidate.version!==item.expectedVersion||candidate.reviewDigest!==item.confirmation.reviewDigest)return;
    setSingle({item,candidate,categoryName:categories.find(cat=>cat.id===candidate.current.categoryId)?.name??'分类已不可用，请返回重新核对'});
  };
  const totalCandidates = Object.values(data?.counts ?? {}).reduce((s, n) => s + n, 0);
  const pendingCount = data?.counts.pending_review ?? 0;
  const selectedCount = Object.keys(selected).length;
  const reviewSegments = (['all', 'pending_review', 'approved', 'rejected', 'deleted'] as const).map(state => ({
    value: state,
    label: `${state === 'all' ? '全部' : statusNames[state]}（${state === 'all' ? totalCandidates : data?.counts[state] ?? 0}）`,
  }));
  return <div className="page" onKeyDownCapture={e=>{
    // 模态内 Ctrl+Enter 也不能激活最终确认；普通 Enter/Space 仍由按钮处理。
    if(e.ctrlKey&&e.key==='Enter'&&document.querySelector('dialog[open]')){e.preventDefault();e.stopPropagation();}
  }}><PageHeader title="候选审核" subtitle="对照图片核实后才会记入正式账本" actions={<button className="button" disabled={busy||loading} onClick={refresh}>刷新</button>}/>
    <Notice title="每笔均需人工确认">未确认或已拒绝的记录不会影响正式账本与统计。</Notice>
    {blockedDraft && <Modal title="请先处理未保存的补填" onClose={returnToDraft}>
      <p>还有 {dirty.current.size} 笔补填未保存。请先保存后再批准。如需放弃修改，可点击“刷新”并确认放弃。</p>
      <button className="button button-primary" onClick={returnToDraft}>返回补填</button>
    </Modal>}
    <SlidingSegments className="review-status" value={filter} items={reviewSegments} label="候选状态筛选" disabled={busy||loading} onChange={state=>{if(busy||loading||state===filter)return;const go=()=>{dirty.current.clear();setData(null);setSelected({});setFilter(state);};if(dirty.current.size)setLeave(()=>go);else go();}} />
    {data && data.items.length > 1?<details className="review-source-nav subtle-disclosure"><summary>按来源图片快速定位（共 {data.items.length} 笔）</summary>{[...new Set(data.items.map(c=>c.jobId))].map(job=><p key={job}>来源任务 {job.slice(0,8)}：{data.items.filter(c=>c.jobId===job).map(c=><button className="button button-small" key={c.id} onClick={()=>document.getElementById(`candidate-${c.id}`)?.scrollIntoView({block:'start'})}>{c.current.name??'未知商品'} · {statusNames[c.reviewState]}</button>)}</p>)}</details>:null}
    {error?<p role="alert" className="error-line">{error} 请刷新并核对；不会自动重试批准。</p>:null}{message?<p role="status" className="notice">{message}</p>:null}
    {pendingCount > 0 || selectedCount > 0 ? <div className="review-toolbar"><span>已选择 {selectedCount} 笔（最多 100 笔）</span><button className="button button-primary" disabled={busy||loading||!selectedCount} onClick={()=>void approve({mode:'preview',items:Object.values(selected)})}>预览批量批准</button></div> : null}
    <Panel title={`候选记录（${data?.totalCount??0}）`}>{loading&&!data?<p role="status">正在读取候选和证据…</p>:!data?.items.length?<EmptyState title={filter === 'all' ? '暂无候选记录' : `暂无${statusNames[filter]}记录`} action={filter === 'all' && onNavigate ? <button type="button" className="button button-primary" onClick={() => onNavigate('import')}>去导入图片</button> : undefined}>图片识别完成后，待核对的消费记录会出现在这里。</EmptyState>:data.items.map(c=><ReviewCard key={`${c.id}:${c.version}:${c.reviewDigest}:${draftGeneration}`} candidate={c} categories={categories} onBeforeLifecycle={next=>{if(dirty.current.size)setLeave(()=>next);else next();}} onLifecycle={async()=>{setSelected({});setSingle(null);setPreview(null);intent.current=null;await load(undefined, data.items.length);requestAnimationFrame(()=>document.querySelector<HTMLButtonElement>('.review-status button[aria-pressed="true"]')?.focus());}} onChange={changed} onDirty={changeDirty} onSelect={select} selected={!!selected[c.id]} selectionFull={selectedCount >= 100} onApprove={openSingle} disabled={busy||loading}/>)}
      {data?.nextCursor?<button className="button" disabled={loading||busy||dirty.current.size>0} onClick={()=>void load(data)}>加载更多候选</button>:null}
    </Panel>
    <details className="subtle-disclosure"><summary>本地人审活动记录</summary>
      <div className="form-actions" style={{marginTop:10}}><button className="button button-small" onClick={()=>void call(a=>a.maintenance.reviewMetrics({jobId:null})).then(setEffort).catch(e=>setError(describeError(e)))}>读取人审记录</button></div>
      {effort?<p data-review-effort style={{marginTop:8}}>完成 {String(effort.completedSessions)} 个图片会话，未完成 {String(effort.incompleteSessions)} 个；活动耗时 {effort.activeMs===null?'未采集':`${Math.round(Number(effort.activeMs)/1000)} 秒`}，未完成会话已耗 {effort.incompleteActiveMs===null?'未采集':`${Math.round(Number(effort.incompleteActiveMs)/1000)} 秒`}。</p>:<p className="tiny" style={{marginTop:8}}>按图片记录实质保存修改与补填，全部候选处理后才完成。连续 60 秒空闲或窗口失焦时自动暂停计时。</p>}
    </details>
    {single?<Modal title="确认本笔入账" busy={busy} onClose={()=>{cancelReview([single.candidate.jobId]);setSingle(null);}}><p>将入账1笔，合计{formatAmountFen(single.candidate.current.amountFen)}。</p><dl><dt>购买物或服务名称</dt><dd>{single.candidate.current.name}</dd><dt>实际日期及时间精度</dt><dd>{single.candidate.current.occurredDate} · {single.candidate.current.timePrecision==='minute'?`${single.candidate.current.occurredTime}（精确到分钟）`:'仅日期，精确时间未知'}</dd><dt>分类</dt><dd>{single.categoryName}</dd></dl><p>请确认已对照图片核实金额、日期、名称和分类。</p><div className="form-actions"><button className="button" disabled={busy} onClick={()=>{cancelReview([single.candidate.jobId]);setSingle(null);}}>取消</button><button className="button primary" disabled={busy} onClick={()=>void approve({mode:'single',...single.item})}>{busy?'正在原子入账…':'确认本笔入账'}</button></div></Modal>:null}
    {preview?<Modal title="批量批准预览" busy={busy} onClose={()=>{cancelReview(preview.eligible.map(c=>c.jobId));setPreview(null);}}><p className="point-total">将入账{preview.count}笔，合计{formatAmountFen(Number(preview.totalFen))}</p><ul>{preview.eligible.map(c=><li key={c.id}>{c.current.name} · {formatAmountFen(c.current.amountFen!)} · {c.current.occurredDate} · {categories.find(cat=>cat.id===c.current.categoryId)?.name} <small>{c.id}</small></li>)}</ul>
      {preview.excluded.length?<><h3>已排除（不入账）</h3><ul>{preview.excluded.map(e=><li key={e.id}>{e.id}：{e.reasons.map(humanReason).join('；')}</li>)}</ul></>:null}<p>确认有效期60秒；候选或账本变化后需重新预览。</p><div className="form-actions"><button className="button" disabled={busy} onClick={()=>{cancelReview(preview.eligible.map(c=>c.jobId));setPreview(null);}}>取消</button><button className="button primary" disabled={busy||!preview.previewToken} onClick={()=>void approve({mode:'commit',previewToken:preview.previewToken!})}>{busy?'正在原子入账…':`确认入账${preview.count}笔`}</button></div></Modal>:null}
    {leave?<Modal title="还有未保存的补填" onClose={()=>{setLeave(null);window.dispatchEvent(new Event("bookkeep:leave-cancel"));}}><p>请返回各候选保存补填，或明确放弃本次未保存修改。已经保存的草稿会保留。</p><button className="button" onClick={()=>{setLeave(null);window.dispatchEvent(new Event("bookkeep:leave-cancel"));}}>继续补填</button><button className="button" onClick={()=>{const next=leave;setLeave(null);dirty.current.clear();setSelected({});setDraftGeneration(value=>value+1);next();}}>放弃未保存修改并离开</button></Modal>:null}
  </div>;
}

function ReviewCard({candidate:c,categories,onChange,onDirty,onSelect,selected,selectionFull,onApprove,disabled,onLifecycle,onBeforeLifecycle}:{selectionFull:boolean;onBeforeLifecycle:(next:()=>void)=>void;onLifecycle:()=>Promise<void>;candidate:ReviewCandidate;categories:CategoryView[];onChange:(v:ReviewCandidate)=>void;onDirty:(id:string,v:boolean)=>void;onSelect:(id:string,item:ApprovalItem|null)=>void;selected:boolean;onApprove:(item:ApprovalItem)=>void;disabled:boolean}):JSX.Element {
  const [fields,setFields]=useState<EditableFields>(()=>({amountFen:c.current.amountFen,occurredDate:c.current.occurredDate,occurredTime:c.current.occurredTime,timePrecision:c.current.timePrecision,name:c.current.name,merchant:c.current.merchant,categoryId:c.current.categoryId,transactionKind:c.current.transactionKind,amountBasis:c.current.amountBasis,groupKey:c.current.groupKey})),[amount,setAmount]=useState(c.current.amountFen===null?'':formatFenToYuan(c.current.amountFen));
  const [reason,setReason]=useState(''),[checks,setChecks]=useState(emptyChecks),[dirty,setDirty]=useState(false),[busy,setBusy]=useState(false),[ready,setReady]=useState(false),[error,setError]=useState<string|null>(null),[later,setLater]=useState(false);
  const [evidence,setEvidence]=useState<Evidence|null>(null);
  const [comparisonMode,setComparisonMode]=useState<'compare'|'image'|'fields'>('compare'),[imageShare,setImageShare]=useState(50);
  const comparison=useRef<HTMLDivElement>(null);
  const intent=useRef<{payload:string;id:string}|null>(null),composing=useRef(false);
  const [invalidField,setInvalidField]=useState<string|null>(null);
  useEffect(()=>{const invalidated=(event:Event)=>{const detail=(event as CustomEvent<{id?:string;field?:string}>).detail;if(detail.id&&detail.id!==c.id)return;setChecks(emptyChecks());onSelect(c.id,null);if(detail.field){const field=detail.field==='occurredTime'||detail.field==='timePrecision'?'occurredDate':detail.field;setComparisonMode('fields');setInvalidField(field);}};window.addEventListener('bookkeep:review-invalidated',invalidated);return()=>window.removeEventListener('bookkeep:review-invalidated',invalidated);},[c.id,onSelect]);
  const [lifecycle,setLifecycle]=useState<null|'delete'|'restore'|'discard'>(null);
  const parsedAmount=parseAmountYuanToFen(amount);
  const errors=reviewFieldErrors({...fields,amountFen:parsedAmount.ok?parsedAmount.fen:null},categories);
  const fieldProps=(field:ReviewField)=>({'aria-invalid':errors.some(e=>e.field===field), 'aria-describedby':errors.some(e=>e.field===field)?c.id+'-'+field+'-error':undefined,'data-review-field':field});
  const fieldError=(field:ReviewField)=>errors.filter(e=>e.field===field).map(e=><span className="field-error" id={c.id+'-'+field+'-error'} key={field}>{e.message}</span>);
  const focusError=()=>{if(errors[0]){setComparisonMode('fields');requestAnimationFrame(()=>document.querySelector<HTMLElement>(`#candidate-${c.id} [data-review-field="${errors[0]!.field}"]`)?.focus());}return errors.length>0;};
  const lifecycleRun=async(action:'delete'|'restore')=>{if(locked)return;setBusy(true);try{
    const input={id:c.id,expectedVersion:c.version},key=JSON.stringify({input,lifecycle:action});if(intent.current?.payload!==key)intent.current={payload:key,id:crypto.randomUUID()};
    await call(a=>action==='restore'?a.candidate.restore(input,{mutationId:intent.current!.id}):a.candidate.delete(input,{mutationId:intent.current!.id}));
    onDirty(c.id,false);setChecks(emptyChecks());onSelect(c.id,null);setLifecycle(null);await onLifecycle();
  }catch(e){setError(describeError(e));setChecks(emptyChecks());onSelect(c.id,null);}finally{setBusy(false);}};
  const pending=c.reviewState==='pending_review',locked=disabled||busy;
  useEffect(()=>{if(!invalidField||locked)return;const frame=requestAnimationFrame(()=>{const input=document.querySelector<HTMLElement>(`#candidate-${c.id} [data-review-field="${invalidField}"]`);if(input&&!input.matches(':disabled')){input.focus();setInvalidField(null);}});return()=>cancelAnimationFrame(frame);},[invalidField,locked,comparisonMode,c.id]);
  const item=():ApprovalItem=>({id:c.id,expectedVersion:c.version,confirmation:{...checks,confirmedVersion:c.version,reviewDigest:c.reviewDigest}});
  const all=Object.values(checks).every(Boolean)&&ready&&!dirty;
  const canApprove=pending&&!locked&&all&&!c.blocking&&!later;
  const edit=(patch:Partial<EditableFields>)=>{setFields(p=>({...p,...patch}));setDirty(true);onDirty(c.id,true);setChecks(emptyChecks());onSelect(c.id,null);};
  const run=async(input:ReviewUpdate|{id:string;expectedVersion:number;reason:string},reject=false)=>{
    if(locked)return;setBusy(true);setError(null);try{
      const payload=JSON.stringify({input,reject});if(intent.current?.payload!==payload)intent.current={payload,id:crypto.randomUUID()};
      const next=await call(a=>reject?a.candidate.reject(input as {id:string;expectedVersion:number;reason:string},{mutationId:intent.current!.id}):a.candidate.update(input as ReviewUpdate,{mutationId:intent.current!.id}));
      onChange(next);setDirty(false);onDirty(c.id,false);setChecks(emptyChecks());intent.current=null;
    }catch(e){setError(describeError(e));setChecks(emptyChecks());onSelect(c.id,null);}finally{setBusy(false);}
  };
  const save=async()=>{
    let amountFen:number|null=null;if(amount.trim()){const parsed=parseAmountYuanToFen(amount);if(!parsed.ok){setError('请输入正数金额，最多两位小数。');return;}amountFen=parsed.fen;}
    await run({id:c.id,expectedVersion:c.version,action:'edit',patch:{...fields,amountFen},reason});
  };
  const locate=(field:string)=>{setEvidence(c.proposal.evidence.find(e=>e.field===field)??{field,text:'此字段没有图像证据，请依据实际事实补填并说明原因。',region:null,source:'image'});if(comparisonMode==='fields')setComparisonMode('image');requestAnimationFrame(()=>document.getElementById(`image-${c.id}`)?.focus());};
  const adjacent=(delta:number)=>{const nodes=Array.from(document.querySelectorAll<HTMLElement>('[data-candidate-id]')),index=nodes.findIndex(n=>n.dataset.candidateId===c.id);nodes[index+delta]?.scrollIntoView({block:'start'});};
  return <article className="candidate-card" data-review-job={c.jobId} id={`candidate-${c.id}`} data-candidate-id={c.id} data-state={c.reviewState}
    onCompositionStart={()=>{composing.current=true;}} onCompositionEnd={()=>{composing.current=false;}}
    onKeyDown={e=>{
      if(!e.ctrlKey||e.key!=='Enter')return;
      e.preventDefault();e.stopPropagation();
      if(e.altKey||e.metaKey||e.shiftKey||e.repeat||e.nativeEvent.isComposing||e.nativeEvent.keyCode===229||composing.current||!canApprove||document.querySelector('dialog[open]'))return;
      if(!e.currentTarget.contains(document.activeElement)||!(e.target instanceof Element)||e.target.closest('[data-candidate-id]')!==e.currentTarget)return;
      onApprove(item());
    }}>
    <h3>{fields.name??'购买内容未知，请补填'} <span className="badge">{statusNames[c.reviewState]}</span></h3>{pending&&errors.length?<p className="field-error" data-required-summary>待补充：{errors.map(e=>reviewFieldNames[e.field]).join('、')}</p>:null}
    {pending?<button className="button danger" disabled={locked} onClick={()=>setLifecycle(dirty?'discard':'delete')}>删除本笔</button>:null}
    {c.reviewState==='deleted'?<><p>本笔已删除，可逐笔恢复；原图、任务和正式账目保持不变。</p><p>{c.current.name??'名称未知'} · {formatAmountFen(c.current.amountFen)} · {c.current.occurredDate??'日期未知'}</p><button className="button" disabled={locked} onClick={()=>setLifecycle('restore')}>恢复本笔</button>{error?<p role="alert">{error} 请重新读取。</p>:null}</>:null}
    {lifecycle?<Modal title={lifecycle==='discard'?'还有未保存的补填':lifecycle==='delete'?'删除本笔候选':'恢复本笔候选'} busy={busy} onClose={()=>setLifecycle(null)}>{lifecycle==='discard'?<><p>删除不保存本次补填。可以返回保存，或放弃修改后继续删除。</p><button className="button" onClick={()=>setLifecycle(null)}>继续补填</button><button className="button danger" onClick={()=>{setDirty(false);onDirty(c.id,false);setFields({amountFen:c.current.amountFen,occurredDate:c.current.occurredDate,occurredTime:c.current.occurredTime,timePrecision:c.current.timePrecision,name:c.current.name,merchant:c.current.merchant,categoryId:c.current.categoryId,transactionKind:c.current.transactionKind,amountBasis:c.current.amountBasis,groupKey:c.current.groupKey});setAmount(c.current.amountFen===null?'':formatFenToYuan(c.current.amountFen));setChecks(emptyChecks());onSelect(c.id,null);setLifecycle('delete');}}>放弃修改并继续</button></>:<><p>{lifecycle==='delete'?'删除后可在“已删除”中恢复，不会删除原图、识别任务或正式账目。':'恢复已保存字段，重新校验并核对；原批准勾选与预览不再有效。'}</p><button className="button" disabled={busy} onClick={()=>setLifecycle(null)}>取消</button><button className="button danger" disabled={busy} onClick={()=>{const action=lifecycle;setLifecycle(null);onBeforeLifecycle(()=>void lifecycleRun(action));}}>{lifecycle==='delete'?'确认删除':'确认恢复'}</button></>}</Modal>:null}
    <div className="form-actions"><button className="button" onClick={()=>adjacent(-1)}>上一笔</button><button className="button" onClick={()=>adjacent(1)}>下一笔</button></div>
    {c.reviewState==='deleted'?null:c.reviewState==='approved'?<><p>已关联正式交易 {c.postedTransactionId}。后续编辑、删除与恢复请前往“支出明细”。</p><p>此候选不会再次生成交易。</p></>:<>
    {later?<><p>已保留草稿，稍后继续；尚未入账。</p><button className="button" onClick={()=>setLater(false)}>继续核对</button></>:<>
    <div className="form-actions review-modes" role="group" aria-label="审核对照模式">{([['compare','并排对照'],['image','原图'],['fields','字段']] as const).map(([mode,label])=><button key={mode} className="button" aria-pressed={comparisonMode===mode} onClick={()=>setComparisonMode(mode)}>{label}</button>)}<button className="button" onClick={()=>setImageShare(50)}>恢复默认比例</button></div>
    <p className="tiny review-small-hint">窗口较小，可放大以便对照；并排模式可横向滚动，两侧可分别纵向滚动。</p>
    <div className="review-comparison-scroll" tabIndex={0} role="region" aria-label="审核图与字段对照"><div ref={comparison} className="image-compare review-compare" data-mode={comparisonMode} style={comparisonMode==='compare'?{gridTemplateColumns:`minmax(280px, ${imageShare}fr) 12px minmax(280px, ${100-imageShare}fr)`}:undefined}><div className="review-image-panel" id={`image-${c.id}`} tabIndex={0} role="region" aria-label="审核图片" hidden={comparisonMode==='fields'}><h4>本次上传图（可能已经裁剪或遮盖）</h4><ImagePreview asset={{id:c.imageAssetId}} onReady={setReady} region={evidence?.region}/>{evidence?<p role="status">{evidence.field}依据：{evidence.text??'所选图片区域'}{!evidence.region?'（无区域，仅显示原文）':''}</p>:null}<details><summary>查看原图（如已保留）</summary><ImagePreview asset={{id:c.imageAssetId}} variant="original"/></details><p className="tiny">字段区域均相对本次上传图。原图未保留时仅可核对处理后的图片。</p><details open><summary>原始字段证据</summary><ul>{c.proposal.evidence.map((e,i)=><li key={i}><button className="button" onClick={()=>setEvidence(e)}>查看{e.field}依据</button>：{e.text??'区域证据'}{e.region?`（x=${e.region.x}, y=${e.region.y}, w=${e.region.width}, h=${e.region.height}）`:''}</li>)}</ul></details></div>
    <div className="review-divider" role="separator" aria-label="调整审核图与字段比例" aria-orientation="vertical" aria-valuemin={20} aria-valuemax={80} aria-valuenow={imageShare} tabIndex={0} hidden={comparisonMode!=='compare'} onKeyDown={e=>{if(['ArrowLeft','ArrowRight','Home'].includes(e.key)){e.preventDefault();setImageShare(v=>e.key==='Home'?50:Math.max(20,Math.min(80,v+(e.key==='ArrowLeft'?-5:5))));}}} onPointerDown={e=>{e.currentTarget.setPointerCapture(e.pointerId);}} onPointerMove={e=>{if(!e.currentTarget.hasPointerCapture(e.pointerId)||!comparison.current)return;const r=comparison.current.getBoundingClientRect();setImageShare(Math.max(20,Math.min(80,Math.round((e.clientX-r.left-6)/(r.width-12)*100))));}} onPointerUp={e=>{if(e.currentTarget.hasPointerCapture(e.pointerId))e.currentTarget.releasePointerCapture(e.pointerId);}}/>
    <div className="review-fields-panel" tabIndex={0} role="region" aria-label="审核字段" hidden={comparisonMode==='image'}><p>金额 {c.current.amountFen===null?'未知':formatAmountFen(c.current.amountFen)} · 模型置信度{c.proposal.confidence===null?'未知':`${Math.round(c.proposal.confidence*100)}%`}（不免审）</p>
      {c.highRisk?<p className="notice" data-tone="warn">高风险项：核实并处理疑点后逐笔批准，不参与批量。</p>:null}
      {c.missingFields.length?<p role="status">缺失：{c.missingFields.join('、')}。商品未知请手动填写。</p>:null}
      {c.duplicateMatches.length?<div className="notice" data-tone="warn"><strong>疑似重复，请对照实际消费</strong><ul>{c.duplicateMatches.map(m=>{const d=c.duplicateDetails.find(x=>x.targetId===m.targetId);return <li key={`${m.targetType}:${m.targetId}`}>{d?.name??'相同来源图片'} · {formatAmountFen(d?.amountFen??null)} · {d?.date??'日期未知'} · {d?.merchant??'商户未知'} · {d?.state} <small>{m.targetId} · {m.basis}</small></li>;})}</ul><p>当前处理：{c.duplicateResolution==='distinct'?'已说明为另一笔真实消费':c.duplicateResolution==='duplicate'?'认定重复，不可批准':'尚未处理'}</p><button className="button" disabled={locked||dirty||!reason.trim()||!pending} onClick={()=>void run({id:c.id,expectedVersion:c.version,action:'resolve_duplicate',duplicateResolution:'distinct',reviewDigest:c.reviewDigest,reason})}>这是另一笔真实消费</button><button className="button" disabled={locked||dirty||!reason.trim()||!pending} onClick={()=>void run({id:c.id,expectedVersion:c.version,reason},true)}>确为同一笔，拒绝本项</button></div>:null}
      {!c.current.amountFen||!c.current.occurredDate?<p>字段不足，暂无法判断重复。</p>:null}
      {c.warnings.map((w,i)=><div className="review-warning" key={i}><p>{w.code}：{w.message}</p>{c.resolvedWarnings.includes(`${w.code}:${w.field??''}`)?<span>已核实并保留处理记录</span>:<button className="button" disabled={locked||dirty||!reason.trim()||!pending||!ready} onClick={()=>void run({id:c.id,expectedVersion:c.version,action:'resolve_warning',warningCode:w.code,field:w.field,reviewDigest:c.reviewDigest,reason})}>已对照图核实此疑点</button>}</div>)}
      <fieldset disabled={locked||!pending}><legend>补填与修改（不会直接入账）</legend><div className="review-fields">
        <label>实付金额（元）<input {...fieldProps("amountFen")} aria-label="实付金额（元）" inputMode="decimal" value={amount} onChange={e=>{setAmount(e.target.value);edit({});}}/>{fieldError("amountFen")}</label>
        <label>完整实际日期<input {...fieldProps("occurredDate")} aria-label="完整实际日期" type="date" value={fields.occurredDate??''} onChange={e=>edit({occurredDate:e.target.value||null,timePrecision:e.target.value?'date':'unknown',occurredTime:null})}/>{fieldError('occurredDate')}</label>
        <label>购买物或服务名称<input {...fieldProps("name")} aria-label="购买物或服务名称" value={fields.name??''} maxLength={100} placeholder="未知时请填写真实购买内容" onChange={e=>edit({name:e.target.value||null})}/>{fieldError('name')}</label>
        <label>分类<select {...fieldProps("categoryId")} aria-label="分类" value={fields.categoryId??''} onChange={e=>edit({categoryId:e.target.value||null})}><option value="">请选择</option>{categories.filter(cat=>cat.enabled).map(cat=><option key={cat.id} value={cat.id}>{cat.name}</option>)}</select>{fieldError("categoryId")}</label>
        <label>精确到分钟的时间（未知留空）<input aria-label="精确到分钟的时间" type="time" value={fields.occurredTime??''} onChange={e=>edit({occurredTime:e.target.value||null,timePrecision:e.target.value?'minute':fields.occurredDate?'date':'unknown'})}/></label>
        <label>商户（可空）<input aria-label="商户" value={fields.merchant??''} maxLength={100} onChange={e=>edit({merchant:e.target.value||null})}/></label>
        <label>交易状态<select aria-label="交易状态" value={fields.transactionKind??''} onChange={e=>edit({transactionKind:(e.target.value||null) as EditableFields['transactionKind']})}><option value="">未知</option>{[['expense','真实支出'],['refund','退款'],['transfer','转账'],['income','收入'],['failed','支付失败'],['closed','订单关闭']].map(([v,t])=><option key={v} value={v}>{t}</option>)}</select></label>
        <label>实付口径<select aria-label="实付口径" value={fields.amountBasis??''} onChange={e=>edit({amountBasis:(e.target.value||null) as EditableFields['amountBasis']})}><option value="">未知</option><option value="paid_total">订单实付合计</option><option value="line_payment">一次独立付款</option></select></label>
        <label>付款组（同订单须相同）<input aria-label="付款组" value={fields.groupKey??''} maxLength={64} onChange={e=>edit({groupKey:e.target.value||null})}/></label>
      </div></fieldset>
      <details className="review-original"><summary>AI 原值与当前值对照</summary><dl>{(['amountFen','occurredDate','name','categoryId','occurredTime','merchant','transactionKind','amountBasis','groupKey'] as const).map(field=><div key={field}><dt>{PROPOSAL_LABELS[field] ?? field}</dt><dd>{String(c.proposal[field]??'未知')} → {String(c.current[field]??'未知')} <button className="button button-small" onClick={()=>locate(field)}>定位依据</button></dd></div>)}</dl></details>
      <label className="review-reason">修改、核实或拒绝理由（必填）<textarea aria-label="处理理由" value={reason} maxLength={500} disabled={locked} onChange={e=>setReason(e.target.value)} placeholder="请说明实际依据；重复消费需解释为何是另一笔"/></label>
      {error?<p role="alert" className="error-line">{error} 补填仍保留在表单，请刷新后对照处理。</p>:null}
      {pending?<><div className="form-actions"><button className="button" disabled={locked||!dirty||!reason.trim()} onClick={()=>void save()}>保存补填</button><button className="button" disabled={locked||dirty} onClick={()=>setLater(true)}>稍后处理</button><button className="button button-danger" disabled={locked||dirty||!reason.trim()} onClick={()=>void run({id:c.id,expectedVersion:c.version,reason},true)}>拒绝本笔</button></div>
        <fieldset disabled={locked||dirty||!ready||c.blocking}><legend>已对照图片逐项核实</legend>{Object.entries(fieldNames).map(([k,label])=><label className="check-row" key={k}><input type="checkbox" aria-label={`确认${label}`} checked={checks[k as keyof typeof checks]} onChange={e=>{setChecks(old=>({...old,[k]:e.target.checked}));onSelect(c.id,null);}}/>{label}</label>)}</fieldset>
        {!ready?<p>来源图片暂不可读，当前不能核对批准。</p>:null}{c.blocking?<p>待处理：{c.blockingReasons.map(humanReason).join('；')}</p>:null}
        <div className="form-actions"><button className="button button-primary" disabled={locked||!pending||(!canApprove&&!errors.length)} onClick={()=>{if(!focusError()&&canApprove)onApprove(item());}}>批准本笔</button><label className="check-row"><input type="checkbox" aria-label="加入批量批准" disabled={locked||!all||c.blocking||c.highRisk||(!selected&&selectionFull)} checked={selected} onChange={e=>onSelect(c.id,e.target.checked?item():null)}/>加入批量批准</label></div></>:<button className="button" disabled={locked||!reason.trim()} onClick={()=>void run({id:c.id,expectedVersion:c.version,action:'reopen',reason})}>恢复审核</button>}
    </div></div></div></>}</>}
    <details className="subtle-disclosure"><summary>技术摘要</summary><p className="tiny hash-text">候选 {c.id} · v{c.version} · 来源任务 {c.jobId} · SHA256 {c.preparedHash}</p></details>
  </article>;
}
