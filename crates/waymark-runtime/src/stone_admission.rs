// SPDX-License-Identifier: MIT OR Apache-2.0

use std::collections::HashSet;

use nu_protocol::{shell_error::generic::GenericError, ShellError};

use crate::stone_ast::{
    at_statement, locate_in, Mistakes, AssignTarget, Block, ComprehensionClause, ExceptHandler, Expr,
    FormattedStringPart, Program, Stmt,
};
use crate::stone_correction::expected_keywords;
use crate::stone_errors::{
    builtin_error_type_list, host_only_error_message, is_builtin_error_type,
    is_host_only_error_type, rejected_error_type_message,
};
use crate::stone_eval::stone_builtin_names;

#[derive(Clone)]
struct AdmissionNames {
    callable: HashSet<String>,
    schema_shadow: HashSet<String>,
    async_context: bool,
}

pub(crate) fn validate_program(
    program: &Program,
    session_bound_names: &[String],
) -> Result<(), ShellError> {
    let mut program_bindings = HashSet::new();
    collect_statement_bindings(&program.statements, &mut program_bindings);
    if let Some(name) = ["true", "false", "null"]
        .into_iter()
        .find(|name| program_bindings.contains(*name))
    {
        let python = match name {
            "true" => "True",
            "false" => "False",
            _ => "None",
        };
        return Err(admission_error(format!(
            "`{name}` is reserved: it reads as {python}, the way JSON spells it, so it cannot name a variable, parameter, function, or import. Choose another name"
        )));
    }
    validate_top_level(&program.statements, None)
        .map_err(|err| locate_in(err, &program.origin))?;
    let mut bound_names = session_bound_names.iter().cloned().collect::<HashSet<_>>();
    bound_names.extend(program_bindings);

    let mut callable = stone_builtin_names()
        .iter()
        .map(|name| (*name).to_string())
        .collect::<HashSet<_>>();
    callable.extend(["get", "items", "keys", "values", "isinstance"].map(str::to_string));
    callable.extend(
        crate::stone_errors::BUILTIN_ERROR_TYPES
            .iter()
            .map(|(name, _)| (*name).to_string()),
    );
    callable.extend(bound_names.iter().cloned());
    let names = AdmissionNames {
        callable,
        schema_shadow: bound_names,
        async_context: false,
    };

    // Every check runs, and all their mistakes are reported together, one
    // per statement: a writer corrects them in one round.
    let mut mistakes = Mistakes::default();
    mistakes.keep(
        validate_statements(&program.statements, &names)
            .map_err(|err| locate_in(err, &program.origin)),
    );
    mistakes.keep(crate::stone_record_access::check_program(program));
    mistakes.keep(crate::stone_typecheck::check_program(program, session_bound_names));
    mistakes.keep(crate::stone_workflow_check::check_program(program));
    mistakes.in_source_order().finish()
}

fn validate_statements(statements: &Block, names: &AdmissionNames) -> Result<(), ShellError> {
    let mut mistakes = Mistakes::default();
    for (offset, statement) in statements.located() {
        mistakes.keep(validate_statement(statement, names).map_err(|err| at_statement(err, offset)));
    }
    mistakes.finish()
}

fn validate_statement(statement: &Stmt, names: &AdmissionNames) -> Result<(), ShellError> {
    {
        match statement {
            Stmt::Assign { value, .. } | Stmt::AugAssign { value, .. } => {
                validate_expr(value, names)?;
            }
            Stmt::For { iter, body, .. } => {
                validate_expr(iter, names)?;
                validate_statements(body, names)?;
            }
            Stmt::While { condition, body } => {
                validate_expr(condition, names)?;
                validate_statements(body, names)?;
            }
            Stmt::If {
                condition,
                then_branch,
                else_branch,
            } => {
                validate_expr(condition, names)?;
                validate_statements(then_branch, names)?;
                validate_statements(else_branch, names)?;
            }
            Stmt::With {
                is_async,
                context,
                body,
                ..
            } => {
                if *is_async && !names.async_context {
                    return Err(admission_error("async with is only valid inside async def"));
                }
                validate_expr(context, names)?;
                validate_statements(body, names)?;
            }
            Stmt::Try { body, handlers } => {
                validate_statements(body, names)?;
                for handler in handlers {
                    validate_handler(handler, names)?;
                    validate_statements(&handler.body, names)?;
                }
            }
            Stmt::FunctionDef(function) => {
                if let Some(base) = &function.error_base {
                    if is_host_only_error_type(base) {
                        return Err(admission_error(format!(
                            "`class {}({base})`: {}",
                            function.name,
                            host_only_error_message(base)
                        )));
                    }
                    validate_error_type_name(
                        base,
                        names,
                        &format!("class {}({base})", function.name),
                    )?;
                }
                if let Some(stage) = &function.stage {
                    validate_expr(&stage.evidence, names)?;
                    for handler in [&stage.repair, &stage.when, &stage.validate, &stage.output].into_iter().flatten() {
                        validate_expr(handler, names)?;
                    }
                    if let Some(max_attempts) = &stage.max_attempts {
                        validate_expr(max_attempts, names)?;
                    }
                }
                for parameter in &function.params {
                    if let Some(default) = &parameter.default {
                        validate_expr(default, names)?;
                    }
                }
                let mut function_names = names.clone();
                function_names.async_context = function.is_async;
                validate_statements(&function.body, &function_names)
                    .map_err(|err| locate_in(err, &function.origin))?;
            }
            Stmt::Raise(Some(Expr::Name(name)))
                if is_host_only_error_type(name) && !names.schema_shadow.contains(name) =>
            {
                return Err(admission_error(format!(
                    "`raise {name}`: {}",
                    host_only_error_message(name)
                )));
            }
            Stmt::Raise(Some(value)) | Stmt::Return(Some(value)) | Stmt::Expr(value) => {
                validate_expr(value, names)?;
            }
            Stmt::Import { .. } => {}
            Stmt::RecordDef(record) => validate_record_name(&record.name)?,
            Stmt::Module(module) => validate_statements(&module.body, names)
                .map_err(|err| locate_in(err, &module.origin))?,
            Stmt::Raise(None) | Stmt::Return(None) | Stmt::Break | Stmt::Continue | Stmt::Pass => {}
        }
    }
    Ok(())
}

/// Names a program or module may not define at its top level: they would
/// change what a builtin call means, for the rest of the run and inside code
/// that never mentions the new definition (a `predicate()`, the loop engine).
/// Names a writer expects from the shell but that Stone leaves free for
/// the program's own functions. Calling one without defining it gets a
/// pointer to the builtin, not a spelling guess.
fn unbound_common_name(name: &str) -> Option<&'static str> {
    match name {
        "head" => Some(
            "For the first items of a list use `first(values, n)` or `values[:n]`; for the start of a text use `text[:n]`. Or define your own `def head(...)`.",
        ),
        "tail" => Some(
            "For the last items of a list use `last(values, n)` or `values[-n:]`; for the end of a text use `text[-n:]`. Or define your own `def tail(...)`.",
        ),
        "model_infer" => Some(
            "It was retired: use `model.ask(prompt, output=Type)` with a record class (`class Action(Record):` with typed fields). It checks each answer against the type and asks again with the problems named; add validate= for a rule that depends on the current state.",
        ),
        _ => None,
    }
}

fn is_reserved_builtin_name(name: &str) -> bool {
    stone_builtin_names().contains(&name)
        || matches!(
            name,
            "get" | "items" | "keys" | "values" | "isinstance" | "bool" | "dict" | "model"
        )
        || is_builtin_error_type(name)
}

/// Top-level definitions (`def`, `class`, imports) bind each name once, for
/// the whole run: not a builtin's name, not twice, and not inside a
/// top-level `if`, loop, `with`, or `try`. So every call means one thing,
/// and it can be resolved before the program runs. A function's own nested
/// `def` is a local, like any other variable, and is not checked here.
fn validate_top_level(statements: &Block, module: Option<&str>) -> Result<(), ShellError> {
    let mut defined = HashSet::new();
    for (offset, statement) in statements.located() {
        let at = |err| at_statement(err, offset);
        let (keyword, name) = match statement {
            Stmt::FunctionDef(function) if function.error_base.is_some() => ("class", &function.name),
            Stmt::FunctionDef(function) => ("def", &function.name),
            Stmt::RecordDef(record) => ("class", &record.name),
            Stmt::Import { names, .. } => {
                for import in names {
                    if is_reserved_builtin_name(&import.local) {
                        return Err(at(admission_error(format!(
                            "`import ... {local}` binds `{local}`, which is a builtin; importing it would change what `{local}(...)` means for the whole program. Import it under another name (`from lib import {name} as {name}_fn`)",
                            local = import.local,
                            name = import.name,
                        ))));
                    }
                }
                continue;
            }
            Stmt::Module(init) => {
                validate_top_level(&init.body, Some(&init.name))
                    .map_err(|err| locate_in(err, &init.origin))?;
                continue;
            }
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                reject_nested_definitions(then_branch, "an `if` statement").map_err(at)?;
                reject_nested_definitions(else_branch, "an `if` statement").map_err(at)?;
                continue;
            }
            Stmt::For { body, .. } => {
                reject_nested_definitions(body, "a `for` loop").map_err(at)?;
                continue;
            }
            Stmt::While { body, .. } => {
                reject_nested_definitions(body, "a `while` loop").map_err(at)?;
                continue;
            }
            Stmt::With { body, .. } => {
                reject_nested_definitions(body, "a `with` statement").map_err(at)?;
                continue;
            }
            Stmt::Try { body, handlers } => {
                reject_nested_definitions(body, "a `try` statement").map_err(at)?;
                for handler in handlers {
                    reject_nested_definitions(&handler.body, "a `try` statement").map_err(at)?;
                }
                continue;
            }
            _ => continue,
        };
        // A linked module's names are qualified (`lib.helper`).
        let plain = match module {
            Some(module) => name
                .strip_prefix(module)
                .and_then(|rest| rest.strip_prefix('.'))
                .unwrap_or(name),
            None => name.as_str(),
        };
        let place = match module {
            Some(module) => format!(" in module `{module}`"),
            None => String::new(),
        };
        // Records have their own message (validate_record_name).
        if keyword == "def" && is_reserved_builtin_name(plain) {
            return Err(at(admission_error(format!(
                "`def {plain}(...)`{place}: `{plain}` is a builtin, and a program cannot redefine builtins: the new definition would change what every `{plain}(...)` means, including calls in code that never mentions it. Give the function its own name"
            ))));
        }
        if !defined.insert(plain.to_string()) {
            return Err(at(admission_error(format!(
                "`{keyword} {plain}` is defined twice{place}. A top-level name has one definition for the whole run, so a call means the same thing before and after it. Keep one definition, or give the other a different name"
            ))));
        }
    }
    Ok(())
}

/// `def` and `class` belong at the top level, unconditionally.
fn reject_nested_definitions(statements: &Block, container: &str) -> Result<(), ShellError> {
    for (offset, statement) in statements.located() {
        let at = |err| at_statement(err, offset);
        let nested: &[&Block] = match statement {
            Stmt::FunctionDef(function) => {
                let keyword = if function.error_base.is_some() { "class" } else { "def" };
                return Err(at(admission_error(format!(
                    "`{keyword} {}` is inside {container} at the top level. Define functions and classes at the top level, unconditionally, so a name means one thing for the whole run. Put the condition inside the function, or define two functions with different names and choose between them",
                    function.name
                ))));
            }
            Stmt::RecordDef(record) => {
                return Err(at(admission_error(format!(
                    "`class {}` is inside {container} at the top level. Define classes at the top level, unconditionally",
                    record.name
                ))));
            }
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => &[then_branch, else_branch],
            Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::With { body, .. } => &[body],
            Stmt::Try { body, handlers } => {
                reject_nested_definitions(body, container).map_err(at)?;
                for handler in handlers {
                    reject_nested_definitions(&handler.body, container).map_err(at)?;
                }
                continue;
            }
            _ => continue,
        };
        for block in nested {
            reject_nested_definitions(block, container).map_err(at)?;
        }
    }
    Ok(())
}

/// A record cannot take the name of a builtin or an error type: the name
/// would mean two things.
fn validate_record_name(name: &str) -> Result<(), ShellError> {
    if is_builtin_error_type(name) || rejected_error_type_message(name).is_some() {
        return Err(admission_error(format!(
            "`class {name}(Record)`: `{name}` is an error type name; choose another record name"
        )));
    }
    if stone_builtin_names().contains(&name) || name == "model" {
        return Err(admission_error(format!(
            "`class {name}(Record)`: `{name}` is a builtin name; choose another record name"
        )));
    }
    if crate::stone_record_access::HOST_RECORD_TYPES.contains(&name) {
        return Err(admission_error(format!(
            "`class {name}(Record)`: `{name}` is the type of a result only the runtime returns (run(), run_tests(), stat(), ...); choose another record name"
        )));
    }
    Ok(())
}

/// Handler rules checked before anything runs: every handler type must exist,
/// and a handler for `Exception` or `ToolError` may not be only `pass`, since
/// that discards failed commands, missing files, and failed model calls
/// without a trace. Narrow handlers such as `except KeyError: pass` stay legal.
fn validate_handler(handler: &ExceptHandler, names: &AdmissionNames) -> Result<(), ShellError> {
    let shown = if handler.types.len() == 1 {
        handler.types[0].clone()
    } else {
        format!("({})", handler.types.join(", "))
    };
    for handler_type in &handler.types {
        validate_error_type_name(handler_type, names, &format!("except {shown}"))?;
    }
    let broad = handler
        .types
        .iter()
        .find(|handler_type| matches!(handler_type.as_str(), "Exception" | "ToolError"));
    if let (Some(broad), [Stmt::Pass]) = (broad, handler.body.as_slice()) {
        let binding = handler.name.as_deref().unwrap_or("error");
        return Err(admission_error(format!(
            "`except {shown}: pass` discards every {broad} without a trace, including failed commands, missing files, and failed model calls. Bind the error and use it (`except {shown} as {binding}:` then record {binding}.message, return a fallback, or `raise`), or catch only the error you expect, such as `except FileNotFoundError:`"
        )));
    }
    Ok(())
}

fn validate_error_type_name(
    name: &str,
    names: &AdmissionNames,
    context: &str,
) -> Result<(), ShellError> {
    if is_builtin_error_type(name) {
        return Ok(());
    }
    if let Some(message) = rejected_error_type_message(name) {
        return Err(admission_error(format!("`{context}`: {message}")));
    }
    if names.schema_shadow.contains(name) {
        // A class defined in this program or the session; the runtime checks
        // that it really is an error class when it is defined.
        return Ok(());
    }
    Err(admission_error(format!(
        "`{context}`: unknown error type `{name}`. Builtin error types: {}. Define a new one with `class {name}(Exception):` and optional typed fields",
        builtin_error_type_list()
    )))
}

fn validate_expr(expr: &Expr, names: &AdmissionNames) -> Result<(), ShellError> {
    match expr {
        Expr::None
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Name(_) => {}
        Expr::FormattedString(parts) => {
            for part in parts {
                match part {
                    FormattedStringPart::Literal(_) => {}
                    FormattedStringPart::Expr(expr)
                    | FormattedStringPart::Formatted { expr, .. } => {
                        validate_expr(expr, names)?;
                    }
                }
            }
        }
        Expr::List(values) | Expr::Tuple(values) => {
            validate_exprs(values, names)?;
        }
        Expr::ListComprehension { elt, clauses } => {
            validate_expr(elt, names)?;
            validate_clauses(clauses, names)?;
        }
        Expr::Record(fields) => {
            for (_, value) in fields {
                validate_expr(value, names)?;
            }
        }
        Expr::DictComprehension {
            key,
            value,
            clauses,
        } => {
            validate_expr(key, names)?;
            validate_expr(value, names)?;
            validate_clauses(clauses, names)?;
        }
        Expr::Subscript { value, index } => {
            validate_expr(value, names)?;
            validate_expr(index, names)?;
        }
        Expr::Attribute { value, .. } => {
            validate_expr(value, names)?;
        }
        Expr::Slice { lower, upper, step } => {
            for part in [lower, upper, step].into_iter().flatten() {
                validate_expr(part, names)?;
            }
        }
        Expr::Compare {
            left, comparators, ..
        } => {
            validate_expr(left, names)?;
            validate_exprs(comparators, names)?;
        }
        Expr::BoolOp { values, .. } => {
            validate_exprs(values, names)?;
        }
        Expr::Conditional {
            then_expr,
            condition,
            else_expr,
        } => {
            validate_expr(then_expr, names)?;
            validate_expr(condition, names)?;
            validate_expr(else_expr, names)?;
        }
        Expr::Not(value) | Expr::Neg(value) | Expr::Invert(value) => {
            validate_expr(value, names)?;
        }
        Expr::Await(value) => {
            if !names.async_context {
                return Err(admission_error("await is only valid inside async def"));
            }
            let supported = match value.as_ref() {
                Expr::Name(_) => true,
                Expr::MethodCall { method, .. } => {
                    matches!(method.as_str(), "wait" | "wait_any" | "wait_all" | "accept")
                }
                Expr::Call(call) => matches!(
                    call.name.as_str(),
                    "run"
                        | "attempt_wait"
                        | "attempt_join"
                        | "attempt_wait_any"
                        | "attempt_wait_all"
                        | "attempt_accept"
                ),
                _ => false,
            };
            if !supported {
                return Err(admission_error(
                    "await currently supports run(), an attempt handle, child.wait(), scope.wait_any(), scope.wait_all(), root.accept(), and their functional attempt_* forms",
                ));
            }
            validate_expr(value, names)?;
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
            validate_expr(left, names)?;
            validate_expr(right, names)?;
        }
        Expr::Generator { elt, clauses } => {
            validate_expr(elt, names)?;
            validate_clauses(clauses, names)?;
        }
        Expr::Lambda { body, .. } => {
            validate_expr(body, names)?;
        }
        Expr::MethodCall {
            receiver,
            positional,
            named,
            ..
        } => {
            validate_expr(receiver, names)?;
            validate_exprs(positional, names)?;
            for (_, value) in named {
                validate_expr(value, names)?;
            }
        }
        Expr::CallValue {
            callee,
            positional,
            named,
        } => {
            validate_expr(callee, names)?;
            validate_exprs(positional, names)?;
            for (_, value) in named {
                validate_expr(value, names)?;
            }
        }
        Expr::Call(call) => {
            // `hasattr` and `getattr` are rejected by the type check, which
            // can say what the probed value's fields are.
            if !names.callable.contains(&call.name)
                && !matches!(call.name.as_str(), "hasattr" | "getattr")
            {
                if let Some(instead) = unbound_common_name(&call.name) {
                    return Err(admission_error(format!(
                        "`{}` is not a builtin, and this program does not define it. {instead}",
                        call.name
                    )));
                }
                return Err(admission_error(format!(
                    "unknown Stone function `{}`; use help() for available Stone functions",
                    call.name
                )));
            }
            if is_host_only_error_type(&call.name) && !names.schema_shadow.contains(&call.name) {
                return Err(admission_error(format!(
                    "`{}(...)`: {}",
                    call.name,
                    host_only_error_message(&call.name)
                )));
            }
            if !names.schema_shadow.contains(&call.name) {
                if let Some(expected) = expected_keywords(&call.name) {
                    if let Some((received, _)) = call
                        .named
                        .iter()
                        .find(|(name, _)| !expected.contains(&name.as_str()))
                    {
                        let mut message = format!(
                            "unexpected {} keyword argument `{received}`; it accepts {}",
                            call.name,
                            expected.join(", ")
                        );
                        if call.name == "model_call"
                            && matches!(
                                received.as_str(),
                                "schema" | "json_schema" | "output" | "output_schema" | "response_model" | "inputs" | "system"
                            )
                        {
                            message.push_str(
                                ". For a typed answer, use `model.ask(prompt, output=Type)` with a record class (`class Edit(Record):` with typed fields) instead of a JSON schema; it also takes inputs= and system=",
                            );
                        }
                        return Err(admission_error(message));
                    }
                }
            }
            validate_exprs(&call.positional, names)?;
            for (_, value) in &call.named {
                validate_expr(value, names)?;
            }
        }
    }
    Ok(())
}

fn validate_exprs(exprs: &[Expr], names: &AdmissionNames) -> Result<(), ShellError> {
    for expr in exprs {
        validate_expr(expr, names)?;
    }
    Ok(())
}

fn validate_clauses(
    clauses: &[ComprehensionClause],
    names: &AdmissionNames,
) -> Result<(), ShellError> {
    for clause in clauses {
        validate_expr(&clause.iter, names)?;
        validate_exprs(&clause.filters, names)?;
    }
    Ok(())
}

fn collect_statement_bindings(statements: &[Stmt], names: &mut HashSet<String>) {
    for statement in statements {
        match statement {
            Stmt::Assign { target, value } | Stmt::AugAssign { target, value, .. } => {
                collect_assign_target(target, names);
                collect_expr_bindings(value, names);
            }
            Stmt::For {
                targets,
                iter,
                body,
            } => {
                names.extend(targets.iter().cloned());
                collect_expr_bindings(iter, names);
                collect_statement_bindings(body, names);
            }
            Stmt::While { condition, body } => {
                collect_expr_bindings(condition, names);
                collect_statement_bindings(body, names);
            }
            Stmt::If {
                condition,
                then_branch,
                else_branch,
            } => {
                collect_expr_bindings(condition, names);
                collect_statement_bindings(then_branch, names);
                collect_statement_bindings(else_branch, names);
            }
            Stmt::With {
                target,
                context,
                body,
                ..
            } => {
                if let Some(target) = target {
                    names.insert(target.clone());
                }
                collect_expr_bindings(context, names);
                collect_statement_bindings(body, names);
            }
            Stmt::Try { body, handlers } => {
                collect_statement_bindings(body, names);
                for handler in handlers {
                    if let Some(name) = &handler.name {
                        names.insert(name.clone());
                    }
                    collect_statement_bindings(&handler.body, names);
                }
            }
            Stmt::FunctionDef(function) => {
                names.insert(function.name.clone());
                if let Some(stage) = &function.stage {
                    collect_expr_bindings(&stage.evidence, names);
                    for handler in [&stage.repair, &stage.when, &stage.validate, &stage.output].into_iter().flatten() {
                        collect_expr_bindings(handler, names);
                    }
                    if let Some(max_attempts) = &stage.max_attempts {
                        collect_expr_bindings(max_attempts, names);
                    }
                }
                names.extend(
                    function
                        .params
                        .iter()
                        .map(|parameter| parameter.name.clone()),
                );
                for parameter in &function.params {
                    if let Some(default) = &parameter.default {
                        collect_expr_bindings(default, names);
                    }
                }
                collect_statement_bindings(&function.body, names);
            }
            Stmt::Raise(Some(value)) | Stmt::Return(Some(value)) | Stmt::Expr(value) => {
                collect_expr_bindings(value, names);
            }
            Stmt::Import {
                names: imported, ..
            } => {
                names.extend(imported.iter().map(|import| import.local.clone()));
            }
            Stmt::Module(module) => collect_statement_bindings(&module.body, names),
            Stmt::RecordDef(record) => {
                names.insert(record.name.clone());
            }
            Stmt::Raise(None) | Stmt::Return(None) | Stmt::Break | Stmt::Continue | Stmt::Pass => {}
        }
    }
}

fn collect_assign_target(target: &AssignTarget, names: &mut HashSet<String>) {
    match target {
        AssignTarget::Name(name) => {
            names.insert(name.clone());
        }
        AssignTarget::Tuple(items) => {
            names.extend(items.iter().cloned());
        }
        AssignTarget::Unpack(targets) => {
            for target in targets {
                collect_assign_target(target, names);
            }
        }
        AssignTarget::Subscript { value, index } => {
            collect_assign_target(value, names);
            collect_expr_bindings(index, names);
        }
        AssignTarget::Attribute { value, .. } => collect_assign_target(value, names),
        AssignTarget::Expr(expr) => collect_expr_bindings(expr, names),
    }
}

fn collect_expr_bindings(expr: &Expr, names: &mut HashSet<String>) {
    match expr {
        Expr::None
        | Expr::Bool(_)
        | Expr::Int(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::Name(_) => {}
        Expr::FormattedString(parts) => {
            for part in parts {
                match part {
                    FormattedStringPart::Literal(_) => {}
                    FormattedStringPart::Expr(expr)
                    | FormattedStringPart::Formatted { expr, .. } => {
                        collect_expr_bindings(expr, names);
                    }
                }
            }
        }
        Expr::List(values) | Expr::Tuple(values) => {
            for value in values {
                collect_expr_bindings(value, names);
            }
        }
        Expr::ListComprehension { elt, clauses } | Expr::Generator { elt, clauses } => {
            collect_expr_bindings(elt, names);
            collect_clause_bindings(clauses, names);
        }
        Expr::Record(fields) => {
            for (_, value) in fields {
                collect_expr_bindings(value, names);
            }
        }
        Expr::DictComprehension {
            key,
            value,
            clauses,
        } => {
            collect_expr_bindings(key, names);
            collect_expr_bindings(value, names);
            collect_clause_bindings(clauses, names);
        }
        Expr::Subscript { value, index } => {
            collect_expr_bindings(value, names);
            collect_expr_bindings(index, names);
        }
        Expr::Attribute { value, .. } => {
            collect_expr_bindings(value, names);
        }
        Expr::Slice { lower, upper, step } => {
            for part in [lower, upper, step].into_iter().flatten() {
                collect_expr_bindings(part, names);
            }
        }
        Expr::Compare {
            left, comparators, ..
        } => {
            collect_expr_bindings(left, names);
            for value in comparators {
                collect_expr_bindings(value, names);
            }
        }
        Expr::BoolOp { values, .. } => {
            for value in values {
                collect_expr_bindings(value, names);
            }
        }
        Expr::Conditional {
            then_expr,
            condition,
            else_expr,
        } => {
            collect_expr_bindings(then_expr, names);
            collect_expr_bindings(condition, names);
            collect_expr_bindings(else_expr, names);
        }
        Expr::Not(value) | Expr::Neg(value) | Expr::Invert(value) | Expr::Await(value) => {
            collect_expr_bindings(value, names);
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
            collect_expr_bindings(left, names);
            collect_expr_bindings(right, names);
        }
        Expr::Lambda { params, body, .. } => {
            names.extend(params.iter().cloned());
            collect_expr_bindings(body, names);
        }
        Expr::MethodCall {
            receiver,
            positional,
            named,
            ..
        } => {
            collect_expr_bindings(receiver, names);
            for value in positional {
                collect_expr_bindings(value, names);
            }
            for (_, value) in named {
                collect_expr_bindings(value, names);
            }
        }
        Expr::CallValue {
            callee,
            positional,
            named,
        } => {
            collect_expr_bindings(callee, names);
            for value in positional {
                collect_expr_bindings(value, names);
            }
            for (_, value) in named {
                collect_expr_bindings(value, names);
            }
        }
        Expr::Call(call) => {
            for value in &call.positional {
                collect_expr_bindings(value, names);
            }
            for (_, value) in &call.named {
                collect_expr_bindings(value, names);
            }
        }
    }
}

fn collect_clause_bindings(clauses: &[ComprehensionClause], names: &mut HashSet<String>) {
    for clause in clauses {
        names.extend(clause.targets.iter().cloned());
        collect_expr_bindings(&clause.iter, names);
        for filter in &clause.filters {
            collect_expr_bindings(filter, names);
        }
    }
}

fn admission_error(detail: impl Into<String>) -> ShellError {
    ShellError::Generic(
        GenericError::new_internal("Stone admission error", detail.into())
            .with_code("stone_admission_error")
            .with_help("Correct the source before evaluating it; no Stone statement was run."),
    )
}

#[cfg(test)]
mod tests {
    use crate::stone_ast::lower_source;

    use super::validate_program;

    #[test]
    fn handler_rules_run_before_evaluation() {
        let reject = |source: &str, needle: &str| {
            let program = lower_source(source).expect("lower");
            let error = validate_program(&program, &[]).expect_err(source);
            let detail = format!("{error:?}");
            assert!(detail.contains("stone_admission_error"), "{detail}");
            assert!(detail.contains(needle), "{source}: {detail}");
        };
        reject(
            "try:\n    x = 1\nexcept Exception:\n    pass",
            "discards every Exception",
        );
        // A JSON schema given to the model call is pointed at model.ask(output=).
        reject(
            "a = model_call([{\"role\": \"user\", \"content\": \"x\"}], schema={\"type\": \"object\"})",
            "use `model.ask(prompt, output=Type)` with a record class",
        );
        // The retired typed call names its replacement.
        reject(
            "a = model_infer([{\"role\": \"user\", \"content\": \"x\"}], {\"type\": \"object\"})",
            "It was retired: use `model.ask(prompt, output=Type)`",
        );
        reject(
            "try:\n    x = 1\nexcept (KeyError, ToolError):\n    pass",
            "discards every ToolError",
        );
        reject(
            "try:\n    x = 1\nexcept ConfigEror as e:\n    x = 2",
            "unknown error type `ConfigEror`",
        );
        reject(
            "try:\n    x = 1\nexcept BaseException as e:\n    x = 2",
            "`BaseException` does not exist",
        );
        reject(
            "try:\n    x = 1\nexcept IOError as e:\n    x = 2",
            "spelled `OSError`",
        );
        reject(
            "class E(Missing):\n    pass",
            "unknown error type `Missing`",
        );

        for source in [
            "try:\n    x = 1\nexcept KeyError:\n    pass",
            "try:\n    x = 1\nexcept Exception as error:\n    x = error.message",
            "class ConfigError(Exception):\n    path: str\ntry:\n    x = 1\nexcept ConfigError as e:\n    x = 2",
        ] {
            let program = lower_source(source).expect("lower");
            validate_program(&program, &[]).expect(source);
        }
        // A class defined in an earlier session command is a known type.
        let program =
            lower_source("try:\n    x = 1\nexcept ConfigError:\n    x = 2").expect("lower");
        validate_program(&program, &["ConfigError".to_string()]).expect("session class");
    }

    #[test]
    fn rejects_unknown_calls_and_structured_keywords() {
        let unknown = lower_source("context_projet()").expect("lower");
        let error = validate_program(&unknown, &[]).expect_err("unknown call");
        assert!(format!("{error:?}").contains("stone_admission_error"));

        let keyword = lower_source("context_project(max_token=32)").expect("lower");
        let error = validate_program(&keyword, &[]).expect_err("unknown keyword");
        assert!(format!("{error:?}").contains("max_token"));

        let workflow_keyword =
            lower_source(r#"workflow_stage("build", evidnce=check, action=run_stage)"#)
                .expect("lower");
        let error = validate_program(&workflow_keyword, &[]).expect_err("unknown workflow keyword");
        assert!(format!("{error:?}").contains("evidnce"));

        let frontier_keyword =
            lower_source("attempt_branch(frontier=value, entypoint=\"worker\")").expect("lower");
        let error = validate_program(&frontier_keyword, &[]).expect_err("unknown frontier keyword");
        assert!(format!("{error:?}").contains("entypoint"));
    }

    #[test]
    fn admits_only_narrow_async_resource_effects() {
        let valid = lower_source(
            r#"async def main(child):
    async with attempt_scope() as scope:
        outcome = await child.wait(timeout_ms=1000)
        command = await run(["true"], timeout_ms=1000)
    return outcome
"#,
        )
        .expect("lower valid async resource control");
        validate_program(&valid, &[]).expect("admit valid async resource control");

        let unsupported = lower_source(
            r#"async def main():
    return await print("not an owned resource effect")
"#,
        )
        .expect("lower unsupported await target");
        let error = validate_program(&unsupported, &[]).expect_err("reject broad await");
        assert!(format!("{error:?}").contains("await currently supports"));

        let sync_with = lower_source(
            r#"def main():
    async with attempt_scope() as scope:
        pass
"#,
        )
        .expect("lower misplaced async with");
        let error = validate_program(&sync_with, &[]).expect_err("reject misplaced async with");
        assert!(format!("{error:?}").contains("async with is only valid"));
    }

    #[test]
    fn accepts_source_and_dynamic_callable_bindings() {
        let program = lower_source(
            r#"def invoke(callback):
    return callback(1)
double = lambda value: value * 2
emit(invoke(double))"#,
        )
        .expect("lower");
        validate_program(&program, &[]).expect("bound callables");
    }

    #[test]
    fn accepts_names_bound_by_a_prior_session() {
        let program = lower_source("emit(prior(2))").expect("lower");
        validate_program(&program, &["prior".to_string()]).expect("session callable");
    }

    #[test]
    fn rejects_redefining_builtins_and_conditional_definitions() {
        for (source, expected) in [
            ("def context_project(max_token):\n    return max_token\n", "`context_project` is a builtin"),
            ("def len(x):\n    return 7\n", "`len` is a builtin"),
            ("def f():\n    return 1\ndef f():\n    return 2\n", "`def f` is defined twice"),
            ("if True:\n    def f():\n        return 1\n", "inside an `if` statement"),
            ("for i in [1]:\n    class Bad(Exception):\n        pass\n", "inside a `for` loop"),
            ("true = 5\n", "`true` is reserved"),
            ("def f(null):\n    return null\n", "`null` is reserved"),
            ("xs = [false for false in [1]]\n", "`false` is reserved"),
        ] {
            let program = lower_source(source).expect("lower");
            let error = validate_program(&program, &[]).expect_err(source);
            let debug = format!("{error:?}");
            assert!(debug.contains(expected), "{source}: {debug}");
        }
        // A function's own nested def is a local, as in Python.
        let program = lower_source(
            "def outer():\n    def len(x):\n        return 9\n    return len([1])\nemit(outer())\n",
        )
        .expect("lower");
        validate_program(&program, &[]).expect("nested def");
    }

    #[test]
    fn head_and_tail_are_free_for_a_program_to_define() {
        // Model-written programs define `tail(text, n)` for the end of a
        // long output; the list builtins are `first` and `last`.
        let program = lower_source(
            "def tail(text: str, n: int = 2500) -> str:\n    return text[-n:]\ndef head(text, n):\n    return text[:n]\nemit(tail(head(\"abcdef\", 4), 2))\n",
        )
        .expect("lower");
        validate_program(&program, &[]).expect("own head and tail");

        // Called without a definition, the error points at the builtin
        // rather than guessing a spelling such as `fail`.
        for (source, expected) in [
            ("emit(tail([1, 2, 3], 2))\n", "use `last(values, n)`"),
            ("emit(head([1, 2, 3], 2))\n", "use `first(values, n)`"),
        ] {
            let program = lower_source(source).expect("lower");
            let error = validate_program(&program, &[]).expect_err(source);
            let debug = format!("{error:?}");
            assert!(debug.contains("is not a builtin"), "{source}: {debug}");
            assert!(debug.contains(expected), "{source}: {debug}");
        }
    }
}
