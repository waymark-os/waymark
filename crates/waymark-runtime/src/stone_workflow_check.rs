// SPDX-License-Identifier: MIT OR Apache-2.0

//! Workflow wiring: every stage input and every way back names something an
//! earlier stage provides.
//!
//! The rules are stated once, over a plain view of the stages
//! ([`wiring_problem`]), and used twice:
//!
//! - when a workflow value is built (`workflow(...)`, `workflow_patch(...)`),
//!   over the real stage values;
//! - before the program runs ([`check_program`]), over what the source
//!   states as literals: a `workflow name:` block, or a top-level
//!   `workflow("name", a, b)` call whose stages are names of top-level
//!   `@stage` functions.
//!
//! One more before-run rule is about gates, not wiring: a stage whose gate
//! only checks files that an earlier stage's gate checks would never run its
//! body ([`reused_gate_problem`]).
//!
//! The before-run check only compares declared names. Whatever the source
//! does not state as a literal (a computed `inputs=`, an evidence function,
//! a stage built with `workflow_stage(...)`) is left to the run, where the
//! same rules apply to the real values.

use std::collections::{HashMap, HashSet};

use nu_protocol::{shell_error::generic::GenericError, ShellError};

use crate::stone_ast::{
    at_statement, locate_in, AssignTarget, Block, Call, Expr, FormattedStringPart, FunctionDef,
    Mistakes, Program, Stmt,
};
use crate::stone_record_access::for_each_child;

/// The most times one stage may send its workflow back (`max_returns`).
pub(crate) const MAX_WORKFLOW_RETURNS: u32 = 8;

/// `command_succeeded()` with no command accepts whichever command the
/// stage's action returned. A plain-code body states that command; in an
/// agent loop the gate is checked after every step, so any command the
/// model ran (an `ls`, say) would open it.
pub(crate) const ANY_COMMAND_GATE_IN_AGENT_LOOP: &str = "command_succeeded() with no command accepts whichever command the stage body returns, so it only fits a stage whose body is plain code ending in `return run([...])`. In an agent_loop() stage the gate is checked after every step and any successful command would satisfy it; name the command there: command_succeeded([\"python\", \"-m\", \"pytest\", \"-q\"])";

/// `output=` is the value a stage body written as code returns; an
/// `agent_loop()` stage hands on its recorded findings instead.
pub(crate) const OUTPUT_IN_AGENT_LOOP: &str = "output= is the record a stage body written as code returns; an agent_loop() stage returns no value, and hands on the findings it records under decision_recorded(resolved={...}) instead. Remove output=, or write the stage as code that ends with `return R(...)`";

/// `command_succeeded()` with no command judges the command the stage
/// body returned; a stage with `output=` returns its record instead.
pub(crate) const ANY_COMMAND_GATE_WITH_OUTPUT: &str = "command_succeeded() with no command judges the command the stage body returns, but a stage with output= returns its record. Name the command (command_succeeded([\"python\", \"-m\", \"pytest\", \"-q\"])), or check the result inside the body and put it in the record";

/// One input of a stage: the producing stage and, when the consumer selects
/// fields, each field with the kind it expects.
pub(crate) struct InputView<'a> {
    pub(crate) stage: &'a str,
    pub(crate) fields: Option<Vec<(&'a str, &'a str)>>,
}

/// What the wiring rules need to know about a stage. `None` means "not
/// known here"; the rule that needs it is skipped.
pub(crate) struct StageView<'a> {
    pub(crate) name: &'a str,
    pub(crate) inputs: Option<Vec<InputView<'a>>>,
    /// The findings the stage's gate declares it resolves, with their kinds.
    pub(crate) findings: Option<Vec<(&'a str, &'a str)>>,
    pub(crate) on_fail: Option<&'a str>,
    pub(crate) has_when: bool,
    /// The stage declares `output=`: it hands on the value it returns.
    pub(crate) has_output: bool,
}

/// The first wiring mistake in `stages`: the index of the stage that states
/// it, and the message to report.
pub(crate) fn wiring_problem(workflow: &str, stages: &[StageView]) -> Option<(usize, String)> {
    for (index, stage) in stages.iter().enumerate() {
        let earlier = &stages[..index];
        for input in stage.inputs.iter().flatten() {
            let Some(producer) = earlier.iter().find(|candidate| candidate.name == input.stage)
            else {
                return Some((index, format!(
                    "workflow `{workflow}` stage `{}` input `{}` must name an earlier stage in the same workflow",
                    stage.name, input.stage
                )));
            };
            let (Some(fields), Some(declared)) = (&input.fields, &producer.findings) else {
                continue;
            };
            for (field, kind) in fields {
                let Some((_, declared_kind)) = declared.iter().find(|(name, _)| name == field)
                else {
                    return Some((index, format!(
                        "workflow `{workflow}` stage `{}` input `{}.{field}` is not declared by the producer's resolved decision contract",
                        stage.name, input.stage
                    )));
                };
                if declared_kind != kind {
                    return Some((index, format!(
                        "workflow `{workflow}` stage `{}` input `{}.{field}` expects kind `{kind}`, but the producer declares `{declared_kind}`",
                        stage.name, input.stage
                    )));
                }
            }
        }
        if earlier.iter().any(|candidate| candidate.name == stage.name) {
            return Some((index, format!(
                "workflow `{workflow}` has duplicate stage `{}`",
                stage.name
            )));
        }
    }
    edge_problem(workflow, stages)
}

/// `on_fail` must name an earlier stage of the same workflow, and that
/// stage must not have a condition: a skipped stage could not act on the
/// failure it was sent.
pub(crate) fn edge_problem(workflow: &str, stages: &[StageView]) -> Option<(usize, String)> {
    for (index, stage) in stages.iter().enumerate() {
        let Some(target) = stage.on_fail else {
            continue;
        };
        let earlier = &stages[..index];
        let Some(target_stage) = earlier.iter().find(|candidate| candidate.name == target) else {
            let why = if target == stage.name {
                "a stage cannot go back to itself; use max_attempts or max_actions to retry in place".to_string()
            } else if stages.iter().any(|candidate| candidate.name == target) {
                format!("`{target}` comes later")
            } else {
                format!("no stage is named `{target}`")
            };
            let listed = if earlier.is_empty() {
                "it is the first stage, so there is nothing to go back to".to_string()
            } else {
                format!(
                    "earlier stages: {}",
                    earlier
                        .iter()
                        .map(|candidate| candidate.name)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            return Some((index, format!(
                "workflow `{workflow}` stage `{}` on_fail=\"{target}\" must name an earlier stage in the same workflow: {why}; {listed}",
                stage.name
            )));
        };
        if target_stage.has_when {
            return Some((index, format!(
                "workflow `{workflow}` stage `{}` on_fail=\"{target}\": stage `{target}` has when=, so it could be skipped and never act on the failure; go back to a stage without a condition",
                stage.name
            )));
        }
    }
    None
}

/// Reject, before any statement runs, a workflow whose source states a
/// wiring mistake.
pub(crate) fn check_program(program: &Program) -> Result<(), ShellError> {
    let stages = declared_stages(&program.statements);
    let records: HashSet<&str> = program
        .statements
        .iter()
        .filter_map(|statement| match statement {
            Stmt::RecordDef(record) => Some(record.name.as_str()),
            _ => None,
        })
        .collect();
    let located = |message: String, offset: Option<u32>| {
        locate_in(at_statement(wiring_error(message), offset), &program.origin)
    };
    let definitions: HashMap<&str, &FunctionDef> = program
        .statements
        .iter()
        .filter_map(|statement| match statement {
            Stmt::FunctionDef(function) => Some((function.name.as_str(), function)),
            _ => None,
        })
        .collect();
    // Names the program binds at the top level, other than generated ones.
    let mut top_level: HashSet<&str> = HashSet::new();
    assigned_names(&program.statements, &mut top_level);
    // Every stage's mistake is reported, not only the first.
    let mut mistakes = Mistakes::default();
    for (offset, statement) in program.statements.located() {
        if let Stmt::FunctionDef(function) = statement {
            if let Some(problem) = bound_problem(function)
                .or_else(|| output_problem(function, &records))
                .or_else(|| gate_problem(function))
                .or_else(|| stage_body_problem(function))
                .or_else(|| handler_arity_problem(function, &definitions, &top_level))
            {
                mistakes.push(located(problem, offset));
            }
        }
    }
    for statement in program.statements.iter() {
        match statement {
            Stmt::FunctionDef(function) if !function.name.starts_with("__stone_workflow_") => {
                top_level.insert(function.name.as_str());
            }
            Stmt::RecordDef(record) => {
                top_level.insert(record.name.as_str());
            }
            _ => {}
        }
    }
    let mut problems = Vec::new();
    for_each_workflow(&program.statements, &stages, &mut |name, views, functions| {
        if let Some(problem) = wiring_problem(name, views)
            .or_else(|| reused_gate_problem(name, views, functions, &definitions))
            .or_else(|| input_name_problem(name, views, functions, &definitions, &top_level))
            .or_else(|| step_field_problem(name, views, functions, &definitions))
            .map(|(stage, message)| (message, functions[stage].to_string()))
        {
            problems.push(problem);
        }
    });
    for (message, function) in problems {
        // Point at the stage that states the mistake: its `stage` header in
        // a workflow block, or its `@stage` function.
        let offset = program
            .statements
            .located()
            .find(|(_, statement)| matches!(statement, Stmt::FunctionDef(def) if def.name == function))
            .and_then(|(offset, _)| offset);
        mistakes.push(located(message, offset));
    }
    mistakes.finish()
}

/// Before-run warnings: wiring that runs but may not do what was meant.
pub(crate) fn warnings(statements: &Block) -> Vec<String> {
    let stages = declared_stages(statements);
    let mut found = Vec::new();
    // A workflow is a value until `workflow_run` runs it. Not an error: a
    // session may run it in a later call.
    if !calls_any(statements, &["workflow_run", "workflow_main"]) {
        let mut declared = Vec::new();
        for statement in statements.iter() {
            statement_exprs(statement, &mut |expr| {
                workflow_calls(expr, &mut |call| {
                    if let Some(Expr::String(name)) = call.positional.first() {
                        declared.push(name.clone());
                    }
                })
            });
        }
        for name in declared {
            found.push(format!(
                "workflow `{name}` is declared but this program never runs it: no stage runs until `report = workflow_run({name})`. Add that line after the workflow, then read `report.ok` and `report.failed_stage`"
            ));
        }
    }
    let definitions: HashMap<&str, &FunctionDef> = statements
        .iter()
        .filter_map(|statement| match statement {
            Stmt::FunctionDef(function) => Some((function.name.as_str(), function)),
            _ => None,
        })
        .collect();
    let mut containers: HashSet<&str> = HashSet::new();
    for statement in statements.iter() {
        if let Stmt::Assign {
            target: AssignTarget::Name(name),
            value: Expr::Record(_) | Expr::List(_),
        } = statement
        {
            containers.insert(name.as_str());
        }
    }
    for statement in statements.iter() {
        if let Stmt::FunctionDef(function) = statement {
            if let Some(warning) = constant_checked_field_warning(function, &definitions) {
                found.push(warning);
            }
        }
    }
    for_each_workflow(statements, &stages, &mut |name, views, functions| {
        if let Some(warning) = shared_state_warning(name, views, functions, &definitions, &containers) {
            found.push(warning);
        }
        for stage in views {
            for input in stage.inputs.iter().flatten() {
                let conditional = views
                    .iter()
                    .any(|candidate| candidate.name == input.stage && candidate.has_when);
                let typed = views
                    .iter()
                    .any(|candidate| candidate.name == input.stage && candidate.has_output);
                if conditional && typed {
                    found.push(format!(
                        "workflow `{name}`: stage `{}` takes input from `{}`, which has when= and may be skipped; `{}` is then None in `{}`. Check `if {} is None:` before reading its fields, or remove the condition",
                        stage.name, input.stage, input.stage, stage.name, input.stage
                    ));
                } else if conditional {
                    found.push(format!(
                        "workflow `{name}`: stage `{}` takes input from `{}`, which has when= and may be skipped; `step.stage_outputs` then has no `{}` entry. Handle the missing entry in the stage, or remove the condition",
                        stage.name, input.stage, input.stage
                    ));
                }
            }
        }
    });
    found
}

/// `max_returns` without `on_fail`, or a literal outside its range.
fn bound_problem(function: &FunctionDef) -> Option<String> {
    let stage = function.stage.as_ref()?;
    let max_returns = stage.max_returns.as_ref()?;
    let name = match &stage.name {
        Some(Expr::String(name)) => name,
        _ => &function.name,
    };
    if matches!(stage.on_fail, None | Some(Expr::None)) {
        return Some(format!(
            "stage `{name}` max_returns needs on_fail=: it bounds how many times the stage may send the workflow back to the on_fail stage"
        ));
    }
    match max_returns {
        Expr::Int(text)
            if !text
                .parse::<u32>()
                .is_ok_and(|value| (1..=MAX_WORKFLOW_RETURNS).contains(&value)) =>
        {
            Some(format!(
                "stage `{name}` max_returns must be between 1 and {MAX_WORKFLOW_RETURNS}"
            ))
        }
        _ => None,
    }
}

/// A stage's `validate=`, `when=`, or `repair=` naming a top-level function
/// that cannot be called with the one argument the runtime passes it. The
/// runtime rejects it only when the workflow is built, after every command
/// before `workflow_run` has run. `assigned` holds the top-level names some
/// assignment rebinds; such a name may not hold the `def` when the stage runs.
fn handler_arity_problem(
    function: &FunctionDef,
    definitions: &HashMap<&str, &FunctionDef>,
    assigned: &HashSet<&str>,
) -> Option<String> {
    let stage = function.stage.as_ref()?;
    let name = match &stage.name {
        Some(Expr::String(name)) => name.as_str(),
        _ => function.name.as_str(),
    };
    let handlers = [
        ("validate", &stage.validate, "the value the stage returned"),
        ("when", &stage.when, "the stage context `step`"),
        ("repair", &stage.repair, "the stage context `step`"),
    ];
    for (role, handler, argument) in handlers {
        let Some(Expr::Name(handler)) = handler else {
            continue;
        };
        if assigned.contains(handler.as_str()) {
            continue;
        }
        let Some(definition) = definitions.get(handler.as_str()) else {
            continue;
        };
        let required = definition
            .params
            .iter()
            .filter(|parameter| parameter.default.is_none())
            .count();
        if (required..=definition.params.len()).contains(&1) {
            continue;
        }
        let takes = match definition.params.len() {
            0 => "takes no argument".to_string(),
            _ => format!("needs {required} arguments"),
        };
        let first = definition
            .params
            .first()
            .map_or("value", |parameter| parameter.name.as_str());
        return Some(format!(
            "stage `{name}` {role}={handler}: `{handler}` {takes}, but {role}= calls it with exactly one, {argument}. Write `def {handler}({first}):` and read what it needs from that argument"
        ));
    }
    None
}

/// A gate that is, or contains, `command_succeeded()` with no command, on a
/// stage that cannot satisfy it: an agent loop, or a plain-code body that
/// never returns a value.
fn gate_problem(function: &FunctionDef) -> Option<String> {
    fn accepts_any_command(evidence: &Expr) -> bool {
        let Expr::Call(call) = evidence else {
            return false;
        };
        match call.name.as_str() {
            "command_succeeded" => call.positional.is_empty() && call.named.is_empty(),
            "all_evidence" => call.positional.iter().any(accepts_any_command),
            _ => false,
        }
    }
    let stage = function.stage.as_ref()?;
    if !accepts_any_command(&stage.evidence) {
        return None;
    }
    let name = match &stage.name {
        Some(Expr::String(name)) => name,
        _ => &function.name,
    };
    // A `stage` block's body is followed by a generated `return` of a plain
    // successful action, for a body that falls off the end. It is not a
    // command result, so it does not count.
    let written = written_body(function);
    match stage.agent_loop {
        Some(Expr::Bool(true)) => Some(format!("stage `{name}`: {ANY_COMMAND_GATE_IN_AGENT_LOOP}")),
        None | Some(Expr::Bool(false)) if !returns_a_value(written) => Some(format!(
            "stage `{name}` has the gate command_succeeded(), which checks the command result the stage body returns, but the body never returns one. End the body with `return run([...])`, or return the result it kept: `result = run(cmd)` ... `return result`"
        )),
        _ => None,
    }
}

/// A stage that cannot get past its first run: a `decision_recorded(...)`
/// gate on a plain-code body (only an agent loop records a decision), or an
/// `@stage` function that returns nothing (the action must return a record
/// with `ok`; a `stage` block adds that return itself).
fn stage_body_problem(function: &FunctionDef) -> Option<String> {
    fn needs_decision(evidence: &Expr) -> bool {
        let Expr::Call(call) = evidence else {
            return false;
        };
        match call.name.as_str() {
            "decision_recorded" => true,
            "all_evidence" => call.positional.iter().any(needs_decision),
            _ => false,
        }
    }
    let stage = function.stage.as_ref()?;
    if matches!(stage.agent_loop, Some(Expr::Bool(true))) {
        return None;
    }
    let name = match &stage.name {
        Some(Expr::String(name)) => name,
        _ => &function.name,
    };
    let block = function.name.starts_with("__stone_workflow_");
    let written = written_body(function);
    // A body that calls agent_loop() lets the model act and record; what it
    // records is not visible in the source.
    if returns_a_value(written) || calls_any(written, &["agent_loop"]) {
        return None;
    }
    if needs_decision(&stage.evidence) {
        return Some(format!(
            "stage `{name}` has the gate decision_recorded(...), which holds only after the model records a decision in an agent_loop() stage. This stage's body is plain code, so the gate can never hold and the workflow would stop here every time. Gate it on a file the body writes instead: write_text(\"/testbed/.scratch/{name}.txt\", ...) and ensure file_nonempty(\"/testbed/.scratch/{name}.txt\")"
        ));
    }
    if !block {
        return Some(format!(
            "stage `{name}`: a function declared with @stage(...) must return a record with a boolean `ok` (for example `return run(cmd)`), and this body returns nothing, so the workflow would stop with an error when the stage runs. Return the result of the stage's last command, or write the workflow as a `workflow name:` block of `stage` entries, whose bodies need no return"
        ));
    }
    None
}

/// The statements the author wrote in a stage body. A `stage` block without
/// `output=` ends with a generated `return` of a plain successful action,
/// for a body that falls off the end; it is left out.
fn written_body(function: &FunctionDef) -> &[Stmt] {
    let body: &[Stmt] = &function.body;
    let generated_return = function.name.starts_with("__stone_workflow_")
        && function
            .stage
            .as_ref()
            .is_some_and(|stage| matches!(stage.output, None | Some(Expr::None)));
    if generated_return {
        &body[..body.len().saturating_sub(1)]
    } else {
        body
    }
}

/// Mistakes in a stage with `output=` that the source states: it is an
/// agent loop, its gate judges a returned command, its body never returns a
/// value, or it returns a record of another declared class.
fn output_problem(function: &FunctionDef, records: &HashSet<&str>) -> Option<String> {
    let stage = function.stage.as_ref()?;
    let output = stage.output.as_ref().filter(|output| !matches!(output, Expr::None))?;
    let name = match &stage.name {
        Some(Expr::String(name)) => name,
        _ => &function.name,
    };
    if matches!(stage.agent_loop, Some(Expr::Bool(true))) {
        return Some(format!("stage `{name}`: {OUTPUT_IN_AGENT_LOOP}"));
    }
    if accepts_any_command(&stage.evidence) {
        return Some(format!("stage `{name}`: {ANY_COMMAND_GATE_WITH_OUTPUT}"));
    }
    let declared = match output {
        Expr::Name(declared) => Some(declared.as_str()),
        _ => None,
    };
    let shown = declared.unwrap_or("the declared type");
    if !returns_a_value(&function.body) {
        return Some(format!(
            "stage `{name}` declares output={shown}, but its body never returns a value, so the stage would stop with an error when it runs. Later stages read what it returns: end the body with `return {shown}(...)`"
        ));
    }
    // A union or a computed type: which classes it allows is not stated.
    let declared = declared.filter(|declared| records.contains(declared))?;
    let mut returned = Vec::new();
    returned_constructors(&function.body, records, &mut returned);
    let other = returned.into_iter().find(|class| *class != declared)?;
    Some(format!(
        "stage `{name}` declares output={declared}, but its body returns `{other}(...)`. Later stages read the value as a {declared}: return `{declared}(...)`, or declare output={other}"
    ))
}

fn accepts_any_command(evidence: &Expr) -> bool {
    let Expr::Call(call) = evidence else {
        return false;
    };
    match call.name.as_str() {
        "command_succeeded" => call.positional.is_empty() && call.named.is_empty(),
        "all_evidence" => call.positional.iter().any(accepts_any_command),
        _ => false,
    }
}

/// The record classes of `return R(...)` statements, at any depth outside
/// nested functions.
fn returned_constructors<'a>(statements: &'a [Stmt], records: &HashSet<&str>, found: &mut Vec<&'a str>) {
    for statement in statements {
        match statement {
            Stmt::Return(Some(Expr::Call(call))) if records.contains(call.name.as_str()) => {
                found.push(call.name.as_str());
            }
            Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::With { body, .. } => {
                returned_constructors(body, records, found)
            }
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                returned_constructors(then_branch, records, found);
                returned_constructors(else_branch, records, found);
            }
            Stmt::Try { body, handlers } => {
                returned_constructors(body, records, found);
                for handler in handlers {
                    returned_constructors(&handler.body, records, found);
                }
            }
            _ => {}
        }
    }
}

/// In a `workflow` block, a stage reads an earlier stage's value under the
/// stage's name, and only when it lists the stage in `inputs=`. Two
/// mistakes the source states: reading that name without listing the stage
/// (the name is then not bound), and a stage name that is also a top-level
/// name the consuming stage would lose.
fn input_name_problem(
    workflow: &str,
    views: &[StageView],
    functions: &[&str],
    definitions: &HashMap<&str, &FunctionDef>,
    top_level: &HashSet<&str>,
) -> Option<(usize, String)> {
    for (index, stage) in views.iter().enumerate() {
        let function = definitions.get(functions[index])?;
        if !function.name.starts_with("__stone_workflow_") {
            continue;
        }
        let listed: Vec<&str> = stage
            .inputs
            .iter()
            .flatten()
            .map(|input| input.stage)
            .collect();
        for input in &listed {
            let typed = views[..index]
                .iter()
                .any(|producer| producer.name == *input && producer.has_output);
            if typed && top_level.contains(input) {
                return Some((index, format!(
                    "workflow `{workflow}` stage `{}` lists `{input}` in inputs=, so inside `{}` the name `{input}` holds the value stage `{input}` returned. The program also defines `{input}` at the top level, which `{}` could then not use. Rename the stage or the top-level `{input}`",
                    stage.name, stage.name, stage.name
                )));
            }
        }
        let mut bound = HashSet::new();
        assigned_names(&function.body, &mut bound);
        let mut read = Vec::new();
        names_read(&function.body, &mut read);
        for name in read {
            if listed.contains(&name) || bound.contains(name) || top_level.contains(name) {
                continue;
            }
            let Some(position) = views.iter().position(|other| other.name == name && other.has_output)
            else {
                continue;
            };
            let why = if position < index {
                format!("add \"{name}\" to its inputs=: a stage reads an earlier stage's value only when it lists that stage")
            } else if position == index {
                "a stage's own last value is `step.previous`".to_string()
            } else {
                format!("stage `{name}` comes later, so its value is not there yet")
            };
            return Some((index, format!(
                "workflow `{workflow}` stage `{}` reads `{name}`, the value of stage `{name}`, but `{name}` is not bound in this stage: {why}",
                stage.name
            )));
        }
    }
    None
}

/// The fields of the stage context (`step`) a stage body can read. Kept in
/// step with `workflow_context_value` by a test in `stone_eval.rs`.
pub(crate) const STAGE_CONTEXT_FIELDS: &[&str] = &[
    "schema", "workflow", "stage", "goal", "control", "stage_index", "stage_count", "phase",
    "attempt", "max_attempts", "max_actions", "checkpoint_policy", "completed_stages",
    "stage_inputs", "stage_input_specs", "stage_outputs", "returned", "previous", "evidence",
    "findings", "probes", "contracts", "decision_fields", "resolved_decision_fields",
    "finding_specs", "outcome", "error",
];

/// In a `workflow` block, `step` is the stage context, whose fields are
/// fixed: `step.locate` is a mistake the source states (the value of stage
/// `locate` is read as `locate`).
fn step_field_problem(
    workflow: &str,
    views: &[StageView],
    functions: &[&str],
    definitions: &HashMap<&str, &FunctionDef>,
) -> Option<(usize, String)> {
    fn in_expr<'a>(expr: &'a Expr, found: &mut Vec<&'a str>) {
        if let Expr::Attribute { value, attr } = expr {
            if matches!(value.as_ref(), Expr::Name(name) if name == "step") {
                found.push(attr.as_str());
            }
        }
        for_each_child(expr, &mut |child, _| in_expr(child, found));
    }
    fn in_statements<'a>(statements: &'a [Stmt], found: &mut Vec<&'a str>) {
        for statement in statements {
            statement_exprs(statement, &mut |expr| in_expr(expr, found));
            match statement {
                Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::With { body, .. } => {
                    in_statements(body, found)
                }
                Stmt::If { then_branch, else_branch, .. } => {
                    in_statements(then_branch, found);
                    in_statements(else_branch, found);
                }
                Stmt::Try { body, handlers } => {
                    in_statements(body, found);
                    for handler in handlers {
                        in_statements(&handler.body, found);
                    }
                }
                _ => {}
            }
        }
    }
    for (index, stage) in views.iter().enumerate() {
        let function = definitions.get(functions[index])?;
        if !function.name.starts_with("__stone_workflow_") {
            continue;
        }
        let mut bound = HashSet::new();
        assigned_names(&function.body, &mut bound);
        if bound.contains("step") {
            continue;
        }
        let mut found = Vec::new();
        in_statements(&function.body, &mut found);
        let Some(field) = found.into_iter().find(|field| !STAGE_CONTEXT_FIELDS.contains(field)) else {
            continue;
        };
        let hint = match views.iter().position(|other| other.name == field) {
            Some(position) if views[position].has_output && position < index => format!(
                " The value stage `{field}` returned is read under the stage's name: list \"{field}\" in this stage's inputs= and write `{field}.<field>`, not `step.{field}`."
            ),
            Some(position) if position < index => format!(
                " Stage `{field}` declares no output=; its recorded findings are `step.stage_outputs[\"{field}\"]` when this stage lists it in inputs=."
            ),
            _ => String::new(),
        };
        return Some((index, format!(
            "workflow `{workflow}` stage `{}` reads `step.{field}`, but the stage context has no field `{field}`.{hint} Its fields are: {}",
            stage.name,
            STAGE_CONTEXT_FIELDS.join(", ")
        )));
    }
    None
}

/// Names read anywhere in `statements`, nested functions included.
fn names_read<'a>(statements: &'a [Stmt], found: &mut Vec<&'a str>) {
    fn in_expr<'a>(expr: &'a Expr, found: &mut Vec<&'a str>) {
        if let Expr::Name(name) = expr {
            if !found.contains(&name.as_str()) {
                found.push(name.as_str());
            }
        }
        for_each_child(expr, &mut |child, _| in_expr(child, found));
    }
    for statement in statements {
        statement_exprs(statement, &mut |expr| in_expr(expr, found));
        match statement {
            Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::With { body, .. } => {
                names_read(body, found)
            }
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                names_read(then_branch, found);
                names_read(else_branch, found);
            }
            Stmt::Try { body, handlers } => {
                names_read(body, found);
                for handler in handlers {
                    names_read(&handler.body, found);
                }
            }
            Stmt::FunctionDef(function) => names_read(&function.body, found),
            _ => {}
        }
    }
}

/// Stages of one workflow that share a top-level dict or list, changed in
/// one stage body and read in another: what flows between them is then
/// invisible to the before-run check. A warning, since a run log kept that
/// way is legitimate.
fn shared_state_warning(
    workflow: &str,
    views: &[StageView],
    functions: &[&str],
    definitions: &HashMap<&str, &FunctionDef>,
    containers: &HashSet<&str>,
) -> Option<String> {
    if containers.is_empty() {
        return None;
    }
    for container in containers {
        let mut readers = Vec::new();
        let mut writers = Vec::new();
        for (index, stage) in views.iter().enumerate() {
            let Some(function) = definitions.get(functions[index]) else {
                continue;
            };
            let mut read = Vec::new();
            names_read(&function.body, &mut read);
            let writes = changes_container(&function.body, container);
            if writes {
                writers.push(stage.name);
            }
            if writes || read.contains(container) {
                readers.push(stage.name);
            }
        }
        if !writers.is_empty() && readers.len() >= 2 {
            return Some(format!(
                "workflow `{workflow}`: stages {} share the top-level `{container}`, and {} {} it. What one stage hands the next is then invisible to the before-run check. Declare output=R on the stage that produces a value and list it in inputs= of the stages that read it",
                readers.iter().map(|name| format!("`{name}`")).collect::<Vec<_>>().join(", "),
                writers.iter().map(|name| format!("`{name}`")).collect::<Vec<_>>().join(", "),
                if writers.len() == 1 { "changes" } else { "change" },
            ));
        }
    }
    None
}

/// Whether `statements` assign an item of `name` (`name[k] = v`) or call one
/// of its changing methods (`name.append(x)`), at any depth.
fn changes_container(statements: &[Stmt], name: &str) -> bool {
    fn subject_is(target: &AssignTarget, name: &str) -> bool {
        match target {
            AssignTarget::Name(target) => target == name,
            AssignTarget::Subscript { value, .. } | AssignTarget::Attribute { value, .. } => {
                subject_is(value, name)
            }
            _ => false,
        }
    }
    fn in_expr(expr: &Expr, name: &str) -> bool {
        if let Expr::MethodCall { receiver, method, .. } = expr {
            let changing = matches!(
                method.as_str(),
                "append" | "extend" | "insert" | "pop" | "remove" | "clear" | "update" | "setdefault"
            );
            if changing && matches!(receiver.as_ref(), Expr::Name(receiver) if receiver == name) {
                return true;
            }
            if changing {
                if let Expr::Subscript { value, .. } = receiver.as_ref() {
                    if matches!(value.as_ref(), Expr::Name(receiver) if receiver == name) {
                        return true;
                    }
                }
            }
        }
        let mut found = false;
        for_each_child(expr, &mut |child, _| found |= in_expr(child, name));
        found
    }
    statements.iter().any(|statement| {
        let target = match statement {
            Stmt::Assign { target, .. } | Stmt::AugAssign { target, .. } => {
                !matches!(target, AssignTarget::Name(_)) && subject_is(target, name)
            }
            _ => false,
        };
        let mut found = false;
        statement_exprs(statement, &mut |expr| found |= in_expr(expr, name));
        target
            || found
            || match statement {
                Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::With { body, .. } => {
                    changes_container(body, name)
                }
                Stmt::If {
                    then_branch,
                    else_branch,
                    ..
                } => changes_container(then_branch, name) || changes_container(else_branch, name),
                Stmt::Try { body, handlers } => {
                    changes_container(body, name)
                        || handlers.iter().any(|handler| changes_container(&handler.body, name))
                }
                Stmt::FunctionDef(function) => changes_container(&function.body, name),
                _ => false,
            }
    })
}

/// A stage whose gate only checks files that an earlier stage's gate already
/// checks. Once that earlier stage is done its file is there, so the later
/// stage's gate already holds when the stage is reached and its body never
/// runs (except after the workflow goes back to it). An earlier stage with
/// `when=` may be skipped and leave the file missing, so it does not count.
fn reused_gate_problem(
    workflow: &str,
    views: &[StageView],
    functions: &[&str],
    definitions: &HashMap<&str, &FunctionDef>,
) -> Option<(usize, String)> {
    let gates: Vec<Option<Vec<&Expr>>> = functions
        .iter()
        .map(|function| {
            let stage = definitions.get(function)?.stage.as_ref()?;
            let mut paths = Vec::new();
            gate_files(&stage.evidence, &mut paths).then_some(paths)
        })
        .collect();
    for (index, gate) in gates.iter().enumerate() {
        let Some(paths) = gate else {
            continue;
        };
        let owners = paths
            .iter()
            .map(|path| {
                (0..index).find(|&earlier| {
                    !views[earlier].has_when
                        && gates[earlier]
                            .as_ref()
                            .is_some_and(|theirs| theirs.contains(path))
                })
            })
            .collect::<Option<Vec<usize>>>();
        let Some(owners) = owners else {
            continue;
        };
        let Some(&owner) = owners.first() else {
            continue;
        };
        let path = gate_path_text(paths[0]);
        return Some((index, format!(
            "workflow `{workflow}` stage `{}` gates on {path}, which stage `{}` already gates on. When `{}` is done the file is there, so the gate of `{}` already holds when it is reached and its body never runs. Give each stage a gate only its own work makes true: a file the stage itself writes (for example \"/testbed/.scratch/{}.done\"), or the command it runs with `return run(...)` and `ensure command_succeeded()`",
            views[index].name,
            views[owner].name,
            views[owner].name,
            views[index].name,
            views[index].name,
        )));
    }
    None
}

/// The paths a gate checks, when the gate is only file checks
/// (`file_nonempty`, `file_valid`, `artifact`, or `all_evidence` of them)
/// and each path is written without calls (literals, names, `+`, f-strings),
/// so the same source text means the same path.
fn gate_files<'a>(evidence: &'a Expr, paths: &mut Vec<&'a Expr>) -> bool {
    let Expr::Call(call) = evidence else {
        return false;
    };
    match call.name.as_str() {
        "all_evidence" => call
            .positional
            .iter()
            .all(|source| gate_files(source, paths)),
        "file_nonempty" | "file_valid" | "artifact" => match call.positional.first() {
            Some(path) if plain_path(path) => {
                paths.push(path);
                true
            }
            _ => false,
        },
        _ => false,
    }
}

fn plain_path(expr: &Expr) -> bool {
    match expr {
        Expr::String(_) | Expr::Name(_) => true,
        Expr::Add { left, right } => plain_path(left) && plain_path(right),
        Expr::FormattedString(parts) => parts.iter().all(|part| match part {
            FormattedStringPart::Literal(_) => true,
            FormattedStringPart::Expr(expr) | FormattedStringPart::Formatted { expr, .. } => {
                plain_path(expr)
            }
        }),
        _ => false,
    }
}

fn gate_path_text(path: &Expr) -> String {
    match path {
        Expr::String(text) => format!("the file \"{text}\""),
        _ => "the same file".to_string(),
    }
}

/// Whether any path through `statements` has a `return` with a value.
fn returns_a_value(statements: &[Stmt]) -> bool {
    statements.iter().any(|statement| match statement {
        Stmt::Return(value) => value.is_some(),
        Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::With { body, .. } => {
            returns_a_value(body)
        }
        Stmt::If {
            then_branch,
            else_branch,
            ..
        } => returns_a_value(then_branch) || returns_a_value(else_branch),
        Stmt::Try { body, handlers } => {
            returns_a_value(body) || handlers.iter().any(|handler| returns_a_value(&handler.body))
        }
        _ => false,
    })
}

/// What a top-level `@stage` function states as literals.
struct DeclaredStage<'a> {
    name: &'a str,
    inputs: Option<Vec<(&'a str, Option<Vec<(&'a str, &'a str)>>)>>,
    findings: Option<Vec<(&'a str, &'a str)>>,
    on_fail: Option<&'a str>,
    has_when: bool,
    has_output: bool,
}

/// Top-level `@stage` functions by function name. A function whose name is
/// also assigned at the top level, or whose stage name is computed, is left
/// out: the source does not say which stage the name holds.
fn declared_stages(statements: &Block) -> HashMap<&str, DeclaredStage<'_>> {
    let mut assigned = HashSet::new();
    assigned_names(statements, &mut assigned);
    let mut stages = HashMap::new();
    for statement in statements.iter() {
        let Stmt::FunctionDef(function) = statement else {
            continue;
        };
        let Some(stage) = &function.stage else {
            continue;
        };
        if assigned.contains(function.name.as_str()) {
            continue;
        }
        let name = match &stage.name {
            None => function.name.as_str(),
            Some(Expr::String(name)) => name.as_str(),
            Some(_) => continue,
        };
        let mut findings = Vec::new();
        let findings = declared_findings(&stage.evidence, &mut findings).then_some(findings);
        stages.insert(
            function.name.as_str(),
            DeclaredStage {
                name,
                inputs: declared_inputs(stage.inputs.as_ref()),
                findings,
                on_fail: match &stage.on_fail {
                    Some(Expr::String(target)) => Some(target.as_str()),
                    _ => None,
                },
                has_when: !matches!(stage.when, None | Some(Expr::None)),
                has_output: !matches!(stage.output, None | Some(Expr::None)),
            },
        );
    }
    stages
}

fn assigned_names<'a>(statements: &'a [Stmt], names: &mut HashSet<&'a str>) {
    for statement in statements {
        match statement {
            Stmt::Assign { target, .. } | Stmt::AugAssign { target, .. } => {
                target_names(target, names)
            }
            Stmt::For { targets, body, .. } => {
                names.extend(targets.iter().map(String::as_str));
                assigned_names(body, names);
            }
            Stmt::While { body, .. } => assigned_names(body, names),
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                assigned_names(then_branch, names);
                assigned_names(else_branch, names);
            }
            Stmt::With { target, body, .. } => {
                names.extend(target.as_deref());
                assigned_names(body, names);
            }
            Stmt::Try { body, handlers } => {
                assigned_names(body, names);
                for handler in handlers {
                    names.extend(handler.name.as_deref());
                    assigned_names(&handler.body, names);
                }
            }
            _ => {}
        }
    }
}

fn target_names<'a>(target: &'a AssignTarget, names: &mut HashSet<&'a str>) {
    match target {
        AssignTarget::Name(name) => {
            names.insert(name);
        }
        AssignTarget::Tuple(targets) => names.extend(targets.iter().map(String::as_str)),
        AssignTarget::Unpack(targets) => {
            for target in targets {
                target_names(target, names);
            }
        }
        AssignTarget::Subscript { .. } | AssignTarget::Attribute { .. } | AssignTarget::Expr(_) => {}
    }
}

/// `inputs=["a", "b"]` or `inputs={"a": {"field": "kind"}}`, when literal.
fn declared_inputs(inputs: Option<&Expr>) -> Option<Vec<(&str, Option<Vec<(&str, &str)>>)>> {
    match inputs {
        None => Some(Vec::new()),
        Some(Expr::List(items)) => items
            .iter()
            .map(|item| match item {
                Expr::String(stage) => Some((stage.as_str(), None)),
                _ => None,
            })
            .collect(),
        Some(Expr::Record(stages)) => stages
            .iter()
            .map(|(stage, fields)| {
                let Expr::Record(fields) = fields else {
                    return None;
                };
                let fields = fields
                    .iter()
                    .map(|(field, kind)| match kind {
                        Expr::String(kind) => Some((field.as_str(), kind.as_str())),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>()?;
                Some((stage.as_str(), Some(fields)))
            })
            .collect(),
        Some(_) => None,
    }
}

/// The findings a gate declares with `decision_recorded(resolved=...)`.
/// Returns false when the gate is not one of the typed evidence calls, or
/// states its findings as something other than literals.
fn declared_findings<'a>(evidence: &'a Expr, findings: &mut Vec<(&'a str, &'a str)>) -> bool {
    let Expr::Call(call) = evidence else {
        return false;
    };
    match call.name.as_str() {
        "all_evidence" => call
            .positional
            .iter()
            .all(|source| declared_findings(source, findings)),
        "file_nonempty" | "artifact" | "file_valid" | "command_succeeded" | "stdout_nonempty" => {
            true
        }
        "decision_recorded" => {
            let Some((_, resolved)) = call.named.iter().find(|(name, _)| name == "resolved")
            else {
                return true;
            };
            match resolved {
                Expr::List(names) => names.iter().all(|name| match name {
                    Expr::String(name) => {
                        findings.push((name, "text"));
                        true
                    }
                    _ => false,
                }),
                Expr::Record(specs) => specs.iter().all(|(name, spec)| match spec {
                    Expr::String(_) => {
                        findings.push((name, "text"));
                        true
                    }
                    Expr::Record(fields) => {
                        match fields.iter().find(|(key, _)| key == "kind") {
                            None => findings.push((name, "text")),
                            Some((_, Expr::String(kind))) => findings.push((name, kind)),
                            Some(_) => return false,
                        }
                        true
                    }
                    _ => false,
                }),
                _ => false,
            }
        }
        _ => false,
    }
}

/// Call `visit` with each top-level `workflow("name", a, b, ...)` whose
/// stages are all declared `@stage` functions: its name, the stages in
/// order, and the function that declares each.
fn for_each_workflow<'a>(
    statements: &'a Block,
    stages: &HashMap<&'a str, DeclaredStage<'a>>,
    visit: &mut dyn FnMut(&str, &[StageView], &[&str]),
) {
    for statement in statements.iter() {
        match statement {
            Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::With { body, .. } => {
                for_each_workflow(body, stages, visit)
            }
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                for_each_workflow(then_branch, stages, visit);
                for_each_workflow(else_branch, stages, visit);
            }
            Stmt::Try { body, handlers } => {
                for_each_workflow(body, stages, visit);
                for handler in handlers {
                    for_each_workflow(&handler.body, stages, visit);
                }
            }
            _ => {}
        }
        let mut on_call = |call: &Call| {
            let Some(Expr::String(name)) = call.positional.first() else {
                return;
            };
            if call.name != "workflow" || !call.named.is_empty() || call.positional.len() < 2 {
                return;
            }
            let mut views = Vec::with_capacity(call.positional.len() - 1);
            let mut functions = Vec::with_capacity(call.positional.len() - 1);
            for argument in &call.positional[1..] {
                let Expr::Name(function) = argument else {
                    return;
                };
                let Some(stage) = stages.get(function.as_str()) else {
                    return;
                };
                functions.push(function.as_str());
                views.push(StageView {
                    name: stage.name,
                    inputs: stage.inputs.as_ref().map(|inputs| {
                        inputs
                            .iter()
                            .map(|(stage, fields)| InputView {
                                stage,
                                fields: fields.clone(),
                            })
                            .collect()
                    }),
                    findings: stage.findings.clone(),
                    on_fail: stage.on_fail,
                    has_when: stage.has_when,
                    has_output: stage.has_output,
                });
            }
            visit(name, &views, &functions);
        };
        statement_exprs(statement, &mut |expr| workflow_calls(expr, &mut on_call));
    }
}

/// A stage whose `validate=` function reads only fields that every
/// `return` of the stage sets to the same literal (`failing=[]`): the check
/// gives the same answer on every attempt, so a retry cannot pass it. Only
/// stages that return `Record(field=...)` calls directly, and checks that use
/// their argument only as `arg.field`, are judged.
fn constant_checked_field_warning(
    function: &FunctionDef,
    definitions: &HashMap<&str, &FunctionDef>,
) -> Option<String> {
    let stage = function.stage.as_ref()?;
    let Some(Expr::Name(handler)) = &stage.validate else {
        return None;
    };
    let check = definitions.get(handler.as_str())?;
    let param = check.params.first()?.name.as_str();
    let mut read: Vec<&str> = Vec::new();
    let mut uses = 0;
    let mut field_uses = 0;
    each_expr(&check.body, &mut |expr| match expr {
        Expr::Name(name) if name == param => uses += 1,
        Expr::Attribute { value, attr } if matches!(&**value, Expr::Name(name) if name == param) => {
            field_uses += 1;
            if !read.contains(&attr.as_str()) {
                read.push(attr.as_str());
            }
        }
        _ => {}
    });
    if read.is_empty() || uses != field_uses {
        return None;
    }
    let mut returns: Vec<&Expr> = Vec::new();
    each_return(&function.body, &mut returns);
    let first = returns.first()?;
    let mut shown = Vec::new();
    for field in &read {
        let constant = named_argument(first, field).filter(|value| literal_text(value).is_some())?;
        if !returns.iter().all(|other| named_argument(other, field) == Some(constant)) {
            return None;
        }
        shown.push(format!("`{field}={}`", literal_text(constant)?));
    }
    let name = match &stage.name {
        Some(Expr::String(name)) => name.as_str(),
        _ => function.name.as_str(),
    };
    let fields = read
        .iter()
        .map(|field| format!("`{param}.{field}`"))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "stage `{name}` always returns {}, and its validate= `{handler}` reads only {fields}, so the check gives the same answer on every attempt and a retry cannot pass it. Compute the value in the stage (for a new test: run it and list the tests that fail), or check something the stage changes",
        shown.join(", ")
    ))
}

/// The `field=` argument of a `Record(...)` call written with names only.
fn named_argument<'a>(expr: &'a Expr, field: &str) -> Option<&'a Expr> {
    match expr {
        Expr::Call(call) if call.positional.is_empty() => {
            call.named.iter().find(|(name, _)| name == field).map(|(_, value)| value)
        }
        _ => None,
    }
}

/// The source text of a literal value (`[]`, `"x"`, `None`), or `None` for
/// anything computed.
fn literal_text(expr: &Expr) -> Option<String> {
    let items = |values: &[Expr]| values.iter().map(literal_text).collect::<Option<Vec<_>>>().map(|items| items.join(", "));
    Some(match expr {
        Expr::None => "None".to_string(),
        Expr::Bool(value) => if *value { "True" } else { "False" }.to_string(),
        Expr::Int(text) => text.clone(),
        Expr::Float(value) => value.to_string(),
        Expr::String(text) => format!("{text:?}"),
        Expr::List(values) => format!("[{}]", items(values)?),
        Expr::Tuple(values) => format!("({})", items(values)?),
        Expr::Record(entries) if entries.is_empty() => "{}".to_string(),
        _ => return None,
    })
}

/// Every expression in `statements`, nested ones included, not looking into
/// nested function bodies.
fn each_expr<'a>(statements: &'a [Stmt], visit: &mut dyn FnMut(&'a Expr)) {
    fn walk<'a>(expr: &'a Expr, visit: &mut dyn FnMut(&'a Expr)) {
        visit(expr);
        for_each_child(expr, &mut |child, _| walk(child, visit));
    }
    for statement in statements {
        statement_exprs(statement, &mut |expr| walk(expr, visit));
        for body in nested_blocks(statement) {
            each_expr(body, visit);
        }
    }
}

/// The value of every `return` in `statements`, not looking into nested
/// function bodies.
fn each_return<'a>(statements: &'a [Stmt], returns: &mut Vec<&'a Expr>) {
    for statement in statements {
        if let Stmt::Return(Some(value)) = statement {
            returns.push(value);
        }
        for body in nested_blocks(statement) {
            each_return(body, returns);
        }
    }
}

/// The statement lists directly inside a statement, except a function body.
fn nested_blocks(statement: &Stmt) -> Vec<&[Stmt]> {
    match statement {
        Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::With { body, .. } => vec![&body[..]],
        Stmt::If { then_branch, else_branch, .. } => vec![&then_branch[..], &else_branch[..]],
        Stmt::Try { body, handlers } => {
            let mut blocks = vec![&body[..]];
            blocks.extend(handlers.iter().map(|handler| &handler.body[..]));
            blocks
        }
        _ => Vec::new(),
    }
}

fn statement_exprs<'a>(statement: &'a Stmt, visit: &mut dyn FnMut(&'a Expr)) {
    match statement {
        Stmt::Assign { value, .. } | Stmt::AugAssign { value, .. } => visit(value),
        Stmt::For { iter, .. } => visit(iter),
        Stmt::While { condition, .. } | Stmt::If { condition, .. } => visit(condition),
        Stmt::With { context, .. } => visit(context),
        Stmt::Raise(Some(value)) | Stmt::Return(Some(value)) | Stmt::Expr(value) => visit(value),
        _ => {}
    }
}

/// Whether any statement, at any depth (function bodies included), calls one
/// of `names`.
fn calls_any(statements: &[Stmt], names: &[&str]) -> bool {
    fn in_expr(expr: &Expr, names: &[&str]) -> bool {
        if matches!(expr, Expr::Call(call) if names.contains(&call.name.as_str())) {
            return true;
        }
        let mut found = false;
        for_each_child(expr, &mut |child, _| found |= in_expr(child, names));
        found
    }
    statements.iter().any(|statement| {
        let mut found = false;
        statement_exprs(statement, &mut |expr| found |= in_expr(expr, names));
        found
            || match statement {
                Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::With { body, .. } => {
                    calls_any(body, names)
                }
                Stmt::If {
                    then_branch,
                    else_branch,
                    ..
                } => calls_any(then_branch, names) || calls_any(else_branch, names),
                Stmt::Try { body, handlers } => {
                    calls_any(body, names)
                        || handlers.iter().any(|handler| calls_any(&handler.body, names))
                }
                Stmt::FunctionDef(function) => calls_any(&function.body, names),
                _ => false,
            }
    })
}

fn workflow_calls<'a>(expr: &'a Expr, visit: &mut dyn FnMut(&'a Call)) {
    if let Expr::Call(call) = expr {
        if call.name == "workflow" {
            visit(call);
        }
    }
    for_each_child(expr, &mut |child, _| workflow_calls(child, visit));
}

fn wiring_error(detail: String) -> ShellError {
    ShellError::Generic(
        GenericError::new_internal("Stone admission error", detail)
            .with_code("stone_admission_error")
            .with_help("Correct the source before evaluating it; no Stone statement was run."),
    )
}

#[cfg(test)]
mod tests {
    use super::warnings;
    use crate::stone_admission::validate_program;
    use crate::stone_ast::lower_source;

    fn stage(name: &str, fields: &str, gate: &str) -> String {
        format!("    stage {name}(goal=\"{name}\"{fields}):\n        ensure {gate}\n\n")
    }

    /// A stage the model works in, so its decision gate can hold.
    fn agent_stage(name: &str, fields: &str, gate: &str) -> String {
        format!("    stage {name}(goal=\"{name}\"{fields}):\n        agent_loop()\n        ensure {gate}\n\n")
    }

    fn rejected(source: &str) -> String {
        let program = lower_source(source).expect("lower");
        // Debug output escapes the quotes in the message.
        format!("{:?}", validate_program(&program, &[]).expect_err(source)).replace("\\\"", "\"")
    }

    const FINDINGS: &str =
        "decision_recorded(resolved={\"target\": {\"kind\": \"path\", \"question\": \"Which file?\"}})";

    #[test]
    fn a_command_gate_without_a_command_needs_a_body_that_returns_one() {
        let block = |body: &str| format!("workflow w:\n    stage check(goal=\"c\"):\n{body}        ensure command_succeeded()\n");
        // The body runs a command but never returns it.
        let error = rejected(&block("        result = run([\"true\"])\n"));
        assert!(
            error.contains("stage `check` has the gate command_succeeded()")
                && error.contains("the body never returns one"),
            "{error}"
        );
        // An agent loop: any command the model ran would open the gate.
        let agent = "def agent_loop(step):\n    return run([\"true\"])\n\n".to_string()
            + &block("        agent_loop()\n");
        let error = rejected(&agent);
        assert!(error.contains("In an agent_loop() stage the gate is checked after every step"), "{error}");
        let error = rejected(
            "@stage(evidence=all_evidence(file_nonempty(\"a\"), command_succeeded()), agent_loop=True, max_actions=2)\ndef check(step):\n    return run([\"true\"])\n",
        );
        assert!(error.contains("stage `check`: command_succeeded() with no command"), "{error}");

        for source in [
            block("        return run([\"true\"])\n"),
            block("        result = run([\"true\"])\n        if result.ok:\n            return result\n"),
            // A named command is checked against what ran, as before.
            "workflow w:\n    stage check(goal=\"c\"):\n        run([\"true\"])\n        ensure command_succeeded([\"true\"])\n".to_string(),
            "@stage(evidence=command_succeeded())\ndef check(step):\n    return run([\"true\"])\n".to_string(),
        ] {
            let program = lower_source(&source).expect("lower");
            validate_program(&program, &[]).unwrap_or_else(|error| panic!("{source}\n{error:?}"));
        }
    }

    #[test]
    fn wiring_mistakes_in_a_workflow_block_are_rejected_before_the_run() {
        let file = "file_nonempty(\"out.txt\")";
        for (stages, expected) in [
            (
                stage("fix", ", inputs=[\"locate\"]", file) + &stage("locate", "", file),
                "stage `fix` input `locate` must name an earlier stage",
            ),
            (
                agent_stage("locate", "", FINDINGS)
                    + &stage("fix", ", inputs={\"locate\": {\"test\": \"command\"}}", file),
                "input `locate.test` is not declared by the producer's resolved decision contract",
            ),
            (
                agent_stage("locate", "", FINDINGS)
                    + &stage("fix", ", inputs={\"locate\": {\"target\": \"command\"}}", file),
                "input `locate.target` expects kind `command`, but the producer declares `path`",
            ),
            (
                stage("fix", "", file) + &stage("verify", ", on_fail=\"repair\"", file),
                "on_fail=\"repair\" must name an earlier stage in the same workflow: no stage is named `repair`; earlier stages: fix",
            ),
            (
                stage("fix", ", on_fail=\"verify\"", file) + &stage("verify", "", file),
                "`verify` comes later; it is the first stage",
            ),
            (
                stage("fix", ", when=cond", file) + &stage("verify", ", on_fail=\"fix\"", file),
                "stage `fix` has when=, so it could be skipped",
            ),
            (
                stage("fix", ", max_returns=2", file),
                "stage `fix` max_returns needs on_fail=",
            ),
            (
                stage("fix", "", file) + &stage("verify", ", on_fail=\"fix\", max_returns=9", file),
                "stage `verify` max_returns must be between 1 and 8",
            ),
        ] {
            // The first statement would fail if anything ran.
            let source = format!(
                "def cond(step):\n    return True\n\ndef agent_loop(step):\n    return {{\"ok\": True}}\n\nfail(\"ran\")\n\nworkflow task:\n{stages}run task\n"
            );
            let detail = rejected(&source);
            assert!(detail.contains("stone_admission_error"), "{detail}");
            assert!(detail.contains(expected), "{expected}: {detail}");
            // It points at a `stage` header as written, not generated code.
            assert!(detail.contains("\"code\":\"stage "), "{detail}");
        }
    }

    #[test]
    fn stage_functions_passed_to_workflow_are_checked_the_same_way() {
        let detail = rejected(
            "@stage(evidence=file_nonempty(\"a.txt\"))\ndef fix(step):\n    return {\"ok\": True}\n\n@stage(evidence=file_nonempty(\"b.txt\"), on_fail=\"repair\")\ndef verify(step):\n    return {\"ok\": True}\n\nreport = workflow_run(workflow(\"task\", fix, verify))\n",
        );
        assert!(detail.contains("on_fail=\"repair\" must name an earlier stage"), "{detail}");
        // The error points at the stage that states the mistake.
        assert!(detail.contains("\"line\":5"), "{detail}");
    }

    #[test]
    fn wiring_the_source_does_not_state_is_left_to_the_run() {
        for source in [
            // Correct wiring, with every new field.
            format!(
                "def cond(step):\n    return True\n\ndef agent_loop(step):\n    return {{\"ok\": True}}\n\nworkflow task:\n{}{}{}run task\n",
                agent_stage("locate", "", FINDINGS),
                stage("fix", ", inputs={\"locate\": {\"target\": \"path\"}}, when=cond", "file_nonempty(\"a.txt\")"),
                stage("verify", ", inputs=[\"locate\"], on_fail=\"locate\", max_returns=3", "file_nonempty(\"b.txt\")"),
            ),
            // Computed inputs, a computed way back, and an evidence function.
            "names = [\"missing\"]\ntarget = \"missing\"\n\ndef gate(step):\n    return workflow_evidence(True, \"ok\", [\"ref\"])\n\n@stage(evidence=gate, inputs=names, on_fail=target)\ndef fix(step):\n    return {\"ok\": True}\n\nplan = workflow(\"task\", fix)\n".to_string(),
            // A stage name that is reassigned is not known to be that stage.
            "@stage(evidence=file_nonempty(\"a.txt\"), on_fail=\"missing\")\ndef fix(step):\n    return {\"ok\": True}\n\nfix = workflow_stage(\"fix\", evidence=file_nonempty(\"a.txt\"), action=lambda step: {\"ok\": True})\nplan = workflow(\"task\", fix)\n".to_string(),
        ] {
            let program = lower_source(&source).expect("lower");
            validate_program(&program, &[]).unwrap_or_else(|error| panic!("{source}: {error:?}"));
        }
    }

    #[test]
    fn a_gate_file_an_earlier_stage_already_gates_on_is_rejected_before_the_run() {
        let detail = rejected(&format!(
            "workflow task:\n{}{}{}run task\n",
            stage("setup", "", "file_nonempty(\"/w/.scratch/setup.txt\")"),
            stage("fix", ", inputs=[\"setup\"]", "file_nonempty(\"/w/.scratch/fix.diff\")"),
            stage("emit_patch", ", inputs=[\"fix\"]", "file_nonempty(\"/w/.scratch/setup.txt\")"),
        ));
        assert!(
            detail.contains("stage `emit_patch` gates on the file \"/w/.scratch/setup.txt\", which stage `setup` already gates on")
                && detail.contains("its body never runs"),
            "{detail}"
        );
        assert!(detail.contains("\"code\":\"stage emit_patch"), "{detail}");

        // The same path written as `DIR + "/kind.txt"`, inside all_evidence.
        let detail = rejected(&format!(
            "DIR = \"/w\"\nworkflow task:\n{}{}run task\n",
            stage("setup", "", "file_nonempty(DIR + \"/kind.txt\")"),
            stage("report", "", "all_evidence(file_nonempty(DIR + \"/kind.txt\"))"),
        ));
        assert!(detail.contains("stage `report` gates on the same file, which stage `setup` already gates on"), "{detail}");

        for source in [
            // An earlier stage with when= may be skipped and leave the file missing.
            format!(
                "def cond(step):\n    return True\n\nworkflow task:\n{}{}run task\n",
                stage("repro", ", when=cond", "file_nonempty(\"r.txt\")"),
                stage("fallback", "", "file_nonempty(\"r.txt\")"),
            ),
            // A gate with a part of its own can still be false.
            format!(
                "workflow task:\n{}{}run task\n",
                stage("setup", "", "file_nonempty(\"a.txt\")"),
                stage("check", "", "all_evidence(file_nonempty(\"a.txt\"), file_nonempty(\"b.txt\"))"),
            ),
            // A path built with a call is not known to be the same path.
            format!(
                "def gate_path():\n    return \"a.txt\"\n\nworkflow task:\n{}{}run task\n",
                stage("one", "", "file_nonempty(gate_path())"),
                stage("two", "", "file_nonempty(gate_path())"),
            ),
        ] {
            let program = lower_source(&source).expect("lower");
            validate_program(&program, &[]).unwrap_or_else(|error| panic!("{source}\n{error:?}"));
        }
    }

    #[test]
    fn input_from_a_conditional_stage_is_a_warning() {
        let source = format!(
            "def cond(step):\n    return True\n\ndef agent_loop(step):\n    return {{\"ok\": True}}\n\nworkflow task:\n{}{}{}run task\n",
            stage("repro", ", when=cond", "file_nonempty(\"repro.txt\")"),
            stage("fix", ", inputs=[\"repro\"]", "file_nonempty(\"fix.txt\")"),
            stage("verify", ", inputs=[\"fix\"]", "file_nonempty(\"verify.txt\")"),
        );
        let program = lower_source(&source).expect("lower");
        validate_program(&program, &[]).expect("admitted");
        let found = warnings(&program.statements);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].contains("stage `fix` takes input from `repro`, which has when="),
            "{found:?}"
        );
    }

    #[test]
    fn a_decision_gate_on_a_plain_code_stage_is_rejected_before_the_run() {
        let detail = rejected(&format!(
            "workflow task:\n{}run task\n",
            stage("locate", "", "decision_recorded(fields=[\"target\"])")
        ));
        assert!(
            detail.contains("stage `locate` has the gate decision_recorded(...), which holds only after the model records a decision in an agent_loop() stage"),
            "{detail}"
        );
        let detail = rejected(
            "@stage(evidence=all_evidence(file_nonempty(\"a\"), decision_recorded(fields=[\"x\"])))\ndef locate(step):\n    x = 1\n\nreport = workflow_run(workflow(\"task\", locate))\n",
        );
        assert!(detail.contains("stage `locate` has the gate decision_recorded(...)"), "{detail}");
        // A body that returns its own decision record, or lets the model act.
        for source in [
            "@stage(evidence=decision_recorded(fields=[\"x\"]))\ndef locate(step):\n    return {\"ok\": True, \"kind\": \"decision_recorded\", \"message\": \"m\", \"findings\": {\"x\": \"y\"}}\n\nreport = workflow_run(workflow(\"task\", locate))\n".to_string(),
            format!(
                "def agent_loop(step):\n    return {{\"ok\": True}}\n\nworkflow task:\n{}run task\n",
                agent_stage("locate", "", "decision_recorded(fields=[\"target\"])")
            ),
        ] {
            let program = lower_source(&source).expect("lower");
            validate_program(&program, &[]).unwrap_or_else(|error| panic!("{source}\n{error:?}"));
        }
    }

    #[test]
    fn a_stage_function_that_returns_nothing_is_rejected_before_the_run() {
        let detail = rejected(
            "@stage(name=\"setup\", evidence=file_nonempty(\"runner.txt\"))\ndef setup(step):\n    write_text(\"runner.txt\", \"pytest\")\n\nreport = workflow_run(workflow(\"task\", setup))\n",
        );
        assert!(
            detail.contains("stage `setup`: a function declared with @stage(...) must return a record with a boolean `ok`")
                && detail.contains("write the workflow as a `workflow name:` block"),
            "{detail}"
        );
        // The same body in a `stage` block needs no return.
        let source = "workflow task:\n    stage setup(goal=\"s\"):\n        write_text(\"runner.txt\", \"pytest\")\n        ensure file_nonempty(\"runner.txt\")\n\nreport = workflow_run(task)\n";
        let program = lower_source(source).expect("lower");
        validate_program(&program, &[]).unwrap_or_else(|error| panic!("{source}\n{error:?}"));
    }

    #[test]
    fn a_workflow_that_is_never_run_is_a_warning() {
        let declared = format!("workflow task:\n{}", stage("fix", "", "file_nonempty(\"fix.txt\")"));
        let program = lower_source(&declared).expect("lower");
        validate_program(&program, &[]).expect("admitted");
        let found = warnings(&program.statements);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].contains("workflow `task` is declared but this program never runs it")
                && found[0].contains("report = workflow_run(task)"),
            "{found:?}"
        );
        // Run directly, through `run`, or from a function.
        for ran in [
            format!("{declared}report = workflow_run(task)\n"),
            format!("{declared}run task\n"),
            format!("{declared}def main(w):\n    return workflow_run(w)\n\nmain(task)\n"),
        ] {
            let program = lower_source(&ran).expect("lower");
            assert_eq!(warnings(&program.statements), Vec::<String>::new(), "{ran}");
        }
    }

    const RECORDS: &str = "class Located(Record):\n    files: list[str]\n\nclass Verdict(Record):\n    problems: list[str]\n\n";

    /// A program with the two record classes, the stages, and the run.
    fn typed(stages: &str) -> String {
        format!("{RECORDS}workflow task:\n{stages}report = workflow_run(task)\n")
    }

    const LOCATE: &str =
        "    stage locate(goal=\"files\", output=Located):\n        return Located(files=[\"a.py\"])\n\n";

    #[test]
    fn stage_output_mistakes_are_rejected_before_the_run() {
        for (stages, expected) in [
            // The body never returns its value.
            (
                "    stage locate(goal=\"files\", output=Located):\n        files = [\"a.py\"]\n\n".to_string(),
                "stage `locate` declares output=Located, but its body never returns a value",
            ),
            // It returns another declared record.
            (
                "    stage locate(goal=\"files\", output=Located):\n        return Verdict(problems=[])\n\n".to_string(),
                "stage `locate` declares output=Located, but its body returns `Verdict(...)`",
            ),
            // A gate that judges a returned command.
            (
                "    stage locate(goal=\"files\", output=Located):\n        return Located(files=[])\n        ensure command_succeeded()\n\n".to_string(),
                "command_succeeded() with no command judges the command the stage body returns, but a stage with output= returns its record",
            ),
            // The value is read without listing the stage in inputs=.
            (
                format!("{LOCATE}    stage fix(goal=\"edit\"):\n        write_text(\"fix.txt\", locate.files[0])\n        ensure file_nonempty(\"fix.txt\")\n\n"),
                "`locate` is the value of stage `locate`, which declares output=. A stage reads it under that name only when it lists the stage in inputs=: add \"locate\" to this stage's inputs=",
            ),
            // A field the record does not have.
            (
                format!("{LOCATE}    stage fix(goal=\"edit\", inputs=[\"locate\"]):\n        write_text(\"fix.txt\", locate.filez[0])\n        ensure file_nonempty(\"fix.txt\")\n\n"),
                "`locate` holds a record of type Located (it is the output of stage `locate`, declared `output=Located`), and record `Located` has no field `filez`; its fields are: files",
            ),
        ] {
            let detail = rejected(&typed(&stages));
            assert!(detail.contains(expected), "{stages}\n{detail}");
        }
        // A stage name that a top-level function also uses.
        let detail = rejected(&format!(
            "def locate():\n    return 1\n\n{}",
            typed(&format!("{LOCATE}    stage fix(goal=\"edit\", inputs=[\"locate\"]):\n        return Located(files=locate.files)\n        ensure file_nonempty(\"x\")\n\n"))
        ));
        assert!(
            detail.contains("The program also defines `locate` at the top level"),
            "{detail}"
        );
        // An agent loop returns no value.
        let source = format!(
            "def agent_loop(step):\n    return {{\"ok\": True}}\n\n{}",
            typed("    stage locate(goal=\"files\", output=Located):\n        agent_loop()\n        ensure file_nonempty(\"x\")\n\n")
        );
        let detail = rejected(&source);
        assert!(detail.contains("an agent_loop() stage returns no value"), "{detail}");
        // A stage block needs a gate: output= or an ensure line.
        let error = lower_source(&typed("    stage locate(goal=\"files\"):\n        x = 1\n\n"))
            .expect_err("no gate");
        assert!(
            format!("{error:?}").contains("either output= naming the record type the body returns"),
            "{error:?}"
        );
    }

    #[test]
    fn a_field_the_stage_context_lacks_is_rejected_before_the_run() {
        // `step.locate` for the value of stage `locate`, and a misspelling.
        for (body, expected) in [
            (
                "        return Verdict(problems=step.locate.files)\n\n",
                "stage `verify` reads `step.locate`, but the stage context has no field `locate`. The value stage `locate` returned is read under the stage's name: list \"locate\" in this stage's inputs= and write `locate.<field>`",
            ),
            (
                "        return Verdict(problems=[] if step.atempt == 1 else [\"x\"])\n\n",
                "stage `verify` reads `step.atempt`, but the stage context has no field `atempt`. Its fields are: schema,",
            ),
        ] {
            let source = typed(&format!(
                "{LOCATE}    stage verify(goal=\"check\", inputs=[\"locate\"], output=Verdict):\n{body}"
            ));
            let message = rejected(&source);
            assert!(message.contains(expected), "{message}");
        }
    }

    #[test]
    fn a_handler_that_cannot_take_its_one_argument_is_rejected_before_the_run() {
        for (header, helper, expected) in [
            (
                "output=Located, validate=check",
                "def check():\n    return []\n\n",
                "stage `locate` validate=check: `check` takes no argument, but validate= calls it with exactly one, the value the stage returned. Write `def check(value):`",
            ),
            (
                "output=Located, when=check",
                "def check(step, extra):\n    return True\n\n",
                "stage `locate` when=check: `check` needs 2 arguments, but when= calls it with exactly one, the stage context `step`. Write `def check(step):`",
            ),
        ] {
            let source = format!(
                "{RECORDS}{helper}workflow task:\n    stage locate(goal=\"files\", {header}):\n        return Located(files=[\"a.py\"])\n\nreport = workflow_run(task)\n"
            );
            let message = rejected(&source);
            assert!(message.contains(expected), "{message}");
        }
        // One parameter, or one required and the rest defaulted, is fine.
        for helper in ["def check(v):\n    return []\n\n", "def check(v, limit=3):\n    return []\n\n"] {
            let source = format!(
                "{RECORDS}{helper}workflow task:\n    stage locate(goal=\"files\", output=Located, validate=check):\n        return Located(files=[\"a.py\"])\n\nreport = workflow_run(task)\n"
            );
            let program = lower_source(&source).expect("lower");
            validate_program(&program, &[]).unwrap_or_else(|error| panic!("{source}\n{error:?}"));
        }
    }

    #[test]
    fn a_typed_hand_off_is_admitted_without_warnings() {
        let source = typed(&format!(
            "{LOCATE}    stage verify(goal=\"check\", inputs=[\"locate\"], output=Verdict, on_fail=\"locate\"):\n        n = 0 if step.previous is None else len(step.previous.problems)\n        return Verdict(problems=[f for f in locate.files if f.endswith(\".txt\")] + [\"x\"] * n)\n\n"
        ));
        let program = lower_source(&source).expect("lower");
        validate_program(&program, &[]).expect("admitted");
        assert_eq!(warnings(&program.statements), Vec::<String>::new());
    }

    #[test]
    fn a_check_of_a_field_the_stage_never_changes_gets_a_warning() {
        let records = "class Repro(Record):\n    path: str\n    failing: list[str]\n\n";
        let program_for = |body: &str, check: &str| {
            format!("{records}def repro_fails(r):\n{check}\nworkflow task:\n    stage repro(goal=\"test\", output=Repro, validate=repro_fails, max_attempts=3):\n        write_text(\"t.py\", \"x\")\n{body}\nreport = workflow_run(task)\n")
        };
        let found_for = |source: String| {
            let program = lower_source(&source).expect("lower");
            validate_program(&program, &[]).unwrap_or_else(|error| panic!("{source}\n{error:?}"));
            warnings(&program.statements)
        };
        let check = "    if len(r.failing) == 0:\n        return [\"the new test did not fail\"]\n    return []\n";
        let found = found_for(program_for("        return Repro(path=\"t.py\", failing=[])\n", check));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with("stage `repro` always returns `failing=[]`, and its validate= `repro_fails` reads only `r.failing`"),
            "{found:?}"
        );
        // The stage computes the field: no warning.
        let computed = "        result = run([\"pytest\", \"t.py\"])\n        return Repro(path=\"t.py\", failing=[] if result.ok else [\"t.py\"])\n";
        assert_eq!(found_for(program_for(computed, check)), Vec::<String>::new());
        // Two returns with different literals: no warning.
        let branches = "        if exists(\"t.py\"):\n            return Repro(path=\"t.py\", failing=[\"t.py\"])\n        return Repro(path=\"t.py\", failing=[])\n";
        assert_eq!(found_for(program_for(branches, check)), Vec::<String>::new());
        // The check also reads a field the stage computes: no warning.
        let both = "    if len(r.failing) == 0 and r.path != \"\":\n        return [\"no failure\"]\n    return []\n";
        let mixed = "        p = read_text(\"name.txt\")\n        return Repro(path=p, failing=[])\n";
        assert_eq!(found_for(program_for(mixed, both)), Vec::<String>::new());
        // The check hands the whole value on: not judged.
        let whole = "    return problems_of(r)\n\ndef problems_of(x):\n    return []\n";
        assert_eq!(found_for(program_for("        return Repro(path=\"t.py\", failing=[])\n", whole)), Vec::<String>::new());
    }

    #[test]
    fn stages_sharing_a_top_level_dict_get_a_warning() {
        let source = format!(
            "state = {{\"files\": []}}\n\nworkflow task:\n    stage a(goal=\"a\"):\n        state[\"files\"] = [\"x\"]\n        write_text(\"a.txt\", \"a\")\n        ensure file_nonempty(\"a.txt\")\n\n    stage b(goal=\"b\", inputs=[\"a\"]):\n        write_text(\"b.txt\", str(len(state[\"files\"])))\n        ensure file_nonempty(\"b.txt\")\n\nrun task\n"
        );
        let program = lower_source(&source).expect("lower");
        validate_program(&program, &[]).expect("admitted");
        let found = warnings(&program.statements);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].contains("stages `a`, `b` share the top-level `state`, and `a` changes it"),
            "{found:?}"
        );
    }
}
