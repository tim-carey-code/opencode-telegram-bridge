# A container for everyone but you

When you share your bot, every other person gets their own OpenCode in their own container. Their agent works
in its own copy of the project and can't see your files, your logins or your other projects. You stay as you are:
your own OpenCode keeps running as you, unchanged.

This folder has everything for it:

| File | What it is |
| --- | --- |
| `Containerfile` | The image: OpenCode, the Claude Code CLI (for the `claude-agent` provider), git, gh, ripgrep, Python, build tools |
| `extras/godot.Containerfile` | The same plus Godot, for Godot projects. Add your own `extras/<name>.Containerfile` the same way |
| `person.container.in` | The template for each person's systemd service (a Podman "Quadlet" file) |
| `new-person.sh` | Sets a person up: their copy of the project, password, tokens, service. Prints the config lines to add |
| `update.sh` | Rebuilds the images (new OpenCode, security updates) and restarts everyone's container |
| `remove-person.sh` | Takes a person's container away |
| `smoke-test.sh` | Checks an image runs locked down (CI runs it on every change here) |

Run everything as yourself, not with `sudo`, except where a step says so. The containers run "rootless": they
belong to your user, not to the system.

## 1. Install Podman

You need Podman 4.4 or newer and `pasta` (the package is called `passt`).

| Your Linux | Command |
| --- | --- |
| Ubuntu 24.04 or newer, Debian 12 or newer, Linux Mint 22 | `sudo apt install podman passt` |
| Fedora | `sudo dnf install podman passt` (usually already there) |
| Arch, Manjaro, EndeavourOS | `sudo pacman -S podman passt` |
| openSUSE | `sudo zypper install podman passt` |

Older Ubuntu releases (22.04) ship Podman 3.4, which is too old. Upgrade the system first.

Then check it:

```sh
podman --version                                   # 4.4 or newer
podman info --format '{{.Host.Security.Rootless}}' # true
podman run --rm docker.io/library/hello-world      # prints "Hello from Docker!"
```

If the last command fails with something about `newuidmap` or "subuid", give your user an ID range, then try again:

```sh
sudo usermod --add-subuids 100000-165535 --add-subgids 100000-165535 "$USER"
podman system migrate
```

Let your services keep running when you're logged out (the bot probably already needs this):

```sh
sudo loginctl enable-linger "$USER"
```

## 2. Build the image

From the bridge's folder:

```sh
podman build -t localhost/opencode-guest:latest contrib/podman
```

This takes a few minutes. For a Godot project, build the Godot image on top of it as well:

```sh
podman build -t localhost/opencode-guest-godot:latest -f contrib/podman/extras/godot.Containerfile contrib/podman
```

The Godot version is set at the top of `extras/godot.Containerfile` (4.7.2 now). Keep it the same as the one the
project uses (its CI workflow or `project.godot`). The agent can then import the project and run its tests
headless, the way CI does:

```sh
godot --headless --path . --import
godot --headless --path . -s res://addons/gdUnit4/bin/GdUnitCmdTool.gd -a res://tests --ignoreHeadlessMode -c
```

## 3. Get their tokens ready

The container gets only the credentials you give it. Their agent can read every one of them (it has a shell in
there), so give each person their own, ones you can cap and revoke, never your main keys.

- **Claude**, for the `claude-agent` provider: run `claude setup-token` on your PC and save the token it prints in a
  file, such as `~/sam-claude-token` (`chmod 600` it). It runs on your Claude plan.
  Two things to know before you do this:
  - Anthropic's consumer terms are written for the account holder's own use, so letting someone else use your plan
    this way may break them. Decide that for yourself.
  - As of this writing there is no way to revoke one setup-token on its own
    ([open request](https://github.com/anthropics/claude-code/issues/57400)), and it lasts a year. Removing their
    container stops the bot using it, but a copy their agent made would keep working.

  The safer choice is an API key with a spending limit, which you can revoke at any time (`--key-from`, below).
- **GitHub**, so their agent can push branches and open pull requests: on github.com go to Settings > Developer
  settings > Personal access tokens > Fine-grained tokens. Create one with these settings:
  - **Resource owner:** you.
  - **Repository access:** only the one repository.
  - **Permissions:** Contents (read and write), Pull requests (read and write), Metadata (read).

  Set an expiry date. Protect `main` with a ruleset that requires a pull request, so the token can't push to it.
  The token can still push, delete or force-push any branch the ruleset doesn't cover, and make tags and
  releases. To limit that, add the ruleset to all branches except the ones their agent works on.
- **Other providers** (OpenAI, OpenRouter...): make a key just for them with a spending limit, save it in a file,
  and pass it with the `--key-from` option: the variable's name (such as `OPENAI_API_KEY`), `=`, and the file's path.

## 4. Give them a container

```sh
contrib/podman/new-person.sh --name sam --telegram-id 123456789 \
    --repo https://github.com/you/your-project \
    --image localhost/opencode-guest-godot:latest \
    --claude-token-file ~/sam-claude-token --github-token-file ~/sam-github-token
```

It does all of this:

1. It clones the repository from its URL into `~/opencode-guests/sam/your-project`. That is their own copy. It
   refuses a folder on your PC as `--repo`, and a `--dir` that already exists outside `~/opencode-guests/sam/`,
   because the container takes over every file in their folder.
2. It makes a password that only the bridge and their container know.
3. It stores the tokens as Podman secrets (`podman secret ls`), in Podman's own storage that only your user can
   read, never in a file in a project.
4. It starts the service `opencode-guest-sam`, which comes back by itself after a crash or a reboot.
5. It checks the container answers.

The token files can be deleted afterwards. If you leave out the token files, it asks for the tokens without showing
what you type. If the repository uses Git LFS and `git-lfs` isn't installed on your PC, run
`podman exec opencode-guest-sam git lfs pull` once.

It ends by printing a `[[telegram.users]]` block. Put it in the bridge's `config.toml` in place of their old entry,
set `providers` and `build`, then:

```sh
systemctl --user daemon-reload && systemctl --user restart opencode-telegram
opencode-telegram doctor
```

They keep chatting with the bot exactly as before. If their container ever stops answering, their messages wait,
and both of you get one message about it.

## Updating

When OpenCode or Claude Code has a new version, check that the bridge supports it (its release notes), then:

```sh
contrib/podman/update.sh --opencode 2.4.7 --claude-code 2.1.400
```

Run `update.sh` with no options now and then for security updates. It keeps the old images as `:previous`, so you
can go back (the script's first lines say how). Run it when nobody is in the middle of a turn: a restart stops a
running turn.

`update.sh` doesn't rewrite people's service files. When a new version of this kit changes `person.container.in`,
run `new-person.sh --update` for each person to bring their service up to date.

To change one person's service (a different image, more memory, a new token), run `new-person.sh` again with
`--update` and the options to change, for example `--update --memory 6g`. Their password and the tokens you don't
pass again are kept.

## Taking a container away

```sh
contrib/podman/remove-person.sh --name sam --telegram-id 123456789
```

This stops the container and deletes its service, its tokens and its password. Their folder and their container
home (sessions, settings) are kept unless you add `--delete-folder` and `--delete-home`. Then remove their entry
from `config.toml`, restart the bridge, and revoke the tokens you gave them.

## What their container can and can't do

**Can:**
- read and change their own project folder;
- run commands, builds and tests in there;
- use the internet;
- use the tokens you gave it;
- reach other computers on your home network (a later version may block this).

**Can't:**
- see your files, your home folder, your other projects or anyone else's container;
- use your `gh` login, SSH keys or the bridge's credentials;
- reach anything on your PC that listens only on 127.0.0.1, such as your own OpenCode or the other containers;
- become root, or change anything outside its two folders: the system files are read-only, and it has no
  privileges to gain;
- use more than 4 GB of memory, 2 CPUs or 1024 processes, so it can't freeze your PC.

The files in their folder belong to a user ID that only exists inside the container, so your own account can't
change them directly. To look inside, use `podman unshare ls -la ~/opencode-guests/sam`. To edit there, use
`podman unshare`.

Their agent can control its own OpenCode (it can read the password, which is in its environment). That is fine,
because that OpenCode only has their folder. The bridge treats whatever comes back from it as untrusted.

## When something's wrong

| Problem | Try |
| --- | --- |
| Is it running? | `systemctl --user status opencode-guest-sam` |
| What did it say? | `journalctl --user -u opencode-guest-sam -n 50` |
| Restart it | `systemctl --user restart opencode-guest-sam` |
| A shell inside, as their agent sees it | `podman exec -it opencode-guest-sam bash` |
| Check the image | `contrib/podman/smoke-test.sh localhost/opencode-guest:latest` |
| "Resource limits are not supported" warning | Your system still uses cgroups v1. The limits then don't apply. Most current distributions use v2. |
