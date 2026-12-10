#!/usr/bin/env bash
# Give one person their own OpenCode in a rootless Podman container, for opencode-telegram.
#
#   contrib/podman/new-person.sh --name sam --telegram-id 123456789 \
#       --repo https://github.com/you/project [--image localhost/opencode-guest-godot:latest]
#
# It makes their own copy of the project, a password shared only by the bridge and their container, Podman secrets
# for the tokens you give them, and a systemd user service that keeps the container running. It never edits the
# bridge's config: it prints the lines to add. Run it again with --update to change the service (new image, limits,
# tokens); the password and existing tokens are kept. See contrib/podman/README.md.
set -euo pipefail

die() { printf 'new-person: %s\n' "$*" >&2; exit 1; }
say() { printf '%s\n' "$*"; }

usage() {
    cat <<'EOF'
Usage: new-person.sh --name NAME --telegram-id ID [options]

  --name NAME            short name, lowercase letters, digits or _ (the service is opencode-guest-NAME)
  --telegram-id ID       their numeric Telegram user ID
  --repo URL             clone this repository as their copy of the project (skipped if --dir already exists)
  --dir PATH             their project folder (default: ~/opencode-guests/NAME/<repository name>)
  --image IMAGE          container image (default: localhost/opencode-guest:latest)
  --port PORT            loopback port for their OpenCode (default: the first free one from 4101)
  --claude-token-file F  file holding a Claude token for them (from `claude setup-token`); asked for if not given
  --github-token-file F  file holding a GitHub token limited to their repository; asked for if not given
  --key-from VAR=FILE    another variable their OpenCode needs (such as OPENAI_API_KEY), its value read from FILE (repeatable)
  --git-name NAME        name on their commits
  --git-email EMAIL      email on their commits
  --memory SIZE          memory limit (default 4g)
  --cpus N               CPU limit (default 2)
  --pids N               process limit (default 1024)
  --update               the person exists: rewrite their service, keep their password and tokens
  --no-prompt            never ask for tokens (for scripts)
EOF
}

name="" tg_id="" repo="" dir="" image="localhost/opencode-guest:latest" port="" claude_file="" github_file=""
git_name="" git_email="" memory="4g" cpus="2" pids="1024" update=0 prompt=1
extra_secrets=()
while (($#)); do
    case "$1" in
        --name) name="${2:?}"; shift 2 ;;
        --telegram-id) tg_id="${2:?}"; shift 2 ;;
        --repo) repo="${2:?}"; shift 2 ;;
        --dir) dir="${2:?}"; shift 2 ;;
        --image) image="${2:?}"; shift 2 ;;
        --port) port="${2:?}"; shift 2 ;;
        --claude-token-file) claude_file="${2:?}"; shift 2 ;;
        --github-token-file) github_file="${2:?}"; shift 2 ;;
        --key-from) extra_secrets+=("${2:?}"); shift 2 ;;
        --git-name) git_name="${2:?}"; shift 2 ;;
        --git-email) git_email="${2:?}"; shift 2 ;;
        --memory) memory="${2:?}"; shift 2 ;;
        --cpus) cpus="${2:?}"; shift 2 ;;
        --pids) pids="${2:?}"; shift 2 ;;
        --update) update=1; shift ;;
        --no-prompt) prompt=0; shift ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; die "unknown option $1" ;;
    esac
done

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
template="$here/person.container.in"
[[ -f "$template" ]] || die "missing $template"

# --- What we were given -----------------------------------------------------------------------------------------------
[[ -n "$name" && -n "$tg_id" ]] || { usage >&2; die "--name and --telegram-id are required"; }
# No "-": secret names are "<container>-<kind>", so a name with "-" could pick up another person's secrets.
[[ "$name" =~ ^[a-z0-9][a-z0-9_]{0,31}$ ]] || die "--name: lowercase letters, digits and _ only, at most 32"
[[ "$tg_id" =~ ^[0-9]{1,15}$ ]] || die "--telegram-id must be the numeric Telegram user ID"
[[ "$memory" =~ ^[0-9]+[kmgKMG]?$ ]] || die "--memory: a size such as 4g"
[[ "$cpus" =~ ^[0-9]+(\.[0-9]+)?$ ]] || die "--cpus: a number such as 2"
[[ "$pids" =~ ^[0-9]+$ ]] || die "--pids: a whole number"
[[ "$image" =~ ^[A-Za-z0-9._/:@-]+$ ]] || die "--image: unexpected characters"
[[ -z "$git_name" || "$git_name" =~ ^[A-Za-z0-9\ ._-]+$ ]] || die "--git-name: letters, digits, spaces, . _ - only"
[[ -z "$git_email" || "$git_email" =~ ^[A-Za-z0-9._+-]+@[A-Za-z0-9.-]+$ ]] || die "--git-email doesn't look like one"
if [[ -n "$repo" ]] && ! [[ "$repo" =~ ^(https://|ssh://)[A-Za-z0-9._~:/@%+-]+$ || "$repo" =~ ^git@[A-Za-z0-9.-]+:[A-Za-z0-9._~/+-]+$ ]]; then
    # A path on this PC would share git objects with your own repository (and make it their origin).
    die "--repo must be a URL (https://..., ssh://... or git@host:...), not a folder on this PC"
fi
[[ $EUID -ne 0 ]] || die "run this as yourself, not root: the containers are rootless"

container="opencode-guest-$name"
units="${XDG_CONFIG_HOME:-$HOME/.config}/containers/systemd"
unit_file="$units/$container.container"
creds="${XDG_CONFIG_HOME:-$HOME/.config}/opencode-telegram/credentials"
dropins="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/opencode-telegram.service.d"

if [[ -f "$unit_file" && $update -eq 0 ]]; then
    die "$name already has a container ($unit_file). Use --update to change it, or remove-person.sh first."
fi
if [[ ! -f "$unit_file" && $update -eq 1 ]]; then
    die "$name has no container yet; leave out --update"
fi

# --- This PC ----------------------------------------------------------------------------------------------------------
command -v podman >/dev/null || die "podman is not installed: see contrib/podman/README.md, step 1"
command -v systemctl >/dev/null || die "systemd is needed to keep the container running"
command -v curl >/dev/null || die "curl is needed to check the container answers"
podman_version="$(podman version --format '{{.Client.Version}}' 2>/dev/null || true)"
IFS=. read -r pv_major pv_minor _ <<<"${podman_version:-0.0}"
if (( pv_major < 4 || (pv_major == 4 && pv_minor < 4) )); then
    die "Podman ${podman_version:-?} is too old: 4.4 or newer is needed (for systemd units made from .container files)"
fi
command -v pasta >/dev/null || die "pasta (package passt) is not installed: see contrib/podman/README.md, step 1"
if [[ "$(podman info --format '{{.Host.Security.Rootless}}' 2>/dev/null)" != "true" ]]; then
    die "podman is not running rootless for this user"
fi
podman image exists "$image" || die "image $image not found: build it first (README, step 2)"
if [[ "$(loginctl show-user "$USER" --property=Linger --value 2>/dev/null || true)" != "yes" ]]; then
    say "Note: your user services stop when you log out. To keep them (and the bot) running, once:"
    say "  sudo loginctl enable-linger $USER"
fi

# --- Their folder -----------------------------------------------------------------------------------------------------
# The container takes ownership of every file in this folder (:U), so it must never be one of yours.
current_dir=""
[[ $update -eq 1 ]] && current_dir="$(sed -n 's/^WorkingDir=//p' "$unit_file")"
guests_root="$(realpath -m "$HOME/opencode-guests/$name")"
if [[ -z "$dir" ]]; then
    if [[ $update -eq 1 ]]; then
        dir="$current_dir"
    else
        [[ -n "$repo" ]] || die "give --repo (to clone their copy) or --dir (an existing folder of theirs)"
        base="$(basename "${repo%.git}")"
        dir="$guests_root/$base"
    fi
fi
dir="${dir/#\~/$HOME}"
[[ "$dir" == /* ]] || die "--dir must be an absolute path"
dir="$(realpath -m -- "$dir")"
[[ "$dir" =~ ^[A-Za-z0-9._/-]+$ ]] || die "--dir: letters, digits, . _ - and / only (no spaces)"
home="$(realpath -m "$HOME")"
[[ "$dir" =~ ^/[^/]+/[^/]+ ]] || die "--dir can't be a top-level folder"
case "$home/" in "$dir"/*) die "--dir can't be your home folder or a folder above it" ;; esac
case "$dir/" in "$home"/.*) die "--dir can't be inside a hidden folder in your home" ;; esac
for own in "${XDG_CONFIG_HOME:-}" "${XDG_DATA_HOME:-}" "${XDG_STATE_HOME:-}"; do
    [[ -n "$own" ]] || continue
    own="$(realpath -m "$own")"
    case "$dir/" in "$own"/*) die "--dir can't be inside $own" ;; esac
    case "$own/" in "$dir"/*) die "--dir can't contain $own" ;; esac
done
if git -C "$(dirname "$dir")" rev-parse --show-toplevel >/dev/null 2>&1; then
    die "$(dirname "$dir") is inside a git repository: give them a folder outside your own projects"
fi
if [[ -e "$dir" ]]; then
    # An existing folder is theirs only if it is where this script puts their folders (or already their folder).
    case "$dir/" in
        "$guests_root"/?*) ;;
        *) [[ "$dir" == "$current_dir" ]] \
            || die "$dir already exists outside $guests_root: the container would take over every file in it. Give a new folder, or clone it again from its URL (git clone --no-local) under $guests_root" ;;
    esac
    # A plain local `git clone` shares object files with the repository it came from (hard links, or an alternates
    # file), and the container would take ownership of those shared files too.
    if [[ "$dir" != "$current_dir" ]]; then
        shared="$(find "$dir" -xdev -type f -links +1 -print -quit 2>/dev/null || true)"
        [[ -z "$shared" ]] || die "$dir shares files with another folder on this PC (such as $shared): clone it again from its URL (git clone --no-local)"
        alt="$(find "$dir" -xdev -type f -path '*/objects/info/alternates' -print -quit 2>/dev/null || true)"
        [[ -z "$alt" ]] || die "$dir borrows git objects from another repository ($alt): clone it again from its URL (git clone --no-local)"
    fi
else
    [[ -n "$repo" ]] || die "$dir doesn't exist and no --repo was given to clone into it"
    mkdir -p "$(dirname "$dir")"
    say "Cloning $repo into $dir ..."
    # A fresh clone, before their agent has ever touched it: nothing in it runs as you. --no-local: never share
    # object files with another repository on this PC.
    git clone --no-local -- "$repo" "$dir"
fi

# --- Port -------------------------------------------------------------------------------------------------------------
taken_ports() {
    ss -Hltn 2>/dev/null | awk '{print $4}' | sed 's/.*://'
    sed -n 's/^PublishPort=127\.0\.0\.1:\([0-9]*\):.*/\1/p' "$units"/opencode-guest-*.container 2>/dev/null || true
}
if [[ -z "$port" && $update -eq 1 ]]; then
    port="$(sed -n 's/^PublishPort=127\.0\.0\.1:\([0-9]*\):.*/\1/p' "$unit_file")"
fi
if [[ -z "$port" ]]; then
    taken="$(taken_ports | sort -u)"
    port=4101
    while grep -qx "$port" <<<"$taken"; do port=$((port + 1)); done
fi
if ! [[ "$port" =~ ^[0-9]+$ ]] || (( port <= 1024 || port >= 65536 )); then
    die "--port must be between 1025 and 65535"
fi

# --- Secrets ----------------------------------------------------------------------------------------------------------
secret_exists() { podman secret inspect "$1" >/dev/null 2>&1; }
# Reads a secret's value from a file or, if allowed, from the terminal without echoing it; prints nothing to skip.
value_from() {
    local file="$1" question="$2" v=""
    if [[ -n "$file" ]]; then
        file="${file/#\~/$HOME}"
        [[ -r "$file" ]] || die "can't read $file"
        v="$(tr -d '\r\n' <"$file")"
    elif [[ $prompt -eq 1 && -t 0 ]]; then
        read -r -s -p "$question (Enter to skip): " v
        printf '\n' >&2
    fi
    printf '%s' "$v"
}
put_secret() { # name value
    if secret_exists "$1"; then podman secret rm "$1" >/dev/null; fi
    printf '%s' "$2" | podman secret create "$1" - >/dev/null
}

# The password: a Podman secret for their container, and the bridge's copy of it. Both are made together, before the
# service starts, so a failed start can't leave one without the other; if either is missing, both are made again.
cred_name="opencode-password-$tg_id"
password=""
password_changed=0
if ! secret_exists "$container-password" || [[ ! -f "$creds/$cred_name" && ! -f "$creds/$cred_name.cred" ]]; then
    password="$(head -c 48 /dev/urandom | base64 | tr -dc 'A-Za-z0-9' | head -c 40)"
    put_secret "$container-password" "$password"
    password_changed=1
    mkdir -p "$creds"
    chmod 700 "$creds"
    rm -f "$creds/$cred_name" "$creds/$cred_name.cred" "$dropins/$container.conf"
    if compgen -G "$creds/*.cred" >/dev/null && command -v systemd-creds >/dev/null \
        && printf '%s' "$password" | systemd-creds encrypt --user --name="$cred_name" - "$creds/$cred_name.cred" 2>/dev/null; then
        chmod 600 "$creds/$cred_name.cred"
        mkdir -p "$dropins"
        printf '[Service]\nLoadCredentialEncrypted=%s:%s\n' "$cred_name" "$creds/$cred_name.cred" \
            >"$dropins/$container.conf"
        say "Saved the bridge's copy of the password encrypted: $creds/$cred_name.cred"
        say "  (passed to the bridge by $dropins/$container.conf)"
    else
        (umask 077 && printf '%s' "$password" >"$creds/$cred_name")
        say "Saved the bridge's copy of the password: $creds/$cred_name (only you can read it)"
    fi
fi

claude_token="$(value_from "$claude_file" "Claude token for $name (from 'claude setup-token')")"
[[ -z "$claude_token" ]] || put_secret "$container-claude" "$claude_token"
github_token="$(value_from "$github_file" "GitHub token for $name (limited to their repository)")"
[[ -z "$github_token" ]] || put_secret "$container-github" "$github_token"
for pair in "${extra_secrets[@]}"; do
    var="${pair%%=*}"
    file="${pair#*=}"
    [[ "$var" =~ ^[A-Z][A-Z0-9_]{0,63}$ && "$pair" == *=* ]] || die "--key-from: VAR=FILE, VAR in capitals"
    case "$var" in
        OPENCODE_PASSWORD|OPENCODE_SERVER_PASSWORD|HOME|PATH|LD_*) die "--key-from: $var can't be set this way" ;;
    esac
    put_secret "$container-env-$var" "$(value_from "$file" "")"
done
claude_token="" github_token=""

# Every secret of theirs becomes a variable in their container.
secret_lines=""
while read -r s; do
    case "$s" in
        "$container-claude") target="CLAUDE_CODE_OAUTH_TOKEN" ;;
        "$container-github") target="GH_TOKEN" ;;
        "$container-env-"*) target="${s#"$container-env-"}" ;;
        *) continue ;;
    esac
    [[ "$target" =~ ^[A-Z][A-Z0-9_]{0,63}$ ]] || continue
    secret_lines+="Secret=$s,type=env,target=$target"$'\n'
done < <(podman secret ls --format '{{.Name}}' | sort)

env_lines=""
[[ -z "$git_name" ]] || env_lines+="Environment=\"GIT_AUTHOR_NAME=$git_name\" \"GIT_COMMITTER_NAME=$git_name\""$'\n'
[[ -z "$git_email" ]] || env_lines+="Environment=GIT_AUTHOR_EMAIL=$git_email GIT_COMMITTER_EMAIL=$git_email"$'\n'

# --- The service ------------------------------------------------------------------------------------------------------
mkdir -p "$units"
tmp="$(mktemp)"
trap 'rm -f "$tmp"' EXIT
while IFS= read -r line; do
    case "$line" in
        "@SECRET_LINES@") printf '%s' "$secret_lines" ;;
        "@ENV_LINES@") printf '%s' "$env_lines" ;;
        *)
            line="${line//@NAME@/$name}"
            line="${line//@CONTAINER@/$container}"
            line="${line//@IMAGE@/$image}"
            line="${line//@PORT@/$port}"
            line="${line//@PROJECT_DIR@/$dir}"
            line="${line//@MEMORY@/$memory}"
            line="${line//@CPUS@/$cpus}"
            line="${line//@PIDS@/$pids}"
            printf '%s\n' "$line"
            ;;
    esac
done <"$template" >"$tmp"
install -m 0644 "$tmp" "$unit_file"

systemctl --user daemon-reload
systemctl --user restart "$container.service"

# --- Check it answers -------------------------------------------------------------------------------------------------
say "Waiting for $name's OpenCode on 127.0.0.1:$port ..."
code=""
for _ in $(seq 1 60); do
    code="$(curl -s -o /dev/null -w '%{http_code}' --noproxy '*' "http://127.0.0.1:$port/api/agent" || true)"
    [[ "$code" == 401 ]] && break
    sleep 2
done
if [[ "$code" != 401 ]]; then
    say "It hasn't answered yet. See what it says with:  journalctl --user -u $container -n 50"
    exit 1
fi
if [[ -n "$password" ]]; then
    ok="$(curl -s -o /dev/null -w '%{http_code}' --noproxy '*' -u "opencode:$password" "http://127.0.0.1:$port/api/agent")"
    [[ "$ok" == 200 ]] || die "it answers but refused the new password (HTTP $ok)"
fi
password=""
say "It's running, and it asks for a password."

if [[ $update -eq 1 && $password_changed -eq 1 ]]; then
    say "Their password was made again: restart the bridge so it uses the new one:"
    say "  systemctl --user daemon-reload && systemctl --user restart opencode-telegram"
fi
if [[ $update -eq 0 ]]; then
    cat <<EOF

Last step: add $name to the bridge's config (config.toml), then restart the bridge:

  systemctl --user daemon-reload && systemctl --user restart opencode-telegram


[[telegram.users]]
id = $tg_id
name = "$name"
role = "admin"
project_dir = "$dir"
opencode_url = "http://127.0.0.1:$port"
container = "$container"
providers = ["claude-agent"]   # the providers you gave them a token for
build = "full"                 # what their agent may do inside their container (none, edits, full)

Then check everything with: opencode-telegram doctor
EOF
fi
