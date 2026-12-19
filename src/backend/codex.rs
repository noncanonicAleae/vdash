//! Headless Codex CLI backend.

use super::TokenUsage;
use super::{AgentCall, AgentResult, Backend, Failure, Profile};
use crate::{config::BackendKind, paths::Ctx, proc};
use serde_json::Value;
use std::collections::BTreeMap;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub struct CodexCli {
    pub command: Vec<String>,
    totals: Mutex<BTreeMap<String, TokenUsage>>,
}

impl CodexCli {
    pub fn new(command: Vec<String>) -> Self {
        Self {
            command,
            totals: Mutex::default(),
        }
    }

    // Codex reports cumulative counters for each thread, including on resume.
    // Normalize before the pool settles the reservation or logs the attempt.
    fn account(&self, result: &mut AgentResult, resumed_id: Option<&str>) {
        let Some(total) = result.token_usage else {
            return;
        };
        let Some(id) = result.session.as_deref().or(resumed_id) else {
            return;
        };
        let mut totals = self.totals.lock().unwrap();
        let previous = totals.insert(id.to_owned(), total);
        if resumed_id == Some(id) {
            if let Some(prev) = previous {
                result.set_usage(Some(total.since(prev)));
            }
        }
    }
}

pub fn login_status(command: &[String]) -> (bool, String) {
    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..])
        .args(["login", "status"])
        .env_remove("OPENAI_API_KEY")
        .env_remove("CODEX_API_KEY");
    match proc::run(&mut cmd, None, Duration::from_secs(6)) {
        Ok(out) => {
            let status = format!("{}{}", out.stdout_lossy(), out.stderr_lossy());
            if out.status == Some(0) && status.to_lowercase().contains("logged in using chatgpt") {
                (true, "codex: signed in with ChatGPT".into())
            } else {
                (
                    false,
                    "codex: ChatGPT login required (vdash login codex)".into(),
                )
            }
        }
        Err(e) => (false, format!("codex: {}", e.message)),
    }
}

fn classify(message: &str) -> Failure {
    let lower = message.to_lowercase();
    if super::looks_like_not_logged_in(message)
        || lower.contains("401 unauthorized")
        || lower.contains("run codex login")
    {
        Failure::NotLoggedIn
    } else if lower.contains("model_not_found")
        || (lower.contains("model")
            && [
                "not supported",
                "does not exist",
                "not found",
                "not available",
            ]
            .iter()
            .any(|s| lower.contains(s)))
    {
        Failure::ModelUnavailable(crate::util::clip(message, 200, false))
    } else if super::looks_like_quota(message)
        || lower.contains("usage_limit_reached")
        || lower.contains("429")
    {
        Failure::Quota
    } else {
        Failure::Crash
    }
}

fn parse(stdout: &str, stderr: &str, success: bool) -> AgentResult {
    let mut r = AgentResult {
        raw: stdout.into(),
        ..Default::default()
    };
    let mut completed = false;
    let mut error = None;
    for line in stdout.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match v["type"].as_str() {
            Some("thread.started") => r.session = v["thread_id"].as_str().map(str::to_owned),
            Some("item.completed") if v["item"]["type"] == "agent_message" => {
                r.text = v["item"]["text"].as_str().unwrap_or_default().into();
            }
            Some("turn.completed") => {
                completed = true;
                r.set_usage(super::TokenUsage::codex(&v["usage"]));
            }
            Some("turn.failed") => {
                error = Some(
                    v["error"]["message"]
                        .as_str()
                        .unwrap_or("turn failed")
                        .to_owned(),
                )
            }
            Some("error") => error = v["message"].as_str().map(str::to_owned),
            _ => {}
        }
    }
    if success && completed {
        r.structured = serde_json::from_str::<Value>(r.text.trim())
            .ok()
            .filter(Value::is_object);
    } else {
        r.text = error.unwrap_or_else(|| stderr.trim().to_owned());
        r.failure = Some(classify(&r.text));
        r.raw.push_str(stderr);
        if r.failure == Some(Failure::Quota) {
            r.retry_after = super::quota_reset(&r.text);
        }
    }
    r
}

impl Backend for CodexCli {
    fn kind(&self) -> BackendKind {
        BackendKind::Codex
    }

    fn run(&self, ctx: &Ctx, call: &AgentCall) -> AgentResult {
        let start = Instant::now();
        let mut cmd = Command::new(&self.command[0]);
        cmd.args(&self.command[1..]).args([
            "exec",
            "--ignore-user-config",
            "--ignore-rules",
            "--skip-git-repo-check",
            "--json",
            "-c",
            "approval_policy=\"never\"",
            "--disable",
            "apps",
            "--disable",
            "plugins",
            "-c",
            "web_search=\"disabled\"",
            "--sandbox",
            if call.profile == Profile::Lean {
                "workspace-write"
            } else {
                "read-only"
            },
        ]);
        if ctx.cfg.use_subscription {
            cmd.args(["-c", "forced_login_method=\"chatgpt\""]);
        }
        super::scrub_env(&mut cmd, ctx);
        cmd.current_dir(&call.cwd);
        // The critic may see only the supplied amendment materials. Avoid automatic
        // project instructions and disable shell tools as well as workspace writes.
        let _isolated;
        if call.profile == Profile::None {
            _isolated = match tempfile::tempdir() {
                Ok(dir) => dir,
                Err(e) => {
                    return AgentResult {
                        backend: Some(self.kind()),
                        failure: Some(Failure::AgentError(e.to_string())),
                        not_started: true,
                        ..Default::default()
                    }
                }
            };
            cmd.current_dir(_isolated.path())
                .env_remove("VDASH_CAMPAIGN")
                .args([
                    "--disable",
                    "shell_tool",
                    "--disable",
                    "unified_exec",
                    "--ephemeral",
                ]);
        }
        if let Some(model) = &call.model {
            cmd.arg("--model").arg(model);
        }
        let resume = call
            .resume
            .as_ref()
            .filter(|r| r.session.backend == self.kind() && call.profile != Profile::None);
        let prompt = if let Some(r) = resume {
            cmd.arg("resume").arg(&r.session.id);
            format!(
                "{}\n\nReturn one JSON object matching this schema:\n{}",
                call.prompt, call.schema
            )
        } else {
            format!(
                "{}\n\n{}\n\nReturn one JSON object matching this schema:\n{}",
                call.skill, call.prompt, call.schema
            )
        };
        cmd.arg("-");
        let mut result = match proc::run(&mut cmd, Some(prompt.as_bytes()), call.timeout) {
            Ok(out) if out.timed_out => AgentResult {
                failure: Some(Failure::Timeout),
                raw: out.stdout_lossy(),
                ..Default::default()
            },
            Ok(out) => parse(
                &out.stdout_lossy(),
                &out.stderr_lossy(),
                out.status == Some(0),
            ),
            Err(e) => AgentResult {
                failure: Some(Failure::Crash),
                raw: e.message,
                not_started: true,
                ..Default::default()
            },
        };
        self.account(&mut result, resume.map(|r| r.session.id.as_str()));
        if call.profile == Profile::None {
            result.session = None;
        }
        result.backend = Some(self.kind());
        result.model = call.model.clone();
        result.seconds = start.elapsed().as_secs_f64();
        result.resumed = resume.is_some();
        result.argv = std::iter::once(cmd.get_program())
            .chain(cmd.get_args())
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_thread_counters_are_independent_and_tolerate_resets() {
        let cli = CodexCli::new(vec![]);
        let account = |id: &str, resumed, n| {
            let mut r = AgentResult {
                session: Some(id.to_string()),
                ..Default::default()
            };
            r.set_usage(Some(TokenUsage::total_only(n)));
            cli.account(&mut r, resumed);
            r.tokens.unwrap()
        };
        assert_eq!(account("a", None, 20), 20);
        assert_eq!(account("b", None, 70), 70);
        assert_eq!(account("a", Some("a"), 30), 10);
        assert_eq!(account("a", Some("a"), 35), 5);
        assert_eq!(account("b", Some("b"), 3), 3);
        assert_eq!(account("new", Some("a"), 100), 100);
    }

    #[test]
    fn completed_turn_uses_last_agent_message() {
        let stream = r#"{"type":"thread.started","thread_id":"thread"}
{"type":"item.completed","item":{"type":"agent_message","text":"Checking"}}
{"type":"item.completed","item":{"type":"agent_message","text":"{\"answer\":4}"}}
{"type":"turn.completed","usage":{"input_tokens":10,"cached_input_tokens":8,"output_tokens":2}}"#;
        let r = parse(stream, "", true);
        assert_eq!(r.structured.unwrap()["answer"], 4);
        assert_eq!(r.tokens, Some(12));
        assert_eq!(r.session.as_deref(), Some("thread"));
        assert_eq!(parse(stream, "error", false).failure, Some(Failure::Crash));
        assert_eq!(
            parse("", "not logged in", false).failure,
            Some(Failure::NotLoggedIn)
        );
        assert_eq!(
            parse(
                r#"{"type":"turn.failed","error":{"message":"usage limit reached"}}"#,
                "",
                false
            )
            .failure,
            Some(Failure::Quota)
        );
    }
}
