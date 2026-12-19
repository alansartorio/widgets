//! A credentials file in the data dir, kept fresh by a configured command.

use anyhow::{Context, Result, anyhow};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

/// Don't run a refresh command more than once per 5 minutes, so an unreachable
/// token host doesn't mean an ssh on every poll.
const REFRESH_MIN_INTERVAL: u64 = 5 * 60;

pub struct Credentials {
    pub file: PathBuf,
    pub stamp: PathBuf,
    /// The env var holding the shell command whose stdout replaces `file`.
    pub command_env: &'static str,
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is before the epoch")
        .as_secs()
}

fn age_of(path: &std::path::Path) -> Option<u64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    Some(now_secs().saturating_sub(modified.duration_since(UNIX_EPOCH).ok()?.as_secs()))
}

impl Credentials {
    fn command(&self) -> Option<String> {
        std::env::var(self.command_env)
            .ok()
            .filter(|s| !s.trim().is_empty())
    }

    /// Whether this machine has anything to work with: a command or a file.
    pub fn configured(&self) -> bool {
        self.command().is_some() || self.file.is_file()
    }

    pub fn read(&self) -> Option<String> {
        fs::read_to_string(&self.file).ok()
    }

    /// Run the refresh command and persist its output if `valid` accepts it.
    ///
    /// Throttled unless `force` is set. Only output that `valid` accepts
    /// replaces the file, so a broken host never clobbers a working token.
    pub fn refresh(&self, force: bool, valid: impl Fn(&str) -> bool) -> Result<()> {
        if !force
            && let Some(age) = age_of(&self.stamp)
            && age < REFRESH_MIN_INTERVAL
        {
            return Err(anyhow!("last refresh attempt was {age}s ago"));
        }
        if let Some(parent) = self.stamp.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&self.stamp, "")?;

        let cmd = self.command().context("refresh command not set")?;
        let output = Command::new("sh")
            .arg("-c")
            .arg(&cmd)
            .output()
            .context("running refresh command")?;
        if !output.status.success() {
            return Err(anyhow!(
                "refresh command failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }

        let fetched = String::from_utf8(output.stdout)?;
        let fetched = fetched.trim();
        if !valid(fetched) {
            return Err(anyhow!("refresh output held no live credentials"));
        }

        if let Some(parent) = self.file.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&self.file, fetched)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&self.file, fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }
}

/// Epoch seconds to the RFC 3339 form readings store their resets in.
pub fn rfc3339(secs: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(secs, 0).map(|t| t.to_rfc3339())
}
