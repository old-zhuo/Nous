//! Standalone local Pi protocol fixture. No credentials and no network.
use std::{io, path::PathBuf, time::Duration};

fn reply(text: &str) {
    println!(
        r#"{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"{text}"}}]}}}}"#
    );
    println!(r#"{{"type":"agent_end"}}"#);
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("1.10.0");
        return;
    }
    let home = PathBuf::from(std::env::var_os("NOUS_HOME").unwrap());
    for line in io::stdin().lines().map_while(Result::ok) {
        if line.contains("get_available_models") {
            for _ in 0..300 {
                if !home.join("hold-catalog").exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            println!(
                r#"{{"id":"models","data":{{"models":[{{"provider":"test","id":"demo","reasoning":true}}]}}}}"#
            );
        } else if line.contains("get_state") {
            println!(r#"{{"id":"state","data":{{}}}}"#);
        } else if line.contains(r#""type":"prompt""#) {
            println!(r#"{{"type":"message_start","message":{{"role":"user"}}}}"#);
            if line.contains("close-now") {
                return;
            }
            if line.contains("follow-me") {
                reply("after");
            } else if line.contains("queued-cold") {
                reply("resumed");
            }
        } else if line.contains(r#""type":"steer""#) {
            println!(
                r#"{{"type":"response","id":"nous-steer-2","success":false,"error":"already ended"}}"#
            );
            reply("before");
        }
    }
}
