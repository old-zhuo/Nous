"""Isolated Windows/Linux Host and loopback SSE provider. Pass a Nous CLI path."""
import json
import os
from contextlib import ExitStack, contextmanager
from pathlib import Path
import queue
import subprocess as sp
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


ENDPOINT = "pipe" if os.name == "nt" else "nous.sock"


class Model(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        self.rfile.read(int(self.headers['Content-Length']))
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.end_headers()
        self.server.ready.put(self.wfile)
        self.server.done.wait(30)


def process(root, env, *args):
    return sp.Popen([exe, *args], env=env, cwd=root, stdin=sp.PIPE, stdout=sp.PIPE,
                    creationflags=sp.CREATE_NO_WINDOW if os.name == 'nt' else 0)


def shutdown(host, root, env):
    if host.poll() is None:
        try:
            with process(root, env, 'shutdown') as client:
                try:
                    client.communicate(timeout=5)
                except sp.TimeoutExpired:
                    client.kill()
                    raise
            host.wait(timeout=5)
        finally:
            if host.poll() is None:
                host.terminate()
                host.wait(timeout=5)


class Relay:
    def __init__(self, launch, session, incremental):
        self.proc = launch('connect')
        self.req = dict(op='sync', id=session, contact=True, after=0, revision=0)
        if incremental:
            self.req['stream'] = {}
        self.poll()
        self.calls = self.wire = self.us = 0
        self.first = None

    def call(self, req):
        data = json.dumps([4, req], separators=(',', ':')).encode() + b'\n'
        start = time.monotonic_ns()
        self.proc.stdin.write(data)
        self.proc.stdin.flush()
        response = self.proc.stdout.readline()
        us = (time.monotonic_ns() - start) // 1000
        reply = json.loads(response)
        assert not reply['error'], reply['error']
        return reply, len(data) + len(response), us

    def poll(self, start=None):
        r, size, us = self.call(self.req)
        if start is not None:
            self.calls += 1
            self.wire += size
            self.us += us
        if 'cursor' in r:
            self.req['stream'] = r['cursor']
        if r['snapshot']:
            s = r['snapshot']
            self.text = s['live'].get('draft', {}).get('text', '')
            after = next((v['last'] for v in s['sessions'] if v['id'] == s['id']), 0)
            self.req.update(revision=s['revision'], after=after)
        elif 'patch' in r:
            p = r['patch']
            assert p['base'] == self.req['revision']
            self.req['revision'] = p['revision']
            if 'draft' in p:
                assert len(self.text) == p['draft']['from'][0]
                self.text += p['draft']['text']
        if start is not None and self.text and self.first is None:
            self.first = round(1000 * (time.monotonic() - start), 1)
        return size, us

    def close(self):
        self.proc.stdin.close()
        assert self.proc.wait(timeout=5) == 0


def idle(base):
    # Keep five independent profiles / socket pairs. Report the first separately.
    with ExitStack() as stack:
        groups = []
        for i in range(5):
            root = base / f'idle{i}'
            root.mkdir(mode=0o700)
            env = dict(os.environ, NOUS_HOME=str(root), HOME=str(root))
            (root/'config.toml').write_text("cell=false\n")

            def launch(*args):
                return process(root, env, *args)

            host = stack.enter_context(launch('serve'))
            stack.callback(shutdown, host, root, env)
            for _ in range(500):
                if (root/ENDPOINT).exists():
                    break
                time.sleep(.01)
            else:
                raise TimeoutError('Host startup')
            group = []
            for mode in (False, True):
                client = Relay(launch, '', mode)
                stack.callback(client.close)
                group.append(client)
            groups.append(group)
        for _ in range(3):
            time.sleep(1.2)
            for group in groups:
                for client in group:
                    client.poll(0)
        for n in (1, 5):
            print('idle', n, 'hosts, 3 rounds legacy/patch B',
                  [sum(g[i].wire for g in groups[:n]) for i in range(2)])


def run(root, model, count, hz, seconds):
    root.mkdir(mode=0o700)
    env = dict(os.environ, NOUS_HOME=str(root), HOME=str(root), NO_PROXY='127.0.0.1')
    (root/'config.toml').write_text(f"[[models]]\nname='fixture'\nid='fixture'\nurl='http://127.0.0.1:{model.server_port}/chat'\n")

    def launch(*args):
        return process(root, env, *args)

    host = launch('serve')
    model.done = threading.Event()
    try:
        for _ in range(500):
            if (root/ENDPOINT).exists():
                break
            time.sleep(.01)
        else:
            raise TimeoutError('Host startup')
        # Title generation has its own concurrent model request. This
        # fixture sends events only to the main conversation in each run.
        setup = Relay(launch, '', False)
        try:
            setup.call(dict(op='provider', action='title_route', value='off'))
        finally:
            setup.close()
        ids, streams = [], []
        for i in range(count):
            proc = launch('run', f'fixture {i}', '--detach')
            ids.append(proc.communicate(timeout=10)[0].decode().strip())
            streams.append(model.ready.get(timeout=10))
        clients = [Relay(launch, ids[0], mode) for mode in (False, True, True, True)]
        assert clients[1].req['stream']
        event = b'data: ' + json.dumps({'choices': [{'delta': {'content': 'x'*128}}]}).encode() + b'\n\n'
        start = time.monotonic()

        def write():
            for i in range(hz * seconds):
                time.sleep(max(0, start + i / hz - time.monotonic()))
                for stream in streams:
                    stream.write(event)

        writer = threading.Thread(target=write)
        writer.start()
        delayed = start
        while time.monotonic() < start + seconds:
            for client in clients[:2]:
                client.poll(start)
            if time.monotonic() >= delayed:
                clients[2].poll(start)
                delayed = time.monotonic() + .2  # pacing only, not a network emulator
            time.sleep(.05)
        writer.join()
        time.sleep(.1)  # first sample after the coalescing interval
        expected = 'x' * (hz * seconds * 128)
        print(f'{count} sessions {hz}Hz {seconds}s')
        for name, client in zip(('legacy', 'patch', 'paced', 'paused'), clients):
            client.poll(start)
            deadline = time.monotonic() + 5
            while len(client.text) < len(expected) and time.monotonic() < deadline:
                time.sleep(.05)
                client.poll(start)
            assert client.text == expected, (name, len(client.text), len(expected))
            print(name, 'polls', client.calls, 'wire_B', client.wire,
                  'mean_relay_us', client.us // client.calls, 'first_ms', client.first)
        before = time.monotonic()
        rebuilt = Relay(launch, ids[0], True)
        print('reconnect_to_full_ms', round((time.monotonic()-before)*1000, 1))
        assert rebuilt.text == clients[0].text
        rebuilt.close()
        for sid in ids:
            _, _, us = clients[1].call(dict(op='stop', id=sid))
            if sid == ids[0]:
                print('stop_relay_us', us)
        for client in clients:
            client.close()
    finally:
        model.done.set()
        shutdown(host, root, env)


@contextmanager
def disposable_profiles():
    directory = tempfile.TemporaryDirectory()
    try:
        yield directory.name
    finally:
        # Windows can keep a short-lived handle after a subprocess exits.
        deadline = time.monotonic() + 3
        while True:
            try:
                directory.cleanup()
                break
            except PermissionError:
                if os.name != 'nt' or time.monotonic() >= deadline:
                    raise
                time.sleep(.05)


if __name__ == '__main__':
    exe = Path(sys.argv[1]).resolve()
    with disposable_profiles() as tmp, ThreadingHTTPServer(('127.0.0.1', 0), Model) as server:
        server.ready = queue.Queue()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        idle(Path(tmp))
        for n, rate, duration in [(1, 20, 1), (4, 60, 2), (8, 120, 5)]:
            run(Path(tmp)/str(n), server, n, rate, duration)
        server.shutdown()

# Modified for Nous.
