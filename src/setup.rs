//! `opencode-telegram setup`: the guided first run. It asks for the bot token (checked with Telegram),
//! the owner's Telegram ID (which it can detect from a message to the bot), the project folder and the
//! Claude Code command (found on PATH and written as a full path, because a systemd service has a shorter PATH),
//! and writes `config.toml` and the bot-token file with owner-only permissions. It can then install the user service, and it ends by running `doctor`.
//! It never prints a credential and never overwrites existing files unless `--force` is given.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::config::{CredentialSource, Secret};
use crate::{doctor, telegram};

const UNIT: &str = include_str!("../contrib/systemd/opencode-telegram.service");

pub struct Options {
    pub config_path: PathBuf,
    pub force: bool,
    /// Whether stdin is a terminal: only then is typing hidden for the token, and the service offered.
    pub interactive: bool,
    /// Telegram API address; only tests change it.
    pub api_base: String,
    /// How long to wait for a message to the bot when detecting the user's ID.
    pub detect_secs: u64,
    /// The path of this program, for the service's `ExecStart`.
    pub exe: PathBuf,
}

struct Io<'a> {
    input: &'a mut dyn BufRead,
    out: &'a mut dyn Write,
    hide: bool,
}

impl Io<'_> {
    fn say(&mut self, text: &str) {
        let _ = writeln!(self.out, "{text}");
    }

    fn ask(&mut self, prompt: &str, default: Option<&str>, secret: bool) -> Result<String> {
        match default {
            Some(d) => write!(self.out, "{prompt} [{d}]: ")?,
            None => write!(self.out, "{prompt}: ")?,
        }
        self.out.flush()?;
        let hide = secret && self.hide;
        if hide {
            stty("-echo");
        }
        let mut line = String::new();
        let read = self.input.read_line(&mut line);
        if hide {
            stty("echo");
            let _ = writeln!(self.out);
        }
        if read? == 0 {
            bail!("input ended before setup was finished");
        }
        let line = line.trim();
        Ok(if line.is_empty() {
            default.unwrap_or("").to_string()
        } else {
            line.to_string()
        })
    }

    fn yes(&mut self, prompt: &str) -> Result<bool> {
        Ok(matches!(
            self.ask(&format!("{prompt} (y/N)"), None, false)?
                .to_ascii_lowercase()
                .as_str(),
            "y" | "yes"
        ))
    }
}

/// `claude` on this process's PATH, as a full path (a systemd service does not have the shell's PATH).
fn find_claude(env: &dyn CredentialSource) -> Option<PathBuf> {
    let path = env.env("PATH")?;
    std::env::split_paths(&path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join("claude"))
        .find(|p| p.is_file())
        .filter(|p| !p.to_string_lossy().contains(['"', '\\', '\n']))
}

/// Hide or show typing on the terminal (best effort; a failure only means the token is echoed).
fn stty(arg: &str) {
    let _ = std::process::Command::new("stty").arg(arg).status();
}

fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

pub struct Answers {
    pub user_id: i64,
    /// The Claude Code command: a full path when it was found on PATH.
    pub claude_command: String,
    pub project_dir: PathBuf,
    pub token_file: PathBuf,
    /// Only when it isn't Telegram's own address (tests).
    pub api_base: Option<String>,
}

pub fn render_config(a: &Answers) -> String {
    format!(
        "# Written by `opencode-telegram setup`. Every option is explained in examples/config.example.toml.\n\
         [telegram]\n\
         allowed_user_id = {}\n\
         token_file = {}\n{}\n\
         [opencode]\n\
         claude_command = {}\n\
         project_dir = {}\n",
        a.user_id,
        toml_str(&a.token_file.to_string_lossy()),
        a.api_base
            .as_ref()
            .map(|b| format!("api_base = {}\n", toml_str(b)))
            .unwrap_or_default(),
        toml_str(&a.claude_command),
        toml_str(&a.project_dir.to_string_lossy()),
    )
}

/// Write a file only its owner can read, never replacing an existing one unless `force`.
fn write_private(path: &Path, content: &str, force: bool) -> Result<()> {
    use std::io::Write as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true);
    if force {
        opts.create(true).truncate(true);
    } else {
        opts.create_new(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path).with_context(|| {
        format!(
            "cannot write {} (it may already exist; use --force to replace it)",
            path.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    f.write_all(content.as_bytes())?;
    Ok(())
}

fn make_private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("cannot create {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// The unit file for this machine: this program's path, and the credentials where setup put them.
pub fn render_unit(exe: &Path, config: &Path, credentials: &Path) -> Option<String> {
    let bad = |p: &Path| {
        p.to_string_lossy()
            .chars()
            .any(|c| c.is_whitespace() || c == '%' || c == '"')
    };
    if bad(exe) || bad(config) || bad(credentials) {
        return None;
    }
    let mut out = String::new();
    for line in UNIT.lines() {
        if line.starts_with("ExecStart=") {
            out.push_str(&format!(
                "ExecStart={} run --config {}\n",
                exe.display(),
                config.display()
            ));
        } else if let Some(rest) = line.strip_prefix("LoadCredential=") {
            let name = rest.split(':').next().unwrap_or("");
            out.push_str(&format!("LoadCredential={name}:{}/{name}\n", credentials.display()));
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    Some(out)
}

/// Who wrote the first private message to the bot that arrives from now on: their ID and a label to show them.
/// Messages that were already waiting (old chats with the bot, strangers) are read and thrown away first, so only
/// someone who writes after setup asked for it can be picked, and the caller still asks for confirmation.
async fn detect_user(tg: &telegram::Client, secs: u64) -> Option<(i64, String)> {
    let mut offset = 0;
    for _ in 0..20 {
        let backlog = tg.get_updates_now(offset).await.ok()?;
        match backlog.iter().map(|u| u.update_id).max() {
            Some(last) => offset = last + 1,
            None => break,
        }
    }
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        let updates = tg.get_updates(offset).await.ok()?;
        if let Some(u) = updates.iter().find_map(|u| {
            let m = u.message.as_ref()?;
            let from = m.from.as_ref()?;
            (m.chat.kind == "private" && !from.is_bot && from.id > 0).then_some(from)
        }) {
            let name = u.first_name.clone().unwrap_or_default();
            let label = match &u.username {
                Some(un) => format!("{name} (@{un})"),
                None => name,
            };
            return Some((u.id, label.trim().to_string()));
        }
        if let Some(last) = updates.iter().map(|u| u.update_id).max() {
            offset = last + 1;
        }
    }
    None
}

pub async fn run(
    opts: Options,
    env: &dyn CredentialSource,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> Result<()> {
    let mut io = Io {
        input,
        out,
        hide: opts.interactive,
    };
    let config_dir = opts
        .config_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let cred_dir = config_dir.join("credentials");
    let token_file = cred_dir.join("telegram-bot-token");
    if !opts.force && [&opts.config_path, &token_file].iter().any(|p| p.exists()) {
        bail!(
            "{} or its credential files already exist. Run `opencode-telegram doctor` to check them, edit them by hand, \
             or run setup again with --force to replace them",
            opts.config_path.display()
        );
    }

    io.say("opencode-telegram setup\n");
    io.say("Step 1: your bot. In Telegram, open @BotFather, send /newbot, and copy the token it gives you.");
    let token = match env.env("OPENCODE_TELEGRAM_BOT_TOKEN").filter(|t| !t.trim().is_empty()) {
        Some(t) => {
            io.say("Using the token from OPENCODE_TELEGRAM_BOT_TOKEN.");
            t.trim().to_string()
        }
        None => io.ask("Bot token", None, true)?,
    };
    if token.is_empty() {
        bail!("a bot token is needed");
    }
    let tg_cfg = crate::config::TelegramConfig {
        token: Secret::new(token.clone()),
        allowed_user_id: 0,
        allowed_chat_ids: Vec::new(),
        group_projects: Vec::new(),
        guests: Vec::new(),
        api_base: opts.api_base.clone(),
        poll_timeout_secs: 5,
        owner_name: "the owner".into(),
    };
    let tg = telegram::Client::new(&tg_cfg)?;
    let me = tg.get_me().await.map_err(|e| match e.code() {
        Some(401) | Some(404) => anyhow::anyhow!("Telegram rejected that token; copy it again from @BotFather"),
        _ => anyhow::anyhow!("could not reach Telegram: {e}"),
    })?;
    let bot = me.username.clone().unwrap_or_default();
    io.say(&format!("Token accepted: @{bot}\n"));

    io.say("Step 2: your Telegram user ID. Only this account may use the bot.");
    io.say(&format!(
        "Send any message to @{bot} in a private chat now (only messages sent after this point count), and I'll \
         read your ID from it and ask you to confirm. Or type the number yourself (ask @userinfobot) and press Enter."
    ));
    let user_id = loop {
        let typed = io.ask("User ID (Enter to wait for your message)", None, false)?;
        if let Ok(id) = typed.parse::<i64>()
            && id > 0
        {
            break id;
        }
        if !typed.is_empty() {
            io.say("That isn't a Telegram user ID (a positive number).");
            continue;
        }
        io.say("Waiting for your message...");
        match detect_user(&tg, opts.detect_secs).await {
            Some((id, who)) => {
                io.say(&format!("A message arrived from {who}, Telegram user ID {id}."));
                // The owner can switch the bot to build mode, with edits and shell, so never take this on trust.
                let ok = io.ask("Is that you? Only answer y if it is (y/N)", None, false)?;
                if matches!(ok.trim().to_lowercase().as_str(), "y" | "yes") {
                    break id;
                }
                io.say("Not accepted. Try again, or type your numeric user ID.");
            }
            None => io.say("No new message arrived (or the bot has a webhook set). Type the number instead."),
        }
    };

    io.say("\nStep 3: the project folder Claude Code will work in (the bot starts read-only, so it can only read it).");
    let cwd = std::env::current_dir().ok().map(|p| p.to_string_lossy().into_owned());
    let project_dir = loop {
        let typed = io.ask("Project folder", cwd.as_deref(), false)?;
        let expanded = match (typed.strip_prefix("~/"), env.env("HOME")) {
            (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
            _ => PathBuf::from(&typed),
        };
        match std::fs::canonicalize(&expanded) {
            Ok(p) if p.is_dir() => break p,
            _ => io.say("That folder doesn't exist."),
        }
    };

    io.say("\nStep 4: Claude Code. Install it and log in once by running `claude` yourself (code.claude.com).");
    let found = find_claude(env);
    let claude_command = match &found {
        Some(p) => {
            io.say(&format!(
                "Found it at {} (written to the config as a full path).",
                p.display()
            ));
            p.to_string_lossy().into_owned()
        }
        None => {
            io.say("Couldn't find `claude` on PATH. Give its full path (or leave it and fix the config later).");
            io.ask("Claude Code command", Some("claude"), false)?
        }
    };

    make_private_dir(&cred_dir)?;
    write_private(&token_file, &token, opts.force)?;
    let api_base = (opts.api_base != crate::config::default_api_base()).then(|| opts.api_base.clone());
    let answers = Answers {
        api_base,
        user_id,
        claude_command,
        project_dir,
        token_file,
    };
    write_private(&opts.config_path, &render_config(&answers), opts.force)?;
    io.say(&format!(
        "\nWrote {} and the credential files next to it (owner-only).",
        opts.config_path.display()
    ));

    if opts.interactive && cfg!(target_os = "linux") {
        install_service(&mut io, &opts, env, &cred_dir)?;
    }

    io.say("\nChecking everything (doctor):\n");
    let findings = doctor::diagnose(&opts.config_path, env).await;
    let report = doctor::render(&findings);
    io.say(report.trim_end());
    if doctor::healthy(&findings) {
        io.say(&format!(
            "\nAll set. Send a message to @{bot}. To run it in the foreground: opencode-telegram run"
        ));
    } else {
        io.say("\nSetup wrote the files, but doctor found problems above. Fix them and run `opencode-telegram doctor` again.");
    }
    Ok(())
}

fn install_service(io: &mut Io, opts: &Options, env: &dyn CredentialSource, cred_dir: &Path) -> Result<()> {
    let Some(home) = env.env("HOME") else { return Ok(()) };
    if !io.yes("\nStart the bridge automatically as a user service (systemd)?")? {
        return Ok(());
    }
    let Some(unit) = render_unit(&opts.exe, &opts.config_path, cred_dir) else {
        io.say("Skipped: a path contains a space or special character, which the service file can't hold. Copy contrib/systemd by hand.");
        return Ok(());
    };
    let dir = PathBuf::from(home).join(".config/systemd/user");
    let path = dir.join("opencode-telegram.service");
    std::fs::create_dir_all(&dir)?;
    if path.exists() && !opts.force {
        io.say(&format!(
            "{} already exists; left alone (use --force to replace it).",
            path.display()
        ));
        return Ok(());
    }
    std::fs::write(&path, unit)?;
    io.say(&format!("Wrote {}.", path.display()));
    for args in [
        &["--user", "daemon-reload"][..],
        &["--user", "enable", "--now", "opencode-telegram"][..],
    ] {
        match std::process::Command::new("systemctl").args(args).status() {
            Ok(s) if s.success() => {}
            _ => {
                io.say(&format!(
                    "`systemctl {}` failed; run it yourself to start the service.",
                    args.join(" ")
                ));
                return Ok(());
            }
        }
    }
    io.say("Service enabled and started. Logs: journalctl --user -u opencode-telegram -f");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::path as url_path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    struct Env(Vec<(&'static str, String)>);
    impl CredentialSource for Env {
        fn env(&self, key: &str) -> Option<String> {
            self.0.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone())
        }
    }

    /// A stand-in `claude` in its own folder; returns the folder (put on PATH) and the program's full path.
    fn fake_claude(dir: &Path) -> (PathBuf, PathBuf) {
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let claude = bin.join("claude");
        std::fs::write(
            &claude,
            "#!/bin/sh\ncase \"$1\" in --version) echo '9.9.9';; --help) echo '  --restricted';; esac\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        (bin, claude)
    }

    fn body(v: serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": v}))
    }

    fn opts(dir: &Path, api_base: String) -> Options {
        Options {
            config_path: dir.join("cfg/config.toml"),
            force: false,
            interactive: false,
            api_base,
            detect_secs: 2,
            exe: PathBuf::from("/usr/local/bin/opencode-telegram"),
        }
    }

    /// Answers `getUpdates` with `backlog` the first time (what was waiting before setup asked) and `later` after.
    struct Sequenced {
        backlog: serde_json::Value,
        later: serde_json::Value,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl wiremock::Respond for Sequenced {
        fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            body(if n == 0 {
                self.backlog.clone()
            } else {
                self.later.clone()
            })
        }
    }

    async fn servers(backlog: serde_json::Value, later: serde_json::Value) -> MockServer {
        let tg = MockServer::start().await;
        Mock::given(url_path("/bot123:tok/getMe"))
            .respond_with(body(json!({"id": 1, "is_bot": true, "username": "my_bot"})))
            .mount(&tg)
            .await;
        Mock::given(url_path("/bot123:tok/getWebhookInfo"))
            .respond_with(body(json!({"url": ""})))
            .mount(&tg)
            .await;
        Mock::given(url_path("/bot123:tok/getUpdates"))
            .respond_with(Sequenced {
                backlog,
                later,
                calls: Default::default(),
            })
            .mount(&tg)
            .await;
        tg
    }

    #[tokio::test]
    async fn writes_private_files_that_parse_and_pass_doctor_without_printing_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir(&proj).unwrap();
        // A stranger's old message is waiting; the owner writes after setup asks.
        let stranger = json!([{"update_id": 8, "message": {"message_id": 1, "from": {"id": 666, "is_bot": false},
            "chat": {"id": 666, "type": "private"}, "text": "/start"}}]);
        let update = json!([{"update_id": 9, "message": {"message_id": 1,
            "from": {"id": 4242, "is_bot": false, "first_name": "Ada", "username": "ada"},
            "chat": {"id": 4242, "type": "private"}, "text": "hi"}}]);
        let tg = servers(stranger, update).await;
        let (bin, claude) = fake_claude(dir.path());
        let o = opts(dir.path(), tg.uri());
        let env = Env(vec![
            ("PATH", bin.to_string_lossy().into()),
            ("HOME", dir.path().to_string_lossy().into()),
        ]);
        // token, Enter to detect the ID, confirmation, the project folder (Claude Code is found on PATH)
        let script = format!("123:tok\n\ny\n{}\n", proj.display());
        let mut out = Vec::new();
        run(o, &env, &mut script.as_bytes(), &mut out).await.unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Ada (@ada), Telegram user ID 4242"), "{text}");
        assert!(!text.contains("666"), "{text}");
        assert!(text.contains("All set."), "{text}");
        assert!(!text.contains("123:tok"), "{text}");

        let cfg = dir.path().join("cfg/config.toml");
        let parsed = crate::config::Config::load(&cfg, &env).unwrap();
        assert_eq!(parsed.telegram.allowed_user_id, 4242);
        assert_eq!(parsed.opencode.project_dir, std::fs::canonicalize(&proj).unwrap());
        // Written as a full path, so a service with a shorter PATH still finds it.
        assert_eq!(parsed.opencode.claude_command, claude.to_string_lossy());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("cfg/credentials/telegram-bot-token")).unwrap(),
            "123:tok"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &str| std::fs::metadata(dir.path().join(p)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode("cfg/credentials"), 0o700);
            assert_eq!(mode("cfg/credentials/telegram-bot-token"), 0o600);
            assert_eq!(mode("cfg/config.toml"), 0o600);
        }
    }

    #[test]
    fn only_an_absolute_path_entry_can_provide_claude() {
        let dir = tempfile::tempdir().unwrap();
        let (bin, claude) = fake_claude(dir.path());
        let env = |p: String| Env(vec![("PATH", p)]);
        // A relative entry (`.`, or a bare folder name) never counts, so a `claude` in the project folder isn't saved.
        std::env::set_current_dir(&bin).unwrap();
        assert_eq!(find_claude(&env(".".into())), None);
        assert_eq!(find_claude(&env("bin:".into())), None);
        assert_eq!(find_claude(&env(bin.to_string_lossy().into())), Some(claude));
    }

    #[tokio::test]
    async fn a_detected_person_who_is_not_confirmed_never_becomes_the_owner() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir(&proj).unwrap();
        let update = json!([{"update_id": 9, "message": {"message_id": 1,
            "from": {"id": 666, "is_bot": false, "first_name": "Mallory"},
            "chat": {"id": 666, "type": "private"}, "text": "hi"}}]);
        let tg = servers(json!([]), update).await;
        let (bin, _claude) = fake_claude(dir.path());
        let env = Env(vec![
            ("PATH", bin.to_string_lossy().into()),
            ("HOME", dir.path().to_string_lossy().into()),
        ]);
        // Detect, answer "n", then type the real ID.
        let script = format!("123:tok\n\nn\n4242\n{}\n", proj.display());
        let mut out = Vec::new();
        run(opts(dir.path(), tg.uri()), &env, &mut script.as_bytes(), &mut out)
            .await
            .unwrap();
        let cfg = crate::config::Config::load(&dir.path().join("cfg/config.toml"), &env).unwrap();
        assert_eq!(cfg.telegram.allowed_user_id, 4242);
    }

    #[tokio::test]
    async fn a_rejected_token_writes_nothing_and_existing_files_are_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let tg = MockServer::start().await;
        Mock::given(url_path("/bot1:bad/getMe"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"ok": false, "error_code": 401, "description": "Unauthorized"})),
            )
            .mount(&tg)
            .await;
        let env = Env(vec![("PATH", String::new())]);
        let err = run(
            opts(dir.path(), tg.uri()),
            &env,
            &mut "1:bad\n".as_bytes(),
            &mut Vec::new(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("rejected that token"), "{err}");
        assert!(!dir.path().join("cfg").exists());

        std::fs::create_dir(dir.path().join("cfg")).unwrap();
        std::fs::write(dir.path().join("cfg/config.toml"), "keep me").unwrap();
        let err = run(opts(dir.path(), tg.uri()), &env, &mut "".as_bytes(), &mut Vec::new())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("--force"), "{err}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("cfg/config.toml")).unwrap(),
            "keep me"
        );
    }

    #[test]
    fn unit_uses_this_program_and_the_real_credential_folder() {
        let unit = render_unit(
            Path::new("/opt/bin/opencode-telegram"),
            Path::new("/h/c/config.toml"),
            Path::new("/h/c/credentials"),
        )
        .unwrap();
        assert!(unit.contains("ExecStart=/opt/bin/opencode-telegram run --config /h/c/config.toml\n"));
        assert!(unit.contains("LoadCredential=telegram-bot-token:/h/c/credentials/telegram-bot-token\n"));
        assert!(!unit.contains("opencode-password"));
        assert!(unit.contains("StateDirectory=opencode-telegram"));
        assert!(render_unit(Path::new("/a b/x"), Path::new("/c"), Path::new("/d")).is_none());
    }

    #[test]
    fn a_path_with_quotes_is_escaped_in_the_config() {
        let a = Answers {
            user_id: 5,
            claude_command: "/x/claude".into(),
            project_dir: PathBuf::from("/p/\"q\""),
            token_file: PathBuf::from("/t"),
            api_base: None,
        };
        let text = render_config(&a);
        let v: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(v["opencode"]["project_dir"].as_str(), Some("/p/\"q\""));
    }
}
