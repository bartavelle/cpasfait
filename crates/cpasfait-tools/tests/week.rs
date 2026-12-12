//! `cpasfait-week` on a made-up week.

use cpasfait_core::{Place, Repo, TaskId};
use jiff::civil::date;
use jiff::tz::TimeZone;
use std::path::Path;
use std::process::Command;

/// 7 December 2026 is the Monday of week 50. Times are `(day, h, min)`.
fn log(repo: &mut Repo, task: TaskId, from: (i8, i8, i8), to: (i8, i8, i8)) {
    let ms = |(d, h, m): (i8, i8, i8)| {
        date(2026, 12, d)
            .at(h, m, 0, 0)
            .to_zoned_datetime(TimeZone::UTC)
            .unwrap()
            .timestamp()
            .as_millisecond()
    };
    repo.add_session(task, ms(from), ms(to)).unwrap();
}

fn made_up(db: &Path) {
    let mut r = Repo::open(db).unwrap();
    // Long after the week, whenever the test runs.
    r.set_now(|| 1_800_000_000_000);
    r.set_user("ana").unwrap();
    let work = r.create_tab("work").unwrap();
    let home = r.create_tab("home").unwrap();
    let report = r.add_task(work, Place::LastChildOf(None), "Quarterly report").unwrap();
    let figures = r.add_task(work, Place::LastChildOf(Some(report)), "Figures <Q4> & graphs").unwrap();
    let review = r.add_task(work, Place::LastChildOf(None), "Review patches").unwrap();
    let boiler = r.add_task(home, Place::LastChildOf(None), "Fix the boiler").unwrap();
    r.set_tag(review, "dev", true).unwrap();
    r.set_tag(report, "acme", true).unwrap();

    log(&mut r, report, (7, 9, 0), (7, 11, 0));
    log(&mut r, figures, (7, 11, 0), (7, 12, 30));
    log(&mut r, review, (7, 14, 0), (7, 15, 45));
    log(&mut r, review, (8, 9, 30), (8, 9, 35));
    log(&mut r, figures, (8, 10, 0), (8, 12, 0));
    log(&mut r, boiler, (9, 22, 30), (10, 1, 0)); // past midnight
    r.set_user("bob").unwrap();
    log(&mut r, review, (7, 10, 0), (7, 14, 30));
    r.set_user("ana").unwrap();
}

fn week(db: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_cpasfait-week"))
        .env("TZ", "UTC")
        .env("CPASFAIT_CONFIG", db.with_file_name("config.toml"))
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn text_and_svg() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("w.db");
    made_up(&db);

    let text = week(&db, &["50", "2026", "--tab", "work"]);
    assert_eq!(
        text,
        "\
Week 50 · 7–13 Dec 2026 · 7h20 · ana

        09  10  11  12  13  14  15
Mon  7  BBBBBBBBAAAAAA······CCCCCCC·    5h15
Tue  8  ··C·AAAAAAAA················    2h05
Wed  9  ····························
Thu 10  ····························
Fri 11  ····························

A  Quarterly report › Figures <Q4> & graphs    3h30  work
B  Quarterly report                            2h00  work
C  Review patches                              1h50  work
"
    );

    // All tabs: the night is split at midnight.
    let text = week(&db, &["50", "2026"]);
    assert!(text.contains("9h50 · ana"), "{text}");
    assert!(text.lines().any(|l| l.starts_with("Wed  9") && l.ends_with("BBBBBB    1h30")), "{text}");
    assert!(text.lines().any(|l| l.starts_with("Thu 10  BBBB··") && l.ends_with("1h00")), "{text}");
    assert!(text.ends_with("\nwork 7h20 · home 2h30\n"), "{text}");

    // Others, and everyone.
    assert!(week(&db, &["50", "2026", "--user", "bob"]).contains("4h30 · bob"));
    let text = week(&db, &["50", "2026", "--all"]);
    assert!(text.contains("\nMon  7  ana  ") && text.contains("\n        bob  "), "{text}");

    assert!(week(&db, &["49", "2026"]).ends_with("no work logged\n"));

    let file = dir.path().join("w.svg");
    assert_eq!(week(&db, &["50", "2026", "--color", "tag", "-o", file.to_str().unwrap()]), "");
    let svg = std::fs::read_to_string(&file).unwrap();
    assert!(svg.starts_with("<svg xmlns=") && svg.ends_with("</svg>\n"));
    assert_eq!(svg.matches("<svg ").count(), 1 + 7, "a box per session, two for the night: {svg}");
    for part in [
        "Quarterly report › Figures &lt;Q4&gt; &amp; graphs\nMon 7 Dec 11:00–12:30 (1h30)\nwork #acme",
        ">#acme<",
        ">(no tags)<",
        "22:30–24:00",
        "0:00–1:00",
    ] {
        assert!(svg.contains(part), "{part}: {svg}");
    }
    assert!(!svg.contains("Sat 12"));
    assert_eq!(week(&db, &["50", "2026", "--color", "tag", "-o", "-"]), svg);
}
