//! Adding up what Claude Code reports for assistant messages (tokens and cost per person and model), and showing it.
//! Pure functions: `bridge/usage.rs` fetches the rows.

use std::collections::BTreeMap;

pub const DAY_MS: i64 = 86_400_000;

/// One assistant message's usage.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub user: i64,
    /// `provider/model`.
    pub model: String,
    pub at_ms: i64,
    pub cost: f64,
    pub input: f64,
    pub output: f64,
    pub cache: f64,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Total {
    pub cost: f64,
    pub input: f64,
    pub output: f64,
    pub cache: f64,
    pub messages: u64,
}

impl Total {
    fn add(&mut self, r: &Row) {
        self.cost += r.cost;
        self.input += r.input;
        self.output += r.output;
        self.cache += r.cache;
        self.messages += 1;
    }
}

/// Midnight UTC at or before `now_ms`.
pub fn day_start(now_ms: i64) -> i64 {
    now_ms - now_ms.rem_euclid(DAY_MS)
}

/// 1234 -> `1.2k`, 2_500_000 -> `2.5M`.
pub fn compact(n: f64) -> String {
    if n >= 1_000_000.0 {
        format!("{:.1}M", n / 1_000_000.0)
    } else if n >= 1000.0 {
        format!("{:.1}k", n / 1000.0)
    } else {
        format!("{}", n.round() as i64)
    }
}

fn line(t: &Total) -> String {
    format!(
        "${:.2} · {} in / {} out · {} cached · {} replies",
        t.cost,
        compact(t.input),
        compact(t.output),
        compact(t.cache),
        t.messages
    )
}

/// The report: today and the last 7 days (today included), each with a per-person and a per-model breakdown.
/// `name` turns a user ID into what to show; `show_people` is false for an admin, who only sees their own rows.
pub fn render(rows: &[Row], now_ms: i64, show_people: bool, name: &dyn Fn(i64) -> String) -> String {
    let today = day_start(now_ms);
    let week = today - 6 * DAY_MS;
    let mut out = vec!["📊 Usage (days are UTC)".to_string()];
    for (title, from) in [("Today", today), ("Last 7 days", week)] {
        let rows: Vec<&Row> = rows.iter().filter(|r| r.at_ms >= from).collect();
        let mut all = Total::default();
        let mut people: BTreeMap<i64, Total> = BTreeMap::new();
        let mut models: BTreeMap<&str, Total> = BTreeMap::new();
        for r in &rows {
            all.add(r);
            people.entry(r.user).or_default().add(r);
            models.entry(r.model.as_str()).or_default().add(r);
        }
        out.push(format!("\n{title}: {}", line(&all)));
        if show_people && people.len() > 1 {
            for (u, t) in &people {
                out.push(format!("  {}: {}", name(*u), line(t)));
            }
        }
        let mut by_model: Vec<_> = models.into_iter().collect();
        by_model.sort_by(|a, b| b.1.cost.total_cmp(&a.1.cost).then(b.1.messages.cmp(&a.1.messages)));
        for (m, t) in by_model.iter().take(6) {
            out.push(format!("  {m}: {}", line(t)));
        }
    }
    out.push("\nCounts the replies in your sessions, at the cost Claude Code reports (plan-based models often show $0). /btw questions and automatic session titles are not included.".into());
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_796_822_400_000 + 5_000; // just after a UTC midnight

    fn row(user: i64, model: &str, ago_days: i64, cost: f64) -> Row {
        Row {
            user,
            model: model.into(),
            at_ms: NOW - ago_days * DAY_MS,
            cost,
            input: 1500.0,
            output: 500.0,
            cache: 0.0,
        }
    }

    #[test]
    fn splits_today_from_the_week_and_people_from_models() {
        let rows = [
            row(1, "anthropic/sonnet", 0, 0.5),
            row(2, "claude-agent/opus", 0, 0.0),
            row(1, "anthropic/sonnet", 3, 1.0),
            row(1, "anthropic/sonnet", 9, 99.0), // too old
        ];
        let text = render(&rows, NOW, true, &|u| format!("user{u}"));
        let (today, week) = text.split_once("Last 7 days").unwrap();
        assert!(today.contains("Today: $0.50") && today.contains("2 replies"), "{text}");
        assert!(week.contains("$1.50") && !week.contains("99"), "{text}");
        assert!(today.contains("user1") && today.contains("user2"), "{text}");
        assert!(today.contains("anthropic/sonnet") && today.contains("claude-agent/opus"));
    }

    #[test]
    fn an_admin_view_names_no_people() {
        let text = render(&[row(2, "m/x", 0, 0.1), row(3, "m/x", 0, 0.1)], NOW, false, &|u| {
            format!("user{u}")
        });
        assert!(!text.contains("user2"), "{text}");
    }

    #[test]
    fn compacts_numbers() {
        assert_eq!(compact(999.0), "999");
        assert_eq!(compact(1500.0), "1.5k");
        assert_eq!(compact(2_500_000.0), "2.5M");
    }
}
