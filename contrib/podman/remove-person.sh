#!/usr/bin/env bash
# Take away one person's container: stop it, delete its service, its secrets (tokens and password) and the bridge's
# copy of the password. Their project folder and their container home (sessions, settings) are kept unless you ask.
#
#   contrib/podman/remove-person.sh --name nick --telegram-id 123456789 [--delete-home] [--delete-folder]
#
# Afterwards remove their [[telegram.users]] entry from the bridge's config and restart the bridge, and revoke the
# tokens you gave them (Claude: claude.ai settings; GitHub: Settings > Developer settings > tokens), since a copy may
# have been made while they had them.
set -euo pipefail

die() { printf 'remove-person: %s\n' "$*" >&2; exit 1; }

name="" tg_id="" delete_home=0 delete_folder=0
while (($#)); do
    case "$1" in
        --name) name="${2:?}"; shift 2 ;;
        --telegram-id) tg_id="${2:?}"; shift 2 ;;
        --delete-home) delete_home=1; shift ;;
        --delete-folder) delete_folder=1; shift ;;
        -h|--help) sed -n '2,10p' "$0"; exit 0 ;;
        *) die "unknown option $1" ;;
    esac
done
[[ "$name" =~ ^[a-z0-9][a-z0-9_-]{0,31}$ ]] || die "--name is required (as given to new-person.sh)"
[[ "$tg_id" =~ ^[0-9]{1,15}$ ]] || die "--telegram-id is required (their numeric Telegram user ID)"

container="opencode-guest-$name"
config="${XDG_CONFIG_HOME:-$HOME/.config}"
unit_file="$config/containers/systemd/$container.container"
folder=""
[[ -f "$unit_file" ]] && folder="$(sed -n 's/^WorkingDir=//p' "$unit_file")"

systemctl --user stop "$container.service" 2>/dev/null || true
rm -f "$unit_file" "$config/systemd/user/opencode-telegram.service.d/$container.conf"
systemctl --user daemon-reload
podman rm -f "$container" >/dev/null 2>&1 || true

while read -r s; do
    case "$s" in
        "$container-password" | "$container-claude" | "$container-github" | "$container-env-"*)
            podman secret rm "$s" >/dev/null && echo "Deleted secret $s" ;;
    esac
done < <(podman secret ls --format '{{.Name}}')
rm -f "$config/opencode-telegram/credentials/opencode-password-$tg_id" \
    "$config/opencode-telegram/credentials/opencode-password-$tg_id.cred"

if ((delete_home)); then
    podman volume rm "$container-home" >/dev/null 2>&1 && echo "Deleted their container home ($container-home)"
else
    echo "Kept their container home (podman volume $container-home); --delete-home removes it"
fi
if [[ -n "$folder" && -d "$folder" ]]; then
    if ((delete_folder)); then
        # The files belong to the container's user, so delete them from inside your user namespace.
        podman unshare rm -rf -- "$folder" && echo "Deleted $folder"
    else
        echo "Kept their folder $folder; --delete-folder removes it"
        echo "  (its files belong to the container's user: to take them back, podman unshare chown -R 0:0 $folder)"
    fi
fi
echo "Done. Now remove their [[telegram.users]] entry from the bridge's config, restart the bridge, and revoke the"
echo "tokens you gave them."
