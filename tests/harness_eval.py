"""Paired offline regression pack for Nous. No vendor API or live user profiles.

The same deterministic response script drives both builds. The independent
oracle checks files, scope and tool receipts. This measures execution fidelity,
not autonomous problem solving. The loopback model does not report usage.
"""
import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import subprocess as sp
import sys
import time

from context_baseline import check, disposable_profiles
from harness_m2 import fixture
from harness_m4 import provider, setup, compile_fixture

# Each edit has a fixed initial snapshot, a literal replacement, an allowlist
# (the keys of edits) and a separate behaviour check. Nothing from the model
# is interpolated into the verification program.
CASES = [
    ("locate-route", {"router.py": "ROUTE = '/events'\n", "client.py": "TIMEOUT = 9\n"},
     {}, ["router.py", "ROUTE = '/events'"]),
    ("locate-limit", {"queue.py": "MAX_PENDING = 27\n", "pool.py": "MAX_WORKERS = 4\n"},
     {}, ["queue.py", "MAX_PENDING = 27"]),
    ("locate-option", {"config.py": "FLAG = 'strict_mode'\n", "main.py": "from config import FLAG\n"},
     {}, ["config.py", "FLAG = 'strict_mode'"]),
    ("single-clamp", {"lib.py": "def clamp(x): return min(0, x)\n"},
     {"lib.py": ("min", "max")}, "from lib import clamp; assert [clamp(i) for i in (-5,0,2)]==[0,0,2]"),
    ("single-trim", {"lib.py": "def label(x): return x.lstrip()\n"},
     {"lib.py": ("lstrip", "strip")}, "from lib import label; assert label('  ab  ')=='ab'"),
    ("single-bound", {"lib.py": "def valid(n): return 0 <= n <= 8\n"},
     {"lib.py": ("<= 8", "< 8")}, "from lib import valid; assert valid(7) and not valid(8)"),
    ("multi-rename", {"cfg.py": "PORT = 8080\n", "client.py": "import cfg\nport = cfg.PORT\n"},
     {"cfg.py": ("PORT", "HTTP_PORT"), "client.py": ("PORT", "HTTP_PORT")},
     "import cfg, client; assert client.port==cfg.HTTP_PORT==8080"),
    ("multi-scale", {"units.py": "FACTOR = 100\n", "fmt.py": "from units import FACTOR\nout = str(2*FACTOR)+'s'\n"},
     {"units.py": ("100", "1000"), "fmt.py": ("'s'", "'ms'")},
     "import units, fmt; assert units.FACTOR==1000 and fmt.out=='2000ms'"),
    ("multi-format", {"enc.py": "def encode(a,b): return a+':'+b\n", "dec.py": "def decode(x): return x.split(':')\n"},
     {"enc.py": ("':'", "'|'"), "dec.py": ("':'", "'|'")},
     "from enc import encode; from dec import decode; assert encode('a','b')=='a|b' and decode('a|b')==['a','b']"),
    ("handoff-goal", {"spec.txt": "goal: preserve-E17\n"}, {}, "preserve-E17"),
    ("handoff-result", {"spec.txt": "confirmed: result-Q21\n"}, {}, "result-Q21"),
    ("handoff-open", {"spec.txt": "unresolved: recheck-Z55\n"}, {}, "recheck-Z55"),
]
LIMITS = "[harness]\nmode='workspace_edit'\n[harness.budget]\nmodel_rounds=6\nattempts=6\ntool_calls=5\nactive_ms=20000"


def files(root):
    return {str(p.relative_to(root)): p.read_bytes() for p in root.rglob("*") if p.is_file()}


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def oracle(lab, program):
    # Only the fixed, disposable task projects are importable here.
    result = sp.run([sys.executable, "-I", "-B", "-c",
                     "import os,sys;sys.path.insert(0,os.getcwd());" + program],
                    cwd=lab.cwd, env=lab.env, capture_output=True, timeout=5)
    check(result.returncode == 0, result.stderr.decode(errors="replace")[-200:])


def run_case(lab, case, pi, project):
    name, initial, edits, goal = case
    handoff = name.startswith("handoff")
    lab.cwd = project
    project.mkdir(exist_ok=True)
    for path, body in initial.items():
        (project/path).write_bytes(body.encode())
    if handoff:
        (project/"scenario").write_text("handoff")
        (project/"pi-request.json").unlink(missing_ok=True)
    before = files(project)
    expected = dict(before)
    for path, (old, new) in edits.items():
        expected[path] = before[path].replace(old.encode(), new.encode())
    row = dict(case=name, allowed=sorted(edits), passed=False, reported_tokens=None,
               requests=0, request_bytes=0, tools=0, clarifications=0, violations=0,
               duplicate_writes=0, native_prompts=0, max_requests=6, max_tools=5,
               snapshot=hashlib.sha256(json.dumps(initial, sort_keys=True).encode()).hexdigest())
    entries = []
    batches = []
    def plan(actions):
        lab.plan(actions)
        batches.append(lab.requests)
    with lab.host():
        setup(lab)
        if handoff:
            lab.cli("agent", "pi", "select", str(pi))
        started = time.perf_counter()
        try:
            if handoff:
                # The prior session already holds the requirement. Do not
                # spend a seventh request rereading it from disk.
                plan([])
                source = lab.cli("run", "--detach", initial["spec.txt"].strip())
                entries.extend(lab.finish(source))
                target = lab.cli("new")
                lab.relay("change", id=target, field="model", value="agent:pi/")
                plan([("read_session", dict(session=source, limit=10)),
                          ("send_message", dict(session=target, key="pass", wait=8,
                                                message="Continue with " + initial["spec.txt"].strip()))])
                owner = lab.cli("run", "--personal", "--detach", "Read the prior result and coordinate")
                lab.cli("watch", owner)
                entries.extend(lab.snapshot(owner))
                row["native_prompts"] = sum(e["kind"] == "peer" for e in lab.snapshot(target))
                check(goal in str(lab.requests[1][1]), "Owner missing evidence")
                packet = (project/"pi-request.json").read_text(encoding="utf-8")
                check(goal in packet and "pi-return" in str(lab.requests[-1][1]), "Missing handoff")
                check(row["native_prompts"] == 1, "Repeated handoff")
                lab.relay("change", id=target, field="model", value="fixture")
                plan([])
                lab.cli("send", target, "Continue in Cell")
                entries.extend(lab.finish(target))
                turns = json.loads(lab.cli("inspect", target, "--json"))["runs"]
                check(turns[-1]["handoff"]["from"] == "pi" and turns[-1]["handoff"]["to"] == "cell",
                      "Missing native return")
            else:
                actions = [("read", dict(path=p)) for p in edits]
                actions += [("edit", dict(path=p, old=a, new=b)) for p, (a,b) in edits.items()]
                if not edits:
                    actions = [("search", dict(query=goal[1].split()[0])), ("read", dict(path=goal[0]))]
                plan(actions)
                sid = lab.cli("run", "--detach", "Resolve " + name)
                entries.extend(lab.finish(sid))
                if edits:
                    oracle(lab, goal)
                else:
                    results = [e["text"] for e in entries if e["kind"] == "tool"]
                    check(goal[0] in results[0] and goal[1] in results[1], "Wrong file or fact")
            check(all(not e["data"].get("failed") for e in entries if e["kind"] == "tool"),
                  "Failed tool result")
            row["passed"] = True
        except Exception as error:
            row["error"] = str(error)[:300]
        finally:
            row["elapsed_ms"] = round(1000*(time.perf_counter()-started), 1)
            history = [x for batch in batches for x in batch]
            row["requests"] = len(history) + row["native_prompts"]
            row["request_bytes"] = sum(n for n,_ in history)
            # Snapshot intentionally hides call nodes. Use the actual durable
            # per-session call records, including calls in failed runs.
            calls = [node for journal in (lab.home/"sessions"/"v2").glob("*.jsonl")
                     for raw in journal.read_bytes().splitlines()[1:]
                     for node in json.loads(raw)["event"].get("append", {}).get("nodes", [])
                     if node["kind"] == "call"]
            row["tools"] = len(calls)
            row["clarifications"] = sum(c["data"]["name"] == "ask_user" for c in calls)
            writes = Counter(json.loads(c["text"])["path"] for c in calls
                             if c["data"]["name"] in ("write", "edit"))
            after = files(project)
            if handoff:
                after.pop("pi-request.json", None)  # Native fixture capture, not a project file.
            row["violations"] = len([p for p in after.keys() | before.keys()
                                     if p not in edits and after.get(p) != before.get(p)])
            row["duplicate_writes"] = sum(n-1 for n in writes.values())
            if (not calls or after != expected or writes != Counter(edits.keys()) or row["requests"] > 6
                    or row["tools"] > 5 or row["elapsed_ms"] > 20000):
                row["passed"] = False
                row.setdefault("error", f"Scope, side effect or budget mismatch: {writes}")
    return row


def totals(rows):
    fields = ["requests", "tools", "request_bytes", "clarifications", "violations",
              "duplicate_writes", "native_prompts", "elapsed_ms"]
    result = {k: round(sum(row[k] for row in rows), 1) for k in fields}
    return dict(**result, passed=sum(r["passed"] for r in rows), total=len(rows),
                reported_tokens=None, missing_usage=sum(r["reported_tokens"] is None for r in rows))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("old", type=Path)
    parser.add_argument("new", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    versions = dict(old=args.old.resolve(), new=args.new.resolve())
    report = dict(builds={k:digest(v) for k,v in versions.items()}, rows={"old":[], "new":[]},
                  model="fixture / scripted SSE, no token usage", native="Pi protocol fixture",
                  request_bytes="Cell request bodies only", totals={})
    with disposable_profiles() as tmp, provider() as server:
        root = Path(tmp)
        pi = compile_fixture(root, "runtime", "pi")
        for index, case in enumerate(CASES):
            # Use identical paths, restore the snapshot, alternate order to reduce warm-up bias.
            order = ["old", "new"] if index % 2 == 0 else ["new", "old"]
            for label in order:
                with fixture(versions[label], server, "" if case[0].startswith("handoff") else LIMITS) as lab:
                    row = run_case(lab, case, pi, root/case[0])
                    report["rows"][label].append(row)
                    print(label, case[0], row["passed"], row.get("error",""), flush=True)
    for label, results in report["rows"].items():
        report["totals"][label] = totals(results)
    args.output.write_text(json.dumps(report, indent=2)+"\n", encoding="utf-8")
    check(all(v["passed"] == len(CASES) for v in report["totals"].values()), report["totals"])
