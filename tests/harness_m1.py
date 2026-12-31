"""Offline M1 verification. Real CLI, private profiles and a local SSE provider."""
import argparse
from io import BytesIO
import json
import os
from pathlib import Path
import subprocess as sp
import threading
import uuid

from context_baseline import (
    FLAGS, HTTPServer, Lab, PROMPT, Provider, REFERENCE, VERSIONS, check, disposable_profiles,
    history, read, verify_paths, verify_reads, verify_recovery,
)


class Challenge(Provider):
    def do_POST(self):
        lab = self.server.lab
        raw = self.rfile.read(int(self.headers["Content-Length"]))
        payload = json.loads(raw)
        lab.last_messages = payload["messages"]
        lab.defs = [t["function"]["name"] for t in payload.get("tools", [])]
        if getattr(lab, "retry_once", False):
            lab.retry_once = False
            lab.retry_size = len(raw)
            self.send_response(503)
            self.send_header("Retry-After", "1")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        versions = getattr(lab, "versions", [])
        step = len(lab.requests)
        if versions and step in (0, 2, 4):
            lab.fixture.write_text(versions[step // 2], encoding="utf-8")
        if versions and step == len(lab.script):
            # This responder knows only how to extract the last transmitted
            # value. A stale or missing body produces the wrong final answer.
            results = [m["content"] for m in payload["messages"] if m["role"] == "tool"]
            lab.requests.append((len(raw), results))
            bodies = [t for t in results if t.startswith("version=")]
            value = bodies[-1].splitlines()[0] if bodies else "missing"
            event = dict(choices=[dict(delta=dict(content=value), finish_reason="stop")])
            body = ("data: " + json.dumps(event) + "\n\ndata: [DONE]\n\n").encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        self.rfile = BytesIO(raw)
        super().do_POST()


def inspect(lab, sid, *args):
    text = lab.cli("inspect", sid, "--json", *args)
    for secret in ("fixture", "Inspect ", "version=", "SECRET", "127.0.0.1", str(lab.cwd), sid):
        check(secret not in text, "inspect included sensitive text")
    return json.loads(text)["runs"]


def prepare(server, exe, tmp):
    lab = server.lab = Lab(exe, Path(tmp), False, server.server_port)
    lab.env["NOUS_PROJECT_EVIDENCE"] = "1"
    return lab


def compare(server, exe, changed):
    with disposable_profiles() as tmp:
        lab = prepare(server, exe, tmp)
        result = []
        for enabled in (False, True):
            lab.env["NOUS_PROJECT_EVIDENCE"] = str(int(enabled))
            with lab.host():
                lab.relay("provider", action="title_route", value="off")
                lab.fixture.write_bytes(VERSIONS["x"].encode())
                lab.plan([read()] * 10, 6 if changed else None)
                sid = lab.cli("run", "--detach", PROMPT)
                original = lab.finish(sid)
                trace = verify_reads(lab, history(original), enabled, changed)
                check(lab.defs.count("read_evidence") == int(enabled), "advertisement")
                run, = inspect(lab, sid, "--last")
                check(run["run_id"] == 1 and run["reason"] == "completed", "run identity")
                check((run["attempts"], run["retries"], run["tool_results"]) == (11, 0, 10), "counters")
                check(run["tool_calls"] == run["tool_results"], "unpaired tool calls")
                check(run["request_bytes"] == sum(t["request_bytes"] for t in trace), "byte count")
                for req, item in zip(run["requests"], trace):
                    check(req["request_bytes"] == item["request_bytes"], "wire size")
                    check(req["reported_input"] is None and req["reported_output"] is None, "fabricated usage")
                result.append(dict(enabled=enabled, total_bytes=run["request_bytes"], trace=trace))
                if enabled and not changed:
                    branch = verify_paths(lab, sid, original, True)
        if not changed:
            lab.plan([])
            with lab.host():
                verify_recovery(lab, sid, original, branch, True, project=True)
                runs = inspect(lab, sid)
                check(len(runs) == 3 and len({r["run_id"] for r in runs}) == 3, "branch identity")
                check(inspect(lab, sid, "--run", "1") == runs[:1], "specific run")
                # A read_evidence result cannot itself be re-read as an original.
                node = history(lab.snapshot(sid))[-1][0]
                lab.plan([("read_evidence", {"node": node})])
                lab.cli("send", sid, "Check an unsupported type.")
                lab.finish(sid)
                check("successful text read" in lab.requests[-1][1][-1], "wrong result type accepted")
                lab.plan([])
                lab.cli("compact", sid)
                lab.finish(sid)
                check(not lab.defs and not REFERENCE.search(str(lab.last_messages)),
                      "tool-free summary contains a non-resolvable reference")
                lab.plan([read(), read()])
                lab.cli("send", sid, "Recheck after compaction.")
                lab.finish(sid)
                text = lab.requests[-1][1]
                check(len(text) == 2 and VERSIONS["y"] in text[0] and REFERENCE.search(text[1]),
                      "post-summary original missing")
            lab.env["NOUS_PROJECT_EVIDENCE"] = "0"
            with lab.host():
                lab.plan([read()])
                lab.cli("send", sid, "Turn off references.")
                lab.finish(sid)
                check("read_evidence" not in lab.defs, "disabled tool still visible")
                check(all(VERSIONS["y"] in r for r in lab.requests[-1][1]), "rollback lost originals")
        return dict(changed=changed, cases=result)


def second_change_and_retry(server, exe):
    with disposable_profiles() as tmp:
        lab = prepare(server, exe, tmp)
        lab.versions = ["version=" + uuid.uuid4().hex + "\n" + "v" * 4096 for _ in range(3)]
        lab.retry_once = True
        with lab.host():
            lab.relay("provider", action="title_route", value="off")
            lab.plan([read()] * 6)
            sid = lab.cli("run", "--detach", "Report the version after two rewrites.")
            lab.cli("watch", sid)
            entries = lab.snapshot(sid)
            check(entries[-1]["text"] == lab.versions[-1].splitlines()[0], "wrong second rewrite")
            check(len(history(entries)) == 6 and len(lab.requests) == 7, "retry caused extra effect")
            last = lab.requests[-1][1]
            check(len(last) == 6 and all(REFERENCE.search(t) for t in last[1::2]), "expected three references")
            check(all(x in y for x, y in zip(lab.versions, last[::2])), "expected three distinct bodies")
            run, = inspect(lab, sid)
            check((run["attempts"],run["retries"],run["tool_results"]) == (8,1,6), "retry metrics")
            check(run["tool_calls"] == 6, "extra tool call")
            check(run["request_bytes"] == lab.retry_size + sum(n for n,_ in lab.requests), "lost retry bytes")
            check(run["requests"][1]["retry"] and not run["requests"][0]["retry"], "retry label")
            return dict(exact=True, attempts=8, retries=1, reads=6, versions=3, references=3)


def collision(server, exe):
    with disposable_profiles() as tmp:
        lab = prepare(server, exe, tmp)
        if os.name == "nt":
            # The isolated PATH normally contains only System32.
            lab.env["PATH"] += os.pathsep + str(Path(lab.env["SYSTEMROOT"]) / "System32/WindowsPowerShell/v1.0")
        with (lab.home / "config.toml").open("a", encoding="utf-8") as config:
            config.write("\n[[extensions]]\nname='read_evidence'\nslot='tool'\n"
                         "description='local fixture'\ncommand='echo fixture-extension'\n")
        with lab.host():
            lab.relay("provider", action="title_route", value="off")
            lab.plan([read(), read(), ("read_evidence", {"node": 4})])
            sid = lab.cli("run", "--detach", PROMPT)
            lab.finish(sid)
            results = lab.requests[-1][1]
            check(lab.defs.count("read_evidence") == 1 and "fixture-extension" in results[-1], "collision")
            check(all(VERSIONS["x"] in t for t in results[:2]), "projected without reader")


def compatibility(server, exe, old):
    with disposable_profiles() as tmp:
        lab = prepare(server, old or exe, tmp)
        lab.env.update(NOUS_RUN_DIAGNOSTICS="0", NOUS_PROJECT_EVIDENCE="0")
        with lab.host():
            lab.relay("provider", action="title_route", value="off")
            lab.plan([read()])
            sid = lab.cli("run", "--detach", PROMPT)
            original = lab.finish(sid)
        lab.exe = exe
        journal = lab.home / "sessions" / "v2" / (sid + ".jsonl")
        check(not any("run" in json.loads(row) for row in journal.read_bytes().splitlines()), "disabled marks")
        check(inspect(lab, sid)[0]["status"] == "unknown", "guessed legacy status")
        with lab.host():
            check(lab.snapshot(sid) == original, "old log changed")
            lab.plan([read(), read()])
            lab.cli("send", sid, "SECRET disabled")
            lab.finish(sid)
            check(len(lab.requests[-1][1]) == 3, "disabled semantic mismatch")
        check(not any("run" in json.loads(row) for row in journal.read_bytes().splitlines()), "toggle ignored")
        lab.env.update(NOUS_RUN_DIAGNOSTICS="1", NOUS_PROJECT_EVIDENCE="1")
        with lab.host():
            lab.plan([read()])
            lab.cli("send", sid, "SECRET enabled")
            new = lab.finish(sid)
        run, = inspect(lab, sid, "--last")
        check(run["reason"] == "completed", "missing new diagnostic")
        if old:
            lab.exe = old
            with lab.host():
                check(lab.snapshot(sid) == new, "old binary can't read new log")
        lab.exe = exe
        with journal.open("ab") as f:
            f.write(b'{"unfinished":"SECRET')
        before = journal.read_bytes()
        check(json.loads(lab.cli("inspect", sid, "--json"))["incomplete_tail"], "incomplete tail")
        check(journal.read_bytes() == before and not any(journal.parent.glob("*.tail-*")), "inspect wrote to log")
        for args in [("-H", "remote", "inspect", sid), ("inspect", "../invalid"), ("inspect", sid, "--run", "0")]:
            r = sp.run([exe, *args], env=lab.env, capture_output=True, creationflags=FLAGS, timeout=10)
            check(r.returncode != 0, "invalid inspect accepted")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--old", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    exe = args.exe.resolve()
    with HTTPServer(("127.0.0.1", 0), Challenge) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            rows = []
            for changed in (False, True):
                row = compare(server, exe, changed)
                rows.append(row)
                print("changed" if changed else "constant", [c["total_bytes"] for c in row["cases"]], flush=True)
            retry = second_change_and_retry(server, exe)
            print("second rewrite and retry", retry, flush=True)
            collision(server, exe)
            compatibility(server, exe, args.old.resolve() if args.old else None)
            print("collision, rollback, privacy, read-only inspection and compatibility passed", flush=True)
        finally:
            server.shutdown()
            thread.join()
    if args.output:
        args.output.write_text(json.dumps(dict(project=rows, retry=retry, old_binary=bool(args.old)),
                                          indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
