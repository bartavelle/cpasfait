//! A line per day, a character per quarter of an hour.

use super::{heading, one_line};
use cpasfait_core::report::fmt_duration;
use cpasfait_core::week::{Block, Schedule, TaskTime};
use std::fmt::Write;

/// Seconds per character.
const CELL: i32 = 15 * 60;
const PER_HOUR: usize = (3600 / CELL) as usize;
const MAX_TITLE: usize = 60;

/// The letter of a task, by its rank. The last ones share `#`.
fn letter(task: usize) -> char {
    ('A'..='Z').chain('a'..='z').nth(task).unwrap_or('#')
}

/// The task's title and as many of its ancestors', from the closest, as fit.
fn label(t: &TaskTime) -> String {
    let len = |s: &str| s.chars().count();
    let mut out = one_line(&t.title);
    if len(&out) > MAX_TITLE {
        out = out.chars().take(MAX_TITLE - 1).collect::<String>().trim_end().to_owned() + "…";
    }
    for (i, parent) in t.path.iter().enumerate().rev() {
        let longer = format!("{} › {out}", one_line(parent));
        // Room is left to say that there are others.
        if len(&longer) + if i > 0 { 4 } else { 0 } > MAX_TITLE {
            return if len(&out) + 4 <= MAX_TITLE { format!("… › {out}") } else { out };
        }
        out = longer;
    }
    out
}

/// The letter of the task most worked on in each cell, from `first` o'clock to
/// `last`. A cell that is mostly free stays empty, unless a session would not
/// show at all.
fn cells(blocks: &[&Block], first: i32, last: i32) -> String {
    let n = ((last - first) * 3600 / CELL) as usize;
    let overlap = |b: &Block, cell: usize| {
        let start = first * 3600 + cell as i32 * CELL;
        (b.end.min(start + CELL) - b.start.max(start)).max(0)
    };
    let mut out: Vec<Option<usize>> = (0..n)
        .map(|c| {
            let worked: i32 = blocks.iter().map(|b| overlap(b, c)).sum();
            let main = blocks.iter().rev().max_by_key(|b| overlap(b, c))?;
            (worked * 2 >= CELL).then_some(main.task)
        })
        .collect();
    for b in blocks {
        let mut touched = (0..n).filter(|c| overlap(b, *c) > 0);
        if !touched.any(|c| out[c] == Some(b.task))
            && let Some(c) = (0..n).filter(|c| out[*c].is_none()).max_by_key(|c| overlap(b, *c))
            && overlap(b, c) > 0
        {
            out[c] = Some(b.task);
        }
    }
    out.into_iter().map(|t| t.map_or('·', letter)).collect()
}

/// The schedule as text, for a terminal.
pub fn text(s: &Schedule) -> String {
    let mut out = heading(s);
    if let [user] = s.users.as_slice() {
        write!(out, " · {user}").unwrap();
    }
    out.push('\n');
    if s.tasks.is_empty() {
        out.push_str("\nno work logged\n");
        return out;
    }

    // With several people, a line for each.
    let many = s.users.len() > 1;
    let name_width = s.users.iter().map(|u| u.chars().count()).max().unwrap_or(0);
    let margin = if many { 8 + name_width + 2 } else { 8 };
    let (first, last) = s.hours();
    let hours: String = (first..last).map(|h| format!("{h:02}{:1$}", "", PER_HOUR - 2)).collect();
    writeln!(out, "\n{:margin$}{}", "", hours.trim_end()).unwrap();
    for day in s.shown_days() {
        let date = day.date.strftime("%a %e").to_string();
        let users: Vec<Option<&String>> = if many {
            s.users
                .iter()
                .filter(|u| day.blocks.iter().any(|b| b.user == **u))
                .map(Some)
                .collect()
        } else {
            vec![None]
        };
        // A day without work still has its line.
        let users = if users.is_empty() { vec![None] } else { users };
        for (i, user) in users.into_iter().enumerate() {
            let blocks: Vec<&Block> = day
                .blocks
                .iter()
                .filter(|b| user.is_none_or(|u| b.user == *u))
                .collect();
            let mut label = format!("{:<8}", if i == 0 { date.as_str() } else { "" });
            if many {
                write!(label, "{:<name_width$}  ", user.map_or("", |u| u)).unwrap();
            }
            let ms: i64 = blocks.iter().map(|b| b.ms).sum();
            let total = if ms > 0 { fmt_duration(ms) } else { String::new() };
            let line = format!("{label}{}  {total:>6}", cells(&blocks, first, last));
            writeln!(out, "{}", line.trim_end()).unwrap();
        }
    }

    out.push('\n');
    let titles: Vec<String> = s.tasks.iter().map(label).collect();
    let width = titles.iter().map(|t| t.chars().count()).max().unwrap_or(0);
    for (i, (t, title)) in s.tasks.iter().zip(&titles).enumerate() {
        writeln!(
            out,
            "{}  {title:<width$}  {:>6}  {}",
            letter(i),
            fmt_duration(t.total_ms),
            s.groups[t.group].name
        )
        .unwrap();
    }
    if s.groups.len() > 1 {
        let groups: Vec<String> = s
            .groups
            .iter()
            .map(|g| format!("{} {}", g.name, fmt_duration(g.total_ms)))
            .collect();
        writeln!(out, "\n{}", groups.join(" · ")).unwrap();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(task: usize, start: i32, end: i32) -> Block {
        Block {
            task,
            user: String::new(),
            start: start * 60,
            end: end * 60,
            ms: 0,
            running: false,
            lane: 0,
            lanes: 1,
        }
    }

    #[test]
    fn cells_show_the_main_task_and_every_session() {
        let day = [
            block(0, 0, 31),  // a minute too long: not a third cell
            block(1, 62, 65), // short, but alone in its cell
            block(2, 90, 99),
            block(3, 99, 105), // the cell is task 2's, and the next ones are not its own
        ];
        let day: Vec<&Block> = day.iter().collect();
        assert_eq!(cells(&day, 0, 2), "AA··B·C·");
    }

    #[test]
    fn labels_and_letters() {
        let label = |path: &[&str], title: &str| {
            label(&TaskTime {
                title: title.into(),
                path: path.iter().map(|s| (*s).to_owned()).collect(),
                tab: String::new(),
                tags: vec![],
                group: 0,
                total_ms: 0,
            })
        };
        let long = "x".repeat(50);
        assert_eq!(label(&["a", "b"], "c\nd"), "a › b › c d");
        assert_eq!(label(&[&long, "b"], "cdefghij"), "… › b › cdefghij");
        assert_eq!(label(&["a"], &"x".repeat(100)), format!("{}…", "x".repeat(59)));
        assert_eq!((letter(0), letter(26), letter(52)), ('A', 'a', '#'));
    }
}
