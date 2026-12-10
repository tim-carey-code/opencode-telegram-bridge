//! `opencode-telegram watch`: a live, strictly read-only terminal dashboard.
//!
//! It never sends a prompt, changes a mode or model, or touches a session. Data comes from
//! [`crate::snapshot`], which only reads the queue database and OpenCode's `GET` endpoints.
//! Keys: `q` or Esc quits, `r` refreshes now.

use std::time::Duration;

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table};

use crate::config::Config;
use crate::opencode::Backends;
use crate::snapshot::{ReadOnlyDb, Snapshot};

const REFRESH: Duration = Duration::from_secs(3);

fn age(secs: i64) -> String {
    match secs {
        s if s < 90 => format!("{s}s"),
        s if s < 5400 => format!("{}m", s / 60),
        s => format!("{}h", s / 3600),
    }
}

fn header(cols: &[&'static str]) -> Row<'static> {
    Row::new(cols.iter().map(|c| Cell::from(*c))).style(Style::default().add_modifier(Modifier::BOLD).fg(Color::Cyan))
}

pub fn draw(f: &mut Frame, snap: &Snapshot) {
    let [top, users, turns, sessions, errors] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Length(snap.users.len() as u16 + 3),
        Constraint::Length(snap.turns.len().max(1) as u16 + 3),
        Constraint::Min(5),
        Constraint::Length(snap.errors.len().clamp(1, 8) as u16 + 3),
    ])
    .areas(f.area());

    let mut status = vec![Span::raw("read-only · q quits · r refreshes · ")];
    match (&snap.db_problem, &snap.opencode_problem) {
        (None, None) => status.push(Span::styled("all sources ok", Style::default().fg(Color::Green))),
        (db, oc) => {
            if let Some(p) = db {
                status.push(Span::styled(format!("database: {p} "), Style::default().fg(Color::Red)));
            }
            if let Some(p) = oc {
                status.push(Span::styled(format!("OpenCode: {p}"), Style::default().fg(Color::Red)));
            }
        }
    }
    f.render_widget(
        Paragraph::new(Line::from(status)).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" opencode-telegram watch "),
        ),
        top,
    );

    let rows = snap.users.iter().map(|u| {
        Row::new([
            u.name.clone(),
            u.role.to_string(),
            u.project.clone(),
            u.model.clone().unwrap_or_else(|| "default".into()),
            u.effort.clone().unwrap_or_else(|| "default".into()),
            u.queued.to_string(),
            u.active.to_string(),
        ])
    });
    f.render_widget(
        Table::new(
            rows,
            [
                Constraint::Length(14),
                Constraint::Length(7),
                Constraint::Length(16),
                Constraint::Min(20),
                Constraint::Length(9),
                Constraint::Length(7),
                Constraint::Length(7),
            ],
        )
        .header(header(&[
            "user", "role", "project", "model", "effort", "queued", "active",
        ]))
        .block(Block::default().borders(Borders::ALL).title(" users ")),
        users,
    );

    let rows = snap.turns.iter().map(|t| {
        Row::new([
            t.user.clone(),
            t.session.clone(),
            age(t.age_secs),
            format!("+{}", t.behind),
            t.preview.clone(),
        ])
    });
    f.render_widget(
        Table::new(
            rows,
            [
                Constraint::Length(14),
                Constraint::Length(30),
                Constraint::Length(6),
                Constraint::Length(6),
                Constraint::Min(20),
            ],
        )
        .header(header(&["user", "session", "age", "waiting", "prompt"]))
        .block(Block::default().borders(Borders::ALL).title(" active turns ")),
        turns,
    );

    let rows = snap.sessions.iter().map(|s| {
        let mode = if s.mode == "build" {
            Cell::from("build").style(Style::default().fg(Color::Yellow))
        } else {
            Cell::from(s.mode.clone())
        };
        Row::new([
            Cell::from(if s.running { "▶" } else { "·" }),
            Cell::from(s.title.clone()),
            mode,
            Cell::from(s.user.clone()),
            Cell::from(s.project.clone()),
            Cell::from(s.model.clone()),
            Cell::from(s.queued.to_string()),
            Cell::from(age(((snap.taken_at_ms - s.updated_ms) / 1000).max(0))),
        ])
    });
    f.render_widget(
        Table::new(
            rows,
            [
                Constraint::Length(2),
                Constraint::Min(24),
                Constraint::Length(6),
                Constraint::Length(12),
                Constraint::Length(14),
                Constraint::Min(20),
                Constraint::Length(6),
                Constraint::Length(6),
            ],
        )
        .header(header(&[
            "", "session", "mode", "user", "project", "model", "queue", "idle",
        ]))
        .block(Block::default().borders(Borders::ALL).title(" sessions ")),
        sessions,
    );

    let rows = snap.errors.iter().map(|e| {
        Row::new([age(e.age_secs), e.user.clone(), e.preview.clone(), e.error.clone()])
            .style(Style::default().fg(Color::Red))
    });
    f.render_widget(
        Table::new(
            rows,
            [
                Constraint::Length(6),
                Constraint::Length(14),
                Constraint::Length(30),
                Constraint::Min(20),
            ],
        )
        .header(header(&["ago", "user", "prompt", "error"]))
        .block(Block::default().borders(Borders::ALL).title(" recent errors ")),
        errors,
    );
}

/// Run the dashboard until the user quits, or print one plain-text snapshot with `once`.
pub async fn run(cfg: &Config, once: bool) -> Result<()> {
    let db = ReadOnlyDb::open(&cfg.database)?;
    let oc = Backends::new(cfg)?;
    let secrets: Vec<String> = [
        Some(cfg.telegram.token.expose()),
        cfg.opencode.password.as_ref().map(|p| p.expose()),
    ]
    .into_iter()
    .flatten()
    .chain(cfg.telegram.guests.iter().map(|g| g.opencode.password.expose()))
    .filter(|s| !s.is_empty())
    .map(String::from)
    .collect();

    if once {
        print!("{}", Snapshot::collect(cfg, &db, &oc, &secrets).await.to_text());
        return Ok(());
    }

    let mut terminal = ratatui::init();
    let result = async {
        loop {
            let snap = Snapshot::collect(cfg, &db, &oc, &secrets).await;
            terminal.draw(|f| draw(f, &snap))?;
            let deadline = std::time::Instant::now() + REFRESH;
            while std::time::Instant::now() < deadline {
                if event::poll(Duration::from_millis(200))?
                    && let Event::Key(k) = event::read()?
                {
                    match k.code {
                        KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                        KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => return Ok(()),
                        KeyCode::Char('r') => break,
                        _ => {}
                    }
                }
            }
        }
    }
    .await;
    ratatui::restore();
    result
}
