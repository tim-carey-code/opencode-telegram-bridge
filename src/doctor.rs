//! `opencode-telegram doctor`: look at everything the bridge needs, report each thing as ok, a warning or a
//! failure, and say how to fix it. It never prints a credential and never changes anything: it only reads
//! the config and credential files, asks Telegram `getMe` and `getWebhookInfo`, and makes one `GET` to OpenCode.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::config::{Config, CredentialSource};
use crate::{ollama, opencode, telegram};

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

/// When doctor runs outside the service (no `$CREDENTIALS_DIRECTORY`) and the bot token sits next to the config as a
/// systemd-encrypted `.cred` file (`LoadCredentialEncrypted=`), only the service can read it. Returns the command that
/// runs doctor with the same credentials, built from the `.cred` files that exist.
fn sealed_credentials_command(config: &Path, env: &dyn CredentialSource) -> Option<String> {
    use crate::config::{BOT_TOKEN_CREDENTIAL, OPENCODE_PASSWORD_CREDENTIAL};
    if env.env("CREDENTIALS_DIRECTORY").is_some_and(|d| !d.is_empty()) {
        return None;
    }
    let dir = config.parent()?.join("credentials");
    let token = dir.join(format!("{BOT_TOKEN_CREDENTIAL}.cred"));
    if !token.is_file() {
        return None;
    }
    let mut cmd = String::from("systemd-run --user --pipe --wait --collect --quiet -E PATH=\"$PATH\"");
    for name in [BOT_TOKEN_CREDENTIAL, OPENCODE_PASSWORD_CREDENTIAL] {
        let file = dir.join(format!("{name}.cred"));
        if file.is_file() {
            let _ = write!(
                cmd,
                " -p {}",
                sh_quote(&format!("LoadCredentialEncrypted={name}:{}", file.display()))
            );
        }
    }
    let exe = std::env::current_exe().map_or_else(|_| "opencode-telegram".to_string(), |p| p.display().to_string());
    let _ = write!(
        cmd,
        " {} doctor --config {}",
        sh_quote(&exe),
        sh_quote(&config.display().to_string())
    );
    Some(cmd)
}

/// Single-quote `s` for a POSIX shell unless it is plainly safe.
fn sh_quote(s: &str) -> String {
    if s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-:=+@,".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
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
    let sealed = sealed_credentials_command(path, env);
    let have_token = match Config::load(path, env) {
        Ok(_) => {
            out.push(ok("bot token", "found (not shown)"));
            true
        }
        Err(_) if sealed.is_some() => {
            out.push(warn(
                "bot token",
                "encrypted for the systemd service (credentials/telegram-bot-token.cred), so only the service can \
                 read it; Telegram and OpenCode were not checked",
                format!(
                    "to check them with the service's credentials, run: {}",
                    sealed.as_deref().unwrap_or_default()
                ),
            ));
            false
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
        let cfg = Config::load(path, env).unwrap_or(cfg);
        out.extend(telegram_checks(&cfg).await);
        out.extend(opencode_checks(&cfg).await);
    } else if sealed.is_none() {
        out.extend(opencode_checks(&cfg).await);
    }
    out
}

/// The chat model, when `[ollama]` is enabled (Ollama, or a model OpenCode serves). Only warnings: the bridge works
/// without it (plain messages then say the model isn't answering), so a stopped Ollama never makes `doctor` fail.
async fn ollama_checks(cfg: &Config) -> Vec<Finding> {
    use crate::config::ChatBackend;
    let Some(o) = &cfg.ollama else { return Vec::new() };
    if o.backend == ChatBackend::OpenCode {
        return vec![opencode_chat_check(cfg, o).await];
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
            format!("run `ollama pull {}`, or set ollama.model to one you have", o.model),
        ),
        Err(e @ ollama::Error::Unreachable(_)) => warn(
            "Ollama chat model",
            e.to_string(),
            format!(
                "start Ollama (`ollama serve`) and check ollama.url ({}); until then plain messages say the chat model isn't answering",
                o.url
            ),
        ),
        Err(e) => warn(
            "Ollama chat model",
            e.to_string(),
            "check that ollama.url points at an Ollama server",
        ),
    }]
}

/// The chat model when OpenCode serves it (`ollama.backend = "opencode"`): listed among OpenCode's models.
async fn opencode_chat_check(cfg: &Config, o: &crate::config::OllamaConfig) -> Finding {
    const NAME: &str = "OpenCode chat model";
    let oc = match crate::opencode::Client::new(&cfg.opencode) {
        Ok(c) => c,
        Err(e) => return fail(NAME, e.to_string(), "this is a bug; please report it"),
    };
    let model = match crate::chat_model::ChatModel::new(o, &oc) {
        Ok(m) => m,
        Err(e) => return fail(NAME, e.to_string(), "this is a bug; please report it"),
    };
    let dir = cfg.opencode.project_dir.to_string_lossy().into_owned();
    match model.missing(&dir).await {
        Ok(None) => ok(
            NAME,
            format!(
                "{} is available in OpenCode; plain messages chat with it (what you write to it, and project context for the owner, goes to its provider)",
                o.model
            ),
        ),
        Ok(Some(have)) => warn(
            NAME,
            format!(
                "OpenCode has no model {:?} (it has {} models, e.g. {})",
                o.model,
                have.len(),
                have.iter().take(5).cloned().collect::<Vec<_>>().join(", ")
            ),
            "connect the model's provider in OpenCode (opencode providers login), or set ollama.model to provider/model of one it lists; the chat call uses OpenCode's global configuration, so a provider that only a project's opencode.json defines won't work for chat",
        ),
        Err(e) => warn(
            NAME,
            e.to_string(),
            "start OpenCode; until then plain messages say the chat model isn't answering",
        ),
    }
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
        for (table, key) in [("telegram", "token_file"), ("opencode", "password_file")] {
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
    match find_in_path(env, "opencode") {
        Some(_) => out.push(ok("opencode command", "found")),
        None => out.push(warn(
            "opencode command",
            "not on PATH",
            "install OpenCode (https://opencode.ai); it is also what `opencode service get password` needs",
        )),
    }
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

async fn opencode_checks(cfg: &Config) -> Vec<Finding> {
    let mut out = Vec::new();
    let oc = match opencode::Client::new(&cfg.opencode) {
        Ok(c) => c,
        Err(e) => return vec![fail("OpenCode", e.to_string(), "this is a bug; please report it")],
    };
    if cfg.opencode.password.is_none() {
        out.push(warn(
            "OpenCode password",
            "none configured; OpenCode V2 always has one",
            "run `opencode service get password` and store it in ~/.config/opencode-telegram/credentials/opencode-password",
        ));
    }
    let dir = cfg.opencode.project_dir.to_string_lossy().into_owned();
    match oc.list_agents(&dir).await {
        Ok(agents) if agents.iter().any(|a| a.id == cfg.opencode.agent) => {
            out.push(ok(
                "OpenCode",
                format!(
                    "reachable at {}, agent {:?} available",
                    cfg.opencode.url, cfg.opencode.agent
                ),
            ));
        }
        Ok(agents) => {
            let names: Vec<_> = agents.iter().map(|a| a.id.as_str()).collect();
            out.push(fail(
                "OpenCode agent",
                format!("no agent {:?}; available: {}", cfg.opencode.agent, names.join(", ")),
                "set opencode.agent to one of those (\"plan\" is the read-only default)",
            ));
        }
        Err(e) if e.is_unauthorized() => out.push(fail(
            "OpenCode",
            "OpenCode rejected the credentials",
            "run `opencode service get password` and store its output as the opencode-password credential",
        )),
        Err(e @ opencode::Error::Transport(_)) => out.push(fail(
            "OpenCode",
            e.to_string(),
            "start the OpenCode service (for example `opencode service restart`) and check opencode.url",
        )),
        Err(e) => out.push(fail(
            "OpenCode",
            e.to_string(),
            "check that opencode.url points at an OpenCode V2 service",
        )),
    }
    out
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

    #[tokio::test]
    async fn everything_ok_against_mock_servers_and_nothing_secret_is_printed() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir(&proj).unwrap();
        let tg = MockServer::start().await;
        let oc = MockServer::start().await;
        let ok_body = |v: serde_json::Value| ResponseTemplate::new(200).set_body_json(json!({"ok": true, "result": v}));
        Mock::given(url_path("/bot123:secret-token/getMe"))
            .respond_with(ok_body(json!({"id": 1, "is_bot": true, "username": "my_bot"})))
            .mount(&tg)
            .await;
        Mock::given(url_path("/bot123:secret-token/getWebhookInfo"))
            .respond_with(ok_body(json!({"url": ""})))
            .mount(&tg)
            .await;
        Mock::given(url_path("/api/agent"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [{"id": "plan"}]})))
            .mount(&oc)
            .await;
        let cfg = dir.path().join("config.toml");
        std::fs::write(
            &cfg,
            format!(
                "[telegram]\nallowed_user_id = 5\napi_base = \"{}\"\n[opencode]\nurl = \"{}\"\nproject_dir = \"{}\"\n[storage]\ndatabase = \"{}\"\n",
                tg.uri(),
                oc.uri(),
                proj.display(),
                dir.path().join("state/q.sqlite3").display()
            ),
        )
        .unwrap();
        let env = Env(vec![
            ("PATH", String::new()),
            ("OPENCODE_TELEGRAM_BOT_TOKEN", "123:secret-token".into()),
            ("OPENCODE_PASSWORD", "very-secret-pw".into()),
        ]);
        let f = diagnose(&cfg, &env).await;
        assert!(healthy(&f), "{}", render(&f));
        assert_eq!(by_name(&f, "Telegram bot").detail, "@my_bot");
        assert_eq!(by_name(&f, "OpenCode").level, Level::Ok);
        let text = render(&f);
        assert!(
            !text.contains("secret-token") && !text.contains("very-secret-pw"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn bad_token_missing_password_and_unreachable_opencode_are_each_reported() {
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
            format!(
                "[telegram]\nallowed_user_id = 5\napi_base = \"{}\"\n[opencode]\nurl = \"http://127.0.0.1:9\"\nproject_dir = \"{}\"\n[storage]\ndatabase = \"{}\"\n",
                tg.uri(),
                proj.display(),
                dir.path().join("q.sqlite3").display()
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
        assert_eq!(by_name(&f, "OpenCode password").level, Level::Warn);
        assert_eq!(by_name(&f, "OpenCode").level, Level::Fail);
        assert!(
            by_name(&f, "OpenCode")
                .fix
                .as_deref()
                .unwrap()
                .contains("opencode service")
        );
    }

    #[tokio::test]
    async fn a_missing_token_and_loose_credential_files_are_reported_without_network() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir(&proj).unwrap();
        let creds = dir.path().join("credentials");
        std::fs::create_dir(&creds).unwrap();
        let loose = creds.join("opencode-password");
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
                "[telegram]\nallowed_user_id = 5\n[opencode]\nurl = \"http://127.0.0.1:9\"\nproject_dir = \"{}\"\n[storage]\ndatabase = \"{}\"\n",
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

    /// Outside the service, credentials encrypted for it (`*.cred`) are a hint with the command, not a failure.
    #[tokio::test]
    async fn credentials_encrypted_for_the_service_point_to_the_command_instead_of_failing() {
        let dir = tempfile::tempdir().unwrap();
        let proj = dir.path().join("proj");
        std::fs::create_dir(&proj).unwrap();
        let creds = dir.path().join("credentials");
        std::fs::create_dir(&creds).unwrap();
        for f in ["telegram-bot-token.cred", "opencode-password.cred"] {
            std::fs::write(creds.join(f), "sealed").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(creds.join(f), std::fs::Permissions::from_mode(0o600)).unwrap();
            }
        }
        let cfg = dir.path().join("config.toml");
        std::fs::write(
            &cfg,
            format!(
                "[telegram]\nallowed_user_id = 5\n[opencode]\nurl = \"http://127.0.0.1:9\"\nproject_dir = \"{}\"\n[storage]\ndatabase = \"{}\"\n",
                proj.display(),
                dir.path().join("q.sqlite3").display()
            ),
        )
        .unwrap();
        let f = diagnose(&cfg, &Env(vec![("PATH", String::new())])).await;
        let token = by_name(&f, "bot token");
        assert_eq!(token.level, Level::Warn, "{f:?}");
        let fix = token.fix.clone().unwrap();
        assert!(fix.contains("systemd-run --user --pipe --wait"), "{fix}");
        assert!(
            fix.contains(&format!(
                "LoadCredentialEncrypted=telegram-bot-token:{}",
                creds.join("telegram-bot-token.cred").display()
            )),
            "{fix}"
        );
        assert!(fix.contains("LoadCredentialEncrypted=opencode-password:"), "{fix}");
        assert!(fix.contains(&format!("doctor --config {}", cfg.display())), "{fix}");
        assert!(
            f.iter().all(|x| x.name != "OpenCode"),
            "OpenCode isn't checked without its password: {f:?}"
        );
        assert!(healthy(&f), "{f:?}");

        // Inside the service the credential directory is set, so a missing token is a real failure again.
        let inside = Env(vec![
            ("PATH", String::new()),
            ("CREDENTIALS_DIRECTORY", dir.path().join("none").display().to_string()),
        ]);
        assert_eq!(by_name(&diagnose(&cfg, &inside).await, "bot token").level, Level::Fail);
    }

    #[test]
    fn shell_quoting_leaves_plain_paths_and_quotes_the_rest() {
        assert_eq!(sh_quote("/home/u/.config/x.cred"), "/home/u/.config/x.cred");
        assert_eq!(sh_quote("/home/my dir/it's"), "'/home/my dir/it'\\''s'");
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
                "[telegram]\nallowed_user_id = 5\ntoken_file = \"{}\"\n[opencode]\nurl = \"http://127.0.0.1:9\"\nproject_dir = \"{}\"\n[storage]\ndatabase = \"{}\"\n",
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
