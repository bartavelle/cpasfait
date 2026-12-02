//! The real binary over stdio, next to another connection (the TUI) on the
//! same database.

use cpasfait_core::Repo;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

/// The server, never reading the user's own configuration.
fn mcp(dir: &std::path::Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_cpasfait-mcp"));
    c.env("CPASFAIT_CONFIG", dir.join("config.toml"));
    c
}

#[test]
fn session_over_stdio() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("cpasfait.db");
    let mut tui = Repo::open(&db).unwrap();
    tui.create_tab("inbox").unwrap();
    let version = tui.data_version().unwrap();
    std::fs::write(
        dir.path().join("mcp.yaml"),
        format!("databases:\n  main:\n    path: {:?}\n    default: fullaccess\n", db),
    )
    .unwrap();

    let mut child = mcp(dir.path())
        .arg("--db")
        .arg(&db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut send = move |msg: Value| {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    };
    let mut recv = || {
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };

    send(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                           "clientInfo": {"name": "test", "version": "0"}}}));
    assert_eq!(recv()["result"]["protocolVersion"], "2025-06-18");
    send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "add_task", "arguments": {"title": "Buy milk"}}}));
    let r = recv();
    assert_eq!(r["id"], 2, "{r}");
    assert_eq!(r["result"]["isError"], false, "{r}");

    // The TUI sees the change.
    assert_ne!(tui.data_version().unwrap(), version);
    let tab = tui.tabs().unwrap()[0].id;
    let titles: Vec<String> = tui.tasks(tab).unwrap().into_iter().map(|t| t.title).collect();
    assert_eq!(titles, ["Buy milk"]);

    drop(send);
    assert!(child.wait().unwrap().success());

    // Read-only: no write tools, and the database is not written.
    let out = mcp(dir.path())
        .arg("--db")
        .arg(&db)
        .arg("--read-only")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .and_then(|mut c| {
            let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                             "params": {"name": "list_todo", "arguments": {}}});
            writeln!(c.stdin.take().unwrap(), "{msg}")?;
            c.wait_with_output()
        })
        .unwrap();
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    let text = r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("[inbox] Buy milk"), "{text}");
}

#[test]
fn configuration_file() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("perso.db");
    let mut repo = Repo::open(&db).unwrap();
    repo.create_tab("work").unwrap();
    repo.create_tab("home").unwrap();
    drop(repo);
    // The default place: mcp.yaml next to config.toml.
    std::fs::write(
        dir.path().join("mcp.yaml"),
        format!(
            "databases:\n  perso:\n    path: {}\n    default: none\n    tabs:\n      work: fullaccess\n      typo: readonly\n",
            db.display()
        ),
    )
    .unwrap();
    let out = mcp(dir.path()).args(["--db", "perso", "--check"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!("database: {}\ntab work: full access\ntab home: nothing\n", db.display())
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("no tab \"typo\""));

    let out = mcp(dir.path()).args(["--db", "other"]).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no database \"other\" (databases: perso)"));

    // --read-only caps it.
    let out = mcp(dir.path()).args(["--read-only", "--check"]).output().unwrap();
    assert!(String::from_utf8(out.stdout).unwrap().contains("tab work: read only\n"));
}

#[test]
fn configuration_is_required_and_init_writes_one() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("perso.db");
    let mut repo = Repo::open(&db).unwrap();
    repo.create_tab("work").unwrap();
    repo.create_tab("home").unwrap();
    drop(repo);
    let stderr = |o: &std::process::Output| String::from_utf8_lossy(&o.stderr).into_owned();

    let out = mcp(dir.path()).args(["--check"]).output().unwrap();
    assert!(!out.status.success());
    assert!(stderr(&out).contains("no configuration file") && stderr(&out).contains("--init"), "{}", stderr(&out));

    let out = mcp(dir.path()).arg("--init").arg(&db).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("tab work: read only\ntab home: read only\n"), "{stdout}");
    let config = std::fs::read_to_string(dir.path().join("mcp.yaml")).unwrap();
    assert!(config.contains("\"work\": readonly"), "{config}");

    let out = mcp(dir.path()).args(["--check"]).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.ends_with("tab work: read only\ntab home: read only\n"), "{stdout}");

    // Never overwritten: the entry is printed instead.
    std::fs::write(dir.path().join("mcp.yaml"), "# mine\n").unwrap();
    let out = mcp(dir.path()).arg("--init").arg(&db).output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8(out.stdout).unwrap().contains("    default: readonly\n"));
    assert_eq!(std::fs::read_to_string(dir.path().join("mcp.yaml")).unwrap(), "# mine\n");
    assert!(mcp(dir.path()).arg("--init").arg(dir.path().join("nope.db")).output().unwrap().status.code() != Some(0));
}
