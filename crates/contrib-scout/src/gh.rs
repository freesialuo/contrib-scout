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
    let mut command = Command::new(program);
    command
        .args(args)
        // Marks hold no host: every search goes to github.com.
        .env("GH_HOST", "github.com")
        // Its output is read from a pipe, so it is plain unless forced.
        .env_remove("CLICOLOR_FORCE")
        .env_remove("GH_FORCE_TTY")
        .stdin(Stdio::null());
    #[cfg(target_os = "linux")]
    cancel_with_parent(&mut command);
    let output = command.output().map_err(|error| {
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

/// A launcher or timeout can signal the CLI's PID while it waits for gh.
#[cfg(target_os = "linux")]
fn cancel_with_parent(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    let parent = std::process::id();
    // SAFETY: the post-fork hook only invokes system calls and constructs
    // errno-based errors. It does not allocate or acquire locks.
    unsafe {
        command.pre_exec(move || {
            let signal = libc::SIGKILL as libc::c_ulong;
            let unused: libc::c_ulong = 0;
            if libc::prctl(libc::PR_SET_PDEATHSIG, signal, unused, unused, unused) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // If the CLI already exited between fork and prctl, no signal
            // will arrive. Decline to start gh under its new parent.
            if libc::getppid() as u32 != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ECANCELED));
            }
            Ok(())
        });
    }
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
