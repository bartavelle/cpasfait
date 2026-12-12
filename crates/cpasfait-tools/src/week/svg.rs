//! A calendar: a column per day, hours going down, a box per session.

use super::{full_title, heading, one_line};
use cpasfait_core::report::fmt_duration;
use cpasfait_core::week::{Block, COLORS, Day, Schedule};
use std::fmt::Write;

/// In the order that keeps neighbors apart for color-blind readers too.
const PALETTE: [&str; COLORS] = [
    "#257de0", "#f47230", "#00b894", "#f2a600", "#ee7fac", "#008a17", "#6a4ce2", "#ec4647",
];
const NO_COLOR: &str = "#8a8a8a";
const INK: &str = "#191919";
const SOFT_INK: &str = "#555555";
const GRID: &str = "#e4e4e4";
/// Metrics close to one another, so that the widths estimated here are right.
const FONT: &str = "Helvetica, Arial, 'Liberation Sans', sans-serif";

const MARGIN: f64 = 20.0;
const GUTTER: f64 = 44.0;
const COLUMN: f64 = 164.0;
const HOUR: f64 = 56.0;
/// Top of the first hour: the heading and the days are above.
const TOP: f64 = 92.0;
const LEGEND_LINE: f64 = 22.0;
/// Between a block and its neighbors.
const GAP: f64 = 2.0;
const LINE: f64 = 14.0;
const TEXT_SIZE: f64 = 11.5;

/// Text for XML: special characters escaped, those it can't hold dropped.
fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' | '\t' => out.push(c),
            c if c.is_control() || matches!(c, '\u{fffe}' | '\u{ffff}') => {}
            c => out.push(c),
        }
    }
    out
}

/// Approximate width of a text, a little over rather than under.
fn text_width(s: &str, size: f64, bold: bool) -> f64 {
    let em: f64 = s
        .chars()
        .map(|c| match c {
            'i' | 'j' | 'l' | '\'' | '|' => 0.24,
            ' ' | '.' | ',' | ':' | ';' | '!' | 'I' | 'f' | 't' | '/' | '(' | ')' | '[' | ']' => 0.3,
            'r' | '-' | '·' | '›' => 0.35,
            'm' | 'M' | 'w' | 'W' | '…' | '@' | '%' => 0.9,
            'A'..='Z' => 0.71,
            '–' => 0.56,
            c if (c as u32) < 0x1100 => 0.56,
            _ => 1.05,
        })
        .sum();
    em * size * if bold { 1.07 } else { 1.0 }
}

/// Cut a text that is too wide; empty when not even a few letters fit.
fn fit(s: &str, width: f64, size: f64, bold: bool) -> String {
    if text_width(s, size, bold) <= width {
        return s.to_owned();
    }
    let mut cut: Vec<char> = s.chars().collect();
    while !cut.is_empty() {
        cut.pop();
        let short = format!("{}…", cut.iter().collect::<String>().trim_end());
        if text_width(&short, size, bold) <= width {
            return if cut.len() < 2 { String::new() } else { short };
        }
    }
    String::new()
}

/// Break a text in at most `max` lines; the last one is cut if needed.
fn wrap(s: &str, width: f64, size: f64, bold: bool, max: usize) -> Vec<String> {
    let mut lines: Vec<String> = vec![];
    let mut words = s.split_whitespace().peekable();
    while lines.len() + 1 < max {
        let mut line = String::new();
        while let Some(w) = words.peek() {
            let longer = if line.is_empty() {
                (*w).to_owned()
            } else {
                format!("{line} {w}")
            };
            if !line.is_empty() && text_width(&longer, size, bold) > width {
                break;
            }
            line = longer;
            words.next();
        }
        if line.is_empty() {
            return lines;
        }
        lines.push(fit(&line, width, size, bold));
    }
    let rest = words.collect::<Vec<_>>().join(" ");
    if !rest.is_empty() {
        lines.push(fit(&rest, width, size, bold));
    }
    lines
}

/// A lighter version of a `#rrggbb` color, to write on.
fn tint(color: &str) -> String {
    let part = |i: usize| {
        let c = u8::from_str_radix(&color[i..i + 2], 16).unwrap_or(0);
        255 - (255 - u32::from(c)) * 18 / 100
    };
    format!("#{:02x}{:02x}{:02x}", part(1), part(3), part(5))
}

/// `9:05`; the end of the day is `24:00`.
fn hm(seconds: i32) -> String {
    format!("{}:{:02}", seconds / 3600, seconds / 60 % 60)
}

fn color(s: &Schedule, group: usize) -> &'static str {
    s.groups[group].color.map_or(NO_COLOR, |c| PALETTE[c])
}

/// The schedule as a standalone SVG document.
pub fn svg(s: &Schedule) -> String {
    let days = s.shown_days();
    let (first, last) = s.hours();
    let grid_width = COLUMN * days.len() as f64;
    let width = MARGIN + GUTTER + grid_width + MARGIN;
    let bottom = TOP + HOUR * f64::from(last - first);
    let left = MARGIN + GUTTER;

    let (legend, legend_lines) = legend(s, width - MARGIN, bottom + 36.0);
    let height = bottom + 24.0 + LEGEND_LINE * legend_lines as f64 + MARGIN / 2.0;

    let mut out = String::new();
    let title = heading(s);
    write!(
        out,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}" font-family="{FONT}" font-size="{TEXT_SIZE}" fill="{INK}">
<title>{0}</title>
<rect width="{width}" height="{height}" fill="white"/>
<text x="{MARGIN}" y="34" font-size="18" font-weight="bold">{0}</text>
"#,
        esc(&title)
    )
    .unwrap();
    if let [user] = s.users.as_slice() {
        writeln!(
            out,
            r#"<text x="{}" y="34" font-size="13" text-anchor="end" fill="{SOFT_INK}">{}</text>"#,
            width - MARGIN,
            esc(&fit(&one_line(user), width - 2.0 * MARGIN - text_width(&title, 18.0, true), 13.0, false))
        )
        .unwrap();
    }

    for h in first..=last {
        let y = TOP + HOUR * f64::from(h - first);
        writeln!(
            out,
            r#"<path d="M{left} {y}h{grid_width}" stroke="{GRID}"/><text x="{}" y="{}" text-anchor="end" fill="{SOFT_INK}">{h}:00</text>"#,
            left - 8.0,
            y + 4.0
        )
        .unwrap();
    }
    for (i, day) in days.iter().enumerate() {
        let x = left + COLUMN * i as f64;
        writeln!(
            out,
            r#"<path d="M{x} {}V{bottom}" stroke="{GRID}"/><text x="{}" y="{}" font-size="13" font-weight="bold">{}</text>"#,
            TOP - 28.0,
            x + 8.0,
            TOP - 12.0,
            day.date.strftime("%a %-d")
        )
        .unwrap();
        if day.total_ms > 0 {
            writeln!(
                out,
                r#"<text x="{}" y="{}" font-size="13" text-anchor="end" fill="{SOFT_INK}">{}</text>"#,
                x + COLUMN - 8.0,
                TOP - 12.0,
                fmt_duration(day.total_ms)
            )
            .unwrap();
        }
        for b in &day.blocks {
            block(&mut out, s, day, b, x, first);
        }
    }
    if s.tasks.is_empty() {
        writeln!(
            out,
            r#"<text x="{}" y="{}" font-size="14" text-anchor="middle" fill="{SOFT_INK}">no work logged</text>"#,
            left + grid_width / 2.0,
            TOP + HOUR * 1.5
        )
        .unwrap();
    }
    out.push_str(&legend);
    out.push_str("</svg>\n");
    out
}

fn block(out: &mut String, s: &Schedule, day: &Day, b: &Block, column: f64, first: i32) {
    let task = &s.tasks[b.task];
    let color = color(s, task.group);
    let lane = (COLUMN - 2.0 * GAP) / b.lanes as f64;
    let x = column + GAP + lane * b.lane as f64;
    let w = (lane - GAP).max(1.0);
    let y = TOP + HOUR * (f64::from(b.start) / 3600.0 - f64::from(first));
    // However short, a session can be seen.
    let h = (HOUR * f64::from(b.end - b.start) / 3600.0 - GAP).max(3.0);
    let times = format!("{}–{}", hm(b.start), hm(b.end));
    let many = s.users.len() > 1;

    let mut tip = format!(
        "{}\n{} {times} ({})\n{}",
        full_title(task),
        day.date.strftime("%a %-d %b"),
        fmt_duration(b.ms),
        one_line(&task.tab)
    );
    for tag in &task.tags {
        write!(tip, " #{tag}").unwrap();
    }
    if many {
        write!(tip, "\n{}", one_line(&b.user)).unwrap();
    }
    if b.running {
        tip.push_str("\nin progress");
    }
    // The title is a tooltip in browsers; the nested svg clips what does not fit.
    writeln!(
        out,
        r#"<g><title>{}</title><svg x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{h:.1}"><rect width="100%" height="100%" rx="3" fill="{}"/><rect width="4" height="100%" fill="{color}"/>"#,
        esc(&tip),
        tint(color)
    )
    .unwrap();
    if b.running {
        writeln!(
            out,
            r#"<path d="M0 {0:.1}H{w:.1}" stroke="{color}" stroke-width="2" stroke-dasharray="5 4"/>"#,
            h - 1.0
        )
        .unwrap();
    }

    let room = w - 12.0;
    let max_lines = ((h - 4.0) / LINE) as usize;
    if max_lines < 2 {
        // A quarter of an hour still has room for a small line.
        let size = TEXT_SIZE.min(h - 1.0);
        if size >= 9.0 {
            writeln!(
                out,
                r#"<text x="9" y="{:.1}" font-size="{size:.1}" font-weight="bold">{}</text>"#,
                (h / 2.0 + size * 0.35).min(LINE),
                esc(&fit(&one_line(&task.title), room, size, true))
            )
            .unwrap();
        }
    } else {
        // By importance: title, times, who, parent task, then more of the title.
        let with_duration = format!("{times} · {}", fmt_duration(b.ms));
        let fits = text_width(&with_duration, TEXT_SIZE, false) <= room;
        let mut details = vec![if fits { with_duration } else { times }];
        if many {
            details.push(one_line(&b.user));
        }
        if let Some(parent) = task.path.last() {
            details.push(one_line(parent));
        }
        details.truncate(max_lines - 1);
        let title = wrap(&one_line(&task.title), room, TEXT_SIZE, true, (max_lines - details.len()).min(3));
        // Shown in another order: what, part of what, when, who.
        let has_parent = details.len() == 2 + usize::from(many);
        if has_parent && let Some(parent) = details.pop() {
            details.insert(0, parent);
        }
        let mut ty = LINE;
        for line in title {
            writeln!(out, r#"<text x="9" y="{ty:.1}" font-weight="bold">{}</text>"#, esc(&line)).unwrap();
            ty += LINE;
        }
        for line in details {
            let line = fit(&line, room, TEXT_SIZE, false);
            writeln!(out, r#"<text x="9" y="{ty:.1}" fill="{SOFT_INK}">{}</text>"#, esc(&line)).unwrap();
            ty += LINE;
        }
    }
    out.push_str("</svg></g>\n");
}

/// The color of each group and its time, and how many lines that takes.
fn legend(s: &Schedule, right: f64, y: f64) -> (String, usize) {
    let mut out = String::new();
    let left = MARGIN + GUTTER;
    let (mut x, mut line) = (left, 0);
    for (i, g) in s.groups.iter().enumerate() {
        let time = fmt_duration(g.total_ms);
        let name = fit(&one_line(&g.name), right - left - 90.0, 13.0, false);
        let name_width = text_width(&name, 13.0, false);
        let w = 18.0 + name_width + 8.0 + text_width(&time, 13.0, false) + 24.0;
        if x > left && x + w > right {
            x = left;
            line += 1;
        }
        let y = y + LEGEND_LINE * line as f64;
        writeln!(
            out,
            r#"<rect x="{x:.1}" y="{}" width="12" height="12" rx="2" fill="{}"/><text x="{:.1}" y="{y}" font-size="13">{}<tspan dx="8" fill="{SOFT_INK}">{time}</tspan></text>"#,
            y - 10.5,
            color(s, i),
            x + 18.0,
            esc(&name)
        )
        .unwrap();
        x += w;
    }
    (out, if s.groups.is_empty() { 0 } else { line + 1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_are_cut_and_wrapped() {
        assert_eq!(fit("short", 100.0, 10.0, false), "short");
        let cut = fit("a rather long title", 50.0, 10.0, false);
        assert!(cut.ends_with('…') && text_width(&cut, 10.0, false) <= 50.0, "{cut}");
        assert_eq!(fit("word", 8.0, 10.0, false), "");
        assert_eq!(wrap("one two three", 1000.0, 10.0, false, 3), ["one two three"]);
        assert_eq!(wrap("aaaa bbbb cccc", 25.0, 10.0, false, 3), ["aaaa", "bbbb", "cccc"]);
        let two = wrap("aaaa bbbb cccc", 25.0, 10.0, false, 2);
        assert_eq!(two.len(), 2);
        assert!(two[1].ends_with('…'), "{two:?}");
        assert!(wrap("", 25.0, 10.0, false, 2).is_empty());
    }

    #[test]
    fn xml_and_colors() {
        assert_eq!(esc("a<b> & \"c\"\u{1b}"), "a&lt;b&gt; &amp; &quot;c&quot;");
        assert_eq!(tint("#000000"), "#d2d2d2");
        assert_eq!(tint("#ffffff"), "#ffffff");
        assert_eq!(hm(24 * 3600), "24:00");
    }
}
