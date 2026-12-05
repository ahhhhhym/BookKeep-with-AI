import {expect,it,vi} from 'vitest';
import {CloseHandshake} from '../../src/main/services/window-close-guard';
it('duplicate close shares a token; wrong epoch/request rejected; cancel and one-shot allow',()=>{
 const sent:unknown[]=[];let closed=0;
 const c=new CloseHandshake(()=> 'epoch',v=>sent.push(v),()=>closed++,()=> 'token');
 c.setReady(true);c.request();c.request();expect(sent).toHaveLength(1);
 expect(()=>c.resolve('token','wrong','allow')).toThrow();expect(closed).toBe(0);
 c.resolve('token','epoch','cancel');c.request();c.resolve('token','epoch','allow');expect(closed).toBe(1);
 expect(()=>c.resolve('token','epoch','allow')).toThrow();
});
it('cancelling or resetting an epoch invalidates only that request, not the registered owner',()=>{
 let epoch='one';const sent:unknown[]=[];const c=new CloseHandshake(()=>epoch,v=>sent.push(v),()=>{},()=>String(sent.length));
 c.setReady(true);c.request();c.reset();expect(c.request()).toBe(true);expect(sent).toHaveLength(2);
 epoch='two';c.reset();expect(c.request()).toBe(true);expect(sent).toHaveLength(3);
});

it('M1 clears request work on cancellation, reset and renderer interruption', () => {
  vi.useFakeTimers();
  try {
    const sent: string[] = [];
    const fallback = vi.fn();
    let timer: number | NodeJS.Timeout | undefined;
    const c = new CloseHandshake(() => 'epoch', request => {
      sent.push(request.requestId);
      timer = setTimeout(fallback, 10_000);
    }, () => {}, () => String(sent.length + 1), { onCleared: () => clearTimeout(timer) });
    c.setReady(true);
    c.request();
    c.request();
    expect(vi.getTimerCount()).toBe(1);
    c.setReady(true);
    expect(c.awaitingResponse).toBe(false);
    expect(c.setReady(false)).toEqual({ requestId: '1', dataEpoch: 'epoch' });
    expect(c.outstanding).toBe(false);
    expect(vi.getTimerCount()).toBe(0);
    c.setReady(true);
    c.request();
    c.resolve('2', 'epoch', 'cancel');
    expect(vi.getTimerCount()).toBe(0);
    c.request();
    c.reset();
    expect(c.awaitingResponse).toBe(false);
    expect(vi.getTimerCount()).toBe(0);
    vi.advanceTimersByTime(10_000);
    expect(fallback).not.toHaveBeenCalled();
    expect(sent).toEqual(['1', '2', '3']);
  } finally { vi.useRealTimers(); }
});
