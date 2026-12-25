"""Always-on primitives: bounded inbox queue + outbox retry."""
import asyncio
from muse_cli_bridge.device.link import DeviceLink

class T:
    def __init__(self): self.sent=[]; self.fail=False
    async def connect(self,*a): pass
    async def send_frames(self,f):
        if self.fail: raise OSError('down')
        self.sent.extend(f)
    async def recv_frame(self,timeout=None): await asyncio.sleep(10)
    async def close(self): pass
    async def ping(self): pass
class Tools:
    def __init__(self,gate=None): self.calls=[]; self.gate=gate
    async def dispatch(self,command,params,*,invoke_id=None):
        self.calls.append(invoke_id)
        if self.gate: await self.gate.wait()
        return {'ok':True,'payload':{'id':invoke_id}}
    async def close(self): pass
def link(t,tools,**kw):
    return DeviceLink({'vm_id':'v','vm_auth_token':'x'},'homelink-t',transport=t,tools=tools,**kw)
async def until(fn):
    for _ in range(500):
        if fn(): return
        await asyncio.sleep(0.002)
    raise AssertionError('timeout')
def msg(i): return {'id':i,'method':'link.invoke','command':'code.read','params':{}}

def test_inbox_queue_runs_after_slot_frees():
    async def sc():
        gate=asyncio.Event(); t=T(); tools=Tools(gate); l=link(t,tools,max_concurrency=1,max_queue=4)
        l._registered.set(); l._dispatch_invoke(msg('a')); l._dispatch_invoke(msg('b')); l._dispatch_invoke(msg('b'))
        await until(lambda: tools.calls==['a'])
        assert len(l._queue)==1
        gate.set(); await until(lambda: tools.calls==['a','b'])
        await until(lambda: not l._pending and 'b' in l._sent)
    asyncio.run(sc())

def test_outbox_retries_after_failed_send():
    async def sc():
        t=T(); t.fail=True; tools=Tools(); l=link(t,tools)
        l._registered.set(); l._dispatch_invoke(msg('x'))
        await until(lambda: 'x' in l._pending)
        t.fail=False; await l._flush_outbox()
        assert 'x' not in l._pending and 'x' in l._sent and t.sent
    asyncio.run(sc())
