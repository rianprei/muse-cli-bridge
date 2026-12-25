import asyncio, os
import pytest
from muse_cli_bridge.device.tools import DeviceTools
def run(c): return asyncio.run(c)
@pytest.fixture()
def tools(tmp_path): return DeviceTools(tmp_path, approval_mode="auto")
def test_code_read_pagination_and_cache(tools, tmp_path):
    (tmp_path/"big.txt").write_text("\n".join(f"linha {i} "+"x"*80 for i in range(5000)))
    r=run(tools.dispatch("code.read",{"path":"big.txt","limit":10000}))
    assert r["ok"] and r["payload"]["lines_returned"]>2000
    assert r["payload"]["next_offset"]==r["payload"]["lines_returned"]+1
    assert len(r["payload"]["content"].encode())<=246000
    h=run(tools.dispatch("bridge.health",{}))["payload"]
    assert h["cache"]["misses"]>=1 and h["limits"]["code_read_lines"]==10000
    run(tools.dispatch("code.read",{"path":"big.txt","limit":10}))
    h=run(tools.dispatch("bridge.health",{}))["payload"]
    assert h["cache"]["hits"]>=1
def test_new_readonly(tools, tmp_path):
    (tmp_path/"a.py").write_text("needle_here = 1\n")
    assert run(tools.dispatch("process.list",{"limit":5}))["payload"]["count"]>=1
    fs=run(tools.dispatch("file.search",{"query":"needle_here"}))["payload"]
    assert fs["count"]>=1 and fs["matches"][0]["line"]==1
    assert run(tools.dispatch("net.check",{"host":"127.0.0.1","port":9,"timeout_s":0.5}))["payload"]["open"] is False
    assert "installed" in run(tools.dispatch("pkg.info",{"name":"python3"}))["payload"]
def test_kill_refusals(tools):
    assert not run(tools.dispatch("process.kill",{"pid":1}))["ok"]
    assert not run(tools.dispatch("process.kill",{"pid":os.getpid()}))["ok"]
def test_batch_write(tools, tmp_path):
    r=run(tools.dispatch("device.batch_write",{"calls":[{"command":"system.run","params":{"command":"id"}}]}))
    assert not r["ok"]
    r=run(tools.dispatch("device.batch_write",{"calls":[{"command":"code.write","params":{"path":"x.txt","content":"um"}},{"command":"code.mkdir","params":{"path":"sub"}}]}))
    assert r["ok"] and (tmp_path/"x.txt").read_text()=="um"
def test_output_spill(tools):
    p=run(tools.dispatch("system.run",{"command":"python3 -c \"print('y'*400000)\""}))["payload"]
    assert p["truncated"] and "full output:" in p["stdout"] and len(p["stdout"].encode())<262144
    spill=p["output_meta"]["stdout"]["spill_path"]
    assert spill and os.path.getsize(spill)>=400000
def test_safe_forms(tools):
    for cmd in ("id","nproc","ss -tln"):
        assert run(tools.dispatch("system.run",{"command":cmd}))["ok"], cmd
