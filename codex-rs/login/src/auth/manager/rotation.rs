use super::*;
use crate::auth::storage::FileAuthStorage;
use crate::auth::storage::get_auth_file;
use chrono::DateTime;
use codex_http_client::ClientRouteClass;
use codex_http_client::RouteAwareClientPool;
use codex_protocol::auth::KnownPlan;
use sha2::Digest;
use sha2::Sha256;
use std::fs;
use std::io;

type AccountId = (String, String);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Availability {
    Ready,
    LimitedUntil(DateTime<Utc>),
    UnknownReset,
}

#[derive(Default)]
pub(super) struct AccountRotation {
    limits: Mutex<HashMap<AccountId, Availability>>,
    last_check: Mutex<Option<Instant>>,
    changes: watch::Sender<u64>,
}

struct LoginFile {
    path: PathBuf,
    id: AccountId,
    auth: AuthDotJson,
}

fn is_plus(auth: &AuthDotJson) -> bool {
    auth.tokens.as_ref().is_some_and(|tokens| {
        matches!(
            tokens.id_token.chatgpt_plan_type,
            Some(InternalPlanType::Known(KnownPlan::Plus))
        )
    })
}

impl LoginFile {
    // Sessions sharing auth.json must also agree on which accounts are exhausted.
    // Bind the timestamp to the user and workspace even if a login file is renamed.
    fn reset_path(&self) -> PathBuf {
        let hash = Sha256::new()
            .chain_update(&self.id.0)
            .chain_update([0])
            .chain_update(&self.id.1)
            .finalize();
        self.path.with_file_name(format!(".{hash:x}.reset"))
    }

    fn reset(&self) -> Option<DateTime<Utc>> {
        let at = serde_json::from_slice(&fs::read(self.reset_path()).ok()?).ok()?;
        (at > Utc::now()).then_some(at)
    }

    fn unchanged(&self) -> io::Result<bool> {
        Ok(self.path.symlink_metadata()?.is_file()
            && serde_json::from_slice::<AuthDotJson>(&fs::read(&self.path)?)? == self.auth)
    }
}

pub struct AccountSwitch {
    pub owner_generation: u64,
    pub reset: Option<DateTime<Utc>>,
}

fn account_id(auth: &AuthDotJson) -> Option<AccountId> {
    let tokens = auth.tokens.as_ref()?;
    let user = tokens.id_token.chatgpt_user_id.as_ref()?;
    let workspace = tokens.account_id.as_ref()?;
    (auth.resolved_mode() == AuthMode::Chatgpt
        && auth.last_refresh.is_some()
        && !tokens.access_token.is_empty()
        && !user.is_empty()
        && !workspace.is_empty())
    .then(|| (user.clone(), workspace.clone()))
}

impl AccountRotation {
    fn select<'a>(
        &self,
        accounts: &'a [LoginFile],
        active: &LoginFile,
        current: Availability,
    ) -> Option<(&'a LoginFile, Availability)> {
        let mut limits = self.limits.lock().unwrap_or_else(|e| e.into_inner());
        // A peer can clear a deadline when the server grants an early reset.
        limits.retain(|_, state| *state == Availability::UnknownReset);
        for login in accounts {
            if let Some(at) = login.reset() {
                limits.insert(login.id.clone(), Availability::LimitedUntil(at));
            }
        }
        if current != Availability::Ready {
            limits.insert(active.id.clone(), current);
        }
        let priority = |login: &LoginFile| {
            let state = limits
                .get(&login.id)
                .copied()
                .unwrap_or(Availability::Ready);
            (state, !is_plus(&login.auth))
        };
        let best = accounts.iter().min_by_key(|login| priority(login))?;
        let (state, other_plan) = priority(best);
        if current != Availability::Ready && state != Availability::Ready {
            // Try logins with no deadline just once per pass through the accounts.
            limits.retain(|_, state| *state != Availability::UnknownReset);
        }
        (best.id != active.id
            && state != Availability::UnknownReset
            && (state, other_plan) < (current, !is_plus(&active.auth)))
            .then_some((best, state))
    }
}

impl AuthManager {
    fn rotation_accounts(&self) -> io::Result<Vec<LoginFile>> {
        let entries = match fs::read_dir(self.codex_home.join("auth.d")) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        let workspaces = self.effective_chatgpt_workspaces();
        let mut accounts = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "json")
                && entry.file_type().is_ok_and(|kind| kind.is_file())
                && let Ok(bytes) = fs::read(&path)
                && let Ok(auth) = serde_json::from_slice::<AuthDotJson>(&bytes)
                && let Some(id) = account_id(&auth)
                && ensure_auth_workspace_allowed(workspaces.as_deref(), &id.1).is_ok()
            {
                accounts.push(LoginFile { path, id, auth });
            }
        }
        accounts.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(accounts)
    }

    pub fn account_rotation_receiver(&self) -> watch::Receiver<u64> {
        self.rotation.changes.subscribe()
    }

    pub async fn prefer_plus(self: &Arc<Self>) -> io::Result<()> {
        self.rotate(
            &self.auth_owner(),
            Availability::Ready,
            /*follow_only*/ false,
        )
        .await?;
        Ok(())
    }

    // A global reset can restore quota well before the advertised deadline.
    async fn check_resets(&self, owner: &AuthOwner) -> io::Result<bool> {
        const INTERVAL: Duration = Duration::from_secs(60);
        {
            let mut last = self
                .rotation
                .last_check
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if last.is_some_and(|at| at.elapsed() < INTERVAL) {
                return Ok(false);
            }
            *last = Some(Instant::now());
        }
        let Some(CodexAuth::Chatgpt(active)) = self.auth_cached() else {
            return Ok(false);
        };
        let Some(current) = active.current_auth_json() else {
            return Ok(false);
        };
        let accounts = self.rotation_accounts()?;
        let id = account_id(&current);
        if !accounts.iter().any(|login| Some(&login.id) == id.as_ref()) {
            return Ok(false);
        }
        let base = self
            .chatgpt_base_url
            .as_deref()
            .unwrap_or(ChatGptEnvironment::default().chatgpt_base_url())
            .trim_end_matches('/');
        // Never send the other saved accounts' credentials to a custom backend.
        if !cfg!(test) && ChatGptEnvironment::from_chatgpt_base_url(base).is_err() {
            return Ok(false);
        }
        let client = RouteAwareClientPool::with_chatgpt_cloudflare_cookies_without_redirects_or_request_logging(
            self.auth_route_config.http_client_factory().clone(), ClientRouteClass::Api,
        );
        for login in accounts {
            let Some(at) = login.reset() else { continue };
            // Avoid immediately retrying a fresh 429, including model-specific limits.
            if login
                .reset_path()
                .metadata()?
                .modified()?
                .elapsed()
                .unwrap_or_default()
                < INTERVAL
            {
                continue;
            }
            if !owner.is_current() {
                return Ok(false);
            }
            let auth = if Some(&login.id) == id.as_ref() {
                &current
            } else {
                &login.auth
            };
            let Some(tokens) = &auth.tokens else { continue };
            let Ok(response) = client
                .get(format!("{base}/wham/usage"))
                .headers(crate::default_client::default_headers())
                .header(
                    http::header::AUTHORIZATION,
                    format!("Bearer {}", tokens.access_token),
                )
                .header("ChatGPT-Account-Id", login.id.1.as_str())
                .timeout(Duration::from_secs(5))
                .send()
                .await
            else {
                continue;
            };
            if response.status() != StatusCode::OK {
                continue;
            }
            let Ok(data) = response.json::<serde_json::Value>().await else {
                continue;
            };
            let rate = &data["rate_limit"];
            if rate["allowed"] == true
                && rate["limit_reached"] == false
                && data["account_id"]
                    .as_str()
                    .is_none_or(|id| id == login.id.1)
                && at > Utc::now()
            {
                let _commit = active.storage().lock_for_write()?;
                if owner.is_current() && login.reset() == Some(at) && login.unchanged()? {
                    fs::remove_file(login.reset_path())?;
                }
            }
        }
        Ok(true)
    }

    /// A different Codex process can switch the shared file without notifying this manager.
    pub async fn follow_account_switch(
        self: &Arc<Self>,
        owner: &AuthOwner,
        reset: DateTime<Utc>,
    ) -> io::Result<Option<AccountSwitch>> {
        self.rotate(
            owner,
            Availability::LimitedUntil(reset),
            /*follow_only*/ true,
        )
        .await
    }

    pub async fn rotate_on_usage_limit(
        self: &Arc<Self>,
        owner: &AuthOwner,
        reset: Option<DateTime<Utc>>,
    ) -> io::Result<Option<AccountSwitch>> {
        let exhausted = reset.map_or(Availability::UnknownReset, Availability::LimitedUntil);
        self.rotate(owner, exhausted, /*follow_only*/ false).await
    }

    /// Only rotate file-backed logins explicitly listed in auth.d. A late response
    /// from a previous request must never mark the new account as exhausted.
    async fn rotate(
        self: &Arc<Self>,
        owner: &AuthOwner,
        state: Availability,
        follow_only: bool,
    ) -> io::Result<Option<AccountSwitch>> {
        if self.auth_credentials_store_mode != AuthCredentialsStoreMode::File
            || self.has_external_auth()
            || self.is_workload_identity_selected()
        {
            return Ok(None);
        }
        let rechecked = follow_only
            && self.auth_owner() == *owner
            && Box::pin(self.check_resets(owner)).await?;
        let _refresh = self
            .refresh_lock
            .acquire()
            .await
            .map_err(io::Error::other)?;
        let generation = self.auth_change_state_tx.borrow().generation;
        let Some(CodexAuth::Chatgpt(active)) = self.auth_cached() else {
            return Ok(None);
        };
        let Some(current) = active.current_auth_json() else {
            return Ok(None);
        };
        let Some(id) = account_id(&current) else {
            return Ok(None);
        };
        if self.auth_owner() != *owner || (state == Availability::Ready && is_plus(&current)) {
            return Ok(None);
        }

        let storage = active.storage();
        let stored = storage.load_account_grant()?;
        let changed = stored.as_ref() != Some(&current);
        if follow_only && !changed && !rechecked {
            return Ok(None);
        }
        let accounts = self.rotation_accounts()?;
        let Some(saved) = accounts.iter().find(|file| file.id == id) else {
            return Ok(None);
        };
        if rechecked
            && !changed
            && saved.reset().is_none()
            && matches!(
                self.rotation
                    .limits
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&id),
                Some(Availability::LimitedUntil(_))
            )
        {
            return Ok(Some(AccountSwitch {
                owner_generation: self.auth_change_state_tx.borrow().owner_generation,
                reset: None,
            }));
        }
        if !follow_only
            && let Availability::LimitedUntil(at) = state
            && saved.reset() != Some(at)
        {
            let _write = storage.lock_for_write()?;
            if let Err(error) = FileAuthStorage::write_file(saved.reset_path(), &at) {
                tracing::warn!(kind = ?error.kind(), "Could not share the account reset time");
            }
        }
        // Another process may already have moved past our first choice. Follow
        // its enrolled login without replacing the file or restoring stale tokens.
        let mut choice = self.rotation.select(&accounts, saved, state);
        if changed && choice.is_none_or(|(best, _)| Some(&best.auth) != stored.as_ref()) {
            choice = accounts
                .iter()
                .find(|login| Some(&login.auth) == stored.as_ref() && login.id != id)
                .filter(|login| login.reset().is_none())
                .map(|login| (login, Availability::Ready));
        }
        let Some((selected, availability)) = choice else {
            return Ok(None);
        };
        let auth = CodexAuth::from_auth_dot_json(
            &self.codex_home,
            selected.auth.clone(),
            self.auth_credentials_store_mode,
            self.chatgpt_base_url.as_deref(),
            self.keyring_backend_kind,
            self.agent_identity_authapi_base_url.as_deref(),
            &self.auth_route_config,
            None,
        )
        .await?;
        validate_auth_restrictions(
            Some(&self.allowed_login_methods()),
            self.effective_chatgpt_workspaces().as_deref(),
            &auth,
        )
        .map_err(io::Error::other)?;

        let _commit = storage.lock_for_write()?;
        let stored = storage.load_account_grant()?;
        let following = stored.as_ref() == Some(&selected.auth);
        if !get_auth_file(&self.codex_home)
            .symlink_metadata()?
            .is_file()
            || (!following && (changed || stored.as_ref() != Some(&current)))
            || !saved.unchanged()?
            || !selected.unchanged()?
        {
            return Ok(None);
        }
        let mut cache = self
            .inner
            .write()
            .map_err(|_| io::Error::other("credential cache is unavailable"))?;
        if self.auth_change_state_tx.borrow().generation != generation {
            return Ok(None);
        }
        if !following {
            // Token refresh can replace the refresh token while this login is active.
            if current.last_refresh > saved.auth.last_refresh {
                FileAuthStorage::write_file(saved.path.clone(), &current)?;
            }
            storage.compare_and_save(&current, &selected.auth)?;
        }
        self.set_cached_auth_locked(&mut cache, Some(auth));
        let owner_generation = self.auth_change_state_tx.borrow().owner_generation;
        self.rotation.changes.send_replace(owner_generation);
        Ok(Some(AccountSwitch {
            owner_generation,
            reset: match availability {
                Availability::LimitedUntil(at) => Some(at),
                _ => None,
            },
        }))
    }
}
