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

# A service only this machine's loopback can reach, like the owner's own OpenCode.
python3 -m http.server 4198 --bind 127.0.0.1 --directory "$work" >/dev/null 2>&1 &
host_service=$!

mkdir -p "$work/project" "$work/units"
password="smoke-$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')"
printf '%s' "$password" | podman secret create "$name-password" - >/dev/null

# The container is started with exactly the command Quadlet makes from person.container.in, so this test checks the
# template itself, not a copy of it.
quadlet=""
for q in /usr/libexec/podman/quadlet /usr/lib/podman/quadlet; do [[ -x "$q" ]] && quadlet="$q" && break; done
[[ -n "$quadlet" ]] || { echo "FAIL quadlet not found (Podman 4.4 or newer has it)"; exit 1; }
sed -e "s|@NAME@|smoke|g; s|@CONTAINER@|$name|g; s|@IMAGE@|$image|g; s|@PORT@|$port|g" \
    -e "s|@PROJECT_DIR@|$work/project|g; s|@MEMORY@|4g|g; s|@CPUS@|2|g; s|@PIDS@|1024|g" \
    -e "/@SECRET_LINES@/d; /@ENV_LINES@/d" "$here/person.container.in" >"$work/units/$name.container"
unit="$(QUADLET_UNIT_DIRS="$work/units" "$quadlet" -dryrun -user 2>/dev/null)" \
    || { echo "FAIL the unit template is not valid Quadlet"; exit 1; }
echo "ok   the unit template is valid Quadlet"
run="$(sed -n 's/^ExecStart=//p' <<<"$unit" | head -1)"
[[ "$run" == */podman\ run\ * ]] || { echo "FAIL no podman run command in the generated service"; exit 1; }
# Only what needs systemd around it is dropped: the cid file, sd_notify and the systemd cgroup split.
run="${run//--cidfile=%t\/%N.cid/}"
run="${run//--sdnotify=conmon/}"
run="${run//--cgroups=split/}"
[[ "$run" != *%* ]] || { echo "FAIL unexpected systemd specifier left in: $run"; exit 1; }
# Every value in it was put there by the sed above, from fixed text and this script's own variables.
eval "$run" >/dev/null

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
# CapEff is 0 for any non-root user; the bounding set is what --cap-drop=all empties.
check "has no Linux capabilities, not even in its bounding set" \
    test "$(inside "awk '/CapBnd/{print \$2}' /proc/self/status")" = 0000000000000000
check "can't gain privileges" test "$(inside "awk '/NoNewPrivs/{print \$2}' /proc/self/status")" = 1
# Touching a root-owned file would fail for uid 10001 anyway: look at the mount itself.
check "system files are read-only" sh -c "podman exec $name awk '\$2 == \"/\" {print \$4}' /proc/mounts | grep -q '^ro'"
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
# The default gateway, from /proc/net/route (the images have no `ip`): pasta can map it to this machine's 127.0.0.1.
gw_hex="$(inside "awk '\$2 == \"00000000\" {print \$3; exit}' /proc/net/route" || true)"
gateway=""
if [[ "$gw_hex" =~ ^[0-9A-Fa-f]{8}$ ]]; then
    gateway="$((16#${gw_hex:6:2})).$((16#${gw_hex:4:2})).$((16#${gw_hex:2:2})).$((16#${gw_hex:0:2}))"
fi
check "found the container's default gateway to test" test -n "$gateway"
for host in 127.0.0.1 host.containers.internal 169.254.1.2 ${gateway:+"$gateway"}; do
    if reaches "$host" >/dev/null 2>&1; then
        echo "FAIL reached this machine's 127.0.0.1 services as $host"
        fails=$((fails + 1))
    else
        echo "ok   can't reach this machine's 127.0.0.1 services as $host"
    fi
done
# The test above must be able to fail: with the gateway mapped to this machine's loopback, it has to connect.
if podman run --rm -i --network=pasta:--map-gw --entrypoint node "$image" - 4198 >/dev/null 2>&1 <<'JS'
const fs = require("fs");
const f = fs.readFileSync("/proc/net/route", "utf8").split("\n").map((l) => l.trim().split(/\s+/))
  .find((x) => x[1] === "00000000");
const gw = f[2].match(/../g).reverse().map((x) => parseInt(x, 16)).join(".");
const s = require("net").connect({ host: gw, port: +process.argv[2], timeout: 3000 });
s.on("connect", () => process.exit(0)); s.on("error", () => process.exit(1)); s.on("timeout", () => process.exit(1));
JS
then
    echo "ok   the reach test finds this machine's 127.0.0.1 when the gateway is mapped (so its ok above means something)"
else
    echo "FAIL the reach test can't find this machine's 127.0.0.1 even with --map-gw, so it proves nothing"
    fails=$((fails + 1))
fi

if ((godot)); then
    check "Godot runs headless" podman exec "$name" godot --headless --version
fi

if ((fails)); then
    echo "$fails check(s) failed"
    exit 1
fi
echo "All checks passed."
