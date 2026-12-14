use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use tempfile::NamedTempFile;

fn write_script(script: &Value) -> NamedTempFile {
    let mut file = NamedTempFile::new().expect("create temp script");
    serde_json::to_writer(&mut file, script).expect("write temp script");
    file.flush().expect("flush temp script");
    file
}

fn spawn_fake_imsg(script_path: &Path) -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_tapback-fake-imsg"))
        .arg("rpc")
        .env("TAPBACK_FAKE_IMSG_SCRIPT", script_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tapback-fake-imsg")
}

fn scripted_fixture() -> Value {
    json!({
        "replies": {
            "status": {
                "version": "0.21.2",
                "methods": ["status", "chats.list", "messages.history", "watch.subscribe", "send"],
                "database": {"ready": true},
                "contacts": {"available": true}
            },
            "chats.list": {
                "chats": [
                    {
                        "id": 1,
                        "guid": "iMessage;-;+15555550101",
                        "identifier": "+15555550101",
                        "is_group": false,
                        "participants": ["+15555550101"]
                    }
                ]
            },
            "watch.subscribe": {
                "subscription": 1
            }
        },
        "once": {
            "messages.history": [
                {"result": {"messages": [{"id": 200, "text": "Newer page"}]}},
                {"result": {"messages": [{"id": 100, "text": "Older page"}]}}
            ],
            "send": [
                {
                    "error": {
                        "code": -32001,
                        "message": "Send failed",
                        "data": {"retry_safe": true, "disposition": "not_started"}
                    }
                },
                {
                    "result": {"ok": true, "id": 900, "guid": "MSG-0900"},
                    "notify": [
                        {
                            "jsonrpc": "2.0",
                            "method": "message",
                            "params": {
                                "subscription": 1,
                                "message": {
                                    "id": 900,
                                    "chat_id": 1,
                                    "guid": "MSG-0900",
                                    "sender": "+15555550100",
                                    "is_from_me": true,
                                    "text": "$LAST_TEXT",
                                    "tags": ["echo:$LAST_TEXT"],
                                    "created_at": "2026-12-09T13:00:00.000Z"
                                }
                            }
                        }
                    ]
                }
            ]
        },
        "notify": {
            "watch.subscribe": [
                {
                    "jsonrpc": "2.0",
                    "method": "message",
                    "params": {
                        "subscription": 1,
                        "message": {
                            "id": 301,
                            "chat_id": 1,
                            "guid": "MSG-0201",
                            "sender": "+15555550101",
                            "is_from_me": false,
                            "text": "Incoming message",
                            "created_at": "2026-12-09T13:00:00.000Z"
                        }
                    }
                }
            ]
        }
    })
}

#[test]
fn fake_imsg_serves_scripted_replies_errors_and_notifications() {
    let file = write_script(&scripted_fixture());
    let mut child = spawn_fake_imsg(file.path());
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);

    let requests = [
        r#"{"jsonrpc":"2.0","id":1,"method":"status"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"chats.list"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"watch.subscribe","params":{"attachments":true}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"messages.history","params":{"chat_id":1}}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"messages.history","params":{"chat_id":1,"before":200}}"#,
        r#"{"jsonrpc":"2.0","id":6,"method":"send","params":{"chat_id":1,"text":"First attempt"}}"#,
        r#"{"jsonrpc":"2.0","id":7,"method":"send","params":{"chat_id":1,"text":"Dynamic hello"}}"#,
        r#"{"jsonrpc":"2.0","id":8,"method":"unknown.method"}"#,
        "{not valid json",
        r#"{"jsonrpc":"2.0","id":9,"method":"status"}"#,
    ];
    for req in requests {
        writeln!(stdin, "{req}").expect("write request");
    }
    stdin.flush().expect("flush stdin");
    drop(stdin);

    let lines: Vec<Value> = (&mut reader)
        .lines()
        .map(|l| serde_json::from_str(&l.expect("read line")).expect("valid json line"))
        .collect();

    let status = child.wait().expect("wait child");
    assert_eq!(status.code(), Some(0));

    assert_eq!(lines.len(), 11, "unexpected output lines: {lines:#?}");
    assert_eq!(lines[0]["id"], json!(1));
    assert_eq!(lines[0]["result"]["version"], json!("0.21.2"));

    assert_eq!(lines[1]["id"], json!(2));
    assert_eq!(
        lines[1]["result"]["chats"][0]["identifier"],
        json!("+15555550101")
    );

    // watch.subscribe response precedes its scripted notification
    assert_eq!(lines[2]["id"], json!(3));
    assert_eq!(lines[2]["result"]["subscription"], json!(1));
    assert!(lines[3].get("id").is_none());
    assert_eq!(lines[3]["method"], json!("message"));
    assert_eq!(lines[3]["params"]["message"]["id"], json!(301));

    // messages.history pagination via once queue
    assert_eq!(lines[4]["id"], json!(4));
    assert_eq!(lines[4]["result"]["messages"][0]["id"], json!(200));
    assert_eq!(lines[5]["id"], json!(5));
    assert_eq!(lines[5]["result"]["messages"][0]["id"], json!(100));

    // first send errors with -32001 and emits no notification
    assert_eq!(lines[6]["id"], json!(6));
    assert_eq!(lines[6]["error"]["code"], json!(-32001));
    assert_eq!(lines[6]["error"]["message"], json!("Send failed"));
    assert_eq!(lines[6]["error"]["data"]["retry_safe"], json!(true));

    // second send succeeds and emits notification with $LAST_TEXT substituted
    assert_eq!(lines[7]["id"], json!(7));
    assert_eq!(lines[7]["result"]["ok"], json!(true));
    assert!(lines[8].get("id").is_none());
    assert_eq!(lines[8]["method"], json!("message"));
    assert_eq!(
        lines[8]["params"]["message"]["text"],
        json!("Dynamic hello")
    );
    assert_eq!(
        lines[8]["params"]["message"]["tags"][0],
        json!("echo:Dynamic hello")
    );

    // unknown method returns JSON-RPC -32601
    assert_eq!(lines[9]["id"], json!(8));
    assert_eq!(lines[9]["error"]["code"], json!(-32601));
    assert_eq!(lines[9]["error"]["message"], json!("Method not found"));

    // invalid JSON line was skipped and id 9 still answered
    assert_eq!(lines[10]["id"], json!(9));
    assert_eq!(lines[10]["result"]["version"], json!("0.21.2"));
}

#[test]
fn fake_imsg_handles_exit_after_and_stderr() {
    let script = json!({
        "replies": {
            "status": {"version": "0.21.2"}
        },
        "stderr": ["starting fake imsg", "connection ready"],
        "exit_after": {"requests": 2, "code": 42}
    });
    let file = write_script(&script);
    let mut child = spawn_fake_imsg(file.path());
    let mut stdin = child.stdin.take().expect("stdin");

    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":1,"method":"status"}}"#).expect("req 1");
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":2,"method":"status"}}"#).expect("req 2");
    writeln!(stdin, r#"{{"jsonrpc":"2.0","id":3,"method":"status"}}"#).ok();
    stdin.flush().ok();

    let output = child.wait_with_output().expect("wait output");
    assert_eq!(output.status.code(), Some(42));
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "starting fake imsg\nconnection ready\n"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let replies: Vec<Value> = stdout
        .lines()
        .map(|l| serde_json::from_str(l).expect("valid json"))
        .collect();
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["id"], json!(1));
    assert_eq!(replies[1]["id"], json!(2));
}

#[test]
fn fake_imsg_handles_zero_exit_after_and_invalid_inputs() {
    // exit_after with requests: 0 exits immediately after stderr
    let script = json!({
        "stderr": ["immediate exit"],
        "exit_after": {"requests": 0, "code": 7}
    });
    let file = write_script(&script);
    let output = Command::new(env!("CARGO_BIN_EXE_tapback-fake-imsg"))
        .arg("rpc")
        .env("TAPBACK_FAKE_IMSG_SCRIPT", file.path())
        .output()
        .expect("run zero exit_after");
    assert_eq!(output.status.code(), Some(7));
    assert_eq!(String::from_utf8_lossy(&output.stderr), "immediate exit\n");

    // missing `rpc` arg
    let missing_arg = Command::new(env!("CARGO_BIN_EXE_tapback-fake-imsg"))
        .env("TAPBACK_FAKE_IMSG_SCRIPT", file.path())
        .output()
        .expect("run without rpc arg");
    assert!(!missing_arg.status.success());

    // missing env var
    let missing_env = Command::new(env!("CARGO_BIN_EXE_tapback-fake-imsg"))
        .arg("rpc")
        .env_remove("TAPBACK_FAKE_IMSG_SCRIPT")
        .output()
        .expect("run without env");
    assert!(!missing_env.status.success());

    // missing file
    let missing_file = Command::new(env!("CARGO_BIN_EXE_tapback-fake-imsg"))
        .arg("rpc")
        .env(
            "TAPBACK_FAKE_IMSG_SCRIPT",
            "/nonexistent/fake-imsg-script.json",
        )
        .output()
        .expect("run with missing file");
    assert!(!missing_file.status.success());

    // invalid JSON script
    let mut bad_file = NamedTempFile::new().expect("create bad temp");
    bad_file
        .write_all(b"{invalid json")
        .expect("write bad json");
    let bad_json = Command::new(env!("CARGO_BIN_EXE_tapback-fake-imsg"))
        .arg("rpc")
        .env("TAPBACK_FAKE_IMSG_SCRIPT", bad_file.path())
        .output()
        .expect("run with bad json");
    assert!(!bad_json.status.success());
}
