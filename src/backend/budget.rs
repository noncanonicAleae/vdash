//! Campaign-wide admission control. Every attempt reserves tokens before launch.
//! The CLIs only report actual usage after a turn, so a turn can exceed its estimate.
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};

use rustix::fs::{flock, FlockOperation};
use serde::{Deserialize, Serialize};

use super::TokenUsage;
use crate::error::{Result, VdashError};
use crate::{jsonio, paths::Ctx};

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct Ledger {
    // Preserve old totals. Only explicitly recorded cache reads can be discounted.
    reported: u64,
    #[serde(default)]
    breakdown: TokenUsage,
    estimated: u64,
    // Sum of outstanding reservations per Vdash process, including concurrent workers.
    // Keyed by `pid@start` (start time from /proc, so a reused pid is not mistaken for
    // the original process); a bare `pid` key comes from older ledgers.
    pending: BTreeMap<String, u64>,
}

impl Ledger {
    fn read(state_dir: &Path) -> Result<Self> {
        let path = state_dir.join("tokens.json");
        if path.try_exists()? {
            jsonio::read_json(path)
        } else {
            Ok(Self::default())
        }
    }

    fn used(&self, count_cached: bool) -> u64 {
        let reported = if count_cached {
            self.reported
        } else {
            self.reported
                .saturating_sub(self.breakdown.cached_input_tokens)
        };
        reported.saturating_add(self.estimated)
    }

    fn reserved(&self) -> u64 {
        self.pending.values().copied().fold(0, u64::saturating_add)
    }

    /// Move holds left by dead processes into `estimated`.
    fn prune_dead(&mut self) {
        self.pending.retain(|key, amount| {
            if holder_alive(key) {
                true
            } else {
                self.estimated = self.estimated.saturating_add(*amount);
                false
            }
        });
    }
}

/// Start time of a process in clock ticks since boot (field 22 of /proc/<pid>/stat).
fn start_time(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // "pid (comm) S ppid ...": comm may hold spaces and parens; fields resume after the last ')'.
    stat[stat.rfind(')')? + 1..].split_whitespace().nth(19)?.parse().ok()
}

/// This process's key in `Ledger::pending`.
fn me() -> String {
    let pid = std::process::id();
    match start_time(pid) {
        Some(t) => format!("{pid}@{t}"),
        None => pid.to_string(),
    }
}

/// Whether the process that made a pending reservation is still running.
fn holder_alive(key: &str) -> bool {
    let (pid, start) = match key.split_once('@') {
        Some((p, t)) => (p, t.parse::<u64>().ok()),
        None => (key, None),
    };
    let Ok(pid) = pid.parse::<u32>() else { return false };
    match (start_time(pid), start) {
        (Some(now), Some(then)) => now == then,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

// Lock a stable inode because writing tokens.json replaces it by rename.
fn update<T>(state_dir: &Path, change: impl FnOnce(&mut Ledger) -> Result<T>) -> Result<T> {
    fs::create_dir_all(state_dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state_dir.join("tokens.lock"))?;
    flock(&lock, FlockOperation::LockExclusive).map_err(std::io::Error::from)?;
    let previous = Ledger::read(state_dir)?;
    let mut ledger = previous.clone();
    // A killed engine cannot settle its calls. Keep their estimated charges.
    ledger.prune_dead();
    let result = change(&mut ledger);
    if ledger != previous {
        jsonio::write_atomic(state_dir.join("tokens.json"), &ledger)?;
    }
    result
}

/// Exit code of the error raised when the campaign budget is used up. The engine
/// treats it like a stop: the round pauses, and no agent is recorded as failed.
pub const BUDGET_EXHAUSTED: u8 = 4;

/// Tokens set aside for one attempt. Settle it with [`Reservation::finish`]; if it is
/// dropped unsettled (a panic, an early return), it is settled as an estimate, so the
/// hold never outlives the call.
pub(super) struct Reservation {
    amount: u64,
    state_dir: PathBuf,
    settled: bool,
}

/// None means another call holds the remaining allowance. Retry after it settles.
pub(super) fn reserve(ctx: &Ctx) -> Result<Option<Reservation>> {
    let Some(limit) = ctx.cfg.budget.max_tokens else {
        return Ok(Some(Reservation { amount: 0, state_dir: PathBuf::new(), settled: true }));
    };
    let state_dir = ctx.state_dir.clone();
    update(&state_dir, |ledger| {
        let used = ledger.used(ctx.cfg.budget.count_cached_input);
        if used >= limit {
            return Err(VdashError::new(BUDGET_EXHAUSTED, format!(
                "campaign token budget exhausted ({used}/{limit}, {} estimated). Raise [budget] max_tokens to continue",
                ledger.estimated
            )));
        }
        let available = (limit - used).saturating_sub(ledger.reserved());
        if available < ctx.cfg.budget.reserve_tokens && !ledger.pending.is_empty() {
            return Ok(None);
        }
        let amount = available.min(ctx.cfg.budget.reserve_tokens);
        *ledger.pending.entry(me()).or_default() += amount;
        Ok(Some(Reservation { amount, state_dir: state_dir.clone(), settled: false }))
    })
}

impl Reservation {
    pub(super) fn finish(mut self, _ctx: &Ctx, tokens: Option<TokenUsage>) -> Result<()> {
        self.settled = true;
        self.settle(tokens)
    }

    fn settle(&self, tokens: Option<TokenUsage>) -> Result<()> {
        if self.amount == 0 {
            return Ok(());
        }
        update(&self.state_dir, |ledger| {
            let key = me();
            let remaining = ledger
                .pending
                .get(&key)
                .and_then(|n| n.checked_sub(self.amount))
                .ok_or_else(|| VdashError::new(5, "missing campaign token reservation"))?;
            if remaining == 0 {
                ledger.pending.remove(&key);
            } else {
                ledger.pending.insert(key, remaining);
            }
            match tokens {
                Some(usage) => {
                    ledger.reported = ledger.reported.saturating_add(usage.total_tokens);
                    ledger.breakdown.add(usage);
                }
                None => ledger.estimated = ledger.estimated.saturating_add(self.amount),
            }
            Ok(())
        })
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if !self.settled {
            self.settled = true;
            let _ = self.settle(None);
        }
    }
}

pub(crate) fn summary(ctx: &Ctx) -> Result<Option<String>> {
    let Some(limit) = ctx.cfg.budget.max_tokens else {
        return Ok(None);
    };
    let mut ledger = Ledger::read(&ctx.state_dir)?;
    ledger.prune_dead();
    let count_cached = ctx.cfg.budget.count_cached_input;
    let used = ledger.used(count_cached);
    let reserved = ledger.reserved();
    let remaining = limit.saturating_sub(used).saturating_sub(reserved);
    let u = ledger.breakdown;
    let unclassified = ledger
        .reported
        .saturating_sub(u.input_tokens)
        .saturating_sub(u.cached_input_tokens)
        .saturating_sub(u.output_tokens);
    let policy = if count_cached { "included" } else { "excluded" };
    Ok(Some(format!(
        "tokens: {} reported ({} fresh input, {} cached input, {} output, {unclassified} unclassified)\n\
         budget: {used}/{limit} charged ({} estimated), {reserved} reserved, {remaining} remaining, cached input {policy}",
        ledger.reported, u.input_tokens, u.cached_input_tokens, u.output_tokens, ledger.estimated
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_folds_dead_process_holds_into_estimated() {
        let tmp = tempfile::TempDir::new().unwrap();
        let host = tmp.path().join("host");
        fs::create_dir_all(&host).unwrap();
        fs::write(host.join("lean-toolchain"), "leanprover/lean4:v4.33.0\n").unwrap();
        let camp = tmp.path().join("camp");
        crate::paths::init_campaign(&camp, &host, None, &[crate::config::BackendKind::Claude]).unwrap();
        let mut ctx = Ctx::for_test(&camp, tmp.path().join("state")).unwrap();
        ctx.cfg.budget.max_tokens = Some(100);
        fs::create_dir_all(&ctx.state_dir).unwrap();
        let dead = Ledger {
            pending: BTreeMap::from([
                ("4000000000".into(), 12),
                (format!("{}@1", std::process::id()), 8),
            ]),
            ..Default::default()
        };
        jsonio::write_atomic(ctx.state_dir.join("tokens.json"), &dead).unwrap();
        let text = summary(&ctx).unwrap().unwrap();
        assert!(text.contains("20/100 charged (20 estimated), 0 reserved, 80 remaining"), "{text}");
    }
}
