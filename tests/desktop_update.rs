//! Exercise the real helper without touching the developer's profile or installation.
#![cfg(feature = "desktop")]
use std::{fs, process::Command, thread::sleep, time::Duration};

#[cfg(unix)]
#[test]
fn portable_upgrade_waits_for_exit_and_relaunches() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let stage = root.join(".nous-update-test");
    fs::create_dir(&stage)?;
    fs::copy(env!("CARGO_BIN_EXE_nous-desktop"), stage.join("apply"))?;
    let exit = fs::File::create(stage.join("exit.lock"))?;
    exit.lock()?;
    for name in ["nous", "nous-desktop"] {
        fs::write(root.join(name), b"old")?;
    }
    fs::write(stage.join("nous"), b"new")?;
    fs::write(
        stage.join("nous-desktop"),
        b"#!/bin/sh\ncat ./nous > restarted\n",
    )?;
    fs::set_permissions(
        stage.join("nous-desktop"),
        fs::Permissions::from_mode(0o755),
    )?;
    let mut hashes = String::new();
    for name in ["nous", "nous-desktop"] {
        for byte in
            ring::digest::digest(&ring::digest::SHA256, &fs::read(stage.join(name))?).as_ref()
        {
            use std::fmt::Write;
            write!(hashes, "{byte:02x}")?;
        }
    }
    let mut helper = Command::new(stage.join("apply"))
        .current_dir(root)
        .arg("--apply-update")
        .arg(hashes)
        .env("NOUS_HOME", root)
        .spawn()?;
    sleep(Duration::from_millis(300));
    assert_eq!(fs::read(root.join("nous"))?, b"old");
    fs::File::create(stage.join("commit"))?;
    drop(exit);
    assert!(helper.wait()?.success());
    for _ in 0..100 {
        if fs::read(root.join("restarted")).is_ok_and(|bytes| bytes == b"new") {
            break;
        }
        sleep(Duration::from_millis(20));
    }
    assert_eq!(fs::read(root.join("restarted"))?, b"new");
    assert!(!stage.exists());
    Ok(())
}

// Only the helper we spawned belongs to the fixture. A timeout, assertion
// or early return must not leave it running with the temp directory locked.
#[cfg(windows)]
struct TestHelper(std::process::Child);

#[cfg(windows)]
impl Drop for TestHelper {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[cfg(windows)]
fn handoff_case(dir: &std::path::Path, mode: &str) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use std::{env, time::Instant};

    let cli = dir.join("bin/nous.exe");
    let desktop = dir.join("Nous.exe");
    let stage = dir.join(format!(".nous-update-{mode}"));
    fs::create_dir(&stage)?;
    let helper = stage.join("apply.exe");
    fs::copy(env!("CARGO_BIN_EXE_nous-desktop"), &helper)?;
    let exit = fs::File::create(stage.join("exit.lock"))?;
    exit.lock()?;
    let writer = fs::File::create(dir.join("daemon.lock"))?;
    if mode == "locked" {
        writer.lock()?;
    }
    let mut hashes = String::new();
    let files = if matches!(mode, "setup" | "early-exit") {
        // A real executable that rejects the Inno arguments with a nonzero code.
        let setup = stage.join("nous-windows-x64-setup.exe");
        fs::copy(
            std::path::PathBuf::from(env::var_os("SystemRoot").unwrap()).join("System32/where.exe"),
            &setup,
        )?;
        vec![setup]
    } else {
        let new = stage.join("nous-desktop.exe");
        if mode == "rollback" {
            fs::write(&new, b"invalid executable")?;
        } else {
            fs::copy(&desktop, &new)?;
        }
        let payload = stage.join("nous.exe");
        fs::write(&payload, "new")?;
        vec![payload, new]
    };
    for path in files {
        for byte in ring::digest::digest(&ring::digest::SHA256, &fs::read(path)?).as_ref() {
            use std::fmt::Write;
            write!(hashes, "{byte:02x}")?;
        }
    }

    let mut helper = TestHelper(
        Command::new(helper)
            .arg("--apply-update")
            .arg(hashes)
            .arg("--no-dialog")
            .env("NOUS_HOME", dir)
            .env("NOUS_TEST_RESTART", mode)
            .current_dir(dir)
            .spawn()?,
    );
    let started = Instant::now();
    let pause = |phase: &str| -> anyhow::Result<()> {
        ensure!(
            started.elapsed() < Duration::from_secs(20),
            "timeout during {phase}"
        );
        sleep(Duration::from_millis(50));
        Ok(())
    };
    while !stage.join("reserved").exists() && helper.0.try_wait()?.is_none() {
        pause("reservation")?;
    }
    ensure!(fs::read(&cli)? == b"old", "CLI changed before commit");
    if mode == "locked" {
        ensure!(!stage.join("reserved").exists(), "acquired a busy Host");
        writer.unlock()?;
    } else {
        ensure!(
            stage.join("reserved").is_file(),
            "helper exited before reservation"
        );
        ensure!(
            matches!(writer.try_lock(), Err(fs::TryLockError::WouldBlock)),
            "helper did not hold daemon.lock"
        );
    }
    if mode == "abandon" {
        // Exercise the same guard as a test failure while the helper waits.
        drop(helper);
        drop(exit);
    } else {
        if !matches!(mode, "locked" | "cancel") {
            fs::File::create_new(stage.join("commit"))?;
        }
        drop(exit);
        let status = loop {
            if let Some(status) = helper.0.try_wait()? {
                break status;
            }
            pause("helper exit")?;
        };
        let failed = matches!(mode, "locked" | "cancel" | "early-exit");
        ensure!(
            status.code() == Some(i32::from(failed)),
            "unexpected helper {status}"
        );
        let text = fs::read_to_string(dir.join("update.log"))?;
        let pid = format!(" pid={} ", helper.0.id());
        let recorded = |event: &str| {
            text.lines()
                .any(|line| line.contains(&pid) && line.contains(event))
        };
        if matches!(mode, "setup" | "early-exit") {
            ensure!(
                recorded("setup.exit ") && recorded("install.failed") && recorded("restart.spawn "),
                "expected failed Setup and a restart attempt"
            );
        }
        if mode == "early-exit" {
            ensure!(recorded("restart.exit 42"), "missing mock exit status");
            ensure!(recorded("helper.no_dialog"), "modal path used in test");
        }
        if mode == "locked" {
            ensure!(recorded("lock.failed_ms"), "missing lock timeout");
        }
        let marker = dir.join("restarted");
        if failed {
            ensure!(!marker.exists(), "unexpected successful restart");
        } else {
            while !marker.exists() || fs::File::options().write(true).open(&desktop).is_err() {
                pause("restart acknowledgement or image release")?;
            }
            ensure!(
                fs::read(&marker)?.is_empty() == (mode == "retry"),
                "wrong restart error state"
            );
            fs::remove_file(marker)?;
        }
    }

    writer.try_lock().context("daemon.lock was not released")?;
    match fs::File::open(stage.join("exit.lock")) {
        Ok(lock) => lock.try_lock().context("exit.lock was not released")?,
        // A successful update may already have removed the staged files.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    ensure!(
        fs::read(cli)? == if mode == "retry" { b"new" } else { b"old" },
        "wrong CLI after handoff"
    );
    eprintln!(
        "handoff {mode} ok elapsed_ms={}",
        started.elapsed().as_millis()
    );
    Ok(())
}

// Windows may keep an image or directory open briefly after process exit.
// Only retry deletion of this fixture, never change the handoff deadlines.
#[cfg(windows)]
fn cleanup_fixture(tmp: tempfile::TempDir) -> anyhow::Result<()> {
    use std::time::Instant;

    let path = tmp.keep();
    let started = Instant::now();
    let mut retries = 0;
    loop {
        match fs::remove_dir_all(&path) {
            Ok(()) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.try_exists()? => break,
            Err(e)
                if matches!(e.raw_os_error(), Some(5 | 32 | 33 | 145))
                    && started.elapsed() < Duration::from_secs(5) =>
            {
                retries += 1;
                sleep(Duration::from_millis(100));
            }
            Err(e) => anyhow::bail!("fixture cleanup failed after {retries} retries: {e}"),
        }
    }
    if retries > 0 {
        eprintln!("fixture cleanup recovered after {retries} retries");
    }
    Ok(())
}

// Reuse this test executable as a tiny Desktop. The helper is the actual GUI binary.
#[cfg(windows)]
#[test]
fn windows_update_handoff() -> anyhow::Result<()> {
    use std::env;
    if env::current_exe()?.ends_with("Nous.exe") {
        let mode = env::var("NOUS_TEST_RESTART")?;
        assert_eq!(env::var("NOUS_UPDATE_RESTART")?, "1");
        if mode == "early-exit" {
            std::process::exit(42);
        }
        fs::write(
            "restarted",
            env::var("NOUS_UPDATE_ERROR").unwrap_or_default(),
        )?;
        return Ok(());
    }
    let tmp = tempfile::tempdir()?;
    let outcome = run_handoff_cases(tmp.path());
    if let Err(cleanup) = cleanup_fixture(tmp) {
        return match outcome {
            Ok(()) => Err(cleanup),
            Err(error) => Err(error.context(cleanup)),
        };
    }
    outcome
}

#[cfg(windows)]
fn run_handoff_cases(dir: &std::path::Path) -> anyhow::Result<()> {
    use anyhow::{Context, ensure};

    fs::create_dir(dir.join("bin"))?;
    fs::write(dir.join("bin/nous.exe"), b"old")?;
    fs::copy(std::env::current_exe()?, dir.join("Nous.exe"))?;
    let log = dir.join("update.log");
    fs::write(&log, vec![b'x'; 140 * 1024])?;
    for mode in [
        "locked",
        "abandon",
        "cancel",
        "setup",
        "early-exit",
        "rollback",
        "retry",
    ] {
        handoff_case(dir, mode).with_context(|| {
            // Preserve only bounded, structured events before the fixture disappears.
            let text = fs::read_to_string(&log).unwrap_or_default();
            let mut tail: Vec<_> = text
                .lines()
                .rev()
                .filter(|s| s.len() < 200 && s.contains(" pid="))
                .take(20)
                .collect();
            tail.reverse();
            format!("handoff {mode} failed\n{}", tail.join("\n"))
        })?;
    }
    let text = fs::read_to_string(log)?;
    ensure!(
        text.len() < 128 * 1024 && !text.contains(&*dir.to_string_lossy()),
        "unexpected update log content"
    );
    ensure!(text.contains("portable.restored"), "missing rollback event");
    ensure!(!text.contains("helper.dialog"), "unexpected modal UI");
    Ok(())
}

// Modified for Nous.
