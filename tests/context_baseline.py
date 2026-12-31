"""M0 regression for the real Nous Host, using only a local scripted SSE provider."""
import argparse
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import re
import socket
import subprocess as sp
import threading
import time

from sync_relay import disposable_profiles, fixture_env


PRIMARY = "112233445566778899aabbccddeeff00"
PROMPT = "Inspect fixture.txt for a local deterministic test."
VERSIONS = {k: "fixture-constant" + k * 4080 for k in "xy"}
REFERENCE = re.compile(r"Identical to tool result #(\d+); read_evidence node=(\d+)")
FLAGS = sp.CREATE_NO_WINDOW if os.name == "nt" else 0


def check(ok, detail):
    if not ok:
        raise AssertionError(detail)


def read():
    return "read", {"path": "fixture.txt"}


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        payload = self.rfile.read(int(self.headers["Content-Length"]))
        lab = self.server.lab
        messages = json.loads(payload)["messages"]
        results = [m["content"] for m in messages if m["role"] == "tool"]
        lab.requests.append((len(payload), results))
        turn = len(lab.requests)
        if turn == lab.rewrite_at:
            lab.fixture.write_bytes(VERSIONS["y"].encode())
        if turn <= len(lab.script):
            name, args = lab.script[turn - 1]
            lab.call_id += 1
            call = dict(index=0, id=f"read{lab.call_id}",
                        function=dict(name=name, arguments=json.dumps(args)))
            delta, reason = dict(tool_calls=[call]), "tool_calls"
        else:
            delta, reason = dict(content="fixture-finished"), "stop"
        event = dict(choices=[dict(delta=delta, finish_reason=reason)])
        raw = ("data: " + json.dumps(event) + "\r\n\r\ndata: [DONE]\n\n").encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def listening(home):
    # Do not use a CLI readiness probe. It can auto-start a second Host on restart.
    try:
        if os.name == "nt":
            key = (home / "pipe").read_text().strip()
            with open(r"\\.\pipe\nous-" + key, "r+b", buffering=0):
                return True
        with socket.socket(socket.AF_UNIX) as stream:
            stream.settimeout(0.2)
            stream.connect(str(home / "nous.sock"))
            return True
    except OSError:
        return False


class Lab:
    def __init__(self, exe, root, personal, port):
        self.exe = exe
        self.cwd = root / "project"
        self.home = root / "profile"
        self.cwd.mkdir(mode=0o700)
        self.home.mkdir(mode=0o700)
        self.env = fixture_env(self.home, root)
        (self.home / "config.toml").write_text(
            f"[[models]]\nname='fixture'\nid='fixture'\nurl='http://127.0.0.1:{port}/chat'\n",
            encoding="utf-8")
        target = self.cwd
        if personal:
            (self.home / "personal-identity.json").write_text(json.dumps(
                dict(schema=1, phase="reserved", main_id=PRIMARY)), encoding="utf-8")
            target = self.home / "personal" / "workspace"
            target.mkdir(parents=True)
        self.fixture = target / "fixture.txt"
        self.fixture.write_bytes(VERSIONS["x"].encode())
        self.call_id = 0
        self.plan([])

    def plan(self, script, rewrite_at=None):
        self.script, self.rewrite_at, self.requests = script, rewrite_at, []

    def cli(self, *args, data=b""):
        result = sp.run([self.exe, *args], cwd=self.cwd, env=self.env, input=data,
                        capture_output=True, creationflags=FLAGS, timeout=45)
        check(result.returncode == 0, (args[0], result.stderr.decode(errors="replace")[:500]))
        return result.stdout.decode("utf-8").strip()

    def relay(self, op, **params):
        data = (json.dumps([4, dict(op=op, **params)]) + "\n").encode()
        reply = json.loads(self.cli("connect", data=data))
        check(not reply["error"], (op, reply["error"]))
        return reply

    @contextmanager
    def host(self):
        proc = sp.Popen([self.exe, "serve"], cwd=self.cwd, env=self.env,
                        stdin=sp.DEVNULL, stdout=sp.DEVNULL, creationflags=FLAGS)
        try:
            deadline = time.monotonic() + 45
            while not listening(self.home):
                check(proc.poll() is None and time.monotonic() < deadline, "Host startup")
                time.sleep(.02)
            yield
            check(proc.poll() is None, "Host exited early")
            self.cli("shutdown")
            check(proc.wait(timeout=10) == 0, "Host shutdown")
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=10)

    def finish(self, sid):
        output = self.cli("watch", sid)
        check("fixture-finished" in output, "Missing final answer")
        check(len(self.requests) == len(self.script) + 1, ("request count", len(self.requests)))
        return self.snapshot(sid)

    def snapshot(self, sid):
        return json.loads(self.cli("show", sid, "--json"))["snapshot"]["entries"]


def history(entries):
    return [(e["id"], e["text"]) for e in entries if e["kind"] == "tool"]


def verify_reads(lab, rows, references, change):
    versions = ["x"] * 5 + ["y" if change else "x"] * 5
    check(len(rows) == len(versions), "Expected ten persisted results")
    expected, first, trace = [], {}, []
    for i, (size, results) in enumerate(lab.requests):
        check(len(results) == i, ("tool count", i, len(results)))
        for text, item in zip(results, expected):
            if isinstance(item, str):
                check(VERSIONS[item] in text, ("missing file version", item, i))
            else:
                ref = REFERENCE.search(text)
                check(ref and tuple(map(int, ref.groups())) == item and "fixture-constant" not in text,
                      ("invalid evidence reference", i, item))
        trace.append(dict(request_bytes=size, x=sum(VERSIONS["x"] in t for t in results),
                          y=sum(VERSIONS["y"] in t for t in results),
                          references=sum(bool(REFERENCE.search(t)) for t in results)))
        if i < len(rows):
            node, original = rows[i]
            version = versions[i]
            check(VERSIONS[version] in original, ("stored version", i + 1))
            if references and version in first:
                expected.append((first[version], node))
            else:
                first[version] = node
                expected.append(version)
    return trace


def verify_paths(lab, sid, original, references):
    # Branch from the root, change the file, then recover both paths after restart.
    old = history(original)
    tool = ("read_evidence", {"node": old[-1][0]})
    lab.fixture.write_bytes(VERSIONS["y"].encode())
    lab.plan([read(), tool] if references else [read()])
    lab.cli("branch", sid, "0", "Inspect the other branch.")
    branch = lab.finish(sid)
    check(not lab.requests[0][1], "Other branch inherited tool results")
    results = lab.requests[-1][1]
    check(VERSIONS["y"] in results[0] and all(VERSIONS["x"] not in t for t in results),
          "Wrong branch content")
    if references:
        check("No evidence on this path" in results[-1], "Sibling evidence was not rejected")
    return branch


def verify_recovery(lab, sid, original, branch, references, *, project=False):
    check(lab.snapshot(sid) == branch, "Restart changed the active branch")
    lab.cli("jump", sid, str(original[-1]["id"]))
    check(lab.snapshot(sid) == original, "Previous path changed during replay")
    check(lab.fixture.read_bytes() == VERSIONS["y"].encode(), "Jump rewrote the workspace")
    check(not lab.requests, "History replay caused another model call")
    tool = ("read_evidence", {"node": history(original)[-1][0]})
    lab.plan([tool] if references else [read()])
    lab.cli("send", sid, "Check the restored branch.")
    lab.finish(sid)
    first = lab.requests[0][1]
    check(len(first) == 10 and all(VERSIONS["y"] not in t for t in first),
          "Sibling data leaked into the restored request")
    last = lab.requests[-1][1][-1]
    if references:
        check(VERSIONS["x"] in last, "Cannot retrieve original evidence after restart")
        if project:
            return
        lab.relay("continuity", id=sid, action="reset")
        lab.plan([tool])
        lab.cli("send", sid, "Check the reset boundary.")
        lab.finish(sid)
        check(not lab.requests[0][1], "Reset retained old tool results")
        error = lab.requests[-1][1][-1]
        check("Evidence predates reset" in error or "No evidence on this path" in error,
              "Reset did not reject earlier evidence")
    else:
        check(VERSIONS["y"] in last, "Fresh read returned historical evidence")


def scenario(exe, server, personal, change):
    with disposable_profiles() as tmp:
        lab = server.lab = Lab(exe, Path(tmp), personal, server.server_port)
        with lab.host():
            lab.relay("provider", action="title_route", value="off")
            lab.plan([read()] * 10, 6 if change else None)
            flags = ["--personal"] if personal else []
            sid = lab.cli("run", "--detach", *flags, PROMPT)
            check(not personal or sid == PRIMARY, "Wrong personal identity")
            original = lab.finish(sid)
            trace = verify_reads(lab, history(original), personal, change)
            if not change:
                branch = verify_paths(lab, sid, original, personal)
        if not change:
            lab.plan([])
            with lab.host():
                verify_recovery(lab, sid, original, branch, personal)
        return dict(session="primary" if personal else "project", changed=change,
                    trace=trace, growth_bytes=trace[-1]["request_bytes"] - trace[0]["request_bytes"],
                    branch_restart_checked=not change, reset_checked=personal and not change)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    rows = []
    with HTTPServer(("127.0.0.1", 0), Provider) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            for change in (False, True):
                for personal in (False, True):
                    row = scenario(args.exe.resolve(), server, personal, change)
                    print(row["session"], "changed" if change else "constant",
                          row["trace"][0]["request_bytes"], "->", row["trace"][-1], flush=True)
                    rows.append(row)
        finally:
            server.shutdown()
            thread.join()
    if args.output:
        args.output.write_text(json.dumps(rows, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
