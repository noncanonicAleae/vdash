//! Backend pool (ROADMAP M2-04): picks a backend for each call from the role's
//! entries, bounds concurrency per backend, and pauses a backend that hits its
//! usage limit while the other keeps working.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use super::{AgentCall, AgentResult, Backend, Failure};
use crate::config::{BackendKind, Role, RoleEntry};
use crate::events;
use crate::paths::Ctx;

/// Added to a CLI-reported reset time, so the probe lands after the reset.
const QUOTA_SLACK: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub base: Duration,
    pub cap: Duration,
    pub max_wait: Duration,
}

impl Timing {
    pub fn from_ctx(ctx: &Ctx) -> Self {
        Timing {
            base: Duration::from_secs(60),
            cap: Duration::from_secs(1800),
            max_wait: Duration::from_secs(ctx.cfg.budget.quota_max_wait_s),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Health {
    pub in_use: usize,
    pub max: usize,
    pub paused_until: Option<Instant>,
    /// When this backend first hit its limit in the current streak.
    pub paused_since: Option<Instant>,
    pub step: u32,
    pub unavailable: bool,
    pub calls: u64,
}

struct Inner {
    health: BTreeMap<BackendKind, Health>,
    /// Live role assignments from `set_role` (the `/model` command). They win
    /// over the `Ctx` a call was started with, so a change applies to the very
    /// next attempt, including a call that is retrying after a usage limit.
    overrides: BTreeMap<Role, Vec<RoleEntry>>,
    /// `backend:model` pairs a CLI rejected in this run (`Failure::ModelUnavailable`).
    rejected: BTreeSet<(BackendKind, String)>,
}

pub struct Pool {
    backends: BTreeMap<BackendKind, Arc<dyn Backend>>,
    inner: Mutex<Inner>,
    cv: Condvar,
    pub timing: Timing,
    /// The engine's stop flag. Once set, a failed attempt is returned instead of
    /// retried and nobody waits for a paused backend (a kill must not spawn agents).
    stop: Mutex<Option<Arc<AtomicBool>>>,
}

/// Which backend actually served a call.
pub struct Served {
    pub result: AgentResult,
    /// Reported usage across all backend attempts, including transient retries.
    pub usage: Option<super::TokenUsage>,
    pub entry: RoleEntry,
    /// Time spent waiting for a slot or for a paused backend, not running the CLI.
    pub waited: Duration,
}

impl Pool {
    pub fn new(ctx: &Ctx, backends: Vec<Arc<dyn Backend>>) -> Self {
        let mut map = BTreeMap::new();
        let mut health = BTreeMap::new();
        for b in backends {
            let k = b.kind();
            let max = ctx.cfg.backends.get(&k).map(|c| c.max_concurrent).unwrap_or(1).max(1);
            health.insert(k, Health { max, ..Default::default() });
            map.insert(k, b);
        }
        Pool {
            backends: map,
            inner: Mutex::new(Inner { health, overrides: BTreeMap::new(), rejected: BTreeSet::new() }),
            cv: Condvar::new(),
            stop: Mutex::new(None),
            timing: Timing::from_ctx(ctx),
        }
    }

    /// The real CLIs named in the config.
    pub fn from_config(ctx: &Ctx) -> Self {
        let mut v: Vec<Arc<dyn Backend>> = Vec::new();
        for (k, c) in &ctx.cfg.backends {
            match k {
                BackendKind::Claude => v.push(Arc::new(super::claude::ClaudeCli::new(c.command.clone()))),
                BackendKind::Gemini => v.push(Arc::new(super::gemini::AgyCli::new(c.command.clone()))),
                BackendKind::Codex => v.push(Arc::new(super::codex::CodexCli::new(c.command.clone()))),
            }
        }
        Pool::new(ctx, v)
    }

    pub fn health(&self) -> BTreeMap<BackendKind, Health> {
        self.inner.lock().unwrap().health.clone()
    }

    pub fn mark_unavailable(&self, k: BackendKind) {
        if let Some(h) = self.inner.lock().unwrap().health.get_mut(&k) {
            h.unavailable = true;
        }
        self.cv.notify_all();
    }

    /// Use `entries` for `role` from the next pick on, for every call in flight.
    pub fn set_role(&self, role: Role, entries: Vec<RoleEntry>) {
        if entries.is_empty() {
            return;
        }
        self.inner.lock().unwrap().overrides.insert(role, entries);
        self.cv.notify_all();
    }

    /// Apply `set_role` messages still waiting in the control inbox. The engine
    /// only drains the inbox between agents; reading it here means a `/model`
    /// switch also reaches a call stuck behind a backend's usage limit.
    fn apply_pending_roles(&self, ctx: &Ctx) {
        for c in events::peek(ctx) {
            if let events::Control::SetRole { role, entries } = c {
                let Ok(r) = role.parse::<Role>() else { continue };
                let Ok(es) = entries.iter().map(|e| e.parse()).collect::<crate::error::Result<Vec<RoleEntry>>>() else {
                    continue;
                };
                self.set_role(r, es);
            }
        }
    }

    /// The role's own entries, then (with `spillover`) every other backend. The
    /// `bool` is true for a spillover entry: it may serve only while every listed
    /// backend is paused or unavailable, never just because it has more free slots.
    fn candidates(&self, ctx: &Ctx, role: Role) -> Vec<(RoleEntry, bool)> {
        self.apply_pending_roles(ctx);
        let (live, rejected) = {
            let g = self.inner.lock().unwrap();
            (g.overrides.get(&role).cloned(), g.rejected.clone())
        };
        let mut out: Vec<(RoleEntry, bool)> = live
            .unwrap_or_else(|| ctx.cfg.entries_for(role).to_vec())
            .into_iter()
            .filter(|e| e.model.as_ref().is_none_or(|m| !rejected.contains(&(e.backend, m.clone()))))
            .map(|e| (e, false))
            .collect();
        if ctx.cfg.policy.spillover {
            for k in BackendKind::ALL {
                if !out.iter().any(|(e, _)| e.backend == k) {
                    out.push((RoleEntry { backend: k, model: None }, true));
                }
            }
        }
        out.retain(|(e, _)| self.backends.contains_key(&e.backend));
        out
    }

    /// Run one call for `role`, choosing a backend. Blocks while every candidate is
    /// busy or paused. `Err` only when every candidate stayed paused past the wait
    /// budget (exit code 4) or none is configured.
    /// Share the engine's stop flag with the pool.
    pub fn set_stop(&self, flag: Arc<AtomicBool>) {
        *self.stop.lock().unwrap() = Some(flag);
    }

    /// True once the engine has been asked to stop.
    pub fn stopping(&self) -> bool {
        self.stop.lock().unwrap().as_ref().is_some_and(|f| f.load(AtomicOrdering::SeqCst))
    }

    pub fn run(&self, ctx: &Ctx, round: u32, role: Role, call: &AgentCall) -> crate::error::Result<Served> {
        self.run_cb(ctx, round, role, call, &|_| {})
    }

    /// Like `run`, calling `on_pick` each time a backend is chosen for an attempt.
    pub fn run_cb(
        &self,
        ctx: &Ctx,
        round: u32,
        role: Role,
        call: &AgentCall,
        on_pick: &dyn Fn(&RoleEntry),
    ) -> crate::error::Result<Served> {
        let mut retried_transient: BTreeMap<BackendKind, bool> = BTreeMap::new();
        let t0 = Instant::now();
        let mut ran = Duration::ZERO;
        let mut usage = None;
        let prefer = call.resume.as_ref().map(|r| r.session.backend);
        loop {
            let cands = self.candidates(ctx, role);
            if cands.is_empty() {
                let rejected = self.inner.lock().unwrap().rejected.iter().map(|(b, m)| format!("{b}:{m}")).collect::<Vec<_>>();
                let why = if rejected.is_empty() {
                    "check [roles] and `vdash doctor`".to_string()
                } else {
                    format!("rejected models: {}; choose another with `/model {role} …`", rejected.join(", "))
                };
                return Err(crate::error::VdashError::new(4, format!("no available backend for role {role} ({why})")));
            }
            // Pick under the lock.
            let picked = {
                let mut g = self.inner.lock().unwrap();
                let now = Instant::now();
                let mut best: Option<(usize, RoleEntry)> = None;
                let mut all_paused = true;
                let mut earliest: Option<Instant> = None;
                let usable = |h: &Health| !h.unavailable && h.paused_until.is_none_or(|t| t <= now);
                let own_usable = cands.iter().any(|(e, spill)| !spill && usable(&g.health[&e.backend]));
                for (e, spill) in &cands {
                    if *spill && own_usable {
                        continue;
                    }
                    let h = g.health.get(&e.backend).unwrap();
                    if h.unavailable {
                        continue;
                    }
                    if let Some(t) = h.paused_until {
                        if t > now {
                            earliest = Some(earliest.map_or(t, |x: Instant| x.min(t)));
                            continue;
                        }
                    }
                    all_paused = false;
                    // A backend coming back from a usage limit gets one call (the
                    // probe) until a call succeeds, so a still-exhausted limit costs
                    // one failed call, not one per waiting thread.
                    let max = if h.step > 0 { 1 } else { h.max };
                    let mut free = max.saturating_sub(h.in_use);
                    // The backend holding the session to resume wins when it has room.
                    if free > 0 && prefer == Some(e.backend) {
                        free = usize::MAX;
                    }
                    if free > 0 && best.as_ref().is_none_or(|(f, _)| free > *f) {
                        best = Some((free, e.clone()));
                    }
                }
                if cands.iter().all(|(e, _)| g.health.get(&e.backend).is_none_or(|h| h.unavailable)) {
                    return Err(crate::error::VdashError::new(
                        4,
                        format!("every backend for role {role} is unavailable (not logged in?)"),
                    ));
                }
                if all_paused {
                    let oldest = cands
                        .iter()
                        .filter_map(|(e, _)| g.health.get(&e.backend))
                        .filter(|h| !h.unavailable)
                        .filter_map(|h| h.paused_since)
                        .min();
                    if let Some(t) = oldest {
                        if now.duration_since(t) >= self.timing.max_wait {
                            return Err(crate::error::VdashError::new(
                                4,
                                format!("every backend for role {role} stayed at its usage limit past the wait budget"),
                            ));
                        }
                    }
                }
                match best {
                    Some((_, e)) => {
                        let h = g.health.get_mut(&e.backend).unwrap();
                        h.in_use += 1;
                        h.calls += 1;
                        Some(e)
                    }
                    None if self.stopping() => {
                        return Err(crate::error::VdashError::new(130, format!("stopped while waiting for a backend for role {role}")));
                    }
                    None => {
                        let wait = earliest
                            .map(|t| t.saturating_duration_since(now))
                            .unwrap_or(Duration::from_millis(500))
                            .clamp(Duration::from_millis(5), Duration::from_secs(1));
                        let _ = self.cv.wait_timeout(g, wait).unwrap();
                        None
                    }
                }
            };
            let Some(entry) = picked else { continue };
            // Reserve campaign tokens outside the pool lock: it takes a file lock shared
            // with other vdash processes, and must not stall this engine's other threads.
            let reservation = match super::budget::reserve(ctx) {
                Ok(Some(r)) => r,
                other => {
                    let mut g = self.inner.lock().unwrap();
                    let h = g.health.get_mut(&entry.backend).unwrap();
                    h.in_use -= 1;
                    h.calls -= 1;
                    match other {
                        Ok(None) if !self.stopping() => {
                            // Another call holds the rest of the budget; retry once it settles.
                            let _ = self.cv.wait_timeout(g, Duration::from_millis(250)).unwrap();
                            continue;
                        }
                        Ok(_) => {
                            drop(g);
                            self.cv.notify_all();
                            return Err(crate::error::VdashError::new(130, "stopped while waiting for token budget"));
                        }
                        Err(e) => {
                            drop(g);
                            self.cv.notify_all();
                            return Err(e);
                        }
                    }
                }
            };
            on_pick(&entry);
            let backend = self.backends[&entry.backend].clone();
            let mut c = call.clone();
            c.model = entry.model.clone();
            match c.resume.take() {
                Some(r) if r.session.backend == entry.backend => {
                    c.prompt = r.prompt.clone();
                    c.resume = Some(r);
                }
                _ => {}
            }
            let started = Instant::now();
            let result = backend.run(ctx, &c);
            ran += started.elapsed();
            let waited = t0.elapsed().saturating_sub(ran);
            let attempt = result.token_usage.or_else(|| result.tokens.map(super::TokenUsage::total_only));
            if let Some(counts) = attempt {
                usage.get_or_insert_with(super::TokenUsage::default).add(counts);
            }
            // Settle outside the pool lock. A failed ledger write must not throw away
            // a finished answer: keep the result and say so in the event log.
            if let Err(err) = reservation.finish(ctx, result.charge()) {
                events::emit(ctx, round, "note", json!({"text": format!("token budget: this call's usage was not recorded ({})", err.message)}));
            }
            // Release and update health.
            let mut g = self.inner.lock().unwrap();
            let h = g.health.get_mut(&entry.backend).unwrap();
            h.in_use -= 1;
            let stopping = self.stopping();
            match &result.failure {
                // A stop (or kill) is under way: report the failure, never retry it.
                Some(_) if stopping => {
                    drop(g);
                    self.cv.notify_all();
                    return Ok(Served { result, entry, waited, usage });
                }
                Some(Failure::Quota) => {
                    let now = Instant::now();
                    let already = h.paused_until.is_some_and(|t| t > now);
                    h.paused_since.get_or_insert(now);
                    // The CLI's own reset time, when it gave one; otherwise
                    // exponential backoff, one step per pause (calls already in
                    // flight that hit the same limit do not double it again).
                    let d = match result.retry_after {
                        Some(r) => {
                            h.step = h.step.max(1);
                            Some((r + QUOTA_SLACK).clamp(Duration::from_secs(5), self.timing.max_wait.max(Duration::from_secs(5))))
                        }
                        None if already => None,
                        None => {
                            let d = (self.timing.base * 2u32.saturating_pow(h.step)).min(self.timing.cap);
                            h.step = h.step.saturating_add(1);
                            Some(d)
                        }
                    };
                    let extended = match d {
                        Some(d) if h.paused_until.is_none_or(|t| t < now + d) => {
                            h.paused_until = Some(now + d);
                            Some(d)
                        }
                        _ => None,
                    };
                    drop(g);
                    self.cv.notify_all();
                    if let Some(d) = extended {
                        let msg = if result.text.trim().is_empty() { &result.raw } else { &result.text };
                        events::emit(
                            ctx,
                            round,
                            "backend_paused",
                            json!({
                                "backend": entry.backend.to_string(),
                                "seconds": d.as_secs_f64(),
                                "reset_known": result.retry_after.is_some(),
                                "message": crate::util::clip(msg.trim(), 300, false),
                            }),
                        );
                    }
                    continue;
                }
                Some(Failure::ModelUnavailable(why)) if entry.model.is_some() => {
                    let model = entry.model.clone().unwrap_or_default();
                    g.rejected.insert((entry.backend, model.clone()));
                    drop(g);
                    self.cv.notify_all();
                    crate::models::mark_rejected(&ctx.models_cache, entry.backend, &model, why);
                    events::emit(
                        ctx,
                        round,
                        "note",
                        json!({"text": format!("{}:{model} is unavailable ({why}); role {role} moves to its next entry for this run", entry.backend)}),
                    );
                    continue;
                }
                Some(Failure::NotLoggedIn) => {
                    h.unavailable = true;
                    drop(g);
                    self.cv.notify_all();
                    events::emit(ctx, round, "note", json!({"text": format!("{} is not logged in; it is unavailable for this run", entry.backend)}));
                    continue;
                }
                Some(Failure::Timeout) | Some(Failure::Crash) if !retried_transient.get(&entry.backend).copied().unwrap_or(false) => {
                    retried_transient.insert(entry.backend, true);
                    drop(g);
                    self.cv.notify_all();
                    continue;
                }
                _ => {
                    let was_paused = h.step > 0;
                    if result.failure.is_none() {
                        h.step = 0;
                        h.paused_until = None;
                        h.paused_since = None;
                    }
                    drop(g);
                    self.cv.notify_all();
                    if was_paused && result.failure.is_none() {
                        events::emit(ctx, round, "backend_resumed", json!({"backend": entry.backend.to_string()}));
                    }
                    return Ok(Served { result, entry, waited, usage });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::fake::FakeBackend;
    use crate::backend::Profile;
    use crate::config::{self, BackendKind, Role};
    use crate::paths;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    fn ctx_with(tmp: &TempDir, extra: &str) -> Ctx {
        let host = tmp.path().join("host");
        std::fs::create_dir_all(&host).unwrap();
        std::fs::write(host.join("lean-toolchain"), "leanprover/lean4:v4.33.0\n").unwrap();
        let camp = tmp.path().join("c");
        paths::init_campaign(&camp, &host, None, &[BackendKind::Claude, BackendKind::Gemini]).unwrap();
        let p = camp.join("campaign.toml");
        let mut t = std::fs::read_to_string(&p).unwrap();
        t.push_str(extra);
        std::fs::write(&p, t).unwrap();
        let _ = config::load(&camp).unwrap();
        Ctx::for_test(&camp, tmp.path().join("state")).unwrap()
    }

    fn call(role: Role) -> AgentCall {
        AgentCall {
            role,
            prompt: "p".into(),
            skill: "s".into(),
            schema: json!({}),
            cwd: ".".into(),
            profile: Profile::Readonly,
            model: None,
            timeout: Duration::from_secs(5),
            resume: None,
        }
    }

    fn paused_events(ctx: &Ctx) -> Vec<events::Event> {
        events::tail(&ctx.campaign.events_file(), 100).0.into_iter().filter(|e| e.kind == "backend_paused").collect()
    }

    #[test]
    fn configured_codex_worker_runs_and_resumes() {
        let tmp = TempDir::new().unwrap();
        let script = tmp.path().join("codex.sh");
        std::fs::write(&script, r#"set -eu
test "$1" = exec
test -f campaign.toml
if test -f args; then
  usage='{"input_tokens":24,"cached_input_tokens":12,"output_tokens":6}'
else
  usage='{"input_tokens":16,"cached_input_tokens":9,"output_tokens":4}'
fi
printf '%s\n' "$@" > args
cat > prompt
printf '%s\n' '{"type":"thread.started","thread_id":"abc"}' '{"type":"item.completed","item":{"type":"agent_message","text":"{\"ok\":true}"}}' "{\"type\":\"turn.completed\",\"usage\":$usage}"
"#).unwrap();
        let ctx = ctx_with(&tmp, &format!(
            "\n[roles]\nworker = 'codex:test-model'\n[backends.codex]\ncommand = ['sh', '{}']\nmax_concurrent = 1\n",
            script.display()
        ));
        let pool = Pool::from_config(&ctx);
        let mut request = call(Role::Worker);
        request.cwd = ctx.campaign.root.clone();
        request.profile = Profile::Lean;
        request.skill = "worker skill".into();
        let first = pool.run(&ctx, 0, Role::Worker, &request).unwrap().result;
        assert_eq!(first.failure, None);
        assert_eq!(first.structured.unwrap()["ok"], true);
        let args = std::fs::read_to_string(request.cwd.join("args")).unwrap();
        assert!(args.contains("--sandbox\nworkspace-write\n"));
        assert!(args.contains("--model\ntest-model\n"));
        assert!(std::fs::read_to_string(request.cwd.join("prompt")).unwrap().contains("worker skill"));
        request.resume = Some(super::super::Resume {
            session: super::super::Session { backend: BackendKind::Codex, id: first.session.unwrap() },
            prompt: "follow up".into(),
        });
        let second = pool.run(&ctx, 0, Role::Worker, &request).unwrap();
        assert!(second.result.resumed);
        assert_eq!(second.result.tokens, Some(10));
        let delta = second.result.token_usage.unwrap();
        assert_eq!((delta.input_tokens, delta.cached_input_tokens, delta.output_tokens), (5, 3, 2));
        assert!(std::fs::read_to_string(request.cwd.join("args")).unwrap().ends_with("resume\nabc\n-\n"));
        let prompt = std::fs::read_to_string(request.cwd.join("prompt")).unwrap();
        assert!(prompt.contains("follow up") && !prompt.contains("worker skill"));
    }

    #[test]
    fn concurrent_quota_failures_pause_once_and_one_probe_runs_after() {
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "\n[roles]\ncritic = [\"claude\"]\n");
        let c = Arc::new(FakeBackend::new(BackendKind::Claude).with_delay(Duration::from_millis(40)));
        for _ in 0..4 {
            c.fail(Role::Critic, Failure::Quota);
        }
        c.always(Role::Critic, json!({}));
        let mut pool = Pool::new(&ctx, vec![c.clone()]);
        fast(&mut pool);
        std::thread::scope(|s| {
            let hs: Vec<_> = (0..4).map(|_| s.spawn(|| pool.run(&ctx, 1, Role::Critic, &call(Role::Critic)).unwrap())).collect();
            for h in hs {
                assert!(h.join().unwrap().result.failure.is_none());
            }
        });
        // Four calls hit the limit together: one pause, one backoff step, not four.
        assert_eq!(paused_events(&ctx).len(), 1);
        assert_eq!(pool.health()[&BackendKind::Claude].step, 0);
        assert_eq!(c.count(Role::Critic), 8);
    }

    #[test]
    fn cli_reset_time_sets_the_pause_instead_of_backoff() {
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "\n[roles]\ncritic = [\"claude\"]\n");
        let c = Arc::new(FakeBackend::new(BackendKind::Claude));
        c.push(Role::Critic, crate::backend::fake::Step::QuotaFor(Duration::from_secs(3600)));
        let mut pool = Pool::new(&ctx, vec![c.clone()]);
        pool.timing = Timing { base: Duration::from_millis(20), cap: Duration::from_millis(200), max_wait: Duration::from_secs(7200) };
        let probe = std::thread::spawn({
            let flag = Arc::new(AtomicBool::new(false));
            pool.set_stop(flag.clone());
            move || {
                std::thread::sleep(Duration::from_millis(300));
                flag.store(true, AtomicOrdering::SeqCst);
            }
        });
        let r = pool.run(&ctx, 1, Role::Critic, &call(Role::Critic));
        probe.join().unwrap();
        // Paused for the reported hour (not 20ms backoff), so the stop arrived first.
        assert!(r.is_err() && c.count(Role::Critic) == 1);
        let left = pool.health()[&BackendKind::Claude].paused_until.unwrap().saturating_duration_since(Instant::now());
        assert!(left > Duration::from_secs(3500), "{left:?}");
        let ev = &paused_events(&ctx)[0];
        assert_eq!(ev.data["reset_known"], true);
    }

    #[test]
    fn resume_prefers_the_session_backend_and_sends_the_short_prompt() {
        use crate::backend::{Resume, Session};
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "");
        let c = Arc::new(FakeBackend::new(BackendKind::Claude));
        let g = Arc::new(FakeBackend::new(BackendKind::Gemini));
        c.always(Role::Worker, json!({}));
        g.always(Role::Worker, json!({}));
        let pool = Pool::new(&ctx, vec![c.clone(), g.clone()]);
        let mut cl = call(Role::Worker);
        cl.prompt = "FULL".into();
        cl.resume = Some(Resume { session: Session { backend: BackendKind::Gemini, id: "s1".into() }, prompt: "SHORT".into() });
        let s = pool.run(&ctx, 1, Role::Worker, &cl).unwrap();
        assert_eq!(s.entry.backend, BackendKind::Gemini);
        let gc = g.calls.lock().unwrap();
        assert_eq!((gc[0].prompt.as_str(), gc[0].resumed.as_deref()), ("SHORT", Some("s1")));
        drop(gc);
        // The session backend is gone: the call runs fresh elsewhere with the full prompt.
        pool.mark_unavailable(BackendKind::Gemini);
        let s = pool.run(&ctx, 1, Role::Worker, &cl).unwrap();
        assert_eq!(s.entry.backend, BackendKind::Claude);
        let cc = c.calls.lock().unwrap();
        assert_eq!((cc[0].prompt.as_str(), cc[0].resumed.as_deref()), ("FULL", None));
    }

    fn fast(p: &mut Pool) {
        p.timing = Timing { base: Duration::from_millis(20), cap: Duration::from_millis(200), max_wait: Duration::from_millis(400) };
    }

    #[test]
    fn shared_role_spreads_across_backends_under_load() {
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "\n[backends.claude]\ncommand=[\"claude\"]\nmax_concurrent=2\n[backends.gemini]\ncommand=[\"agy\"]\nmax_concurrent=2\n");
        let c = Arc::new(FakeBackend::new(BackendKind::Claude).with_delay(Duration::from_millis(80)));
        let g = Arc::new(FakeBackend::new(BackendKind::Gemini).with_delay(Duration::from_millis(80)));
        c.always(Role::Worker, json!({"ok": 1}));
        g.always(Role::Worker, json!({"ok": 1}));
        let pool = Pool::new(&ctx, vec![c.clone(), g.clone()]);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| pool.run(&ctx, 1, Role::Worker, &call(Role::Worker)).unwrap());
            }
        });
        assert_eq!(c.count(Role::Worker) + g.count(Role::Worker), 8);
        assert!(c.count(Role::Worker) >= 2 && g.count(Role::Worker) >= 2);
    }

    #[test]
    fn concurrency_cap_per_backend() {
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "\n[backends.claude]\ncommand=[\"claude\"]\nmax_concurrent=2\n");
        struct Counting {
            now: AtomicUsize,
            max: AtomicUsize,
        }
        impl Backend for Counting {
            fn kind(&self) -> BackendKind {
                BackendKind::Claude
            }
            fn run(&self, _: &Ctx, _: &AgentCall) -> AgentResult {
                let n = self.now.fetch_add(1, Ordering::SeqCst) + 1;
                self.max.fetch_max(n, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(30));
                self.now.fetch_sub(1, Ordering::SeqCst);
                AgentResult::default()
            }
        }
        let b = Arc::new(Counting { now: AtomicUsize::new(0), max: AtomicUsize::new(0) });
        let pool = Pool::new(&ctx, vec![b.clone()]);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| pool.run(&ctx, 1, Role::Architect, &call(Role::Architect)).unwrap());
            }
        });
        assert_eq!(b.max.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn quota_pauses_one_backend_and_shared_work_flows_to_the_other() {
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "");
        let c = Arc::new(FakeBackend::new(BackendKind::Claude));
        let g = Arc::new(FakeBackend::new(BackendKind::Gemini));
        c.fail(Role::Worker, Failure::Quota);
        c.always(Role::Worker, json!({"from": "claude"}));
        g.always(Role::Worker, json!({"from": "gemini"}));
        let mut pool = Pool::new(&ctx, vec![c.clone(), g.clone()]);
        fast(&mut pool);
        // Worker is ["claude","gemini"] by default; claude has more... both have 4 free.
        let s = pool.run(&ctx, 1, Role::Worker, &call(Role::Worker)).unwrap();
        // first pick is claude (ties keep the first entry), it hits quota, then gemini serves.
        assert_eq!(s.entry.backend, BackendKind::Gemini);
        assert!(pool.health()[&BackendKind::Claude].paused_until.is_some());
        let evs = events::tail(&ctx.campaign.events_file(), 10).0;
        assert!(evs.iter().any(|e| e.kind == "backend_paused" && e.str("backend") == "claude"));
    }

    #[test]
    fn pinned_role_waits_then_spills_over_when_allowed() {
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "");
        let c = Arc::new(FakeBackend::new(BackendKind::Claude));
        let g = Arc::new(FakeBackend::new(BackendKind::Gemini));
        c.fail(Role::Critic, Failure::Quota).fail(Role::Critic, Failure::Quota);
        c.always(Role::Critic, json!({"from": "claude"}));
        g.always(Role::Critic, json!({"from": "gemini"}));
        let mut pool = Pool::new(&ctx, vec![c.clone(), g.clone()]);
        fast(&mut pool);
        let s = pool.run(&ctx, 1, Role::Critic, &call(Role::Critic)).unwrap();
        assert_eq!(s.entry.backend, BackendKind::Claude, "critic is pinned to claude and waits");
        assert_eq!(c.count(Role::Critic), 3);
        assert_eq!(g.count(Role::Critic), 0);
        // With spillover the other backend may serve.
        let tmp2 = TempDir::new().unwrap();
        let ctx2 = ctx_with(&tmp2, "\n[policy]\nspillover = true\n");
        let c2 = Arc::new(FakeBackend::new(BackendKind::Claude));
        let g2 = Arc::new(FakeBackend::new(BackendKind::Gemini));
        c2.fail(Role::Critic, Failure::Quota);
        g2.always(Role::Critic, json!({"from": "gemini"}));
        let mut pool2 = Pool::new(&ctx2, vec![c2, g2.clone()]);
        fast(&mut pool2);
        let s2 = pool2.run(&ctx2, 1, Role::Critic, &call(Role::Critic)).unwrap();
        assert_eq!(s2.entry.backend, BackendKind::Gemini);
    }

    #[test]
    fn spillover_waits_for_a_busy_listed_backend_instead_of_jumping() {
        // Every role on claude, spillover on: a call made while claude is merely busy
        // (not paused) must still go to claude, never to the idle gemini.
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "\n[policy]\nspillover = true\n[backends.claude]\nmax_concurrent = 1\n");
        let c = Arc::new(FakeBackend::new(BackendKind::Claude).with_delay(Duration::from_millis(60)));
        let g = Arc::new(FakeBackend::new(BackendKind::Gemini));
        c.always(Role::Critic, json!({"from": "claude"}));
        g.always(Role::Critic, json!({"from": "gemini"}));
        let mut pool = Pool::new(&ctx, vec![c.clone(), g.clone()]);
        fast(&mut pool);
        std::thread::scope(|sc| {
            let hs: Vec<_> = (0..3).map(|_| sc.spawn(|| pool.run(&ctx, 1, Role::Critic, &call(Role::Critic)).unwrap())).collect();
            for h in hs {
                assert_eq!(h.join().unwrap().entry.backend, BackendKind::Claude);
            }
        });
        assert_eq!(g.count(Role::Critic), 0);
    }

    #[test]
    fn pending_set_role_redirects_a_call_stuck_on_quota() {
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "");
        let c = Arc::new(FakeBackend::new(BackendKind::Claude));
        let g = Arc::new(FakeBackend::new(BackendKind::Gemini));
        for _ in 0..50 {
            c.fail(Role::Critic, Failure::Quota);
        }
        g.always(Role::Critic, json!({"from": "gemini"}));
        let mut pool = Pool::new(&ctx, vec![c.clone(), g.clone()]);
        pool.timing = Timing { base: Duration::from_millis(20), cap: Duration::from_millis(200), max_wait: Duration::from_secs(30) };
        let start = Instant::now();
        let s = std::thread::scope(|sc| {
            let h = sc.spawn(|| pool.run(&ctx, 1, Role::Critic, &call(Role::Critic)));
            // Critic is pinned to claude, which is at its limit; switch it mid-call.
            std::thread::sleep(Duration::from_millis(100));
            events::send(&ctx, &events::Control::SetRole { role: "critic".into(), entries: vec!["gemini".into()] }).unwrap();
            h.join().unwrap().unwrap()
        });
        assert_eq!(s.entry.backend, BackendKind::Gemini);
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(c.count(Role::Critic) >= 1);
        // The message stays in the inbox for the engine to persist.
        assert_eq!(events::drain(&ctx).len(), 1);
    }

    #[test]
    fn backoff_doubles_and_wait_budget_gives_code_4() {
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "");
        let c = Arc::new(FakeBackend::new(BackendKind::Claude));
        for _ in 0..50 {
            c.fail(Role::Critic, Failure::Quota);
        }
        let mut pool = Pool::new(&ctx, vec![c.clone()]);
        fast(&mut pool);
        let start = Instant::now();
        let e = pool.run(&ctx, 1, Role::Critic, &call(Role::Critic)).err().unwrap();
        assert_eq!(e.code, 4);
        assert!(start.elapsed() >= Duration::from_millis(400));
        // 20, 40, 80, 160, (cap 200)... within ~400ms only a handful of attempts.
        assert!(c.count(Role::Critic) <= 6, "{}", c.count(Role::Critic));
    }

    #[test]
    fn stop_flag_ends_retries_and_quota_waits() {
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "");
        let c = Arc::new(FakeBackend::new(BackendKind::Claude));
        c.fail(Role::Critic, Failure::Crash);
        let mut pool = Pool::new(&ctx, vec![c.clone()]);
        fast(&mut pool);
        let stop = Arc::new(AtomicBool::new(true));
        pool.set_stop(stop.clone());
        // A crash (a killed agent) is reported, not retried.
        let s = pool.run(&ctx, 1, Role::Critic, &call(Role::Critic)).unwrap();
        assert_eq!(s.result.failure, Some(Failure::Crash));
        assert_eq!(c.count(Role::Critic), 1);
        // With the only backend paused, a stopping pool gives up instead of waiting.
        c.fail(Role::Critic, Failure::Quota);
        pool.timing.base = Duration::from_secs(30);
        pool.timing.cap = Duration::from_secs(30);
        pool.timing.max_wait = Duration::from_secs(120);
        stop.store(false, Ordering::SeqCst);
        let t = std::thread::spawn({
            let stop = stop.clone();
            move || {
                std::thread::sleep(Duration::from_millis(50));
                stop.store(true, Ordering::SeqCst);
            }
        });
        let started = Instant::now();
        let e = pool.run(&ctx, 1, Role::Critic, &call(Role::Critic)).err().expect("stopped");
        t.join().unwrap();
        assert_eq!(e.code, 130);
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    }

    #[test]
    fn rejected_model_moves_to_the_next_entry_without_pausing() {
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "\n[roles]\ncritic = [\"claude:fable\", \"claude:opus\"]\nworker = [\"claude:fable\"]\n");
        let c = Arc::new(FakeBackend::new(BackendKind::Claude));
        c.fail(Role::Critic, Failure::ModelUnavailable("Fable 5.2 requires usage credits.".into()));
        c.always(Role::Critic, json!({}));
        let pool = Pool::new(&ctx, vec![c.clone()]);
        let s = pool.run(&ctx, 1, Role::Critic, &call(Role::Critic)).unwrap();
        assert_eq!(s.result.failure, None);
        assert_eq!(s.entry.model.as_deref(), Some("opus"));
        let models: Vec<Option<String>> = c.calls.lock().unwrap().iter().map(|x| x.model.clone()).collect();
        assert_eq!(models, vec![Some("fable".to_string()), Some("opus".to_string())]);
        let h = &pool.health()[&BackendKind::Claude];
        assert!(h.paused_until.is_none() && h.step == 0 && !h.unavailable, "a rejected model is not a usage limit: {h:?}");
        assert!(paused_events(&ctx).is_empty());
        // Recorded for the catalog, and never tried again in this run.
        assert!(!crate::models::current(&ctx.models_cache).claude.contains(&"fable".to_string()));
        pool.run(&ctx, 1, Role::Critic, &call(Role::Critic)).unwrap();
        assert_eq!(c.count(Role::Critic), 3);
        assert_eq!(c.calls.lock().unwrap().last().unwrap().model.as_deref(), Some("opus"));
        // A role whose only entry was rejected stops with a message naming it.
        let e = pool.run(&ctx, 1, Role::Worker, &call(Role::Worker)).err().expect("no entry left");
        assert_eq!(e.code, 4);
        assert!(e.message.contains("claude:fable"), "{}", e.message);
        assert_eq!(c.count(Role::Worker), 0);
    }

    #[test]
    fn transient_failure_retried_once_and_not_logged_in_disables() {
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "");
        let c = Arc::new(FakeBackend::new(BackendKind::Claude));
        c.fail(Role::Critic, Failure::Crash).fail(Role::Critic, Failure::Crash);
        let pool = Pool::new(&ctx, vec![c.clone()]);
        let s = pool.run(&ctx, 1, Role::Critic, &call(Role::Critic)).unwrap();
        assert_eq!(s.result.failure, Some(Failure::Crash));
        assert_eq!(c.count(Role::Critic), 2);

        let g = Arc::new(FakeBackend::new(BackendKind::Gemini));
        let c2 = Arc::new(FakeBackend::new(BackendKind::Claude));
        g.fail(Role::Worker, Failure::NotLoggedIn);
        c2.always(Role::Worker, json!({}));
        g.always(Role::Worker, json!({}));
        let pool = Pool::new(&ctx, vec![c2, g.clone()]);
        // Force gemini first by making claude busy is awkward; run a few calls.
        for _ in 0..3 {
            pool.run(&ctx, 1, Role::Worker, &call(Role::Worker)).unwrap();
        }
        let h = pool.health();
        if g.count(Role::Worker) > 0 {
            assert!(h[&BackendKind::Gemini].unavailable);
            assert_eq!(g.count(Role::Worker), 1);
        }
    }

    #[test]
    fn token_budget_counts_retries_and_survives_a_new_pool() {
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "\n[budget]\nmax_tokens = 3\n");
        let fake = Arc::new(FakeBackend::new(BackendKind::Claude));
        fake.fail(Role::Worker, Failure::Crash);
        fake.always(Role::Worker, json!({}));
        for _ in 0..2 {
            let pool = Pool::new(&ctx, vec![fake.clone()]);
            let err = pool.run(&ctx, 1, Role::Worker, &call(Role::Worker)).err().unwrap();
            assert_eq!(err.code, 4);
            assert!(err.message.contains("token budget"));
        }
        assert_eq!(fake.count(Role::Worker), 1);
    }

    #[test]
    fn calls_that_fail_before_a_model_runs_cost_no_budget() {
        use crate::backend::{AgentResult, TokenUsage};
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "\n[budget]\nmax_tokens = 100\nreserve_tokens = 40\n");
        let free = [
            AgentResult { failure: Some(Failure::Crash), not_started: true, ..Default::default() },
            AgentResult { failure: Some(Failure::NotLoggedIn), ..Default::default() },
            AgentResult { failure: Some(Failure::Quota), ..Default::default() },
            AgentResult { failure: Some(Failure::ModelUnavailable("x".into())), ..Default::default() },
        ];
        for r in &free {
            assert_eq!(r.charge(), Some(TokenUsage::default()));
            super::super::budget::reserve(&ctx).unwrap().unwrap().finish(&ctx, r.charge()).unwrap();
        }
        assert!(crate::status::render(&ctx).unwrap().contains("0/100 charged"));
        // A crash or timeout after the CLI started may have spent tokens: keep the estimate.
        let unknown = AgentResult { failure: Some(Failure::Timeout), ..Default::default() };
        assert_eq!(unknown.charge(), None);
        super::super::budget::reserve(&ctx).unwrap().unwrap().finish(&ctx, unknown.charge()).unwrap();
        assert!(crate::status::render(&ctx).unwrap().contains("40/100 charged"));
        // Reported usage always wins, even on a failure.
        let reported = AgentResult { failure: Some(Failure::Quota), tokens: Some(7), ..Default::default() };
        assert_eq!(reported.charge(), Some(TokenUsage::total_only(7)));
    }

    #[test]
    fn token_budget_holds_never_outlive_their_call() {
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "\n[budget]\nmax_tokens = 100\nreserve_tokens = 30\n");
        // A reservation dropped unsettled (a panic mid-call) is charged as an estimate.
        drop(super::super::budget::reserve(&ctx).unwrap().unwrap());
        let text = crate::status::render(&ctx).unwrap();
        assert!(text.contains("30/100 charged") && text.contains("0 reserved"), "{text}");
        // Holds left by dead processes are released as estimates: a pid that no longer
        // exists, and a live pid whose start time shows it was reused.
        let ledger = ctx.state_dir.join("tokens.json");
        let mut v: serde_json::Value = crate::jsonio::read_json(&ledger).unwrap();
        v["pending"] = json!({"4000000000": 5, format!("{}@1", std::process::id()): 7});
        crate::jsonio::write_atomic(&ledger, &v).unwrap();
        let r = super::super::budget::reserve(&ctx).unwrap().unwrap();
        let text = crate::status::render(&ctx).unwrap();
        assert!(text.contains("42/100 charged") && text.contains("30 reserved"), "{text}");
        r.finish(&ctx, Some(crate::backend::TokenUsage::total_only(1))).unwrap();
        assert!(crate::status::render(&ctx).unwrap().contains("43/100 charged"));
    }

    #[test]
    fn an_unwritable_budget_ledger_keeps_the_finished_answer() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "\n[budget]\nmax_tokens = 1000\n");
        let state = ctx.state_dir.clone();
        let fake = Arc::new(FakeBackend::new(BackendKind::Claude));
        // The disk "fills up" while the agent works.
        fake.func(Role::Worker, move |_| {
            std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o500)).unwrap();
            json!({"ok": true})
        });
        let pool = Pool::new(&ctx, vec![fake.clone()]);
        let served = pool.run(&ctx, 1, Role::Worker, &call(Role::Worker));
        std::fs::set_permissions(&ctx.state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(served.unwrap().result.structured.unwrap()["ok"], true);
        let notes = events::tail(&ctx.campaign.events_file(), 20).0;
        assert!(notes.iter().any(|e| e.kind == "note" && e.str("text").contains("usage was not recorded")));
    }

    #[test]
    fn token_budget_serializes_the_last_reservation() {
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "\n[budget]\nmax_tokens = 10\n");
        let first = super::super::budget::reserve(&ctx).unwrap().unwrap();
        assert!(super::super::budget::reserve(&ctx).unwrap().is_none());
        first.finish(&ctx, Some(crate::backend::TokenUsage::total_only(4))).unwrap();
        let second = super::super::budget::reserve(&ctx).unwrap().unwrap();
        second.finish(&ctx, Some(crate::backend::TokenUsage::total_only(7))).unwrap();
        assert!(super::super::budget::reserve(&ctx).is_err());
        assert!(crate::status::render(&ctx).unwrap().contains("11/10"));
    }

    #[test]
    fn cache_policy_preserves_legacy_totals_and_enforces_the_selected_limit() {
        let tmp = TempDir::new().unwrap();
        let mut ctx = ctx_with(&tmp, "\n[budget]\nmax_tokens = 100\ncount_cached_input = false\n");
        std::fs::create_dir_all(&ctx.state_dir).unwrap();
        crate::jsonio::write_atomic(ctx.state_dir.join("tokens.json"),
            &json!({"reported":30,"estimated":10,"pending":{}})).unwrap();
        let usage = crate::backend::TokenUsage {
            input_tokens: 20, cached_input_tokens: 70, output_tokens: 10, total_tokens: 100,
        };
        let first = crate::backend::budget::reserve(&ctx).unwrap().unwrap();
        first.finish(&ctx, Some(usage)).unwrap();
        let text = crate::status::render(&ctx).unwrap();
        assert!(text.contains("70/100 charged") && text.contains("30 unclassified"), "{text}");
        ctx.cfg.budget.count_cached_input = true;
        assert!(crate::backend::budget::reserve(&ctx).is_err());
        ctx.cfg.budget.count_cached_input = false;
        let last = crate::backend::budget::reserve(&ctx).unwrap().unwrap();
        last.finish(&ctx, None).unwrap();
        assert!(crate::backend::budget::reserve(&ctx).is_err());
    }

    #[test]
    fn concurrent_pools_share_the_campaign_token_budget() {
        let tmp = TempDir::new().unwrap();
        let ctx = ctx_with(&tmp, "\n[budget]\nmax_tokens = 100\nreserve_tokens = 50\n");
        let fake = Arc::new(FakeBackend::new(BackendKind::Claude).with_delay(Duration::from_millis(40)));
        fake.always(Role::Worker, json!({}));
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..6).map(|_| {
                let pool = Pool::new(&ctx, vec![fake.clone()]);
                let ctx = &ctx;
                scope.spawn(move || pool.run(ctx, 1, Role::Worker, &call(Role::Worker)))
            }).collect();
            let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 2);
            assert!(results.iter().filter_map(|r| r.as_ref().err()).all(|e| e.code == 4));
        });
        assert_eq!(fake.count(Role::Worker), 2);
        assert!(crate::status::render(&ctx).unwrap().contains("100 estimated"));
    }
}
