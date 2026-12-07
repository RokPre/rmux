#!/usr/bin/env bash
# Run remote acceptance tests against an isolated loopback sshd in private namespaces.
set -euo pipefail

script_dir=$(dirname "$(realpath "$0")")
repo_root=$(dirname "$script_dir")
rmux_bin=${RMUX_BIN:-$repo_root/target/debug/rmux}
[[ -x $rmux_bin ]] || { echo "rmux binary is not executable: $rmux_bin (set RMUX_BIN)" >&2; exit 1; }
rmux_bin=$(realpath "$rmux_bin")
remote_path=${RMUX_REMOTE_PATH:-$(dirname "$rmux_bin")}
if [[ ${1:-} == --remote-path ]]; then
  [[ $# -ge 2 ]] || { echo 'usage: test-remote-ssh.sh [--remote-path PATH] [-- COMMAND ...]' >&2; exit 2; }
  remote_path=$2
  shift 2
fi
if [[ ${1:-} == -- ]]; then shift; fi
[[ $remote_path == /* && $remote_path =~ ^[A-Za-z0-9_./:-]+$ ]] || {
  echo 'remote PATH must be absolute and contain only letters, digits, _, ., /, :, or -' >&2
  exit 2
}

for tool in unshare mount ip ssh sshd ssh-keygen ssh-keyscan python3 realpath mktemp stat; do
  command -v "$tool" >/dev/null || { echo "required tool not found: $tool" >&2; exit 1; }
done

if (($#)); then
  test_command=("$@")
else
  test_command=(python3 -m unittest discover -s "$repo_root/tests" -p test_remote_e2e.py -v)
fi

fixture_host=$(mktemp -d /tmp/rmux-ssh-fixture.XXXXXXXX)
chmod 700 "$fixture_host"
fixture_identity=$(stat -c '%d:%i' -- "$fixture_host")
cleanup() {
  status=$?
  trap - EXIT
  if [[ $fixture_host == /tmp/rmux-ssh-fixture.* && -d $fixture_host && ! -L $fixture_host
        && $(stat -c '%d:%i' -- "$fixture_host" 2>/dev/null) == "$fixture_identity" ]]; then
    rm -rf -- "$fixture_host" || true
  fi
  exit "$status"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
if [[ $fixture_host != /tmp/rmux-ssh-fixture.* || -L $fixture_host || ! -d $fixture_host ]]; then
  echo 'refusing an unsafe fixture directory' >&2
  exit 1
fi

if unshare --user --map-auto --map-root-user --setgroups=allow --mount --net --pid --mount-proc --fork \
    bash -s -- "$fixture_host" "$remote_path" "$rmux_bin" "${test_command[@]}" <<'IN_NAMESPACE'
set -euo pipefail
fixture_host=$1
remote_path=$2
rmux_bin=$3
shift 3
fixture=/tmp/${fixture_host##*/}
[[ $fixture_host == /tmp/rmux-ssh-fixture.* && $fixture == /tmp/rmux-ssh-fixture.* ]] || exit 2
for map in uid_map gid_map; do
  if ! awk '$1 <= 1 && 1 < $1 + $3 { mapped = 1 } END { exit !mapped }' "/proc/self/$map"; then
    echo "fixture requires namespace ID 1 to be mapped in $map" >&2
    exit 1
  fi
done

mount --make-rprivate /
mount -t tmpfs -o size=256m,mode=1777,nosuid,nodev tmpfs /tmp
mkdir -m 700 "$fixture"
mount -t tmpfs -o mode=755,nosuid,nodev tmpfs /run
mkdir -m 755 /run/sshd "$fixture/empty-privsep"
mkdir -p -m 700 /run/user/0
mount --bind "$fixture/empty-privsep" /usr/share/empty.sshd

mkdir -m 700 "$fixture/home" "$fixture/home/.ssh" "$fixture/runtime" "$fixture/tmp"
printf 'root:x:0:0:root:%s:/bin/sh\nsshd:x:1:1:sshd:/usr/share/empty.sshd:/usr/sbin/nologin\n' \
  "$fixture/home" >"$fixture/passwd"
printf 'root:x:19000:0:99999:7:::\nsshd:!:19000:0:99999:7:::\n' >"$fixture/shadow"
chmod 600 "$fixture/passwd" "$fixture/shadow"
mount --bind "$fixture/passwd" /etc/passwd
mount --bind "$fixture/shadow" /etc/shadow
printf '# isolated system SSH config\n' >"$fixture/system_ssh_config"
chmod 600 "$fixture/system_ssh_config"
mount --bind "$fixture/system_ssh_config" /etc/ssh/ssh_config
ip link set lo up

port=$((40000 + RANDOM % 20000))
ssh-keygen -q -t ed25519 -N '' -f "$fixture/host_key" >/dev/null 2>&1
ssh-keygen -q -t ed25519 -N '' -f "$fixture/client_key" >/dev/null 2>&1
cp "$fixture/client_key.pub" "$fixture/authorized_keys"
chmod 600 "$fixture/host_key" "$fixture/client_key" "$fixture/authorized_keys"

cat >"$fixture/sshd_config" <<EOF
Port $port
ListenAddress 127.0.0.1
HostKey $fixture/host_key
PidFile $fixture/sshd.pid
AuthorizedKeysFile $fixture/authorized_keys
PermitRootLogin yes
PubkeyAuthentication yes
PasswordAuthentication no
KbdInteractiveAuthentication no
UsePAM no
StrictModes no
LogLevel QUIET
SetEnv PATH=$remote_path:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
EOF
/usr/sbin/sshd -D -e -f "$fixture/sshd_config" >"$fixture/sshd.log" 2>&1 &
sshd_pid=$!
cleanup_sshd() {
  status=$?
  trap - EXIT
  kill "$sshd_pid" 2>/dev/null || true
  wait "$sshd_pid" 2>/dev/null || true
  return "$status"
}
trap cleanup_sshd EXIT

ready=0
for attempt in $(seq 1 50); do
  if ! kill -0 "$sshd_pid" 2>/dev/null; then
    echo 'sshd exited before becoming ready' >&2
    cat "$fixture/sshd.log" >&2
    exit 1
  fi
  if /usr/bin/ssh-keyscan -T 1 -t ssh-ed25519 -p "$port" 127.0.0.1 >"$fixture/known_hosts" 2>/dev/null \
      && [[ -s $fixture/known_hosts ]]; then
    ready=1
    break
  fi
  sleep 0.1
done
if [[ $ready != 1 ]]; then
  echo 'sshd did not become ready' >&2
  cat "$fixture/sshd.log" >&2
  exit 1
fi

expected_host_key=$(awk '{print $1 " " $2}' "$fixture/host_key.pub")
actual_host_key=$(awk '$1 !~ /^#/ && NF >= 3 {print $2 " " $3; exit}' "$fixture/known_hosts")
[[ $expected_host_key == "$actual_host_key" ]] || { echo 'known_hosts does not match fixture host key' >&2; exit 1; }
cmp -s "$fixture/client_key.pub" "$fixture/authorized_keys" || { echo 'fixture SSH identity mismatch' >&2; exit 1; }

cat >"$fixture/home/.ssh/config" <<EOF
Host rmux-fixture
  HostName 127.0.0.1
  Port $port
  User root
  IdentityFile $fixture/client_key
  IdentitiesOnly yes
  BatchMode yes
  StrictHostKeyChecking yes
  UserKnownHostsFile $fixture/known_hosts
  GlobalKnownHostsFile /dev/null
  ProxyCommand none
  ProxyJump none
  LogLevel ERROR
EOF
chmod 600 "$fixture/home/.ssh/config" "$fixture/known_hosts"

export HOME="$fixture/home"
export XDG_RUNTIME_DIR="$fixture/runtime"
export TMPDIR="$fixture/tmp"
export PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:$remote_path"
export RMUX_BIN="$rmux_bin"
export RMUX_SSH_TARGET=rmux-fixture
export RMUX_FIXTURE_ISOLATED=1
export RMUX_FIXTURE_DIR="$fixture"
export RMUX_SSH_PORT=$port
export RMUX_REMOTE_PATH="$remote_path:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
unset SSH_AUTH_SOCK SSH_AGENT_PID SSH_ASKPASS 2>/dev/null || true

ssh_effective=$(/usr/bin/ssh -G rmux-fixture)
ssh_value() { awk -v key="$1" '$1 == key {$1=""; sub(/^ /, ""); print; exit}' <<<"$ssh_effective"; }
[[ $(ssh_value hostname) == 127.0.0.1 \
   && $(ssh_value port) == "$port" \
   && $(ssh_value user) == root \
   && $(ssh_value identitiesonly) == yes \
   && $(ssh_value stricthostkeychecking) == true \
   && ( -z "$(ssh_value proxycommand)" || "$(ssh_value proxycommand)" == none ) \
   && ( -z "$(ssh_value proxyjump)" || "$(ssh_value proxyjump)" == none ) ]] || {
  printf 'effective SSH: hostname=%s port=%s user=%s identitiesonly=%s strict=%s proxycommand=%s proxyjump=%s\n' \
    "$(ssh_value hostname)" "$(ssh_value port)" "$(ssh_value user)" "$(ssh_value identitiesonly)" \
    "$(ssh_value stricthostkeychecking)" "$(ssh_value proxycommand)" "$(ssh_value proxyjump)" >&2
  echo 'effective SSH config is not restricted to the loopback fixture' >&2
  exit 1
}
grep -Fxq "identityfile $fixture/client_key" <<<"$ssh_effective" || { echo 'effective SSH identity is not fixture-owned' >&2; exit 1; }
grep -Fxq "userknownhostsfile $fixture/known_hosts" <<<"$ssh_effective" || { echo 'effective known_hosts is not fixture-owned' >&2; exit 1; }
if /usr/bin/ssh -n -o BatchMode=yes -o ConnectTimeout=5 rmux-fixture true; then
  echo 'fixture SSH smoke passed' >&2
else
  status=$?
  echo 'fixture SSH smoke failed' >&2
  exit "$status"
fi

cd "$fixture"
"$@"
IN_NAMESPACE
then
  :
else
  status=$?
  exit "$status"
fi
