//! Renderings of a [`Schedule`]: a calendar in SVG, and a text version.

mod svg;
mod text;

pub use svg::svg;
pub use text::text;

use cpasfait_core::report::fmt_duration;
use cpasfait_core::week::{Schedule, TaskTime};
use jiff::civil::Date;

/// `7–13 Dec 2026`, without repeating what both days share.
fn date_range(from: Date, to: Date) -> String {
    let start = if from.year() != to.year() {
        format!("{} – ", from.strftime("%-d %b %Y"))
    } else if from.month() != to.month() {
        format!("{} – ", from.strftime("%-d %b"))
    } else {
        format!("{}–", from.day())
    };
    format!("{start}{}", to.strftime("%-d %b %Y"))
}

/// `Week 50 · 7–13 Dec 2026 · 14h30`.
fn heading(s: &Schedule) -> String {
    format!(
        "Week {} · {} · {}",
        s.from.iso_week_date().week(),
        date_range(s.from, s.to),
        fmt_duration(s.total_ms)
    )
}

/// The task's title after those of its ancestors, on one line.
fn full_title(t: &TaskTime) -> String {
    let titles: Vec<String> = t.path.iter().chain([&t.title]).map(|s| one_line(s)).collect();
    titles.join(" › ")
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    #[test]
    fn date_ranges() {
        assert_eq!(date_range(date(2026, 12, 7), date(2026, 12, 13)), "7–13 Dec 2026");
        assert_eq!(date_range(date(2026, 11, 30), date(2026, 12, 6)), "30 Nov – 6 Dec 2026");
        assert_eq!(date_range(date(2025, 12, 29), date(2026, 1, 4)), "29 Dec 2025 – 4 Jan 2026");
    }
}
