//! The only way out to GitHub: `gh search`, run as a subprocess.
//!
//! `gh` owns authentication, proxies, flags and output; this module passes
//! an argument vector (never a shell string) and hands back what it printed.

use anyhow::{anyhow, bail, Result};
use std::ffi::OsStr;
use std::process::{Command, Stdio};

/// Runs `program` (the `gh` executable) with `args` and returns its stdout.
/// A failure is reported in the words `gh` wrote to stderr.
pub fn run(program: &OsStr, args: &[String]) -> Result<Vec<u8>> {
    let output = Command::new(program)
        .args(args)
        // Marks hold no host: every search goes to github.com.
        .env("GH_HOST", "github.com")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("NO_COLOR", "1")
        .env_remove("CLICOLOR_FORCE")
        .env("CLICOLOR", "0")
        .env("GH_PAGER", "cat")
        .env_remove("GH_FORCE_TTY")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            let program = program.to_string_lossy();
            if error.kind() == std::io::ErrorKind::NotFound {
                anyhow!("gh not found ({program}); install the GitHub CLI and run `gh auth login`")
            } else {
                anyhow!("failed to start {program}: {error}")
            }
        })?;
    if !output.status.success() {
        bail!("{}", failure(&String::from_utf8_lossy(&output.stderr)));
    }
    Ok(output.stdout)
}

/// What `gh` said went wrong. After a usage error it prints its whole help:
/// then the first paragraph is the message.
fn failure(stderr: &str) -> &str {
    let stderr = stderr.trim();
    let message = match stderr.split_once("\n\n") {
        Some((first, rest)) if rest.contains("USAGE\n") => first,
        _ => stderr,
    };
    if message.is_empty() {
        "gh failed without a message"
    } else {
        message
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_is_worded_as_gh_worded_it() {
        let usage = "unknown flag: --nope\n\nSearch for issues on GitHub.\n\nUSAGE\n  gh search issues [<query>] [flags]\n";
        assert_eq!(failure(usage), "unknown flag: --nope");
        let limit = "HTTP 403: API rate limit exceeded (https://api.github.com/search/issues)\n";
        assert_eq!(failure(limit), limit.trim());
        let two = "Invalid search query \"x\".\n\nThe listed users cannot be searched.";
        assert_eq!(failure(two), two);
        assert_eq!(failure(" \n"), "gh failed without a message");
    }
}
