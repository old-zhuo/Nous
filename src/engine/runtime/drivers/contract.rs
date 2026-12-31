//! Use the production scheduler, journal, questions and input reservations.
//! Only the model/protocol is scripted. Never set process-wide environment in parallel tests.
use super::*;
use futures_util::future::BoxFuture;
struct Script;
impl Executor for Script {
    fn launch<'a>(&self, run: Launch<'a>) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut s = Stream::new(
                run.turn,
                run.engine,
                &run.item,
                run.cancel,
                String::new(),
                None,
            );
            match run.item.text.as_str() {
                "disconnect" => return Err(Disconnected.into()),
                "stop" => {
                    run.cancel.cancelled().await;
                    bail!("cancelled")
                }
                "interactive" => {
                    s.delta("first");
                    s.delta(" chunk");
                    ensure!(s.ask("Continue?", vec![]).await? == "ok", "wrong answer");
                    ensure!(
                        !s.approve("write", &json!({"path":"test"})).await?,
                        "unexpected grant"
                    );
                    loop {
                        if let Some(item) = s.reserve_input()? {
                            s.reject_input(item.id);
                            break;
                        }
                        s.incoming.notified().await;
                    }
                    s.delta("done");
                }
                "followup" => s.delta("once"),
                _ => bail!("unexpected fixture input"),
            }
            ensure!(s.usage.is_null(), "invented usage");
            let mut st = run.engine.lock();
            st.store.append(s.id(), s.entry())?;
            st.runs.get_mut(s.id()).unwrap().live = Live::default();
            Ok(())
        })
    }
}

async fn until<T>(mut f: impl FnMut() -> Option<T>) -> Result<T> {
    timeout(Duration::from_secs(6), async {
        loop {
            if let Some(t) = f() {
                return t;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("executor contract timed out")
}
#[tokio::test]
async fn virtual_executor_lifecycle() -> Result<()> {
    const ISOLATED: &str = "NOUS_TEST_EXECUTOR_PROFILE";
    if std::env::var_os(ISOLATED).is_none() {
        let dir = tempfile::tempdir()?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "engine::runtime::drivers::contract::virtual_executor_lifecycle",
                "--nocapture",
            ])
            .env(ISOLATED, dir.path())
            .env("NOUS_HOME", dir.path())
            .env("PATH", dir.path())
            .status()?;
        ensure!(status.success(), "executor contract failed");
        return Ok(());
    }
    let root = PathBuf::from(std::env::var_os(ISOLATED).unwrap());
    assert_eq!(home(), root);
    std::fs::write(
        root.join("config.toml"),
        "[[models]]\nname='fixture'\nid='fixture'\nurl='http://127.0.0.1:1/chat'\n",
    )?;
    let engine = Engine::start(std::fs::File::create(root.join("writer"))?)?;
    engine.lock().registry.0[0].executor = &Script;
    for input in ["interactive", "stop", "disconnect"] {
        let id = uuid::Uuid::new_v4().simple().to_string();
        engine
            .handle(Request::Start {
                personal: false,
                id: id.clone(),
                path: root.display().to_string(),
                model: "fixture".into(),
                effort: None,
                fast: None,
                text: input.into(),
                mode: "follow".into(),
                images: vec![],
            })
            .await?;
        if input == "interactive" {
            let mut last = 0;
            for answer in [json!({"custom":"ok"}), json!({"selected":["Deny"]})] {
                let node = until(|| {
                    engine
                        .lock()
                        .runs
                        .get(&id)?
                        .live
                        .question
                        .filter(|n| *n > last)
                })
                .await?;
                engine
                    .handle(Request::Answer {
                        id: id.clone(),
                        node,
                        answers: vec![serde_json::from_value(answer)?],
                    })
                    .await?;
                last = node;
            }
            engine
                .handle(Request::Submit {
                    id: id.clone(),
                    text: "followup".into(),
                    mode: "steer".into(),
                    images: vec![],
                    branch: None,
                })
                .await?;
        } else if input == "stop" {
            engine.handle(Request::Stop { id: id.clone() }).await?;
        }
        until(|| (!engine.lock().runs.contains_key(&id)).then_some(())).await?;
        let st = engine.lock();
        let session = st.store.get(&id)?;
        if input == "interactive" {
            let entries = st.store.model_path(&id)?.load(|_| {})?;
            for expected in ["first chunk", "done", "once"] {
                assert_eq!(
                    entries.iter().filter(|e| e.text == expected).count(),
                    1,
                    "{expected}"
                );
            }
            assert!(st.store.next_pending(&id)?.is_none());
        } else if input == "stop" {
            assert_eq!(session.state, "stopped");
        } else {
            assert_ne!(session.state, "idle");
        }
    }
    engine.shutdown.cancel();
    Ok(())
}
