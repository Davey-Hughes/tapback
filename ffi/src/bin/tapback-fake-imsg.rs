//! Scripted JSON-RPC 2.0 `imsg` test binary for integration and GUI tests.
//!
//! Reads a JSON script from `TAPBACK_FAKE_IMSG_SCRIPT`, answers line-delimited JSON-RPC
//! requests on stdin/stdout, and never spawns ssh or touches a real Messages database.

use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::process;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// JSON-RPC 2.0 error payload matching `tapback-core`'s `RpcError` wire schema.
#[derive(Deserialize, Serialize)]
struct RpcError {
    code: i64,
    message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data: Option<Value>,
}

/// One queued entry under `once.<method>`, consumed FIFO before falling back to `replies`.
#[derive(Deserialize)]
#[serde(untagged)]
enum OnceEntry {
    Result(OnceResult),
    Error(OnceError),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OnceResult {
    result: Value,
    #[serde(default)]
    notify: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OnceError {
    error: RpcError,
    #[serde(default)]
    notify: Vec<Value>,
}

/// Early-exit trigger after `requests` processed requests.
#[derive(Deserialize)]
struct ExitAfter {
    requests: usize,
    code: i32,
}

/// Top-level script loaded from `TAPBACK_FAKE_IMSG_SCRIPT`.
#[derive(Default, Deserialize)]
struct Script {
    #[serde(default)]
    replies: HashMap<String, Value>,
    #[serde(default)]
    once: HashMap<String, VecDeque<OnceEntry>>,
    #[serde(default)]
    notify: HashMap<String, Vec<Value>>,
    #[serde(default)]
    exit_after: Option<ExitAfter>,
    #[serde(default)]
    stderr: Vec<String>,
}

impl Script {
    fn handle(&mut self, request: &Value) -> (Value, Vec<Value>) {
        let method = request["method"].as_str().unwrap_or_default();
        let id = request.get("id").cloned().unwrap_or(Value::Null);

        if let Some(entry) = self.once.get_mut(method).and_then(VecDeque::pop_front) {
            return match entry {
                OnceEntry::Result(OnceResult { result, mut notify }) => {
                    // Top-level `notify` runs only on successful replies so a preceding error does
                    // not consume a notification intended for the retry.
                    notify.extend(self.notify.remove(method).unwrap_or_default());
                    (
                        json!({"jsonrpc": "2.0", "id": id, "result": result}),
                        notify,
                    )
                }
                OnceEntry::Error(OnceError { error, notify }) => {
                    (json!({"jsonrpc": "2.0", "id": id, "error": error}), notify)
                }
            };
        }

        if let Some(result) = self.replies.get(method) {
            let notifications = self.notify.remove(method).unwrap_or_default();
            return (
                json!({"jsonrpc": "2.0", "id": id, "result": result}),
                notifications,
            );
        }

        (
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "Method not found"},
            }),
            Vec::new(),
        )
    }
}

/// Recursively replaces `$LAST_TEXT` placeholders inside scripted notifications.
fn substitute_last_text(value: &mut Value, last_text: &str) {
    match value {
        Value::String(text) => {
            if text.contains("$LAST_TEXT") {
                *text = text.replace("$LAST_TEXT", last_text);
            }
        }
        Value::Array(items) => {
            for item in items {
                substitute_last_text(item, last_text);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                substitute_last_text(item, last_text);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn write_line(out: &mut impl Write, value: &Value) -> io::Result<()> {
    writeln!(out, "{value}")?;
    out.flush()
}

fn run() -> Result<i32, String> {
    let mut args = std::env::args_os();
    let _program = args.next();
    if args.next().as_deref() != Some(OsStr::new("rpc")) || args.next().is_some() {
        return Err("usage: tapback-fake-imsg rpc".to_owned());
    }

    let script_path = std::env::var_os("TAPBACK_FAKE_IMSG_SCRIPT")
        .ok_or_else(|| "TAPBACK_FAKE_IMSG_SCRIPT is not set".to_owned())?;
    let raw = std::fs::read_to_string(&script_path)
        .map_err(|e| format!("failed to read {}: {e}", Path::new(&script_path).display()))?;
    let mut script: Script =
        serde_json::from_str(&raw).map_err(|e| format!("failed to parse script: {e}"))?;

    let mut stderr = io::stderr().lock();
    for line in &script.stderr {
        let _ = writeln!(stderr, "{line}");
    }
    let _ = stderr.flush();

    if let Some(exit) = &script.exit_after
        && exit.requests == 0
    {
        return Ok(exit.code);
    }

    let stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let mut request_count = 0usize;
    let mut last_text: Option<String> = None;

    for line in stdin.lines() {
        let Ok(line) = line else { break };
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(text) = request
            .get("params")
            .and_then(|params| params.get("text"))
            .and_then(Value::as_str)
        {
            last_text = Some(text.to_owned());
        }
        request_count += 1;

        let (response, notifications) = script.handle(&request);
        if write_line(&mut stdout, &response).is_err() {
            break;
        }
        for mut note in notifications {
            if let Some(text) = last_text.as_deref() {
                substitute_last_text(&mut note, text);
            }
            if write_line(&mut stdout, &note).is_err() {
                return Ok(0);
            }
        }

        if let Some(exit) = &script.exit_after
            && request_count >= exit.requests
        {
            return Ok(exit.code);
        }
    }

    Ok(0)
}

fn main() {
    match run() {
        Ok(0) => {}
        Ok(code) => process::exit(code),
        Err(err) => {
            eprintln!("tapback-fake-imsg: {err}");
            process::exit(1);
        }
    }
}
