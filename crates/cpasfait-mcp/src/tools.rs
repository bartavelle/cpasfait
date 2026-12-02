//! The tools: their descriptions, input schemas and implementations.

use crate::Server;
use anyhow::{Context, Result, bail};
use cpasfait_core::score::{PRIORITY_MAX, PRIORITY_MIN};
use cpasfait_core::{Change, DepState, Place, Repo, Status, TabInfo, Task, TaskId};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fmt::Write as _;

struct Tool {
    name: &'static str,
    description: &'static str,
    /// JSON schema properties.
    properties: fn() -> Value,
    required: &'static [&'static str],
    /// Changes nothing.
    read_only: bool,
    /// Removes something.
    destructive: bool,
}

const ID: &str = "Task id (UUID), as shown by list_todo, list_tasks or get_task.";
const TAB: &str = "Tab name (or unique prefix, or id). Optional when there is a single tab.";
const DUE: &str = "Due date, optionally with a time: 2026-12-01, 2026-12-01 14:30, tomorrow, \
                   fri, fri 9:00, +3d, 17:30 (today). \"none\" removes it.";

const TOOLS: &[Tool] = &[
    Tool {
        name: "list_tabs",
        description: "List the tabs (groups of tasks) with their number of open tasks.",
        properties: || json!({}),
        required: &[],
        read_only: true,
        destructive: false,
    },
    Tool {
        name: "list_todo",
        description: "What to do next: the actionable tasks (open, without open subtasks, \
                      not waiting on a required task), best score first, across all tabs.",
        properties: || {
            json!({
                "tab": { "type": "string", "description": "Only this tab (name, prefix or id)." },
                "limit": { "type": "integer", "minimum": 1, "description": "At most this many tasks (default 20)." },
            })
        },
        required: &[],
        read_only: true,
        destructive: false,
    },
    Tool {
        name: "list_tasks",
        description: "The task tree of a tab (or of all tabs), subtasks indented, siblings \
                      by decreasing score. With `query`, only the tasks whose title, \
                      description or tags contain it, with their path.",
        properties: || {
            json!({
                "tab": { "type": "string", "description": "Only this tab (name, prefix or id)." },
                "query": { "type": "string", "description": "Case-insensitive text to look for." },
                "include_done": { "type": "boolean", "description": "Also list done tasks (default false)." },
            })
        },
        required: &[],
        read_only: true,
        destructive: false,
    },
    Tool {
        name: "get_task",
        description: "Everything about a task: fields, path, subtasks, requirements, \
                      description, notes and time worked.",
        properties: || json!({ "id": { "type": "string", "description": ID } }),
        required: &["id"],
        read_only: true,
        destructive: false,
    },
    Tool {
        name: "add_task",
        description: "Create a task, at the top level of a tab or as a subtask of `parent`.",
        properties: || {
            json!({
                "title": { "type": "string" },
                "tab": { "type": "string", "description": TAB },
                "parent": { "type": "string", "description": "Id of the parent task (its tab is used)." },
                "description": { "type": "string" },
                "priority": { "type": "integer", "minimum": PRIORITY_MIN, "maximum": PRIORITY_MAX },
                "due": { "type": "string", "description": DUE },
                "tags": { "type": "array", "items": { "type": "string" } },
                "requires": { "type": "array", "items": { "type": "string" }, "description": "Ids of tasks to finish first." },
            })
        },
        required: &["title"],
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "update_task",
        description: "Change a task's fields, all at once. Only the given fields change. \
                      Marking a task done also stops the work running on it.",
        properties: || {
            json!({
                "id": { "type": "string", "description": ID },
                "title": { "type": "string" },
                "status": { "type": "string", "enum": ["todo", "done"] },
                "priority": { "type": "integer", "minimum": PRIORITY_MIN, "maximum": PRIORITY_MAX },
                "due": { "type": "string", "description": DUE },
                "description": { "type": "string", "description": "Replaces the whole description." },
                "add_tags": { "type": "array", "items": { "type": "string" } },
                "remove_tags": { "type": "array", "items": { "type": "string" } },
                "add_requires": { "type": "array", "items": { "type": "string" }, "description": "Ids of tasks to finish first." },
                "remove_requires": { "type": "array", "items": { "type": "string" } },
            })
        },
        required: &["id"],
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "add_note",
        description: "Add a dated note to a task: a progress update, a finding, a decision.",
        properties: || {
            json!({
                "id": { "type": "string", "description": ID },
                "text": { "type": "string" },
            })
        },
        required: &["id", "text"],
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "move_task",
        description: "Move a task (with its subtasks) under another parent, to the top \
                      level, or to another tab.",
        properties: || {
            json!({
                "id": { "type": "string", "description": ID },
                "parent": { "type": ["string", "null"], "description": "New parent id; null for the top level." },
                "tab": { "type": "string", "description": "Tab to move it to (default: the parent's, or its own)." },
            })
        },
        required: &["id", "parent"],
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "delete_task",
        description: "Delete a task and its subtasks (the user can undo it in the app).",
        properties: || json!({ "id": { "type": "string", "description": ID } }),
        required: &["id"],
        read_only: false,
        destructive: true,
    },
    Tool {
        name: "start_work",
        description: "Start the work timer on a task (stops the one running, if any).",
        properties: || json!({ "id": { "type": "string", "description": ID } }),
        required: &["id"],
        read_only: false,
        destructive: false,
    },
    Tool {
        name: "stop_work",
        description: "Stop the running work timer.",
        properties: || json!({}),
        required: &[],
        read_only: false,
        destructive: false,
    },
];

fn offered(read_only: bool) -> impl Iterator<Item = &'static Tool> {
    TOOLS.iter().filter(move |t| t.read_only || !read_only)
}

pub fn exists(name: &str, read_only: bool) -> bool {
    offered(read_only).any(|t| t.name == name)
}

/// `tools/list`.
pub fn list(read_only: bool) -> Vec<Value> {
    offered(read_only)
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": {
                    "type": "object",
                    "properties": (t.properties)(),
                    "required": t.required,
                    "additionalProperties": false,
                },
                "annotations": {
                    "readOnlyHint": t.read_only,
                    "destructiveHint": t.destructive,
                    "idempotentHint": t.read_only,
                    "openWorldHint": false,
                },
            })
        })
        .collect()
}

/// `tools/call`: the text for the agent, or an error to show it.
pub fn call(s: &mut Server, name: &str, args: Value) -> Result<String> {
    match name {
        "list_tabs" => list_tabs(s, parse(args)?),
        "list_todo" => list_todo(s, parse(args)?),
        "list_tasks" => list_tasks(s, parse(args)?),
        "get_task" => get_task(s, parse(args)?),
        "add_task" => add_task(s, parse(args)?),
        "update_task" => update_task(s, parse(args)?),
        "add_note" => add_note(s, parse(args)?),
        "move_task" => move_task(s, parse(args)?),
        "delete_task" => delete_task(s, parse(args)?),
        "start_work" => start_work(s, parse(args)?),
        "stop_work" => stop_work(s, parse(args)?),
        _ => bail!("unknown tool {name}"),
    }
}

fn parse<T: DeserializeOwned>(args: Value) -> Result<T> {
    serde_json::from_value(args).context("bad arguments")
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoArgs {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdArg {
    id: String,
}

// ------------------------------------------------------------------ reading

fn list_tabs(s: &mut Server, NoArgs {}: NoArgs) -> Result<String> {
    let mut out = String::new();
    for tab in s.repo.tabs()? {
        let tree = s.repo.structure(tab.id)?;
        let open = tree.iter().filter(|t| !t.is_done()).count();
        let remote = tab.remote.as_ref().map(|r| format!(" · synced ({r})")).unwrap_or_default();
        writeln!(out, "{} · {open} open tasks{remote} · id {}", tab.name, tab.id)?;
    }
    Ok(nothing_if_empty(out, "no tabs"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListTodo {
    tab: Option<String>,
    limit: Option<usize>,
}

fn list_todo(s: &mut Server, a: ListTodo) -> Result<String> {
    let tab = a.tab.as_deref().map(|t| s.repo.find_tab(t)).transpose()?;
    let limit = a.limit.unwrap_or(20).max(1);
    let all: Vec<_> = s
        .repo
        .ranking()?
        .into_iter()
        .filter(|r| tab.as_ref().is_none_or(|t| t.id == r.task.tab))
        .collect();
    let mut out = String::new();
    for r in all.iter().take(limit) {
        let mut path = r.path.clone();
        path.push(r.task.title.clone());
        write!(out, "score {} · [{}] {}", r.score.total(), r.tab_name, path.join(" › "))?;
        task_details(&mut out, &r.task);
        writeln!(out, " · id {}", r.task.id)?;
    }
    if all.len() > limit {
        writeln!(out, "… and {} more (raise `limit`)", all.len() - limit)?;
    }
    Ok(nothing_if_empty(out, "nothing to do"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListTasks {
    tab: Option<String>,
    query: Option<String>,
    #[serde(default)]
    include_done: bool,
}

fn list_tasks(s: &mut Server, a: ListTasks) -> Result<String> {
    let tabs = match &a.tab {
        Some(t) => vec![s.repo.find_tab(t)?],
        None => s.repo.tabs()?,
    };
    let query = a.query.as_deref().map(str::trim).filter(|q| !q.is_empty());
    let mut out = String::new();
    for tab in tabs {
        let tree = s.repo.tree(tab.id)?;
        let rows = tree.rows(&HashSet::new(), !a.include_done);
        if let Some(q) = query {
            let q = q.to_lowercase();
            for row in rows {
                let t = tree.get(row.id).context("tree row")?;
                let hit = t.title.to_lowercase().contains(&q)
                    || t.notes.to_lowercase().contains(&q)
                    || t.tags.iter().any(|g| g.to_lowercase().contains(&q));
                if hit {
                    write!(out, "{} [{}] {}", checkbox(t), tab.name, tree.path(row.id).join(" › "))?;
                    task_details(&mut out, t);
                    writeln!(out, " · id {}", t.id)?;
                }
            }
            continue;
        }
        writeln!(out, "# {} (id {})", tab.name, tab.id)?;
        if rows.is_empty() {
            writeln!(out, "(no tasks)")?;
        }
        for row in rows {
            let t = tree.get(row.id).context("tree row")?;
            write!(out, "{}{} {}", "  ".repeat(row.depth), checkbox(t), t.title)?;
            task_details(&mut out, t);
            if tree.is_blocked(t.id) && !t.is_done() {
                out.push_str(" · waiting on a required task");
            }
            writeln!(out, " · id {}", t.id)?;
        }
        out.push('\n');
    }
    Ok(nothing_if_empty(out.trim_end().to_owned(), "no matching task"))
}

fn get_task(s: &mut Server, a: IdArg) -> Result<String> {
    let id = task_id(&s.repo, &a.id)?;
    let t = s.repo.task(id)?;
    let tab = tab_of(&s.repo, &t)?;
    let tree = s.repo.tree(t.tab)?;
    let mut out = String::new();
    writeln!(out, "title: {}", t.title)?;
    writeln!(out, "id: {}", t.id)?;
    writeln!(out, "tab: {}", tab.name)?;
    if t.deleted || !tree.contains(id) {
        writeln!(out, "deleted: yes (or under a deleted task)")?;
    }
    let path = tree.path(id);
    if path.len() > 1 {
        writeln!(out, "parents: {}", path[..path.len() - 1].join(" › "))?;
    }
    let status = if t.is_done() {
        "done"
    } else if tree.is_effectively_done(id) {
        "todo (but a parent is done)"
    } else if tree.is_blocked(id) {
        "todo, waiting on a required task"
    } else {
        "todo"
    };
    writeln!(out, "status: {status}")?;
    writeln!(out, "priority: {}", t.priority)?;
    if let Some(score) = tree.scores().get(&id) {
        writeln!(out, "score: {}", score.total())?;
    }
    if let Some(d) = t.due {
        writeln!(out, "due: {d}")?;
    }
    if !t.tags.is_empty() {
        writeln!(out, "tags: {}", t.tags.join(" "))?;
    }
    if let Some(a) = &t.author {
        writeln!(out, "created by: {}", a.name)?;
    }
    let deps = s.repo.dependencies(id)?;
    for (label, list) in [("requires", &deps.requires), ("required by", &deps.blocks)] {
        for d in list {
            let state = match d.state {
                DepState::Todo => "todo",
                DepState::Done => "done",
                DepState::Deleted => "deleted",
                DepState::Missing | DepState::UnknownTab => "unknown here",
            };
            let title = d.title.as_deref().unwrap_or("?");
            writeln!(out, "{label}: {title} ({state}) · id {}", d.task)?;
        }
    }
    let children = tree.children(Some(id));
    if !children.is_empty() {
        writeln!(out, "subtasks:")?;
        for c in children {
            let c = tree.get(*c).context("subtask")?;
            writeln!(out, "  {} {} · id {}", checkbox(c), c.title, c.id)?;
        }
    }
    let now = s.repo.now_ms();
    let sessions = s.repo.sessions_for_task(id)?;
    if !sessions.is_empty() {
        let total: i64 = sessions.iter().map(|x| x.duration_ms(now)).sum();
        let running: Vec<&str> = sessions
            .iter()
            .filter(|x| x.is_open())
            .map(|x| x.user.as_str())
            .collect();
        write!(out, "time worked: {} in {} sessions", duration(total), sessions.len())?;
        if !running.is_empty() {
            write!(out, " · being worked on by {}", running.join(", "))?;
        }
        out.push('\n');
    }
    if !t.notes.trim().is_empty() {
        writeln!(out, "\ndescription:\n{}", t.notes.trim_end())?;
    }
    let notes = s.repo.notes_for_task(id)?;
    if !notes.is_empty() {
        writeln!(out, "\nnotes (newest first):")?;
        for n in notes {
            writeln!(out, "- {} · {}: {}", time(n.at, &s.tz), n.author.name, n.text.trim_end())?;
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------ writing

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddTask {
    title: String,
    tab: Option<String>,
    parent: Option<String>,
    description: Option<String>,
    priority: Option<i64>,
    due: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    requires: Vec<String>,
}

fn add_task(s: &mut Server, a: AddTask) -> Result<String> {
    let title = one_line(&a.title)?;
    // Check everything before creating the task.
    let parent = a.parent.as_deref().map(|p| live_task(&s.repo, p)).transpose()?;
    let tab = match (&parent, &a.tab) {
        (Some(p), Some(t)) => {
            let tab = s.repo.find_tab(t)?;
            if tab.id != p.tab {
                bail!("the parent is in another tab ({})", tab_of(&s.repo, p)?.name);
            }
            tab
        }
        (Some(p), None) => tab_of(&s.repo, p)?,
        (None, Some(t)) => s.repo.find_tab(t)?,
        (None, None) => only_tab(&s.repo)?,
    };
    if let Some(p) = a.priority {
        check_priority(p)?;
    }
    let due = a.due.as_deref().map(|d| due(&s.repo, d)).transpose()?;
    let tags = a.tags.iter().map(|t| tag(t)).collect::<Result<Vec<_>>>()?;
    let requires = a
        .requires
        .iter()
        .map(|r| task_id(&s.repo, r))
        .collect::<Result<Vec<_>>>()?;

    let id = s
        .repo
        .add_task(tab.id, Place::LastChildOf(parent.map(|p| p.id)), &title)?;
    let fill = |repo: &mut Repo| -> Result<()> {
        let mut edits = vec![];
        if let Some(d) = a.description.filter(|d| !d.trim().is_empty()) {
            edits.push((tab.id, id.0, Change::TaskNotes(d)));
        }
        if let Some(p) = a.priority {
            edits.push((tab.id, id.0, Change::TaskPriority(p)));
        }
        if let Some(d) = due.flatten() {
            edits.push((tab.id, id.0, Change::TaskDue(Some(d))));
        }
        for t in tags {
            edits.push((tab.id, id.0, Change::TaskTag { tag: t, on: true }));
        }
        for r in requires {
            edits.push(repo.blocked_by_edit(id, r, true)?);
        }
        Ok(repo.commit(edits)?)
    };
    if let Err(e) = fill(&mut s.repo) {
        // Do not leave half a task behind.
        s.repo.delete_task(id)?;
        return Err(e);
    }
    Ok(format!("added \"{title}\" to {} · id {id}", tab.name))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateTask {
    id: String,
    title: Option<String>,
    status: Option<String>,
    priority: Option<i64>,
    due: Option<String>,
    description: Option<String>,
    #[serde(default)]
    add_tags: Vec<String>,
    #[serde(default)]
    remove_tags: Vec<String>,
    #[serde(default)]
    add_requires: Vec<String>,
    #[serde(default)]
    remove_requires: Vec<String>,
}

fn update_task(s: &mut Server, a: UpdateTask) -> Result<String> {
    let t = live_task(&s.repo, &a.id)?;
    let (tab, id) = (t.tab, t.id);
    let mut edits = vec![];
    let mut changed = vec![];
    if let Some(title) = &a.title {
        edits.push((tab, id.0, Change::TaskTitle(one_line(title)?)));
        changed.push("title");
    }
    if let Some(status) = &a.status {
        let status = Status::parse(status.trim()).context("status: todo or done")?;
        edits.push((tab, id.0, Change::TaskStatus(status)));
        changed.push("status");
    }
    if let Some(p) = a.priority {
        check_priority(p)?;
        edits.push((tab, id.0, Change::TaskPriority(p)));
        changed.push("priority");
    }
    if let Some(d) = &a.due {
        edits.push((tab, id.0, Change::TaskDue(due(&s.repo, d)?)));
        changed.push("due");
    }
    if let Some(d) = a.description {
        edits.push((tab, id.0, Change::TaskNotes(d)));
        changed.push("description");
    }
    for (list, on) in [(&a.add_tags, true), (&a.remove_tags, false)] {
        for t in list {
            edits.push((tab, id.0, Change::TaskTag { tag: tag(t)?, on }));
        }
        if !list.is_empty() {
            changed.push("tags");
        }
    }
    for (list, on) in [(&a.add_requires, true), (&a.remove_requires, false)] {
        for r in list {
            let r = task_id(&s.repo, r)?;
            edits.push(s.repo.blocked_by_edit(id, r, on)?);
        }
        if !list.is_empty() {
            changed.push("requires");
        }
    }
    if edits.is_empty() {
        bail!("nothing to change");
    }
    changed.dedup();
    s.repo.commit(edits)?;
    Ok(format!("\"{}\": {} changed", t.title, changed.join(", ")))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddNote {
    id: String,
    text: String,
}

fn add_note(s: &mut Server, a: AddNote) -> Result<String> {
    let t = live_task(&s.repo, &a.id)?;
    s.repo.add_note(t.id, &a.text)?;
    Ok(format!("note added to \"{}\"", t.title))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveTask {
    id: String,
    parent: Option<String>,
    tab: Option<String>,
}

fn move_task(s: &mut Server, a: MoveTask) -> Result<String> {
    let t = live_task(&s.repo, &a.id)?;
    let parent = a.parent.as_deref().map(|p| live_task(&s.repo, p)).transpose()?;
    let to = match (&a.tab, &parent) {
        (Some(tab), _) => s.repo.find_tab(tab)?.id,
        (None, Some(p)) => p.tab,
        (None, None) => t.tab,
    };
    if let Some(p) = &parent
        && p.tab != to
    {
        bail!("the parent is not in that tab");
    }
    let place = Place::LastChildOf(parent.as_ref().map(|p| p.id));
    let to_name = s.repo.tabs()?.into_iter().find(|x| x.id == to).map(|x| x.name);
    let where_ = match &parent {
        Some(p) => format!("under \"{}\"", p.title),
        None => format!("to the top of {}", to_name.unwrap_or_default()),
    };
    if to == t.tab {
        s.repo.move_task(t.id, place)?;
        return Ok(format!("moved \"{}\" {where_}", t.title));
    }
    let moved = s.repo.move_to_tab(t.id, to, place)?;
    Ok(format!(
        "moved \"{}\" {where_} ({}, {}) · new id {}",
        t.title,
        plural(moved.tasks, "task"),
        plural(moved.sessions, "work session"),
        moved.id
    ))
}

fn delete_task(s: &mut Server, a: IdArg) -> Result<String> {
    let t = live_task(&s.repo, &a.id)?;
    let sub = s.repo.structure(t.tab)?.descendants(t.id).len();
    s.repo.delete_task(t.id)?;
    let with = match sub {
        0 => String::new(),
        1 => " and its subtask".into(),
        n => format!(" and its {n} subtasks"),
    };
    Ok(format!("deleted \"{}\"{with}", t.title))
}

fn start_work(s: &mut Server, a: IdArg) -> Result<String> {
    let t = live_task(&s.repo, &a.id)?;
    s.repo.start_work(t.id)?;
    Ok(format!("working on \"{}\"", t.title))
}

fn stop_work(s: &mut Server, NoArgs {}: NoArgs) -> Result<String> {
    let running = s.repo.active_session()?;
    let stopped = s.repo.stop_work()?;
    if stopped.is_empty() {
        return Ok("no work was running".into());
    }
    let title = running
        .and_then(|r| r.task)
        .and_then(|t| s.repo.task(t).ok())
        .map(|t| format!(" on \"{}\"", t.title))
        .unwrap_or_default();
    Ok(format!("stopped working{title}"))
}

// ------------------------------------------------------------------ helpers

fn task_id(repo: &Repo, s: &str) -> Result<TaskId> {
    let id: TaskId = s.trim().parse().with_context(|| format!("bad task id {s:?}"))?;
    repo.task(id).with_context(|| format!("no task {id}"))?;
    Ok(id)
}

/// A task that is not deleted (nor under a deleted task).
fn live_task(repo: &Repo, s: &str) -> Result<Task> {
    let t = repo.task(task_id(repo, s)?)?;
    if t.deleted || !repo.structure(t.tab)?.contains(t.id) {
        bail!("task \"{}\" is deleted", t.title);
    }
    Ok(t)
}

fn tab_of(repo: &Repo, t: &Task) -> Result<TabInfo> {
    repo.tabs()?
        .into_iter()
        .find(|x| x.id == t.tab)
        .context("the task's tab is closed")
}

fn only_tab(repo: &Repo) -> Result<TabInfo> {
    let tabs = repo.tabs()?;
    match tabs.as_slice() {
        [one] => Ok(one.clone()),
        [] => bail!("there is no tab"),
        many => bail!(
            "several tabs, give `tab` (or `parent`): {}",
            many.iter().map(|t| t.name.as_str()).collect::<Vec<_>>().join(", ")
        ),
    }
}

fn one_line(title: &str) -> Result<String> {
    let t = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if t.is_empty() {
        bail!("empty title");
    }
    Ok(t)
}

fn check_priority(p: i64) -> Result<()> {
    if !(PRIORITY_MIN..=PRIORITY_MAX).contains(&p) {
        bail!("priority goes from {PRIORITY_MIN} to {PRIORITY_MAX}");
    }
    Ok(())
}

/// `None` to remove the due date.
fn due(repo: &Repo, s: &str) -> Result<Option<cpasfait_core::Due>> {
    let s = s.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    cpasfait_core::dates::parse_due(s, repo.today())
        .map(Some)
        .with_context(|| format!("bad due date {s:?} (try 2026-12-01, 2026-12-01 14:30, tomorrow, fri 9:00, +3d)"))
}

fn tag(t: &str) -> Result<String> {
    let t = t.trim().trim_start_matches('#');
    if t.is_empty() || t.contains(char::is_whitespace) {
        bail!("bad tag {t:?} (one word)");
    }
    Ok(t.to_owned())
}

fn checkbox(t: &Task) -> &'static str {
    if t.is_done() { "[x]" } else { "[ ]" }
}

/// ` · prio 2 · due … · #tag`
fn task_details(out: &mut String, t: &Task) {
    if t.priority != 0 {
        let _ = write!(out, " · prio {}", t.priority);
    }
    if let Some(d) = t.due {
        let _ = write!(out, " · due {d}");
    }
    for g in &t.tags {
        let _ = write!(out, " #{g}");
    }
}

fn nothing_if_empty(out: String, nothing: &str) -> String {
    if out.trim().is_empty() { nothing.to_owned() } else { out }
}

fn plural(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

fn duration(ms: i64) -> String {
    let m = ms / 60_000;
    format!("{}h{:02}", m / 60, m % 60)
}

fn time(ms: i64, tz: &jiff::tz::TimeZone) -> String {
    match jiff::Timestamp::from_millisecond(ms) {
        Ok(t) => t.to_zoned_datetime(tz.clone()).strftime("%Y-%m-%d %H:%M").to_string(),
        Err(_) => ms.to_string(),
    }
}
