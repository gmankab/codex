//! A one-shot, local poweroff request owned by the TUI that armed it.
use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use crate::history_cell;
use crate::status::all_accounts_limited;
use codex_backend_client::Client;
use codex_rollout::ReverseJsonlScanner;
use codex_rollout::ScanOutcome;
use codex_utils_process::Activity;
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
        "Poweroff scheduled when all Codex sessions finish or all accounts hit limits. Background terminals must finish first. Keep this session open. Use /poweroff cancel to stop it.",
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

    async fn activity(&self, proc_root: &Path) -> io::Result<Option<Activity>> {
        let home = self.home.clone();
        let proc_root = proc_root.to_owned();
        tokio::task::spawn_blocking(move || activity(&home, &proc_root))
            .await
            .map_err(io::Error::other)?
    }

    async fn limited(&self) -> bool {
        all_accounts_limited(&self.home, &self.client, self.workspaces.as_deref()).await
    }

    async fn wait(&self, proc_root: &Path) -> io::Result<bool> {
        let mut next_check = Instant::now();
        'watch: while !self.cancelled()? {
            let mut active = self.activity(proc_root).await?;
            let reason = match active {
                None => "All Codex sessions finished",
                Some(Activity::Turn) if Instant::now() >= next_check => {
                    next_check = Instant::now() + QUOTA_POLL;
                    if !self.limited().await
                        || self.activity(proc_root).await? == Some(Activity::Terminal)
                    {
                        sleep(POLL).await;
                        continue;
                    }
                    "All accounts reached their limits"
                }
                Some(_) => {
                    sleep(POLL).await;
                    continue;
                }
            };
            if self.cancelled()? {
                return Ok(false);
            }
            let idle = active.is_none();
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
                active = self.activity(proc_root).await?;
                if active == Some(Activity::Terminal) || (idle && active.is_some()) {
                    self.notify("Work resumed. Poweroff postponed.".into());
                    continue 'watch;
                }
            }
            if active.is_some() {
                if !self.limited().await {
                    self.notify("Account limits changed. Poweroff postponed.".into());
                    next_check = Instant::now() + QUOTA_POLL;
                    continue;
                }
                // A terminal may have started during the final network request.
                if self.activity(proc_root).await? == Some(Activity::Terminal) {
                    self.notify("Work resumed. Poweroff postponed.".into());
                    continue;
                }
            }
            return Ok(!self.cancelled()?);
        }
        Ok(false)
    }
}

// A running terminal takes precedence over turns, including in other Codex homes.
fn activity(home: &Path, proc_root: &Path) -> io::Result<Option<Activity>> {
    if Activity::Terminal.is_active(home)? {
        return Ok(Some(Activity::Terminal));
    }
    let mut active = Activity::Turn.is_active(home)?.then_some(Activity::Turn);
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
        if older && has_terminal_child(proc_root, &process)? {
            return Ok(Some(Activity::Terminal));
        }
        let fds = match fs::read_dir(process.join("fd")) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            other => other?,
        };
        for fd in fds {
            let fd = fd?.path();
            let Ok(path) = fs::read_link(&fd) else {
                continue;
            };
            if path.ends_with(Activity::Terminal.lock_name()) {
                return Ok(Some(Activity::Terminal));
            }
            if path.ends_with(Activity::Turn.lock_name())
                || (active.is_none()
                    && older
                    && codex_rollout::rollout_id_from_path(&path).is_some()
                    && !rollout_idle(File::open(fd)?)?)
            {
                active = Some(Activity::Turn);
            }
        }
    }
    Ok(active)
}

// Older builds start both piped commands and PTYs in a new Unix session.
// Only inspect direct children so long-lived helpers such as MCP servers
// sharing the parent's session do not keep the machine awake.
fn has_terminal_child(proc_root: &Path, process: &Path) -> io::Result<bool> {
    let tasks = match fs::read_dir(process.join("task")) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        other => other?,
    };
    for task in tasks {
        let Ok(children) = fs::read_to_string(task?.path().join("children")) else {
            continue;
        };
        for pid in children.split_ascii_whitespace() {
            // Field 6 is the session ID. The command name can contain spaces and ')'.
            if let Ok(stat) = fs::read_to_string(proc_root.join(pid).join("stat"))
                && let Some((_, fields)) = stat.rsplit_once(") ")
                && fields.split_ascii_whitespace().nth(3) == Some(pid)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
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
