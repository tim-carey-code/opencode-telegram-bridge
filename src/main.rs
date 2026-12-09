//! `opencode-telegram`: send prompts to a local OpenCode V2 session from a private Telegram bot.

mod attachments;
mod bridge;
mod config;
mod dashboard;
mod doctor;
mod github;
mod markdown;
mod opencode;
mod schedule;
mod snapshot;
mod store;
mod telegram;
mod usage;
mod watch;

#[cfg(test)]
mod e2e_tests;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use tracing::{error, info};

const USAGE: &str = "usage: opencode-telegram <run|check|doctor|watch> [--config PATH]

  run     start the bridge in the foreground
  check   verify the config, the bot token and the OpenCode connection, then exit
  doctor  check everything the bridge needs and say how to fix what is wrong (changes nothing)
  watch   live read-only terminal dashboard (add --once to print one snapshot and exit)

The config defaults to $XDG_CONFIG_HOME/opencode-telegram/config.toml.
Credentials come from systemd credentials (telegram-bot-token, opencode-password),
the OPENCODE_TELEGRAM_BOT_TOKEN / OPENCODE_PASSWORD environment variables,
or token_file / password_file in the config.";

struct Args {
    command: String,
    config: Option<PathBuf>,
    once: bool,
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Result<Args> {
    let mut command = None;
    let mut config = None;
    let mut once = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-c" | "--config" => config = Some(PathBuf::from(args.next().context("--config needs a path")?)),
            "--once" => once = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("opencode-telegram {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            other if other.starts_with('-') => bail!("unknown option {other}\n\n{USAGE}"),
            other if command.is_none() => command = Some(other.to_string()),
            other => bail!("unexpected argument {other}\n\n{USAGE}"),
        }
    }
    Ok(Args {
        command: command.unwrap_or_default(),
        config,
        once,
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "opencode_telegram=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    match real_main().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

/// The OpenCode password for `watch` when no credential, environment variable or file gives one: ask the
/// OpenCode CLI for the service's own password, so nothing has to be typed or put on a command line. The
/// output is never printed and the command's error output is discarded.
fn password_from_opencode_cli() -> Option<config::Secret> {
    let out = std::process::Command::new("opencode")
        .args(["service", "get", "password"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let text = String::from_utf8(out.stdout).ok()?;
    let text = text.trim();
    (!text.is_empty() && !text.contains(char::is_whitespace)).then(|| config::Secret::new(text.to_string()))
}

async fn real_main() -> Result<()> {
    let args = parse_args(std::env::args().skip(1))?;
    if !["run", "check", "doctor", "watch"].contains(&args.command.as_str()) {
        bail!("{USAGE}");
    }
    if args.once && args.command != "watch" {
        bail!("--once only applies to watch\n\n{USAGE}");
    }
    if args.command == "doctor" {
        let env = config::ProcessEnv;
        let path = args.config.unwrap_or_else(|| config::default_config_path(&env));
        let findings = doctor::diagnose(&path, &env).await;
        print!("{}", doctor::render(&findings));
        if !doctor::healthy(&findings) {
            bail!("doctor found problems");
        }
        return Ok(());
    }
    if args.command == "watch" {
        // Read-only: it never talks to Telegram, so it must not need the bot token.
        let env = config::ProcessEnv;
        let path = args.config.unwrap_or_else(|| config::default_config_path(&env));
        let mut cfg = config::Config::load_for_watch(&path, &env)?;
        if cfg.opencode.password.is_none() {
            cfg.opencode.password = password_from_opencode_cli();
        }
        return watch::run(&cfg, args.once).await;
    }
    let env = config::ProcessEnv;
    let path = args.config.unwrap_or_else(|| config::default_config_path(&env));
    let cfg = config::Config::load(&path, &env)?;
    let store = store::Store::open(&cfg.database)?;
    let bridge = bridge::Bridge::new(cfg, store)?;
    bridge.startup_checks().await?;

    if args.command == "check" {
        info!("all startup checks passed");
        return Ok(());
    }

    info!("bridge running; press Ctrl-C to stop");
    let worker = {
        let b = bridge.clone();
        tokio::spawn(async move { b.work().await })
    };
    let poller = {
        let b = bridge.clone();
        tokio::spawn(async move { b.poll().await })
    };
    let media = {
        let b = bridge.clone();
        tokio::spawn(async move { b.media_loop().await })
    };
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        r = worker => r.context("worker panicked")?.context("queue worker stopped")?,
        r = poller => r.context("poller panicked")?.context("Telegram polling stopped")?,
        r = media => r.context("file handler panicked")?.context("file handling stopped")?,
        _ = tokio::signal::ctrl_c() => info!("interrupted; queued prompts stay on disk"),
        _ = term.recv() => info!("terminated; queued prompts stay on disk"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args() {
        let a = parse_args(["run", "--config", "/x.toml"].map(String::from).into_iter()).unwrap();
        assert_eq!(a.command, "run");
        assert_eq!(a.config, Some(PathBuf::from("/x.toml")));
        assert!(parse_args(["run", "extra"].map(String::from).into_iter()).is_err());
    }
}
