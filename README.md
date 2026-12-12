# opencode-telegram-bridge

A small Rust program that lets you send prompts to [OpenCode](https://opencode.ai) from a private Telegram bot.
Anyone can run it: you create your own bot with @BotFather, run it on your own Linux machine next to your own
OpenCode, and it uses whatever model plans and API keys you have connected to OpenCode. Nothing is hosted or
shared; the author never sees your bot, prompts or keys. Released under the [MIT license](LICENSE).
It runs on the same Linux machine as the OpenCode V2 service and talks to it over loopback. Every new session
starts read-only (plan mode), and you can run several sessions side by side.

- Long polling only, so there is no public listener.
- Only people you configure are accepted: the owner (your numeric Telegram user ID) and any admins you add, in
  their own private chat with the bot, or in group chats you list in the config. Everyone else is ignored.
- Every prompt is written to a local SQLite queue before it is acknowledged. Each session runs one turn at a time,
  in arrival order, and up to `max_parallel` sessions run at once. Each prompt carries a stable OpenCode message ID,
  so retries and restarts never submit it twice.
- Telegram's servers see every prompt and answer: bot chats are not end-to-end encrypted. Don't send what you
  would not put through a cloud service.


## Coding backend: Claude Code or OpenCode

`[opencode] backend` picks what runs the coding sessions. `"claude_code"` (the default) runs the `claude` CLI once per
prompt (`claude -p --resume`, in the session's folder, one turn per session at a time) with your own Claude Code login;
the bridge starts a small loopback-only service for it, so everything else in the bridge works unchanged. `"opencode"`
uses an OpenCode V2 service at `opencode.url`, as before. Set `claude_command` to name the CLI if it isn't `claude` on PATH.

The permission fence is the same list of rules, translated for Claude Code: only the tools the rules allow are offered
(`--tools`), anything else is refused (`dontAsk`, so nothing waits for a tap), `.env`/key/credential files can't be read
and dot files can't be edited at the edits-only admin level, extra folders come only from `external_dirs`, and
project and user settings files, MCP servers, subagents and web tools are never loaded. Models are listed under the
`claude-agent` provider (`opus`, `sonnet`, `haiku`, `fable`; effort levels low to max). Not available with Claude Code:
`/undo`. The sessions' history is kept in `claude-code/` next to the database.

## Telegram commands

**18 commands**, in five groups (`/help` lists them that way): *Work* (`/ask`, `/btw`, `/spawn`, `/new`), *See*
(`/status`, `/sessions`, `/usage`), *Control* (`/stop`, `/cancel`, `/retry`, `/undo`, `/compact`), *Settings*
(`/project`, `/mode`, `/model`, `/effort`) and *Schedules* (`/schedule`), plus `/help`. Every older name still works,
exactly as before, as an alias: `/code` (= `/ask`), `/issue` (= `/spawn #N`), `/queue` and `/dashboard` (= the queue and
the dashboard, in the `/status` group), `/models`, `/projects`, `/schedules`, `/unschedule`, `/session` and `/start`.

Telegram's "/" menu is short for everyone but the owner: **ask, new, status, stop, help** in groups and for admins, and
all 18 only in the owner's private chat. The menu only hides commands from the list; each command still checks who
runs it. `/help` starts with a table of where your messages go (private chat or group, owner or admin, chat model on or
off), so nothing depends on guessing. The same table, in code, is `src/bridge/registry.rs`.

| Input | Behaviour |
| --- | --- |
| `/ask <prompt>` (or `/code`) | Same as plain text; the reliable way to prompt the bot in a group. With the [local chat model](#local-chat-model) on, it is the way to send a prompt to OpenCode. |
| Plain text | Queued, then acknowledged with how many prompts are ahead. The final answer comes back as plain text, split into Telegram-sized messages. |
| Photo or file | Sent to the session with its caption as the prompt (see [Photos and files](#photos-and-files)). An album becomes one prompt. |
| `/btw <question>` | Side question answered from the session's current context with `POST /api/session/{id}/generate`. Nothing is added to the session history or the queue. It cannot see work from prompts still in the queue. |
| `/spawn <prompt>` | Runs the prompt in a brand-new session, alongside the others (see *Parallel sessions*). |
| Reply to a bot message | Continues the session that message came from, even if another session is current. |
| `/status` | Whether the current session's turn is running and how many prompts wait, plus any other sessions with work; then who you are, the project, branch, session, model and effort, and the bridge's version, uptime and OpenCode connection. The folder path and the branch's open PR are shown only to the owner in a private chat. |
| `/stop [all]` | Interrupts the current session's turn (or the only running one); `/stop all` interrupts every running turn, and `/stop` as a reply to a session's message interrupts that session. A session's next prompt starts once OpenCode records the turn's end. |
| `/new` | Starts a fresh session for your next prompts. Prompts already queued stay in their sessions. |
| `/queue` | Lists the running prompts and the waiting ones, numbered, with their session when several have work. |
| `/cancel <n>` | Drops waiting prompt *n* from `/queue` before it runs. |
| `/retry` | Queues the last finished prompt again. |
| `/models [filter]` | Without a filter, a card with buttons: tap a provider, then a model (paged, current one ✅) to switch to it. With a filter, lists the models OpenCode has available, grouped by provider, with the current one marked ✅. `anthropic` models bill your API key; `claude-agent` models run through your Claude Code login and use your Claude plan. A filter narrows it (`/models anthropic`, `/models haiku`); a very long list shows a count per provider instead. |
| `/sessions [n]` | Lists this project's Telegram sessions, with a number button per session, (newest activity first, current one ✅) or switches to session `n`. OpenCode titles a session from its first prompt. Sessions created elsewhere, such as in the TUI, are not listed, since they may use a write-capable agent. **✖ Close a session…** (pick one, then confirm) stops its running turn, drops its waiting prompts and archives it through OpenCode: it disappears from `/sessions` but its history stays, and you can still open it in OpenCode. If it was your current session you move to your newest other one (or a fresh one). Everyone closes only their own sessions. |
| `/model [name\|default]` | Shows the session's model, or switches it by `provider/model` or a unique part of the name (`/model haiku`). Persists across restarts; `default` returns to the configured model. |
| `/effort [level\|default]` | Without a level, a card with a button per level. Otherwise sets reasoning effort (the model's variant, such as `low`, `medium`, `high`, `xhigh`, `max`). |
| `/mode [plan\|build]` | Switches the current session between read-only **plan** (the default, and what every new session starts in) and **build**. Build asks for a confirmation tap first. `/mode` shows buttons, `/mode build` goes straight to the confirmation, and `/status` and `/sessions` show which sessions are in build. See [Build mode](#build-mode). |
| `/schedule in 30m\|every 2h\|daily 09:00 <prompt>` | Owner only. Runs the prompt later or repeatedly (times are UTC; repeats are at least 5 minutes apart; at most 10 schedules). Each schedule has its own read-only plan session in the project it was created in, and answers come back as a reply to the `/schedule` message. If the bot was off, a due schedule runs once, not once per missed slot, and a run is skipped while the previous one is still waiting or running. |
| `/schedules`, `/unschedule <n>` | List the schedules, or remove one (its session and history are kept). |
| `/dashboard` | One message with your sessions (what each is doing, plan or build, model and effort), the queue and the last few errors. Under it, one button row switches between **Status**, **Queue** and **Dashboard** (the same card as `/status` and `/queue`), and **🔄 Refresh** updates the view in place. You see everyone's queue; an admin sees only their own sessions, queue and errors. File paths in errors are cut down to `.` or `<path>`. |
| `/undo` | Owner only, build sessions only. Puts back the files the last **build** turn changed (files it created are removed, files it deleted come back) and removes that turn from the session, using OpenCode's snapshots. OpenCode's own revert overwrites without looking, so the bot refuses unless it is safe: the turn is the session's very last message, nobody else ran a prompt or used an OpenCode session in that folder since the turn started, and every file the turn changed still has exactly the content it had when the turn ended. The card lists exactly those files and needs a tap; the checks run again at the tap. It can't be undone, and it works one turn at a time, newest first. |
| `/usage` | Tokens and cost for today and the last 7 days (UTC), per model; you also see it per person, but only in your private chat (never in a group). An admin sees only their own sessions. The numbers are what OpenCode records per reply: plan-based models (claude-agent) usually report $0, and `/btw` questions and automatic session titles are not included. |
| `/spawn #12` (or `/spawn 12`) | Owner only, like `/spawn <prompt>`. When the argument is just an issue number, the new session becomes your current one (`/sessions` takes you back) and is seeded with that GitHub issue (title and body) of the current project, read through the `gh` CLI that is already logged in on your PC; no GitHub token is stored by the bot. It starts read-only unless the issue's author is in `build_issues_from` (see [Build mode](#build-mode)). The issue text is passed as untrusted data. Needs `gh` installed and logged in. `/issue 12` still works as a hidden alias. Any other text after `/spawn` is a normal prompt. |
| Open a pull request (button) | Owner only. After a build turn that left changes, the bot lists **every** changed file (untracked folders expanded, ignored files never) and any files **left out because they look secret**: by name (`.env`, keys, tokens, databases) or by content (private keys, well-known token formats, `NAME=value` lines that look like real secrets). The content check is a safety net that can miss things, so keep real secrets in `.gitignore`. Before pushing it also checks that the finished commit holds exactly the files the card listed. Only your tap does anything, and only if the folder still holds exactly what the card showed and no turn is queued or running. It then commits exactly the listed files on top of the current commit in a temporary index, pushes that as a new `telegram/<time>` branch and opens a pull request with the logged-in `gh`, against the repository's default branch (or the branch set for the project in `[opencode.pr_base]`), not the branch your folder has checked out. The card names that branch and warns when your folder's branch has commits that aren't on it (they would be in the PR too) or is behind it. Your working folder, index and checked-out branch are never touched, so a failed push loses nothing and the error names the branch. The title and description are written from the session's own work (following the repository's `.github/pull_request_template.md` if it has one), previewed on the card (title, `Closes` line and the first few lines; **Show full text** sends exactly what will be posted, plus every file when the card's list had to be cut short), and become the PR description; `Closes #N` is added only for a known issue, and the PR opens as a draft. New or edited files that were already like that before the session started (leftovers of earlier work) are shown as not included, and no card is offered when the branch already has an open PR. More than 60 files is refused. The bot reports CI in the chat for up to 30 minutes (and says so when the repository has no CI). If the folder is also an admin's project, the card says the list may include their edits. |
| `/compact` | Asks OpenCode to summarise the session's history before the next prompt. |
| `/projects` | Lists the configured projects as buttons; tap one to switch. Owner only. |
| `/project [name]` | Shows the current project, or switches to one by name. Each project keeps its own session. |

## Parallel sessions

Every prompt belongs to a session: plain text goes to the current one, a reply goes to the session of the message you
replied to, and `/spawn <prompt>` starts a new one. Each session runs its prompts one at a time, in order, so a
follow-up always sees the answer before it. Different sessions run at the same time, up to `opencode.max_parallel`
(default 3); more wait for a free slot. Acknowledgements of queued prompts (plain text, `/ask`, files, a confirmed chat card) and every answer from OpenCode carry a short "where
am I" line, `📁 project · 🔨 build · 🧵 “session title”` (📝 plan for read-only), so you can see where a prompt runs.
It uses names, never folders; an admin's line leaves out the project because they have only
one, and in a group it shows no title and names only the project that group is tied to. 📝 plan or 🔨 build is what the prompt will run as. The title is the one OpenCode writes from the first prompt, shown as plain text. If OpenCode is slow to answer, the line is skipped for 30 seconds. Answers from the chat model end with `💬 chat model`
instead, so you can tell who answered. Sessions start read-only; if you put several in build mode, their parallel turns can edit the same files.
Each running session uses your model quota at the same time.

Buttons obey the same rules as commands: only the person a card belongs to can use it (the owner, or an admin for their own cards), in their private chat or an allowed group. A card stops working once used. A tap that switches your project or session (the `/projects` and `/sessions` buttons, a chat assistant's confirm cards, "Yes, build", closing your current session) is handled before the next message, so a message sent right after it goes to the new place. Send
the command again for a fresh one.

## Photos and files

Send a photo, an album or a file, with or without a caption, and it goes to the session with the caption as the
prompt. In a group, put the @mention or `/ask` in the caption, or send it as a reply to the bot; for an album, the
mention on any one part is enough. A reply to one of the bot's answers continues that answer's session, as with text.

| Accepted | Limit |
| --- | --- |
| Photos and images: JPEG, PNG, WebP, GIF | 10 MB each, at most 12,000 pixels per side and 50 megapixels |
| PDFs | 10 MB each |
| UTF-8 text files (code, Markdown, CSV, JSON, logs, …) | 256 KB each |
| Per message (an album holds up to 10) | 10 files, 20 MB together |

The type is decided from the file's bytes, never from its name or the type Telegram reports, so a program named
`notes.txt` is refused, and so is a text file whose first bytes OpenCode would take for audio or video (such as
`RIFF…WAVE`, `fLaC` or `…ftyp`). Everything else is refused too: voice messages, audio, video, stickers, GIF animations,
archives, Office documents and executables. When anything in a message or album is refused, **nothing** from it is
queued, and the bot answers with the reason. That includes a video or voice part in an album, and a caption that
starts with another command (`/status`, `/stop`, …). An album part that arrives after the rest was already queued is
queued on its own, never dropped. Downloads stop as soon as a limit is passed.

How files reach the session:

- Only the owner and admins can send them, in the same chats where they may send text. Files from anyone else, or
  not meant for the bot, are never downloaded.
- The bridge downloads each file, checks it, and stores it in its own SQLite database (in your state folder,
  `chmod 600`), together with the prompt, before saying "Queued". The database may not be inside a project folder;
  the bridge refuses to start if it is. No file is written anywhere else, and the file's name is only a label.
- The worker sends the files to OpenCode inline, as `data:` URLs in the prompt's `files`, so the session never
  reads them from disk. That is why they work in read-only plan sessions and for admins fenced to their project:
  no file permission is involved, and nothing is ever run.
- OpenCode hands images and PDFs to the model as attachments and text files as text. If the session's model
  can't read images or PDFs, OpenCode tells the model so and it says so in its answer.
- Files are sent to the model provider, and **OpenCode keeps its own copy of every file in the session's history,
  with no expiry**, like any prompt. The bridge deletes only its own copy, 7 days after the prompt ends; until then
  `/retry` sends the same files again. To remove a file from OpenCode, delete the session there (closing it from `/sessions` only archives it).

## Local chat model

Optionally, plain conversation can go to a small model running on your own machine with [Ollama](https://ollama.com),
so everyday questions don't use your OpenCode plans, while coding, planning and building keep going through OpenCode.
It is off unless you set it up:

```sh
ollama pull qwen3:4b-instruct-2507-q4_K_M
```

```toml
[chat]    # the older name [ollama] still works
enabled = true
model = "qwen3:4b-instruct-2507-q4_K_M"
```

**The routing rule is one line:** with the chat model on, a plain message (no `/command`) chats with it, and
everything that works with OpenCode is explicit: `/ask <prompt>` (or `/code`), any other command (`/spawn`, `/mode`,
`/schedule`, …), a reply to one of OpenCode's answers (which continues that session), or a photo or file. There is no
guessing from the wording of a message, so it is always clear where a message went. With the model off, nothing changes:
plain text is a prompt for OpenCode.

**"Send to OpenCode" button.** Under each chat answer the owner gets a button, **▶ Send to OpenCode (plan,
read-only)**, so a question that turned out to be about the code doesn't have to be retyped. A tap sends *your own
message*, word for word (never anything the model wrote), to a **new read-only plan session** in the current project
(in a group: the project that group is tied to by `telegram.group_projects`; a group without one gets no button), the
same way the chat assistant's `dispatch` does, and the bot says so ("Sent to OpenCode (plan, read-only) in …"). It is
once per button, the owner's tap only, never offered to admins, and not offered for a message with invisible
characters or over 4000 characters (use `/ask`), nor when the assistant already offered a confirm card for that message. If you switch project between asking and tapping, the tap sends nothing and says so. If the bot refuses (three such jobs are already waiting), the button stays.

- The chat model has **no tools** and sees no files, projects, sessions or credentials. Each request holds the
  built-in system prompt, that person's last `history_turns` question-and-answer pairs in that chat, and the new
  message. History is kept in memory only (per person and chat), is cut to fit `context_tokens`, and is forgotten on a
  restart or `/new`.
- If Ollama is down or doesn't have the model, you are told so, and the message is **not** sent to OpenCode instead.
  `doctor` checks that Ollama is reachable and has the model; the bridge also logs it at startup.
- The owner chats by default. Admins keep sending plain messages to OpenCode in their project unless you set
  `for_admins = true` (then they use `/ask` for their project). The URL must be a loopback address.
- **Assistant tools (`tools = true`, owner only).** In your private chat (never for admins; groups below) the chat
  model is told it is your project manager and gets eight small tools. Three only read: `overview` (the same
  sessions, queue and errors as `/dashboard`), `list_projects` (names, not folders) and `recent_activity` (a project's
  latest commits, pull requests and bot sessions, read through `gh` with fixed commands; needs `gh` logged in). You
  don't have to rely on the small model picking that tool: when your message names a project ("what's new in 4th n
  yeet?", matched loosely, names of four or more characters) or asks what has been happening lately, the bridge fetches
  that project's activity itself and puts it in front of the model, clipped and marked as untrusted data. If `gh` isn't
  available the model is told the data is unavailable. Four only *propose*: `ask_opencode` (`/ask`), `start_session` (`/spawn`),
  `stop_work` (`/stop`) and `switch_project` (`/project`). A proposal sends you a card written by the bridge that shows
  the exact action (for a prompt, all of it, at most 1500 characters), and nothing happens until you tap **Confirm**;
  the tap runs the same code as the command. A card works once, one proposal per message, and **Cancel** discards it.
  The model has no file, shell or git access, and what tools return is treated as untrusted text. So a wrong or
  tricked model can at worst put a card in front of you. Example: "have opencode add a --verbose flag" produces a card
  with that prompt; tap Confirm and it is queued as with `/ask`. Small models don't always pick the right tool; `/ask` always works.
- **Auto-dispatch (`tools = true`).** When you ask for work that only needs *reading* ("review prs 429 430 431", "how
  does the sfx loader work?"), the chat model calls `dispatch` and the bridge sends **your message, word for word**, to a
  **new read-only (plan) OpenCode session**, then tells you what it did and in which project: `Sent to OpenCode (plan,
  read-only) in myproject: review prs 429 430 431`. There is no confirmation tap, because a plan session can't edit files, run commands or push, whatever
  your build settings are; a wrong guess by the model only costs a useless answer. The model never writes the prompt.
  Reply to the answer to follow up in that session. Anything that could change something (edit, fix, build, push, stop,
  switch project) still goes through `ask_opencode`/`start_session` and a Confirm card.
  - A plan session has no shell, so when your message names pull requests (`pr 429`, `prs 1 2 3`, `#12`) the bridge
    reads them itself through `gh api` with fixed commands (title, author, description, files and diff, clipped, at most
    five) and appends them below your words as a fenced block marked as data written by others; invisible characters in
    it are shown as `⟦U+XXXX⟧`. A pull request it can't read is listed as such. A link to a pull request counts only
    when it points at the project's own repository.
  - **In a group** the owner can dispatch too (the answer comes back to the group, as with `/ask`), but only in a group
    you tied to a project with `telegram.group_projects = { "<chat id>" = "<project>" }`: the work runs in that
    project, never in the one you last picked in your private chat, and the reply names it. The model gets only
    `dispatch` there: no overview, project list, activity or confirm cards. A pull request whose author has no role in
    the repository (a stranger's) is not passed on in a group; use `/ask` in your private chat for those. A group not
    listed gets no dispatch at all. Admins and other members are unchanged.
  - Limits: one dispatch per message, at most three dispatched jobs waiting or running at once (then you are told to
    wait), messages over 4000 characters or with invisible characters are not dispatched (use `/ask`), and it uses the
    normal queue. If the chat model is down you are told so and nothing is dispatched.
- Replies are produced by a language model and can be wrong; it is told to say so rather than pretend to act.
- **A bigger model through OpenCode (`backend = "opencode"`).** A 4B local model is weak at project context and tools.
  Set `backend = "opencode"` and `model = "provider/model"` (for example `zai-coding-plan/glm-5.3-flash`, a model
  your OpenCode already has) and the same chat, tools, confirmation cards and recent activity use that model instead,
  on your OpenCode subscription, so chatter and dispatching work never spend your coding model. The section is `[chat]`; the
  older name `[ollama]` still works (give only one of them). Ollama stays the default, and neither is a fallback for the other.
  - It uses OpenCode's stateless text generation: one call with the configured model, **no session**, so it can't
    inherit the model you picked with `/model` for coding, has no tools, files or project instructions of its own, and
    shows up in no session list. The bridge keeps its own tool loop: the model asks for a tool with a `TOOL_CALL` line,
    and the bridge runs it exactly as for Ollama (read-only tools, or a card that waits for your tap).
  - **Privacy:** unlike Ollama, what you write to the chat model, and for the owner the project context the bridge adds
    (commit and PR titles, session titles, overview), goes to that model's provider. Don't enable it if that isn't
    acceptable.
  - `max_reply_tokens` has no effect with this backend (OpenCode's text generation has no output limit setting, so
    the provider's default applies; the bridge still cuts an answer to 8000 characters). The provider must be defined
    in OpenCode's global configuration, not only in one project's `opencode.json`.
  - With `for_admins = true` an admin's chat goes to the provider too, on your plan.
  - If OpenCode is down or can't use the model you are told so; the message is not sent to a coding session or to
    Ollama. `doctor` checks that OpenCode lists the model.
- Settings: `backend` (`ollama`, or `opencode`), `url` (Ollama only, default `http://127.0.0.1:11434`), `history_turns` (10), `timeout_secs` (120), `max_reply_tokens`
  (1024), `context_tokens` (8192), `system_prompt` (extra instructions), `for_admins` (false), `tools` (false).

## Silence alert

If a running turn shows no sign of progress (no new text, no tool starting or finishing) for
`opencode.silence_alert_secs` (default 300, 0 turns it off), the bot sends one "⚠️ No progress for N minutes"
message in that prompt's chat and suggests `/stop`. It never interrupts anything itself, because a long tool can
legitimately go quiet. The warning is deleted when progress resumes or the turn ends, and a later stall
alerts again. It goes only to the chat that sent the prompt, so an admin's stalls are not sent to the owner.

## Long answers and restarts

A long answer goes out as several messages. The bot saves the finished answer before sending the first one and counts
the pieces it has sent, so if it restarts partway through it carries on with the next piece instead of running the
prompt again or repeating what you already got (at most the one piece being sent at that moment can appear twice).
If Telegram keeps refusing a piece, the prompt is marked failed after four tries and the queue moves on.

## Live progress

While a turn runs, Telegram shows "typing…". After `opencode.progress_after_secs` (default 10, 0 turns it off) the
bot also sends one "⏳ Working…" message and edits it, at most every few seconds, with the time, the newest tool
(`🔧 read lib.rs`, a file name or search pattern only, never a command line or a directory) and how many tool calls
have run. It is deleted when the answer arrives, so quick turns never show it. In a shared group it is visible to
everyone there, like the answer itself.

## Morning digest

Set `[digest] time = "08:00"` (and `utc_offset_minutes` for your time zone) and the owner gets one message a day with
how many prompts finished since the last digest (ok and failed, how many were scheduled runs, who sent them), up to three
recent errors with file paths cut down, and what is running or waiting now. It goes only to the owner's private chat.
The offset is a fixed number of minutes and does not follow daylight saving, so adjust it when your clocks change. The last send is kept in the database, so a restart doesn't repeat it, and after downtime you get one digest for the
gap. If Telegram refuses it, it is tried again every few minutes until it goes through; each digest counts from when the previous one was actually sent. The first start only starts the clock. It is off unless `time` is set.

## Sharing the bot

The owner (`telegram.allowed_user_id`) can let other people in as **admins**, each listed under
`[[telegram.users]]` with `role = "admin"` and one `project`. An admin:

- has their own queue, sessions, `/model` and `/effort`, in their project only, and can't see or continue the
  owner's sessions (a reply to someone else's answer starts nothing), cancel or stop the owner's prompts, or tap
  the owner's buttons;
- can pick only models from their `providers`, which you must list for each admin (for example
  `["claude-agent"]`, the owner's Claude plan through Claude Code). API-key providers stay the owner's unless you list them;
- can't use `/project`, `/projects` or `/spawn` (`/new` gives them a fresh session in their own project);
- starts in the read-only `plan` agent, so they can read their project's files and nothing outside it. Don't give
  an admin a project that holds secrets. Build mode is off for admins unless you set `build` (see below).
- doesn't need any commands: they just mention the bot and say what they want. The agent is told not to send them
  to commands, and to say plainly when something is blocked and that you can allow it (`telegram.owner_name` sets how
  you are named; default "the owner"). Asking again or insisting doesn't change the rules. A message that is only
  "stop", "status" or "start over" interrupts their turn, shows their status or starts them a fresh session.

In a shared group, the bot answers in the group, so everyone there sees both the owner's and the admins' answers
(queues, sessions and buttons stay separate). Keep prompts you want private to your own chat with the bot.

The owner sees everyone's prompts in `/queue` and `/status` and can cancel or stop them. To find someone's user ID,
have them message the bot: the log shows `user_id` for messages from people who aren't allowed (never the text).

## Group chats

You can also use the bot in group chats you list under `telegram.allowed_chat_ids`. Even there, it only accepts
**your** messages; other members can't prompt it or run commands. In a group it only acts on messages meant for it:

- a command, such as `/ask <prompt>`, `/status` or `/status@your_bot` (commands addressed to another bot are ignored),
- a message that mentions `@your_bot` (the mention is removed from the prompt),
- a reply to one of the bot's messages.

Ordinary group chatter is ignored. Replies go to the chat the prompt came from, but there is **one queue and one
session** shared between your private chat and your groups, so `/queue`, `/stop`, `/model` and so on act on the same
conversation wherever you send them. Everyone in the group sees the bot's replies, which may quote your code.
In a group, an answer longer than `opencode.group_reply_max_chars` (1500 characters by default, `0` turns it off) is
sent as its first paragraphs plus the whole answer as a file, `answer.md`; replying to either continues the session.
If the group doesn't let the bot send files, the whole answer follows as ordinary messages instead.

Telegram's *privacy mode* (on by default) only shows bots commands and replies to their messages. If @-mentions
don't reach the bridge, use `/ask` or reply to the bot, or turn privacy mode off in BotFather
(`/mybots` → your bot → Bot Settings → Group Privacy) and re-add the bot to the group.

**Finding the group's ID:** add the bot to the group and send any message there. The bridge logs
`ignored your message in a group that is not configured` with the group's `chat_id` (a negative number, usually
starting with `-100`). Put it in the config and restart:

```toml
[telegram]
allowed_chat_ids = [-1001234567890]
```

## Install

No release has been published yet; until one is, build from source (see [Build](#build)). Once there is one, download the tarball for your machine (`x86_64-linux` or `aarch64-linux`) and `SHA256SUMS` from the
[latest release](https://github.com/tim-carey-code/opencode-telegram-bridge/releases/latest), then:

```sh
sha256sum --check --ignore-missing SHA256SUMS
tar xzf opencode-telegram-*-linux.tar.gz
install -Dm755 opencode-telegram-*-linux/opencode-telegram ~/.local/bin/opencode-telegram
opencode-telegram setup
```

The binaries are built on Ubuntu 22.04 (glibc 2.35 or newer). Anything else, or to change the code, build from source:

## Build

```sh
cargo build --release
install -Dm755 target/release/opencode-telegram ~/.local/bin/opencode-telegram
```

## Configure

The quick way: run `opencode-telegram setup` (see [Setup](#setup)). The manual way is below.

```sh
mkdir -p ~/.config/opencode-telegram/credentials
chmod 700 ~/.config/opencode-telegram/credentials
cp examples/config.example.toml ~/.config/opencode-telegram/config.toml
$EDITOR ~/.config/opencode-telegram/config.toml   # allowed_user_id, project_dir, url
```

### Credentials

The bot token and the OpenCode password never go in the config file or the repository. The bridge looks for each,
in this order:

1. A systemd credential (`telegram-bot-token`, `opencode-password`) in `$CREDENTIALS_DIRECTORY`.
2. An environment variable: `OPENCODE_TELEGRAM_BOT_TOKEN`, `OPENCODE_PASSWORD`.
3. A file named by `telegram.token_file` / `opencode.password_file` in the config.

OpenCode V2 (checked against v2.4.6) never runs without a password. The background service generates one the first
time it starts and saves it in its own config, so you can't have chosen one. Read it with:

```sh
opencode service get password
```

To pick your own instead, run `opencode service set password 'YOUR-PASSWORD'` and `opencode service restart`.
(If you run `opencode serve` in a terminal rather than as the service, it uses `$OPENCODE_PASSWORD` or prints a
random `server password …` line at startup.) The username is always `opencode`.

Create the credential files with:

```sh
umask 077
printf '%s' 'BOT-TOKEN-HERE' > ~/.config/opencode-telegram/credentials/telegram-bot-token
printf '%s' 'OPENCODE-PASSWORD-HERE' > ~/.config/opencode-telegram/credentials/opencode-password
```

Error messages and logs never print either value.

## Run

```sh
opencode-telegram doctor  # check everything the bridge needs and say how to fix what is wrong
opencode-telegram check   # verify config, bot token, OpenCode connection and agent, then exit
opencode-telegram run     # run in the foreground
opencode-telegram watch   # live read-only dashboard (see below)
```

At startup the bridge checks the bot token (`getMe`), refuses to start if the bot already delivers updates to a
webhook (long polling cannot run beside it), checks OpenCode auth and the configured agent (`GET /api/agent` in the
project directory), and creates or reloads its session. On the very first start it skips Telegram messages that were
sent before the bridge existed.

### Setup

`opencode-telegram setup` is the guided first run. It asks for your bot token (create the bot with @BotFather's
`/newbot`; the token is checked with Telegram), your Telegram user ID (send the bot a message after setup asks; messages already waiting are ignored, and you must confirm the name it shows, or
type it), the project folder, and the OpenCode address. It reads the OpenCode password itself
(`opencode service get password`), writes `config.toml` and the two credential files next to it (folder `0700`, files
`0600`), offers to install and start the systemd user service, and ends by running `doctor`. It won't replace existing
files unless you add `--force`, and it never prints the token or the password. Use `--config PATH` for another location.

### Doctor

`opencode-telegram doctor` is the first thing to run when something doesn't work. It reports each item as `ok`, `warn`
or `FAIL`, with a one-line fix: the config file, the bot token (`getMe`, and whether a webhook blocks long polling),
credential files other users can read, the OpenCode service, password and agent, project folders, and the optional
tools (`opencode`, `gh`, `systemctl`). It changes nothing, never prints a credential, and exits with an error if
anything failed. Unlike `check` it keeps going after the first problem, so you see all of them at once.

### Watch dashboard

```sh
opencode-telegram watch   # needs no bot token; finds the OpenCode password itself (credential, env, or `opencode service get password`), never printing it
opencode-telegram watch --once   # print one plain-text snapshot and exit
```

`watch` is a live terminal view (refreshes every 3 seconds; `r` refreshes now, `q` or Esc quits) of: each person's
project, `/model`, `/effort` and queued and active prompts; the turns running now; the bridge's sessions with mode
(`plan` or `build`), model and whether they are running; and recent failed prompts with their errors.

It is strictly read-only. It opens the SQLite queue with `SQLITE_OPEN_READ_ONLY`, calls only `GET` endpoints on
OpenCode, and never sends a prompt or changes a mode, model or session. It needs the OpenCode password (from the
environment, as above, or `password_file` in the config) but not the bot token, and never shows either: message
text is cut to a 40-character one-line preview, and the token and password are scrubbed from everything it prints.
Run it as the same user as the bridge so it finds the same database. The data lives in `src/snapshot.rs`, apart
from the screen code in `src/watch.rs`.

### Run as a user service

```sh
install -Dm644 contrib/systemd/opencode-telegram.service ~/.config/systemd/user/opencode-telegram.service
systemctl --user daemon-reload
systemctl --user enable --now opencode-telegram
journalctl --user -u opencode-telegram -f
```

A user service stops when you log out and doesn't start at boot unless you run `loginctl enable-linger $USER` once.

The unit passes the credential files with `LoadCredential=`. If your systemd is too old to support credentials in
user services, remove those two lines and set `token_file` / `password_file` in the config instead.

## How it uses OpenCode

Endpoints from the OpenCode V2 API ([docs](https://opencode.ai/docs/build/api),
[schema](https://opencode.ai/docs/openapi.json)), all with Basic auth (user `opencode`):

| Purpose | Call |
| --- | --- |
| Startup check | `GET /api/agent?location[directory]=…` |
| Session | `POST /api/session` with a client-chosen `ses_…` ID, `location.directory`, `agent` and `permissions`; `GET /api/session/{id}` on restart |
| Prompt | `POST /api/session/{id}/prompt` with a stable `msg_…` ID and `delivery: "queue"` (resending the same ID is a no-op) |
| Turn end | `POST /api/experimental/session/{id}/wait`, `GET /api/session/active`, then the `idle` message after the prompt in `GET /api/session/{id}/message` |
| Reconcile after restart | `GET /api/session/{id}/message/{msgID}` before resubmitting |
| `/stop` | `POST /api/session/{id}/interrupt` |
| `/btw` | `POST /api/session/{id}/generate` |
| Photos and files | Telegram `getFile` and the file download, then `files: [{uri: "data:…;base64,…", name}]` in the prompt |

The session starts with the `plan` agent (OpenCode's read-only agent) plus session rules that deny everything
(`* * deny`) and then allow only `read` (not `.env` files), `grep`, `glob` and `todowrite`. That also blocks session
search, automations, subagents, worktrees and web tools, which OpenCode would otherwise allow. `/mode` replaces these
rules (see [Build mode](#build-mode)) and uses `POST /api/session/{id}/agent` and `PATCH /api/session/{id}`. The
bridge checks a session's rules before each prompt, so sessions made by an older version are fixed on their next
prompt, and any mismatch between a session's agent and its rules is resolved to plan. They are hard denies because
nobody can answer a permission prompt from
Telegram.

## Build mode

`/mode build` switches a session to OpenCode's `build` agent, after a confirmation tap, and `/mode plan` switches it
back. New sessions (`/new`, `/spawn`, first start) start in plan unless you configured otherwise (below). A switch is
refused while the session is running a turn. Sent as a reply to one of the bot's answers, `/mode` switches that
answer's session instead of the current one. When a plan-mode answer says to "switch to a build agent", the bot adds
a hint to reply `/mode` to it (only for people who may use it).

The bridge's plan sessions carry session rules that deny `edit` and `shell`, and OpenCode applies a session's rules
after its agent's, so switching only the agent would leave build unable to build. `/mode` therefore also replaces
the session's rules, in the order that never leaves the session more permissive than either end, and the bridge
re-checks them before every prompt. What the rules allow depends on the person:

| Who | Setting | Build mode allows |
| --- | --- | --- |
| Owner | always | File edits and shell commands. `external_directory` and `question` stay denied. Shell commands run as the OpenCode service's user, so OpenCode's path check cannot confine them to the project folder. |
| Admin | `build = "edits"` | File edits inside their project folder, except dot files and folders (`.git`, `.opencode`, `.claude`, `.agents`, …) and `opencode.json[c]`, which OpenCode loads as config or which run on your next git command. No shell. `external_directory` denied. |
| Admin | `build = "full"` | Same as the owner. Only for someone you'd give a shell on your machine. |
| Admin | not set (default) | No build mode. |

Build rules, like plan rules, deny everything and allow back only what is needed, so subagents, session search,
automations and web tools stay off in build too.

Things to know before enabling edits for an admin: **turn OpenCode's formatter off in their project** by putting
`{"formatter": false}` in that project's `opencode.json` (the bridge's edit-only rules keep them from changing that
file). Otherwise an admin who can write a `package.json` and a `prettier.config.mjs` can make OpenCode install and run
prettier, which executes that config as your user. Beyond that, they can still change project files that you or your agents later
trust, such as `AGENTS.md`, build scripts or `package.json`; review their changes before you run anything from that
folder. Keep admin projects separate from anything that holds secrets. In a shared group, build-mode answers are
visible to everyone there.

## Trusted people: start in build, extra folders

Everyone starts read-only and inside the project folder. For people you fully trust (usually just you), the config
can relax that, per person and never by name in the code:

- `owner_starts_in_build = true` under `[opencode]` (or `start_in_build = true` for an admin who has a `build`
  level) makes their new sessions start in build mode instead of plan. Schedules always start read-only, and so do
  sessions started from a GitHub issue, except the next point.
- `build_issues_from = ["your-github-login"]` under `[opencode]` makes `/spawn #N` start in build mode, and ask the
  model to do the work rather than propose it, when the issue was opened by one of those GitHub logins, that account
  has a role in the repository, and nobody else has edited its title or body (people with write access on GitHub can
  edit anyone's issue). Otherwise it starts read-only and the reply says why, because the text could try to steer a
  model that can edit and run commands. The reply shows the start of the issue so you can `/stop` it. List only
  yourself, and remember that issues filed by scripts or agents using your `gh` login count as yours; text you pasted
  into an issue from someone else runs too.
- `external_dirs = ["/path/to/worktrees"]` (under `[opencode]` for you, or per admin, who then need `build = "full"`)
  lets their build sessions work in those folders as well, for example a folder of git worktrees. Plain absolute
  folders only, no wildcards.

Anyone you don't list this way stays fenced exactly as before.

## What plan mode can read

Plan mode is read-only, but not blind: the model can read files in the project folder and `grep` them, and what it
reads goes to your model provider and into the chat. `read` is denied for `.env` files, but `grep` is not, so
a search can still show their contents. Keep secrets out of project folders you point the bot at.

## Files kept off GitHub

`config.toml`, credential files, the SQLite queue (`*.sqlite3`) and logs are ignored by `.gitignore`. Only source,
the service template and the example config are committed.

## Development

```sh
cargo test     # unit tests plus end-to-end tests against mocked Telegram and OpenCode servers
cargo clippy --all-targets
```
