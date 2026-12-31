"""Isolated Windows/Linux Host and loopback SSE provider. Pass a Nous CLI path."""
import argparse
import json
import os
from contextlib import ExitStack, contextmanager
from pathlib import Path
import queue
import subprocess as sp
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


ENDPOINT = "pipe" if os.name == "nt" else "nous.sock"


def fixture_env(profile, home):
    # Keep provider credentials, proxies and user-installed CLIs out of the fixture.
    keep = ('SYSTEMROOT', 'WINDIR', 'TMPDIR', 'TEMP', 'TMP', 'COMSPEC', 'LANG', 'LC_ALL')
    env = {key: os.environ[key] for key in keep if key in os.environ}
    path = str(Path(env['SYSTEMROOT']) / 'System32') if os.name == 'nt' else os.defpath
    return dict(env, PATH=path, HOME=str(home), USERPROFILE=str(home), NOUS_HOME=str(profile),
                NOUS_LANG='en', NO_PROXY='127.0.0.1', no_proxy='127.0.0.1')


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
        self.patches = self.snapshots = 0
        self.first = None

    def call(self, req):
        data = json.dumps([4, req], separators=(',', ':')).encode() + b'\n'
        start = time.perf_counter_ns()
        self.proc.stdin.write(data)
        self.proc.stdin.flush()
        response = self.proc.stdout.readline()
        us = (time.perf_counter_ns() - start) // 1000
        reply = json.loads(response)
        assert not reply['error'], reply['error']
        return reply, len(data) + len(response), us

    def poll(self, start=None):
        r, size, us = self.call(self.req)
        self.snapshot = r.get('snapshot')
        if start is not None:
            self.calls += 1
            self.wire += size
            self.us += us
            self.patches += int('patch' in r)
            self.snapshots += int(bool(r['snapshot']))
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
            self.first = round(1000 * (time.perf_counter() - start), 1)
        return size, us

    def close(self):
        self.proc.stdin.close()
        try:
            assert self.proc.wait(timeout=5) == 0
        finally:
            if self.proc.poll() is None:
                self.proc.kill()
                self.proc.wait(timeout=5)
            self.proc.stdout.close()


def idle(base):
    # Keep five independent profiles / socket pairs. Report the first separately.
    with ExitStack() as stack:
        groups = []
        for i in range(5):
            root = base / f'idle{i}'
            root.mkdir(mode=0o700)
            env = fixture_env(root, root)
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
        samples = []
        for n in (1, 5):
            totals = [sum(g[i].wire for g in groups[:n]) for i in range(2)]
            print('idle', n, 'hosts, 3 rounds legacy/patch B', totals)
            samples.append(dict(hosts=n, rounds=3, legacy_B=totals[0], patch_B=totals[1]))
        return samples


def blocked_reader(launch, sid, cleanup):
    """Back up the relay's stdout and then its stdin. Never drain the response."""
    proc = launch('connect')
    msg = json.dumps([4, dict(op='sync', id=sid, contact=True,
                              after=0, revision=0)]).encode() + b'\n'
    sent = threading.Event()
    finished = threading.Event()

    def fill():
        try:
            proc.stdin.write(msg)
            proc.stdin.flush()
            sent.set()
            proc.stdin.write(msg * 16384)
            proc.stdin.flush()
            finished.set()
        except (OSError, ValueError):
            pass

    worker = threading.Thread(target=fill, daemon=True)

    def close():
        proc.kill()
        proc.wait(timeout=5)
        worker.join(timeout=5)
        for pipe in (proc.stdin, proc.stdout):
            try:
                pipe.close()
            except OSError:
                pass

    cleanup.callback(close)
    worker.start()
    assert sent.wait(5)
    return lambda: proc.poll() is None and worker.is_alive() and not finished.is_set()


def run(root, model, count, hz, seconds, stress=False):
    root.mkdir(mode=0o700)
    env = fixture_env(root, root)
    (root/'config.toml').write_text(f"[[models]]\nname='fixture'\nid='fixture'\nurl='http://127.0.0.1:{model.server_port}/chat'\n")

    def launch(*args):
        return process(root, env, *args)

    host = launch('serve')
    model.done = threading.Event()
    cleanup = ExitStack()
    cleanup.callback(shutdown, host, root, env)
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
        clients = []
        for mode in (False, True, True, True):
            client = Relay(launch, ids[0], mode)
            cleanup.callback(client.close)
            clients.append(client)
        assert clients[1].req['stream']
        stalled = [blocked_reader(launch, sid, cleanup) for sid in (ids[0], ids[-1])] if stress else []
        # Keep 128 ASCII bytes per frame, but make reordering, duplication and
        # cross-session substitution visible even if total length is unchanged.
        def chunk(session, frame):
            return f'{session:04d}:{frame:08d}:'.ljust(128, 'x')

        expected = ''.join(chunk(0, i) for i in range(hz * seconds))
        metrics = dict(sessions=count, hz=hz, seconds=seconds,
                       expected_bytes=len(expected), clients={})
        start = time.perf_counter()

        def write():
            for i in range(hz * seconds):
                time.sleep(max(0, start + i / hz - time.perf_counter()))
                for j, stream in enumerate(streams):
                    event = {'choices': [{'delta': {'content': chunk(j, i)}}]}
                    stream.write(b'data: ' + json.dumps(event).encode() + b'\n\n')

        writer = threading.Thread(target=write)
        writer.start()
        delayed = start
        while time.perf_counter() < start + seconds:
            for client in clients[:2]:
                client.poll(start)
            if time.perf_counter() >= delayed:
                clients[2].poll(start)
                delayed = time.perf_counter() + .2  # pacing only, not a network emulator
            time.sleep(.05)
        writer.join()
        time.sleep(.1)  # first sample after the coalescing interval
        print(f'{count} sessions {hz}Hz {seconds}s')
        for name, client in zip(('legacy', 'patch', 'paced', 'paused'), clients):
            client.poll(start)
            deadline = time.monotonic() + 5
            while len(client.text) < len(expected) and time.monotonic() < deadline:
                time.sleep(.05)
                client.poll(start)
            assert client.text == expected, (name, len(client.text), len(expected))
            metrics['clients'][name] = dict(
                polls=client.calls, wire_B=client.wire, mean_relay_us=client.us // client.calls,
                first_ms=client.first, snapshots=client.snapshots, patches=client.patches)
            print(name, 'polls', client.calls, 'wire_B', client.wire,
                  'mean_relay_us', client.us // client.calls, 'first_ms', client.first)
        before = time.perf_counter()
        rebuilt = Relay(launch, ids[0], True)
        cleanup.callback(rebuilt.close)
        metrics['reconnect_to_full_ms'] = round((time.perf_counter()-before)*1000, 1)
        print('reconnect_to_full_ms', metrics['reconnect_to_full_ms'])
        assert rebuilt.text == clients[0].text
        if stress:
            assert all(probe() for probe in stalled)
            start_finish = time.perf_counter()
            for stream in streams:
                stream.write(b'data: {"choices":[{"delta":{},"finish_reason":"stop"}]}\n\ndata: [DONE]\n\n')
                stream.flush()
            model.done.set()
            # Retain the live cursors until each client receives the durable
            # assistant node. Requests on stalled relays remain blocked.
            latencies = []
            for client in clients + [rebuilt]:
                while True:
                    client.poll()
                    snap = client.snapshot
                    if snap and snap['entries'] and snap['entries'][-1]['kind'] == 'assistant':
                        assert snap['entries'][-1]['text'] == expected
                        latencies.append(round((time.perf_counter()-start_finish)*1000, 2))
                        break
                    assert time.perf_counter()-start_finish < 10, 'missing completion'
                    time.sleep(.01)
            for j, sid in enumerate(ids):
                while True:
                    r, _, _ = rebuilt.call(dict(op='sync', id=sid, contact=True, after=0, revision=0))
                    snap = r['snapshot']
                    if next(v for v in snap['sessions'] if v['id'] == sid)['state'] == 'idle':
                        break
                    assert time.perf_counter()-start_finish < 10, sid
                    time.sleep(.01)
                reply, = [v for v in snap['entries'] if v['kind'] == 'assistant']
                assert reply['text'] == ''.join(chunk(j, i) for i in range(hz*seconds))
            assert all(probe() for probe in stalled)
            metrics.update(blocked_readers=len(stalled), completed=count,
                           completion_seen_ms=latencies, equal_after_reconnect=True)
            return metrics
        for sid in ids:
            _, _, us = clients[1].call(dict(op='stop', id=sid))
            if sid == ids[0]:
                metrics['stop_relay_us'] = us
                print('stop_relay_us', us)
        return metrics
    finally:
        model.done.set()
        cleanup.close()


@contextmanager
def disposable_profiles():
    directory = tempfile.TemporaryDirectory()
    try:
        yield directory.name
    finally:
        # Windows can keep a short-lived handle after a subprocess exits.
        deadline = time.monotonic() + 15
        while True:
            try:
                directory.cleanup()
                break
            except PermissionError:
                if os.name != 'nt' or time.monotonic() >= deadline:
                    raise
                time.sleep(.05)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('exe', type=Path)
    parser.add_argument('--output', type=Path)
    parser.add_argument('--stress', action='store_true', help='block two readers through final delivery')
    args = parser.parse_args()
    if not __debug__:
        parser.error('Run without -O to enable convergence assertions')
    exe = args.exe.resolve()
    with disposable_profiles() as tmp, ThreadingHTTPServer(('127.0.0.1', 0), Model) as server:
        server.ready = queue.Queue()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        report = dict(idle=[] if args.stress else idle(Path(tmp)), streams=[])
        cases = [(1, 20, 1), (4, 60, 2), (8, 120, 5)]
        if args.stress:
            cases.append((16, 120, 3))
        for n, rate, duration in cases:
            report['streams'].append(run(Path(tmp)/str(n), server, n, rate, duration, args.stress))
        server.shutdown()
    if args.output:
        args.output.write_text(json.dumps(report, indent=2) + '\n', encoding='utf-8')

# Modified for Nous.
