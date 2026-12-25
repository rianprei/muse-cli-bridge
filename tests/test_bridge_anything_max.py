import asyncio
import subprocess

import pytest

from muse_cli_bridge.device.tools import DEFAULT_COMMANDS, DeviceTools


@pytest.fixture()
def tools(tmp_path):
    subprocess.run(['git', 'init', '-q'], cwd=tmp_path, check=True)
    subprocess.run(['git', '-c', 'user.email=t@t', '-c', 'user.name=t', 'commit', '-q', '--allow-empty', '-m', 'init'], cwd=tmp_path, check=True)
    (tmp_path / 'a.txt').write_text('hello\nworld\n')
    return DeviceTools(tmp_path)


def run(coro):
    return asyncio.run(coro)


def test_new_commands_advertised():
    for name in ('bridge.health', 'system.info', 'git.log', 'git.branch', 'shell.write', 'device.batch'):
        assert name in DEFAULT_COMMANDS
    assert len(DEFAULT_COMMANDS) == 39


def test_health_and_info(tools):
    h = run(tools.dispatch('bridge.health', {}))
    assert h['ok'] and h['payload']['commands'] == 39 and h['payload']['pty'] == 'supported'
    i = run(tools.dispatch('system.info', {}))
    assert i['ok'] and i['payload']['os'] and 'disk_workspace' in i['payload']


def test_git_log_branch(tools):
    log = run(tools.dispatch('git.log', {'limit': 5}))
    assert log['ok'] and 'init' in log['payload']['stdout']
    br = run(tools.dispatch('git.branch', {}))
    assert br['ok'] and br['payload']['head']


def test_batch_readonly_only(tools):
    r = run(tools.dispatch('device.batch', {'calls': [
        {'command': 'bridge.health', 'params': {}},
        {'command': 'code.write', 'params': {'path': 'x', 'content': 'y'}},
        {'command': 'system.run', 'params': {'command': 'rm -rf /'}},
    ]}))
    assert r['ok']
    res = r['payload']['results']
    assert res[0]['ok'] and not res[1]['ok'] and not res[2]['ok']


def test_safe_forms_expanded(tools):
    for cmd in ('whoami', 'hostname', 'date', 'uptime', 'uname -a', 'df -h', 'free -h',
                'git log --oneline -5', 'git branch --show-current', 'wc a.txt', 'head a.txt', 'tail a.txt'):
        r = run(tools.dispatch('system.run', {'command': cmd}))
        assert r['ok'], (cmd, r)
    # dangerous variants stay approval-gated (parse returns None)
    assert tools._parse_safe_run('df -h /etc', {}) is None
    assert tools._parse_safe_run('git log --oneline --all', {}) is None
    assert tools._parse_safe_run('head -n 5 a.txt', {}) is None


def test_shell_write_stdin(tools):
    async def go():
        started = await tools._shells.start('cat', tools.workspace, timeout_s=30)
        await tools._shells.write(started['id'], 'ping-stdin\n')
        await asyncio.sleep(0.5)
        out = await tools._shells.output(started['id'])
        await tools._shells.kill(started['id'])
        return out
    out = run(go())
    assert 'ping-stdin' in out['output']
