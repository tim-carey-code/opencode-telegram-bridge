//! The command table: every command the bot knows, in one place.
//!
//! The Telegram menu, `/help`, the name-to-command parser, the owner-only gate, the list of commands that run off the
//! poll loop and the "may be a photo caption" rule are all read from [`SPECS`] and [`ALIASES`], so a new command is
//! one row, not an edit in seven places. The row says *what* a command is; what it does stays in `Bridge::dispatch`.
//!
//! Commands are grouped by purpose. About 18 are visible (in the owner's menu and `/help`); older names that were
//! folded into them (`/queue`, `/dashboard`, `/models`, `/projects`, `/schedules`, `/unschedule`, `/issue`, `/code`,
//! `/session`, `/dash`, `/start`) keep working as aliases with exactly the behaviour they had.
//!
//! Also here: the routing table (`routes`) that `/help` shows, saying where a plain message goes.

use super::Command;

/// One id per kind of command; `parse_command` turns an id and its argument text into a [`Command`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Id {
    Ask,
    Btw,
    Status,
    Stop,
    New,
    Spawn,
    Undo,
    Usage,
    Issue,
    Queue,
    Cancel,
    Retry,
    Model,
    Models,
    Sessions,
    Effort,
    Schedule,
    Schedules,
    Unschedule,
    Dashboard,
    Mode,
    Compact,
    Project,
    Projects,
    Help,
}

impl Id {
    /// The command this id is for, with its argument text.
    pub(super) fn command(self, args: &str) -> Command<'_> {
        match self {
            Id::Ask => Command::Ask(args),
            Id::Btw => Command::Btw(args),
            Id::Status => Command::Status,
            Id::Stop => Command::Stop(args),
            Id::New => Command::New,
            Id::Spawn => Command::Spawn(args),
            Id::Undo => Command::Undo,
            Id::Usage => Command::Usage,
            Id::Issue => Command::Issue(args),
            Id::Queue => Command::Queue,
            Id::Cancel => Command::Cancel(args),
            Id::Retry => Command::Retry,
            Id::Model => Command::Model(args),
            Id::Models => Command::Models(args),
            Id::Sessions => Command::Sessions(args),
            Id::Effort => Command::Effort(args),
            Id::Schedule => Command::Schedule(args),
            Id::Schedules => Command::Schedules,
            Id::Unschedule => Command::Unschedule(args),
            Id::Dashboard => Command::Dashboard,
            Id::Mode => Command::Mode(args),
            Id::Compact => Command::Compact,
            Id::Project => Command::Project(args),
            Id::Projects => Command::Projects,
            Id::Help => Command::Help,
        }
    }
}

/// How `/help` groups the commands, in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Group {
    Work,
    See,
    Control,
    Settings,
    Schedules,
    Help,
}

impl Group {
    const ALL: [Group; 6] = [
        Group::Work,
        Group::See,
        Group::Control,
        Group::Settings,
        Group::Schedules,
        Group::Help,
    ];

    fn title(self) -> &'static str {
        match self {
            Group::Work => "Work",
            Group::See => "See",
            Group::Control => "Control",
            Group::Settings => "Settings",
            Group::Schedules => "Schedules",
            Group::Help => "Help",
        }
    }
}

/// Who may run a command. The check itself is in `Bridge::dispatch`; the menu is only a hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    Anyone,
    OwnerOnly,
}

/// Where a command shows up in Telegram's "/" menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Menu {
    /// The short menu everyone sees, in groups and for admins (and the owner, in the full one).
    Everyone,
    /// Only the owner's private chat.
    Owner,
}

/// One visible command.
pub(super) struct Spec {
    pub name: &'static str,
    pub id: Id,
    pub group: Group,
    pub access: Access,
    pub menu: Menu,
    /// Runs in its own task, so it never holds up the messages after it (it only looks things up, or is `/stop`).
    pub off_loop: bool,
    /// May be the caption of a photo or file.
    pub with_files: bool,
    /// How to type it, for `/help`.
    pub usage: &'static str,
    /// The one line in Telegram's menu (at most 256 characters).
    pub menu_text: &'static str,
    /// The line in `/help`.
    pub help: &'static str,
}

/// An older name for a visible command. It behaves as it always did (`id`) and is gated like `of`.
pub(super) struct Alias {
    pub name: &'static str,
    pub id: Id,
    /// The visible command it was folded into.
    pub of: &'static str,
}

#[rustfmt::skip]
pub(super) const SPECS: &[Spec] = &[
    Spec { name: "ask", id: Id::Ask, group: Group::Work, access: Access::Anyone, menu: Menu::Everyone, off_loop: false, with_files: true,
        usage: "/ask <prompt>",
        menu_text: "Send a prompt to OpenCode: /ask <prompt>",
        help: "send a prompt to OpenCode in your current session (as a reply: in that answer's session)" },
    Spec { name: "btw", id: Id::Btw, group: Group::Work, access: Access::Anyone, menu: Menu::Owner, off_loop: false, with_files: false,
        usage: "/btw <question>",
        menu_text: "Side question from the current context, kept out of history",
        help: "side question from the session's current context; not added to its history" },
    Spec { name: "spawn", id: Id::Spawn, group: Group::Work, access: Access::OwnerOnly, menu: Menu::Owner, off_loop: false, with_files: false,
        usage: "/spawn <prompt> or /spawn #12",
        menu_text: "Run a prompt or GitHub issue (#12) in a new session",
        help: "run a prompt, or GitHub issue 12 of this project, in a new session alongside the others (an issue session becomes your current one)" },
    Spec { name: "new", id: Id::New, group: Group::Work, access: Access::Anyone, menu: Menu::Everyone, off_loop: false, with_files: false,
        usage: "/new",
        menu_text: "Start a fresh session",
        help: "start a fresh session for your next prompts (the chat assistant forgets the old conversation too)" },
    Spec { name: "status", id: Id::Status, group: Group::See, access: Access::Anyone, menu: Menu::Everyone, off_loop: true, with_files: false,
        usage: "/status",
        menu_text: "Turn, queue, project, branch, session, model and bridge info",
        help: "turn and queue, then project, branch, session, model and effort, and the bridge's version and uptime" },
    Spec { name: "sessions", id: Id::Sessions, group: Group::See, access: Access::Anyone, menu: Menu::Owner, off_loop: false, with_files: false,
        usage: "/sessions [n]",
        menu_text: "List this project's sessions, or switch: /sessions <n>",
        help: "list this project's sessions as buttons (switch, close), or switch to session n" },
    Spec { name: "usage", id: Id::Usage, group: Group::See, access: Access::Anyone, menu: Menu::Owner, off_loop: true, with_files: false,
        usage: "/usage",
        menu_text: "Tokens and cost, today and this week",
        help: "tokens and cost today and this week, per model (the owner also sees per person)" },
    Spec { name: "stop", id: Id::Stop, group: Group::Control, access: Access::Anyone, menu: Menu::Everyone, off_loop: true, with_files: false,
        usage: "/stop [all]",
        menu_text: "Interrupt the current turn: /stop all for every session",
        help: "interrupt the current session's turn, or every running turn" },
    Spec { name: "cancel", id: Id::Cancel, group: Group::Control, access: Access::Anyone, menu: Menu::Owner, off_loop: false, with_files: false,
        usage: "/cancel <n>",
        menu_text: "Drop a waiting prompt: /cancel <n>, or /cancel stuck",
        help: "drop waiting prompt n from the queue; /cancel stuck drops a running prompt OpenCode is no longer working on" },
    Spec { name: "retry", id: Id::Retry, group: Group::Control, access: Access::Anyone, menu: Menu::Owner, off_loop: false, with_files: false,
        usage: "/retry",
        menu_text: "Run the last finished prompt again",
        help: "run the last finished prompt again" },
    Spec { name: "undo", id: Id::Undo, group: Group::Control, access: Access::Anyone, menu: Menu::Owner, off_loop: false, with_files: false,
        usage: "/undo",
        menu_text: "Put back the files the last turn changed",
        help: "put back the files the last turn changed and drop that turn (asks first)" },
    Spec { name: "compact", id: Id::Compact, group: Group::Control, access: Access::Anyone, menu: Menu::Owner, off_loop: false, with_files: false,
        usage: "/compact",
        menu_text: "Summarise the session's history to keep it small",
        help: "summarise the session's history" },
    Spec { name: "project", id: Id::Project, group: Group::Settings, access: Access::OwnerOnly, menu: Menu::Owner, off_loop: false, with_files: false,
        usage: "/project [name]",
        menu_text: "Show the current project, or switch: /project <name>",
        help: "show the current project, or switch to one by name" },
    Spec { name: "mode", id: Id::Mode, group: Group::Settings, access: Access::Anyone, menu: Menu::Owner, off_loop: false, with_files: false,
        usage: "/mode [plan|build]",
        menu_text: "Plan (read-only) or build: /mode [plan|build]",
        help: "read-only plan mode (the default) or build mode, if you may use it (as a reply: that answer's session)" },
    Spec { name: "model", id: Id::Model, group: Group::Settings, access: Access::Anyone, menu: Menu::Owner, off_loop: false, with_files: false,
        usage: "/model [name|default]",
        menu_text: "Show or switch the model: /model <name>",
        help: "show or switch the model (no name: the current one)" },
    Spec { name: "effort", id: Id::Effort, group: Group::Settings, access: Access::Anyone, menu: Menu::Owner, off_loop: false, with_files: false,
        usage: "/effort [level|default]",
        menu_text: "Show or set reasoning effort: /effort <level>",
        help: "show or set reasoning effort" },
    Spec { name: "schedule", id: Id::Schedule, group: Group::Schedules, access: Access::OwnerOnly, menu: Menu::Owner, off_loop: false, with_files: false,
        usage: "/schedule in 30m|every 2h|daily 09:00 <prompt>",
        menu_text: "Run a prompt later or repeatedly: /schedule daily 09:00 <prompt>",
        help: "run a prompt later or repeatedly in a read-only session (UTC); with no arguments, list the schedules" },
    Spec { name: "help", id: Id::Help, group: Group::Help, access: Access::Anyone, menu: Menu::Everyone, off_loop: false, with_files: false,
        usage: "/help",
        menu_text: "What this bot can do",
        help: "where your messages go, and these commands" },
];

pub(super) const ALIASES: &[Alias] = &[
    Alias {
        name: "code",
        id: Id::Ask,
        of: "ask",
    },
    Alias {
        name: "issue",
        id: Id::Issue,
        of: "spawn",
    },
    Alias {
        name: "queue",
        id: Id::Queue,
        of: "status",
    },
    Alias {
        name: "dashboard",
        id: Id::Dashboard,
        of: "status",
    },
    Alias {
        name: "dash",
        id: Id::Dashboard,
        of: "status",
    },
    Alias {
        name: "session",
        id: Id::Sessions,
        of: "sessions",
    },
    Alias {
        name: "models",
        id: Id::Models,
        of: "model",
    },
    Alias {
        name: "projects",
        id: Id::Projects,
        of: "project",
    },
    Alias {
        name: "schedules",
        id: Id::Schedules,
        of: "schedule",
    },
    Alias {
        name: "unschedule",
        id: Id::Unschedule,
        of: "schedule",
    },
    Alias {
        name: "start",
        id: Id::Help,
        of: "help",
    },
];

/// What a typed command name (without the `/`) means: its id, and the visible command whose flags it shares.
pub(super) struct Found {
    pub id: Id,
    pub spec: &'static Spec,
}

fn spec_named(name: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|s| s.name == name)
}

/// Look a name up, case-insensitively, among the visible commands and their aliases.
pub(super) fn lookup(name: &str) -> Option<Found> {
    let name = name.to_ascii_lowercase();
    if let Some(spec) = spec_named(&name) {
        return Some(Found { id: spec.id, spec });
    }
    let alias = ALIASES.iter().find(|a| a.name == name)?;
    Some(Found {
        id: alias.id,
        spec: spec_named(alias.of)?,
    })
}

/// The command name at the start of a message (`/cmd@bot args` gives `cmd`), if it is a command.
pub(super) fn name_of(text: &str) -> Option<&str> {
    let rest = text.trim().strip_prefix('/')?;
    let head = rest.split_whitespace().next().unwrap_or("");
    Some(head.split('@').next().unwrap_or(head))
}

/// The table row for a message that starts with a known command.
pub(super) fn spec_of(text: &str) -> Option<&'static Spec> {
    lookup(name_of(text)?).map(|f| f.spec)
}

/// Commands only the owner may run, as a message would name them (aliases included).
pub(super) fn owner_only(text: &str) -> bool {
    spec_of(text).is_some_and(|s| s.access == Access::OwnerOnly)
}

/// Commands that run off the poll loop.
pub(super) fn runs_off_loop(text: &str) -> bool {
    spec_of(text).is_some_and(|s| s.off_loop)
}

/// Commands that may caption a photo or file.
pub(super) fn takes_files(text: &str) -> bool {
    spec_of(text).is_some_and(|s| s.with_files)
}

/// The `(command, description)` pairs for Telegram's menu: the owner's full one, or the short one for everyone else.
pub(super) fn menu(owner: bool) -> Vec<(&'static str, &'static str)> {
    SPECS
        .iter()
        .filter(|s| owner || (s.menu == Menu::Everyone && s.access == Access::Anyone))
        .map(|s| (s.name, s.menu_text))
        .collect()
}

/// The aliases of a visible command, as `/a /b`.
fn aliases_of(name: &str) -> Vec<String> {
    ALIASES
        .iter()
        .filter(|a| a.of == name)
        .map(|a| format!("/{}", a.name))
        .collect()
}

/// The owner's command list for `/help`, grouped, then the names that still work.
pub(super) fn command_help() -> String {
    let mut out = String::new();
    for group in Group::ALL {
        let rows: Vec<&Spec> = SPECS.iter().filter(|s| s.group == group).collect();
        if rows.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(group.title());
        out.push('\n');
        for s in rows {
            let also = aliases_of(s.name);
            let also = if also.is_empty() {
                String::new()
            } else {
                format!(" (also {})", also.join(" "))
            };
            out.push_str(&format!("{} - {}{also}\n", s.usage, s.help));
        }
    }
    out.trim_end().to_string()
}

/// Where a person is, and what the bot has switched on for them, for the routing table.
pub(super) struct RouteCtx {
    pub owner: bool,
    /// In their private chat (otherwise a group).
    pub private: bool,
    /// The chat model is on for this person: what to call it (`a small local model (name)`).
    pub chat: Option<String>,
    /// `[ollama] tools` is on (the owner's assistant can look things up and propose actions).
    pub tools: bool,
    /// This chat is a group tied to a project (`telegram.group_projects`).
    pub group_tied: bool,
    /// An admin's project and whether their sessions are build sessions.
    pub project: Option<String>,
    pub build: bool,
}

/// Where each kind of message goes: `(what you send, where it goes)`, for this person in this place.
pub(super) fn routes(c: &RouteCtx) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut add = |what: &str, goes: String| out.push((what.to_string(), goes));
    if c.owner {
        let work = "OpenCode, in your current session (the project and mode shown in each reply)".to_string();
        match &c.chat {
            Some(desc) => {
                let mut goes = format!("chat with {desc}, which can't see your code");
                // The button and `dispatch` exist where a plan session may start: the private chat, and a group tied
                // to a project.
                let can_dispatch = c.private || c.group_tied;
                // In a group tied to a project the assistant gets `dispatch` and nothing else; only the private chat has
                // the activity lookups and confirm buttons.
                if c.tools && c.private {
                    goes.push_str("; it can read project activity, offer confirm buttons, and send a read-only question to a new plan session by itself (it tells you)");
                } else if c.tools && c.group_tied {
                    goes.push_str("; it can send a read-only question to a new plan session by itself (it tells you)");
                }
                if can_dispatch {
                    goes.push_str(". The \"Send to OpenCode\" button under its answer sends your own message, word for word, to a new read-only plan session");
                }
                add("plain text", goes);
                add("/ask <prompt>, a photo or a file", work);
            }
            None => add("plain text, a photo or a file", work),
        }
        add(
            "a reply to a work answer",
            "OpenCode, in the session that answer came from".to_string(),
        );
        add("/spawn <prompt>", "OpenCode, in a new session".to_string());
        add("any other /command", "that command (listed below)".to_string());
    } else {
        let project = c.project.as_deref().unwrap_or("your project");
        let mode = if c.build {
            "it can read and change code"
        } else {
            "it can read code but not change it"
        };
        let work = format!("OpenCode, in the {project} project ({mode})");
        match &c.chat {
            Some(desc) => {
                add(
                    "a plain message",
                    format!("chat with {desc}, which can't see your project"),
                );
                add("/ask <prompt>, a photo or a file", work);
            }
            None => add("a message, photo or file", work),
        }
        add(
            "a reply to one of my project answers",
            "OpenCode, continuing that answer's conversation".to_string(),
        );
    }
    out
}

/// The routing table as text, led by how to reach the bot in a group.
pub(super) fn routes_text(c: &RouteCtx) -> String {
    let mut out = String::from("Where your messages go");
    if !c.private {
        out.push_str(" (in a group, mention me, reply to me or start with a /command)");
    }
    out.push_str(":\n");
    for (what, goes) in routes(c) {
        out.push_str(&format!("• {what} → {goes}\n"));
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::parse_command;

    fn ctx(owner: bool, private: bool, chat: bool, tools: bool, tied: bool) -> RouteCtx {
        RouteCtx {
            owner,
            private,
            chat: chat.then(|| "a small local model (m)".to_string()),
            tools,
            group_tied: tied,
            project: (!owner).then(|| "proj".to_string()),
            build: false,
        }
    }

    #[test]
    fn about_eighteen_commands_are_visible_and_every_name_is_unique() {
        assert_eq!(SPECS.len(), 18);
        let mut names: Vec<&str> = SPECS
            .iter()
            .map(|s| s.name)
            .chain(ALIASES.iter().map(|a| a.name))
            .collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total, "a name is listed twice");
        for s in SPECS {
            assert!(s.menu_text.chars().count() <= 256 && !s.menu_text.is_empty());
            assert!(s.name.chars().all(|c| c.is_ascii_lowercase() || c == '_'), "{}", s.name);
            assert!(s.usage.starts_with(&format!("/{}", s.name)), "{}", s.usage);
        }
        for a in ALIASES {
            assert!(spec_named(a.of).is_some(), "{} points at a missing command", a.name);
        }
    }

    #[test]
    fn every_old_name_still_means_what_it_did() {
        // The 25 commands of the old flat menu, plus the hidden names, each with the command it always ran.
        let cases: &[(&str, Command)] = &[
            ("/ask hi", Command::Ask("hi")),
            ("/code hi", Command::Ask("hi")),
            ("/btw q", Command::Btw("q")),
            ("/status", Command::Status),
            ("/queue", Command::Queue),
            ("/cancel 2", Command::Cancel("2")),
            ("/stop all", Command::Stop("all")),
            ("/retry", Command::Retry),
            ("/models haiku", Command::Models("haiku")),
            ("/model x", Command::Model("x")),
            ("/effort high", Command::Effort("high")),
            ("/mode build", Command::Mode("build")),
            ("/compact", Command::Compact),
            ("/projects", Command::Projects),
            ("/project x", Command::Project("x")),
            ("/undo", Command::Undo),
            ("/usage", Command::Usage),
            ("/spawn #3", Command::Spawn("#3")),
            ("/issue 3", Command::Issue("3")),
            ("/new", Command::New),
            ("/sessions 2", Command::Sessions("2")),
            ("/session 2", Command::Sessions("2")),
            ("/schedule daily 09:00 x", Command::Schedule("daily 09:00 x")),
            ("/schedules", Command::Schedules),
            ("/unschedule 1", Command::Unschedule("1")),
            ("/dashboard", Command::Dashboard),
            ("/dash", Command::Dashboard),
            ("/help", Command::Help),
            ("/start", Command::Help),
            ("/STATUS@my_bot", Command::Status),
        ];
        for (text, want) in cases {
            assert_eq!(&parse_command(text), want, "{text}");
        }
        assert_eq!(parse_command("/frob x"), Command::Unknown("frob"));
        assert_eq!(parse_command("plain"), Command::Prompt("plain"));
    }

    #[test]
    fn an_alias_is_gated_like_the_command_it_was_folded_into() {
        for name in [
            "project",
            "projects",
            "spawn",
            "issue",
            "schedule",
            "schedules",
            "unschedule",
        ] {
            assert!(owner_only(&format!("/{name} x")), "/{name} must be owner-only");
        }
        for name in [
            "ask",
            "code",
            "btw",
            "status",
            "queue",
            "dashboard",
            "dash",
            "stop",
            "new",
            "model",
            "models",
            "mode",
            "help",
            "start",
            "sessions",
            "session",
            "usage",
            "cancel",
            "retry",
            "undo",
            "compact",
            "effort",
        ] {
            assert!(!owner_only(&format!("/{name}")), "/{name} is open to admins");
        }
        // The same rows decide what runs off the poll loop and what may caption a file.
        for text in [
            "/status",
            "/queue",
            "/dashboard",
            "/dash",
            "/usage",
            "/stop",
            "/stop all@bot",
        ] {
            assert!(runs_off_loop(text), "{text}");
        }
        for text in ["/ask x", "/model", "/project", "hello", "/frob"] {
            assert!(!runs_off_loop(text), "{text}");
        }
        assert!(takes_files("/ask x") && takes_files("/code x") && !takes_files("/status") && !takes_files("hi"));
    }

    #[test]
    fn the_owner_menu_is_every_visible_command_and_everyone_elses_is_short() {
        let full = menu(true);
        assert_eq!(full.len(), 18);
        let short: Vec<&str> = menu(false).iter().map(|(n, _)| *n).collect();
        assert_eq!(short, ["ask", "new", "status", "stop", "help"]);
        // A non-owner never sees an owner-only command, and the owner's menu starts with the same short ones.
        for (name, _) in menu(false) {
            assert!(!owner_only(&format!("/{name}")), "{name}");
        }
        for name in ["spawn", "project", "schedule"] {
            assert!(full.iter().any(|(n, _)| *n == name));
            assert!(!short.contains(&name));
        }
        // Telegram allows 100 commands, each name up to 32 characters of a-z, 0-9 and _.
        assert!(
            full.iter()
                .all(|(n, d)| !n.is_empty() && n.len() <= 32 && !d.is_empty())
        );
    }

    #[test]
    fn help_lists_every_visible_command_grouped_and_names_the_old_ones() {
        let help = command_help();
        for s in SPECS {
            assert!(help.contains(s.usage), "{} missing from /help", s.name);
        }
        for a in ALIASES {
            assert!(
                help.contains(&format!("/{}", a.name)),
                "alias /{} not mentioned",
                a.name
            );
        }
        let at = |t: &str| help.find(t).unwrap_or_else(|| panic!("{t}"));
        assert!(at("Work\n") < at("See\n") && at("See\n") < at("Control\n") && at("Control\n") < at("Settings\n"));
        assert!(help.contains("/status - turn and queue") && help.contains("(also /queue /dashboard /dash)"));
    }

    #[test]
    fn the_routing_table_matches_the_rules_for_each_role_and_place() {
        let text = |c: &RouteCtx| routes_text(c);
        // Owner, private, chat model with tools: the chat assistant, the button, /ask for work.
        let t = text(&ctx(true, true, true, true, false));
        assert!(t.starts_with("Where your messages go:\n"), "{t}");
        assert!(t.contains("• plain text → chat with a small local model (m), which can't see your code"));
        assert!(t.contains("\"Send to OpenCode\" button") && t.contains("read-only plan session"));
        assert!(t.contains("• /ask <prompt>, a photo or a file → OpenCode, in your current session"));
        assert!(t.contains("• a reply to a work answer → OpenCode, in the session that answer came from"));
        assert!(t.contains("• /spawn <prompt> → OpenCode, in a new session"));
        // A group that is not tied to a project: no button and no dispatch, and it says how to reach the bot.
        let t = text(&ctx(true, false, true, true, false));
        assert!(t.starts_with("Where your messages go (in a group, mention me"), "{t}");
        assert!(!t.contains("Send to OpenCode") && !t.contains("plan session"), "{t}");
        // A tied group has the button again, and the assistant there can only start a plan session by itself.
        let t = text(&ctx(true, false, true, true, true));
        assert!(
            t.contains("\"Send to OpenCode\" button") && t.contains("send a read-only question"),
            "{t}"
        );
        assert!(
            !t.contains("read project activity") && !t.contains("confirm buttons"),
            "{t}"
        );
        // Without the chat model plain text is work.
        let t = text(&ctx(true, true, false, false, false));
        assert!(
            t.contains("• plain text, a photo or a file → OpenCode, in your current session"),
            "{t}"
        );
        assert!(!t.contains("chat with") && !t.contains("button"));
        // Chat model without tools: no dispatch promise, but the button is there.
        let t = text(&ctx(true, true, true, false, false));
        assert!(!t.contains("by itself") && t.contains("button"));
        // An admin: in their project, never a button, never an owner-only command.
        let t = text(&ctx(false, true, false, false, false));
        assert!(
            t.contains(
                "• a message, photo or file → OpenCode, in the proj project (it can read code but not change it)"
            ),
            "{t}"
        );
        assert!(
            !t.contains("button") && !t.contains("/spawn") && !t.contains('/'),
            "{t}"
        );
        let t = text(&ctx(false, true, true, true, true));
        assert!(
            t.contains("chat with a small local model (m), which can't see your project"),
            "{t}"
        );
        assert!(
            !t.contains("button") && !t.contains("/spawn") && !t.contains("/project"),
            "{t}"
        );
    }
}
