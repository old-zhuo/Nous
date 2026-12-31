//! Standalone scripted CLI. Uses only synthetic protocol messages and loopback.
use std::{
    fs,
    io::{self, BufRead},
    process::Command,
    thread,
    time::Duration,
};
fn main() {
    let args: Vec<_> = std::env::args().collect();
    if args[1] == "--descendant" {
        let _socket = std::net::TcpStream::connect(&args[2]).unwrap();
        thread::sleep(Duration::from_secs(25));
        return;
    }
    if args[1] == "--version" {
        if std::path::Path::new("delay-probe").is_file() {
            if std::path::Path::new(&args[0]).file_stem().unwrap() == "claude" {
                fs::write("slow-started", "1").unwrap();
                for _ in 0..600 {
                    if !std::path::Path::new("delay-probe").is_file() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
            println!("fixture 3.1.0");
            return;
        }
        println!("fixture 3.0.0");
        return;
    }
    let scenario = fs::read_to_string("scenario").unwrap_or_default();
    for line in io::stdin().lock().lines().map_while(Result::ok) {
        if line.contains(r#""method":"initialize""#) {
            emit(r#"{"id":1,"result":{}}"#);
        } else if line.contains("account/read") {
            emit(r#"{"id":3,"result":{"account":null}}"#);
        } else if line.contains("model/list") {
            emit(r#"{"id":2,"result":{"data":[{"model":"demo"}]}}"#);
        } else if line.contains("thread/start") || line.contains("thread/resume") {
            emit(r#"{"id":2,"result":{"thread":{"id":"t"}}}"#);
        } else if line.contains("turn/start") && scenario.starts_with("scope-") {
            if scenario == "scope-missing" {
                emit(r#"{"id":3,"result":{"turn":{"id":"current"}}}"#);
                emit(
                    r#"{"method":"item/fileChange/requestApproval","id":4,"params":{"threadId":"t"}}"#,
                );
            } else {
                let turn = if scenario == "scope-stale" {
                    "previous"
                } else {
                    "current"
                };
                emit(&r#"{"method":"item/commandExecution/requestApproval","id":4,"params":{"threadId":"t","turnId":"TURN","command":"fixture"}}"#.replace("TURN",turn));
                if scenario == "scope-blocked" {
                    emit(
                        r#"{"method":"item/tool/requestUserInput","id":5,"params":{"threadId":"t"}}"#,
                    );
                } else {
                    emit(r#"{"id":3,"result":{"turn":{"id":"current"}}}"#);
                }
            }
        } else if scenario.starts_with("scope-") && line.contains(r#""id":4"#) {
            if line.contains(r#""decision":"accept""#) {
                fs::write(format!("{scenario}.granted"), "accepted").unwrap();
            }
            if scenario == "scope-blocked" {
                continue;
            }
            emit(
                r#"{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"current","status":"completed"}}}"#,
            );
        } else if scenario == "scope-blocked" && line.contains(r#""id":5"#) {
            assert!(line.contains(r#""error":"#));
            emit(r#"{"id":3,"result":{"turn":{"id":"current"}}}"#);
            emit(
                r#"{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"current","status":"completed"}}}"#,
            );
        } else if line.contains(r#""type":"prompt""#) && scenario == "unconfirmed-write" {
            use std::io::Write;
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open("written")
                .unwrap()
                .write_all(b"x")
                .unwrap();
            // Block until Host closes stdin. No completion receipt.
        } else if line.contains("turn/start") {
            emit(r#"{"id":2,"result":{"stale":true}}"#);
            emit(
                r#"{"method":"item/agentMessage/delta","params":{"threadId":"t","turnId":"v","itemId":"a","delta":"early-"}}"#,
            );
            emit(
                r#"{"method":"item/commandExecution/requestApproval","id":3,"params":{"threadId":"t","turnId":"v","command":"fixture"}}"#,
            );
        } else if line.contains(r#""decision":"decline""#) {
            emit(
                r#"{"method":"item/agentMessage/delta","params":{"threadId":"t","turnId":"stale","itemId":"a","delta":"stale"}}"#,
            );
            emit(
                r#"{"method":"item/agentMessage/delta","params":{"threadId":"t","turnId":"v","itemId":"a","delta":"late"}}"#,
            );
            emit(
                r#"{"method":"turn/completed","params":{"threadId":"t","turn":{"id":"v","status":"completed"}}}"#,
            );
            emit(r#"{"id":3,"result":{"turn":{"id":"v"}}}"#);
        } else if line.contains(r#""request_id":"init""#) {
            if scenario == "early" && line.contains("forwardSubagentText") {
                emit(
                    r#"{"type":"stream_event","event":{"delta":{"type":"text_delta","text":"early-"}}}"#,
                );
                emit(
                    r#"{"type":"control_request","request_id":"gate","request":{"subtype":"can_use_tool","tool_name":"Write","input":{"path":"fixture"}}}"#,
                );
            } else {
                claude_init();
            }
        } else if line.contains(r#""behavior":"deny""#) {
            claude_init();
        } else if line.contains(r#""type":"user""#) {
            emit(
                r#"{"type":"stream_event","event":{"delta":{"type":"text_delta","text":"late"}}}"#,
            );
            emit(r#"{"type":"result","is_error":false,"subtype":"success","session_id":"c"}"#);
        } else if line.contains(r#""type":"prompt""#) && scenario == "early" {
            emit(
                r#"{"type":"extension_ui_request","method":"confirm","id":"gate","title":"Test","message":"fixture"}"#,
            );
        } else if line.contains(r#""confirmed":false"#) {
            emit(
                r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"early-late"}}"#,
            );
            emit(r#"{"type":"agent_end"}"#);
        } else if line.contains("get_available_models") {
            println!(
                r#"{{"id":"models","data":{{"models":[{{"provider":"local","id":"fixture"}}]}}}}"#
            );
        } else if line.contains("get_state") && scenario == "handoff" {
            emit(r#"{"id":"state","data":{"sessionFile":"missing-native-session"}}"#);
        } else if line.contains(r#""type":"prompt""#) && scenario == "handoff" {
            fs::write("pi-request.json", &line).unwrap();
            emit(
                r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"pi-return"}}"#,
            );
            emit(r#"{"type":"agent_end"}"#);
        } else if line.contains("get_state") {
            println!(r#"{{"id":"state","data":{{}}}}"#);
        } else if line.contains(r#""type":"prompt""#) && scenario == "tree" {
            let addr = fs::read_to_string("tree.port").unwrap();
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--descendant", &addr])
                .spawn()
                .unwrap();
            let _ = child.wait();
            break;
        }
    }
}

fn emit(line: &str) {
    println!("{line}");
}
fn claude_init() {
    emit(
        r#"{"type":"control_response","response":{"request_id":"init","subtype":"success","response":{"models":[{"value":"demo"}]}}}"#,
    );
}
