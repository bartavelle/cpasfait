//! The schedule of a week, from the work log.

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};
use cpasfait_core::dates::parse_period;
use cpasfait_core::report::{Filter, slices};
use cpasfait_core::week::{GroupBy, bounds, schedule};
use cpasfait_tools::{open_db, print_stdout, week};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, ValueEnum)]
enum Color {
    Tab,
    /// By combination of tags (a task has its ancestors' tags too).
    Tag,
}

/// What I worked on during a week, and when (local time zone).
///
/// Prints a line per day, or writes a calendar in SVG with --output.
///
/// Examples: `cpasfait-week 50`, `cpasfait-week 50 -o week50.svg`,
/// `cpasfait-week last-week --tab work`.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// An ISO week: `23` (this year), `23 2025`, `2025-W23`; or this-week
    /// (default), last-week.
    #[arg(num_args = 0..)]
    week: Vec<String>,
    /// Write an SVG image to this file (replaced if it exists; `-`: stdout).
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,
    /// Only this tab (name, unique prefix or id).
    #[arg(long)]
    tab: Option<String>,
    /// The schedule of this user instead of mine.
    #[arg(short, long, conflicts_with = "all")]
    user: Option<String>,
    /// Everyone's (shared tabs hold the other members' sessions).
    #[arg(long)]
    all: bool,
    /// What the colors are.
    #[arg(long, value_enum, default_value = "tab")]
    color: Color,
    #[arg(long)]
    db: Option<PathBuf>,
}

/// The Monday and the Sunday of a week: what `cpasfait-report` takes, and bare
/// week numbers.
fn parse_week(words: &[String], today: Date) -> Result<(Date, Date)> {
    let text = words.join(" ");
    let number = words.first().is_some_and(|w| w.parse::<u8>().is_ok());
    let period = match text.trim() {
        "" => "this-week".to_owned(),
        t if number => format!("week {t}"),
        t => t.to_owned(),
    };
    match parse_period(&period, today) {
        Some((from, to)) if (to - from).get_days() == 6 => Ok((from, to)),
        _ => bail!("not a week: {text:?} (23, 23 2025, 2025-W23, this-week, last-week)"),
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    let repo = open_db(args.db)?;
    let tz = TimeZone::system();
    let (from, to) = parse_week(&args.week, repo.today())?;
    let filter = Filter {
        tab: args.tab.as_deref().map(|q| repo.find_tab(q)).transpose()?.map(|t| t.id),
        user: (!args.all).then(|| args.user.unwrap_or_else(|| repo.user().to_owned())),
    };
    let by = match args.color {
        Color::Tab => GroupBy::Tab,
        Color::Tag => GroupBy::Tags,
    };
    let (start, end) = bounds(from, to, &tz)?;
    let schedule = schedule(&repo, &slices(&repo, start, end, &filter)?, from, to, &tz, by)?;
    match &args.output {
        None => print_stdout(&week::text(&schedule)),
        Some(p) if p == Path::new("-") => print_stdout(&week::svg(&schedule)),
        Some(p) => std::fs::write(p, week::svg(&schedule)).with_context(|| format!("writing {}", p.display()))?,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    #[test]
    fn weeks() {
        let today = date(2026, 12, 12);
        let week = |s: &str| {
            let words: Vec<String> = s.split(' ').filter(|w| !w.is_empty()).map(str::to_owned).collect();
            parse_week(&words, today).ok().map(|(from, _)| from)
        };
        let monday = Some(date(2026, 12, 7));
        for s in ["", "50", "w50", "week 50", "50 2026", "2026-W50", "this-week"] {
            assert_eq!(week(s), monday, "{s:?}");
        }
        assert_eq!(week("last-week"), Some(date(2026, 11, 30)));
        assert_eq!(week("1 2026"), Some(date(2025, 12, 29)));
        for s in ["54", "0", "today", "last-month", "soon", "2026"] {
            assert_eq!(week(s), None, "{s:?}");
        }
    }
}
