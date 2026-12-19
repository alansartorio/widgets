//! One poll of every configured provider.

use crate::creds::Credentials;
use crate::models::UsageReading;
use crate::paths::{ClaudeUsagePaths, Paths};
use crate::{claude, pi};

pub const CLAUDE_REFRESH_ENV: &str = "CLAUDE_USAGE_REFRESH_COMMAND";
pub const PI_REFRESH_ENV: &str = "CLAUDE_USAGE_PI_REFRESH_COMMAND";

#[derive(Clone, Debug)]
pub enum Outcome {
    Fresh(UsageReading),
    /// No live token, or the endpoint turned the one we had away.
    Expired,
    /// The endpoint didn't answer usefully; the HTTP status, or 0 for none.
    Failed(u32),
}

#[derive(Clone, Debug)]
pub struct Polled {
    pub source: String,
    pub label: String,
    pub outcome: Outcome,
}

pub struct Poll {
    pub claude_configured: bool,
    pub results: Vec<Polled>,
}

pub fn claude_credentials(paths: &Paths) -> Credentials {
    Credentials {
        file: paths.credentials(),
        stamp: paths.refresh_stamp(),
        command_env: CLAUDE_REFRESH_ENV,
    }
}

pub fn pi_credentials(paths: &Paths) -> Credentials {
    Credentials {
        file: paths.pi_credentials(),
        stamp: paths.pi_refresh_stamp(),
        command_env: PI_REFRESH_ENV,
    }
}

/// `force_refresh` skips the refresh throttle; the daemon sets it on its first
/// poll so a fresh install with stale seed tokens doesn't wait 5 minutes.
pub fn poll_all(paths: &Paths, force_refresh: bool) -> Poll {
    let claude_creds = claude_credentials(paths);
    let pi_creds = pi_credentials(paths);

    let mut results = Vec::new();
    let claude_configured = claude_creds.configured();
    if claude_configured {
        results.push(Polled {
            source: claude::SOURCE.into(),
            label: claude::LABEL.into(),
            outcome: claude::poll(&claude_creds, force_refresh),
        });
    }
    if pi_creds.configured() {
        results.extend(pi::poll(&pi_creds, force_refresh));
    }
    Poll {
        claude_configured,
        results,
    }
}
