use super::*;
fn install(lab: &mut Lab, name: &str) {
    let path = lab
        .dir
        .path()
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    assert!(
        Command::new("rustc")
            .current_dir(lab.dir.path())
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/runtime.rs"
            ))
            .args(["--edition=2024", "-o"])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    lab.run(&["agent", name, "select", path.to_str().unwrap()]);
}

#[test]
fn owned_tree_stops_with_turn_or_windows_host() {
    let mut lab = Lab::new(TEMPLATE);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    fs::write(lab.dir.path().join("scenario"), "tree").unwrap();
    fs::write(
        lab.dir.path().join("tree.port"),
        listener.local_addr().unwrap().to_string(),
    )
    .unwrap();
    install(&mut lab, "pi");
    for kill_host in [false, true] {
        if kill_host && !cfg!(windows) {
            break;
        }
        let id = lab.run(&["run", "--model", "agent:pi/", "tree", "--detach"]);
        let start = Instant::now();
        let mut conn = loop {
            if let Ok((s, _)) = listener.accept() {
                break s;
            }
            assert!(
                start.elapsed() < Duration::from_secs(8),
                "missing grandchild"
            );
            thread::sleep(Duration::from_millis(15));
        };
        conn.set_nonblocking(false).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(6))).unwrap();
        if kill_host {
            lab.server.kill().unwrap();
            lab.server.wait().unwrap();
        } else {
            assert!(lab.relay(json!({"op":"stop","id":id})).error.is_empty());
        }
        assert!(
            match conn.read(&mut [0]) {
                Ok(0) => true,
                Err(e) => matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                ),
                _ => false,
            },
            "grandchild still connected (host kill = {kill_host})"
        );
        if !kill_host {
            while lab
                .snapshot(&id)
                .sessions
                .iter()
                .any(|s| s.id == id && s.state == "running")
            {
                assert!(start.elapsed() < Duration::from_secs(10));
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

#[test]
fn early_control_and_notifications_do_not_wait_for_start_reply() {
    let mut lab = Lab::new(TEMPLATE);
    fs::write(lab.dir.path().join("scenario"), "early").unwrap();
    for name in ["codex", "claude", "pi"] {
        install(&mut lab, name);
        let id = lab.run(&[
            "run",
            "--model",
            &format!("agent:{name}/"),
            "hello",
            "--detach",
        ]);
        let start = Instant::now();
        let mut answered = false;
        loop {
            let snap = lab.snapshot(&id);
            if let Some(node) = snap.live.question {
                assert!(!answered, "duplicate approval for {name}");
                let r = lab.relay(
                    json!({"op":"answer","id":id,"node":node,"answers":[{"selected":["Deny"]}]}),
                );
                assert!(r.error.is_empty(), "{}", r.error);
                answered = true;
            }
            if snap
                .sessions
                .iter()
                .any(|s| s.id == id && s.state != "running")
            {
                let output = snap
                    .entries
                    .iter()
                    .filter(|e| e.kind == "assistant")
                    .map(|e| e.text.as_str())
                    .collect::<String>();
                assert!(answered);
                assert_eq!(output, "early-late", "{name}");
                assert_eq!(lab.runs(&id)[0]["status"], "completed");
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(6),
                "{name} waiting for start reply, answered={answered}"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
#[cfg(windows)]
fn legacy_npm_codex_is_discoverable_without_displacing_the_current_layout() {
    let mut lab = Lab::new(TEMPLATE);
    lab.server.kill().unwrap();
    lab.server.wait().unwrap();
    let arch = std::env::consts::ARCH;
    let tag = if arch == "aarch64" { "arm64" } else { "x64" };
    let dir = lab.dir.path().join("npm");
    let vendor=dir.join(format!("node_modules/@openai/codex/node_modules/@openai/codex-win32-{tag}/vendor/{arch}-pc-windows-msvc"));
    let old = vendor.join("codex/codex.exe");
    let preferred = vendor.join("bin/codex.exe");
    for path in [&old, &preferred] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"fixture for source listing only").unwrap();
    }
    let mut command = Command::new(env!("CARGO_BIN_EXE_nous"));
    command.env("PATH", &dir);
    lab.server = Lab::serve_with(&lab.dir, &mut command);
    let snap = lab
        .relay(json!({"op":"sync","id":"","revision":0,"after":0}))
        .snapshot
        .unwrap();
    let info = snap.agents.iter().find(|a| a.id == "codex").unwrap();
    assert_eq!(std::path::Path::new(&info.path), preferred);
    assert!(
        info.sources
            .iter()
            .any(|s| std::path::Path::new(&s.path) == old)
    );
}

#[test]
fn discovery_publishes_fast_models_before_the_slow_probe_finishes() {
    let mut lab = Lab::new(TEMPLATE);
    for name in ["pi", "codex", "claude"] {
        install(&mut lab, name)
    }
    let root = lab.dir.path();
    let flag = root.join("delay-probe");
    fs::write(&flag, "1").unwrap();
    thread::scope(|scope| {
        let job = scope.spawn(|| lab.relay(json!({"op":"discover"})));
        let start = Instant::now();
        loop {
            let snap = lab
                .relay(json!({"op":"sync","id":"","revision":0,"after":0}))
                .snapshot
                .unwrap();
            let get = |name: &str| snap.agents.iter().find(|a| a.id == name).unwrap();
            if root.join("slow-started").exists()
                && get("pi").version == "fixture 3.1.0"
                && get("codex").version == "fixture 3.1.0"
            {
                assert_eq!(get("claude").version, "fixture 3.0.0");
                assert!(!job.is_finished());
                assert!(
                    get("pi")
                        .routes
                        .iter()
                        .any(|s| s == "agent:pi/local/fixture")
                );
                assert!(
                    get("codex").runtime.is_none(),
                    "matrix leaked into incremental sync"
                );
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(7),
                "ready agents blocked by slow probe"
            );
            thread::sleep(Duration::from_millis(20));
        }
        fs::remove_file(&flag).unwrap();
        let reply = job.join().unwrap();
        assert!(reply.error.is_empty());
        let final_list = reply.agent_catalog;
        let info = final_list
            .iter()
            .find(|a| a.id == "codex")
            .unwrap()
            .runtime
            .as_ref()
            .unwrap();
        assert!(info.installed && info.catalog_ready);
        assert_eq!(info.protocol, "ready");
        assert_eq!(info.authentication, "unknown");
        assert_eq!(
            info.capabilities["host_limits"].support,
            nous::Support::Unsupported
        );
        assert!(
            final_list
                .iter()
                .any(|a| a.id == "claude" && a.version == "fixture 3.1.0")
        );
    });
}

fn settled(lab: &Lab, id: &str) -> nous::Snapshot {
    let t = Instant::now();
    loop {
        let snap = lab.snapshot(id);
        if snap
            .sessions
            .iter()
            .any(|s| s.id == id && s.state != "running")
        {
            return snap;
        }
        assert!(t.elapsed() < Duration::from_secs(8), "turn did not settle");
        thread::sleep(Duration::from_millis(20));
    }
}
fn script(listener: &TcpListener, delta: Value) -> Value {
    listener.set_nonblocking(true).unwrap();
    let t = Instant::now();
    loop {
        if let Ok((s, _)) = listener.accept() {
            s.set_nonblocking(false).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let req = provider_request(&s);
            reply_delta(s, delta);
            return req;
        }
        assert!(
            t.elapsed() < Duration::from_secs(8),
            "expected model request"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn cell_pi_cell_handoff_scopes_failures_files_and_attachment_grants() {
    let (mut lab, listener) = ask_lab();
    install(&mut lab, "pi");
    let root = lab.dir.path();
    fs::write(root.join("scenario"), "handoff").unwrap();
    let doc = root.join("evidence.txt");
    let private = root.join("attachment.txt");
    fs::write(&doc, "original-byte-sequence").unwrap();
    fs::write(&private, "private-attachment-bytes").unwrap();
    let id = lab.run(&[
        "run",
        "--file",
        private.to_str().unwrap(),
        "goal-keep-project",
        "--detach",
    ]);
    let read = || json!({"tool_calls":[tool_call(0,"read",json!({"path":"evidence.txt"}))]});
    script(&listener, read());
    let old = script(&listener, json!({"content":"cell-ok"}));
    assert!(old.to_string().contains("original-byte-sequence"));
    let snap = settled(&lab, &id);
    let old_file = snap.entries[0].data["attachments"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let fork = snap.entries.last().unwrap().id;
    lab.run(&["shell", &id, "exit 7"]);
    let failed = settled(&lab, &id);
    assert!(failed.entries.iter().any(|e| e.kind == "error"));
    let switch = |model: &str| {
        let r = lab.relay(json!({"op":"change","id":id,"field":"model","value":model}));
        assert!(r.error.is_empty(), "{}", r.error);
    };
    switch("agent:pi/");
    lab.run(&["send", &id, "continue-in-pi"]);
    let native = settled(&lab, &id);
    assert_eq!(native.entries.last().unwrap().text, "pi-return");
    let prompt = fs::read_to_string(root.join("pi-request.json")).unwrap();
    for part in [
        "Nous handoff",
        "goal-keep-project",
        "cell-ok",
        "continue-in-pi",
        "needs_review",
        "No prior approval",
    ] {
        assert!(prompt.contains(part), "missing {part}");
    }
    assert!(!prompt.contains("private-attachment-bytes"));
    let history = lab.runs(&id);
    let report = &history.last().unwrap()["handoff"];
    assert_eq!(report["from"], "cell");
    assert_eq!(report["to"], "pi");
    assert_eq!(report["attachment_references"], 1);
    assert!(!report["needs_review"].as_array().unwrap().is_empty());
    assert!(!report["returned_tools"].as_array().unwrap().is_empty());
    assert!(!report.to_string().contains("goal-keep-project"));
    lab.run(&["send", &id, "missing-cursor"]);
    settled(&lab, &id);
    assert_eq!(
        lab.runs(&id).last().unwrap()["handoff"]["mode"],
        "missing_cursor"
    );
    fs::write(doc, "externally-updated-version").unwrap();
    switch("fixture");
    lab.run(&["send", &id, "verify-current-version"]);
    let req = script(&listener, read()).to_string();
    assert!(req.contains("pi-return") && req.contains("Nous handoff"));
    let read_request = script(
        &listener,
        json!({"tool_calls":[tool_call(0,"read_attachment",json!({"id":old_file,"limit":1}))]}),
    );
    let result = read_request["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .to_string();
    assert!(result.contains("externally-updated-version"));
    let clean = script(&listener, json!({"content":"finished"})).to_string();
    assert!(!clean.contains("private-attachment-bytes"));
    let last = settled(&lab, &id);
    assert!(last.entries.iter().any(|e| e.kind == "tool"
        && e.data["name"] == "read_attachment"
        && e.data["failed"] == true));
    let report = lab.runs(&id).pop().unwrap();
    assert_eq!(report["handoff"]["from"], "pi");
    assert_eq!(report["handoff"]["to"], "cell");
    lab.run(&["jump", &id, &fork.to_string()]);
    switch("agent:pi/");
    lab.run(&["send", &id, "fork-now"]);
    settled(&lab, &id);
    let branch = fs::read_to_string(root.join("pi-request.json")).unwrap();
    assert!(
        branch.contains("fork-now")
            && !branch.contains("pi-return")
            && !branch.contains("verify-current-version")
    );
    assert_eq!(
        lab.runs(&id).last().unwrap()["handoff"]["needs_review"],
        json!([])
    );
}

#[test]
fn approval_only_reaches_a_confirmed_codex_turn() {
    let mut lab = Lab::new(TEMPLATE);
    install(&mut lab, "codex");
    for scenario in [
        "scope-stale",
        "scope-missing",
        "scope-blocked",
        "scope-valid",
    ] {
        fs::write(lab.dir.path().join("scenario"), scenario).unwrap();
        let id = lab.run(&["run", "--model", "agent:codex/", "test", "--detach"]);
        let start = Instant::now();
        let mut answered = false;
        loop {
            let snap = lab.snapshot(&id);
            if let Some(node) = snap.live.question {
                assert!(!answered, "duplicate prompt");
                let reply=lab.relay(json!({"op":"answer","id":id,"node":node,"answers":[{"selected":["Allow once"]}]}));
                assert!(reply.error.is_empty(), "{}", reply.error);
                answered = true;
            }
            if snap
                .sessions
                .iter()
                .any(|s| s.id == id && s.state != "running")
            {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(9),
                "unresolved {scenario}"
            );
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(
            lab.dir.path().join(format!("{scenario}.granted")).exists(),
            scenario == "scope-valid",
            "wrong approval {scenario}"
        );
        if matches!(scenario, "scope-stale" | "scope-missing") {
            assert!(!answered, "invalid control reached user");
        }
        assert_eq!(lab.runs(&id)[0]["status"], "completed", "{scenario}");
    }
}

#[test]
fn native_idle_timeout_keeps_receipts_and_excludes_human_wait() {
    let mut lab = Lab::new(&format!("{TEMPLATE}\n[harness]\nnative_idle_seconds=1"));
    install(&mut lab, "pi");
    fs::write(lab.dir.path().join("scenario"), "early").unwrap();
    let id = lab.run(&["run", "--model", "agent:pi/", "ask", "--detach"]);
    let started = Instant::now();
    let node = loop {
        if let Some(n) = lab.snapshot(&id).live.question {
            break n;
        }
        assert!(started.elapsed() < Duration::from_secs(6));
        thread::sleep(Duration::from_millis(20));
    };
    thread::sleep(Duration::from_millis(1300));
    let answer =
        lab.relay(json!({"op":"answer","id":id,"node":node,"answers":[{"selected":["Deny"]}]}));
    assert!(answer.error.is_empty(), "{}", answer.error);
    settled(&lab, &id);
    assert_eq!(lab.runs(&id)[0]["status"], "completed");

    fs::write(lab.dir.path().join("scenario"), "unconfirmed-write").unwrap();
    let id = lab.run(&["run", "--model", "agent:pi/", "idle", "--detach"]);
    let snap = settled(&lab, &id);
    let run = &lab.runs(&id)[0];
    assert_eq!(run["reason"], "external_disconnected");
    assert!(
        snap.entries
            .iter()
            .any(|e| e.text.contains("native runtime idle timeout"))
    );
    let ops = run["operations"].as_object().unwrap();
    assert_eq!(ops.values().next().unwrap()["status"], "unknown");
    assert!(
        lab.relay(json!({"op":"resume","id":id}))
            .error
            .contains("review")
    );
    assert_eq!(fs::read(lab.dir.path().join("written")).unwrap(), b"x");
}

#[test]
fn native_write_cancelled_without_receipt_requires_review() {
    let mut lab = Lab::new(TEMPLATE);
    install(&mut lab, "pi");
    fs::write(lab.dir.path().join("scenario"), "unconfirmed-write").unwrap();
    let path = lab.dir.path().join("written");
    let id = lab.run(&["run", "--model", "agent:pi/", "test", "--detach"]);
    let start = Instant::now();
    while fs::read(&path).unwrap_or_default() != b"x" {
        assert!(start.elapsed() < Duration::from_secs(8));
        thread::sleep(Duration::from_millis(20));
    }
    lab.run(&["send", &id, "queued"]);
    assert!(lab.relay(json!({"op":"stop","id":id})).error.is_empty());
    let snap = settled(&lab, &id);
    assert_eq!(snap.queue.len(), 1);
    let run = &lab.runs(&id)[0];
    let op = run["operations"]
        .as_object()
        .unwrap()
        .values()
        .next()
        .unwrap();
    assert_eq!(op["status"], "unknown", "native receipt after stop");
    assert_eq!(run["reason"], "stopped_by_user");
    let key = op["id"].to_string();
    lab.server.kill().unwrap();
    lab.server.wait().unwrap();
    lab.server = Lab::serve(&lab.dir);
    assert!(
        lab.relay(json!({"op":"resume","id":id}))
            .error
            .contains("review")
    );
    assert_eq!(lab.snapshot(&id).queue.len(), 1);
    lab.run(&["review", &id, &key]);
    assert_eq!(lab.runs(&id)[0]["operations"][&key]["status"], "reviewed");
    assert_eq!(fs::read(path).unwrap(), b"x");
}
