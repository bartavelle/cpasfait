//! The schedule of a few days (normally a week), from the work log: what was
//! worked on and when, laid out in day columns. Rendering is up to the caller.

use crate::error::{Error, Result};
use crate::ids::{TabId, TaskId};
use crate::repo::Repo;
use crate::report::{Slice, effective_tags};
use crate::tree::Tree;
use jiff::civil::{Date, Weekday};
use jiff::tz::TimeZone;
use std::collections::HashMap;

/// Seconds in a day, on the clock.
pub const DAY: i32 = 24 * 3600;

/// How many groups can have their own color.
pub const COLORS: usize = 8;

/// What the groups (the colors) are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GroupBy {
    #[default]
    Tab,
    /// The combination of tags, ancestors' included.
    Tags,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schedule {
    pub from: Date,
    /// Inclusive.
    pub to: Date,
    /// Every day of the range, worked or not.
    pub days: Vec<Day>,
    /// By decreasing time.
    pub tasks: Vec<TaskTime>,
    /// By decreasing time.
    pub groups: Vec<Group>,
    /// Who worked, sorted by name.
    pub users: Vec<String>,
    pub total_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Day {
    pub date: Date,
    pub total_ms: i64,
    /// By start time.
    pub blocks: Vec<Block>,
}

/// A work session, or the part of it that is in a day.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    /// Index in [`Schedule::tasks`].
    pub task: usize,
    pub user: String,
    /// Local clock time, in seconds since midnight. `start < end <= DAY`.
    pub start: i32,
    pub end: i32,
    /// The time worked (not `end - start` when the clocks change).
    pub ms: i64,
    /// Still being worked on: `end` is now.
    pub running: bool,
    /// Blocks that overlap are side by side: this one is the `lane`th of `lanes`.
    pub lane: usize,
    pub lanes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskTime {
    pub title: String,
    /// Titles of the ancestors, outermost first.
    pub path: Vec<String>,
    pub tab: String,
    pub tags: Vec<String>,
    /// Index in [`Schedule::groups`].
    pub group: usize,
    pub total_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub name: String,
    pub total_ms: i64,
    /// A color number, below [`COLORS`]. None: no color left, or no tags.
    pub color: Option<usize>,
}

/// The first instant of a day (Unix ms).
fn midnight(day: Date, tz: &TimeZone) -> Result<i64> {
    day.to_zoned_datetime(tz.clone())
        .map(|z| z.timestamp().as_millisecond())
        .map_err(|e| Error::Invalid(format!("{day}: {e}")))
}

fn next_day(day: Date) -> Result<Date> {
    day.tomorrow().map_err(|e| Error::Invalid(format!("{day}: {e}")))
}

/// The instants (Unix ms) where a range of days starts and ends, to get its
/// [`slices`](crate::report::slices).
pub fn bounds(from: Date, to: Date, tz: &TimeZone) -> Result<(i64, i64)> {
    Ok((midnight(from, tz)?, midnight(next_day(to)?, tz)?))
}

/// Seconds since midnight on the clock.
fn clock(ms: i64, tz: &TimeZone) -> i32 {
    jiff::Timestamp::from_millisecond(ms).map_or(0, |t| {
        let t = t.to_zoned_datetime(tz.clone()).time();
        i32::from(t.hour()) * 3600 + i32::from(t.minute()) * 60 + i32::from(t.second())
    })
}

/// Lay out `slices` over the days `from..=to`. They are split at midnight.
pub fn schedule(repo: &Repo, slices: &[Slice], from: Date, to: Date, tz: &TimeZone, by: GroupBy) -> Result<Schedule> {
    let (tasks, groups, index) = describe(repo, slices, by)?;
    let mut users: Vec<String> = slices.iter().map(|s| s.user.clone()).collect();
    users.sort();
    users.dedup();

    let mut days = vec![];
    let mut date = from;
    while date <= to {
        let next = next_day(date)?;
        let (start_ms, end_ms) = (midnight(date, tz)?, midnight(next, tz)?);
        let mut blocks = vec![];
        for s in slices {
            let (a, b) = (s.start.max(start_ms), s.end.min(end_ms));
            if a >= b {
                continue;
            }
            let start = clock(a, tz).min(DAY - 1);
            let mut end = if b == end_ms { DAY } else { clock(b, tz) };
            if end <= start {
                // under a second, or the clocks went back meanwhile
                end = (start + ((b - a) / 1000).max(1) as i32).min(DAY);
            }
            blocks.push(Block {
                task: index[&(s.tab, s.task)],
                user: s.user.clone(),
                start,
                end,
                ms: b - a,
                running: s.running && b == s.end,
                lane: 0,
                lanes: 1,
            });
        }
        lay_out(&mut blocks);
        days.push(Day {
            date,
            total_ms: blocks.iter().map(|b| b.ms).sum(),
            blocks,
        });
        date = next;
    }
    Ok(Schedule {
        from,
        to,
        total_ms: days.iter().map(|d| d.total_ms).sum(),
        days,
        tasks,
        groups,
        users,
    })
}

/// Sort the blocks of a day, and put those that overlap side by side.
fn lay_out(blocks: &mut [Block]) {
    blocks.sort_by(|a, b| (a.start, &a.user, a.end).cmp(&(b.start, &b.user, b.end)));
    let mut first = 0; // of the blocks overlapping each other, directly or not
    let mut lanes: Vec<i32> = vec![]; // when each lane is free again
    for i in 0..blocks.len() {
        let Block { start, end, .. } = blocks[i];
        if lanes.iter().all(|free| *free <= start) {
            blocks[first..i].iter_mut().for_each(|b| b.lanes = lanes.len());
            first = i;
            lanes.clear();
        }
        let lane = lanes.iter().position(|free| *free <= start).unwrap_or(lanes.len());
        if lane == lanes.len() {
            lanes.push(end);
        } else {
            lanes[lane] = end;
        }
        blocks[i].lane = lane;
    }
    blocks[first..].iter_mut().for_each(|b| b.lanes = lanes.len());
}

type TaskKey = (TabId, Option<TaskId>);
/// Where each task is in the list.
type TaskIndex = HashMap<TaskKey, usize>;

/// The tasks and the groups of the slices.
fn describe(repo: &Repo, slices: &[Slice], by: GroupBy) -> Result<(Vec<TaskTime>, Vec<Group>, TaskIndex)> {
    let tabs = repo.tabs()?;
    let tags = effective_tags(repo, slices)?;
    let mut times: HashMap<TaskKey, i64> = HashMap::new();
    for s in slices {
        *times.entry((s.tab, s.task)).or_default() += s.ms();
    }

    // Groups are identified by tab, or by tags.
    let group_key = |(tab, task): TaskKey| match by {
        GroupBy::Tab => (Some(tab), &[][..]),
        GroupBy::Tags => (None, tags[&task].as_slice()),
    };
    let mut group_times: HashMap<(Option<TabId>, &[String]), i64> = HashMap::new();
    for (key, ms) in &times {
        *group_times.entry(group_key(*key)).or_default() += ms;
    }
    let tab_name = |id: TabId| {
        tabs.iter()
            .find(|t| t.id == id)
            .map_or_else(|| "(deleted tab)".to_owned(), |t| t.name.clone())
    };
    let mut sorted: Vec<_> = group_times
        .into_iter()
        .map(|((tab, tags), total_ms)| {
            let name = match tab {
                Some(t) => tab_name(t),
                None if tags.is_empty() => "(no tags)".to_owned(),
                None => tags.iter().map(|t| format!("#{t}")).collect::<Vec<_>>().join(" + "),
            };
            ((tab, tags), name, total_ms)
        })
        .collect();
    sorted.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)).then_with(|| a.0.cmp(&b.0)));
    // A tab keeps its color from one week to the next, if there are enough.
    let mut free = 0..COLORS;
    let groups = sorted
        .iter()
        .map(|((tab, tags), name, total_ms)| Group {
            name: name.clone(),
            total_ms: *total_ms,
            color: match tab {
                Some(id) if tabs.len() <= COLORS => tabs.iter().position(|t| t.id == *id),
                None if tags.is_empty() => None,
                _ => free.next(),
            },
        })
        .collect();

    let mut trees: HashMap<TabId, Tree> = HashMap::new();
    let mut tasks = vec![];
    for (key, total_ms) in times {
        let (tab, task) = key;
        let tree = match trees.entry(tab) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => e.insert(repo.tree(tab)?),
        };
        let (title, path) = match task {
            None => ("(no task)".to_owned(), vec![]),
            Some(id) => match tree.get(id) {
                Some(t) => {
                    let mut path: Vec<String> = tree.path(id).into_iter().map(str::to_owned).collect();
                    path.pop(); // the task itself
                    (t.title.clone(), path)
                }
                // Deleted since: the time was spent all the same.
                None => (
                    repo.task(id).map_or_else(|_| "(unknown task)".to_owned(), |t| t.title),
                    vec![],
                ),
            },
        };
        let group = group_key(key);
        tasks.push((
            key,
            TaskTime {
                title: if title.trim().is_empty() {
                    "(untitled)".to_owned()
                } else {
                    title
                },
                path,
                tab: tab_name(tab),
                tags: tags[&task].clone(),
                group: sorted.iter().position(|g| g.0 == group).unwrap_or(0),
                total_ms,
            },
        ));
    }
    tasks.sort_by(|(ka, a), (kb, b)| {
        b.total_ms
            .cmp(&a.total_ms)
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| ka.cmp(kb))
    });
    let index = tasks.iter().enumerate().map(|(i, (k, _))| (*k, i)).collect();
    Ok((tasks.into_iter().map(|(_, t)| t).collect(), groups, index))
}

impl Schedule {
    /// The days to show: the weekend only when there is work in it.
    pub fn shown_days(&self) -> &[Day] {
        let last = self
            .days
            .iter()
            .rposition(|d| !matches!(d.date.weekday(), Weekday::Saturday | Weekday::Sunday) || !d.blocks.is_empty());
        &self.days[..last.map_or(0, |i| i + 1)]
    }

    /// The hours to show, as `(first, last)`: those with work, at least four.
    pub fn hours(&self) -> (i32, i32) {
        let blocks = || self.days.iter().flat_map(|d| &d.blocks);
        let (Some(start), Some(end)) = (blocks().map(|b| b.start).min(), blocks().map(|b| b.end).max()) else {
            return (9, 17);
        };
        let first = start / 3600;
        let last = ((end + 3599) / 3600).max(first + 4).min(24);
        (first.min(last - 4), last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(user: &str, start: i32, end: i32) -> Block {
        Block {
            task: 0,
            user: user.into(),
            start,
            end,
            ms: i64::from(end - start) * 1000,
            running: false,
            lane: 9,
            lanes: 9,
        }
    }

    #[test]
    fn overlapping_blocks_are_side_by_side() {
        let mut b = vec![
            block("a", 50, 60), // alone
            block("a", 0, 10),
            block("b", 5, 30),
            block("a", 10, 20), // reuses a's lane, overlaps b
            block("a", 30, 50), // touches only
        ];
        lay_out(&mut b);
        let got: Vec<_> = b.iter().map(|b| (b.start, b.lane, b.lanes)).collect();
        assert_eq!(got, [(0, 0, 2), (5, 1, 2), (10, 0, 2), (30, 0, 1), (50, 0, 1)]);
        lay_out(&mut []);
    }

    #[test]
    fn running_sessions_clock_changes_and_colors() {
        let tz = TimeZone::posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        let at = |s: &str| s.parse::<jiff::Timestamp>().unwrap().as_millisecond();
        let now = at("2026-10-26T09:00:00Z");
        let mut r = Repo::open_in_memory().unwrap();
        r.set_now(move || now);
        r.create_tab("first").unwrap();
        let tab = r.create_tab("second").unwrap();
        let place = crate::Place::LastChildOf(None);
        let task = r.add_task(tab, place, "t").unwrap();
        // From 2:50 to 2:10, as the clocks go back from 3:00 to 2:00.
        r.add_session(task, at("2026-10-25T00:50:00Z"), at("2026-10-25T01:10:00Z"))
            .unwrap();
        r.start_work_at(task, at("2026-10-25T22:30:00Z")).unwrap();

        let (from, to) = (jiff::civil::date(2026, 10, 19), jiff::civil::date(2026, 10, 26));
        let (start, end) = bounds(from, to, &tz).unwrap();
        let slices = crate::report::slices(&r, start, end, &Default::default()).unwrap();
        let s = schedule(&r, &slices, from, to, &tz, GroupBy::Tab).unwrap();
        let blocks = |day: usize| -> Vec<_> {
            let blocks = &s.days[day].blocks;
            blocks.iter().map(|b| (b.start / 60, b.end / 60, b.ms / 60_000, b.running)).collect()
        };
        assert_eq!(blocks(6), [(170, 190, 20, false), (23 * 60 + 30, 24 * 60, 30, false)]);
        assert_eq!(blocks(7), [(0, 600, 600, true)]);
        assert_eq!(s.total_ms, 650 * 60_000);
        assert_eq!(s.hours(), (0, 24));
        // The color is the tab's, whatever the other tabs did that week.
        assert_eq!(s.groups[0].color, Some(1));
        let s = schedule(&r, &slices, from, to, &tz, GroupBy::Tags).unwrap();
        assert_eq!((s.groups[0].name.as_str(), s.groups[0].color), ("(no tags)", None));
    }
}
