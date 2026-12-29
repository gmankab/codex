//! A one-shot, local poweroff request owned by the TUI that armed it.
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use crate::history_cell;
use crate::status::all_accounts_limited;
use codex_backend_client::Client;
use codex_rollout::ReverseJsonlScanner;
use codex_rollout::ScanOutcome;
use std::fs;
use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use tokio::time::Instant;
use tokio::time::sleep;

const POLL: Duration = Duration::from_secs(5);
const QUOTA_POLL: Duration = Duration::from_secs(60);
const GRACE: Duration = Duration::from_secs(60);

pub(crate) fn command(
    args: &str,
    home: PathBuf,
    tx: AppEventSender,
    client: Client,
    workspaces: Option<Vec<String>>,
) -> io::Result<&'static str> {
    if !matches!(args, "" | "cancel") {
        return Err(io::Error::other("Use /poweroff or /poweroff cancel."));
    }
    let path = home.join("poweroff.lock");
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    match lock.try_lock() {
        Ok(()) if args == "cancel" => return Ok("No poweroff scheduled."),
        Ok(()) => {}
        Err(TryLockError::WouldBlock) if args == "cancel" => {
            // Unlinking cancels only this request. A new schedule gets a new inode.
            fs::remove_file(path)?;
            return Ok("Poweroff cancelled.");
        }
        Err(TryLockError::WouldBlock) => {
            return Ok("Poweroff already scheduled. Run /poweroff cancel to stop it.");
        }
        Err(TryLockError::Error(err)) => return Err(err),
    }
    let request = Request {
        home,
        lock,
        tx,
        client,
        workspaces,
    };
    tokio::spawn(async move {
        let result = match request.wait(Path::new("/proc")).await {
            Ok(true) => poweroff().await,
            Ok(false) => return,
            Err(err) => Err(err),
        };
        if let Err(err) = result {
            request.tx.send(AppEvent::InsertHistoryCell(Box::new(
                history_cell::new_error_event(format!("Poweroff cancelled: {err}")),
            )));
        }
    });
    Ok(
        "Poweroff scheduled when all Codex sessions finish or all accounts hit limits. Keep this session open. Use /poweroff cancel to stop it.",
    )
}

struct Request {
    home: PathBuf,
    lock: File,
    tx: AppEventSender,
    client: Client,
    workspaces: Option<Vec<String>>,
}

impl Request {
    fn cancelled(&self) -> io::Result<bool> {
        Ok(self.tx.channel().is_closed() || self.lock.metadata()?.nlink() == 0)
    }

    fn notify(&self, message: String) {
        self.tx.send(AppEvent::InsertHistoryCell(Box::new(
            history_cell::new_info_event(message, None),
        )));
    }

    async fn idle(&self, proc_root: &Path) -> io::Result<bool> {
        let file = codex_utils_process::active_turns_lock(&self.home)?;
        match file.try_lock() {
            Ok(()) => drop(file),
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(TryLockError::Error(err)) => return Err(err),
        }
        let proc_root = proc_root.to_owned();
        tokio::task::spawn_blocking(move || other_instances_idle(&proc_root))
            .await
            .map_err(io::Error::other)?
    }

    async fn limited(&self) -> bool {
        all_accounts_limited(&self.home, &self.client, self.workspaces.as_deref()).await
    }

    async fn wait(&self, proc_root: &Path) -> io::Result<bool> {
        let mut next_check = Instant::now();
        'watch: while !self.cancelled()? {
            let idle = self.idle(proc_root).await?;
            if !idle {
                if Instant::now() < next_check {
                    sleep(POLL).await;
                    continue;
                }
                next_check = Instant::now() + QUOTA_POLL;
                if !self.limited().await {
                    sleep(POLL).await;
                    continue;
                }
            }
            if self.cancelled()? {
                return Ok(false);
            }
            let reason = if idle {
                "All Codex sessions finished"
            } else {
                "All accounts reached their limits"
            };
            self.notify(format!(
                "{reason}. Powering off in {} seconds. Run /poweroff cancel to stop it.",
                GRACE.as_secs()
            ));
            let deadline = Instant::now() + GRACE;
            while Instant::now() < deadline {
                sleep(POLL).await;
                if self.cancelled()? {
                    return Ok(false);
                }
                if idle && !self.idle(proc_root).await? {
                    self.notify("Work resumed. Poweroff postponed.".into());
                    continue 'watch;
                }
            }
            if idle || self.idle(proc_root).await? || self.limited().await {
                return Ok(!self.cancelled()?);
            }
            self.notify("Account limits changed. Poweroff postponed.".into());
            next_check = Instant::now() + QUOTA_POLL;
        }
        Ok(false)
    }
}

// Older Codex versions have no activity lock. Check only the rollouts held
// open by this user's live Codex processes, never abandoned session files.
fn other_instances_idle(proc_root: &Path) -> io::Result<bool> {
    let uid = fs::metadata("/proc/self")?.uid();
    let exe = std::env::current_exe()?;
    for entry in fs::read_dir(proc_root)? {
        let process = entry?.path();
        if process
            .file_name()
            .and_then(|s| s.to_str()?.parse::<u32>().ok())
            .is_none()
            || !process.metadata().is_ok_and(|meta| meta.uid() == uid)
        {
            continue;
        }
        let Ok(name) = fs::read_to_string(process.join("comm")) else {
            continue;
        };
        if !matches!(name.trim(), "codex" | "codex-tui") {
            continue;
        }
        let older = fs::read_link(process.join("exe"))
            .ok()
            .is_none_or(|other| other != exe);
        let fds = match fs::read_dir(process.join("fd")) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            other => other?,
        };
        for fd in fds {
            let fd = fd?.path();
            let Ok(path) = fs::read_link(&fd) else {
                continue;
            };
            if path.ends_with("active-turns.lock") {
                return Ok(false);
            }
            if older
                && codex_rollout::rollout_id_from_path(&path).is_some()
                && !rollout_idle(File::open(fd)?)?
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn rollout_idle(file: File) -> io::Result<bool> {
    let mut scanner = ReverseJsonlScanner::new(file)?.with_max_record_bytes(1024 * 1024);
    while let Some(record) = scanner.scan_next::<serde_json::Value>()? {
        let ScanOutcome::Parsed(record) = record else {
            return Ok(false);
        };
        if record["type"] == "event_msg" {
            match record["payload"]["type"].as_str() {
                Some("task_complete" | "turn_aborted") => return Ok(true),
                Some("task_started" | "user_message") => return Ok(false),
                _ => {}
            }
        }
    }
    Ok(true)
}

#[cfg(not(test))]
async fn poweroff() -> io::Result<()> {
    let output = tokio::process::Command::new("systemctl")
        .args(["--no-ask-password", "--check-inhibitors=yes", "poweroff"])
        .output()
        .await?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    Ok(())
}

#[cfg(test)]
async fn poweroff() -> io::Result<()> {
    panic!("tests must stop at the poweroff decision")
}

#[cfg(test)]
#[path = "poweroff_tests.rs"]
mod tests;
