-- Optional companion to Fingerprint.lean. The module being checked is
-- already imported. Parse its lexical scopes, never replay its proofs.
namespace ApcTool.Signature
open Lean Meta Elab Frontend

private def scopedName (ns id : Name) : Name :=
  if (`_root_).isPrefixOf id then id.replacePrefix `_root_ .anonymous else ns ++ id

-- Re-elaboration allocates fresh names for the helpers behind a match.
-- Expand only Lean's registered matcher definitions, preserving the actual
-- branches, binder kinds and all other constants in the fingerprint.
private def signatureDag (env : Environment) (ty : Expr) : Except String String :=
  serExprDag <| ty.replace fun e => do
    let .const name levels := e | none
    guard (isMatcherCore env name)
    let some (.defnInfo d) := env.find? name | none
    return d.value.instantiateLevelParams d.levelParams levels

-- Use the grammar for a declaration with a mandatory type and NO body.
-- Only elaborate the binder and type nodes. Never dispatch the supplied
-- text through the command elaborator.
private def expected (name : Name) (text : String) : Command.CommandElabM String := do
  let text := text.trimAscii.toString
  unless text.startsWith "theorem " || text.startsWith "lemma " do throwError "expected theorem"
  let rest := text.dropWhile (· != ' ')
  let .ok stx := Parser.runParserCategory (← getEnv) `command ("axiom" ++ rest.toString)
    | throwError "invalid signature"
  let decl := stx[1]
  unless stx.isOfKind ``Parser.Command.declaration && decl.isOfKind ``Parser.Command.«axiom» do
    throwError "not a signature"
  let ident := decl[1][0].getId
  unless ident == name || scopedName (← getCurrNamespace) ident == name do
    throwError "different theorem name"
  let sig := decl[2]
  if (sig.find? fun s => s.isOfKind ``Parser.Term.byTactic || s.isOfKind ``Parser.Term.hole ||
      s.isOfKind ``Parser.Term.sorry || s.isOfKind ``Parser.Term.syntheticHole).isSome then
    throwError "unsupported term"
  let (binders, result) := expandDeclSig sig
  Command.runTermElabM fun vars => do
    Term.elabBinders binders.getArgs fun xs => do
      let ty ← Term.elabType result
      Term.synthesizeSyntheticMVarsNoPostponing
      let ty ← instantiateMVars ty
      let ty ← mkForallFVars xs ty
      let ty ← mkForallFVars vars ty (usedOnly := true)
      let ty ← instantiateMVars ty
      if ty.hasMVar || ty.hasSorry then throwError "incomplete type"
      match signatureDag (← getEnv) ty with
      | .ok dag => return dag
      | .error msg => throwError msg

private def checkOne (name : Name) (text : String) : FrontendM String := do
  let saved ← getCommandState
  try
    let ty ← runCommandElabM (expected name text)
    if (← getCommandState).messages.hasErrors then return "unsupported_signature"
    let some info := saved.env.find? name | return "missing"
    let .ok actual := signatureDag saved.env info.type | return "unsupported_signature"
    return if actual == ty then "verified" else "type_mismatch"
  catch _ => return "unsupported_signature"
  finally setCommandState saved

-- A scoped option often gives just one proof a larger heartbeat allowance.
-- Locate the enclosed declaration without raising the checker's own limits.
private partial def unwrapOptions (cmd : Syntax) : Syntax :=
  if cmd.isOfKind ``Parser.Command.«in» && cmd[0].isOfKind ``Parser.Command.«set_option» then
    unwrapOptions cmd[2]
  else cmd

-- Local instances affect implicit arguments in the type and disappear on
-- import. Restore just this scope command, never arbitrary attributes.
private def isLocalInstance (cmd : Syntax) : Bool :=
  match cmd with
  | `(command| attribute [local instance] $ids:ident*) => !ids.isEmpty
  | _ => false

-- Mathlib's `lemma` (and Batteries' `lemma`) keep `theorem`'s layout:
-- modifiers, then `lemma` declId signature body. The name is at the same place.
private def lemmaKinds : List SyntaxNodeKind := [`lemma, `Batteries.Tactic.Lemma.lemmaCmd]

private def isTheorem (cmd : Syntax) : Bool :=
  (cmd.isOfKind ``Parser.Command.declaration && cmd[1].isOfKind ``Parser.Command.«theorem») ||
  lemmaKinds.contains cmd.getKind

private partial def scan (requests : List (String × String)) : FrontendM (List (String × Json)) := do
  let mut results := []
  repeat
    updateCmdPos
    let state ← getCommandState
    let scope := state.scopes.head!
    let pm := { env := state.env, options := scope.opts, currNamespace := scope.currNamespace,
                openDecls := scope.openDecls : Parser.ParserModuleContext }
    let (cmd, ps, messages) := Parser.parseCommand (← getInputContext) pm (← getParserState) {}
    if messages.hasErrors || Parser.isTerminalCommand cmd then break
    setParserState ps
    if isLocalInstance cmd || [``Parser.Command.«namespace», ``Parser.Command.«section», ``Parser.Command.«end»,
        ``Parser.Command.«variable», ``Parser.Command.«universe», ``Parser.Command.«open»].contains cmd.getKind then
      elabCommandAtFrontend cmd
      if (← getCommandState).messages.hasErrors then break
    let cmd := unwrapOptions cmd
    if isTheorem cmd then
      let name := scopedName scope.currNamespace cmd[1][1][0].getId
      for (id, text) in requests do
        if name == id.toName then
          results := (id, Json.str (← checkOne name text)) :: results
      if results.length == requests.length then break
  return results

def check (file moduleName : String) (requests : List (String × String)) : MetaM Unit := do
  let env ← getEnv
  let mut eligible := []
  let mut rejected := []
  for (id, text) in requests do
    let n := id.toName
    let reason ← match env.find? n with
      | none => pure "missing"
      | some info =>
        if moduleOfConst env n != moduleName then pure "wrong_module"
        else if kindOfConst info != "theorem" then pure "wrong_kind"
        else
          let axs ← Lean.collectAxioms n
          if axs.any (fun a => !([ `propext, `Quot.sound, `Classical.choice ].contains a)) then
            pure "nonstandard_axiom"
          else pure ""
    if reason.isEmpty then eligible := (id, text) :: eligible
    else rejected := (id, Json.str reason) :: rejected
  let ctx := Parser.mkInputContext (← IO.FS.readFile file) file
  let (_, parserState, messages) ← Parser.parseHeader ctx
  let state := { commandState := Command.mkState (← getEnv) messages, parserState,
                 cmdPos := parserState.pos : Frontend.State }
  let (results, _) ← (scan eligible {inputCtx := ctx}).run state
  IO.println s!"APCFP {(Json.mkObj (rejected ++ results)).compress}"

end ApcTool.Signature
