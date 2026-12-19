//! A worker owns one file. Extra names are hints for separate verification,
//! never a claim that the assigned goal (or its dependencies) is complete.
use super::*;
use crate::paths::State;

struct Candidate<'a> {
    pub primary: String,
    pub status: String,
    pub goal: &'a Goal,
}

fn candidates<'a>(pkg: &str, plan: &'a Plan, st: &State) -> Vec<Candidate<'a>> {
    let rd = &st.round_data;
    let leads = rd["leads"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(_, l)| l);
    let refuted: BTreeSet<_> = leads
        .clone()
        .flat_map(|l| {
            l["refuted"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
        })
        .collect();
    let workers: Vec<_> = leads
        .flat_map(|l| l["workers"].as_array().into_iter().flatten())
        .collect();
    let assigned: BTreeSet<_> = workers
        .iter()
        .filter_map(|w| w["goal_id"].as_str())
        .collect();
    let mut selected = BTreeMap::new();
    for worker in workers {
        let reply = &worker["reply"];
        let (Some(id), Some(file), Some(status)) = (
            worker["goal_id"].as_str(),
            worker["file"].as_str(),
            reply["status"].as_str(),
        ) else {
            continue;
        };
        if !matches!(status, "proved" | "partial")
            || reply["goal_id"] != id
            || !worker["failed"].is_null()
            || !plan::valid_file(pkg, file)
            || plan.goal(id).is_none()
            || !rd["allowed"]
                .as_array()
                .is_some_and(|files| files.iter().any(|f| f == file))
        {
            continue;
        }
        let names: BTreeSet<_> = reply["lean_names"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        for g in &plan.goals {
            if g.kind != "lemma"
                || plan
                    .goals
                    .iter()
                    .any(|other| other.id != g.id && other.lean_name == g.lean_name)
                || g.file != file
                || !names.contains(g.lean_name.as_str())
                || assigned.contains(g.id.as_str())
                || refuted.contains(g.id.as_str())
                || !st.goals.get(&g.id).is_some_and(|s| {
                    s.status == "open" && s.file == file && s.lean_name == g.lean_name
                })
            {
                continue;
            }
            selected.entry(&g.id).or_insert_with(|| Candidate {
                primary: id.into(),
                status: status.into(),
                goal: g,
            });
        }
    }
    selected.into_values().collect()
}

// The source already has to build without sorry. Group the expensive queries
// by module, then decide on each sibling independently.
fn check(
    ctx: &Ctx,
    file: &str,
    goals: &[&Goal],
) -> std::result::Result<BTreeMap<String, String>, String> {
    let (module, key) = build_checked(ctx, file, false)?;
    let key = key.ok_or("missing module build key")?;
    if ctx.campaign.module_path(&module).to_str() != Some(file)
        || !module.split('.').all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '\'')
        })
    {
        return Err("unsupported module path".into());
    }
    let inputs: Vec<_> = goals
        .iter()
        .flat_map(|g| [g.lean_name.clone(), g.statement.clone()])
        .collect();
    let checked = fingerprint::signatures(ctx, &module, &inputs).map_err(|e| e.message)?;
    let (_, current_key) = build_checked(ctx, file, false)?;
    if current_key.as_ref() != Some(&key) {
        return Err("module or imports changed during verification".into());
    }
    let results = goals
        .iter()
        .map(|g| {
            let outcome = checked
                .get(&g.lean_name)
                .cloned()
                .unwrap_or_else(|| "unsupported_signature".into());
            (g.id.clone(), outcome)
        })
        .collect();
    Ok(results)
}

/// Run after the ordinary claims have settled, before integration. There are
/// no active proof writers here. A failed optional check leaves the goal open.
pub(super) fn recognize(eng: &mut Engine, round: u32) -> Result<()> {
    let Some(plan) = load_plan(&eng.ctx) else {
        return Ok(());
    };
    let st = eng.state()?;
    let mut files = BTreeMap::<_, Vec<_>>::new();
    for c in candidates(eng.ctx.pkg(), &plan, &st) {
        files.entry(c.goal.file.as_str()).or_default().push(c);
    }
    for (file, group) in files {
        if matches!(eng.checkpoint(round)?, crate::engine::Flow::Stop) {
            return Err(VdashError::new(
                130,
                "stopped during additional lemma checks",
            ));
        }
        let goals: Vec<_> = group.iter().map(|c| c.goal).collect();
        let result = check(&eng.ctx, file, &goals);
        if matches!(eng.checkpoint(round)?, crate::engine::Flow::Stop) {
            return Err(VdashError::new(
                130,
                "stopped during additional lemma checks",
            ));
        }
        if load_plan(&eng.ctx).as_ref() != Some(&plan) {
            eng.note(round, "plan changed during additional lemma checks");
            break;
        }
        let mut records = vec![];
        eng.update(|s| {
            if s.round != round || s.stage != "verify" {
                return;
            }
            for c in &group {
                let id = &c.goal.id;
                let Some(g) = s.goals.get_mut(id) else {
                    continue;
                };
                if g.status != "open" || g.file != file || g.lean_name != c.goal.lean_name {
                    continue;
                }
                let outcome = match &result {
                    Ok(map) => map[id].as_str(),
                    Err(_) => "check_failed",
                };
                let mut record = json!({"id":id, "primary":c.primary, "reply":c.status,
                                        "file":file, "outcome":outcome});
                if let Err(detail) = &result {
                    record["detail"] = json!(util::clip(detail, 500, false));
                }
                if s.round_data["additional_lemmas"][id] == record {
                    continue;
                }
                if outcome == "verified" {
                    g.status = "proved".into();
                    g.verified_round = Some(round);
                }
                s.round_data["additional_lemmas"][id] = record.clone();
                records.push(record);
            }
        })?;
        for record in records {
            if record["outcome"] == "verified" {
                events::emit(
                    &eng.ctx,
                    round,
                    "goal",
                    json!({"id":record["id"],"status":"proved"}),
                );
            }
            events::emit(&eng.ctx, round, "additional_lemma", record);
        }
    }
    Ok(())
}
