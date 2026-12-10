#!/usr/bin/env bash
# Rebuild the container images and restart everyone's container on them.
#
#   contrib/podman/update.sh                     # same versions, fresh Debian security updates
#   contrib/podman/update.sh --opencode 2.4.7    # a new OpenCode (check the bridge supports it first)
#   contrib/podman/update.sh --claude-code 2.1.400
#
# The images it replaces stay tagged :previous. To go back: podman tag localhost/opencode-guest:previous
# localhost/opencode-guest:latest (and the same for each extra image), then run this script with --no-build.
# People's folders, container homes, passwords and tokens are untouched.
set -euo pipefail

die() { printf 'update: %s\n' "$*" >&2; exit 1; }

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
base="localhost/opencode-guest"
build_args=()
build=1
while (($#)); do
    case "$1" in
        --opencode)
            [[ "${2:-}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "--opencode needs a version like 2.4.7"
            build_args+=(--build-arg "OPENCODE_VERSION=$2"); shift 2 ;;
        --claude-code)
            [[ "${2:-}" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "--claude-code needs a version like 2.1.400"
            build_args+=(--build-arg "CLAUDE_CODE_VERSION=$2"); shift 2 ;;
        --no-build) build=0; shift ;;
        -h|--help) sed -n '2,11p' "$0"; exit 0 ;;
        *) die "unknown option $1" ;;
    esac
done
command -v podman >/dev/null || die "podman is not installed"

keep_previous() { # image
    if podman image exists "$1:latest"; then podman tag "$1:latest" "$1:previous"; fi
}

if ((build)); then
    keep_previous "$base"
    echo "Building $base ..."
    podman build --pull=newer "${build_args[@]}" -t "$base:latest" "$here"
    # Extra images (extras/<name>.Containerfile -> localhost/opencode-guest-<name>) are rebuilt on the new base,
    # but only those you built before.
    for f in "$here"/extras/*.Containerfile; do
        [[ -e "$f" ]] || continue
        extra="$base-$(basename "$f" .Containerfile)"
        podman image exists "$extra:latest" || continue
        keep_previous "$extra"
        echo "Building $extra ..."
        podman build --build-arg "BASE=$base:latest" -t "$extra:latest" -f "$f" "$here"
    done
fi

echo "Versions now: OpenCode $(podman run --rm --entrypoint opencode "$base:latest" --version 2>/dev/null || echo '?')," \
    "Claude Code $(podman run --rm --entrypoint claude "$base:latest" --version 2>/dev/null || echo '?')"

units="${XDG_CONFIG_HOME:-$HOME/.config}/containers/systemd"
shopt -s nullglob
restarted=0
for unit in "$units"/opencode-guest-*.container; do
    service="$(basename "$unit" .container).service"
    echo "Restarting $service ..."
    systemctl --user restart "$service"
    restarted=$((restarted + 1))
done
echo "Restarted $restarted container(s). A message sent while one restarts waits and runs once it is back."
echo "Check them with: opencode-telegram doctor"
