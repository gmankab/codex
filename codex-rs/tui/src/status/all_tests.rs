use super::*;
use base64::Engine;
use codex_http_client::HttpClientFactory;
use codex_http_client::OutboundProxyPolicy;
use pretty_assertions::assert_eq;
use serde_json::json;
use std::fs;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::ResponseTemplate;
use wiremock::matchers::header;
use wiremock::matchers::method;
use wiremock::matchers::path;

fn login(id: &str, token: &str) -> String {
    let claims = json!({"https://api.openai.com/auth": {
        "chatgpt_account_id": id, "chatgpt_user_id": "user", "chatgpt_plan_type": "plus"
    }});
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
    json!({"tokens": {
        "id_token": format!("e30.{encoded}.c2ln"), "account_id": id,
        "access_token": token, "refresh_token": "private-refresh"
    }})
    .to_string()
}

#[tokio::test]
async fn accounts_tab_reads_logins_without_switching_or_leaking_secrets() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let home = tempfile::tempdir()?;
    let dir = home.path().join("auth.d");
    fs::create_dir(&dir)?;
    let auth = home.path().join("auth.json");
    fs::write(&auth, login("a", "fresh"))?;
    fs::write(dir.join("z.json"), login("b", "other"))?;
    fs::write(dir.join("broken.json"), "invalid")?;
    fs::write(dir.join("a.json"), login("a", "stale"))?;
    fs::write(dir.join(".old.reset"), "ignored")?;
    fs::write(dir.join("blocked.json"), login("c", "restricted"))?;
    fs::write(dir.join("expired.json"), login("d", "expired-secret"))?;
    Mock::given(header("authorization", "Bearer expired-secret"))
        .respond_with(ResponseTemplate::new(401).set_body_string("private-body"))
        .expect(1)
        .mount(&server)
        .await;
    let window = |used, seconds| {
        json!({
            "used_percent": used, "limit_window_seconds": seconds,
            "reset_after_seconds": 600, "reset_at": 2_000_000_000
        })
    };
    for (id, token, plan, primary, secondary) in [
        (
            "a",
            "fresh",
            "plus",
            window(25, 18000),
            Some(window(100, 604800)),
        ),
        ("b", "other", "prolite", window(12, 18000), None),
    ] {
        Mock::given(method("GET"))
            .and(path("/backend-api/wham/usage"))
            .and(header("authorization", format!("Bearer {token}")))
            .and(header("chatgpt-account-id", id))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "plan_type": plan, "account_id": id,
                "rate_limit": { "allowed": true, "limit_reached": false,
                    "primary_window": primary, "secondary_window": secondary }
            })))
            .expect(1)
            .mount(&server)
            .await;
    }
    let client = Client::new_without_redirects(
        format!("{}/backend-api", server.uri()),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    );
    let accounts = load_accounts(
        home.path(),
        client,
        Some(&["a".into(), "b".into(), "d".into()]),
        ClockFormat::TwentyFourHour,
    )
    .await;
    let text = |lines: Vec<Line<'static>>| {
        lines
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let tab = accounts_tab(Some(&accounts), u16::MAX);
    assert_eq!(tab.fields.len(), 8);
    for (index, (_, field)) in tab.fields.iter().enumerate() {
        assert!(
            tab.fields[..index]
                .iter()
                .all(|(_, other)| other.id != field.id)
        );
    }
    let output = text(tab.lines);
    assert!(output.starts_with("a.json · active · Plus"), "{output}");
    assert!(output.contains("z.json · Pro 100"), "{output}");
    for expected in [
        "5h limit",
        "Weekly limit",
        "75% left",
        "0% left",
        "88% left",
        "resets",
        "Invalid ChatGPT login",
        "Workspace not allowed",
        "expired.json · Plus",
        "Could not fetch usage",
    ] {
        assert!(output.contains(expected), "{output}");
    }
    for secret in [
        "fresh",
        "other",
        "stale",
        "private-refresh",
        "private-body",
        "expired-secret",
        "restricted",
        ".reset",
    ] {
        assert!(!output.contains(secret));
    }
    let narrow = text(accounts_tab(Some(&accounts), 40).lines);
    assert!(narrow.contains("75% left") && narrow.contains("resets"));
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
    assert_eq!(fs::read_to_string(auth)?, login("a", "fresh"));
    assert_eq!(fs::read_to_string(dir.join("a.json"))?, login("a", "stale"));
    Ok(())
}

#[tokio::test]
async fn poweroff_requires_a_live_denial_for_each_account() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let home = tempfile::tempdir()?;
    let client = Client::new_without_redirects(
        format!("{}/backend-api", server.uri()),
        HttpClientFactory::new(OutboundProxyPolicy::ReqwestDefault),
    );
    let limited = || all_accounts_limited(home.path(), &client, None);
    assert!(!limited().await);
    let dir = home.path().join("auth.d");
    fs::create_dir(&dir)?;
    fs::write(home.path().join("auth.json"), login("a", "fresh"))?;
    fs::write(dir.join("a.json"), login("a", "stale"))?;
    fs::write(dir.join("b.json"), login("b", "second"))?;
    fs::write(dir.join(".old.reset"), "2099-01-01")?;
    let response = |allowed: bool| {
        ResponseTemplate::new(200).set_body_json(json!({
            "plan_type": "plus",
            "rate_limit": {"allowed": allowed, "limit_reached": !allowed}
        }))
    };
    for (reply, expected) in [
        (response(true), false),
        (ResponseTemplate::new(401), false),
        (
            ResponseTemplate::new(200).set_body_json(json!({"plan_type":"plus"})),
            false,
        ),
        (response(false), true),
    ] {
        server.reset().await;
        Mock::given(header("authorization", "Bearer fresh"))
            .respond_with(response(false))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(header("authorization", "Bearer second"))
            .respond_with(reply)
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(limited().await, expected);
        server.verify().await;
    }
    fs::write(dir.join("0.json"), "broken")?;
    assert!(!limited().await);
    Ok(())
}
