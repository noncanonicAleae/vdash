//! Campaign-wide admission control. Every attempt reserves tokens before launch.
//! The CLIs only report actual usage after a turn, so a turn can exceed its estimate.
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};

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
    pending: BTreeMap<u32, u64>,
}

impl Ledger {
    fn read(ctx: &Ctx) -> Result<Self> {
        let path = ctx.state_dir.join("tokens.json");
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
}

// Lock a stable inode because writing tokens.json replaces it by rename.
fn update<T>(ctx: &Ctx, change: impl FnOnce(&mut Ledger) -> Result<T>) -> Result<T> {
    fs::create_dir_all(&ctx.state_dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(ctx.state_dir.join("tokens.lock"))?;
    flock(&lock, FlockOperation::LockExclusive).map_err(std::io::Error::from)?;
    let previous = Ledger::read(ctx)?;
    let mut ledger = previous.clone();
    // A killed engine cannot settle its calls. Keep their estimated charges.
    ledger.pending.retain(|pid, amount| {
        if std::path::Path::new(&format!("/proc/{pid}")).exists() {
            true
        } else {
            ledger.estimated = ledger.estimated.saturating_add(*amount);
            false
        }
    });
    let result = change(&mut ledger);
    if ledger != previous {
        jsonio::write_atomic(ctx.state_dir.join("tokens.json"), &ledger)?;
    }
    result
}

/// Exit code of the error raised when the campaign budget is used up. The engine
/// treats it like a stop: the round pauses, and no agent is recorded as failed.
pub const BUDGET_EXHAUSTED: u8 = 4;

pub(super) struct Reservation(u64);

/// None means another call holds the remaining allowance. Retry after it settles.
pub(super) fn reserve(ctx: &Ctx) -> Result<Option<Reservation>> {
    let Some(limit) = ctx.cfg.budget.max_tokens else {
        return Ok(Some(Reservation(0)));
    };
    update(ctx, |ledger| {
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
        *ledger.pending.entry(std::process::id()).or_default() += amount;
        Ok(Some(Reservation(amount)))
    })
}

impl Reservation {
    pub(super) fn finish(self, ctx: &Ctx, tokens: Option<TokenUsage>) -> Result<()> {
        if self.0 == 0 {
            return Ok(());
        }
        update(ctx, |ledger| {
            let pid = std::process::id();
            let remaining = ledger
                .pending
                .get(&pid)
                .and_then(|n| n.checked_sub(self.0))
                .ok_or_else(|| VdashError::new(5, "missing campaign token reservation"))?;
            if remaining == 0 {
                ledger.pending.remove(&pid);
            } else {
                ledger.pending.insert(pid, remaining);
            }
            match tokens {
                Some(usage) => {
                    ledger.reported = ledger.reported.saturating_add(usage.total_tokens);
                    ledger.breakdown.add(usage);
                }
                None => ledger.estimated = ledger.estimated.saturating_add(self.0),
            }
            Ok(())
        })
    }
}

pub(crate) fn summary(ctx: &Ctx) -> Result<Option<String>> {
    let Some(limit) = ctx.cfg.budget.max_tokens else {
        return Ok(None);
    };
    let ledger = Ledger::read(ctx)?;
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
