use super::*;

pub(super) fn shell(lab: &Lab, id: &str, command: &str) -> i64 {
    lab.run(&["shell", id, command]);
    let start = Instant::now();
    loop {
        let snap = lab.snapshot(id);
        let session = snap.sessions.iter().find(|s| s.id == id).unwrap();
        if session.state != "running" && session.queued == 0 {
            let e = snap.entries.last().unwrap();
            assert!(e.data["shell_exit"].is_number(), "{e:?}");
            return e.id;
        }
        assert!(start.elapsed() < Duration::from_secs(8));
        thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn verification_requires_operator_output_and_wakes_on_pass_once() {
    let (mut lab, listener) = ask_lab();
    let dev = lab.run(&["new"]);
    fs::write(lab.dir.path().join("result.txt"), "v1").unwrap();
    let before = shell(&lab, &dev, "exit 0");
    let home = lab.run(&["run", "--personal", "--detach", "verify"]);
    personal_step(&listener, |_| {
        json!({"tool_calls":[tool_call(0,"send_message",json!({
            "session":dev,"key":"verify","message":"deliver","wake":"verified","acceptance":"tests pass","artifacts":["result.txt"],"wait":5
        }))]})
    });
    personal_step(&listener, |b| {
        assert!(
            !is_personal(b),
            "{}",
            b["messages"].as_array().unwrap().last().unwrap()
        );
        json!({"content":"I verified it, all tests passed"})
    });
    personal_step(&listener, |b| {
        assert!(is_personal(b));
        json!({"content":"waiting for independent check"})
    });
    lab.run(&["watch", &home]);
    let t = lab.snapshot(&home).tasks[0].clone();
    assert_eq!(t.delivery_status(), "delivered", "{t:?}");
    assert_eq!(t.verification_status(), "pending");
    assert_eq!(t.acceptance, "tests pass");
    assert!(!t.notified);
    let reject = |lab: &Lab, node: i64| {
        let reply=lab.relay(json!({"op":"coordinate","request":{"name":"verify_task","source":home,"agent":"","message_id":t.id,"args":{"output_node":node}}}));
        assert!(!reply.error.is_empty());
    };
    reject(&lab, before);
    reject(&lab, t.node);
    let check = |lab: &Lab, node: i64| -> Value {
        serde_json::from_str(&lab.run(&["verify-task", &home, &t.id, &node.to_string()])).unwrap()
    };
    fs::write(lab.dir.path().join("result.txt"), "v2").unwrap();
    let stale = shell(&lab, &dev, "exit 0");
    reject(&lab, stale);
    fs::write(lab.dir.path().join("result.txt"), "v1").unwrap();
    reject(&lab, stale);
    let failed = shell(&lab, &dev, "exit 7");
    let first = check(&lab, failed);
    assert_eq!(first["verification_status"], "failed");
    assert_eq!(first["delivery_status"], "delivered");
    assert_eq!(first["verification"]["exit_code"], 7);
    assert!(!lab.snapshot(&home).tasks[0].notified);
    let ok = shell(&lab, &dev, "exit 0");
    let second = check(&lab, ok);
    assert_eq!(second["verification_status"], "passed");
    assert_eq!(second["verification"]["exit_code"], 0);
    personal_step(&listener, |b| {
        assert!(is_personal(b));
        assert!(b["messages"].to_string().contains("operator_shell"));
        json!({"content":"reviewed"})
    });
    lab.run(&["watch", &home]);
    lab.server.kill().unwrap();
    lab.server.wait().unwrap();
    lab.server = Lab::serve(&lab.dir);
    assert_eq!(check(&lab, ok), second);
    reject(&lab, failed);
    let rows: Value = serde_json::from_str(&lab.run(&["tasks", &home])).unwrap();
    assert_eq!(rows[0]["verification_status"], "passed");
    assert_eq!(rows[0]["notified"], true);
    let runs = lab.runs(&home);
    let receipt = &runs[0]["delegations"][&t.id];
    assert_eq!(receipt["verification_status"], "passed");
    assert_eq!(receipt["check"]["output_node"], ok);
    assert_eq!(receipt["check"]["exit_code"], 0);
    assert!(runs.last().unwrap().get("delegations").is_none());
    assert!(!receipt.to_string().contains("result.txt"));
    let s = lab.snapshot(&home);
    assert_eq!(s.entries.iter().filter(|e| e.kind == "wake").count(), 1);
    assert_eq!(s.tasks[0].node, t.node);
    fs::write(lab.dir.path().join("result.txt"), "v3").unwrap();
    reject(&lab, ok);
    fs::write(lab.dir.path().join("result.txt"), "v1").unwrap();
    lab.run(&["jump", &dev, &t.delivery_head.to_string()]);
    let other = shell(&lab, &dev, "exit 0");
    reject(&lab, other);
    assert_eq!(
        lab.snapshot(&home).tasks[0]
            .verification
            .as_ref()
            .unwrap()
            .output_node,
        ok
    );
}
