//! Test-only ssh process. The downstream relay and both daemons are real.
//! No sockets outside the disposable profiles and no external ssh client.
use std::{
    env, fs,
    io::{self, BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command, Stdio},
};

fn main() -> io::Result<()> {
    let root = PathBuf::from(env::var_os("NOUS_TEST_RELAY").unwrap());
    assert!(env::args().any(|s| s == "nous-fixture.invalid"));
    let mut child = Command::new(env::var_os("NOUS_TEST_EXE").unwrap())
        .arg("connect")
        .env("NOUS_HOME", env::var_os("NOUS_TEST_DEST").unwrap())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut tx = child.stdin.take().unwrap();
    let mut rx = BufReader::new(child.stdout.take().unwrap());
    let result = (|| -> io::Result<()> {
        for line in io::stdin().lock().lines() {
            let line = line?;
            let send = line.contains(r#""name":"send_message""#);
            let status = line.contains(r#""name":"status""#);
            if status && root.join("offline").exists() {
                fs::write(root.join("queried"), b"")?;
                break;
            }
            writeln!(tx, "{line}")?;
            tx.flush()?;
            let mut reply = String::new();
            if rx.read_line(&mut reply)? == 0 {
                break;
            }
            if send {
                let mut log = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(root.join("sent"))?;
                writeln!(log, "{line}")?;
                fs::write(root.join("accepted"), reply)?;
                break; // Only lose the acknowledgement after the far daemon has answered.
            }
            if status && root.join("mismatch").exists() {
                let key = fs::read_to_string(root.join("key"))?;
                reply = reply.replace(&key, "unrelated-key");
                fs::write(root.join("injected"), b"")?;
            }
            io::stdout().write_all(reply.as_bytes())?;
            io::stdout().flush()?;
        }
        Ok(())
    })();
    drop(tx);
    let _ = child.kill();
    child.wait()?;
    result
}
