"""Opt-in real CLI checks. Isolated profiles and synthetic model responses on loopback."""
import argparse
import json
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from context_baseline import check
from harness_m2 import fixture

ANSWER = "nous-local-roundtrip-ok"


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(b'{"data":[],"models":[]}')

    def event(self, kind, **data):
        frame = json.dumps({"type": kind, **data})
        self.wfile.write(f"event: {kind}\ndata: {frame}\n\n".encode())
        self.wfile.flush()

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", "0")))
        path = self.path.split("?")[0]
        if path.endswith("count_tokens"):
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b'{"input_tokens":12}')
            return
        if not path.endswith(("/messages", "/responses")):
            self.send_error(404)
            return
        self.server.calls += 1
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        if path.endswith("/messages"):
            self.messages()
        else:
            self.send_responses()

    def messages(self):
        self.event("message_start", message=dict(
            id="msg_1", type="message", role="assistant", model="claude-sonnet-4-5",
            content=[], stop_reason=None, stop_sequence=None,
            usage=dict(input_tokens=12, output_tokens=0)))
        self.event("content_block_start", index=0, content_block=dict(type="text", text=""))
        self.event("content_block_delta", index=0, delta=dict(type="text_delta", text=ANSWER))
        self.event("content_block_stop", index=0)
        self.event("message_delta", delta=dict(stop_reason="end_turn", stop_sequence=None),
                   usage=dict(output_tokens=5))
        self.event("message_stop")

    def send_responses(self):
        response = dict(id="resp_1", object="response", model="gpt-5.4",
                        status="in_progress", output=[], created_at=int(time.time()))
        message = dict(type="message", id="msg_1", role="assistant",
                       status="in_progress", content=[])
        self.event("response.created", response=response, sequence_number=1)
        self.event("response.output_item.added", item=message, output_index=0, sequence_number=2)
        self.event("response.output_text.delta", item_id="msg_1", output_index=0,
                   content_index=0, delta=ANSWER, sequence_number=3)
        message.update(status="completed", content=[
            dict(type="output_text", text=ANSWER, annotations=[])])
        self.event("response.output_item.done", item=message, output_index=0, sequence_number=4)
        response.update(status="completed", output=[message], usage=dict(
            input_tokens=12, output_tokens=5, total_tokens=17,
            input_tokens_details=dict(cached_tokens=0), output_tokens_details=dict(reasoning_tokens=0)))
        self.event("response.completed", response=response, sequence_number=5)


def trial(cli, adapter, binary):
    with ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server, fixture(cli, server) as lab:
        base = f"http://127.0.0.1:{server.server_port}"
        server.calls = 0
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            for name in ("CODEX_HOME", "CLAUDE_CONFIG_DIR", "LOCALAPPDATA", "APPDATA", "TEMP"):
                folder = lab.home / name
                folder.mkdir()
                lab.env[name] = str(folder)
            # fixture_env starts from a small allowlist, excluding real credentials.
            lab.env.update(TMP=lab.env["TEMP"], OPENAI_BASE_URL=base + "/v1",
                           ANTHROPIC_BASE_URL=base, ANTHROPIC_API_KEY="loopback-only",
                           ANTHROPIC_MODEL="claude-sonnet-4-5", DISABLE_AUTOUPDATER="1",
                           CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC="1", DISABLE_TELEMETRY="1",
                           HTTP_PROXY="http://127.0.0.1:9", HTTPS_PROXY="http://127.0.0.1:9",
                           ALL_PROXY="http://127.0.0.1:9", NO_PROXY="127.0.0.1,localhost")
            (Path(lab.env["CODEX_HOME"]) / "config.toml").write_text(f'''
model = "gpt-5.4"
model_provider = "loopback"
approval_policy = "never"
sandbox_mode = "read-only"
check_for_update_on_startup = false
[model_providers.loopback]
name = "Loopback fixture"
base_url = "{base}/v1"
wire_api = "responses"
''', encoding="utf-8")
            lab.configure("\n[harness]\nnative_idle_seconds=12\n")
            with lab.host():
                lab.relay("provider", action="title_route", value="off")
                lab.cli("agent", adapter, "select", str(binary))
                info = next(a for a in json.loads(lab.cli("agents")) if a["id"] == adapter)
                check(Path(info["path"]) == binary, "Unexpected binary")
                check(info["runtime"]["protocol"] == "ready", "Handshake failed")
                server.calls = 0
                sid = lab.cli("run", "--model", f"agent:{adapter}/",
                              "Reply with a short local greeting. No tools.", "--detach")
                deadline = time.monotonic() + 25
                while True:
                    snap = json.loads(lab.cli("show", sid, "--json"))["snapshot"]
                    if next(s for s in snap["sessions"] if s["id"] == sid)["state"] != "running":
                        break
                    if time.monotonic() > deadline:
                        lab.relay("stop", id=sid)
                        raise AssertionError(f"{adapter} failed to finish")
                    time.sleep(.08)
                run = json.loads(lab.cli("inspect", sid, "--json"))["runs"][0]
                output = "".join(e["text"] for e in snap["entries"] if e["kind"] == "assistant")
                check(output.strip() == ANSWER, "Missing or duplicate output")
                check(server.calls == 1 and run["status"] == "completed", "Unexpected calls or status")
                print(json.dumps(dict(agent=adapter, version=info["version"], protocol="ready",
                                      requests=server.calls, reason=run["reason"], roundtrip=True)),
                      flush=True)
        finally:
            server.shutdown()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cli", type=Path)
    for name in ("codex", "claude"):
        parser.add_argument("--" + name, type=Path, action="append", default=[])
    args = parser.parse_args()
    if not args.codex and not args.claude:
        parser.error("Supply a local executable with --codex or --claude")
    for name in ("codex", "claude"):
        for path in getattr(args, name):
            trial(args.cli.resolve(strict=True), name, path.resolve(strict=True))
