use super::*;
use cpasfait_core::TabId;
use policy::Tools;

/// 2026-12-02 12:00 UTC.
const NOW: i64 = 1_796_212_800_000;

fn server() -> (Server, TabId) {
    let mut repo = Repo::open_in_memory().unwrap();
    repo.set_now(|| NOW);
    repo.set_user("me").unwrap();
    let tab = repo.create_tab("Work").unwrap();
    let mut s = Server::new(repo, Policy::full());
    s.set_tz(jiff::tz::TimeZone::UTC);
    (s, tab)
}

fn rpc(s: &mut Server, method: &str, params: Value) -> Value {
    let msg = json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params });
    let reply = s.handle(&msg).expect("a reply");
    assert_eq!(reply["id"], 7);
    reply
}

/// The text of a tool call, and whether it is an error.
fn call(s: &mut Server, name: &str, args: Value) -> (String, bool) {
    let r = rpc(s, "tools/call", json!({ "name": name, "arguments": args }));
    let text = r["result"]["content"][0]["text"].as_str().unwrap().to_owned();
    (text, r["result"]["isError"].as_bool().unwrap())
}

fn ok(s: &mut Server, name: &str, args: Value) -> String {
    let (text, err) = call(s, name, args);
    assert!(!err, "{name} failed: {text}");
    text
}

fn fails(s: &mut Server, name: &str, args: Value) -> String {
    let (text, err) = call(s, name, args);
    assert!(err, "{name} should fail, got: {text}");
    text
}

/// The id printed at the end of a tool's answer.
fn id_in(text: &str) -> String {
    text.rsplit("id ").next().unwrap().trim().to_owned()
}

#[test]
fn handshake() {
    let (mut s, _) = server();
    let r = rpc(&mut s, "initialize", json!({ "protocolVersion": "2025-06-18", "capabilities": {} }));
    assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(r["result"]["serverInfo"]["name"], "cpasfait");
    assert!(r["result"]["capabilities"]["tools"].is_object());
    let r = rpc(&mut s, "initialize", json!({ "protocolVersion": "1999-01-01" }));
    assert_eq!(r["result"]["protocolVersion"], PROTOCOL_VERSIONS[0]);
    assert_eq!(rpc(&mut s, "ping", json!({}))["result"], json!({}));
    assert_eq!(rpc(&mut s, "nope", json!({}))["error"]["code"], -32601);
    let r = rpc(&mut s, "tools/call", json!({ "name": "rm_rf" }));
    assert_eq!(r["error"]["code"], -32602);
    // Notifications and responses get no reply.
    assert!(s.handle(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })).is_none());
    assert!(s.handle(&json!({ "jsonrpc": "2.0", "id": 3, "result": {} })).is_none());
    let bad = s.handle_line("{not json").unwrap();
    assert!(bad.contains("-32700"), "{bad}");
    let batch = s
        .handle_line(r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","method":"x"}]"#)
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&batch).unwrap().as_array().unwrap().len(), 1);
}

/// Clients are told to let `list_*` and `get_*` run and to ask for the
/// rest: the names must keep that promise.
#[test]
fn tool_names_tell_what_only_reads() {
    let (mut s, _) = server();
    let tools = rpc(&mut s, "tools/list", json!({}))["result"]["tools"].clone();
    let tools = tools.as_array().unwrap();
    assert!(tools.len() > 4);
    for t in tools {
        let name = t["name"].as_str().unwrap();
        let reads = name.starts_with("list_") || name.starts_with("get_");
        assert_eq!(t["annotations"]["readOnlyHint"], reads, "{name}");
        assert_eq!(t["inputSchema"]["type"], "object", "{name}");
    }
    let mut policy = Policy::full();
    policy.cap(Tools::reads());
    let mut ro = Server::new(Repo::open_in_memory().unwrap(), policy);
    let tools = rpc(&mut ro, "tools/list", json!({}))["result"]["tools"].clone();
    let names: Vec<&str> = tools.as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["list_tabs", "list_todo", "list_tasks", "get_task"]);
    let r = rpc(&mut ro, "tools/call", json!({ "name": "add_task", "arguments": { "title": "x" } }));
    assert_eq!(r["error"]["code"], -32602);
}

#[test]
fn add_list_and_read_tasks() {
    let (mut s, _) = server();
    let added = ok(
        &mut s,
        "add_task",
        json!({ "title": "Write  the\nreport", "priority": 2, "due": "2026-12-04", "tags": ["#q4"], "description": "for Bob" }),
    );
    assert!(added.starts_with("added \"Write the report\" to Work"), "{added}");
    let report = id_in(&added);
    let child = id_in(&ok(&mut s, "add_task", json!({ "title": "Outline", "parent": report })));
    ok(&mut s, "add_task", json!({ "title": "Later", "tab": "wo", "priority": -1 }));

    let tree = ok(&mut s, "list_tasks", json!({}));
    let lines: Vec<&str> = tree.lines().map(|l| l.split(" · id ").next().unwrap()).collect();
    assert_eq!(
        lines[1..],
        [
            "[ ] Write the report · prio 2 · due 2026-12-04 #q4",
            "  [ ] Outline",
            "[ ] Later · prio -1",
        ],
        "{tree}"
    );
    let found = ok(&mut s, "list_tasks", json!({ "query": "BOB" }));
    assert!(found.starts_with("[ ] [Work] Write the report"), "{found}");
    assert_eq!(ok(&mut s, "list_tasks", json!({ "query": "zzz" })), "no matching task");

    let todo = ok(&mut s, "list_todo", json!({}));
    assert!(todo.starts_with("score "), "{todo}");
    let first = todo.lines().next().unwrap();
    assert!(first.contains("[Work] Write the report › Outline"), "{todo}");
    assert!(first.ends_with(&child), "{todo}");
    let one = ok(&mut s, "list_todo", json!({ "limit": 1 }));
    assert!(one.ends_with("… and 1 more (raise `limit`)\n"), "{one}");

    let tabs = ok(&mut s, "list_tabs", json!({}));
    assert!(tabs.starts_with("Work · 3 open tasks · you may use: full access · id "), "{tabs}");

    let task = ok(&mut s, "get_task", json!({ "id": report }));
    for want in [
        "title: Write the report\n",
        "status: todo\n",
        "priority: 2\n",
        "due: 2026-12-04\n",
        "tags: q4\n",
        "created by: me\n",
        "subtasks:\n  [ ] Outline",
        "description:\nfor Bob\n",
    ] {
        assert!(task.contains(want), "{want:?} not in:\n{task}");
    }
}

#[test]
fn update_tasks() {
    let (mut s, _) = server();
    let a = id_in(&ok(&mut s, "add_task", json!({ "title": "A" })));
    let b = id_in(&ok(&mut s, "add_task", json!({ "title": "B", "requires": [a] })));
    assert!(ok(&mut s, "get_task", json!({ "id": b })).contains("status: todo, waiting on a required task"));

    let r = ok(
        &mut s,
        "update_task",
        json!({ "id": a, "title": "A2", "due": "2026-12-05 9:30", "add_tags": ["x", "y"], "priority": 3 }),
    );
    assert_eq!(r, "\"A\": title, priority, due, tags changed");
    let t = ok(&mut s, "get_task", json!({ "id": a }));
    assert!(t.contains("due: 2026-12-05 09:30") && t.contains("tags: x y"), "{t}");
    assert!(t.contains("required by: B (todo)"), "{t}");

    ok(&mut s, "update_task", json!({ "id": a, "due": "none", "remove_tags": ["x"], "status": "done" }));
    let t = ok(&mut s, "get_task", json!({ "id": a }));
    assert!(!t.contains("due:") && t.contains("tags: y") && t.contains("status: done"), "{t}");
    assert!(ok(&mut s, "get_task", json!({ "id": b })).contains("status: todo\n"));
    ok(&mut s, "update_task", json!({ "id": b, "remove_requires": [a] }));
    assert!(!ok(&mut s, "get_task", json!({ "id": b })).contains("requires"));

    assert!(fails(&mut s, "update_task", json!({ "id": a, "priority": 9 })).contains("priority goes from"));
    assert!(fails(&mut s, "update_task", json!({ "id": a, "due": "someday" })).contains("bad due date"));
    assert!(fails(&mut s, "update_task", json!({ "id": a, "status": "doing" })).contains("todo or done"));
    assert!(fails(&mut s, "update_task", json!({ "id": a })).contains("nothing to change"));
    assert!(fails(&mut s, "update_task", json!({ "id": a, "colour": "red" })).contains("unknown field"));
    assert!(fails(&mut s, "update_task", json!({ "id": a, "add_requires": [a] })).contains("itself"));
    assert!(fails(&mut s, "get_task", json!({ "id": "nope" })).contains("bad task id"));
    let unknown = cpasfait_core::TaskId::new().to_string();
    assert!(fails(&mut s, "get_task", json!({ "id": unknown })).contains("no task"));
    // Nothing half-done when a requirement is refused.
    fails(&mut s, "add_task", json!({ "title": "C", "requires": ["bad"] }));
    let bad_req = unknown.clone();
    fails(&mut s, "add_task", json!({ "title": "C", "requires": [bad_req] }));
    assert!(!ok(&mut s, "list_tasks", json!({})).contains("C"));
}

#[test]
fn several_tabs_notes_moves_work_and_deletion() {
    let (mut s, _) = server();
    s.repo_mut().create_tab("Home").unwrap();
    assert!(fails(&mut s, "add_task", json!({ "title": "x" })).contains("several tabs, give `tab`"));
    let p = id_in(&ok(&mut s, "add_task", json!({ "title": "Parent", "tab": "work" })));
    let c = id_in(&ok(&mut s, "add_task", json!({ "title": "Chore", "tab": "home" })));
    assert!(fails(&mut s, "add_task", json!({ "title": "x", "tab": "home", "parent": p })).contains("another tab"));

    ok(&mut s, "add_note", json!({ "id": p, "text": "called them" }));
    assert!(ok(&mut s, "get_task", json!({ "id": p })).contains("notes (newest first):\n- 2026-12-02 12:00 · me: called them"));

    ok(&mut s, "start_work", json!({ "id": c }));
    assert!(ok(&mut s, "get_task", json!({ "id": c })).contains("being worked on by me"));
    assert_eq!(ok(&mut s, "stop_work", json!({})), "stopped working on \"Chore\"");
    assert_eq!(ok(&mut s, "stop_work", json!({})), "no work was running");

    let moved = ok(&mut s, "move_task", json!({ "id": c, "parent": p }));
    assert!(moved.starts_with("moved \"Chore\" under \"Parent\" (1 task, 1 work session)"), "{moved}");
    let c = id_in(&moved);
    assert!(ok(&mut s, "list_tasks", json!({ "tab": "work" })).contains("\n  [ ] Chore"));
    assert_eq!(ok(&mut s, "move_task", json!({ "id": c, "parent": null })), "moved \"Chore\" to the top of Work");

    ok(&mut s, "move_task", json!({ "id": c, "parent": p }));
    assert_eq!(ok(&mut s, "delete_task", json!({ "id": p })), "deleted \"Parent\" and its subtask");
    assert!(fails(&mut s, "update_task", json!({ "id": c, "title": "x" })).contains("is deleted"));
    assert!(ok(&mut s, "get_task", json!({ "id": p })).contains("deleted: yes"));
    assert_eq!(ok(&mut s, "list_todo", json!({})), "nothing to do");
}

/// Each tab allows its own tools; tabs with none are hidden.
#[test]
fn permissions_per_tab() {
    let mut repo = Repo::open_in_memory().unwrap();
    repo.set_now(|| NOW);
    let work = repo.create_tab("Work").unwrap();
    let home = repo.create_tab("Home").unwrap();
    let secret = repo.create_tab("Secret").unwrap();
    let inbox = repo.create_tab("Inbox").unwrap();
    let w = repo.add_task(work, cpasfait_core::Place::LastChildOf(None), "Report").unwrap();
    let h = repo.add_task(home, cpasfait_core::Place::LastChildOf(None), "Dishes").unwrap();
    let x = repo.add_task(secret, cpasfait_core::Place::LastChildOf(None), "Gift for Alice").unwrap();
    repo.set_blocked_by(w, x, true).unwrap();
    repo.start_work(x).unwrap();
    let config = format!(
        "databases:
  db:
    default: readonly
    tabs:
      Work: fullaccess
      Secret: none
      {inbox}: [add_task]
"
    );
    let policy = policy::select_from(&config, None).unwrap().policy;
    let mut s = Server::new(repo, policy);
    s.set_tz(jiff::tz::TimeZone::UTC);
    let (w, h, x) = (w.to_string(), h.to_string(), x.to_string());

    // All tools are offered: each is allowed somewhere.
    let tools = rpc(&mut s, "tools/list", json!({}))["result"]["tools"].as_array().unwrap().len();
    assert_eq!(tools, 11);

    let tabs = ok(&mut s, "list_tabs", json!({}));
    let tabs: Vec<&str> = tabs.lines().map(|l| l.split(" · id").next().unwrap()).collect();
    assert_eq!(
        tabs,
        [
            "Work · 1 open tasks · you may use: full access",
            "Home · 1 open tasks · you may use: read only",
        ]
    );
    let todo = ok(&mut s, "list_todo", json!({}));
    assert!(todo.contains("Dishes") && !todo.contains("Gift"), "{todo}");
    let all = ok(&mut s, "list_tasks", json!({ "query": "i" }));
    assert!(all.contains("Dishes") && !all.contains("Gift"), "{all}");

    // Hidden: as if it did not exist.
    assert_eq!(fails(&mut s, "get_task", json!({ "id": x })), format!("no task {x}"));
    assert_eq!(fails(&mut s, "list_tasks", json!({ "tab": "secret" })), "no tab \"secret\"");
    assert!(ok(&mut s, "get_task", json!({ "id": w })).contains("requires: a task you cannot see (todo)\n"));
    assert!(fails(&mut s, "update_task", json!({ "id": w, "add_requires": [x] })).contains("no task"));
    // Work runs on a hidden task: it is not the agent's to stop.
    assert!(fails(&mut s, "stop_work", json!({})).contains("may not stop it"));
    assert!(fails(&mut s, "start_work", json!({ "id": w })).contains("may not stop it"));

    // Read only.
    let e = fails(&mut s, "update_task", json!({ "id": h, "title": "x" }));
    assert_eq!(e, "update_task is not allowed in tab Home (allowed there: read only)");
    assert!(fails(&mut s, "add_task", json!({ "title": "x", "tab": "home" })).contains("add_task is not allowed in tab Home"));
    assert!(fails(&mut s, "move_task", json!({ "id": w, "parent": null, "tab": "home" })).contains("not allowed in tab Home"));
    assert!(fails(&mut s, "move_task", json!({ "id": h, "parent": w })).contains("not allowed in tab Home"));

    // Full access.
    ok(&mut s, "update_task", json!({ "id": w, "priority": 1 }));
    ok(&mut s, "add_note", json!({ "id": w, "text": "started" }));

    // Write only: tasks can be added, not read (nor is the tab listed).
    let added = ok(&mut s, "add_task", json!({ "title": "Call Bob", "tab": "inbox" }));
    let bob = id_in(&added);
    assert!(fails(&mut s, "get_task", json!({ "id": bob })).contains("get_task is not allowed in tab Inbox"));
    assert!(fails(&mut s, "add_task", json!({ "title": "x" })).contains("several tabs"));
}
