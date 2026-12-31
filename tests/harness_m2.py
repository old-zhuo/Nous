"""M2 real CLI + Host, disposable profiles and a loopback SSE provider only."""
import argparse
from contextlib import contextmanager
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import threading
import time

from context_baseline import Lab, PROMPT, check, read, disposable_profiles
from harness_m1 import inspect, Challenge


@contextmanager
def fixture(exe, server, policy=""):
    with disposable_profiles() as tmp:
        lab = server.lab = Lab(exe, Path(tmp), False, server.server_port)
        if os.name == "nt":
            lab.env["PATH"] += os.pathsep + str(Path(lab.env["SYSTEMROOT"]) / "System32/WindowsPowerShell/v1.0")
        cfg = lab.home / "config.toml"
        base = cfg.read_text(encoding="utf-8")
        lab.configure = lambda p: cfg.write_text(base + p + "\n", encoding="utf-8")
        lab.configure(policy)
        yield lab


def wait(lab, sid, predicate):
    deadline = time.monotonic() + 12
    while time.monotonic() < deadline:
        snap = json.loads(lab.cli("show", sid, "--json"))["snapshot"]
        if predicate(snap):
            return snap
        time.sleep(.025)
    raise AssertionError(("timeout", list(snap), snap.get("session", {}).get("state"),
                          [e["kind"] for e in snap["entries"]]))


def raw(lab, op, **kw):
    return json.loads(lab.cli("connect", data=(json.dumps([4, dict(op=op, **kw)]) + "\n").encode()))


def start(lab, script):
    lab.plan(script)
    return lab.cli("run", "--detach", PROMPT)


def question(lab, sid):
    return wait(lab, sid, lambda s: s.get("live", {}).get("question"))["live"]["question"]


WRITE = "write", dict(path="target", content="once")
SHELL = "shell", dict(command="echo written > sentinel")
APPROVE = "[harness]\nmode='workspace_edit'\nconfirm_changes=true"
READONLY = "[harness]\nmode='read_only'"


def policy(exe, server):
    ext = "\n[[extensions]]\nname='external'\nslot='context'\ncommand='echo written > auto'\ndescription='test'"
    with fixture(exe, server, READONLY + ext) as lab, lab.host():
        lab.relay("provider", action="title_route", value="off")
        outside = lab.cwd.parent / "private"
        outside.write_text("SECRET")
        sid = start(lab, [WRITE, SHELL, ("read", dict(path="../private")),
                          ("search", dict(query="fixture-constant")), read()])
        rows = [r for r in lab.finish(sid) if r["kind"] == "tool"]
        check([r["data"]["failed"] for r in rows] == [True, True, True, False, False],
              [r["text"][:90] for r in rows])
        check(not any((lab.cwd / f).exists() for f in ["sentinel", "target", "auto"]), "blocked side effect")
        check(inspect(lab, sid)[0]["policy_denied"] == 2, "policy accounting")
        lab.configure(APPROVE)
        lab.relay("reload")
        for choice in ("cancel", "Deny", "custom", "revoke", "Allow once"):
            sid = start(lab, [WRITE])
            node = question(lab, sid)
            grant = dict(id=sid, node=node, answers=[dict(selected=["Allow once"])])
            if choice == "cancel":
                lab.relay("stop", id=sid)
                wait(lab, sid, lambda s: not s.get("live", {}).get("question"))
            else:
                if choice == "revoke":
                    lab.configure(READONLY)
                    lab.relay("reload")
                if choice == "custom":
                    grant["answers"] = [dict(custom="Allow once")]
                elif choice == "Deny":
                    grant["answers"] = [dict(selected=["Deny"])]
                lab.relay("answer", **grant)
                lab.finish(sid)
                if choice == "revoke":
                    lab.configure(APPROVE)
                    lab.relay("reload")
            check(raw(lab, "answer", **grant)["error"], "stale approval")
            check((lab.cwd / "target").exists() == (choice == "Allow once"), choice)
        check((lab.cwd / "target").read_text() == "once", "approved output")
        lab.configure("")
        lab.relay("reload")
        sid = start(lab, [SHELL])
        lab.finish(sid)
        check((lab.cwd / "sentinel").is_file(), "positive shell control")
        check(inspect(lab, sid)[0]["observe_would_block"] == 1, "shadow")
        print("policy: read-only, escape, shell, context, approval x5, reload, stale, observe passed", flush=True)


def extensions(exe, server):
    command = "echo written > extension-result"
    tool = ("\n[[extensions]]\nname='custom_tool'\nslot='tool'\ncommand='" + command +
            "'\ndescription='test'\nschema='{\"type\":\"object\",\"properties\":{\"n\":{\"type\":\"integer\"}},\"required\":[\"n\"]}'")
    panel = "\n[[extensions]]\nname='manual'\nslot='panel'\ncommand='echo manual > manual'\ndescription='panel'"
    with fixture(exe, server, READONLY + tool + panel) as lab, lab.host():
        lab.relay("provider", action="title_route", value="off")
        view = json.loads(lab.cli("tools", "--role", "project", "--json"))
        check(not view["native_adapters_allowed"] and all(t["name"] not in
              ("write", "shell", "custom_tool") for t in view["tools"]), "read-only catalog")
        sid = start(lab, [("custom_tool", {"n": 1})])
        lab.finish(sid)
        check("Policy denied" in raw(lab, "extension", id=sid, name="manual", input="")["error"], "panel")
        check(not (lab.cwd / "manual").exists(), "panel wrote")
        lab.configure("[harness]\nconfirm_changes=true" + tool)
        lab.relay("reload")
        sid = start(lab, [("custom_tool", {"n": "invalid"})])
        lab.finish(sid)
        sid = start(lab, [("custom_tool", {"n": 1})])
        node = question(lab, sid)
        lab.configure("[harness]\nconfirm_changes=true" + tool.replace("written", "changed"))
        lab.relay("reload")
        lab.relay("answer", id=sid, node=node, answers=[dict(selected=["Allow once"])])
        lab.finish(sid)
        check(not (lab.cwd / "extension-result").exists(), "stale or invalid command")
        sid = start(lab, [("custom_tool", {"n": 1})])
        lab.relay("answer", id=sid, node=question(lab, sid), answers=[dict(selected=["Allow once"])])
        lab.finish(sid)
        check((lab.cwd / "extension-result").is_file(), "extension positive control")
        print("extensions: restricted panel, schema, changed command, fresh approval passed", flush=True)


def stopped(lab, sid):
    return wait(lab, sid, lambda s: any(x["id"] == sid and x["state"] != "running"
                                        for x in s["sessions"]))


def budgets(exe, server):
    with fixture(exe, server) as lab, lab.host():
        lab.relay("provider", action="title_route", value="off")
        for key, cap, count, calls in (("attempts", 1, 1, 1), ("model_rounds", 2, 2, 2),
                                       ("repeats", 2, 3, 2), ("tool_calls", 1, 2, 1)):
            lab.configure(f"[harness.budget]\n{key}={cap}")
            lab.relay("reload")
            sid = start(lab, [read()] * 4)
            stopped(lab, sid)
            run, = inspect(lab, sid)
            stats = run["budget"]
            check(run["status"] == "paused" and stats["stopped_by"] == key, (key, stats))
            check(len(lab.requests) == stats["attempts"] == stats["missing_usage"] == count, stats)
            check(stats["tool_calls"] == calls, stats)
        lab.configure("[harness.budget]\nattempts=1")
        lab.relay("reload")
        lab.retry_once = True
        sid = start(lab, [])
        stopped(lab, sid)
        run, = inspect(lab, sid)
        check(not lab.retry_once and not lab.requests and run["budget"]["stopped_by"] == "attempts",
              "retry exceeded allowance")
        lab.configure(APPROVE + "\n[harness.budget]\nactive_ms=1000")
        lab.relay("reload")
        sid = start(lab, [WRITE])
        node = question(lab, sid)
        time.sleep(1.15)
        lab.relay("answer", id=sid, node=node, answers=[dict(selected=["Allow once"])])
        lab.finish(sid)
        run, = inspect(lab, sid)
        check(run["budget"]["user_wait_ms"] >= 1000 and run["status"] == "completed", "approval time")
        lab.configure("[harness.budget]\nactive_ms=150")
        lab.relay("reload")
        lab.retry_once = True
        sid = start(lab, [])
        stopped(lab, sid)
        run, = inspect(lab, sid)
        check(run["budget"]["stopped_by"] == "active_ms", "active deadline")
        print("budget: attempts, rounds, repeated results, tools, 503 retry, approval wait, deadline passed", flush=True)


def recovery(exe, server):
    for disabled in [False, True]:
        with fixture(exe, server) as lab:
            lab.env["NOUS_RUN_DIAGNOSTICS"] = "0" if disabled else "1"
            with lab.host():
                lab.relay("provider", action="title_route", value="off")
                sid = start(lab, [WRITE])
                lab.finish(sid)
            target = lab.cwd / "target"
            check(target.read_text() == "once", "write did not run")
            log = lab.home / "sessions" / "v2" / (sid + ".jsonl")
            rows = log.read_bytes().splitlines(keepends=True)
            intent, receipt = [i for i, line in enumerate(rows) if "operation" in json.loads(line)]
            op = json.loads(rows[intent])["operation"]
            check(op["kind"] == "write" and op["status"] == "started", "missing intent")
            check(json.loads(rows[receipt])["event"]["append"]["nodes"][0]["kind"] == "tool", "split receipt")
            # Simulate loss of the commit delimiter after a real write. Preserve
            # the actual target, including a later change made by the operator.
            log.write_bytes(b"".join(rows[:receipt + 1]).rstrip(b"\n"))
            target.write_text("external")
            with lab.host():
                snapshot = stopped(lab, sid)
                check(snapshot["entries"][-1]["kind"] == "error", "missing interruption")
                result = json.loads(lab.cli("inspect", sid, "--json"))
                check(result["unresolved"] == [op["id"]], "missing operation")
                check(raw(lab, "jump", id=sid, node=0)["error"], "unreviewed branch")
                check(raw(lab, "resume", id=sid)["error"], "unreviewed resume")
                lab.cli("review", sid, str(op["id"]))
                check(raw(lab, "change", id=sid, field="review_operation", value=str(op["id"]))["error"],
                      "duplicate review")
                check(not json.loads(lab.cli("inspect", sid, "--json"))["unresolved"], "review failed")
            with lab.host():
                lab.plan([])
                lab.cli("send", sid, "follow-up")
                lab.finish(sid)
            check(target.read_text() == "external", "write replayed after restart")
    print("recovery: real write, torn receipt, branch and resume blocked, review, restart, diagnostics on/off passed", flush=True)


def index(exe, server):
    with fixture(exe, server) as lab:
        with lab.host():
            lab.relay("provider", action="title_route", value="off")
            sid = start(lab, [])
            lab.finish(sid)
        log = lab.home / "sessions" / "v2" / (sid + ".jsonl")
        rows = log.read_bytes().splitlines(keepends=True)
        # A long valid old record, followed by normal live turns.
        rows[1] = b" " * (4 * 1024 * 1024) + rows[1]
        log.write_bytes(b"".join(rows))
        with lab.host():
            for i in range(4):
                lab.plan([])
                lab.cli("send", sid, "short continuation")
                lab.finish(sid)
        full = json.loads(lab.cli("inspect", sid, "--json"))
        last = json.loads(lab.cli("inspect", sid, "--last", "--json"))
        check(last["runs"] == full["runs"][-1:] and last["indexed"], "last run index")
        earlier = full["runs"][-3]
        view = json.loads(lab.cli("inspect", sid, "--run", str(earlier["run_id"]), "--json"))
        check(view["indexed"] and view["runs"] == [earlier], "previous run index")
        check(last["scan_bytes"] * 10 < full["scan_bytes"], "index scan bound")
        rows = log.read_bytes().splitlines(keepends=True)
        tail = json.loads(rows[-1])
        tail["seek"]["offset"] = 7
        rows[-1] = (json.dumps(tail) + "\n").encode()
        log.write_bytes(b"".join(rows))
        fallback = json.loads(lab.cli("inspect", sid, "--last", "--json"))
        check(not fallback["indexed"] and fallback["runs"] == last["runs"], "bad hint fallback")
        print("index: valid, previous, stale hint fallback passed, full and last scan bytes",
              full["scan_bytes"], last["scan_bytes"], flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    args = parser.parse_args()
    with ThreadingHTTPServer(("127.0.0.1", 0), Challenge) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            policy(args.exe.resolve(), server)
            extensions(args.exe.resolve(), server)
            budgets(args.exe.resolve(), server)
            recovery(args.exe.resolve(), server)
            index(args.exe.resolve(), server)
        finally:
            server.shutdown()


if __name__ == "__main__":
    main()
