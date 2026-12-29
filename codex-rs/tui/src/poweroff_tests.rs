use super::*;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use pretty_assertions::assert_eq;
use std::os::unix::fs::symlink;
use tokio::sync::mpsc::unbounded_channel;

fn client() -> Client {
    Client::new_without_redirects(
        "http://127.0.0.1:1/backend-api",
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    )
}

#[tokio::test(start_paused = true)]
async fn poweroff_waits_for_every_turn_and_restarts_the_grace_period() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let proc = home.path().join("proc");
    fs::create_dir(&proc)?;
    let first = Activity::Turn.track(home.path())?;
    let second = Activity::Turn.track(home.path())?;
    let (tx, mut rx) = unbounded_channel();
    let request = Request {
        home: home.path().to_owned(),
        lock: File::create(home.path().join("poweroff.lock"))?,
        tx: AppEventSender::new(tx),
        client: client(),
        workspaces: None,
    };
    let work = async {
        sleep(POLL * 2).await;
        drop(first);
        sleep(POLL * 2).await;
        assert!(rx.try_recv().is_err());
        drop(second);
        let Some(AppEvent::InsertHistoryCell(_)) = rx.recv().await else {
            panic!("expected countdown")
        };
        for kind in [Activity::Turn, Activity::Terminal] {
            let work = kind.track(home.path()).unwrap();
            let Some(AppEvent::InsertHistoryCell(cell)) = rx.recv().await else {
                panic!("expected postponement")
            };
            assert!(cell.raw_lines()[0].to_string().contains("postponed"));
            drop(work);
            let Some(AppEvent::InsertHistoryCell(_)) = rx.recv().await else {
                panic!("expected fresh countdown")
            };
        }
        Instant::now()
    };
    let (ready, restarted) = tokio::join!(request.wait(&proc), work);
    assert!(ready?);
    assert!(restarted.elapsed() >= GRACE);
    Ok(())
}

#[tokio::test]
async fn poweroff_can_be_cancelled_and_rearmed_from_another_instance() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let (tx, _rx) = unbounded_channel();
    let command = |args| {
        command(
            args,
            home.path().to_owned(),
            AppEventSender::new(tx.clone()),
            client(),
            None,
        )
    };
    assert!(command("now").is_err());
    assert_eq!(command("cancel")?, "No poweroff scheduled.");
    assert!(command("")?.starts_with("Poweroff scheduled"));
    assert!(command("")?.contains("already scheduled"));
    assert_eq!(command("cancel")?, "Poweroff cancelled.");
    assert!(command("")?.starts_with("Poweroff scheduled"));
    assert_eq!(command("cancel")?, "Poweroff cancelled.");
    tokio::task::yield_now().await;
    Ok(())
}

#[test]
fn poweroff_includes_open_rollouts_from_older_instances() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let process = root.join("234");
    fs::create_dir_all(process.join("fd"))?;
    fs::write(process.join("comm"), "codex\n")?;
    symlink("/old/codex", process.join("exe"))?;
    let id = codex_protocol::ThreadId::new();
    let rollout = root.join(format!("rollout-2026-12-26T17-15-00-{id}.jsonl"));
    let started = r#"{"type":"event_msg","payload":{"type":"task_started"}}"#;
    fs::write(&rollout, started)?;
    assert_eq!(activity(root, root)?, None);
    let descriptor = process.join("fd/8");
    symlink(&rollout, &descriptor)?;
    assert_eq!(activity(root, root)?, Some(Activity::Turn));
    for event in ["task_complete", "turn_aborted"] {
        let end = serde_json::json!({"type":"event_msg","payload":{"type":event}});
        fs::write(&rollout, format!("{started}\n{end}\n"))?;
        assert_eq!(activity(root, root)?, None);
        fs::write(&rollout, format!("{end}\n{started}\n"))?;
        assert_eq!(activity(root, root)?, Some(Activity::Turn));
    }
    fs::remove_file(descriptor)?;
    assert_eq!(activity(root, root)?, None);
    Ok(())
}

#[test]
fn poweroff_waits_for_terminals_across_homes_and_older_instances() -> io::Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let process = root.join("234");
    fs::create_dir_all(process.join("fd"))?;
    fs::create_dir_all(process.join("task/235"))?;
    fs::write(process.join("comm"), "codex\n")?;
    symlink("/old/codex", process.join("exe"))?;
    let _turn = Activity::Turn.track(root)?;
    let first = Activity::Terminal.track(root)?;
    let second = Activity::Terminal.track(root)?;
    drop(first);
    assert_eq!(activity(root, root)?, Some(Activity::Terminal));
    drop(second);
    let descriptor = process.join("fd/9");
    symlink("/other/home/active-terminals.lock", &descriptor)?;
    assert_eq!(activity(root, root)?, Some(Activity::Terminal));
    fs::remove_file(descriptor)?;
    fs::create_dir(root.join("300"))?;
    fs::write(process.join("task/235/children"), "299 300 ")?;
    fs::write(root.join("300/stat"), "300 (helper) S 234 234 234 0")?;
    assert_eq!(activity(root, root)?, Some(Activity::Turn));
    fs::write(root.join("300/stat"), "300 (test ) build) S 234 300 300 0")?;
    assert_eq!(activity(root, root)?, Some(Activity::Terminal));
    fs::remove_file(root.join("300/stat"))?;
    assert_eq!(activity(root, root)?, Some(Activity::Turn));
    Ok(())
}

#[tokio::test]
async fn poweroff_rechecks_limits_before_stopping_a_busy_machine() -> anyhow::Result<()> {
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;

    let home = tempfile::tempdir()?;
    let _active = Activity::Turn.track(home.path())?;
    fs::write(
        home.path().join("auth.json"),
        serde_json::json!({"tokens": {
            "id_token": "e30.e30.c2ln", "account_id": "acct",
            "access_token": "test", "refresh_token": "test"
        }})
        .to_string(),
    )?;
    for (restored, new_terminal) in [(false, false), (true, false), (false, true)] {
        let server = MockServer::start().await;
        for allowed in [false, restored]
            .into_iter()
            .take(if new_terminal { 1 } else { 2 })
        {
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "plan_type": "plus",
                    "rate_limit": { "allowed": allowed, "limit_reached": !allowed }
                })))
                .up_to_n_times(1)
                .expect(1)
                .mount(&server)
                .await;
        }
        let (tx, mut rx) = unbounded_channel();
        let request = Request {
            home: home.path().to_owned(),
            lock: File::create(home.path().join("poweroff.lock"))?,
            tx: AppEventSender::new(tx),
            client: Client::new_without_redirects(
                format!("{}/backend-api", server.uri()),
                HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
            ),
            workspaces: None,
        };
        let wait = request.wait(home.path());
        tokio::pin!(wait);
        tokio::select! {
            _ = &mut wait => panic!("poweroff before the countdown"),
            event = rx.recv() => assert!(matches!(event, Some(AppEvent::InsertHistoryCell(_)))),
            _ = sleep(Duration::from_secs(10)) => panic!("missing poweroff countdown"),
        }
        let _terminal = new_terminal
            .then(|| Activity::Terminal.track(home.path()))
            .transpose()?;
        tokio::time::pause();
        tokio::time::advance(GRACE + POLL).await;
        tokio::time::resume();
        tokio::select! {
            ready = &mut wait => assert!(!restored && !new_terminal && ready?),
            event = rx.recv() => {
                let Some(AppEvent::InsertHistoryCell(cell)) = event else { panic!("missing postponement") };
                assert!((restored || new_terminal) && cell.raw_lines()[0].to_string().contains("postponed"));
            }
            _ = sleep(Duration::from_secs(10)) => panic!("missing poweroff decision"),
        }
    }
    Ok(())
}
