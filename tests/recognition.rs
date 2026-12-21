mod common;

use serde_json::json;
use std::fs;

#[test]
fn final_verification_recognizes_only_eligible_lemmas_once() {
    use vdash::backend::pool::Pool;
    use vdash::engine::{
        plan::{self, Goal, Plan},
        team, Engine, Opts,
    };
    use vdash::{events, jsonio, paths::State, policy};
    require_lean!();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("run");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("campaign.toml"),
        format!(
            "id='recognition'\nhost_project='{}'\nuse_mathlib=false\n",
            common::real_host_project().display()
        ),
    )
    .unwrap();
    let config_path = dir.join("campaign.toml");
    let default_config = fs::read_to_string(&config_path).unwrap();
    fs::write(
        &config_path,
        format!("{default_config}\n[policy]\nrecognize_additional_lemmas = false\n"),
    )
    .unwrap();
    assert!(
        !vdash::config::load(&dir)
            .unwrap()
            .policy
            .recognize_additional_lemmas
    );
    fs::write(&config_path, default_config).unwrap();
    let ctx = vdash::paths::Ctx::for_test(&dir, tmp.path().join("state")).unwrap();
    let file = "lean/Apc/Proof/Work/Local.lean";
    fs::create_dir_all(ctx.proof_work_dir()).unwrap();
    let mut plan = Plan {
        version: 1,
        revision: 1,
        goals: vec![],
    };
    fs::write(
        dir.join("lean/Apc/Proof/Work/Imported.lean"),
        "namespace Apc\ntheorem imported : True := trivial\nend Apc\n",
    )
    .unwrap();
    let mut source = "import Apc.Proof.Work.Imported\nnamespace Apc\naxiom impossible : False\ntheorem unsafeProof : True := impossible.elim\n".to_owned();
    source += r#"class Tag where value : Nat
instance fallback : Tag := ⟨0⟩
def special : Tag := ⟨1⟩
section
attribute [local instance] special
theorem scopedTag : Tag.value = 1 := rfl
theorem differentTag : Tag.value = 1 := rfl
end
theorem outerTag : Tag.value = 0 := rfl
theorem branch (x : Option Nat) (h : match x with | some a => a = 1 | none => False) : True := trivial
theorem changedBranch (x : Option Nat) (h : match x with | some a => a = 1 | none => False) : True := trivial
"#;
    let mut names = vec![];
    for id in [
        "root",
        "one",
        "two",
        "wrong",
        "scopedTag",
        "differentTag",
        "outerTag",
        "branch",
        "changedBranch",
        "imported",
        "unsafeProof",
        "missing",
        "malformed",
        "unlisted",
        "refuted",
        "assigned",
        "w",
        "headline",
        "elsewhere",
        "stale",
    ] {
        let name = format!("Apc.{id}");
        if !matches!(
            id,
            "root"
                | "imported"
                | "unsafeProof"
                | "missing"
                | "scopedTag"
                | "differentTag"
                | "outerTag"
                | "branch"
                | "changedBranch"
        ) {
            source += &format!("theorem {id} : True := trivial\n");
        }
        if id != "unlisted" {
            names.push(name.clone());
        }
        let kind = match id {
            "w" => "witness",
            "headline" => "target",
            _ => "lemma",
        };
        let ty = if id == "wrong" { "False" } else { "True" };
        plan.goals.push(Goal {
            id: id.into(),
            kind: kind.into(),
            lean_name: name,
            statement: match id {
                "malformed" => "theorem malformed : True := trivial".into(),
                "scopedTag" => "theorem scopedTag : Tag.value = 1".into(),
                "differentTag" => "theorem differentTag : @Tag.value fallback = 1".into(),
                "outerTag" => "theorem outerTag : Tag.value = 0".into(),
                "branch" => "theorem branch (x : Option Nat) (h : match x with | some a => a = 1 | none => False) : True".into(),
                "changedBranch" => "theorem changedBranch (x : Option Nat) (h : match x with | some a => a = 2 | none => False) : True".into(),
                _ => format!("theorem {id} : {ty}"),
            },
            file: if id == "elsewhere" {
                "lean/Apc/Proof/Work/Other.lean".into()
            } else {
                file.into()
            },
            depends_on: vec![],
            parent_target: "Apc.headline".into(),
        });
    }
    fs::write(dir.join(file), source + "end Apc\n").unwrap();
    let mut st = State::new_init();
    st.round = 1;
    st.stage = "verify".into();
    plan::merge_into_state(None, &plan, &mut st);
    st.goals.get_mut("root").unwrap().status = "claimed".into();
    st.goals.get_mut("stale").unwrap().status = "stale".into();
    st.round_data = json!({"allowed":[file],"claims":{(file):"L1"},
    "leads":{"L1":{"refuted":["refuted"],"escalations_written":true,"workers":[
      {"goal_id":"root","file":file,"diagnostic":"File check passed",
       "reply":{"goal_id":"root","status":"partial","lean_names":names,"new_definitions":[]}},
      {"goal_id":"assigned","file":"lean/Apc/Proof/Work/Assigned.lean","failed":"crash"}
    ]}}});
    jsonio::write_atomic(ctx.campaign.plan_file(), &plan).unwrap();
    jsonio::write_atomic(ctx.campaign.state_file(), &st).unwrap();
    let pool = Pool::new(&ctx, vec![]);
    let mut eng = Engine::new(ctx, &pool, Opts::default(), Default::default());
    let verify = |eng: &mut Engine| {
        eng.snap = Some(policy::snapshot(&eng.ctx));
        team::verify(eng, 1).unwrap();
        eng.state().unwrap()
    };
    let default_recognition = eng.ctx.cfg.policy.recognize_additional_lemmas;
    assert!(default_recognition);
    eng.ctx.cfg.policy.recognize_additional_lemmas = false;
    assert_eq!(verify(&mut eng).goals["one"].status, "open");
    eng.ctx.cfg.policy.recognize_additional_lemmas = default_recognition;
    eng.opts.single = true;
    assert_eq!(verify(&mut eng).goals["one"].status, "open");
    eng.opts.single = false;
    let st = verify(&mut eng);
    let proved: Vec<_> = st
        .goals
        .iter()
        .filter(|(_, g)| g.status == "proved")
        .map(|(k, _)| k.as_str())
        .collect();
    assert_eq!(proved, ["branch", "one", "outerTag", "scopedTag", "two"]);
    assert_eq!(st.goals["one"].verified_round, Some(1));
    assert_eq!(st.goals["root"].status, "open");
    assert_eq!(
        st.round_data["leads"]["L1"]["workers"][0]["reply"]["status"],
        "partial"
    );
    assert_eq!(verify(&mut eng).goals, st.goals);
    assert_eq!(
        st.round_data["additional_lemmas"]["wrong"]["outcome"],
        "type_mismatch"
    );
    for (id, outcome) in [
        ("differentTag", "type_mismatch"),
        ("changedBranch", "type_mismatch"),
        ("imported", "wrong_module"),
        ("unsafeProof", "nonstandard_axiom"),
        ("missing", "missing"),
        ("malformed", "unsupported_signature"),
    ] {
        assert_eq!(
            st.round_data["additional_lemmas"][id]["outcome"], outcome,
            "{id}"
        );
    }
    let (events, _) = events::follow(&eng.ctx.campaign.events_file(), 0);
    assert_eq!(events.iter().filter(|e| e.kind == "goal").count(), 5);
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == "additional_lemma"
                && e.data["outcome"] == "verified"
                && e.data["primary"] == "root")
            .count(),
        5
    );

    // A successful primary gets its ordinary claim check. The next lemma
    // shares its file, with an independent type check.
    fs::write(dir.join(file), "namespace Apc\ntheorem root : True := trivial\ntheorem unlisted : True := trivial\nend Apc\n").unwrap();
    eng.update(|s| {
        let reply = &mut s.round_data["leads"]["L1"]["workers"][0]["reply"];
        reply["status"] = json!("proved");
        reply["lean_names"] = json!(["Apc.root", "Apc.unlisted"]);
    })
    .unwrap();
    let st = verify(&mut eng);
    assert_eq!(st.goals["root"].status, "proved");
    assert_eq!(st.goals["unlisted"].status, "proved");
    assert_eq!(
        st.round_data["additional_lemmas"]["unlisted"]["primary"],
        "root"
    );
}

#[test]
fn mathlib_lemma_declarations_are_recognized() {
    use vdash::backend::pool::Pool;
    use vdash::engine::{
        plan::{self, Goal, Plan},
        team, Engine, Opts,
    };
    use vdash::{jsonio, paths::State, policy};
    require_lean!();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("run");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("campaign.toml"),
        format!(
            "id='recognition-lemma'\nhost_project='{}'\nuse_mathlib=true\n",
            common::real_host_project().display()
        ),
    )
    .unwrap();
    let ctx = vdash::paths::Ctx::for_test(&dir, tmp.path().join("state")).unwrap();
    let file = "lean/Apc/Proof/Work/Local.lean";
    fs::create_dir_all(ctx.proof_work_dir()).unwrap();
    // `lemma`, `set_option … in lemma` and an attribute-carrying `lemma` all count.
    fs::write(
        dir.join(file),
        "import Mathlib.Tactic.Lemma\nnamespace Apc\ntheorem root : True := trivial\n\
         lemma plain : True := trivial\n\
         set_option maxHeartbeats 400000 in\nlemma optioned : True := trivial\n\
         @[simp] lemma tagged : (1 : Nat) = 1 := rfl\n\
         lemma wrongType : True := trivial\nend Apc\n",
    )
    .unwrap();
    let goal = |id: &str, statement: &str| Goal {
        id: id.into(),
        kind: "lemma".into(),
        lean_name: format!("Apc.{id}"),
        statement: statement.into(),
        file: file.into(),
        depends_on: vec![],
        parent_target: "Apc.headline".into(),
    };
    let plan = Plan {
        version: 1,
        revision: 1,
        goals: vec![
            goal("root", "theorem root : True"),
            goal("plain", "lemma plain : True"),
            goal("optioned", "theorem optioned : True"),
            goal("tagged", "lemma tagged : (1 : Nat) = 1"),
            goal("wrongType", "lemma wrongType : False"),
        ],
    };
    let mut st = State::new_init();
    st.round = 1;
    st.stage = "verify".into();
    plan::merge_into_state(None, &plan, &mut st);
    st.goals.get_mut("root").unwrap().status = "claimed".into();
    let names = ["Apc.root", "Apc.plain", "Apc.optioned", "Apc.tagged", "Apc.wrongType"];
    st.round_data = json!({"allowed":[file],"claims":{(file):"L1"},
      "leads":{"L1":{"refuted":[],"escalations_written":true,"workers":[
        {"goal_id":"root","file":file,"diagnostic":"File check passed",
         "reply":{"goal_id":"root","status":"proved","lean_names":names,"new_definitions":[]}}]}}});
    jsonio::write_atomic(ctx.campaign.plan_file(), &plan).unwrap();
    jsonio::write_atomic(ctx.campaign.state_file(), &st).unwrap();
    let pool = Pool::new(&ctx, vec![]);
    let mut eng = Engine::new(ctx, &pool, Opts::default(), Default::default());
    eng.snap = Some(policy::snapshot(&eng.ctx));
    team::verify(&mut eng, 1).unwrap();
    let st = eng.state().unwrap();
    for id in ["root", "plain", "optioned", "tagged"] {
        assert_eq!(st.goals[id].status, "proved", "{id}: {}", st.round_data["additional_lemmas"][id]);
    }
    assert_eq!(st.round_data["additional_lemmas"]["wrongType"]["outcome"], "type_mismatch");
}
