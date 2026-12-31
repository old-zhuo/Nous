"""Offline M4 fault and upgrade exercises. Requires rustc, no credentials."""
import argparse
from contextlib import ExitStack, contextmanager
from http.server import ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess as sp
import threading
import time

from context_baseline import Provider, disposable_profiles, check
from harness_m2 import fixture, raw, wait


@contextmanager
def provider():
    with ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            yield server
        finally:
            server.shutdown()


def compile_fixture(root, name, output):
    binary = root / (output + (".exe" if os.name == "nt" else ""))
    sp.run(["rustc", Path(__file__).parent / "fixtures" / (name + ".rs"),
            "--edition=2024", "-o", binary], check=True)
    return binary


def setup(lab):
    lab.relay("provider", action="title_route", value="off")


def tasks(lab, sid):
    return json.loads(lab.cli("tasks", sid))


def wake_count(lab, sid):
    return sum(e["kind"] == "wake" for e in lab.snapshot(sid))


def lost_ack(exe, openssh=False):
    remote = "[[hosts]]\nname='remote'\nssh='nous-fixture.invalid'\nbinary='nous'\n"
    with (disposable_profiles() as tmp, provider() as a, provider() as b,
          fixture(exe, a, remote) as source, fixture(exe, b) as dest, ExitStack() as stack):
        root = Path(tmp)
        bridge = compile_fixture(root, "ssh_relay", "bridge" if openssh else "ssh")
        source.env.update(NOUS_TEST_RELAY=tmp, NOUS_TEST_EXE=str(exe), NOUS_TEST_DEST=str(dest.home))
        if openssh:
            from ssh_fault_server import loopback
            config, path = stack.enter_context(loopback(root, bridge, source.env))
            source.configure(remote+f"ssh_config='{config.as_posix()}'\n")
            source.env["PATH"] = path
            if os.name == "nt":
                source.env["PROGRAMDATA"] = tmp  # required even for ssh -V
        else:
            source.env["PATH"] = tmp + os.pathsep + source.env["PATH"]
        (root/"offline").touch()
        with dest.host(), source.host():
            setup(dest)
            setup(source)
            if openssh:
                hello = sp.run(["ssh", "-F", str(config), "-T", "-oBatchMode=yes", "--",
                                "nous-fixture.invalid", "nous connect"], env=source.env,
                               input=b'[4,{"op":"sync","id":"","after":0,"revision":0,"contact":false}]\n',
                               capture_output=True, timeout=10)
                check(hello.stdout, (hello.returncode, hello.stderr.decode(errors="replace")[-800:]))
            sid = dest.cli("new")
            dest.plan([("write", dict(path="once.txt", content="once"))])
            args = dict(host="remote", session=sid, key="job", message="deliver once", wake="done", artifacts=["once.txt"])
            source.plan([("send_message", args)])
            owner = source.cli("run", "--personal", "--detach", "delegate")
            source.finish(owner)
            check((root/"accepted").exists(), str(source.requests)[-750:])
            check(not json.loads((root/"accepted").read_text())["error"], "Target rejected")
            dest.finish(sid)
            first, = tasks(source, owner)
            check(first["state"] in ("unknown", "offline") and not first["notified"], first)
            (root/"key").write_text(first["id"])
            source.plan([("send_message", args),
                         ("send_message", dict(args, message="different"))])
            source.cli("send", owner, "retry with the same key")
            source.finish(owner)
            check("Key reused" in str(source.requests[-1][1]), source.requests[-1])
            check((root/"queried").exists(), "Missing status lookup")
            request, = (root/"sent").read_bytes().splitlines()
            replay = json.loads(dest.cli("connect", data=request + b"\n"))
            check(not replay["error"], "Valid replay rejected")
            wrong = request.replace(b"deliver once", b"changed content")
            check(json.loads(dest.cli("connect", data=wrong+b"\n"))["error"], "Changed message accepted")
            check(not wake_count(source, owner), "Premature wake")
        (root/"mismatch").touch()
        (root/"offline").unlink()
        source.plan([])
        with dest.host(), source.host():
            deadline = time.monotonic()+8
            while not (root/"injected").exists():
                check(time.monotonic() < deadline, "Missing wrong-key probe")
                time.sleep(.05)
            time.sleep(.2)
            check(tasks(source, owner)[0]["state"] in ("offline", "unknown"), "Wrong receipt accepted")
            (root/"mismatch").unlink()
            wait(source, owner, lambda s: s["tasks"][0]["notified"])
            source.finish(owner)
            recovered, = tasks(source, owner)
            check(recovered["delivery_status"] == "delivered" and
                  recovered["verification_status"] == "pending", recovered)
            dest.cli("shell", sid, "exit 0")
            snap = wait(dest, sid, lambda s: s["entries"][-1].get("data", {}).get("shell_exit") == 0)
            node = str(snap["entries"][-1]["id"])
            evidence = json.loads(source.cli("verify-task", owner, recovered["id"], node))
            check(evidence["verification_status"] == "passed", evidence)
        with dest.host(), source.host():
            time.sleep(.65)
            check(wake_count(source, owner) == 1 and len(source.requests) == 1, "Duplicate wake")
            entries = dest.snapshot(sid)
            check(sum(e["kind"] == "peer" for e in entries) == 1, "Duplicate target input")
            check(len(dest.requests) == 2 and (dest.cwd/"once.txt").read_text() == "once",
                  "Duplicate effect")
            check(tasks(source, owner)[0]["verification_status"] == "passed", "Lost check")
            check(len((root/"sent").read_bytes().splitlines()) == 1, "Duplicate send")
            return dict(hosts=2, ssh="OpenSSH loopback" if openssh else "process substitute",
                        lost_ack=True, state_before=first["state"],
                        sends=1, manual_wire_replay=1, wrong_key_ignored=True, target_peer_inputs=1,
                        target_writes=1, source_wakes=1, restarts_per_host=2, remote_check="passed")


def session(snap, sid):
    return next(s for s in snap["sessions"] if s["id"] == sid)


def compatibility(old, exe):
    with provider() as server, fixture(old, server) as lab:
        with lab.host():
            setup(lab)
            sid = lab.cli("new")
            lab.plan([("send_message", dict(session=sid, key="original", message="original", wait=6))])
            owner = lab.cli("run", "--personal", "--detach", "legacy")
            lab.cli("watch", owner)
            original = wait(lab, owner, lambda s: s["tasks"] and s["tasks"][0]["state"] == "idle")
            receipt = original["tasks"][0]
            lab.plan([])
            branch = lab.cli("run", "--detach", "kept")
            lab.finish(branch)
            lab.plan([])
            lab.cli("send", branch, "discard")
            lab.finish(branch)
            lab.cli("jump", branch, "2")
            prior = lab.relay("sync", id=branch, contact=True, after=0, revision=0, stream={})
            version = session(prior["snapshot"], branch)
            queue = lab.cli("new")
            lab.cli("shell", queue, "Start-Sleep 30" if os.name == "nt" else "sleep 30")
            wait(lab, queue, lambda s: s.get("live", {}).get("action") == "Shell")
            lab.cli("shell", queue, "echo recovered-once")
            lab.cli("stop", queue)
            stopped = wait(lab, queue, lambda s: session(s, queue)["state"] != "running")
            check(len(stopped["queue"]) == 1, "No paused input")
        logs = {f: f.read_bytes() for f in (lab.home/"sessions"/"v2").glob("*.jsonl")}
        check(len(logs) >= 4, "Missing legacy journals")
        lab.exe = exe
        lab.env["NOUS_RUN_DIAGNOSTICS"] = "0"
        lab.configure("[harness]\ntask_verification=false")
        with lab.host():
            current, = tasks(lab, owner)
            check(current["node"] == receipt["node"] and current["result"] == receipt["result"]
                  and current["verification_status"] == "unavailable", current)
            resumed = lab.relay("sync", id=branch, contact=True, after=version["last"],
                                revision=prior["snapshot"]["revision"], stream=prior["cursor"])
            active = lab.relay("sync", id=branch, contact=True, after=0, revision=0, stream={})
            check(session(active["snapshot"], branch)["branch"] == version["branch"]
                  and active["snapshot"]["entries"] == prior["snapshot"]["entries"], "Branch drift")
            if resumed.get("snapshot"):
                check(session(resumed["snapshot"], branch)["head"] == version["head"], "Stale cursor")
            check(wait(lab, queue, lambda s: len(s["queue"]) == 1)["queue"] == stopped["queue"],
                  "Queue changed")
            check(all(f.read_bytes() == data for f, data in logs.items()), "Read rewrote journal")
            denied = raw(lab, "coordinate", request=dict(name="verify_task", source=owner, agent="",
                         message_id=receipt["id"], args=dict(output_node=receipt["node"])))
            check("disabled" in denied["error"], denied["error"])
            lab.cli("resume", queue)
            check("recovered-once" in lab.cli("watch", queue), "Queue not resumed")
            pi = compile_fixture(lab.cwd, "runtime", "pi")
            (lab.cwd/"scenario").write_text("handoff")
            lab.cli("agent", "pi", "select", str(pi))
            lab.relay("change", id=sid, field="model", value="agent:pi/")
            lab.configure("[harness]\nmode='read_only'\ntask_verification=false")
            lab.relay("reload")
            denial = raw(lab, "change", id=sid, field="model", value="agent:pi/")
            if not denial["error"]:
                denial = raw(lab, "submit", id=sid, mode="follow", text="strict", images=[])
                if not denial["error"]:
                    blocked = wait(lab, sid, lambda s: session(s, sid)["state"] != "running")
                    denial["error"] = blocked["entries"][-1]["text"]
            check(any(k in denial["error"].lower() for k in ("policy", "harness", "native", "cell")),
                  denial["error"])
            check(not (lab.cwd/"pi-request.json").exists(), "Native request crossed strong policy")
            lab.configure("")
            lab.relay("reload")
            target = lab.cli("new")
            lab.plan([("send_message", dict(session=target, message="current", key="new",
                                            wait=5, artifacts=["fixture.txt"]))])
            new_owner = lab.cli("run", "--personal", "--detach", "new")
            lab.cli("watch", new_owner)
            wait(lab, new_owner, lambda s: any(t["source"] == new_owner and t["state"] == "idle"
                                               for t in s["tasks"]))
            t = next(t for t in tasks(lab, new_owner) if t["session"] == target)
            lab.cli("shell", target, "exit 0")
            node = wait(lab, target, lambda s: s["entries"][-1].get("data", {}).get("shell_exit") == 0)
            out = str(node["entries"][-1]["id"])
            check(json.loads(lab.cli("verify-task", new_owner, t["id"], out))["verification_status"]
                  == "passed", "Diagnostics switch disabled verification")
        check(all(f.read_bytes().startswith(data) for f, data in logs.items()), "History replaced")
        lab.configure("[harness]\ntask_verification=false")
        with lab.host():
            check(any(t["verification_status"] == "passed" for t in tasks(lab, new_owner)),
                  "Disabling verification erased history")
        lab.configure("")
        lab.exe = old
        with lab.host():
            check(sum(e["kind"] == "output" and "recovered-once" in e["text"]
                      for e in lab.snapshot(queue)) == 1, "Replayed paused command")
            check(lab.snapshot(branch) == prior["snapshot"]["entries"], "Branch lost after downgrade")
            wait(lab, new_owner, lambda s: any(row["id"] == t["id"] for row in s["tasks"]))
            check(lab.snapshot(target)[-1]["kind"] == "output", "Old reader rejected new records")
        return dict(legacy_journal_count=len(logs), read_did_not_rewrite=True, branch=True,
                    stream_cursor=True, paused_queue_consumptions=1, legacy_receipt=True,
                    verification_disabled=True, unsupported_strict_native_denied=True,
                    diagnostics_off_verification=True, previous_reader_reopens=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--old", type=Path)
    parser.add_argument("--compat-only", action="store_true")
    parser.add_argument("--openssh", action="store_true", help="Use system OpenSSH and loopback AsyncSSH")
    params = parser.parse_args()
    report = {} if params.compat_only else dict(r07=lost_ack(params.exe.resolve(), params.openssh))
    if params.old:
        report["r12"] = compatibility(params.old.resolve(), params.exe.resolve())
    elif params.compat_only:
        parser.error("--compat-only requires --old")
    result = json.dumps(report, indent=2)
    print(result)
    if params.output:
        params.output.write_text(result+"\n", encoding="utf-8")
