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
    /// Last cumulative usage per thread; loaded from disk on first use.
    totals: Mutex<Option<BTreeMap<String, Saved>>>,
}

/// One thread's last cumulative usage, kept in `codex-sessions.json` in the campaign's
/// state directory so a follow-up after an engine restart is charged only its own turn.
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct Saved {
    usage: TokenUsage,
    /// Unix seconds; the oldest entries are dropped past `KEEP_THREADS`.
    at: u64,
}

const KEEP_THREADS: usize = 500;

impl CodexCli {
    pub fn new(command: Vec<String>) -> Self {
        Self {
            command,
            totals: Mutex::default(),
        }
    }

    // Codex reports cumulative counters for each thread, including on resume.
    // Normalize before the pool settles the reservation or logs the attempt.
    fn account(&self, state_dir: &std::path::Path, result: &mut AgentResult, resumed_id: Option<&str>) {
        let Some(total) = result.token_usage else {
            return;
        };
        let Some(id) = result.session.as_deref().or(resumed_id) else {
            return;
        };
        let path = state_dir.join("codex-sessions.json");
        let mut guard = self.totals.lock().unwrap();
        let totals = guard.get_or_insert_with(|| crate::jsonio::read_json(&path).unwrap_or_default());
        let previous = totals.insert(id.to_owned(), Saved { usage: total, at: crate::models::now_unix() });
        if resumed_id == Some(id) {
            if let Some(prev) = previous {
                result.set_usage(Some(total.since(prev.usage)));
            }
        }
        if totals.len() > KEEP_THREADS {
            let mut by_age: Vec<(u64, String)> = totals.iter().map(|(k, v)| (v.at, k.clone())).collect();
            by_age.sort();
            for (_, k) in by_age.iter().take(totals.len() - KEEP_THREADS) {
                totals.remove(k);
            }
        }
        let _ = std::fs::create_dir_all(state_dir);
        let _ = crate::jsonio::write_atomic(&path, &*totals);
    }
}

fn allows_null(schema: &Value) -> bool {
    match &schema["type"] {
        Value::String(t) => t == "null",
        Value::Array(ts) => ts.iter().any(|t| t == "null"),
        _ => schema["anyOf"].as_array().is_some_and(|alts| alts.iter().any(allows_null)),
    }
}

/// The reply schema in the strict form `--output-schema` accepts (every object lists
/// its properties, forbids others, and requires all of them), or `None` when it has
/// no strict form. An optional property that already allows `null` becomes required:
/// the replies that validate are unchanged. Live check, codex-cli 0.179.0: a map
/// (`additionalProperties: <schema>`) is refused with `invalid_json_schema`.
pub fn strict_schema(schema: &Value) -> Option<Value> {
    match schema {
        Value::Object(m) => {
            let mut out = serde_json::Map::new();
            for (k, v) in m {
                out.insert(k.clone(), if k == "additionalProperties" { v.clone() } else { strict_schema(v)? });
            }
            let is_object = match &m.get("type") {
                Some(Value::String(t)) => t == "object",
                Some(Value::Array(ts)) => ts.iter().any(|t| t == "object"),
                _ => false,
            };
            if is_object {
                let props = m.get("properties")?.as_object()?;
                if m.get("additionalProperties") != Some(&Value::Bool(false)) {
                    return None;
                }
                let required: Vec<&str> = m.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
                if props.iter().any(|(k, v)| !required.contains(&k.as_str()) && !allows_null(v)) {
                    return None;
                }
                out.insert("required".into(), Value::Array(props.keys().map(|k| Value::String(k.clone())).collect()));
            }
            Some(Value::Object(out))
        }
        Value::Array(a) => a.iter().map(strict_schema).collect::<Option<Vec<_>>>().map(Value::Array),
        other => Some(other.clone()),
    }
}

/// `codex login status`. With `subscription` (the default, `use_subscription = true`)
/// only a ChatGPT login counts, since agents run with API keys stripped; otherwise any
/// login (an API key too) does.
pub fn login_status(command: &[String], subscription: bool) -> (bool, String) {
    let Some((prog, pre)) = command.split_first() else {
        return (false, "codex: no command configured".into());
    };
    let mut cmd = Command::new(prog);
    cmd.args(pre).args(["login", "status"]);
    if subscription {
        cmd.env_remove("OPENAI_API_KEY").env_remove("CODEX_API_KEY");
    }
    match proc::run(&mut cmd, None, Duration::from_secs(6)) {
        Ok(out) => {
            let status = format!("{}{}", out.stdout_lossy(), out.stderr_lossy()).to_lowercase();
            let chatgpt = status.contains("logged in using chatgpt");
            match (out.status == Some(0), chatgpt, subscription) {
                (true, true, _) => (true, "codex: signed in with ChatGPT".into()),
                (true, false, false) if status.contains("logged in") && !status.contains("not logged in") => (true, "codex: signed in".into()),
                (_, _, true) => (false, "codex: ChatGPT login required (vdash login codex)".into()),
                _ => (false, "codex: not logged in (vdash login codex)".into()),
            }
        }
        Err(e) => (false, format!("codex: {}", e.message)),
    }
}

/// Sort a failed turn. `from_codex` is true when the text is Codex's own error event
/// (`error` / `turn.failed`); only then can it mean a rejected model or a usage limit.
/// Plain stderr is too noisy for that: it is checked for a missing login only.
/// Live wording, codex-cli 0.179.0: "The '<m>' model is not supported when using
/// Codex with a ChatGPT account."; API errors carry `"code":"model_not_found"`.
fn classify(message: &str, from_codex: bool) -> Failure {
    let lower = message.to_lowercase();
    if super::looks_like_not_logged_in(message) || lower.contains("401 unauthorized") || lower.contains("run codex login") {
        return Failure::NotLoggedIn;
    }
    if !from_codex {
        return Failure::Crash;
    }
    if lower.contains("model_not_found") || lower.contains("model is not supported") {
        Failure::ModelUnavailable(crate::util::clip(message, 200, false))
    } else if lower.contains("usage_limit_reached") || lower.contains("\"status\":429") || super::looks_like_quota(message) {
        Failure::Quota
    } else {
        Failure::Crash
    }
}

fn strip_code_fence(s: &str) -> &str {
    let t = s.trim();
    if let Some(rest) = t.strip_prefix("```") {
        if let Some((_, body)) = rest.split_once('\n') {
            if let Some(inner) = body.trim_end().strip_suffix("```") {
                return inner.trim();
            }
        }
    }
    t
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
            // Keep the last non-empty message; an empty one never hides an earlier one.
            Some("turn.failed") => {
                if let Some(m) = v["error"]["message"].as_str().filter(|m| !m.is_empty()) {
                    error = Some(m.to_owned());
                }
            }
            Some("error") => {
                if let Some(m) = v["message"].as_str().filter(|m| !m.is_empty()) {
                    error = Some(m.to_owned());
                }
            }
            _ => {}
        }
    }
    if success && completed {
        r.structured = serde_json::from_str::<Value>(strip_code_fence(&r.text))
            .ok()
            .filter(Value::is_object);
    } else {
        let from_codex = error.is_some();
        r.text = error.unwrap_or_else(|| stderr.trim().to_owned());
        r.failure = Some(classify(&r.text, from_codex));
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
        // Proof workers may reach the network (online Loogle via `vdash search`), as
        // Claude agents have WebSearch/WebFetch; readers and the critic stay offline.
        if call.profile == Profile::Lean {
            cmd.args(["-c", "sandbox_workspace_write.network_access=true"]);
        }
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
        // Codex enforces the reply shape itself when the schema has a strict form;
        // otherwise the schema goes in the prompt and the validator catches mistakes.
        let mut _schema_file = None;
        let written = strict_schema(&call.schema).and_then(|strict| {
            let mut f = tempfile::NamedTempFile::new().ok()?;
            std::io::Write::write_all(&mut f, strict.to_string().as_bytes()).ok()?;
            Some(f)
        });
        let shape = match written {
            Some(f) => {
                cmd.arg("--output-schema").arg(f.path());
                _schema_file = Some(f);
                "Return one JSON object.".to_string()
            }
            None => format!("Return one JSON object matching this schema:\n{}", call.schema),
        };
        let resume = call
            .resume
            .as_ref()
            .filter(|r| r.session.backend == self.kind() && call.profile != Profile::None);
        let prompt = if let Some(r) = resume {
            cmd.arg("resume").arg(&r.session.id);
            format!("{}\n\n{shape}", call.prompt)
        } else {
            format!("{}\n\n{}\n\n{shape}", call.skill, call.prompt)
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
        self.account(&ctx.state_dir, &mut result, resume.map(|r| r.session.id.as_str()));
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
        let dir = tempfile::tempdir().unwrap();
        let cli = CodexCli::new(vec![]);
        let run = |cli: &CodexCli, id: &str, resumed, n| {
            let mut r = AgentResult {
                session: Some(id.to_string()),
                ..Default::default()
            };
            r.set_usage(Some(TokenUsage::total_only(n)));
            cli.account(dir.path(), &mut r, resumed);
            r.tokens.unwrap()
        };
        let account = |id: &str, resumed, n| run(&cli, id, resumed, n);
        assert_eq!(account("a", None, 20), 20);
        assert_eq!(account("b", None, 70), 70);
        assert_eq!(account("a", Some("a"), 30), 10);
        assert_eq!(account("a", Some("a"), 35), 5);
        assert_eq!(account("b", Some("b"), 3), 3);
        assert_eq!(account("new", Some("a"), 100), 100);
        // After a restart (a new backend), a follow-up is still charged only its turn.
        let restarted = CodexCli::new(vec![]);
        assert_eq!(run(&restarted, "a", Some("a"), 50), 15);
    }

    #[test]
    fn login_status_requires_chatgpt_only_in_subscription_mode() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("codex.sh");
        std::fs::write(&script, "echo 'Logged in using an API key - sk-...'\n").unwrap();
        let cmd = vec!["sh".to_string(), script.display().to_string()];
        assert_eq!(login_status(&cmd, true), (false, "codex: ChatGPT login required (vdash login codex)".into()));
        assert_eq!(login_status(&cmd, false), (true, "codex: signed in".into()));
        std::fs::write(&script, "echo 'Logged in using ChatGPT'\n").unwrap();
        assert!(login_status(&cmd, true).0);
        std::fs::write(&script, "echo 'Not logged in'\n").unwrap();
        assert!(!login_status(&cmd, false).0);
        std::fs::write(&script, "echo 'Not logged in'; exit 1\n").unwrap();
        assert_eq!(login_status(&cmd, false).1, "codex: not logged in (vdash login codex)");
        assert!(!login_status(&[], true).0);
    }

    #[test]
    fn strict_schemas_for_every_reply_that_has_one() {
        use crate::schemas::Reply;
        let strict: Vec<&str> = Reply::ALL.iter().filter(|r| strict_schema(r.schema()).is_some()).map(|r| r.name()).collect();
        // Only the lead summary's goal_status map has no strict form.
        assert_eq!(strict.len(), Reply::ALL.len() - 1, "{strict:?}");
        assert!(strict_schema(Reply::LeadSummary.schema()).is_none());
        // The worker's nullable `amendment` becomes required; a reply with it set to
        // null still validates against the original schema.
        let w = strict_schema(Reply::Worker.schema()).unwrap();
        assert!(w["required"].as_array().unwrap().iter().any(|k| k == "amendment"));
        let reply = serde_json::json!({"goal_id": "g", "status": "stuck", "lean_names": [], "new_definitions": [], "notes": "", "amendment": null});
        assert!(crate::schemas::validate(&reply, Reply::Worker.schema()).is_empty());
        // An optional property that may not be null has no strict form.
        assert!(strict_schema(&serde_json::json!({"type": "object", "properties": {"a": {"type": "string"}}, "required": [], "additionalProperties": false})).is_none());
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
        // Codex's real wording for a bad model (live, codex-cli 0.179.0).
        let bad_model = r#"{"type":"error","message":"The 'no-such-model' model is not supported when using Codex with a ChatGPT account."}"#;
        assert!(matches!(parse(bad_model, "", false).failure, Some(Failure::ModelUnavailable(_))));
        // Noise on stderr is never a rejected model or a usage limit.
        assert_eq!(parse("", "warning: model file not found; retry after 429 ms", false).failure, Some(Failure::Crash));
        // An empty error event does not hide the real one.
        let two = "{\"type\":\"turn.failed\",\"error\":{\"message\":\"usage_limit_reached\"}}\n{\"type\":\"error\",\"message\":\"\"}";
        assert_eq!(parse(two, "", false).failure, Some(Failure::Quota));
        assert_eq!(
            parse(
                r#"{"type":"turn.failed","error":{"message":"usage limit reached"}}"#,
                "",
                false
            )
            .failure,
            Some(Failure::Quota)
        );
        // Fenced JSON (possible when a schema has no strict form, e.g. LeadSummary) still parses.
        let fenced = r#"{"type":"item.completed","item":{"type":"agent_message","text":"```json\n{\"answer\":9}\n```"}}
{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#;
        assert_eq!(parse(fenced, "", true).structured.unwrap()["answer"], 9);
    }
}
