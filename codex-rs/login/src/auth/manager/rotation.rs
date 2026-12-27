use super::*;
use crate::auth::storage::FileAuthStorage;
use crate::auth::storage::get_auth_file;
use chrono::DateTime;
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
    changes: watch::Sender<u64>,
}

struct LoginFile {
    path: PathBuf,
    id: AccountId,
    auth: AuthDotJson,
}

impl LoginFile {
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
        id: AccountId,
        reset: Option<DateTime<Utc>>,
    ) -> Option<(&'a LoginFile, Availability)> {
        let mut limits = self.limits.lock().unwrap_or_else(|e| e.into_inner());
        let now = Utc::now();
        limits.retain(|_, state| !matches!(state, Availability::LimitedUntil(at) if *at <= now));
        let exhausted = reset.map_or(Availability::UnknownReset, Availability::LimitedUntil);
        limits.insert(id, exhausted);
        let availability = |login: &LoginFile| {
            limits
                .get(&login.id)
                .copied()
                .unwrap_or(Availability::Ready)
        };
        let best = accounts.iter().min_by_key(|login| availability(login))?;
        let state = availability(best);
        if state != Availability::Ready {
            // Try logins with no deadline just once per pass through the accounts.
            limits.retain(|_, state| *state != Availability::UnknownReset);
        }
        (state < exhausted).then_some((best, state))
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

    /// Only rotate file-backed logins explicitly listed in auth.d. A late response
    /// from a previous request must never mark the new account as exhausted.
    pub async fn rotate_on_usage_limit(
        self: &Arc<Self>,
        owner: &AuthOwner,
        reset: Option<DateTime<Utc>>,
    ) -> io::Result<Option<AccountSwitch>> {
        if self.auth_credentials_store_mode != AuthCredentialsStoreMode::File
            || self.has_external_auth()
            || self.is_workload_identity_selected()
        {
            return Ok(None);
        }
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
        if self.auth_owner() != *owner {
            return Ok(None);
        }

        let accounts = self.rotation_accounts()?;
        let Some(saved) = accounts.iter().find(|file| file.id == id) else {
            return Ok(None);
        };
        let Some((selected, availability)) = self.rotation.select(&accounts, id, reset) else {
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

        let storage = active.storage();
        let _commit = storage.lock_for_write()?;
        if !get_auth_file(&self.codex_home)
            .symlink_metadata()?
            .is_file()
            || storage.load_account_grant()?.as_ref() != Some(&current)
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
        // Token refresh can replace the refresh token while this login is active.
        if current.last_refresh > saved.auth.last_refresh {
            FileAuthStorage::write_file(saved.path.clone(), &current)?;
        }
        storage.compare_and_save(&current, &selected.auth)?;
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
