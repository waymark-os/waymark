// SPDX-License-Identifier: MIT OR Apache-2.0

//! Pre-run warning: `edit(path, old, new)` whose `old` text comes from a
//! model answer, when the model call that wrote it was shown no file text.
//!
//! `edit` replaces text that must already be in the file, so the model has
//! to copy it exactly. A model that was given only the file's name and the
//! issue writes plausible code that is not there, and the edit misses on
//! every attempt. In the e35 trial one workflow did this and resolved no
//! task with any of three models.
//!
//! File text is a value read from a file: `read_text`, `read_file`, `open`,
//! `cat`, a command whose argv names a printing tool (`cat`, `sed`, `head`,
//! ...), a function that returns such a value, and anything built from one
//! (`excerpt`, f-strings, joins, lists). A stage input (`locate.source`) is
//! followed to the field the earlier stage returned. The check stays quiet
//! whenever it cannot tell: a parameter of an ordinary function, a whole
//! stage record, a model call on something other than `model`, a stage
//! that returns a value other than a record built with named fields, or a
//! command the model chose (its output may be the file).

use std::collections::{HashMap, HashSet};

use crate::stone_ast::{AssignTarget, Expr, FunctionDef, Stmt};
use crate::stone_record_access::for_each_child;

/// Builtins whose result is the text of a file.
const FILE_READS: &[&str] = &["read_text", "read_file", "open", "cat"];

/// Builtins that run a command; their output may be a file's text when the
/// model chose the command.
const COMMAND_CALLS: &[&str] = &["run", "must_run", "run_complete", "run_wait", "run_tests"];

/// Commands that print file contents, as the first word of an argv string.
const PRINTING_COMMANDS: &[&str] = &["cat", "sed", "head", "tail", "nl", "grep", "awk", "rg", "less", "more"];

pub(crate) fn unseen_edit_text_warnings(statements: &[Stmt]) -> Vec<String> {
    let mut functions = Vec::new();
    collect_functions(statements, &mut functions);
    let user_functions: HashSet<String> = functions.iter().map(|function| function.name.clone()).collect();
    let stages: HashMap<String, &FunctionDef> = functions
        .iter()
        .filter_map(|function| {
            let stage = function.stage.as_ref()?;
            let Some(Expr::String(name)) = &stage.name else {
                return None;
            };
            let index = workflow_index(&function.name)?;
            Some((format!("{index}:{name}"), *function))
        })
        .collect();
    let no_globals = HashSet::new();
    // Functions that return file text, to a fixed point.
    let mut readers: HashSet<String> = HashSet::new();
    loop {
        let before = readers.len();
        for function in &functions {
            if function.stage.is_some() || readers.contains(&function.name) {
                continue;
            }
            let mut scope = Scope::new(&readers, &no_globals, &stages, &user_functions);
            scope.settle(&function.body);
            let mut returns = Vec::new();
            each_return(&function.body, &mut returns);
            if returns.into_iter().any(|value| scope.has_text(value)) {
                readers.insert(function.name.clone());
            }
        }
        if readers.len() == before {
            break;
        }
    }
    let mut top = Scope::new(&readers, &no_globals, &stages, &user_functions);
    top.settle(statements);
    let globals = top.names.clone();
    let mut warnings = Vec::new();
    top.check(statements, "the program", &mut warnings);
    for function in &functions {
        let mut scope = Scope::new(&readers, &globals, &stages, &user_functions);
        if function.stage.is_none() {
            // The caller is not followed, so a parameter may hold the file.
            scope.names.extend(function.params.iter().map(|param| param.name.clone()));
        }
        scope.settle(&function.body);
        let label = match function.stage.as_ref().and_then(|stage| stage.name.as_ref()) {
            Some(Expr::String(name)) => format!("stage `{name}`"),
            _ => format!("{}()", function.name),
        };
        scope.check(&function.body, &label, &mut warnings);
    }
    warnings
}

/// `__stone_workflow_{i}_stage_{k}` or `__stone_workflow_{i}_output_{name}`:
/// the workflow's index.
fn workflow_index(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("__stone_workflow_")?;
    rest.split('_').next()
}

fn collect_functions<'a>(statements: &'a [Stmt], out: &mut Vec<&'a FunctionDef>) {
    for statement in statements {
        if let Stmt::FunctionDef(function) = statement {
            out.push(function);
            collect_functions(&function.body, out);
        }
        for body in nested_blocks(statement) {
            collect_functions(body, out);
        }
    }
}

struct Scope<'a> {
    readers: &'a HashSet<String>,
    globals: &'a HashSet<String>,
    stages: &'a HashMap<String, &'a FunctionDef>,
    user_functions: &'a HashSet<String>,
    /// Local names that hold file text.
    names: HashSet<String>,
    /// Local name -> "index:stage" for stage inputs.
    inputs: HashMap<String, String>,
    /// Local name -> the model calls whose answer it holds.
    answers: HashMap<String, Vec<&'a Expr>>,
    /// Local names computed from a model answer.
    from_model: HashSet<String>,
    /// Stages being followed, to stop on a cycle.
    following: HashSet<String>,
}

impl<'a> Scope<'a> {
    fn new(
        readers: &'a HashSet<String>,
        globals: &'a HashSet<String>,
        stages: &'a HashMap<String, &'a FunctionDef>,
        user_functions: &'a HashSet<String>,
    ) -> Self {
        Scope {
            readers,
            globals,
            stages,
            user_functions,
            names: HashSet::new(),
            inputs: HashMap::new(),
            answers: HashMap::new(),
            from_model: HashSet::new(),
            following: HashSet::new(),
        }
    }

    /// Bind names until nothing changes (flow-insensitive, like a loop that
    /// appends to a list declared above it).
    fn settle(&mut self, statements: &'a [Stmt]) {
        loop {
            let count = |scope: &Self| {
                (scope.names.len(), scope.answers.values().map(Vec::len).sum::<usize>(), scope.from_model.len())
            };
            let before = count(self);
            self.block(statements);
            let after = count(self);
            if after == before {
                return;
            }
        }
    }

    fn block(&mut self, statements: &'a [Stmt]) {
        for statement in statements {
            match statement {
                Stmt::Assign { target, value } | Stmt::AugAssign { target, value, .. } => {
                    if let (AssignTarget::Name(name), Expr::Call(call)) = (target, value) {
                        if call.name.contains("_output_") {
                            if let (Some(index), Some((_, stage))) =
                                (workflow_index(&call.name), call.name.split_once("_output_"))
                            {
                                self.inputs.insert(name.clone(), format!("{index}:{stage}"));
                                continue;
                            }
                        }
                    }
                    if let AssignTarget::Name(name) = target {
                        if let Some(ask) = model_ask(value) {
                            let list = self.answers.entry(name.clone()).or_default();
                            if !list.iter().any(|known| std::ptr::eq(*known, ask)) {
                                list.push(ask);
                            }
                        }
                    }
                    if self.mentions_model(value) {
                        let mut names = HashSet::new();
                        target_names(target, &mut names);
                        self.from_model.extend(names);
                    }
                    if self.has_text(value) {
                        self.bind(target);
                    }
                }
                Stmt::For { targets, iter, body } => {
                    if self.has_text(iter) {
                        self.names.extend(targets.iter().cloned());
                    }
                    if self.mentions_model(iter) {
                        self.from_model.extend(targets.iter().cloned());
                    }
                    // `for e in plan.edits:` holds parts of the answer.
                    if let Some(asks) = base_name(iter).and_then(|name| self.answers.get(name)).cloned() {
                        for target in targets {
                            let list = self.answers.entry(target.clone()).or_default();
                            for ask in &asks {
                                if !list.iter().any(|known| std::ptr::eq(*known, *ask)) {
                                    list.push(ask);
                                }
                            }
                        }
                    }
                    self.block(body);
                }
                Stmt::With { target, context, body, .. } => {
                    if self.has_text(context) {
                        self.names.extend(target.iter().cloned());
                    }
                    self.block(body);
                }
                Stmt::Expr(value) => {
                    self.has_text(value);
                }
                Stmt::FunctionDef(_) => {}
                _ => {
                    for body in nested_blocks(statement) {
                        self.block(body);
                    }
                }
            }
        }
    }

    fn bind(&mut self, target: &AssignTarget) {
        match target {
            AssignTarget::Name(name) => {
                self.names.insert(name.clone());
            }
            AssignTarget::Tuple(names) => self.names.extend(names.iter().cloned()),
            AssignTarget::Unpack(targets) => {
                for target in targets {
                    self.bind(target);
                }
            }
            AssignTarget::Subscript { value, .. } | AssignTarget::Attribute { value, .. } => {
                self.bind(value)
            }
            AssignTarget::Expr(base) => {
                if let Some(name) = base_name(base) {
                    self.names.insert(name.to_string());
                }
            }
        }
    }

    /// Whether the value of `expr` may hold file text.
    fn has_text(&mut self, expr: &Expr) -> bool {
        match expr {
            Expr::Name(name) => {
                self.names.contains(name)
                    || self.globals.contains(name)
                    // A whole stage record: not followed.
                    || self.inputs.contains_key(name)
            }
            Expr::Attribute { value, attr } => {
                if let Expr::Name(name) = &**value {
                    if let Some(stage) = self.inputs.get(name).cloned() {
                        return self.stage_field_has_text(&stage, attr);
                    }
                }
                self.has_text(value)
            }
            Expr::Call(call) => {
                let name = call.name.as_str();
                let mut args = false;
                for value in call.positional.iter().chain(call.named.iter().map(|(_, value)| value)) {
                    args |= self.has_text(value);
                }
                let command = COMMAND_CALLS.contains(&name) || self.user_functions.contains(name);
                FILE_READS.contains(&name)
                    || self.readers.contains(name)
                    || args
                    || call.positional.iter().any(names_printing_command)
                    // A command the model chose may print the file.
                    || (command && call.positional.iter().chain(call.named.iter().map(|(_, value)| value)).any(|value| self.mentions_model(value)))
            }
            Expr::MethodCall { receiver, method, positional, named } => {
                let mut args = false;
                for value in positional.iter().chain(named.iter().map(|(_, value)| value)) {
                    args |= self.has_text(value);
                }
                if method == "ask" {
                    return false;
                }
                // `ctx.append(excerpt(src, ...))`: the list now holds file text.
                if args {
                    if let Some(name) = base_name(receiver) {
                        self.names.insert(name.to_string());
                    }
                }
                self.has_text(receiver) | args || positional.iter().any(names_printing_command)
            }
            _ => {
                let mut found = false;
                for_each_child(expr, &mut |child, _| found |= self.has_text(child));
                found
            }
        }
    }

    /// Whether field `field` of the record stage `stage` returned may hold
    /// file text.
    fn stage_field_has_text(&mut self, stage: &str, field: &str) -> bool {
        let Some(function) = self.stages.get(stage).copied() else {
            return true;
        };
        if !self.following.insert(stage.to_string()) {
            return true;
        }
        let mut scope = Scope::new(self.readers, self.globals, self.stages, self.user_functions);
        scope.following = self.following.clone();
        scope.settle(&function.body);
        let mut returns = Vec::new();
        each_return(&function.body, &mut returns);
        let mut found = false;
        for value in returns {
            match value {
                Expr::Call(call) if call.positional.is_empty() => {
                    if let Some((_, value)) = call.named.iter().find(|(name, _)| name == field) {
                        found |= scope.has_text(value);
                    }
                }
                _ => found = true,
            }
        }
        self.following.remove(stage);
        found
    }

    /// Warn for each `edit(..., old, ...)` whose old text is a model answer
    /// that was shown no file text.
    fn check(&mut self, statements: &'a [Stmt], label: &str, warnings: &mut Vec<String>) {
        let mut edits: Vec<&Expr> = Vec::new();
        each_expr(statements, &mut |expr| {
            if let Expr::Call(call) = expr {
                if call.name == "edit" {
                    let old = call
                        .named
                        .iter()
                        .find(|(name, _)| name == "old")
                        .map(|(_, value)| value)
                        .or_else(|| call.positional.get(1));
                    if let Some(old) = old {
                        edits.push(old);
                    }
                }
            }
        });
        let mut reported: HashSet<String> = HashSet::new();
        for old in edits {
            let Some(name) = base_name(old) else {
                continue;
            };
            let Some(asks) = self.answers.get(name).cloned() else {
                continue;
            };
            if reported.contains(name) {
                continue;
            }
            let blind = asks.iter().all(|ask| !self.ask_sees_text(ask));
            if blind {
                reported.insert(name.to_string());
                warnings.push(format!(
                    "{label} edits a file with old text from the model's answer `{name}`, but the model.ask that wrote it was shown none of the file's text (nothing in its prompt or inputs= comes from read_text(), a command that prints the file, or a value built from one). edit() needs text copied exactly from the file, so the model has to guess it and the edit misses. Show the code first: inputs={{\"source\": excerpt(read_text(path), 6000, around=[\"def name\"])}}"
                ));
            }
        }
    }

    /// Whether `expr` reads a model answer or a value computed from one.
    fn mentions_model(&self, expr: &Expr) -> bool {
        if let Expr::MethodCall { method, .. } = expr {
            if method == "ask" {
                return true;
            }
        }
        if let Expr::Name(name) = expr {
            return self.answers.contains_key(name) || self.from_model.contains(name);
        }
        let mut found = false;
        for_each_child(expr, &mut |child, _| found |= self.mentions_model(child));
        found
    }

    fn ask_sees_text(&mut self, ask: &Expr) -> bool {
        let Expr::MethodCall { receiver, positional, named, .. } = ask else {
            return true;
        };
        // A conversation object may already hold the file.
        if !matches!(&**receiver, Expr::Name(name) if name == "model") {
            return true;
        }
        let mut seen = false;
        for value in positional.iter().chain(named.iter().map(|(_, value)| value)) {
            seen |= self.has_text(value);
        }
        seen
    }
}

fn target_names(target: &AssignTarget, names: &mut HashSet<String>) {
    match target {
        AssignTarget::Name(name) => {
            names.insert(name.clone());
        }
        AssignTarget::Tuple(list) => names.extend(list.iter().cloned()),
        AssignTarget::Unpack(targets) => {
            for target in targets {
                target_names(target, names);
            }
        }
        AssignTarget::Subscript { value, .. } | AssignTarget::Attribute { value, .. } => {
            target_names(value, names)
        }
        AssignTarget::Expr(base) => {
            if let Some(name) = base_name(base) {
                names.insert(name.to_string());
            }
        }
    }
}

/// The `model.ask(...)` call a value comes straight from: `model.ask(...)`,
/// or a field or item of it.
fn model_ask(mut expr: &Expr) -> Option<&Expr> {
    loop {
        match expr {
            Expr::MethodCall { method, .. } if method == "ask" => return Some(expr),
            Expr::Attribute { value, .. } | Expr::Subscript { value, .. } => expr = value,
            _ => return None,
        }
    }
}

/// An argv (or a string inside one) whose command prints a file: `["cat",
/// path]`, `["bash", "-lc", "sed -n 1,80p " + path]`.
fn names_printing_command(expr: &Expr) -> bool {
    let mut found = false;
    fn walk(expr: &Expr, found: &mut bool) {
        if let Expr::String(text) = expr {
            let first = text.split_whitespace().next().unwrap_or("");
            if PRINTING_COMMANDS.contains(&first) {
                *found = true;
            }
        }
        for_each_child(expr, &mut |child, _| walk(child, found));
    }
    walk(expr, &mut found);
    found
}

/// The variable an expression starts from: `plan` in `plan.edits[0].old`.
fn base_name(mut expr: &Expr) -> Option<&str> {
    loop {
        match expr {
            Expr::Name(name) => return Some(name),
            Expr::Attribute { value, .. } | Expr::Subscript { value, .. } => expr = value,
            Expr::MethodCall { receiver, .. } => expr = receiver,
            _ => return None,
        }
    }
}

fn each_expr<'a>(statements: &'a [Stmt], visit: &mut dyn FnMut(&'a Expr)) {
    fn walk<'a>(expr: &'a Expr, visit: &mut dyn FnMut(&'a Expr)) {
        visit(expr);
        for_each_child(expr, &mut |child, _| walk(child, visit));
    }
    for statement in statements {
        match statement {
            Stmt::Assign { value, .. } | Stmt::AugAssign { value, .. } => walk(value, visit),
            Stmt::For { iter, .. } => walk(iter, visit),
            Stmt::While { condition, .. } | Stmt::If { condition, .. } => walk(condition, visit),
            Stmt::With { context, .. } => walk(context, visit),
            Stmt::Raise(Some(value)) | Stmt::Return(Some(value)) | Stmt::Expr(value) => walk(value, visit),
            _ => {}
        }
        for body in nested_blocks(statement) {
            each_expr(body, visit);
        }
    }
}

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

/// Pre-run warning: a variable named after a builtin, in a scope that also
/// calls that builtin. Stone, like Python, has one namespace, so the call
/// reaches the variable and fails at run time. In the e36 trial a workflow
/// stored a model answer in `edit` and then called `edit(...)`, and every
/// run died at that line. A name assigned at the top level hides the
/// builtin everywhere; one assigned in a function or stage hides it there.
/// A variable that holds a function (a lambda or a function's name) may be
/// called, so it is left alone.
pub(crate) fn hidden_builtin_warnings(statements: &[Stmt]) -> Vec<String> {
    let builtins: HashSet<&str> = crate::stone_eval::stone_builtin_names().iter().copied().collect();
    let mut functions = Vec::new();
    collect_functions(statements, &mut functions);
    let function_names: HashSet<&str> = functions.iter().map(|function| function.name.as_str()).collect();
    let hiding = |body: &[Stmt]| -> Vec<String> {
        let mut assigned = Vec::new();
        assigned_names(body, &function_names, &mut assigned);
        let mut out: Vec<String> = Vec::new();
        for name in assigned {
            if builtins.contains(name.as_str()) && !function_names.contains(name.as_str()) && !out.contains(&name) {
                out.push(name);
            }
        }
        out
    };
    let calls_in = |body: &[Stmt], name: &str| -> bool {
        let mut found = false;
        each_expr(body, &mut |expr| {
            if let Expr::Call(call) = expr {
                found |= call.name == name;
            }
        });
        found
    };
    let mut warnings = Vec::new();
    let mut warn = |label: &str, name: &str| {
        warnings.push(format!(
            "{label} assigns the variable `{name}` and also calls the builtin `{name}(...)`; Stone, like Python, has one namespace, so the variable hides the builtin and the call fails when it runs. Rename the variable (for example `{name}_result = ...` or `planned_{name} = ...`)."
        ));
    };
    let globals = hiding(statements);
    for name in &globals {
        let anywhere = calls_in(statements, name) || functions.iter().any(|function| calls_in(&function.body, name));
        if anywhere {
            warn("the program", name);
        }
    }
    for function in &functions {
        let label = match function.stage.as_ref().and_then(|stage| stage.name.as_ref()) {
            Some(Expr::String(name)) => format!("stage `{name}`"),
            _ => format!("{}()", function.name),
        };
        for name in hiding(&function.body) {
            if !globals.contains(&name) && calls_in(&function.body, &name) {
                warn(&label, &name);
            }
        }
    }
    warnings
}

/// Names a statement list binds to values that are not functions, outside
/// nested function bodies.
fn assigned_names(statements: &[Stmt], functions: &HashSet<&str>, out: &mut Vec<String>) {
    fn target_names(target: &AssignTarget, out: &mut Vec<String>) {
        match target {
            AssignTarget::Name(name) => out.push(name.clone()),
            AssignTarget::Tuple(names) => out.extend(names.iter().cloned()),
            AssignTarget::Unpack(items) => items.iter().for_each(|item| target_names(item, out)),
            _ => {}
        }
    }
    for statement in statements {
        match statement {
            Stmt::Assign { target, value } => {
                let callable = match value {
                    Expr::Lambda { .. } => true,
                    Expr::Name(name) => functions.contains(name.as_str()),
                    _ => false,
                };
                if !callable {
                    target_names(target, out);
                }
            }
            Stmt::For { targets, .. } => out.extend(targets.iter().cloned()),
            Stmt::With { target: Some(name), .. } => out.push(name.clone()),
            Stmt::Try { handlers, .. } => out.extend(handlers.iter().filter_map(|handler| handler.name.clone())),
            _ => {}
        }
        for body in nested_blocks(statement) {
            assigned_names(body, functions, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_variable_named_after_a_called_builtin_gets_a_warning() {
        let hidden = |source: &str| {
            let program = crate::stone_ast::lower_source(source).expect("program lowers");
            hidden_builtin_warnings(&program.statements)
        };
        // e36 w02: the answer is stored in `edit`, then `edit(...)` is called.
        let w02 = format!(
            "{EDIT}def fix(path):\n    edit = model.ask(\"fix\", output=Edit)\n    edit(path, edit.old, edit.new)\n"
        );
        let found = hidden(&w02);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("fix() assigns the variable `edit`"), "{}", found[0]);
        // A top-level name hides the builtin inside functions too.
        let global = "exists = 3\ndef go():\n    return exists(\"/a\")\n";
        assert_eq!(hidden(global).len(), 1, "{:?}", hidden(global));
        // Assigned but never called, called but never assigned, or a function value: quiet.
        for quiet in [
            "def fix():\n    edit = 1\n    return edit + 1\n",
            "def fix(path):\n    edit(path, \"a\", \"b\")\n",
            "def fix():\n    sorted = lambda xs: xs\n    return sorted([2, 1])\n",
            "def other():\n    edit = 1\n    return edit\ndef fix(path):\n    edit(path, \"a\", \"b\")\n",
        ] {
            assert!(hidden(quiet).is_empty(), "{quiet}: {:?}", hidden(quiet));
        }
    }

    fn warnings(source: &str) -> Vec<String> {
        let program = crate::stone_ast::lower_source(source).expect("program lowers");
        unseen_edit_text_warnings(&program.statements)
    }

    const EDIT: &str = "class Edit(Record):\n    old: str\n    new: str\n";

    #[test]
    fn an_edit_from_a_model_that_saw_no_file_text_gets_a_warning() {
        let blind = format!(
            "{EDIT}path = \"/testbed/a.py\"\ndef fix(issue):\n    plan = model.ask(\"Fix \" + path + \": \" + \"bug\", output=Edit)\n    edit(path, plan.old, plan.new)\n"
        );
        // A parameter the model call never sees does not help it.
        assert_eq!(warnings(&blind).len(), 1, "{:?}", warnings(&blind));
        assert!(warnings(&blind)[0].starts_with("fix() edits a file"), "{:?}", warnings(&blind));
        // A parameter could hold the file (the caller is not followed).
        let passed = format!(
            "{EDIT}def fix(path, code):\n    plan = model.ask(\"Fix:\\n\" + code, output=Edit)\n    edit(path, plan.old, plan.new)\n"
        );
        assert!(warnings(&passed).is_empty(), "{:?}", warnings(&passed));
        let top = format!(
            "{EDIT}path = \"/testbed/a.py\"\nplan = model.ask(\"Fix the bug in \" + path, output=Edit)\nedit(path, plan.old, plan.new)\n"
        );
        let found = warnings(&top);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("the program edits a file with old text from the model's answer `plan`"), "{}", found[0]);

        for seen in [
            "src = read_text(path)\nplan = model.ask(\"Fix\", inputs={\"source\": excerpt(src, 4000)}, output=Edit)\n",
            "plan = model.ask(\"Fix:\\n\" + run([\"cat\", path]).stdout, output=Edit)\n",
            "r = run([\"bash\", \"-lc\", \"sed -n 1,80p \" + path])\nplan = model.ask(f\"Fix:\\n{r.stdout}\", output=Edit)\n",
            "def show(p):\n    return excerpt(read_text(p), 3000)\nctx = []\nctx.append(show(path))\nplan = model.ask(\"Fix:\\n\" + \"\\n\".join(ctx), output=Edit)\n",
        ] {
            let program = format!("{EDIT}path = \"/testbed/a.py\"\n{seen}edit(path, plan.old, plan.new)\n");
            assert!(warnings(&program).is_empty(), "{program}: {:?}", warnings(&program));
        }
    }

    #[test]
    fn stage_inputs_are_followed_to_the_field_the_earlier_stage_returned() {
        let program = |located: &str| {
            format!(
                "{EDIT}class Located(Record):
    target: str
    source: str
class Fixed(Record):
    done: bool
workflow fix_issue:
    stage locate(output=Located):
        t = model.ask(\"Which file?\", output=Located)
        return Located(target=t.target, source={located})
    stage fix(inputs=[\"locate\"], output=Fixed):
        plan = model.ask(\"Fix \" + locate.target + \"\\n\" + locate.source, output=Edit)
        edit(\"/testbed/\" + locate.target, plan.old, plan.new)
        return Fixed(done=True)
report = workflow_run(fix_issue)
"
            )
        };
        let blind = warnings(&program("\"\""));
        assert_eq!(blind.len(), 1, "{blind:?}");
        assert!(blind[0].starts_with("stage `fix` edits a file"), "{}", blind[0]);
        let seen = warnings(&program("excerpt(read_text(\"/testbed/\" + t.target), 6000)"));
        assert!(seen.is_empty(), "{seen:?}");
    }

    #[test]
    fn edits_looped_over_an_answer_and_other_conversations() {
        let looped = format!(
            "{EDIT}class Plan(Record):\n    edits: list[Edit]\nplan = model.ask(\"Fix a.py\", output=Plan)\nfor e in plan.edits:\n    edit(\"/testbed/a.py\", e.old, e.new)\n"
        );
        assert_eq!(warnings(&looped).len(), 1, "{:?}", warnings(&looped));
        // A model call on something else may continue a conversation that
        // already holds the file.
        let chat = format!("{EDIT}plan = chat.ask(\"Fix a.py\", output=Edit)\nedit(\"/testbed/a.py\", plan.old, plan.new)\n");
        assert!(warnings(&chat).is_empty());
        // A command the model chose may print the file, and its output
        // reaches the next model call.
        let agent = format!(
            "{EDIT}class Step(Record):\n    kind: str\n    command: list[str]\n    old: str\n    new: str\nlast = \"\"\nfor i in range(5):\n    step = model.ask(\"Fix a.py. Last output:\\n\" + last, output=Step)\n    if step.kind == \"run\":\n        last = run(step.command).stdout\n    else:\n        edit(\"/testbed/a.py\", step.old, step.new)\n"
        );
        assert!(warnings(&agent).is_empty(), "{:?}", warnings(&agent));
        // Old text the program computed is not judged.
        let computed = "old = \"x = 1\"\nedit(\"/testbed/a.py\", old, \"x = 2\")\n";
        assert!(warnings(computed).is_empty());
    }
}
