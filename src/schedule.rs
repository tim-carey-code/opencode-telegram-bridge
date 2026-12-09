//! Parsing `/schedule` arguments and working out when a schedule runs next. Pure functions, so they are
//! easy to test; times are UTC.

/// Shortest repeat interval, so a typo can't flood the queue.
pub const MIN_INTERVAL_SECS: i64 = 300;
/// Longest prompt a schedule keeps.
pub const MAX_PROMPT_CHARS: usize = 2000;

#[derive(Debug, PartialEq, Eq)]
pub struct Parsed<'a> {
    /// `once`, `every` or `daily`.
    pub kind: &'static str,
    pub interval_secs: i64,
    /// Epoch ms of the first run.
    pub first_run: i64,
    pub prompt: &'a str,
}

/// Longest delay or interval a schedule accepts.
pub const MAX_SECS: i64 = 365 * 86_400;

/// `30m`, `2h`, `1d` as seconds, at most a year.
fn duration_secs(word: &str) -> Option<i64> {
    let (n, mult) = if let Some(n) = word.strip_suffix('m') {
        (n, 60)
    } else if let Some(n) = word.strip_suffix('h') {
        (n, 3600)
    } else {
        (word.strip_suffix('d')?, 86_400)
    };
    let n: i64 = n.parse().ok().filter(|n| *n > 0)?;
    n.checked_mul(mult).filter(|s| *s <= MAX_SECS)
}

/// The next `HH:MM` UTC strictly after `now_ms`.
fn next_daily(now_ms: i64, hhmm: &str) -> Option<i64> {
    let (h, m) = hhmm.split_once(':')?;
    let (h, m): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
    if !(0..24).contains(&h) || !(0..60).contains(&m) {
        return None;
    }
    let day = 86_400_000;
    let today = now_ms - now_ms.rem_euclid(day) + (h * 3600 + m * 60) * 1000;
    Some(if today > now_ms { today } else { today + day })
}

/// `in 30m <prompt>`, `every 2h <prompt>` or `daily 09:00 <prompt>`.
pub fn parse(args: &str, now_ms: i64) -> Result<Parsed<'_>, String> {
    let usage = "Usage: /schedule in 30m <prompt> · /schedule every 2h <prompt> · /schedule daily 09:00 <prompt> (UTC)";
    let args = args.trim();
    let (kind, rest) = args.split_once(char::is_whitespace).ok_or(usage)?;
    let (when, prompt) = rest.trim_start().split_once(char::is_whitespace).ok_or(usage)?;
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Err(usage.into());
    }
    if prompt.chars().count() > MAX_PROMPT_CHARS {
        return Err(format!("That prompt is longer than {MAX_PROMPT_CHARS} characters."));
    }
    let parsed = match kind.to_lowercase().as_str() {
        "in" => {
            let secs = duration_secs(when).ok_or(usage)?;
            Parsed {
                kind: "once",
                interval_secs: 0,
                first_run: now_ms.checked_add(secs * 1000).ok_or(usage)?,
                prompt,
            }
        }
        "every" => {
            let secs = duration_secs(when).ok_or(usage)?;
            if secs < MIN_INTERVAL_SECS {
                return Err(format!("The shortest repeat is {} minutes.", MIN_INTERVAL_SECS / 60));
            }
            Parsed {
                kind: "every",
                interval_secs: secs,
                first_run: now_ms.checked_add(secs * 1000).ok_or(usage)?,
                prompt,
            }
        }
        "daily" => {
            let first = next_daily(now_ms, when).ok_or(usage)?;
            Parsed {
                kind: "daily",
                interval_secs: 86_400,
                first_run: first,
                prompt,
            }
        }
        _ => return Err(usage.into()),
    };
    if parsed.kind == "once" && parsed.first_run - now_ms < 60_000 {
        return Err("Schedule at least a minute ahead.".into());
    }
    Ok(parsed)
}

/// When a repeating schedule that was due at `due_ms` runs next: one interval after now, never a burst of
/// catch-up runs after downtime. Daily schedules keep their time of day.
pub fn next_run(kind: &str, interval_secs: i64, due_ms: i64, now_ms: i64) -> Option<i64> {
    match kind {
        "once" => None,
        "daily" => {
            let day = 86_400_000;
            let mut next = due_ms + day;
            if next <= now_ms {
                next += ((now_ms - next) / day + 1) * day;
            }
            Some(next)
        }
        _ => now_ms.checked_add(interval_secs.checked_mul(1000)?),
    }
}

/// `2026-12-10 09:00 UTC`.
pub fn format_utc(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", rem / 3600, rem / 60 % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-12-09 04:00:00 UTC
    const NOW: i64 = 1_796_788_800_000;

    #[test]
    fn parses_the_three_forms() {
        let p = parse("in 30m check the build", NOW).unwrap();
        assert_eq!(
            (p.kind, p.first_run, p.prompt),
            ("once", NOW + 1_800_000, "check the build")
        );
        let p = parse("every 2h summarise new commits", NOW).unwrap();
        assert_eq!((p.kind, p.interval_secs, p.first_run), ("every", 7200, NOW + 7_200_000));
        let p = parse("daily 09:00 what changed overnight?", NOW).unwrap();
        assert_eq!(
            (p.kind, format_utc(p.first_run).as_str()),
            ("daily", "2026-12-09 09:00 UTC")
        );
        let p = parse("daily 03:00 earlier today means tomorrow", NOW).unwrap();
        assert_eq!(format_utc(p.first_run), "2026-12-10 03:00 UTC");
    }

    #[test]
    fn rejects_bad_input() {
        for bad in [
            "",
            "in",
            "in 30m",
            "in 0m x",
            "in 30x x",
            "every 1m x",
            "daily 25:00 x",
            "daily 9 x",
            "weekly 1d x",
        ] {
            assert!(parse(bad, NOW).is_err(), "{bad:?}");
        }
        assert!(parse("in 30s x", NOW).is_err(), "seconds are not an option");
        assert!(parse(&format!("in 5m {}", "x".repeat(2001)), NOW).is_err());
    }

    #[test]
    fn repeats_never_burst_after_downtime() {
        // An hourly schedule due 5 hours ago runs once and the next is an hour from now.
        assert_eq!(next_run("every", 3600, NOW - 5 * 3_600_000, NOW), Some(NOW + 3_600_000));
        // A daily 09:00 schedule keeps its time of day, skipping days it missed.
        let due = NOW - 3 * 86_400_000 + 5 * 3_600_000; // 3 days ago, 09:00
        assert_eq!(
            format_utc(next_run("daily", 86_400, due, NOW).unwrap()),
            "2026-12-09 09:00 UTC"
        );
        assert_eq!(next_run("once", 0, NOW, NOW), None);
    }

    #[test]
    fn formats_dates() {
        assert_eq!(format_utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(format_utc(NOW), "2026-12-09 04:00 UTC");
    }

    #[test]
    fn odd_durations_never_panic_and_are_capped() {
        for bad in [
            "5é",
            "é",
            "",
            "m",
            "0m",
            "-5m",
            "99999999999999999999d",
            "366d",
            "9999999999d",
        ] {
            assert!(parse(&format!("every {bad} x"), NOW).is_err(), "{bad}");
            assert!(parse(&format!("in {bad} x"), NOW).is_err(), "{bad}");
        }
        assert!(parse("in 365d x", NOW).is_ok());
    }
}
