#!/usr/bin/env bash
# Linux CI only: exercise the packaged candidate without downloading a release,
# using the runner's own unprivileged UID and no existing SSH configuration.
set -euo pipefail
umask 077
[[ $(uname -sm) == 'Linux x86_64' && $EUID != 0 ]]
TARGET=x86_64-unknown-linux-musl
old=$(realpath "$1")
current=$(realpath "$2")
baseline=$("$current" --version | cut -d' ' -f2)-rc.1
[[ $("$old" __host-info) == "nous $baseline 4" ]]
base=$(mktemp -d "$HOME/nous-ssh.XXXXXXXX")
remote=$base/remote
sshd_pid=
cleanup() {
    local rc=$?
    trap - EXIT
    set +e
    if [[ $rc != 0 ]]; then
        tail -50 "$base/sshd.log" "$remote/daemon.log" 2>/dev/null
    fi
    if [[ -n $sshd_pid ]]; then
        kill "$sshd_pid" 2>/dev/null
        wait "$sshd_pid" 2>/dev/null
    fi
    # Only a failed test can leave a detached fixture writer behind.
    for pid in $(pgrep -u "$EUID" -x nous); do
        if [[ $(readlink "/proc/$pid/exe") == "$remote/hosts/"*/nous ]]; then
            kill "$pid" 2>/dev/null
        fi
    done
    rm -rf -- "$base"
    exit "$rc"
}
trap cleanup EXIT

old_sha=$(sha256sum "$old" | cut -d' ' -f1)
export NOUS_HOST_DIR=$base/packages NOUS_LOOPBACK_ROOT=$base
candidate=$NOUS_HOST_DIR/$TARGET/release/nous
install -Dm700 "$current" "$candidate"
version=$("$candidate" --version | cut -d' ' -f2)
sha=$(sha256sum "$candidate" | cut -d' ' -f1)
# Reuse the local CLI test artifacts.
harness=$(cargo test --locked --no-default-features \
    --test ssh_loopback --no-run --message-format=json | jq -ser \
    '.[] | select(.reason == "compiler-artifact" and .target.name == "ssh_loopback" and .executable != null) | .executable')
[[ -x $harness ]]

sshd=/usr/sbin/sshd
if [[ ! -x $sshd ]]; then
    # The runner has already refreshed the signed Ubuntu package indexes.
    # Extract the daemon privately, never install/start a system service.
    (cd "$base" && apt-get download openssh-server && dpkg-deb -x openssh-server_*.deb server)
    sshd=$base/server/usr/sbin/sshd
fi
mkdir "$base/home" "$base/work" "$base/client"
ssh-keygen -q -t ed25519 -N '' -f "$base/host_key"
ssh-keygen -q -t ed25519 -N '' -f "$base/client_key"
printf 'from="127.0.0.1",restrict %s\n' "$(cat "$base/client_key.pub")" > "$base/authorized_keys"
port=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
printf '[127.0.0.1]:%s %s\n' "$port" "$(cat "$base/host_key.pub")" > "$base/known_hosts"
cat > "$base/sshd.conf" <<EOF
ListenAddress 127.0.0.1:$port
PidFile $base/sshd.pid
HostKey $base/host_key
AuthorizedKeysFile $base/authorized_keys
AllowUsers $(id -un)
AuthenticationMethods publickey
PasswordAuthentication no
KbdInteractiveAuthentication no
UsePAM no
PermitRootLogin no
PermitUserRC no
PermitTTY no
DisableForwarding yes
SetEnv NOUS_HOME=$remote HOME=$base/home PATH=/usr/bin:/bin
EOF
cat > "$base/client.conf" <<EOF
Host 127.0.0.1
    Port $port
    User $(id -un)
    IdentityFile $base/client_key
    IdentitiesOnly yes
    IdentityAgent none
    BatchMode yes
    StrictHostKeyChecking yes
    GlobalKnownHostsFile /dev/null
    UserKnownHostsFile $base/known_hosts
    UpdateHostKeys no
EOF
unset SSH_AUTH_SOCK SSH_AGENT_PID
"$sshd" -D -e -f "$base/sshd.conf" > "$base/sshd.log" 2>&1 &
sshd_pid=$!
for _ in {1..100}; do
    kill -0 "$sshd_pid"
    [[ -s $base/sshd.pid ]] && break
    sleep .05
done
[[ $(ssh -F "$base/client.conf" 127.0.0.1 'printf %s "$NOUS_HOME:$HOME"') == "$remote:$base/home" ]]

for scenario in idle busy; do
    echo "SSH v$baseline -> $version: $scenario"
    arch=$remote/hosts/x86_64
    install -Dm700 "$old" "$arch/v$baseline-$old_sha/nous"
    chmod 700 "$remote"
    # The test submits shell jobs only. No model keys or external endpoints.
    cat > "$remote/config.toml" <<'EOF'
[[models]]
name = "offline"
id = "offline"
url = "http://127.0.0.1:1/v1/chat/completions"
EOF
    # Start the managed candidate from its verified cache without a download.
    python3 - "$base/client.conf" "$baseline" <<'PY'
import json, pathlib, shlex, subprocess, sys
script = pathlib.Path('src/transport/bootstrap.sh').read_text()
sync = json.dumps([4, dict(op='sync', id='', after=0, revision=0)])
proc = subprocess.run(['ssh', '-F', sys.argv[1], '127.0.0.1', '/bin/sh -c ' + shlex.quote(script)],
                      input=f'x86_64 {sys.argv[2]} 4 release relay\n{sync}\n',
                      stdout=subprocess.PIPE, text=True, check=True, timeout=30)
lines = proc.stdout.splitlines()
assert lines[:4] == ['nous-ssh-1', 'Linux x86_64', '__managed-connect', 'ready'], lines[:4]
assert json.loads(lines[4])['host_version'] == sys.argv[2]
PY
    # NOUS_HOST_DIR sends the packaged bytes over SSH through the verified
    # dev upload path. No test can silently substitute an upstream release.
    env -i PATH=/usr/bin:/bin HOME="$base/home" NOUS_HOME="$base/client" \
        NOUS_HOST_DIR="$NOUS_HOST_DIR" NOUS_LOOPBACK_ROOT="$base" NOUS_LOOPBACK_CASE="$scenario" \
        timeout 150 "$harness" --ignored --exact ssh_release_cutover --nocapture
    flock -w 10 "$remote/daemon.lock" true
    [[ $(cat "$arch/active") == "dev-$version-$sha" ]]
    cmp "$candidate" "$arch/dev-$version-$sha/nous"
    if [[ $scenario == busy ]]; then
        printf 'resumed\n' | cmp - "$base/work/drain-proof"
    fi
    mv "$remote" "$base/finished-$scenario"
done

# Modified for Nous.
