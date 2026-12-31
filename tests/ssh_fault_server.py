"""Optional encrypted loopback for harness_m4.py --openssh (needs AsyncSSH).

One ephemeral host key, one ephemeral client key, one fixed command. Never
execute a supplied command or open the user's actual SSH configuration.
"""
import asyncio
import csv
from contextlib import contextmanager
import os
from pathlib import Path
import shutil
import subprocess as sp
import threading


@contextmanager
def loopback(root, bridge, env):
    import asyncssh
    client = asyncssh.generate_private_key("ssh-ed25519")
    host = asyncssh.generate_private_key("ssh-ed25519")
    key = root/"client"
    key.write_bytes(client.export_private_key())
    key.chmod(0o600)
    if os.name == "nt":
        # Restrict only this disposable client file to the test runner.
        user = sp.check_output(["whoami", "/user", "/fo", "csv", "/nh"])
        sid = next(csv.reader(user.decode(errors="replace").splitlines()))[-1]
        sp.run(["icacls", key, "/inheritance:r", "/grant:r", f"*{sid}:F"],
               check=True, stdout=sp.DEVNULL)

    class Server(asyncssh.SSHServer):
        def public_key_auth_supported(self):
            return True

        def validate_public_key(self, username, public_key):
            return username == "fixture" and public_key == client.convert_to_public()

    async def handle(proc):
        if proc.command != "nous connect":
            proc.exit(1)
            return
        proc_env = dict(env, NOUS_TEST_RELAY=str(root))
        child = await asyncio.create_subprocess_exec(
            str(bridge), "nous-fixture.invalid", env=proc_env, cwd=root,
            stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE)
        try:
            while line := await proc.stdin.readline():
                child.stdin.write(line)
                await child.stdin.drain()
                reply = await child.stdout.readline()
                if not reply:
                    proc.channel.get_connection().abort()
                    return
                proc.stdout.write(reply)
                await proc.stdout.drain()
            proc.exit(0)
        finally:
            child.stdin.close()
            await child.wait()

    async def listen():
        return await asyncssh.listen("127.0.0.1", 0, server_factory=Server,
                                     server_host_keys=[host], process_factory=handle,
                                     encoding=None, config=None, allow_pty=False)

    loop = asyncio.new_event_loop()
    thread = threading.Thread(target=loop.run_forever, daemon=True)
    thread.start()
    listener = None
    try:
        listener = asyncio.run_coroutine_threadsafe(listen(), loop).result(10)
        port = listener.get_port()
        known = root/"known_hosts"
        known.write_bytes(f"[127.0.0.1]:{port} ".encode() + host.export_public_key())
        config = root/"config"
        config.write_text(
            f"Host nous-fixture.invalid\n HostName 127.0.0.1\n Port {port}\n User fixture\n"
            f' IdentityFile "{key.as_posix()}"\n UserKnownHostsFile "{known.as_posix()}"\n'
            " IdentitiesOnly yes\n IdentityAgent none\n StrictHostKeyChecking yes\n"
            " ClearAllForwardings yes\n ForwardAgent no\n", encoding="utf-8")
        ssh = shutil.which("ssh")
        if not ssh:
            raise RuntimeError("OpenSSH client required")
        yield config, str(Path(ssh).parent) + os.pathsep + env["PATH"]
    finally:
        async def close():
            if listener is not None:
                listener.close()
                await listener.wait_closed()
            tasks = [t for t in asyncio.all_tasks() if t is not asyncio.current_task()]
            if tasks:
                await asyncio.wait(tasks, timeout=3)
        try:
            asyncio.run_coroutine_threadsafe(close(),loop).result(6)
        finally:
            loop.call_soon_threadsafe(loop.stop)
            thread.join(timeout=5)
            loop.close()
