"""Concurrent R05 regression on the real CLI/Host and an isolated loopback provider."""
import argparse
from contextlib import ExitStack
from http.server import ThreadingHTTPServer
import json
from pathlib import Path
import threading
import time

from context_baseline import Provider, check
from harness_m2 import fixture, inspect, question, raw, stopped, wait


def tool(i, name, **args):
    return dict(index=i, id=f"fixture-{name}-{i}", function=dict(name=name, arguments=json.dumps(args)))


class Concurrent(Provider):
    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        lab = self.server.lab
        parent = any(t["function"]["name"] == "spawn_agent" for t in body["tools"])
        with lab.lock:
            role = "parent" if parent else "child"
            lab.counts[role] += 1
            n = lab.counts[role]
        delta = dict(content="fixture-finished")
        if parent and n == 1:
            delta = dict(tool_calls=[tool(i, "spawn_agent", role="explorer", task=f"inspect {i}")
                                     for i in range(len(lab.gates))])
        elif parent and n == 2:
            if lab.scenario in ("approval", "allow", "more"):
                delta = dict(tool_calls=[tool(0, "write", path="not-approved", content="blocked")])
            elif lab.scenario == "control":
                lab.gates[0].wait(timeout=10)
            else:
                delta = dict(tool_calls=[tool(0, "ask_user", questions=[dict(question="Continue?")])])
        elif parent and n == 3 and lab.scenario == "more":
            delta = dict(tool_calls=[tool(0, "read", path="fixture.txt")])
        elif not parent and n <= len(lab.gates):
            lab.started[n-1].set()
            lab.gates[n-1].wait(timeout=10)
            if lab.scenario in ("control", "question", "approval", "disabled"):
                delta = dict(tool_calls=[tool(0, "read", path="fixture.txt")])
        elif not parent:
            lab.extra.set()
        reason = "tool_calls" if "tool_calls" in delta else "stop"
        event = dict(choices=[dict(delta=delta, finish_reason=reason)],
                     usage=dict(prompt_tokens=8, completion_tokens=2, total_tokens=10))
        if lab.scenario == "missing":
            event.pop("usage")
        data = ("data: " + json.dumps(event) + "\n\ndata: [DONE]\n\n").encode()
        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except OSError:
            pass  # The Host cancels outstanding HTTP requests at the deadline.


def prepare(lab, name):
    lab.lock = threading.Lock()
    lab.scenario = name
    lab.counts = dict(parent=0, child=0)
    lab.gates = [threading.Event() for _ in range(2 if name in ("drain", "siblings") else 1)]
    lab.started = [threading.Event() for _ in lab.gates]
    lab.extra = threading.Event()
    lab.relay("provider", action="title_route", value="off")
    return lab.cli("run", "--detach", "Isolated concurrency fixture")


def tokens(exe, server, name):
    policy = ("[harness]\nmode='workspace_edit'\nconfirm_changes=true\n"
              "[harness.budget]\nreported_tokens=36\nattempts=8")
    with fixture(exe, server, policy) as lab, lab.host():
        sid = prepare(lab, name)
        try:
            check(lab.started[0].wait(5), "missing child")
            node = question(lab, sid)
            pending = inspect(lab, sid)[0]["budget"]["token_status"]
            check(pending["pending_attempts"] == 1 and pending["remaining_tokens"] is None, pending)
            lab.gates[0].set()
            wait(lab, sid, lambda s: any(j["state"] == "completed" for j in s["subagents"]))
            ready = inspect(lab, sid)[0]["budget"]
            status = ready["token_status"]
            check(ready["activity"]["parent_waiting"] and not ready["activity"]["running_children"], ready)
            if name != "missing":
                check(status["level"] == "near_limit" and status["remaining_tokens"] == 6, status)
                answer = dict(selected=["Allow once"])
            else:
                check(status["remaining_tokens"] is None and status["level"] == "incomplete", status)
                answer = dict(custom="ok")
            lab.relay("answer", id=sid, node=node, answers=[answer])
            snap = stopped(lab, sid)
            notices = [e for e in snap["entries"] if (e.get("data") or {}).get("token_budget")]
            run, = inspect(lab, sid)
            stats = run["budget"]
            if name != "missing":
                check((lab.cwd / "not-approved").read_text() == "blocked", "lost valid approval")
                check(len(notices) == 2 and "30/36" in notices[0]["text"] and "40/36" in notices[1]["text"],
                      [e["text"] for e in notices])
                check(stats["token_status"]["over_by"] == 4 and stats["token_status"]["remaining_tokens"] == 0, stats)
                check(stats["reported_tokens"] == 40 and stats["attempts"] == 4, stats)
                if name == "more":
                    check(run["status"] == "paused" and stats["stopped_by"] == "reported_tokens", stats)
                else:
                    # A final answer can exceed the threshold without requiring
                    # a new request. Never discard it or fabricate a paused queue.
                    check(run["status"] == "completed" and stats["stopped_by"] is None, stats)
            else:
                check(len(notices) == 1 and "Token balance unknown" in notices[0]["text"], "missing usage notice")
                check(stats["token_status"]["remaining_tokens"] is None and not stats["token_status"]["usage_complete"], stats)
                check(run["status"] == "completed" and stats["missing_usage"] == stats["attempts"], stats)
            print(json.dumps(dict(case=name, status=run["status"], requests=lab.counts, notices=len(notices),
                                  pending=pending, settled=status, final=stats["token_status"])), flush=True)
        finally:
            lab.gates[0].set()


def scenario(exe, server, name):
    limit = 1500
    policy = "[harness]\nmode='workspace_edit'\nconfirm_changes=true\n[harness.budget]\n"
    policy += f"active_ms={limit}\nattempts=10"
    with fixture(exe, server, policy) as lab, ExitStack() as stack:
        if name == "disabled":
            lab.env["NOUS_RUN_DIAGNOSTICS"] = "0"
        stack.enter_context(lab.host())
        sid = prepare(lab, name)
        try:
            for ready in lab.started:
                check(ready.wait(5), "child request missing")
            node = None if name == "control" else question(lab, sid)
            if name in ("drain", "siblings"):
                lab.gates[0].set()
                def finished(s):
                    return sum(j["state"] == "completed" for j in s["subagents"])
                wait(lab, sid, lambda s: finished(s) == 1)
                time.sleep(.18)
                if name == "drain":
                    lab.gates[1].set()
                    wait(lab, sid, lambda s: finished(s) == 2)
                    time.sleep(1.75)
                    lab.relay("answer", id=sid, node=node, answers=[dict(custom="ok")])
            if name == "stop":
                lab.relay("stop", id=sid)
            elif name != "drain":
                lab.cli("send", sid, "queued for later")
                time.sleep(1.95)
            for gate in lab.gates:
                gate.set()
            check(not lab.extra.wait(.18), f"{name}: child sent an extra request after the deadline")
            snapshot = stopped(lab, sid)
            check(not (lab.cwd / "not-approved").exists(), "approval executed after cancellation")
            if node is not None:
                check(raw(lab, "answer", id=sid, node=node, answers=[dict(custom="late")])["error"],
                      "expired approval accepted")
                if name != "drain":
                    reply, = [e for e in snapshot["entries"] if e["kind"] == "tool"
                              and (e.get("data") or {}).get("cancelled")]
                    if name == "stop":
                        check(reply["text"] == "Cancelled by user", "missing stop reason")
                    else:
                        check(reply["data"].get("stopped_by") == "active_ms"
                              and "by user" not in reply["text"], "wrong timeout reason")
            if name == "disabled":
                journal = lab.home / "sessions" / "v2" / (sid + ".jsonl")
                check(not any("run" in json.loads(row) for row in journal.read_bytes().splitlines()),
                      "diagnostics persisted while disabled")
                run, = inspect(lab, sid)
                check(run["status"] == "unknown" and run.get("budget") is None, "invented diagnostics")
                check(len(snapshot["queue"]) == 1 and lab.counts["child"] == 1, "limit bypass")
                print(json.dumps(dict(case=name, diagnostics=False, requests=lab.counts,
                                      queued=1, stopped_by=reply["data"]["stopped_by"])), flush=True)
                return
            run, = inspect(lab, sid)
            stats = run["budget"]
            if name == "stop":
                check(run["reason"] == "stopped_by_user" and stats["stopped_by"] is None, stats)
            elif name == "drain":
                check(run["status"] == "completed" and stats["active_ms"] < limit, stats)
                check(stats["activity"]["paused_ms"] >= 1600, stats)
                check(stats["activity"]["overlap_ms"] >= 150, stats)
            else:
                check(run["status"] == "paused" and stats["stopped_by"] == "active_ms", stats)
                check(stats["active_ms"] >= limit and len(snapshot["queue"]) == 1, stats)
                check(lab.counts["child"] == len(lab.gates), lab.counts)
                if name != "control":
                    check(stats["activity"]["overlap_ms"] > 0, stats)
            a = stats["activity"]
            check(a["running_children"] == 0 and a["peak_children"] == len(lab.gates), stats)
            check(abs(a["elapsed_ms"] - stats["active_ms"] - a["paused_ms"]) <= 1, stats)
            check(abs(stats["user_wait_ms"] - a["overlap_ms"] - a["paused_ms"]) <= 1, stats)
            print(json.dumps(dict(case=name, status=run["status"], requests=lab.counts,
                                  active_ms=stats["active_ms"], user_wait_ms=stats["user_wait_ms"],
                                  activity=a, stopped_by=stats["stopped_by"])), flush=True)
        finally:
            for gate in lab.gates:
                gate.set()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    cases = ["question", "approval", "control", "siblings", "drain", "stop", "disabled",
             "allow", "more", "missing"]
    parser.add_argument("--case", choices=cases)
    args = parser.parse_args()
    with ThreadingHTTPServer(("127.0.0.1", 0), Concurrent) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            for name in ([args.case] if args.case else cases):
                test = tokens if name in ("allow", "more", "missing") else scenario
                test(args.exe.resolve(), server, name)
        finally:
            server.shutdown()
