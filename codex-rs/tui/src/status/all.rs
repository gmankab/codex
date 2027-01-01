//! Read-only usage report for the local auth.d accounts.
use super::StatusReport;
use super::format::FieldFormatter;
use super::format::ReportRow;
use super::format::StatusField;
use super::format::StatusFieldId;
use super::format::StatusTab;
use super::plan_type_display_name;
use super::rate_limit_snapshot_display_for_limit;
use super::rate_limits::StatusRateLimitData;
use super::rate_limits::StatusRateLimitRow;
use super::rate_limits::compose_rate_limit_data_many;
use crate::clock_format::ClockFormat;
use chrono::Local;
use codex_app_server_protocol::RateLimitSnapshot;
use codex_backend_client::Client;
use codex_backend_client::RateLimitsWithResetCredits;
use codex_login::AuthDotJson;
use codex_login::TokenData;
use codex_protocol::account::PlanType;
use codex_protocol::auth::AuthMode;
use futures::StreamExt;
use ratatui::prelude::*;
use ratatui::style::Stylize;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug)]
pub(crate) struct AccountStatus {
    heading: Line<'static>,
    limits: Result<Vec<StatusRateLimitRow>, &'static str>,
}

pub(crate) type Accounts = Result<Vec<AccountStatus>, &'static str>;

pub(super) fn accounts_tab(accounts: Option<&Accounts>, width: u16) -> StatusTab {
    let message = |span: Span<'static>| StatusTab {
        lines: vec![span.into()],
        ..Default::default()
    };
    let accounts = match accounts {
        None => return message("Loading account limits…".dim()),
        Some(Err(error)) => return message((*error).red()),
        Some(Ok(accounts)) if accounts.is_empty() => return message("No accounts in auth.d".dim()),
        Some(Ok(accounts)) => accounts,
    };
    let width = usize::from(width).max(1);
    let labels = accounts
        .iter()
        .filter_map(|account| account.limits.as_ref().ok())
        .flatten()
        .map(|row| &row.label);
    let formatter = FieldFormatter::from_labels(labels, width / 2, "  ");
    let mut rows = Vec::new();
    for account in accounts {
        if !rows.is_empty() {
            rows.push(ReportRow::spacer());
        }
        rows.push(ReportRow {
            field: Some(StatusField {
                id: StatusFieldId::SavedAccountRow(rows.len()),
                label: "Account".into(),
                value: account.heading.to_string(),
            }),
            lines: vec![account.heading.clone()],
        });
        match &account.limits {
            Ok(limits) => {
                // Different accounts can have identical window IDs.
                for mut row in StatusReport::format_limit_rows(limits, width, &formatter) {
                    if let Some(field) = &mut row.field {
                        field.id = StatusFieldId::SavedAccountRow(rows.len());
                    }
                    rows.push(row);
                }
            }
            Err(message) => rows.push(ReportRow {
                field: None,
                lines: vec![format!("  {message}").red().into()],
            }),
        }
    }
    formatter.layout(rows, width, "  ")
}

async fn read_login(path: &Path) -> Option<TokenData> {
    let auth: AuthDotJson = serde_json::from_slice(&tokio::fs::read(path).await.ok()?).ok()?;
    if auth.openai_api_key.is_some() || auth.auth_mode.is_some_and(|mode| mode != AuthMode::Chatgpt)
    {
        return None;
    }
    auth.tokens.filter(|t| !t.access_token.is_empty())
}

fn account_id(login: &TokenData) -> Option<&str> {
    login
        .account_id
        .as_deref()
        .or(login.id_token.chatgpt_account_id.as_deref())
        .filter(|id| !id.is_empty())
}

struct AccountUsage {
    selected: bool,
    plan: Option<PlanType>,
    data: Result<RateLimitsWithResetCredits, &'static str>,
}

async fn fetch_usage(
    path: &Path,
    active: Option<&TokenData>,
    workspaces: Option<&[String]>,
    mut client: Client,
) -> Result<AccountUsage, &'static str> {
    let saved = read_login(path).await.ok_or("Invalid ChatGPT login")?;
    let id = account_id(&saved).ok_or("Missing account ID")?;
    if workspaces.is_some_and(|ids| !ids.iter().any(|allowed| allowed == id)) {
        return Err("Workspace not allowed");
    }
    // The selected login may have refreshed since its copy in auth.d was saved.
    let selected = active.filter(|t| {
        let same_user = t.id_token.chatgpt_user_id.is_some()
            && t.id_token.chatgpt_user_id == saved.id_token.chatgpt_user_id;
        account_id(t) == Some(id) && (same_user || t.access_token == saved.access_token)
    });
    let tokens = selected.unwrap_or(&saved);
    if tokens.id_token.is_fedramp_account() {
        client = client.with_fedramp_routing_header();
    }
    let client = client
        .with_bearer_token(tokens.access_token.clone())
        .map_err(|_| "Invalid login")?
        .with_chatgpt_account_id(id);
    let usage = tokio::time::timeout(
        Duration::from_secs(10),
        client.get_rate_limits_with_reset_credits(),
    )
    .await
    .map_err(|_| "Usage request timed out")
    .and_then(|result| result.map_err(|_| "Could not fetch usage"))
    .and_then(|data| {
        if data.account_id.as_deref().is_some_and(|other| other != id) {
            Err("Account mismatch")
        } else {
            Ok(data)
        }
    });
    let plan = usage
        .as_ref()
        .ok()
        .and_then(|data| data.rate_limits.iter().find_map(|r| r.plan_type))
        .or_else(|| tokens.id_token.chatgpt_plan_type.clone().map(Into::into));
    Ok(AccountUsage {
        selected: selected.is_some(),
        plan,
        data: usage,
    })
}

fn limit_rows(
    usage: AccountUsage,
    heading: &mut Line<'static>,
    clock: ClockFormat,
) -> Result<Vec<StatusRateLimitRow>, &'static str> {
    if usage.selected {
        heading.push_span(" · active".green());
    }
    if let Some(plan) = usage.plan {
        heading.push_span(format!(" · {}", plan_type_display_name(plan)));
    }
    let now = Local::now();
    let snapshots = usage
        .data?
        .rate_limits
        .into_iter()
        .map(RateLimitSnapshot::from)
        .map(|snapshot| {
            let label = snapshot
                .limit_name
                .clone()
                .or_else(|| snapshot.limit_id.clone())
                .unwrap_or_default();
            rate_limit_snapshot_display_for_limit(&snapshot, label, now, clock)
        })
        .collect::<Vec<_>>();
    match compose_rate_limit_data_many(&snapshots, now) {
        StatusRateLimitData::Available(rows) => Ok(rows),
        _ => Err("No usage limits reported"),
    }
}

async fn login_paths(home: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    match tokio::fs::read_dir(home.join("auth.d")).await {
        Ok(mut dir) => {
            while let Some(entry) = dir.next_entry().await? {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "json")
                    && entry.file_type().await?.is_file()
                {
                    paths.push(path);
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    paths.sort();
    Ok(paths)
}

/// Only an explicit denial for every login can trigger a poweroff. A missing
/// response, failed login or stale local reset marker is not evidence of exhaustion.
pub(crate) async fn all_accounts_limited(
    home: &Path,
    client: &Client,
    workspaces: Option<&[String]>,
) -> bool {
    let Ok(paths) = login_paths(home).await else {
        return false;
    };
    let auth = home.join("auth.json");
    let active = read_login(&auth).await;
    let mut checked_active = false;
    for path in paths.iter().chain([&auth]) {
        if path == &auth && (checked_active || matches!(auth.try_exists(), Ok(false))) {
            return !paths.is_empty();
        }
        let Ok(usage) = fetch_usage(path, active.as_ref(), workspaces, client.clone()).await else {
            return false;
        };
        if !usage
            .data
            .is_ok_and(|data| data.ordinary_usage_allowed == Some(false))
        {
            return false;
        }
        checked_active |= usage.selected;
    }
    true
}

pub(crate) async fn load_accounts(
    home: &Path,
    client: Client,
    workspaces: Option<&[String]>,
    clock: ClockFormat,
) -> Accounts {
    let paths = login_paths(home).await.map_err(|_| "Cannot read auth.d")?;
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let active = read_login(&home.join("auth.json")).await;
    let accounts = futures::stream::iter(paths)
        .map(|path| {
            let client = client.clone();
            let active = active.as_ref();
            async move {
                let name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .replace(char::is_control, "�");
                let mut heading = Line::from(name.bold());
                let limits = fetch_usage(&path, active, workspaces, client)
                    .await
                    .and_then(|usage| limit_rows(usage, &mut heading, clock));
                AccountStatus { heading, limits }
            }
        })
        .buffered(4)
        .collect()
        .await;
    Ok(accounts)
}

#[cfg(test)]
#[path = "all_tests.rs"]
mod tests;
