//! `opencode-telegram doctor`: look at everything the bridge needs, report each thing as ok, a warning or a
//! failure, and say how to fix it. It never prints a credential and never changes anything: it only reads
//! the config and credential files, asks Telegram `getMe` and `getWebhookInfo`, and runs `claude --version` and `claude --help`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::config::{Config, CredentialSource};
use crate::{ollama, telegram};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone)]
pub struct Finding {
    pub level: Level,
    pub name: &'static str,
    pub detail: String,
    /// What to do about it; only for warnings and failures.
    pub fix: Option<String>,
}

fn ok(name: &'static str, detail: impl Into<String>) -> Finding {
    Finding {
        level: Level::Ok,
        name,
        detail: detail.into(),
        fix: None,
    }
}

fn warn(name: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Finding {
    Finding {
        level: Level::Warn,
        name,
        detail: detail.into(),
        fix: Some(fix.into()),
    }
}

fn fail(name: &'static str, detail: impl Into<String>, fix: impl Into<String>) -> Finding {
    Finding {
        level: Level::Fail,
        name,
        detail: detail.into(),
        fix: Some(fix.into()),
    }
}

/// True when nothing failed (warnings are fine).
pub fn healthy(findings: &[Finding]) -> bool {
    findings.iter().all(|f| f.level != Level::Fail)
}

pub fn render(findings: &[Finding]) -> String {
    let mut out = String::new();
    for f in findings {
        let mark = match f.level {
            Level::Ok => "ok  ",
            Level::Warn => "warn",
            Level::Fail => "FAIL",
        };
        let _ = writeln!(out, "[{mark}] {}: {}", f.name, f.detail);
        if let Some(fix) = &f.fix {
            let _ = writeln!(out, "       fix: {fix}");
        }
    }
    let fails = findings.iter().filter(|f| f.level == Level::Fail).count();
    let warns = findings.iter().filter(|f| f.level == Level::Warn).count();
    let _ = match (fails, warns) {
        (0, 0) => writeln!(out, "\nAll checks passed."),
        (0, w) => writeln!(out, "\nNo failures; {w} warning(s)."),
        (f, w) => writeln!(
            out,
            "\n{f} failure(s), {w} warning(s). Fix the failures, then run doctor again."
        ),
    };
    out
}

/// Run every check. Checks that need the config are skipped when it can't be read, and the network checks
/// when the pieces they need (token, password) are missing, so one problem doesn't hide the others.
pub async fn diagnose(path: &Path, env: &dyn CredentialSource) -> Vec<Finding> {
    let mut out = Vec::new();
    if !path.exists() {
        out.push(fail(
            "config file",
            format!("{} does not exist", path.display()),
            "create it from examples/config.example.toml (allowed_user_id and project_dir are the minimum)",
        ));
        out.extend(tool_checks(env));
        return out;
    }
    // Load without the token first, so a missing token is reported on its own line.
    let cfg = match Config::load_for_watch(path, env) {
        Ok(cfg) => {
            out.push(ok("config file", path.display().to_string()));
            cfg
        }
        Err(e) => {
            out.push(fail(
                "config file",
                format!("{e:#}"),
                "fix the setting named above; examples/config.example.toml shows every option",
            ));
            out.extend(tool_checks(env));
            return out;
        }
    };
    let have_token = match Config::load(path, env) {
        Ok(_) => {
            out.push(ok("bot token", "found (not shown)"));
            true
        }
        Err(e) => {
            out.push(fail(
                "bot token",
                format!("{e:#}"),
                "store it in ~/.config/opencode-telegram/credentials/telegram-bot-token (chmod 600) or set OPENCODE_TELEGRAM_BOT_TOKEN; get one from @BotFather",
            ));
            false
        }
    };
    out.extend(file_checks(path, &cfg, env));
    out.extend(project_checks(&cfg));
    out.extend(tool_checks(env));
    out.extend(ollama_checks(&cfg).await);
    if have_token {
        let with_token = Config::load(path, env).unwrap_or_else(|_| cfg.clone());
        out.extend(telegram_checks(&with_token).await);
    }
    out.extend(claude_checks(&cfg, env).await);
    out
}

/// The chat model, when `[ollama]` is enabled (Ollama, or a model Claude Code serves). Only warnings: the bridge works
/// without it (plain messages then say the model isn't answering), so a stopped Ollama never makes `doctor` fail.
async fn ollama_checks(cfg: &Config) -> Vec<Finding> {
    use crate::config::ChatBackend;
    let Some(o) = &cfg.ollama else { return Vec::new() };
    if o.backend == ChatBackend::ClaudeCode {
        return vec![claude_chat_check(o)];
    }
    let client = match ollama::Client::new(o) {
        Ok(c) => c,
        Err(e) => return vec![fail("Ollama", e.to_string(), "this is a bug; please report it")],
    };
    vec![match client.models().await {
        Ok(have) if ollama::has_model(&have, &o.model) => ok(
            "Ollama chat model",
            format!("{} available at {}; plain messages chat with it", o.model, o.url),
        ),
        Ok(have) => warn(
            "Ollama chat model",
            format!(
                "Ollama is running but has no model {:?} (it has: {})",
                o.model,
                have.join(", ")
            ),
            format!("run `ollama pull {}`, or set chat.model to one you have", o.model),
        ),
        Err(e @ ollama::Error::Unreachable(_)) => warn(
            "Ollama chat model",
            e.to_string(),
            format!(
                "start Ollama (`ollama serve`) and check chat.url ({}); until then plain messages say the chat model isn't answering",
                o.url
            ),
        ),
        Err(e) => warn(
            "Ollama chat model",
            e.to_string(),
            "check that chat.url points at an Ollama server",
        ),
    }]
}

/// The chat model when Claude Code serves it (`chat.backend = "claude_code"`). Claude Code has no model list to ask,
/// so the name is only shown; a wrong one shows up as an error on the first chat message.
fn claude_chat_check(o: &crate::config::OllamaConfig) -> Finding {
    ok(
        "Claude Code chat model",
        format!(
            "{} (served by Claude Code; what you write to it, and project context for the owner, goes to its provider)",
            o.model
        ),
    )
}

fn project_checks(cfg: &Config) -> Vec<Finding> {
    let mut out = Vec::new();
    for (name, dir) in &cfg.opencode.projects {
        if dir.is_dir() {
            out.push(ok("project folder", format!("{name}: {}", dir.display())));
        } else {
            out.push(fail(
                "project folder",
                format!("{name}: {} is not a folder", dir.display()),
                "create it, or point the project at an existing folder (opencode.project_dir / [opencode.projects])",
            ));
        }
    }
    match cfg.database.parent() {
        Some(p) if p.is_dir() => out.push(ok("database", format!("{}", cfg.database.display()))),
        _ => out.push(ok(
            "database",
            format!("{} (its folder is created on first start)", cfg.database.display()),
        )),
    }
    out
}

/// Credential files other users can read. Only files the config or the default folder name are looked at.
#[cfg(unix)]
fn file_checks(config_path: &Path, _cfg: &Config, env: &dyn CredentialSource) -> Vec<Finding> {
    use std::os::unix::fs::PermissionsExt;
    let mut files: Vec<PathBuf> = Vec::new();
    if let Ok(text) = std::fs::read_to_string(config_path)
        && let Ok(v) = toml::from_str::<toml::Value>(&text)
    {
        let home = env.env("HOME").map(PathBuf::from);
        for (table, key) in [("telegram", "token_file")] {
            if let Some(p) = v.get(table).and_then(|t| t.get(key)).and_then(|p| p.as_str()) {
                let p = PathBuf::from(p);
                files.push(match (p.strip_prefix("~"), &home) {
                    (Ok(rest), Some(h)) => h.join(rest),
                    _ => p,
                });
            }
        }
    }
    if let Some(dir) = config_path.parent().map(|p| p.join("credentials"))
        && let Ok(rd) = std::fs::read_dir(dir)
    {
        files.extend(rd.flatten().map(|e| e.path()));
    }
    files.sort();
    files.dedup();
    let loose: Vec<String> = files
        .iter()
        .filter(|p| p.is_file())
        .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.permissions().mode() & 0o077 != 0))
        .map(|p| p.display().to_string())
        .collect();
    if loose.is_empty() {
        vec![ok("credential files", "not readable by other users")]
    } else {
        vec![warn(
            "credential files",
            format!("readable by other users: {}", loose.join(", ")),
            "chmod 600 on each file (and chmod 700 on their folder)",
        )]
    }
}

#[cfg(not(unix))]
fn file_checks(_: &Path, _: &Config, _: &dyn CredentialSource) -> Vec<Finding> {
    Vec::new()
}

fn find_in_path(env: &dyn CredentialSource, name: &str) -> Option<PathBuf> {
    let path = env.env("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(name)).find(|p| p.is_file())
}

fn tool_checks(env: &dyn CredentialSource) -> Vec<Finding> {
    let mut out = Vec::new();
    match find_in_path(env, "gh") {
        Some(_) => out.push(ok("gh command", "found (used by /spawn #n and the push-and-PR card)")),
        None => out.push(warn(
            "gh command",
            "not on PATH",
            "optional: install the GitHub CLI and run `gh auth login` to use /spawn #<issue> and pull requests from Telegram",
        )),
    }
    if find_in_path(env, "systemctl").is_none() {
        out.push(warn(
            "systemd",
            "systemctl not found, so the user service in contrib/systemd can't be used",
            "run `opencode-telegram run` under another supervisor (tmux, launchd, ...)",
        ));
    }
    out
}

async fn telegram_checks(cfg: &Config) -> Vec<Finding> {
    let mut out = Vec::new();
    let tg = match telegram::Client::new(&cfg.telegram) {
        Ok(c) => c,
        Err(e) => return vec![fail("Telegram", e.to_string(), "this is a bug; please report it")],
    };
    match tg.get_me().await {
        Ok(me) => out.push(ok(
            "Telegram bot",
            format!("@{}", me.username.as_deref().unwrap_or("(no username)")),
        )),
        Err(e) if matches!(e.code(), Some(401) | Some(404)) => {
            out.push(fail(
                "Telegram bot",
                "Telegram rejected the bot token",
                "copy the token again from @BotFather (/mybots, then API Token)",
            ));
            return out;
        }
        Err(e) => {
            out.push(fail(
                "Telegram bot",
                e.to_string(),
                "check this machine's internet connection to api.telegram.org",
            ));
            return out;
        }
    }
    match tg.get_webhook_info().await {
        Ok(h) if h.url.is_empty() => out.push(ok("Telegram webhook", "none (long polling works)")),
        Ok(_) => out.push(fail(
            "Telegram webhook",
            "the bot already delivers updates to a webhook, so long polling can't run",
            "remove the webhook (Bot API deleteWebhook) if nothing else uses it",
        )),
        Err(e) => out.push(warn("Telegram webhook", e.to_string(), "run doctor again")),
    }
    out
}

/// The Claude Code backend: the command exists and answers `--version` (it also has to be logged in; that can only
/// be seen by running a prompt, which doctor never does).
async fn claude_checks(cfg: &Config, env: &dyn CredentialSource) -> Vec<Finding> {
    let mut out = claude_command_checks(cfg).await;
    out.extend(claude_path_check(cfg, env));
    out
}

/// A user service started by systemd has a short PATH (`/usr/local/bin:/usr/bin:/bin`), not the shell's: a `claude`
/// that only the shell finds (typically `~/.local/bin/claude`) runs under `doctor` but not under the service.
fn claude_path_check(cfg: &Config, env: &dyn CredentialSource) -> Option<Finding> {
    let cmd = &cfg.opencode.claude_command;
    if cmd.contains('/') {
        return None;
    }
    let found = find_in_path(env, cmd)?;
    let home = PathBuf::from(env.env("HOME")?);
    found.starts_with(&home).then(|| {
        warn(
            "Claude Code PATH",
            format!(
                "`{cmd}` is found at {} through your shell's PATH, which a systemd service does not have",
                found.display()
            ),
            format!("set opencode.claude_command = \"{}\" in the config", found.display()),
        )
    })
}

async fn claude_command_checks(cfg: &Config) -> Vec<Finding> {
    const NAME: &str = "Claude Code";
    let cmd = &cfg.opencode.claude_command;
    let run = tokio::process::Command::new(cmd)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(std::time::Duration::from_secs(20), run).await {
        Ok(Ok(o)) if o.status.success() => {
            let version = String::from_utf8_lossy(&o.stdout).trim().to_string();
            // The bridge relies on `--restricted` to keep the file tools inside the project folder.
            let help = tokio::process::Command::new(cmd)
                .arg("--help")
                .stdin(std::process::Stdio::null())
                .kill_on_drop(true)
                .output();
            match tokio::time::timeout(std::time::Duration::from_secs(20), help).await {
                Ok(Ok(h)) if String::from_utf8_lossy(&h.stdout).contains("--restricted") => vec![ok(
                    NAME,
                    format!(
                        "`{cmd}` is {version} (the coding backend; run `{cmd}` once yourself to be sure it is logged in)"
                    ),
                )],
                _ => vec![fail(
                    NAME,
                    format!(
                        "`{cmd}` ({version}) has no --restricted option, which keeps its file tools inside the project folder"
                    ),
                    "update Claude Code",
                )],
            }
        }
        Ok(Ok(o)) => vec![fail(
            NAME,
            format!("`{cmd} --version` failed with {}", o.status),
            "check the Claude Code installation, or set opencode.claude_command",
        )],
        _ => vec![fail(
            NAME,
            format!("cannot run `{cmd}`"),
            "install Claude Code, put it on PATH or set opencode.claude_command to its full path",
        )],
    }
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

    fn by_name<'a>(f: &'a [Finding], name: &str) -> &'a Finding {
        f.iter()
            .find(|x| x.name == name)
            .unwrap_or_else(|| panic!("no finding {name}: {f:?}"))
    }

    async fn ollama_findings(url: &str) -> Vec<Finding> {
        let text = format!(
            "[telegram]\nallowed_user_id = 5\n[opencode]\nproject_dir = \"/srv/p\"\n[ollama]\nenabled = true\nurl = \"{url}\"\nmodel = \"qwen3:4b\"\n"
        );
        let cfg = Config::parse(&text, &Env(vec![("OPENCODE_TELEGRAM_BOT_TOKEN", "1:a".into())])).unwrap();
        ollama_checks(&cfg).await
    }

    #[tokio::test]
    async fn the_chat_model_check_reports_ok_missing_model_and_unreachable_as_warnings() {
        let ol = MockServer::start().await;
        Mock::given(url_path("/api/tags"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [{"name": "qwen3:4b"}]})))
            .mount(&ol)
            .await;
        let f = ollama_findings(&ol.uri()).await;
        assert_eq!(by_name(&f, "Ollama chat model").level, Level::Ok);

        ol.reset().await;
        Mock::given(url_path("/api/tags"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": [{"name": "llama3:latest"}]})))
            .mount(&ol)
            .await;
        let f = ollama_findings(&ol.uri()).await;
        let w = by_name(&f, "Ollama chat model");
        assert_eq!(w.level, Level::Warn);
        assert!(w.fix.as_deref().unwrap().contains("ollama pull qwen3:4b"));

        // Nothing listens on port 1 (a dropped mock server may stay up in wiremock's pool).
        let f = ollama_findings("http://127.0.0.1:1").await;
        assert_eq!(by_name(&f, "Ollama chat model").level, Level::Warn);
        assert!(healthy(&f), "a stopped Ollama is a warning, not a failure");
    }

    #[tokio::test]
    async fn no_chat_model_check_when_it_is_off() {
        let cfg = Config::parse(
            "[telegram]\nallowed_user_id = 5\n[opencode]\nproject_dir = \"/srv/p\"\n",
            &Env(vec![("OPENCODE_TELEGRAM_BOT_TOKEN", "1:a".into())]),
        )
        .unwrap();
        assert!(ollama_checks(&cfg).await.is_empty());
    }

    #[tokio::test]
    async fn a_missing_config_is_one_failure_with_a_fix() {
        let dir = tempfile::tempdir().unwrap();
        let env = Env(vec![("PATH", String::new())]);
        let f = diagnose(&dir.path().join("config.toml"), &env).await;
        assert_eq!(by_name(&f, "config file").level, Level::Fail);
        assert!(!healthy(&f));
        assert!(render(&f).contains("fix: create it from examples/config.example.toml"));
    }

    /// A stand-in for the `claude` command: answers `--version` and lists `--restricted` in `--help`.
    #[cfg(unix)]
    fn fake_claude(dir: &Path, restricted: bool) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("claude");
        let help = if restricted {
            "  --restricted  keep file tools in the project"
        } else {
            "  --print"
        };
        std::fs::write(
            &path,
            format!("#!/bin/sh\ncase \"$1\" in --version) echo '9.9.9 (Claude Code)';; --help) echo '{help}';; esac\n"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn config_text(extra_telegram: &str, claude: &Path, proj: &Path, db: &Path) -> String {
        format!(
            "[telegram]\nallowed_user_id = 5\n{extra_telegram}\n[opencode]\nclaude_command = \"{}\"\nproject_dir = \"{}\"\n[storage]\ndatabase = \"{}\"\n",
            claude.display(),
            proj.display(),
            db.display()
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn everything_ok_against_a_mock_telegram_and_nothing_secret_is_printed() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir(&proj).unwrap();
        let tg = MockServer::start().await;
        let ok_body = |v: serde_json::Value| ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": v}));
        Mock::given(url_path("/bot123:secret-token/getMe"))
            .respond_with(ok_body(json!({"id": 1, "is_bot": true, "username": "my_bot"})))
            .mount(&tg)
            .await;
        Mock::given(url_path("/bot123:secret-token/getWebhookInfo"))
            .respond_with(ok_body(json!({"url": ""})))
            .mount(&tg)
            .await;
        let bin = tempfile::tempdir().unwrap();
        let claude = fake_claude(bin.path(), true);
        let cfg = dir.path().join("config.toml");
        std::fs::write(
            &cfg,
            config_text(
                &format!("api_base = \"{}\"", tg.uri()),
                &claude,
                &proj,
                &dir.path().join("state/q.sqlite3"),
            ),
        )
        .unwrap();
        let env = Env(vec![
            ("PATH", String::new()),
            ("OPENCODE_TELEGRAM_BOT_TOKEN", "123:secret-token".into()),
        ]);
        let f = diagnose(&cfg, &env).await;
        assert!(healthy(&f), "{}", render(&f));
        assert_eq!(by_name(&f, "Telegram bot").detail, "@my_bot");
        assert_eq!(by_name(&f, "Claude Code").level, Level::Ok);
        let text = render(&f);
        assert!(!text.contains("secret-token"), "{text}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_bad_token_and_a_claude_that_cannot_run_are_each_reported() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir(&proj).unwrap();
        let tg = MockServer::start().await;
        Mock::given(url_path("/bot1:bad/getMe"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"ok": false, "error_code": 401, "description": "Unauthorized"})),
            )
            .mount(&tg)
            .await;
        let cfg = dir.path().join("config.toml");
        std::fs::write(
            &cfg,
            config_text(
                &format!("api_base = \"{}\"", tg.uri()),
                &dir.path().join("no-such-claude"),
                &proj,
                &dir.path().join("q.sqlite3"),
            ),
        )
        .unwrap();
        let env = Env(vec![
            ("PATH", String::new()),
            ("OPENCODE_TELEGRAM_BOT_TOKEN", "1:bad".into()),
        ]);
        let f = diagnose(&cfg, &env).await;
        assert!(!healthy(&f));
        assert_eq!(by_name(&f, "Telegram bot").level, Level::Fail);
        let c = by_name(&f, "Claude Code");
        assert_eq!(c.level, Level::Fail);
        assert!(c.fix.as_deref().unwrap().contains("opencode.claude_command"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_claude_without_restricted_fails() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir(&proj).unwrap();
        let bin = tempfile::tempdir().unwrap();
        let claude = fake_claude(bin.path(), false);
        let cfg = Config::parse(
            &config_text("", &claude, &proj, &dir.path().join("q.sqlite3")),
            &Env(vec![("OPENCODE_TELEGRAM_BOT_TOKEN", "1:a".into())]),
        )
        .unwrap();
        let f = claude_checks(&cfg, &Env(vec![])).await;
        assert_eq!(by_name(&f, "Claude Code").level, Level::Fail);
        assert!(by_name(&f, "Claude Code").detail.contains("--restricted"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_claude_that_only_the_shells_path_has_is_flagged_for_systemd() {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join(".local/bin");
        std::fs::create_dir_all(&bin).unwrap();
        fake_claude(&bin, true);
        let env = Env(vec![
            ("PATH", bin.display().to_string()),
            ("HOME", home.path().display().to_string()),
            ("OPENCODE_TELEGRAM_BOT_TOKEN", "1:a".into()),
        ]);
        // The default command name `claude`, found only under HOME.
        let cfg = Config::parse(
            "[telegram]\nallowed_user_id = 5\n[opencode]\nproject_dir = \"/srv/p\"\n",
            &env,
        )
        .unwrap();
        let f = claude_checks(&cfg, &env).await;
        let w = by_name(&f, "Claude Code PATH");
        assert_eq!(w.level, Level::Warn);
        assert!(w.fix.as_deref().unwrap().contains(".local/bin/claude"), "{w:?}");
        // An absolute command needs no such warning.
        let abs = Config::parse(
            &format!(
                "[telegram]\nallowed_user_id = 5\n[opencode]\nclaude_command = \"{}/claude\"\nproject_dir = \"/srv/p\"\n",
                bin.display()
            ),
            &env,
        )
        .unwrap();
        assert!(
            claude_checks(&abs, &env)
                .await
                .iter()
                .all(|x| x.name != "Claude Code PATH")
        );
    }

    #[tokio::test]
    async fn a_missing_token_and_loose_credential_files_are_reported_without_network() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir(&proj).unwrap();
        let creds = dir.path().join("credentials");
        std::fs::create_dir(&creds).unwrap();
        let loose = creds.join("telegram-bot-token");
        std::fs::write(&loose, "pw").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        let cfg = dir.path().join("config.toml");
        std::fs::write(
            &cfg,
            format!(
                "[telegram]\nallowed_user_id = 5\n[opencode]\nproject_dir = \"{}\"\n[storage]\ndatabase = \"{}\"\n",
                proj.display(),
                dir.path().join("q.sqlite3").display()
            ),
        )
        .unwrap();
        let f = diagnose(&cfg, &Env(vec![("PATH", String::new())])).await;
        assert_eq!(by_name(&f, "bot token").level, Level::Fail);
        #[cfg(unix)]
        assert_eq!(by_name(&f, "credential files").level, Level::Warn);
        assert!(f.iter().all(|x| x.name != "Telegram bot"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_token_file_named_in_the_config_is_checked_for_loose_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir(&proj).unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "123:abc").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o640)).unwrap();
        let cfg = dir.path().join("config.toml");
        std::fs::write(
            &cfg,
            format!(
                "[telegram]\nallowed_user_id = 5\ntoken_file = \"{}\"\n[opencode]\nproject_dir = \"{}\"\n[storage]\ndatabase = \"{}\"\n",
                token.display(),
                proj.display(),
                dir.path().join("q.sqlite3").display()
            ),
        )
        .unwrap();
        let f = diagnose(&cfg, &Env(vec![("PATH", String::new())])).await;
        let c = by_name(&f, "credential files");
        assert_eq!(c.level, Level::Warn);
        assert!(c.detail.contains("token"), "{c:?}");
    }
}
