use super::*;
type Request = (std::net::TcpStream, Value);
fn receive(listener: &TcpListener) -> Request {
    listener.set_nonblocking(true).unwrap();
    let t = Instant::now();
    loop {
        if let Ok((socket, _)) = listener.accept() {
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let body = provider_request(&socket);
            return (socket, body);
        }
        assert!(t.elapsed() < Duration::from_secs(12), "No model request");
        thread::sleep(Duration::from_millis(15));
    }
}
fn has(body: &Value, name: &str) -> bool {
    body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["function"]["name"] == name)
}
fn answer(req: Request, delta: Value) {
    answer_usage(req, delta, 10, 2);
}
fn answer_usage((mut socket, _): Request, delta: Value, input: u64, output: u64) {
    let reason = if delta.get("tool_calls").is_some() {
        "tool_calls"
    } else {
        "stop"
    };
    let msg = json!({"choices":[{"delta":delta,"finish_reason":reason}],"usage":{"prompt_tokens":input,"completion_tokens":output,"total_tokens":input+output}});
    let body = format!("data: {msg}\n\ndata: [DONE]\n\n");
    write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
}
fn call(i: usize, name: &str, args: Value) -> Value {
    json!({"index":i,"id":format!("q{i}"),"function":{"name":name,"arguments":args.to_string()}})
}
fn start(n: usize) -> (Lab, TcpListener, String, Request, Vec<Request>) {
    let (lab, listener) = ask_lab();
    let id = lab.run(&["run", "parent-only", "--detach"]);
    let parent = receive(&listener);
    assert!(
        has(&parent.1, "spawn_agent")
            && has(&parent.1, "read_attachment")
            && !has(&parent.1, "start_session")
    );
    let mut calls: Vec<_> = (0..n)
        .map(|i| {
            call(
                i,
                "spawn_agent",
                json!({"role":if i%2==0{"explorer"}else{"worker"},"task":format!("task-{i}")}),
            )
        })
        .collect();
    calls.push(call(
        n,
        "spawn_agent",
        json!({"role":"explorer","task":"task-0"}),
    ));
    answer(parent, json!({"tool_calls":calls}));
    // No response until *all* n children and the parent issued requests.
    let mut batch: Vec<_> = (0..=n.min(4)).map(|_| receive(&listener)).collect();
    let parent = batch.remove(
        batch
            .iter()
            .position(|(_, b)| has(b, "spawn_agent"))
            .unwrap(),
    );
    for (_, b) in &batch {
        assert!(
            !has(b, "start_session")
                && !has(b, "read_attachment")
                && !b.to_string().contains("parent-only")
        );
        assert!(has(b, "read") && has(b, "search"));
        if b.to_string().contains("task-0") {
            assert!(!has(b, "shell") && !has(b, "write") && !has(b, "edit"));
        }
    }
    (lab, listener, id, parent, batch)
}
fn done(lab: &Lab, id: &str) -> nous::Snapshot {
    for _ in 0..120 {
        let s = lab.snapshot(id);
        if s.sessions
            .iter()
            .any(|v| v.id == id && v.state != "running")
        {
            return s;
        }
        thread::sleep(Duration::from_millis(30));
    }
    panic!("parent did not retire")
}
fn apply_limits(lab: &Lab, policy: &str) {
    let file = lab.dir.path().join("config.toml");
    let cfg = fs::read_to_string(&file).unwrap();
    fs::write(file, format!("{cfg}\n{policy}\n")).unwrap();
    assert!(lab.relay(json!({"op":"reload"})).error.is_empty());
}

#[test]
fn two_explorers_then_scoped_worker_and_independent_delivery_check() {
    let (lab, listener) = ask_lab();
    let root = lab.dir.path().join("pair");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("value.txt"), "broken").unwrap();
    fs::write(root.join("expected.txt"), "fixed").unwrap();
    let target = lab.run(&["new", "pair"]);
    let owner = lab.run(&["run", "--personal", "--detach", "verify fix"]);
    answer(
        receive(&listener),
        json!({"tool_calls":[call(0,"send_message",json!({
            "session":target,"message":"repair value","key":"pair","wake":"verified","wait":40,
            "artifacts":["value.txt","expected.txt"],"acceptance":"value matches expected"
        }))]}),
    );
    let coordinator = receive(&listener);
    assert!(!is_personal(&coordinator.1));
    answer(
        coordinator,
        json!({"tool_calls":[
            call(0,"spawn_agent",json!({"role":"explorer","task":"locate-value"})),
            call(1,"spawn_agent",json!({"role":"explorer","task":"locate-expectation"}))
        ]}),
    );
    // Require both explorers to reach the provider before releasing either one.
    let mut first: Vec<_> = (0..3).map(|_| receive(&listener)).collect();
    let parent = first.remove(first.iter().position(|r| has(&r.1, "spawn_agent")).unwrap());
    for child in first {
        assert!(!has(&child.1, "write") && !has(&child.1, "shell"));
        let path = if child.1["messages"].to_string().contains("locate-value") {
            "value.txt"
        } else {
            "expected.txt"
        };
        answer(
            child,
            json!({"tool_calls":[call(0,"read",json!({"path":path}))]}),
        );
    }
    for _ in 0..2 {
        let result = receive(&listener);
        let text = result.1["messages"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()
            .to_string();
        let fact = if text.contains("broken") {
            "found-broken"
        } else {
            assert!(text.contains("fixed"), "{text}");
            "found-expectation"
        };
        answer(result, json!({"content":fact}));
    }
    let ids: Vec<_> = lab
        .snapshot(&target)
        .subagents
        .iter()
        .map(|j| j.id.clone())
        .collect();
    assert_eq!(ids.len(), 2);
    answer(
        parent,
        json!({"tool_calls":[call(0,"wait_agent",json!({"ids":ids,"all":true}))]}),
    );
    let joined = receive(&listener);
    for fact in ["found-broken", "found-expectation"] {
        assert!(joined.1["messages"].to_string().contains(fact));
    }
    answer(
        joined,
        json!({"tool_calls":[call(0,"spawn_agent",json!({"role":"worker","task":"repair","write_paths":["value.txt"]}))]}),
    );
    let mut pair = vec![receive(&listener), receive(&listener)];
    let parent = pair.remove(pair.iter().position(|r| has(&r.1, "spawn_agent")).unwrap());
    let child = pair.pop().unwrap();
    assert!(has(&child.1, "edit") && !has(&child.1, "shell"));
    answer(
        child,
        json!({"tool_calls":[
            call(0,"write",json!({"path":"expected.txt","content":"wrong"})),
            call(1,"edit",json!({"path":"value.txt","old":"broken","new":"fixed"}))
        ]}),
    );
    let worker = receive(&listener);
    assert!(
        worker.1["messages"]
            .to_string()
            .contains("Outside worker write_paths")
    );
    answer(worker, json!({"content":"worker-finished"}));
    let new_id = lab
        .snapshot(&target)
        .subagents
        .into_iter()
        .find(|j| !ids.contains(&j.id))
        .unwrap()
        .id;
    answer(
        parent,
        json!({"tool_calls":[call(0,"wait_agent",json!({"ids":[new_id],"all":true}))]}),
    );
    let final_turn = receive(&listener);
    assert!(
        final_turn.1["messages"]
            .to_string()
            .contains("worker-finished")
    );
    answer(final_turn, json!({"content":"delivered"}));
    let pending = receive(&listener);
    assert!(is_personal(&pending.1));
    answer(pending, json!({"content":"awaiting checks"}));
    lab.run(&["watch", &owner]);
    let task = lab.snapshot(&owner).tasks[0].clone();
    assert_eq!(task.verification_status(), "pending");
    assert!(!task.notified);
    assert_eq!(
        fs::read_to_string(root.join("expected.txt")).unwrap(),
        "fixed"
    );
    let command = if cfg!(windows) {
        "if ((Get-Content -Raw value.txt) -ne (Get-Content -Raw expected.txt)) { exit 1 }"
    } else {
        "cmp value.txt expected.txt"
    };
    let node = super::verification::shell(&lab, &target, command);
    let receipt: Value =
        serde_json::from_str(&lab.run(&["verify-task", &owner, &task.id, &node.to_string()]))
            .unwrap();
    assert_eq!(receipt["verification_status"], "passed");
    let wake = receive(&listener);
    assert!(wake.1["messages"].to_string().contains("operator_shell"));
    answer(wake, json!({"content":"accepted"}));
    lab.run(&["watch", &owner]);
    assert_eq!(
        lab.snapshot(&owner)
            .entries
            .iter()
            .filter(|e| e.kind == "wake")
            .count(),
        1
    );
}

#[test]
fn token_notices_are_deduplicated_and_do_not_reach_model_history() {
    let (lab, listener) = ask_lab();
    apply_limits(&lab, "[harness.budget]\nreported_tokens=100");
    let id = lab.run(&["run", "--detach", "thresholds"]);
    for (i, cost) in [79, 1, 5, 15].into_iter().enumerate() {
        let request = receive(&listener);
        assert!(!request.1.to_string().contains("Token budget"));
        let notices = lab
            .snapshot(&id)
            .entries
            .into_iter()
            .filter(|e| e.data["token_budget"] == true)
            .count();
        assert_eq!(notices, usize::from(i >= 2));
        answer_usage(
            request,
            json!({"tool_calls":[call(0,"read",json!({"path":"missing"}))]}),
            cost,
            0,
        );
    }
    let snap = done(&lab, &id);
    let notices: Vec<_> = snap
        .entries
        .iter()
        .filter(|e| e.data["token_budget"] == true)
        .collect();
    assert_eq!(notices.len(), 2);
    assert!(notices[0].text.contains("80/100") && notices[0].text.contains("Remaining tokens 20"));
    assert!(
        notices[1].text.contains("Token budget reached")
            && notices[1].text.contains("Remaining tokens 0")
    );
    let stats = &lab.runs(&id)[0]["budget"];
    assert_eq!(stats["stopped_by"], "reported_tokens");
    assert_eq!(stats["token_status"]["level"], "at_limit");
    assert_eq!(stats["token_status"]["remaining_tokens"], 0);
    assert_eq!(stats["token_status"]["over_by"], 0);
    assert!(listener.accept().is_err());
}
#[test]
fn reported_token_threshold_stops_the_next_request() {
    let (lab, listener) = ask_lab();
    apply_limits(&lab, "[harness.budget]\nreported_tokens=10");
    let id = lab.run(&["run", "--detach", "small allowance"]);
    answer_usage(
        receive(&listener),
        json!({"tool_calls":[call(0,"read",json!({"path":"missing"}))]}),
        9,
        3,
    );
    done(&lab, &id);
    let stats = &lab.runs(&id)[0]["budget"];
    assert_eq!(stats["reported_tokens"], 12);
    assert_eq!(stats["stopped_by"], "reported_tokens");
    assert_eq!(stats["token_status"]["level"], "over_limit");
    assert_eq!(stats["token_status"]["remaining_tokens"], 0);
    assert_eq!(stats["token_status"]["over_by"], 2);
    let snapshot = lab.snapshot(&id);
    assert!(
        snapshot
            .entries
            .iter()
            .any(|e| e.text.contains("Tokens over limit 2"))
    );
    assert!(listener.accept().is_err());
}

#[test]
fn shared_attempt_limit_pauses_the_parent_and_preserves_the_queue() {
    let (lab, listener) = ask_lab();
    apply_limits(&lab, "[harness.budget]\nattempts=3");
    let id = lab.run(&["run", "--detach", "small allowance"]);
    let first = receive(&listener);
    lab.run(&["send", &id, "queued"]);
    answer(
        first,
        json!({"tool_calls":[call(0,"spawn_agent",json!({"role":"explorer","task":"inspect"}))]}),
    );
    let a = receive(&listener);
    let b = receive(&listener);
    let (parent, child) = if has(&a.1, "spawn_agent") {
        (a, b)
    } else {
        (b, a)
    };
    assert!(!has(&child.1, "write"));
    answer(child, json!({"content":"child done"}));
    answer(
        parent,
        json!({"tool_calls":[call(0,"read",json!({"path":"missing"}))]}),
    );
    let snap = done(&lab, &id);
    let s = snap.sessions.iter().find(|s| s.id == id).unwrap();
    assert_eq!(s.state, "stopped");
    assert_eq!(s.queued, 1);
    let last = &lab.runs(&id)[0];
    let budget = &last["budget"];
    assert_eq!(last["reason"], "budget_exceeded");
    assert_eq!(budget["attempts"], 3);
    assert_eq!(budget["child_attempts"], 1);
    assert_eq!(budget["children"], 1);
    assert_eq!(budget["stopped_by"], "attempts");
    assert!(listener.accept().is_err());
    lab.run(&["resume", &id]);
    let next = receive(&listener);
    assert!(next.1.to_string().contains("queued"));
    answer(next, json!({"content":"done"}));
    done(&lab, &id);
    let next = &lab.runs(&id)[1]["budget"];
    assert_eq!(next["reported_tokens"], 12);
    assert_eq!(next["missing_usage"], 0);
}

#[test]
fn parent_and_explorer_recheck_a_revoked_read_before_execution() {
    let (lab, listener, id, parent, mut batch) = start(1);
    let child = batch.pop().unwrap();
    assert!(has(&parent.1, "read") && has(&child.1, "read"));
    fs::write(lab.dir.path().join("private"), "MUST-NOT-READ").unwrap();
    apply_limits(&lab, "[harness]\ndeny=['read']");
    for req in [child, parent] {
        answer(
            req,
            json!({"tool_calls":[call(0,"read",json!({"path":"private"}))]}),
        );
    }
    let mut both = vec![receive(&listener), receive(&listener)];
    for (_, b) in &both {
        let text = b.to_string();
        assert!(!text.contains("MUST-NOT-READ"));
        assert!(b.get("tools").is_none() || !has(b, "read"));
        assert!(
            text.contains("Policy denied") || text.contains("denied for this sub-agent by policy")
        );
    }
    answer(both.remove(0), json!({"content":"child"}));
    answer(both.pop().unwrap(), json!({"content":"parent"}));
    // The turn may need to consume the child receipt. Stop without sending more work.
    let _ = lab.relay(json!({"op":"stop","id":id}));
    done(&lab, &id);
}

#[test]
fn join_once_and_reopen() {
    let (mut lab, listener, id, parent, batch) = start(5);
    assert!(parent.1.to_string().contains("concurrency limit"));
    answer(parent, json!({"content":"early"}));
    let s = lab.snapshot(&id);
    assert_eq!(s.subagents.len(), 4);
    assert_eq!(s.sessions.len(), 1);
    let child = s.subagents[0].id.clone();
    for (i, r) in batch.into_iter().enumerate() {
        answer(
            r,
            json!({"content":format!("evidence-{i}"),"reasoning_content":"private-reason"}),
        );
    }
    let report = receive(&listener);
    for i in 0..4 {
        assert_eq!(
            report
                .1
                .to_string()
                .matches(&format!("evidence-{i}"))
                .count(),
            1
        );
    }
    answer(report, json!({"content":"integrated"}));
    let s = done(&lab, &id);
    assert!(
        s.subagents.iter().all(|j| j.state == "completed"
            && j.tokens == 12
            && j.input_tokens == Some(10)
            && j.output_tokens == Some(2)),
        "{:?}",
        s.subagents
    );
    assert_eq!(s.entries.iter().filter(|e| e.kind == "subagent").count(), 1);
    lab.server.kill().unwrap();
    lab.server.wait().unwrap();
    lab.server = Lab::serve(&lab.dir);
    assert_eq!(lab.snapshot(&id).subagents, s.subagents);
    let detail = |after| {
        lab.relay(json!({"op":"sub_agent","id":id,"agent":child,"after":after,"stop":false}))
            .text
    };
    let text = detail(0);
    assert!(!text.contains("private-reason") && text.contains("evidence-"));
    let d: nous::subagent::Detail = serde_json::from_str(&text).unwrap();
    assert!(
        serde_json::from_str::<nous::subagent::Detail>(&detail(d.cursor))
            .unwrap()
            .entries
            .is_empty()
    );
    assert!(
        lab.relay(json!({"op":"jump","id":id,"node":1}))
            .error
            .is_empty()
    );
    let branch = lab.snapshot(&id);
    assert!(branch.subagents.is_empty());
    assert!(detail(0).is_empty());
    let expected = branch.sessions.iter().find(|s| s.id == id).unwrap().last;
    assert!(
        lab.relay(json!({"op":"delete_session","id":id,"expected":expected}))
            .error
            .is_empty()
    );
    assert!(!lab.dir.path().join("subagents").join(id).exists());
}
#[test]
fn stop_and_restart() {
    let (mut lab, _listener, id, _parent, _batch) = start(2);
    let agent = lab.snapshot(&id).subagents[0].id.clone();
    for _ in 0..2 {
        assert!(
            lab.relay(json!({"op":"sub_agent","id":id,"agent":agent,"after":0,"stop":true}))
                .error
                .is_empty()
        );
    }
    for _ in 0..50 {
        if lab.snapshot(&id).subagents[0].state == "cancelled" {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    lab.server.kill().unwrap();
    lab.server.wait().unwrap();
    lab.server = Lab::serve(&lab.dir);
    let s = lab.snapshot(&id);
    assert_eq!(s.subagents[0].state, "cancelled");
    assert_eq!(s.subagents[1].state, "interrupted");
}
#[test]
fn wait_any_then_all_and_steer_at_final_answer() {
    let (lab, listener, id, parent, mut batch) = start(2);
    let s = lab.snapshot(&id);
    let ids: Vec<_> = s.subagents.iter().map(|j| j.id.clone()).collect();
    answer(
        parent,
        json!({"tool_calls":[
            call(0,"send_agent_message",json!({"id":"foreign","message":"no"})),
            call(1,"send_agent_message",json!({"id":ids[0],"message":"new constraint"})),
            call(2,"wait_agent",json!({"ids":ids,"timeout_ms":10,"all":true}))
        ]}),
    );
    let parent = receive(&listener);
    assert!(parent.1.to_string().contains("Unknown child"));
    assert!(parent.1.to_string().contains("timed_out"));
    answer(
        parent,
        json!({"tool_calls":[call(0,"wait_agent",json!({"ids":ids}))]}),
    );
    let explorer = batch.remove(batch.iter().position(|(_, b)| !has(b, "shell")).unwrap());
    answer(explorer, json!({"content":"stale final"}));
    let explorer = receive(&listener);
    assert!(explorer.1.to_string().contains("new constraint"));
    answer_usage(
        explorer,
        json!({"tool_calls":[call(0,"spawn_agent",json!({"task":"recurse"})),call(1,"write",json!({"path":"forbidden","content":"bad"}))]}),
        1000,
        500,
    );
    let explorer = receive(&listener);
    assert_eq!(explorer.1.to_string().matches("Tool denied").count(), 2);
    let current = lab.snapshot(&id);
    let child = current
        .subagents
        .iter()
        .find(|j| j.role == "explorer")
        .unwrap();
    assert_eq!(
        (child.input_tokens, child.output_tokens),
        (Some(1000), Some(500))
    );
    answer_usage(explorer, json!({"content":"updated evidence"}), 1200, 300);
    let parent = receive(&listener);
    assert!(parent.1.to_string().contains("updated evidence"));
    answer(
        parent,
        json!({"tool_calls":[call(0,"wait_agent",json!({"ids":ids,"all":true}))]}),
    );
    answer(batch.pop().unwrap(), json!({"content":"other result"}));
    let parent = receive(&listener);
    for text in ["updated evidence", "other result"] {
        assert_eq!(parent.1.to_string().matches(text).count(), 1);
    }
    answer(parent, json!({"content":"done"}));
    let s = done(&lab, &id);
    assert!(s.subagents.iter().all(|j| j.state == "completed"));
    let child = s.subagents.iter().find(|j| j.role == "explorer").unwrap();
    assert_eq!(
        (child.input_tokens, child.output_tokens),
        (Some(1200), Some(300))
    );
    assert_eq!(child.tokens, 3012);
    assert!(!s.entries.iter().any(|e| e.kind == "subagent"));
    assert!(!lab.dir.path().join("forbidden").exists());
    assert_eq!(
        s.child_tokens,
        s.subagents.iter().map(|s| s.tokens).sum::<u64>()
    );
}
#[test]
fn disabled_does_not_block_basic_tools() {
    let (lab, listener) = ask_lab();
    fs::write(
        lab.dir.path().join("subagents.json"),
        r#"{"enabled":false}"#,
    )
    .unwrap();
    let id = lab.run(&["run", "normal", "--detach"]);
    let parent = receive(&listener);
    assert!(!has(&parent.1, "spawn_agent") && has(&parent.1, "shell"));
    answer(
        parent,
        json!({"tool_calls":[call(0,"spawn_agent",json!({"task":"disabled"})),call(1,"start_session",json!({"personal":true}))]}),
    );
    let parent = receive(&listener);
    assert!(
        parent.1.to_string().contains("Sub Agents disabled")
            && parent.1.to_string().contains("Tool not permitted")
    );
    answer(parent, json!({"content":"done"}));
    assert!(done(&lab, &id).subagents.is_empty());
}
#[test]
fn personal_children_do_not_inherit_memory_or_management() {
    let (lab, listener) = ask_lab();
    let id = lab.run(&["run", "--personal", "private chat", "--detach"]);
    let parent = receive(&listener);
    assert!(has(&parent.1, "spawn_agent") && has(&parent.1, "start_session"));
    answer(
        parent,
        json!({"tool_calls":[call(0,"spawn_agent",json!({"task":"analyze"}))]}),
    );
    let mut a = receive(&listener);
    let mut b = receive(&listener);
    if has(&a.1, "spawn_agent") {
        std::mem::swap(&mut a, &mut b)
    }
    assert!(
        !has(&a.1, "start_session")
            && !a.1.to_string().contains("private chat")
            && !a.1.to_string().contains("Nous personal coordination")
    );
    answer(a, json!({"content":"report"}));
    answer(b, json!({"content":"early"}));
    answer(receive(&listener), json!({"content":"integrated"}));
    let s = done(&lab, &id);
    assert_eq!(s.subagents.len(), 1);
    assert!(s.tasks.is_empty());
}
#[test]
fn parent_stop() {
    let (lab, _listener, id, _parent, _batch) = start(2);
    lab.run(&["stop", &id]);
    assert!(
        done(&lab, &id)
            .subagents
            .iter()
            .all(|j| j.state == "cancelled")
    );
}
#[test]
fn failed_child_and_duplicate_close_leave_sibling_running() {
    let (lab, listener, id, parent, mut batch) = start(3);
    let s = lab.snapshot(&id);
    let id_to_close = &s.subagents[0].id;
    answer(
        parent,
        json!({"tool_calls":[call(0,"close_agent",json!({"id":id_to_close})),call(1,"close_agent",json!({"id":id_to_close})),call(2,"wait_agent",json!({"ids":s.subagents.iter().map(|s|&s.id).collect::<Vec<_>>(),"all":true}))]}),
    );
    let _closed = batch.remove(
        batch
            .iter()
            .position(|(_, b)| b.to_string().contains("task-0"))
            .unwrap(),
    );
    let (mut failed, _) = batch.pop().unwrap();
    write!(
        failed,
        "HTTP/1.1 400 Bad Request\r\nContent-Length: 6\r\nConnection: close\r\n\r\nfailed"
    )
    .unwrap();
    answer(
        batch.pop().unwrap(),
        json!({"content":"successful sibling"}),
    );
    let report = receive(&listener);
    assert!(report.1.to_string().contains("successful sibling"));
    answer(report, json!({"content":"integrated"}));
    let s = done(&lab, &id);
    for state in ["cancelled", "completed", "failed"] {
        assert_eq!(s.subagents.iter().filter(|s| s.state == state).count(), 1);
    }
}
#[test]
fn fork_shares_public_text_not_provider_state() {
    let (lab, listener) = ask_lab();
    let id = lab.run(&["run", "public requirement", "--detach"]);
    answer(
        receive(&listener),
        json!({"reasoning_content":"hidden reason","tool_calls":[call(0,"spawn_agent",json!({"task":"analysis","fork_context":true}))]}),
    );
    let mut first = receive(&listener);
    let mut second = receive(&listener);
    if has(&first.1, "spawn_agent") {
        std::mem::swap(&mut first, &mut second)
    }
    let body = first.1["messages"].to_string();
    assert!(body.contains("public requirement") && !body.contains("hidden reason"));
    answer(first, json!({"content":"findings"}));
    answer(second, json!({"content":"early"}));
    answer(receive(&listener), json!({"content":"integrated"}));
    assert_eq!(done(&lab, &id).subagents[0].state, "completed");
}
#[test]
fn steering_interrupts_explicit_and_implicit_wait_without_consuming_late_result() {
    for explicit in [true, false] {
        let (lab, listener, id, parent, mut batch) = start(1);
        let child = lab.snapshot(&id).subagents[0].id.clone();
        answer(
            parent,
            if explicit {
                json!({"tool_calls":[call(0,"wait_agent",json!({"ids":[child],"timeout_ms":60000}))]})
            } else {
                json!({"content":"early"})
            },
        );
        let start = Instant::now();
        while !lab.snapshot(&id).subagents[0].waiting {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(20));
        }
        lab.run(&["send", &id, "--steer", "priority instruction"]);
        let resumed = receive(&listener);
        assert_eq!(
            resumed
                .1
                .to_string()
                .matches("priority instruction")
                .count(),
            1
        );
        answer(resumed, json!({"content":"continue"}));
        answer(batch.pop().unwrap(), json!({"content":"late evidence"}));
        let report = receive(&listener);
        assert_eq!(report.1.to_string().matches("late evidence").count(), 1);
        answer(report, json!({"content":"done"}));
        assert_eq!(done(&lab, &id).subagents[0].state, "completed");
    }
}

// Modified for Nous.
