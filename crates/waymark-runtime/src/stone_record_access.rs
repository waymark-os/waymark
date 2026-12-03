//! Pre-run check: `x["field"]` on a value known to be a record.
//!
//! Records (model-defined `class R(Record)` values and the typed records host
//! builtins return) are read with attributes, never subscripts. The evaluator
//! already rejects `x["field"]` on a record, but only when the line runs, which
//! for an agent program can be minutes and many model calls in. This pass
//! finds the cases that are visible in the source and rejects them before any
//! statement runs.
//!
//! A name is known to hold a record only when every assignment to it in its
//! scope is one of:
//!
//! - a record constructor call, `R(...)`;
//! - `model.ask(..., output=R)` (or any `.ask`), where `R` names a record or a
//!   top-level union of records (`Action = Read | Edit`);
//! - a host builtin whose result is a single typed record (`run`, `stat`, ...);
//! - a parameter annotated with a record (`def f(plan: Plan)`);
//! - the first parameter of a function the program hands to the host as a
//!   callback that receives a record (`workflow_stage(evidence=f)` gives `f` a
//!   `StageContext`; `transition_hooks(pre=f)` gives a `TransitionEvent`);
//! - an item of a list of records: `xs[i]`, or the variable of a `for` loop
//!   or comprehension over the list.
//!
//! A value is known to be a list of records of one type when it is the
//! result of a host builtin that returns one (`search` gives `SearchMatch`
//! items, `find` `FindResult`, `ls` `DirEntry`, `ps` `ProcessInfo`), a slice
//! of such a list, `sorted(xs)` or `list(xs)` of one, or a variable whose
//! every assignment in its scope is one of these. A variable is followed
//! through one other variable (`ms = search(...)` then `for m in ms:`).
//!
//! Any other binding of the name (a loop variable, an `except ... as`, an
//! unpacking, another assignment) makes it unknown, so the check never
//! rejects a program whose value could be a dict. Linear in the program.

use std::collections::{HashMap, HashSet};

use nu_protocol::{shell_error::generic::GenericError, ShellError};

use crate::stone_ast::{
    at_statement, locate_in, AssignTarget, Block, ComprehensionClause, Expr, FormattedStringPart,
    Mistakes, Program, Stmt, TypeExpr,
};

/// Host builtins whose result is one typed record, with the record's name.

/// Record types of results only the runtime makes. A program cannot define a
/// record with one of these names, and `isinstance(x, RunResult)` is true
/// only for a result the runtime returned.
pub(crate) const HOST_RECORD_TYPES: &[&str] = &[
    "RunResult", "TestRun", "FileStat", "DirEntry", "ProcessInfo", "SystemInfo", "SearchMatch",
    "FindResult", "Daemon", "WorkflowReport", "StageReport", "StageContext", "TransitionEvent", "Finding",
    "FindingSpec", "Probe", "StageOutput", "Snapshot", "TreeDiff", "Message",
];

/// The fields of host records that one builder makes, so a misspelled field
/// can be caught before the run. Records whose fields vary with how they
/// were made (a command result has extra fields after a failure, a timeout,
/// or a daemon start) are left out.
pub(crate) fn host_record_fields(ty: &str) -> Option<&'static [&'static str]> {
    Some(match ty {
        "TestRun" => &[
            "ok", "runner", "command", "exit_code", "timed_out", "complete", "passed", "failed",
            "skipped", "xfailed", "passed_tests", "failed_tests", "skipped_tests", "not_run_tests",
            "problem", "output", "files", "rests_on", "seq",
        ],
        "FileStat" => &[
            "path", "type", "is_file", "is_dir", "is_symlink", "readonly", "size", "modified_ms",
            "accessed_ms", "created_ms", "rests_on", "seq",
        ],
        _ => return None,
    })
}

pub(crate) fn host_record_result(builtin: &str) -> Option<&'static str> {
    Some(match builtin {
        "run" | "must_run" | "run_wait" | "run_complete" | "run_terminate" | "last_result" => "RunResult",
        "run_tests" => "TestRun",
        "snapshot" | "apply_patch" => "Snapshot",
        "restore" => "TreeDiff",
        "start_daemon" | "daemon_status" | "stop_daemon" => "Daemon",
        "stat" => "FileStat",
        "message" => "Message",
        "sysinfo" | "sys_info" => "SystemInfo",
        "workflow_run" | "workflow_main" => "WorkflowReport",
        _ => return None,
    })
}

/// Host builtins that call a function the program passes by keyword, with a
/// record as its first argument.
fn callback_record(builtin: &str, keyword: &str) -> Option<&'static str> {
    match (builtin, keyword) {
        ("workflow_stage", "evidence" | "action" | "repair") => Some("StageContext"),
        ("transition_hooks", "pre" | "post") => Some("TransitionEvent"),
        _ => None,
    }
}

/// Host builtins whose result is a list of records of one type, with the
/// type's name.
fn host_record_list(builtin: &str) -> Option<&'static str> {
    Some(match builtin {
        "search" => "SearchMatch",
        "find" => "FindResult",
        "ls" | "list_dir" => "DirEntry",
        "ps" | "process_list" => "ProcessInfo",
        _ => return None,
    })
}

#[derive(Clone)]
struct Known {
    ty: String,
    origin: String,
    /// The value is a list whose items are records of type `ty`.
    list: bool,
}

impl Known {
    fn record(ty: impl Into<String>, origin: String) -> Known {
        Known {
            ty: ty.into(),
            origin,
            list: false,
        }
    }

    /// One item of this list.
    fn item(&self, how: &str) -> Option<Known> {
        self.list.then(|| Known::record(self.ty.clone(), format!("{how}, and {}", self.origin)))
    }
}

type Env = HashMap<String, Known>;

struct Types {
    /// Model-defined record names, including those of linked modules.
    records: HashSet<String>,
    /// Top-level aliases that name a union of records.
    unions: HashSet<String>,
}

impl Types {
    fn is_record_type(&self, name: &str) -> bool {
        self.records.contains(name) || self.unions.contains(name)
    }
}

pub(crate) fn check_program(program: &Program) -> Result<(), ShellError> {
    let mut types = Types {
        records: HashSet::new(),
        unions: HashSet::new(),
    };
    collect_records(&program.statements, &mut types.records);
    collect_unions(&program.statements, &mut types);
    check_block(&program.statements, &Env::new(), Env::new(), &types)
        .map_err(|error| locate_in(error, &program.origin))
}

fn collect_records(statements: &[Stmt], records: &mut HashSet<String>) {
    for statement in statements {
        match statement {
            Stmt::RecordDef(record) => {
                records.insert(record.name.clone());
            }
            Stmt::Module(module) => collect_records(&module.body, records),
            _ => {}
        }
    }
}

fn collect_unions(statements: &[Stmt], types: &mut Types) {
    for statement in statements {
        match statement {
            Stmt::Assign {
                target: AssignTarget::Name(name),
                value: value @ Expr::BitOr { .. },
            } => {
                let mut members = Vec::new();
                if union_members(value, &mut members)
                    && members.iter().all(|member| types.records.contains(*member))
                {
                    types.unions.insert(name.clone());
                }
            }
            Stmt::Module(module) => collect_unions(&module.body, types),
            _ => {}
        }
    }
}

fn union_members<'a>(expr: &'a Expr, members: &mut Vec<&'a str>) -> bool {
    match expr {
        Expr::Name(name) => {
            members.push(name);
            true
        }
        Expr::BitOr { left, right } => union_members(left, members) && union_members(right, members),
        _ => false,
    }
}

/// Check one scope: a function body or the top level. `outer` is what the
/// enclosing scopes know; `params` is what this scope's parameters are.
fn check_block(statements: &Block, outer: &Env, params: Env, types: &Types) -> Result<(), ShellError> {
    let mut callbacks = HashMap::new();
    find_callbacks(statements, &mut callbacks);

    // Every binding in this scope: Some(record) or None (unknown). The
    // second pass sees what the first learned, so a variable can be followed
    // through another one (`ms = search(...)`, then `for m in ms:`).
    let mut env = scope_env(statements, outer, &params, &Env::new(), types);
    env = scope_env(statements, outer, &params, &env, types);

    let mut mistakes = Mistakes::default();
    mistakes.keep(check_statements(statements, &env, types));

    for function in nested_functions(statements) {
        let mut function_params = Env::new();
        for (index, param) in function.params.iter().enumerate() {
            if index == 0 {
                if let Some(ty) = callbacks.get(&function.name) {
                    function_params.insert(
                        param.name.clone(),
                        Known::record(
                            *ty,
                            format!("the host passes one to `{}` as its first argument", function.name),
                        ),
                    );
                    continue;
                }
            }
            if let Some(TypeExpr::Named(ty)) = &param.check {
                if types.is_record_type(ty) {
                    function_params.insert(
                        param.name.clone(),
                        Known::record(ty.clone(), format!("its annotation says `{}: {ty}`", param.name)),
                    );
                }
            }
        }
        let mut inner_outer = env.clone();
        for param in &function.params {
            inner_outer.remove(&param.name);
        }
        mistakes.keep(check_block(&function.body, &inner_outer, function_params, types));
    }
    mistakes.finish()
}

/// What this scope's variables are known to hold. `known` is what an
/// earlier pass learned about them.
fn scope_env(statements: &[Stmt], outer: &Env, params: &Env, known: &Env, types: &Types) -> Env {
    let mut bindings: HashMap<String, Vec<Option<Known>>> = HashMap::new();
    collect_bindings(statements, types, known, &mut bindings);

    let mut env = outer.clone();
    for name in bindings.keys() {
        env.remove(name);
    }
    for (name, known) in params {
        if bindings.contains_key(name) {
            continue;
        }
        env.insert(name.clone(), known.clone());
    }
    for (name, sources) in &bindings {
        if let [Some(first), rest @ ..] = sources.as_slice() {
            if rest
                .iter()
                .all(|other| other.as_ref().is_some_and(|other| other.ty == first.ty && other.list == first.list))
            {
                env.insert(name.clone(), first.clone());
            }
        }
    }
    env
}

/// The functions defined in this scope (not inside nested functions), and
/// the module bodies linked at the top level.
fn nested_functions(statements: &[Stmt]) -> Vec<&crate::stone_ast::FunctionDef> {
    let mut found = Vec::new();
    walk_scope(statements, &mut |statement| {
        if let Stmt::FunctionDef(function) = statement {
            found.push(function);
        }
    });
    found
}

/// Visit the statements of one scope, descending into blocks and linked
/// module bodies but not into function bodies.
fn walk_scope<'a>(statements: &'a [Stmt], visit: &mut dyn FnMut(&'a Stmt)) {
    for statement in statements {
        visit(statement);
        match statement {
            Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::With { body, .. } => walk_scope(body, visit),
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                walk_scope(then_branch, visit);
                walk_scope(else_branch, visit);
            }
            Stmt::Try { body, handlers } => {
                walk_scope(body, visit);
                for handler in handlers {
                    walk_scope(&handler.body, visit);
                }
            }
            Stmt::Module(module) => walk_scope(&module.body, visit),
            _ => {}
        }
    }
}

fn find_callbacks(statements: &[Stmt], callbacks: &mut HashMap<String, &'static str>) {
    walk_scope(statements, &mut |statement| {
        for_each_statement_expr(statement, &mut |expr| find_callbacks_in_expr(expr, callbacks));
    });
}

fn find_callbacks_in_expr(expr: &Expr, callbacks: &mut HashMap<String, &'static str>) {
    if let Expr::Call(call) = expr {
        for (keyword, value) in &call.named {
            if let (Some(ty), Expr::Name(function)) = (callback_record(&call.name, keyword), value) {
                callbacks.insert(function.clone(), ty);
            }
        }
    }
    for_each_child(expr, &mut |child, _| find_callbacks_in_expr(child, callbacks));
}

fn collect_bindings(
    statements: &[Stmt],
    types: &Types,
    known: &Env,
    bindings: &mut HashMap<String, Vec<Option<Known>>>,
) {
    walk_scope(statements, &mut |statement| {
        let mut bind = |name: &str, known: Option<Known>| {
            bindings.entry(name.to_string()).or_default().push(known);
        };
        match statement {
            Stmt::Assign {
                target: AssignTarget::Name(name),
                value,
            } => bind(name, record_source(value, known, types)),
            Stmt::Assign { target, .. } | Stmt::AugAssign { target, .. } => {
                for name in target_names(target) {
                    bind(&name, None);
                }
            }
            Stmt::For { targets, iter, .. } => {
                for (name, item) in loop_targets(targets, iter, known, types) {
                    bind(name, item);
                }
            }
            Stmt::With {
                target: Some(name), ..
            } => bind(name, None),
            Stmt::Try { handlers, .. } => {
                for handler in handlers {
                    if let Some(name) = &handler.name {
                        bind(name, None);
                    }
                }
            }
            Stmt::FunctionDef(function) => bind(&function.name, None),
            Stmt::Import { names, .. } => {
                for import in names {
                    bind(&import.local, None);
                }
            }
            _ => {}
        }
    });
}

fn target_names(target: &AssignTarget) -> Vec<String> {
    match target {
        AssignTarget::Name(name) => vec![name.clone()],
        AssignTarget::Tuple(names) => names.clone(),
        AssignTarget::Unpack(targets) => targets.iter().flat_map(target_names).collect(),
        AssignTarget::Subscript { .. } | AssignTarget::Attribute { .. } | AssignTarget::Expr(_) => Vec::new(),
    }
}

/// The record, or list of records, an expression is known to produce, if
/// any. `env` is what the enclosing scopes know about variables.
fn record_source(expr: &Expr, env: &Env, types: &Types) -> Option<Known> {
    match expr {
        Expr::Name(name) => env.get(name).cloned(),
        Expr::Call(call) if types.records.contains(&call.name) => Some(Known::record(
            call.name.clone(),
            format!("it is built by `{}(...)`", call.name),
        )),
        // `sorted(xs)` and `list(xs)` keep the items.
        Expr::Call(call) if matches!(call.name.as_str(), "sorted" | "list") => {
            let known = record_source(call.positional.first()?, env, types)?;
            known.list.then_some(known)
        }
        Expr::Call(call) => {
            if let Some(ty) = host_record_list(&call.name) {
                return Some(Known {
                    ty: ty.to_string(),
                    origin: format!("`{}()` returns a list of {ty} records", call.name),
                    list: true,
                });
            }
            host_record_result(&call.name).map(|ty| Known::record(ty, format!("`{}()` returns one", call.name)))
        }
        Expr::Subscript { value, index } => {
            let known = record_source(value, env, types)?;
            match index.as_ref() {
                Expr::Slice { .. } => known.list.then_some(known),
                Expr::String(_) => None,
                _ => known.item("it is an item of a list"),
            }
        }
        Expr::MethodCall { method, named, .. } if method == "ask" => {
            named.iter().find_map(|(keyword, value)| match (keyword.as_str(), value) {
                ("output", Expr::Name(ty)) if types.is_record_type(ty) => Some(Known::record(
                    ty.clone(),
                    format!("`.ask(output={ty})` returns one"),
                )),
                _ => None,
            })
        }
        _ => None,
    }
}

/// What each variable of `for x in iter` (or `for i, x in enumerate(iter)`)
/// holds: an item when `iter` is a list of records, otherwise unknown.
fn loop_targets<'a>(targets: &'a [String], iter: &Expr, env: &Env, types: &Types) -> Vec<(&'a str, Option<Known>)> {
    let item = |list: &Expr| record_source(list, env, types)?.item("it is an item of a list it loops over");
    match (targets, iter) {
        ([name], _) => vec![(name.as_str(), item(iter))],
        ([index, name], Expr::Call(call)) if call.name == "enumerate" && call.positional.len() == 1 => {
            vec![(index.as_str(), None), (name.as_str(), item(&call.positional[0]))]
        }
        _ => targets.iter().map(|name| (name.as_str(), None)).collect(),
    }
}

fn check_statements(statements: &Block, env: &Env, types: &Types) -> Result<(), ShellError> {
    // Each statement's mistake is kept, and named by its line; one in a
    // statement does not hide those in the next.
    let mut mistakes = Mistakes::default();
    walk_scope_located(statements, &mut |statement, offset| {
        let mut result = Ok(());
        if let Stmt::FunctionDef(function) = statement {
            // Defaults are evaluated in this scope; the body is its own.
            for param in &function.params {
                if let Some(default) = &param.default {
                    if result.is_ok() {
                        result = check_expr(default, env, types);
                    }
                }
            }
        } else {
            if let Some(target) = statement_target(statement) {
                result = check_target(target, env, types);
            }
            for_each_statement_expr(statement, &mut |expr| {
                if result.is_ok() {
                    result = check_expr(expr, env, types);
                }
            });
        }
        mistakes.keep(result.map_err(|error| at_statement(error, offset)));
    });
    mistakes.finish()
}

/// `walk_scope` with each statement's source offset.
fn walk_scope_located<'a>(statements: &'a Block, visit: &mut dyn FnMut(&'a Stmt, Option<u32>)) {
    for (offset, statement) in statements.located() {
        visit(statement, offset);
        match statement {
            Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::With { body, .. } => {
                walk_scope_located(body, visit)
            }
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                walk_scope_located(then_branch, visit);
                walk_scope_located(else_branch, visit);
            }
            Stmt::Try { body, handlers } => {
                walk_scope_located(body, visit);
                for handler in handlers {
                    walk_scope_located(&handler.body, visit);
                }
            }
            Stmt::Module(module) => walk_scope_located(&module.body, visit),
            _ => {}
        }
    }
}

fn statement_target(statement: &Stmt) -> Option<&AssignTarget> {
    match statement {
        Stmt::Assign { target, .. } | Stmt::AugAssign { target, .. } => Some(target),
        _ => None,
    }
}

/// `x["field"] = v` on a known record.
fn check_target(target: &AssignTarget, env: &Env, types: &Types) -> Result<(), ShellError> {
    match target {
        AssignTarget::Subscript { value, index } => {
            if let (AssignTarget::Name(name), Expr::String(field)) = (value.as_ref(), index) {
                if let Some(known) = env.get(name) {
                    return Err(subscript_error(&Expr::Name(name.clone()), field, known));
                }
            }
            check_target(value, env, types)?;
            check_expr(index, env, types)
        }
        AssignTarget::Attribute { value, .. } => check_target(value, env, types),
        AssignTarget::Unpack(targets) => {
            for target in targets {
                check_target(target, env, types)?;
            }
            Ok(())
        }
        AssignTarget::Expr(expr) => check_expr(expr, env, types),
        AssignTarget::Name(_) | AssignTarget::Tuple(_) => Ok(()),
    }
}

fn check_expr(expr: &Expr, env: &Env, types: &Types) -> Result<(), ShellError> {
    match expr {
        Expr::Subscript { value, index } => {
            if let Expr::String(field) = index.as_ref() {
                let known = record_source(value, env, types).filter(|known| !known.list);
                if let Some(known) = known {
                    return Err(subscript_error(value, field, &known));
                }
            }
        }
        Expr::ListComprehension { elt, clauses } | Expr::Generator { elt, clauses } => {
            return check_comprehension(&[elt], clauses, env, types);
        }
        Expr::DictComprehension { key, value, clauses } => {
            return check_comprehension(&[key, value], clauses, env, types);
        }
        _ => {}
    }
    let mut result = Ok(());
    for_each_child(expr, &mut |child, shadowed| {
        if result.is_err() {
            return;
        }
        if shadowed.is_empty() {
            result = check_expr(child, env, types);
        } else {
            let mut inner = env.clone();
            for name in shadowed {
                inner.remove(name);
            }
            result = check_expr(child, &inner, types);
        }
    });
    result
}

/// A comprehension: each clause's variable holds an item when the clause
/// loops over a list of records.
fn check_comprehension(
    results: &[&Expr],
    clauses: &[ComprehensionClause],
    env: &Env,
    types: &Types,
) -> Result<(), ShellError> {
    let mut inner = env.clone();
    for clause in clauses {
        check_expr(&clause.iter, &inner, types)?;
        let targets = loop_targets(&clause.targets, &clause.iter, &inner, types);
        for (name, item) in targets {
            match item {
                Some(item) => inner.insert(name.to_string(), item),
                None => inner.remove(name),
            };
        }
        for filter in &clause.filters {
            check_expr(filter, &inner, types)?;
        }
    }
    for result in results {
        check_expr(result, &inner, types)?;
    }
    Ok(())
}

/// `value` written back, when it is a variable or an item of one.
fn shown_subject(value: &Expr) -> Option<String> {
    match value {
        Expr::Name(name) => Some(name.clone()),
        Expr::Subscript { value, index } => {
            let index = match index.as_ref() {
                Expr::Int(number) => number.to_string(),
                Expr::Neg(inner) => match inner.as_ref() {
                    Expr::Int(number) => format!("-{number}"),
                    _ => return None,
                },
                Expr::Name(name) => name.clone(),
                _ => return None,
            };
            Some(format!("{}[{index}]", shown_subject(value)?))
        }
        _ => None,
    }
}

fn subscript_error(value: &Expr, field: &str, known: &Known) -> ShellError {
    let (shown, subject) = match shown_subject(value) {
        Some(shown) => (shown.clone(), format!("`{shown}`")),
        None => ("value".to_string(), "the call".to_string()),
    };
    ShellError::Generic(
        GenericError::new_internal(
            "Stone admission error",
            format!(
                "`{shown}[{field:?}]`: {subject} holds a record of type {ty} ({origin}); records are read with attributes, not subscripts: write `{shown}.{field}`",
                ty = known.ty,
                origin = known.origin,
            ),
        )
        .with_code("stone_admission_error")
        .with_help("Correct the source before evaluating it; no Stone statement was run."),
    )
}

fn for_each_statement_expr<'a>(statement: &'a Stmt, visit: &mut dyn FnMut(&'a Expr)) {
    match statement {
        Stmt::Assign { value, .. } | Stmt::AugAssign { value, .. } => visit(value),
        Stmt::For { iter, .. } => visit(iter),
        Stmt::While { condition, .. } | Stmt::If { condition, .. } => visit(condition),
        Stmt::With { context, .. } => visit(context),
        Stmt::Raise(Some(value)) | Stmt::Return(Some(value)) | Stmt::Expr(value) => visit(value),
        Stmt::FunctionDef(_)
        | Stmt::Try { .. }
        | Stmt::Raise(None)
        | Stmt::Return(None)
        | Stmt::Break
        | Stmt::Continue
        | Stmt::Pass
        | Stmt::Import { .. }
        | Stmt::Module(_)
        | Stmt::RecordDef(_) => {}
    }
}

/// Call `visit` on each direct subexpression, with the names that are bound
/// inside it (comprehension targets, lambda parameters) and so shadow the
/// enclosing scope's.
pub(crate) fn for_each_child<'a>(expr: &'a Expr, visit: &mut dyn FnMut(&'a Expr, &[String])) {
    const NONE: &[String] = &[];
    match expr {
        Expr::None | Expr::Bool(_) | Expr::Int(_) | Expr::Float(_) | Expr::String(_) | Expr::Name(_) => {}
        Expr::FormattedString(parts) => {
            for part in parts {
                match part {
                    FormattedStringPart::Literal(_) => {}
                    FormattedStringPart::Expr(expr) | FormattedStringPart::Formatted { expr, .. } => visit(expr, NONE),
                }
            }
        }
        Expr::List(values) | Expr::Tuple(values) | Expr::BoolOp { values, .. } => {
            for value in values {
                visit(value, NONE);
            }
        }
        Expr::Record(fields) => {
            for (_, value) in fields {
                visit(value, NONE);
            }
        }
        Expr::ListComprehension { elt, clauses } | Expr::Generator { elt, clauses } => {
            let bound = clause_targets(clauses);
            visit(elt, &bound);
            visit_clauses(clauses, &bound, visit);
        }
        Expr::DictComprehension { key, value, clauses } => {
            let bound = clause_targets(clauses);
            visit(key, &bound);
            visit(value, &bound);
            visit_clauses(clauses, &bound, visit);
        }
        Expr::Subscript { value, index } => {
            visit(value, NONE);
            visit(index, NONE);
        }
        Expr::Attribute { value, .. } | Expr::Not(value) | Expr::Neg(value) | Expr::Invert(value) | Expr::Await(value) => {
            visit(value, NONE)
        }
        Expr::Slice { lower, upper, step } => {
            for part in [lower, upper, step].into_iter().flatten() {
                visit(part, NONE);
            }
        }
        Expr::Compare { left, comparators, .. } => {
            visit(left, NONE);
            for comparator in comparators {
                visit(comparator, NONE);
            }
        }
        Expr::Conditional {
            then_expr,
            condition,
            else_expr,
        } => {
            visit(then_expr, NONE);
            visit(condition, NONE);
            visit(else_expr, NONE);
        }
        Expr::Add { left, right }
        | Expr::Sub { left, right }
        | Expr::Mul { left, right }
        | Expr::Div { left, right }
        | Expr::FloorDiv { left, right }
        | Expr::Mod { left, right }
        | Expr::BitAnd { left, right }
        | Expr::BitOr { left, right }
        | Expr::BitXor { left, right }
        | Expr::LShift { left, right }
        | Expr::RShift { left, right } => {
            visit(left, NONE);
            visit(right, NONE);
        }
        Expr::Lambda { params, body, .. } => visit(body, params),
        Expr::MethodCall {
            receiver,
            positional,
            named,
            ..
        } => {
            visit(receiver, NONE);
            for value in positional {
                visit(value, NONE);
            }
            for (_, value) in named {
                visit(value, NONE);
            }
        }
        Expr::CallValue {
            callee,
            positional,
            named,
        } => {
            visit(callee, NONE);
            for value in positional {
                visit(value, NONE);
            }
            for (_, value) in named {
                visit(value, NONE);
            }
        }
        Expr::Call(call) => {
            for value in &call.positional {
                visit(value, NONE);
            }
            for (_, value) in &call.named {
                visit(value, NONE);
            }
        }
    }
}

fn clause_targets(clauses: &[ComprehensionClause]) -> Vec<String> {
    clauses.iter().flat_map(|clause| clause.targets.iter().cloned()).collect()
}

fn visit_clauses<'a>(clauses: &'a [ComprehensionClause], bound: &[String], visit: &mut dyn FnMut(&'a Expr, &[String])) {
    for clause in clauses {
        visit(&clause.iter, bound);
        for filter in &clause.filters {
            visit(filter, bound);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::stone_admission::validate_program;
    use crate::stone_ast::lower_source;

    fn check(source: &str) -> Result<(), String> {
        let program = lower_source(source).expect("lower");
        validate_program(&program, &[]).map_err(|error| format!("{error:?}"))
    }

    #[test]
    fn subscripting_a_known_record_is_rejected_before_the_run() {
        let rejected = [
            ("r = run([\"true\"])\nemit(r[\"stdout\"])", "write `r.stdout`"),
            ("emit(stat(\".\")[\"size\"])", "write `value.size`"),
            ("class P(Record):\n    a: int = 1\ndef f(p: P):\n    return p[\"a\"]", "annotation says `p: P`"),
            ("class P(Record):\n    a: int = 1\np = P()\np[\"a\"] = 2", "write `p.a`"),
            (
                "from typing import Literal\nclass A(Record):\n    kind: Literal[\"a\"]\nclass B(Record):\n    kind: Literal[\"b\"]\nU = A | B\ndef g(m):\n    x = m.ask(\"q\", output=U)\n    return x[\"kind\"]",
                "record of type U",
            ),
            (
                "def solve():\n    def check(step):\n        return step[\"phase\"] == \"pre\"\n    return workflow_stage(\"s\", evidence=check)",
                "StageContext",
            ),
        ];
        for (source, needle) in rejected {
            let error = check(source).expect_err(source);
            assert!(error.contains("stone_admission_error") && error.contains(needle), "{source}: {error}");
        }
    }

    #[test]
    fn subscripting_an_item_of_a_host_record_list_is_rejected_before_the_run() {
        let rejected = [
            ("for m in search(\".\", \"x\"):\n    emit(m[\"path\"])", "write `m.path`"),
            ("ms = search(\".\", \"x\")\nemit([m[\"path\"] for m in ms])", "SearchMatch"),
            ("ms = search(\".\", \"x\")\nemit(ms[0][\"line\"])", "write `ms[0].line`"),
            ("emit(find(\".\", \"*.py\")[0][\"path\"])", "FindResult"),
            ("fs = find(\".\", \"*.py\")\nfor i, f in enumerate(fs[:3]):\n    emit(f[\"path\"])", "write `f.path`"),
            ("def g():\n    hits = sorted(search(\".\", \"x\"), key=lambda m: m.line)\n    return hits[-1][\"text\"]", "write `hits[-1].text`"),
            ("emit({e[\"name\"]: 1 for e in ls(\".\") if e.is_file})", "DirEntry"),
            ("ms = search(\".\", \"x\")\ndef g():\n    for m in ms:\n        return m[\"path\"]", "write `m.path`"),
        ];
        for (source, needle) in rejected {
            let error = check(source).expect_err(source);
            assert!(error.contains("stone_admission_error") && error.contains(needle), "{source}: {error}");
        }
    }

    #[test]
    fn items_that_may_be_dicts_are_left_alone() {
        let accepted = [
            "ms = search(\".\", \"x\")\nemit([m.path for m in ms])",
            "ms = search(\".\", \"x\")\nms = [{\"path\": 1}]\nemit(ms[0][\"path\"])",
            "for m in search(\".\", \"x\"):\n    emit(m.path)\nm = {\"path\": 1}\nemit(m[\"path\"])",
            "rows = [{\"path\": 1}]\nemit([m[\"path\"] for m in rows])",
            "ms = search(\".\", \"x\")\nemit([m[\"path\"] for m in [{\"path\": 1}]])",
            "for k, v in search(\".\", \"x\"):\n    emit(v[\"path\"])",
        ];
        for source in accepted {
            check(source).unwrap_or_else(|error| panic!("{source}: {error}"));
        }
    }

    #[test]
    fn values_that_may_be_dicts_are_left_alone() {
        let accepted = [
            "r = {\"stdout\": 1}\nemit(r[\"stdout\"])",
            "r = run([\"true\"])\nr = {\"stdout\": 2}\nemit(r[\"stdout\"])",
            "class P(Record):\n    a: int = 1\np = P()\nrows = [{\"a\": 3}]\nemit([p[\"a\"] for p in rows])",
            "def f(step):\n    return step[\"phase\"]\nemit(f({\"phase\": 1}))",
            "r = run([\"true\"])\ndef f(r):\n    return r[\"x\"]\nemit(f({\"x\": 1}))",
        ];
        for source in accepted {
            check(source).unwrap_or_else(|error| panic!("{source}: {error}"));
        }
    }
}
