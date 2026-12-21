mod app;
mod cmdline;
mod config;
mod editor;
mod fuzzy;
mod keymap;
mod ranking;
mod search;
mod sync_worker;
mod timebox;
mod ui;
mod wake;

use anyhow::{Context, Result, bail};
use app::{App, Request};
use cpasfait_core::Repo;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use sync_worker::SyncWorker;

const USAGE: &str = "usage: cpasfait [--db PATH] [--no-sync]

Configuration: ~/.config/cpasfait/config.toml (created on first run: asks for
your email, recorded as the author of your tasks).

Environment: CPASFAIT_CONFIG (configuration file), CPASFAIT_DATA_DIR (database
directory; its config.toml is used instead of the default one), CPASFAIT_USER
(display name for new databases), EDITOR (editor for notes and E).";

const SYNC_INTERVAL: Duration = Duration::from_secs(60);
/// Local edits are pushed this long after the first one.
const SYNC_DEBOUNCE: Duration = Duration::from_secs(3);

fn main() -> Result<()> {
    let mut db = cpasfait_core::paths::default_db_path();
    let mut sync = true;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--db" => db = PathBuf::from(args.next().context("--db needs a path")?),
            "--no-sync" => sync = false,
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => bail!("unknown argument {other:?}\n{USAGE}"),
        }
    }
    let config = config::load_or_create()?;
    let mut repo = Repo::open(&db).with_context(|| format!("opening {}", db.display()))?;
    if let Some(name) = config.name.as_deref().map(str::trim).filter(|n| !n.is_empty())
        && name != repo.user()
    {
        repo.set_user(name)?;
    }
    if config.email.is_some() && config.email.as_deref() != repo.email() {
        repo.set_email(config.email.as_deref())?;
    }
    let mut app = App::new(repo)?;
    app.notify = config.notifications != Some(false);
    // Next to the database, so a --db elsewhere (tests, experiments) has its own.
    let history = db.with_file_name("command_history");
    app.history = cmdline::History::load(history);
    let dir = db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let (mut waiter, waker) = wake::Waiter::new(dir)?;
    let worker = sync.then(|| SyncWorker::spawn(db.clone(), SYNC_INTERVAL, waker));

    let mut terminal = ratatui::init();
    let res = run(&mut terminal, &mut app, &mut waiter, worker.as_ref());
    ratatui::restore();
    res?;

    // Last push so other devices see our latest changes.
    if sync {
        final_sync(&mut app.repo);
    }
    Ok(())
}

/// Sync every shared tab before exiting, saying what is going on (this can
/// take a few seconds with a remote that is far away).
fn final_sync(repo: &mut Repo) {
    use std::io::Write;
    let tabs: Vec<_> = match repo.tabs() {
        Ok(tabs) => tabs.into_iter().filter(|t| t.remote.is_some()).collect(),
        Err(e) => return eprintln!("sync error: {e}"),
    };
    if tabs.is_empty() {
        return;
    }
    let me = match cpasfait_core::crypto::Identity::load_default() {
        Ok(Some(me)) => me,
        Ok(None) => return eprintln!("not syncing: no identity (secret key) found"),
        Err(e) => return eprintln!("sync error: {e}"),
    };
    let (start, several) = (Instant::now(), tabs.len() > 1);
    for tab in tabs {
        let remote = tab.remote.as_ref().expect("filtered");
        eprint!("syncing \"{}\" with {remote}… ", tab.name);
        let _ = std::io::stderr().flush();
        let t = Instant::now();
        let res = cpasfait_core::backend::open(remote)
            .and_then(|b| cpasfait_core::sync::sync_tab(repo, tab.id, b.as_ref(), &me));
        let took = t.elapsed().as_secs_f64();
        match res {
            Ok(s) => eprintln!("sent {}, received {} ({took:.1}s)", s.pushed, s.pulled),
            Err(e) => eprintln!("failed ({took:.1}s): {e}"),
        }
    }
    if several {
        eprintln!("done in {:.1}s", start.elapsed().as_secs_f64());
    }
}

/// A progress callback for a long operation that keeps the UI busy: draws
/// a popup over the current screen (keys pressed meanwhile are handled after).
fn progress_popup<'a>(
    terminal: &'a mut DefaultTerminal,
    app: &mut App,
    title: String,
) -> Result<impl FnMut(cpasfait_core::sync::MoveStep) + use<'a>> {
    let screen = terminal.draw(|f| ui::render(f, app))?.buffer.clone();
    let start = Instant::now();
    Ok(move |step| {
        let _ = terminal.draw(|f| {
            f.buffer_mut().clone_from(&screen);
            ui::render_progress(f, &title, step, start.elapsed());
        });
    })
}

fn run(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    waiter: &mut wake::Waiter,
    worker: Option<&SyncWorker>,
) -> Result<()> {
    let mut last_edit_sync: Option<Instant> = None;
    // When the due dates, and the clock on the screen, need looking at.
    let mut clock_deadline: Option<i64>;
    let mut first = true;
    let mut notify_failed = false;
    // Number of explicit sync requests whose result should be reported.
    let mut explicit_syncs = 0usize;
    let mut last_sync_error: Option<String> = None;
    loop {
        terminal.draw(|f| ui::render(f, app))?;
        if app.quit {
            return Ok(());
        }
        // Nothing to do until a key, a change in the database, a result from
        // the sync thread, or the next time the screen or the notifications
        // would change: no polling.
        clock_deadline = app.next_clock_change().unwrap_or_else(|e| {
            app.error(format!("{e:#}"));
            None
        });
        let mut deadline = clock_deadline;
        if let Some(t) = last_edit_sync {
            let left = SYNC_DEBOUNCE.saturating_sub(t.elapsed()).as_millis() as i64;
            let at = app.repo.now_ms() + left;
            deadline = Some(deadline.map_or(at, |d| d.min(at)));
        }
        if !first {
            waiter.wait(deadline)?;
        }
        while event::poll(Duration::ZERO)? {
            match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => {
                    let before = app.repo.local_changes();
                    app.on_key(k);
                    // Local edits: push them soon (debounced).
                    if worker.is_some() && app.repo.local_changes() != before {
                        last_edit_sync.get_or_insert_with(Instant::now);
                    }
                }
                _ => {}
            }
            // What the key asked for comes before the next keys.
            if app.quit || !app.requests.is_empty() {
                break;
            }
        }
        for req in std::mem::take(&mut app.requests) {
            match req {
                Request::Sync => match worker {
                    Some(w) => {
                        w.request();
                        explicit_syncs += 1;
                    }
                    None => app.error("sync disabled (--no-sync)"),
                },
                Request::EditNotes(task) => {
                    if let Err(e) = edit_notes(terminal, app, task) {
                        app.alert("Editing description failed", format!("{e:#}"));
                    }
                }
                Request::MoveTab(config) => {
                    let mut progress = progress_popup(terminal, app, format!("Moving the tab to {}", config.spec()))?;
                    app.move_tab(&config, &mut progress);
                }
                Request::AcceptMove(config) => {
                    let mut progress = progress_popup(terminal, app, format!("Switching to {}", config.spec()))?;
                    app.accept_move(&config, &mut progress);
                }
                Request::EditTask(task, since) => match app.task_file(task, since) {
                    Ok((text, since)) => {
                        let edited = run_editor(terminal, &text, "txt").map_err(|e| format!("{e:#}"));
                        app.finish_task_edit(task, since, edited);
                    }
                    Err(e) => app.alert("Editing task failed", format!("{e:#}\n\nNothing was changed.")),
                },
            }
        }
        if let (Some(w), Some(t)) = (worker, last_edit_sync)
            && t.elapsed() >= SYNC_DEBOUNCE
        {
            w.request();
            last_edit_sync = None;
        }
        if let Some(w) = worker {
            while let Ok(r) = w.results.try_recv() {
                if r.errors.is_empty() {
                    last_sync_error = None;
                }
                app.sync_status = Some(if r.errors.is_empty() {
                    let now = jiff::ZonedDateTime::now().strftime("%H:%M").to_string();
                    format!("synced {now}")
                } else {
                    "sync failed".into()
                });
                if !r.errors.is_empty() {
                    // A popup, as the message line truncates; but not again
                    // and again for the same error at every periodic sync.
                    let text = r.errors.join("\n");
                    if explicit_syncs > 0 || last_sync_error.as_ref() != Some(&text) {
                        app.alert("Sync failed", text.clone());
                    }
                    last_sync_error = Some(text);
                } else if r.waiting_for_key > 0 {
                    app.info("some changes use a key you don't have yet (not invited back, or keys not synced yet)");
                } else if explicit_syncs > 0 {
                    app.info(format!("synced: {} received, {} sent", r.pulled, r.pushed));
                } else if r.pulled > 0 {
                    app.info(format!("received {} changes", r.pulled));
                }
                explicit_syncs = explicit_syncs.saturating_sub(1);
            }
        }
        let changed = match app.refresh_if_changed() {
            Ok(changed) => changed,
            Err(e) => {
                app.error(format!("{e:#}"));
                false
            }
        };
        // Also when time has passed: tasks fall due, a new day begins.
        let passed = first || clock_deadline.is_some_and(|t| app.repo.now_ms() >= t);
        first = false;
        if changed || passed {
            if passed
                && !changed
                && let Err(e) = app.refresh()
            {
                app.error(format!("{e:#}"));
            }
            match app.due_notifications() {
                Ok(notes) => {
                    for n in notes {
                        if let Err(e) = cpasfait_core::notify::send(&n) {
                            // say it once, not every few seconds
                            if !notify_failed {
                                app.error(format!("{e} (notifications = false in the config turns them off)"));
                            }
                            notify_failed = true;
                        }
                    }
                }
                Err(e) => app.error(format!("{e:#}")),
            }
        }
    }
}

fn edit_notes(terminal: &mut DefaultTerminal, app: &mut App, task: cpasfait_core::TaskId) -> Result<()> {
    let t = app.repo.task(task)?;
    let notes = run_editor(terminal, &t.notes, "md")
        .map_err(|e| anyhow::anyhow!("{e:#}\n\nNothing was changed."))?
        .trim_end()
        .to_owned();
    if notes != t.notes {
        app.repo.set_notes(task, &notes)?;
        app.refresh()?;
        app.info("description saved");
    }
    Ok(())
}

fn editor_var() -> (&'static str, String) {
    if let Ok(v) = std::env::var("VISUAL") {
        return ("$VISUAL", v);
    }
    if let Ok(v) = std::env::var("EDITOR") {
        return ("$EDITOR", v);
    }
    ("default, $VISUAL and $EDITOR unset", "vi".into())
}

/// Edit `text` in $VISUAL / $EDITOR (default vi), in a temporary file with
/// extension `ext`. Errors when the editor fails (e.g. vim's `:cq`).
fn run_editor(terminal: &mut DefaultTerminal, text: &str, ext: &str) -> Result<String> {
    let temp_dir = std::env::temp_dir();
    let (editor_src, editor) = editor_var();
    run_editor_with(&temp_dir, editor_src, &editor, text, ext, |cmd| {
        ratatui::restore();
        let status = cmd.status();
        *terminal = ratatui::init();
        terminal.clear().context("cannot clear terminal after closing editor")?;
        Ok(status)
    })
}

pub(crate) fn run_editor_with(
    temp_dir: &Path,
    editor_src: &str,
    editor: &str,
    text: &str,
    ext: &str,
    run_cmd: impl FnOnce(&mut std::process::Command) -> Result<std::io::Result<std::process::ExitStatus>>,
) -> Result<String> {
    let path = temp_dir.join(format!("cpasfait-{}.{ext}", uuid_like()));
    std::fs::write(&path, text).with_context(|| {
        let dir_state = match std::fs::metadata(temp_dir) {
            Ok(m) if m.is_dir() => format!("directory {} exists", temp_dir.display()),
            Ok(_) => format!("{} is not a directory", temp_dir.display()),
            Err(_) => format!("directory {} does not exist", temp_dir.display()),
        };
        let tmpdir = match std::env::var("TMPDIR") {
            Ok(v) => format!("TMPDIR={v:?}"),
            Err(_) => "TMPDIR unset".into(),
        };
        format!(
            "cannot create temporary file {} ({dir_state}; {tmpdir})",
            path.display()
        )
    })?;
    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("sh")
        .arg(&path);
    let status = match run_cmd(&mut cmd) {
        Ok(s) => s,
        Err(e) => {
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
    };
    let status = status.with_context(|| {
        format!(
            "cannot start \"sh\" to run editor {editor:?} ({editor_src}) on {}",
            path.display()
        )
    });
    let edited = std::fs::read_to_string(&path);
    let _ = std::fs::remove_file(&path);
    let status = status?;
    if !status.success() {
        let hint = match status.code() {
            Some(127) => " (editor command not found by sh)",
            Some(126) => " (editor command is not executable)",
            _ => "",
        };
        bail!(
            "editor {editor:?} ({editor_src}) on {} exited with {status}{hint}",
            path.display()
        );
    }
    match edited {
        Ok(s) => Ok(s),
        Err(e) => {
            let note = if e.kind() == std::io::ErrorKind::NotFound {
                " (the file was removed or moved while the editor ran)"
            } else {
                ""
            };
            Err(e).with_context(|| {
                format!(
                    "cannot read back temporary file {} after editor {editor:?} ({editor_src}) exited with {status}{note}",
                    path.display()
                )
            })
        }
    }
}

fn uuid_like() -> String {
    format!("{}-{}", std::process::id(), jiff::Timestamp::now().as_nanosecond())
}

#[cfg(test)]
mod tests;
