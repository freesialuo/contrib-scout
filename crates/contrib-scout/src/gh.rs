//! The only way out to GitHub: the `gh` CLI, run as a subprocess.
//!
//! `gh` owns authentication, hosts and proxies; this module only builds the
//! argument vector (never a shell string) and reads JSON back. The [`Api`]
//! trait lets tests replace GitHub with canned answers.

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// What the rest of the tool needs from GitHub.
pub trait Api {
    /// A REST `GET` with query parameters; returns the JSON body.
    fn rest_get(&self, path: &str, params: &[(&str, String)]) -> Result<Value>;

    /// A GraphQL query. Returns `data` and the messages of any `errors`
    /// (GitHub answers partially, e.g. `NOT_FOUND` for one aliased field).
    /// Fails only when there is no `data` at all.
    fn graphql(&self, query: &str, variables: &Value) -> Result<(Value, Vec<GraphqlError>)>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphqlError {
    /// First element of the error's `path`, e.g. the alias that failed.
    pub field: Option<String>,
    pub kind: Option<String>,
    pub message: String,
}

/// [`Api`] over the real `gh` executable.
pub struct Gh {
    program: PathBuf,
    timeout: Duration,
}

impl Gh {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            timeout: Duration::from_secs(120),
        }
    }

    fn run(&self, args: &[String], stdin: Option<Vec<u8>>) -> Result<Output> {
        let mut command = Command::new(&self.program);
        command
            .args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("NO_COLOR", "1")
            .env_remove("CLICOLOR_FORCE")
            .env("CLICOLOR", "0")
            .env("GH_PAGER", "cat")
            // GH_REPO would fill {owner}/{repo} placeholders from the caller's shell.
            .env_remove("GH_REPO")
            .env_remove("GH_FORCE_TTY")
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                anyhow!(
                    "gh not found ({}); install the GitHub CLI and run `gh auth login`",
                    self.program.display()
                )
            } else {
                anyhow!("failed to start {}: {error}", self.program.display())
            }
        })?;
        let writer = match (child.stdin.take(), stdin) {
            (Some(mut pipe), Some(bytes)) => Some(thread::spawn(move || {
                // If gh exits early the pipe closes; its exit status says why.
                let _ = pipe.write_all(&bytes);
            })),
            _ => None,
        };
        let stdout = drain(child.stdout.take());
        let stderr = drain(child.stderr.take());
        let deadline = Instant::now() + self.timeout;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                bail!("gh timed out after {}s", self.timeout.as_secs());
            }
            thread::sleep(Duration::from_millis(10));
        };
        if let Some(writer) = writer {
            let _ = writer.join();
        }
        Ok(Output {
            success: status.success(),
            stdout: stdout
                .join()
                .map_err(|_| anyhow!("stdout reader panicked"))?,
            stderr: stderr
                .join()
                .map_err(|_| anyhow!("stderr reader panicked"))?,
        })
    }
}

struct Output {
    success: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Output {
    fn invalid_json(&self, path: &str) -> String {
        let preview: String = String::from_utf8_lossy(&self.stdout)
            .chars()
            .take(80)
            .collect();
        format!("gh api {path}: gh succeeded but its output is not JSON (starts with {preview:?})")
    }

    fn stderr_text(&self) -> String {
        let text = String::from_utf8_lossy(&self.stderr).trim().to_owned();
        if text.is_empty() {
            "(no message)".into()
        } else {
            text.chars().take(500).collect()
        }
    }
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buffer = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buffer);
        }
        buffer
    })
}

/// Rejects paths gh would misread: flags, `{placeholders}`, absolute URLs.
fn check_path(path: &str) -> Result<()> {
    if path.is_empty()
        || path.starts_with('-')
        || path.contains("://")
        || path.contains(['{', '}', '#'])
        || path.chars().any(char::is_control)
    {
        bail!("refusing API path {path:?}");
    }
    Ok(())
}

impl Api for Gh {
    fn rest_get(&self, path: &str, params: &[(&str, String)]) -> Result<Value> {
        check_path(path)?;
        let mut args: Vec<String> = ["api", "--method", "GET"].map(String::from).to_vec();
        args.extend(["-H".into(), "Accept: application/vnd.github+json".into()]);
        for (name, value) in params {
            // With --method GET, gh sends -f fields as query parameters, encoded.
            args.extend(["-f".into(), format!("{name}={value}")]);
        }
        args.push(path.to_owned());
        let output = self.run(&args, None)?;
        if !output.success {
            // gh prints only the status line; GitHub's reasons are in the body.
            let stderr = output.stderr_text();
            let reasons: Vec<String> = rest_error_reasons(&output.stdout)
                .into_iter()
                .filter(|reason| !stderr.contains(reason.as_str()))
                .collect();
            if reasons.is_empty() {
                bail!("gh api {path}: {stderr}");
            }
            bail!("gh api {path}: {stderr} ({})", reasons.join("; "));
        }
        serde_json::from_slice(&output.stdout).with_context(|| output.invalid_json(path))
    }

    fn graphql(&self, query: &str, variables: &Value) -> Result<(Value, Vec<GraphqlError>)> {
        let args: Vec<String> = ["api", "graphql", "--input", "-"]
            .map(String::from)
            .to_vec();
        let body = serde_json::to_vec(&json!({ "query": query, "variables": variables }))?;
        let output = self.run(&args, Some(body))?;
        // gh exits 1 when the body carries `errors`, even with usable `data`.
        let Ok(response) = serde_json::from_slice::<Value>(&output.stdout) else {
            if output.success {
                bail!("{}", output.invalid_json("graphql"));
            }
            let stderr = output.stderr_text();
            // GitHub answers a query that ran too long with 502 / 504.
            let hint = if stderr.contains("HTTP 50") {
                " (GitHub's side: nothing was cached, run it again)"
            } else {
                ""
            };
            bail!("gh api graphql: {stderr}{hint}");
        };
        let (data, errors) = split_graphql(response).map_err(|error| {
            if output.success {
                error
            } else {
                anyhow!("{error} ({})", output.stderr_text())
            }
        })?;
        // A failed exit with nothing in `errors` to say why is still a failure.
        if !output.success && errors.is_empty() {
            bail!("gh api graphql: {}", output.stderr_text());
        }
        Ok((data, errors))
    }
}

/// The `message` and `errors[].message` of a REST error body, if any.
fn rest_error_reasons(stdout: &[u8]) -> Vec<String> {
    let Ok(body) = serde_json::from_slice::<Value>(stdout) else {
        return Vec::new();
    };
    let mut reasons: Vec<String> = body["message"]
        .as_str()
        .map(str::to_owned)
        .into_iter()
        .collect();
    for error in body["errors"].as_array().into_iter().flatten() {
        // Usually objects with a message; some endpoints list plain strings.
        if let Some(message) = error["message"].as_str().or(error.as_str()) {
            reasons.push(message.to_owned());
        }
    }
    reasons
}

/// Splits a GraphQL response into `data` and its errors.
pub fn split_graphql(response: Value) -> Result<(Value, Vec<GraphqlError>)> {
    let errors: Vec<GraphqlError> = response
        .get("errors")
        .and_then(Value::as_array)
        .map(|errors| {
            errors
                .iter()
                .map(|error| GraphqlError {
                    field: error
                        .pointer("/path/0")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    kind: error.get("type").and_then(Value::as_str).map(str::to_owned),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error")
                        .to_owned(),
                })
                .collect()
        })
        .unwrap_or_default();
    match response.get("data") {
        Some(data) if !data.is_null() => Ok((data.clone(), errors)),
        _ => {
            let messages: Vec<&str> = errors.iter().map(|e| e.message.as_str()).collect();
            bail!("GitHub GraphQL error: {}", messages.join("; "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_partial_data() {
        let (data, errors) = split_graphql(json!({
            "data": {"repo": {"x": 1}, "org": null},
            "errors": [{"type": "NOT_FOUND", "path": ["org"], "message": "nope"}]
        }))
        .unwrap();
        assert_eq!(data["repo"]["x"], 1);
        assert_eq!(errors[0].field.as_deref(), Some("org"));
        assert_eq!(errors[0].kind.as_deref(), Some("NOT_FOUND"));
    }

    #[test]
    fn fails_without_data() {
        let error = split_graphql(json!({"errors": [{"message": "bad"}]})).unwrap_err();
        assert!(error.to_string().contains("bad"));
    }

    #[test]
    fn reads_rest_error_reasons() {
        let body = br#"{"message": "Validation Failed", "errors": [
            {"message": "The listed users cannot be searched", "code": "invalid"}, "plain"
        ], "status": "422"}"#;
        assert_eq!(
            rest_error_reasons(body),
            [
                "Validation Failed",
                "The listed users cannot be searched",
                "plain"
            ]
        );
        assert!(rest_error_reasons(b"not json").is_empty());
        assert!(rest_error_reasons(b"").is_empty());
    }

    #[test]
    fn refuses_odd_paths() {
        for path in ["", "-x", "https://evil/x", "repos/{owner}", "a#b"] {
            assert!(check_path(path).is_err(), "{path}");
        }
        assert!(check_path("search/repositories").is_ok());
    }
}
