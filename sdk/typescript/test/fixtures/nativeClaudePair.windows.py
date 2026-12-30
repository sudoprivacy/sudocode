"""Private Windows Claude Code turn with the packaged bridge and real asyncRewake.

A loopback Messages endpoint produces a single deterministic tool call only
after the full unsolicited input is observed. No test appends to the native
transcript, touches the hook spool or submits a prompt to the resumed TUI.
"""
import _winapi
import hashlib
import http.server
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import threading
import time
import uuid

from nativeWindowsProcess import owner_pid, executable

work = Path(sys.argv[1])
args = json.loads((work / 'launch.json').read_bytes())
cli, node, bash = (Path(args[key]) for key in ('cli', 'node', 'gitbash'))
sid, forward = args['sid'], args['forward']
project, home, state = (work / name for name in ('project', 'home', 'state'))
cfg = home / '.claude'
spool = state / (sid + '.wake.jsonl')
journal = state / (sid + '.delivery.jsonl')
audit = work / 'audit.jsonl'
bridge = work / 'bridge.json'
driver = Path(__file__).with_name('nativeCodexTui.windows.py')
server = Path(__file__).resolve().parents[2] / 'dist/server.cjs'
tool = 'mcp__nexus_scode__scode_send'
call_id = 'toolu_' + uuid.uuid4().hex
events = []
errors = []
sent = threading.Event()
returned = threading.Event()


def rows(file):
    if not file.is_file():
        return []
    return [json.loads(line) for line in file.read_bytes().splitlines(keepends=True)
            if line.endswith(b'\n')]


def save(file, obj):
    with file.open('x', encoding='utf8') as out:
        json.dump(obj, out)


def content(message):
    body = message.get('content', [])
    return [{'type': 'text', 'text': body}] if isinstance(body, str) else body


def respond(req, remote_port, local_port):
    # Only public tool names and IDs go to stdout, never hook payloads.
    parts = [p for m in req.get('messages', []) if m['role'] == 'user' for p in content(m)]
    results = [p for p in parts if p.get('type') == 'tool_result' and p['tool_use_id'] == call_id]
    seen = any(forward in p.get('text', '') for p in parts)
    if results or seen:
        pid = owner_pid(remote_port, local_port)
        assert os.path.samefile(executable(pid), cli)
        assert pid == json.loads((work / 'trace.json').read_bytes())['pid']
        if results:
            assert sent.is_set() and len(results) == 1 and not results[0].get('is_error')
            returned.set()
        if seen and not sent.is_set():
            names = sorted(t['name'] for t in req['tools'] if 'nexus_scode' in t['name'])
            assert names == ['mcp__nexus_scode__scode_agent_list', tool], names
            offered, = rows(spool)
            text = offered['text']
            assert forward in text and any(text in p.get('text', '') for p in parts)
            assert 'No ACK required.' in text and 'scode_inbox' not in text
            events.append({'pid': pid, 'modelInputSha256': hashlib.sha256(text.encode()).hexdigest(),
                           'tools': names})
            sent.set()
            if args.get('waitForIdle'):
                # Only delay the loopback model's reply. The real FileChanged
                # hook must already have delivered the full outbound message.
                print('CLAUDE_NATIVE_INPUT_OBSERVED', flush=True)
                assert sys.stdin.readline().strip() == 'reply'
            return {'type': 'tool_use', 'name': tool, 'id': call_id,
                    'input': {'to': args['target'], 'summary': 'Claude native reply', 'message': args['reverse']}}
    return {'type': 'text', 'text': 'fixture-complete'}


def encode_response(req, block):
    use = block['type'] == 'tool_use'
    reason = 'tool_use' if use else 'end_turn'
    msg = dict(id='msg_' + uuid.uuid4().hex, role='assistant', type='message', content=[],
               model=req.get('model', 'claude-sonnet-4-6'), stop_reason=None, stop_sequence=None,
               usage=dict(input_tokens=5, output_tokens=1))
    if not req.get('stream'):
        msg.update(content=[block], stop_reason=reason)
        return 'application/json', json.dumps(msg).encode()

    def event(kind, **kwargs):
        return 'event: ' + kind + '\ndata: ' + json.dumps(dict(type=kind, **kwargs)) + '\n\n'

    start = {**block, 'input': {}} if use else dict(type='text', text='')
    delta = (dict(type='input_json_delta', partial_json=json.dumps(block['input'])) if use
             else dict(type='text_delta', text=block['text']))
    data = (event('message_start', message=msg)
            + event('content_block_start', index=0, content_block=start)
            + event('content_block_delta', index=0, delta=delta)
            + event('content_block_stop', index=0)
            + event('message_delta', delta={'stop_reason': reason, 'stop_sequence': None}, usage={'output_tokens': 4})
            + event('message_stop'))
    return 'text/event-stream', data.encode()


class API(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        if self.path.split('?')[0] != '/v1/messages':
            self.send_error(404)
            return
        try:
            size = int(self.headers['Content-Length'])
            assert 0 < size <= 2 * 1024 * 1024
            req = json.loads(self.rfile.read(size))
            block = respond(req, self.client_address[1], self.server.server_port)
            mime, data = encode_response(req, block)
            self.send_response(200)
            self.send_header('Content-Type', mime)
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except Exception as error:
            errors.append(error)
            self.send_error(500)


def environment(port):
    for directory in (cfg, home / 'AppData/Roaming', home / 'AppData/Local', work / 'temp'):
        directory.mkdir(parents=True)
    env = {k: os.environ[k] for k in ('SystemRoot', 'SystemDrive', 'WINDIR', 'COMSPEC', 'PATHEXT',
                                     'PROCESSOR_ARCHITECTURE', 'NUMBER_OF_PROCESSORS', 'OS') if k in os.environ}
    windows = Path(env['SystemRoot'])
    env.update(PATH=os.pathsep.join(map(str, (node.parent, bash.parent, bash.parents[1] / 'cmd',
                                               windows / 'System32', windows, windows / 'System32/WindowsPowerShell/v1.0',
                                               Path(sys.executable).parent))),
               HOME=str(home), USERPROFILE=str(home), CLAUDE_CONFIG_DIR=str(cfg),
               APPDATA=str(home / 'AppData/Roaming'), LOCALAPPDATA=str(home / 'AppData/Local'),
               TEMP=str(work / 'temp'), TMP=str(work / 'temp'), PYTHONUTF8='1',
               ANTHROPIC_BASE_URL='http://127.0.0.1:' + str(port), ANTHROPIC_AUTH_TOKEN='local-fixture-only',
               CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC='1', CLAUDE_CODE_DISABLE_AUTO_MEMORY='1',
               DISABLE_AUTOUPDATER='1', DISABLE_TELEMETRY='1', DISABLE_ERROR_REPORTING='1',
               CLAUDE_CODE_DISABLE_TERMINAL_TITLE='1', CLAUDE_CODE_GIT_BASH_PATH=str(bash), TERM='xterm-256color',
               NO_PROXY='127.0.0.1,localhost', HTTPS_PROXY='http://127.0.0.1:1', HTTP_PROXY='http://127.0.0.1:1',
               NATIVE_LIFECYCLE_PTY_TRACE=str(work / 'trace.json'), NATIVE_LIFECYCLE_HOST='claude')
    return env


def setup(env):
    trusted = dict(hasTrustDialogAccepted=True, hasCompletedProjectOnboarding=True, projectOnboardingSeenCount=8)
    save(cfg / '.claude.json', dict(hasCompletedOnboarding=True, lastOnboardingVersion='2.1.358', theme='dark',
                                   projects={key: trusted for key in (str(project), project.as_posix())}))
    empty = work / 'no-servers.json'
    save(empty, {'mcpServers': {}})
    common = ['--model', 'claude-sonnet-4-6', '--setting-sources', 'user', '--strict-mcp-config', '--tools', '']
    seed = subprocess.run([cli, '-p', 'one private initial message', '--session-id', sid,
                           *common, '--mcp-config', empty], cwd=project, env=env, stdin=subprocess.DEVNULL,
                          capture_output=True, timeout=40)
    assert seed.returncode == 0 and b'fixture-complete' in seed.stdout, (seed.returncode, seed.stderr[-300:])
    history, = (cfg / 'projects').glob('*/' + sid + '.jsonl')
    assert b'one private initial message' in history.read_bytes()

    def hook(event):
        delivery = event == 'FileChanged'
        command = shlex.join([node.as_posix(), server.as_posix(), '--claude-deliver' if delivery else '--claude-watch',
                              '--config', bridge.as_posix()])
        return [dict(hooks=[dict(type='command', command=command, timeout=30,
                                 **({'asyncRewake': True} if delivery else {}))])]

    save(cfg / 'settings.json', dict(hooks={event: hook(event) for event in ('SessionStart', 'CwdChanged', 'FileChanged')},
                                     permissions={'allow': [tool]}))
    mcp = work / 'mcp.json'
    save(mcp, dict(mcpServers=dict(nexus_scode=dict(command=str(node),
                                                    args=[str(server), '--claude', '--config', str(bridge)]))))
    argv = [sys.executable, '-B', driver, cli, '--resume', sid, *common, '--mcp-config', mcp, '--allowedTools', tool]
    return history, subprocess.Popen(argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                     cwd=project, env=env)


def verify(env):
    history, proc = setup(env)
    child_handle = None

    def commits():
        return [r for r in rows(audit) if r['phase'] == 'mailbox_committed']

    def until(predicate, seconds, label):
        end = time.monotonic() + seconds
        while time.monotonic() < end and proc.poll() is None:
            if errors:
                raise errors[0]
            if predicate():
                return
            time.sleep(0.1)
        raise RuntimeError(label + ' failed')

    def verify_input():
        entry, = rows(spool)
        text = entry['text']
        item, = [x for x in rows(history) if x.get('type') == 'user'
                 and any(forward in p.get('text', '') for p in content(x.get('message', {})))]
        assert item['origin']['kind'] == 'task-notification' and item['sessionId'] == sid and not item['isSidechain']
        assert any(text in part.get('text', '') for part in content(item['message']))
        assert len(events) == 1 and events[0]['modelInputSha256'] == hashlib.sha256(text.encode()).hexdigest()
        assert [r['value']['n'] for r in rows(journal)] == [1]
        assert forward not in journal.read_text(encoding='utf8')
        return item['uuid']

    try:
        until(lambda: any(r['phase'] == 'connected' and r['sessionId'] == args['acpSession'] for r in rows(audit))
              and spool.exists() and (work / 'trace.json').exists(), 35, 'Claude MCP startup')
        connected, = [r for r in rows(audit) if r['phase'] == 'connected']
        # Hold an observation-only handle to this exact authenticated child.
        # Neither TUI exit nor a missing PID proves how the child ended.
        child_handle = _winapi.OpenProcess(0x100000 | 0x1000, False, connected['pid'])
        assert os.path.samefile(executable(connected['pid']), args['scode'])
        assert _winapi.WaitForSingleObject(child_handle, 0) == _winapi.WAIT_TIMEOUT
        assert not rows(spool) and not commits()
        print('CLAUDE_NATIVE_READY', sid, flush=True)
        until(returned.is_set, 40, 'Claude native wake and successful MCP tool result')
        item_id = verify_input()
        print('CLAUDE_NATIVE_TOOL_OK', item_id, json.dumps(events[0]), flush=True)
        until(commits, 15, 'verified Claude input commit')
        committed, = commits()
        assert committed['sessionId'] == args['acpSession'] and committed['unread'] == 0
        print('CLAUDE_NATIVE_COMMITTED', item_id, flush=True)
        assert sys.stdin.readline().strip() == 'close'
        assert verify_input() == item_id and not errors and commits() == [committed]
    finally:
        output, _ = proc.communicate(input=b'{"action":"close"}\n', timeout=23)
        if child_handle is not None:
            try:
                assert _winapi.WaitForSingleObject(child_handle, 10000) == _winapi.WAIT_OBJECT_0, 'ACP still running'
                exit_code = _winapi.GetExitCodeProcess(child_handle)
                print('CLAUDE_NATIVE_ACP_EXIT', exit_code, flush=True)
            finally:
                _winapi.CloseHandle(child_handle)
        lifecycle = re.findall(b'"event": "([^"]+)"', output)
        print('Claude native diagnostics', {'audit': [r['phase'] for r in rows(audit)][-15:],
              'submitted': len(rows(spool)), 'modelCalls': len(events), 'toolResult': returned.is_set(),
              'driver': lifecycle, 'status': proc.returncode}, flush=True)
        if not returned.is_set() or not commits():
            for row in rows(audit)[-4:]:
                if row.get('error'):
                    print('Private attach error', str(row['error'])[:320])
            if (work / 'trace.json').is_file():
                tail = json.loads((work / 'trace.json').read_bytes())['outputTail']
                print('Private TUI tail', ascii(re.sub(r'\x1b\[[0-9?;:]*[A-Za-z~]', '', tail)[-500:]))
        assert not proc.returncode and lifecycle == [b'spawn', b'close_received', b'quit_sent', b'exit']
    print('CLAUDE_NATIVE_JOINED', flush=True)


if __name__ == '__main__':
    assert sys.platform == 'win32' and __debug__ and server.is_file()
    with http.server.ThreadingHTTPServer(('127.0.0.1', 0), API) as httpd:
        threading.Thread(target=httpd.serve_forever, daemon=True).start()
        try:
            verify(environment(httpd.server_port))
        finally:
            httpd.shutdown()
