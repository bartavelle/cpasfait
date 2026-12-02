//! A Model Context Protocol server over stdio: lets an AI agent read and
//! change the todo list (see the README for the client setup).
//!
//! Messages are newline-delimited JSON-RPC 2.0. Only the tools part of the
//! protocol is implemented: `initialize`, `ping`, `tools/list`, `tools/call`.
//! Tools that only read are named `list_*` and `get_*`, so that a client can
//! let them run and ask the user before anything else (opencode:
//! `permissions`, Claude Code: `permissions.allow`); see the README.
//!
//! A configuration file ([`policy`]) says, per database, which tools the
//! agent may use in which tab.

pub mod policy;
mod tools;

use cpasfait_core::Repo;
use policy::Policy;
use serde_json::{Value, json};

/// Protocol versions this server speaks, newest first.
const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "\
cpasfait is the user's todo list. Tasks are grouped in tabs (e.g. work, home) and \
nested (subtasks). Each task has a title, a status (todo or done), a priority from \
-3 to 3, an optional due date, tags, a description, dated notes (progress updates) \
and a work log (time spent). A task can require other tasks (it is blocked until \
they are done). Tasks are ranked by score: priority, nearness of the due date, and \
the scores of the tasks waiting on it.\n\
Use list_todo to know what to do next, list_tasks to see or search the tree, \
get_task for everything about one task. Tasks are referred to by id (a UUID shown \
by the list tools). Changes may need the user's approval: make each change \
deliberate, and prefer one update_task call over several.";

pub struct Server {
    repo: Repo,
    policy: Policy,
    tz: jiff::tz::TimeZone,
}

impl Server {
    /// `policy`: what the agent may do, tab by tab. The repo may be opened
    /// read-only when the policy only allows reading.
    pub fn new(repo: Repo, policy: Policy) -> Server {
        Server {
            repo,
            policy,
            tz: jiff::tz::TimeZone::system(),
        }
    }

    /// Replace the time zone used to show and read times (tests).
    pub fn set_tz(&mut self, tz: jiff::tz::TimeZone) {
        self.tz = tz;
    }

    pub fn repo_mut(&mut self) -> &mut Repo {
        &mut self.repo
    }

    /// Handle one line from the client; returns the line to send back, if any.
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        let reply = match serde_json::from_str::<Value>(line) {
            Ok(Value::Array(batch)) => {
                let replies: Vec<Value> = batch.iter().filter_map(|m| self.handle(m)).collect();
                (!replies.is_empty()).then_some(Value::Array(replies))
            }
            Ok(msg) => self.handle(&msg),
            Err(e) => Some(error(Value::Null, -32700, &format!("parse error: {e}"))),
        };
        reply.map(|r| r.to_string())
    }

    /// Handle one JSON-RPC message. Notifications and responses get no reply.
    pub fn handle(&mut self, msg: &Value) -> Option<Value> {
        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").cloned();
        let (Some(method), Some(id)) = (method, id) else {
            if method.is_none() && msg.get("id").is_none() {
                return Some(error(Value::Null, -32600, "invalid request"));
            }
            return None;
        };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let result = match method {
            "initialize" => Ok(self.initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools::list(&self.policy) })),
            "tools/call" => self.call(&params),
            other => Err((-32601, format!("unknown method {other}"))),
        };
        Some(match result {
            Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
            Err((code, message)) => error(id, code, &message),
        })
    }

    fn initialize(&self, params: &Value) -> Value {
        let asked = params.get("protocolVersion").and_then(Value::as_str);
        let version = asked
            .filter(|v| PROTOCOL_VERSIONS.contains(v))
            .unwrap_or(PROTOCOL_VERSIONS[0]);
        json!({
            "protocolVersion": version,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": {
                "name": "cpasfait",
                "title": "cpasfait todo list",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "instructions": INSTRUCTIONS,
        })
    }

    fn call(&mut self, params: &Value) -> Result<Value, (i64, String)> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or((-32602, "missing tool name".to_owned()))?;
        if !tools::exists(name, &self.policy) {
            return Err((-32602, format!("unknown tool {name}")));
        }
        let args = match params.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(a) => a.clone(),
        };
        // Tool failures are results, so that the agent sees them and can fix its call.
        let (text, is_error) = match tools::call(self, name, args) {
            Ok(text) => (text, false),
            Err(e) => (format!("{e:#}"), true),
        };
        Ok(json!({
            "content": [{ "type": "text", "text": text }],
            "isError": is_error,
        }))
    }
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

#[cfg(test)]
mod tests;
