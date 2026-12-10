#!/usr/bin/env bash
# Checks a built image the way a person's container runs it: locked down, password required, the tools present,
# and services on this machine's 127.0.0.1 out of reach. Used by CI; safe to run by hand (rootless Podman).
#
#   contrib/podman/smoke-test.sh localhost/opencode-guest:latest [--godot]
set -euo pipefail

image="${1:?image to test}"
godot=0
[[ "${2:-}" == --godot ]] && godot=1
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
name="opencode-guest-smoke-$$"
port=4199
fails=0
check() { # description, command...
    local what="$1"; shift
    if "$@" >/dev/null 2>&1; then echo "ok   $what"; else echo "FAIL $what"; fails=$((fails + 1)); fi
}

work="$(mktemp -d)"
host_service=""
cleanup() {
    podman rm -f "$name" >/dev/null 2>&1 || true
    podman secret rm "$name-password" >/dev/null 2>&1 || true
    podman volume rm "$name-home" >/dev/null 2>&1 || true
    [[ -z "$host_service" ]] || kill "$host_service" 2>/dev/null || true
    podman unshare rm -rf "$work" 2>/dev/null || rm -rf "$work"
}
trap cleanup EXIT

# The unit template must be one Quadlet understands.
quadlet=""
for q in /usr/libexec/podman/quadlet /usr/lib/podman/quadlet; do [[ -x "$q" ]] && quadlet="$q" && break; done
if [[ -n "$quadlet" ]]; then
    mkdir -p "$work/units"
    sed -e "s|@NAME@|smoke|g; s|@CONTAINER@|$name|g; s|@IMAGE@|$image|g; s|@PORT@|$port|g" \
        -e "s|@PROJECT_DIR@|$work/project|g; s|@MEMORY@|4g|g; s|@CPUS@|2|g; s|@PIDS@|1024|g" \
        -e "/@SECRET_LINES@/d; /@ENV_LINES@/d" "$here/person.container.in" >"$work/units/$name.container"
    check "the unit template is valid Quadlet" env QUADLET_UNIT_DIRS="$work/units" "$quadlet" -dryrun -user
fi

# A service only this machine's loopback can reach, like the owner's own OpenCode.
python3 -m http.server 4198 --bind 127.0.0.1 --directory "$work" >/dev/null 2>&1 &
host_service=$!

mkdir -p "$work/project"
password="smoke-$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')"
printf '%s' "$password" | podman secret create "$name-password" - >/dev/null
# The same settings as person.container.in.
podman run -d --name "$name" --init --read-only --cap-drop=all --security-opt=no-new-privileges --user 10001 \
    --network=pasta:--no-map-gw --publish "127.0.0.1:$port:4096" \
    --memory=4g --cpus=2 --pids-limit=1024 \
    -v "$work/project:$work/project:U,Z" -v "$name-home:/home/agent:U,Z" -w "$work/project" \
    --secret "$name-password,type=env,target=OPENCODE_PASSWORD" "$image" >/dev/null

up=""
for _ in $(seq 1 60); do
    code="$(curl -s -o /dev/null -w '%{http_code}' --noproxy '*' "http://127.0.0.1:$port/api/agent" || true)"
    [[ "$code" == 401 ]] && up=1 && break
    sleep 2
done
if [[ -z "$up" ]]; then
    podman logs "$name" | tail -20
    echo "FAIL OpenCode never answered"
    exit 1
fi
echo "ok   OpenCode answers on 127.0.0.1:$port and refuses a request without the password"
check "the password works" test "$(curl -s -o /dev/null -w '%{http_code}' --noproxy '*' -u "opencode:$password" \
    "http://127.0.0.1:$port/api/agent")" = 200
check "a wrong password is refused" test "$(curl -s -o /dev/null -w '%{http_code}' --noproxy '*' -u opencode:wrong \
    "http://127.0.0.1:$port/api/agent")" = 401

inside() { podman exec "$name" sh -c "$1"; }
check "runs as the unprivileged user 10001" test "$(inside 'id -u')" = 10001
check "has no Linux capabilities" test "$(inside "awk '/CapEff/{print \$2}' /proc/self/status")" = 0000000000000000
check "can't gain privileges" test "$(inside "awk '/NoNewPrivs/{print \$2}' /proc/self/status")" = 1
check "system files are read-only" sh -c "! podman exec $name touch /usr/local/bin/x"
check "the project folder is writable" podman exec "$name" touch "$work/project/x"
check "git, gh, rg, claude and opencode are there" podman exec "$name" sh -c \
    'git --version && git lfs version && gh --version && rg --version && claude --version && opencode --version'
# Exits 0 when a connection from inside the container to HOST:4198 succeeds.
reaches() {
    podman exec -i "$name" node - "$1" <<'JS'
const s = require("net").connect({ host: process.argv[2], port: 4198, timeout: 3000 });
s.on("connect", () => process.exit(0));
s.on("error", () => process.exit(1));
s.on("timeout", () => process.exit(1));
JS
}
gateway="$(inside "ip route 2>/dev/null | awk '/default/{print \$3}'" || true)"
for host in 127.0.0.1 host.containers.internal 169.254.1.2 ${gateway:+"$gateway"}; do
    if reaches "$host" >/dev/null 2>&1; then
        echo "FAIL reached this machine's 127.0.0.1 services as $host"
        fails=$((fails + 1))
    else
        echo "ok   can't reach this machine's 127.0.0.1 services as $host"
    fi
done
if ((godot)); then
    check "Godot runs headless" podman exec "$name" godot --headless --version
fi

if ((fails)); then
    echo "$fails check(s) failed"
    exit 1
fi
echo "All checks passed."
