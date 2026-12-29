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
    let first = codex_utils_process::track_active_turn(home.path())?;
    let second = codex_utils_process::track_active_turn(home.path())?;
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
        let new_turn = codex_utils_process::track_active_turn(home.path()).unwrap();
        let Some(AppEvent::InsertHistoryCell(cell)) = rx.recv().await else {
            panic!("expected postponement")
        };
        assert!(cell.raw_lines()[0].to_string().contains("postponed"));
        drop(new_turn);
        let Some(AppEvent::InsertHistoryCell(_)) = rx.recv().await else {
            panic!("expected second countdown")
        };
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
    assert!(other_instances_idle(root)?);
    let descriptor = process.join("fd/8");
    symlink(&rollout, &descriptor)?;
    assert!(!other_instances_idle(root)?);
    for event in ["task_complete", "turn_aborted"] {
        let end = serde_json::json!({"type":"event_msg","payload":{"type":event}});
        fs::write(&rollout, format!("{started}\n{end}\n"))?;
        assert!(other_instances_idle(root)?);
        fs::write(&rollout, format!("{end}\n{started}\n"))?;
        assert!(!other_instances_idle(root)?);
    }
    fs::remove_file(descriptor)?;
    assert!(other_instances_idle(root)?);
    Ok(())
}

#[tokio::test]
async fn poweroff_rechecks_limits_before_stopping_a_busy_machine() -> anyhow::Result<()> {
    use wiremock::Mock;
    use wiremock::MockServer;
    use wiremock::ResponseTemplate;
    use wiremock::matchers::method;

    let home = tempfile::tempdir()?;
    let _active = codex_utils_process::track_active_turn(home.path())?;
    fs::write(
        home.path().join("auth.json"),
        serde_json::json!({"tokens": {
            "id_token": "e30.e30.c2ln", "account_id": "acct",
            "access_token": "test", "refresh_token": "test"
        }})
        .to_string(),
    )?;
    for restored in [false, true] {
        let server = MockServer::start().await;
        for allowed in [false, restored] {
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
        tokio::time::pause();
        tokio::time::advance(GRACE + POLL).await;
        tokio::time::resume();
        tokio::select! {
            ready = &mut wait => assert!(!restored && ready?),
            event = rx.recv() => {
                let Some(AppEvent::InsertHistoryCell(cell)) = event else { panic!("missing postponement") };
                assert!(restored && cell.raw_lines()[0].to_string().contains("postponed"));
            }
            _ = sleep(Duration::from_secs(10)) => panic!("missing poweroff decision"),
        }
    }
    Ok(())
}
