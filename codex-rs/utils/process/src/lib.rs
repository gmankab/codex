//! Command construction for background processes that must not allocate a Windows console.
//! Callers retain control of environment, stdio, and process lifetime. Interactive,
//! detached, and private-desktop launches must select their own console policy.

use std::ffi::OsStr;
use std::fs::File;
use std::fs::TryLockError;
use std::io;
use std::path::Path;
use std::process::Command;

/// Terminals can outlive a turn and must finish even when quota runs out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity {
    Turn,
    Terminal,
}

impl Activity {
    pub fn lock_name(self) -> &'static str {
        match self {
            Self::Turn => "active-turns.lock",
            Self::Terminal => "active-terminals.lock",
        }
    }

    fn open(self, home: &Path) -> io::Result<File> {
        File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(home.join(self.lock_name()))
    }

    /// Each operation holds a shared lock until it finishes or the process exits.
    pub fn track(self, home: &Path) -> io::Result<File> {
        let file = self.open(home)?;
        file.lock_shared()?;
        Ok(file)
    }

    pub fn is_active(self, home: &Path) -> io::Result<bool> {
        match self.open(home)?.try_lock() {
            Ok(()) => Ok(false),
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(err)) => Err(err),
        }
    }
}

/// Construct a background command, suppressing console allocation on Windows.
/// Convert with `tokio::process::Command::from` for asynchronous execution.
/// Subsequent Windows `creation_flags` calls must retain `CREATE_NO_WINDOW`.
pub fn background_command(program: impl AsRef<OsStr>) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        let mut command = Command::new(program);
        command.creation_flags(/*flags*/ 0x0800_0000); // CREATE_NO_WINDOW
        command
    }
    #[cfg(not(windows))]
    Command::new(program)
}

#[cfg(all(test, windows))]
#[path = "background_command_tests.rs"]
mod tests;
