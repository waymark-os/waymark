// SPDX-License-Identifier: MIT OR Apache-2.0

//! Before-run type check: mistakes in how a program's steps are wired
//! together that are visible in the source.
//!
//! Every error names a line that is certain to fail when it runs. Without
//! this pass the failure comes only when the line is reached, which in an
//! agent program can be many commands and model calls in.
//!
//! 1. **Unknown name.** A read of a name that no assignment, parameter,
//!    `def`, or import binds in an enclosing scope, that an earlier call in
//!    the session did not bind, and that is not a builtin.
//! 2. **Unknown field.** `x.field` (read or assigned) where `x` holds a
//!    record of a class the program defines and the class has no such field.
//! 3. **Call shape.** A call to one of the program's own functions or record
//!    classes with too many arguments, an unknown keyword, the same argument
//!    twice, or a required one missing.
//! 4. **Argument type.** An argument whose type is visible, passed to a
//!    parameter or field annotated with a type that does not accept it.
//! 5. **Type used as a value.** A type name (`str`, `list`, ...) read where
//!    a value is expected, as in `{"path": str}` or `type(x) == str`, and a
//!    dict given as `output=` of `.ask()`. The runtime has no value for a
//!    type name.
//! 6. **`%` on a string.** `"...%s..." % x` where the left side is visibly a
//!    string; Stone has no `%` formatting, so the line always stops.
//! 7. **A host record compared with None.** `stat(p) is not None` and the
//!    like: a host builtin returns its record or raises, so the comparison
//!    never says what it was written to say (for `stat`, `exists(p)` does).
//! 8. **Text read as a dict.** `get(x, "k")`, `x["k"]`, or `x.get(...)`
//!    where `x` is visibly a str, most often a model answer asked for
//!    without `output=`.
//! 9. **A field probe.** `hasattr(x, "f")` or `getattr(x, "f")`: Stone has
//!    neither, since a value's fields are fixed by its type. The error says
//!    what `x` holds where the source shows it (a record's fields, a
//!    stage's output that is None when it never returned, a go-back outcome
//!    that is a record or an error, the fields of `step`).
//!
//! The pass matches names and declared types and infers nothing else. A
//! value's type is visible only when it is:
//!
//! - a literal (`"text"`, `3`, `None`, `[...]`, `{...}`);
//! - a record constructor call, `R(...)`;
//! - `model.ask(..., output=R)` where `R` names a record or a union of
//!   records, and `model.ask(...)` without `output=`, which is text;
//! - a host builtin whose result is one typed record (`run`, `stat`, ...);
//! - a call to one of the program's functions with a return annotation (the
//!   runtime checks it when the function returns), or without one when the
//!   body ends in a `return` and every `return` visibly gives the same
//!   record (`return run_tests(...)`; one level, not through another such
//!   function);
//! - a field of a record whose class declares the field's type, or a
//!   `TestRun` field (`problem` is a str or None: None when the run is ok);
//! - a parameter annotated with a record, or a variable whose every
//!   assignment in its scope is one of the record sources above, all of the
//!   same type.
//!
//! Anything else is unknown, and an unknown value is never an error: an
//! unannotated parameter, a loop variable, a value from a dict. Whether a
//! value's content is right (the fix works, the answer is true) is not a
//! type question; that stays with the checks made while the program runs
//! (`expect=`, `run_tests`, `ensure`).
//!
//! Linear in the program. Linked modules get checks 2 to 4; the linker has
//! already checked their names (`stone_modules`).

use std::collections::{HashMap, HashSet};

use nu_protocol::{shell_error::generic::GenericError, ShellError};

use crate::stone_ast::{
    at_statement, locate_in, AssignTarget, Block, Call, CompareOp, Expr, FunctionDef, ImportKind, Mistakes,
    LiteralValue, Program, RecordDef, Stmt, StoneType, TypeExpr,
};
use crate::stone_errors::{
    is_builtin_error_type, is_host_only_error_type, rejected_error_type_message,
};
use crate::stone_eval::stone_builtin_names;
use crate::stone_record_access::{
    for_each_child, host_record_fields, host_record_result, HOST_RECORD_TYPES,
};

/// Names that are always readable and that no statement binds: type names,
/// the model, and the JSON spellings of True, False, and None.
const AMBIENT_NAMES: &[&str] = &[
    "model", "get", "items", "keys", "values", "isinstance", "true", "false", "null", "str", "int",
    "float", "bool", "list", "dict", "tuple", "set", "type", "object", "Any", "List", "Dict",
    "Optional", "Union", "Literal", "Model", "Record", "BaseModel",
];

fn is_ambient_name(name: &str) -> bool {
    AMBIENT_NAMES.contains(&name)
        || stone_builtin_names().contains(&name)
        || is_builtin_error_type(name)
        || is_host_only_error_type(name)
        || rejected_error_type_message(name).is_some()
        || HOST_RECORD_TYPES.contains(&name)
}

/// Names of types. One of these is readable only where a type is expected
/// (see [`Checker::check_type_position`]); the runtime has no value for it,
/// so anywhere else the line would stop the program.
const TYPE_NAMES: &[&str] = &[
    "str", "int", "float", "bool", "list", "dict", "tuple", "set", "Any", "List", "Dict",
    "Optional", "Union", "Literal",
];

/// The type names that take arguments in brackets: `list[str]`.
const TYPE_CONSTRUCTORS: &[&str] = &["list", "List", "dict", "Dict", "Optional", "Union", "Literal"];

/// `expr` written back as a type, when it is one: `str`, `list[str]`,
/// `str | None`, or the name of a class.
fn shown_type(expr: &Expr) -> Option<String> {
    match expr {
        Expr::None => Some("None".to_string()),
        Expr::Name(name) => Some(name.clone()),
        Expr::BitOr { left, right } => {
            Some(format!("{} | {}", shown_type(left)?, shown_type(right)?))
        }
        Expr::Subscript { value, index } => {
            let Expr::Name(base) = value.as_ref() else {
                return None;
            };
            if !TYPE_CONSTRUCTORS.contains(&base.as_str()) || base == "Literal" {
                return None;
            }
            let arguments = match index.as_ref() {
                Expr::Tuple(items) => items.iter().map(shown_type).collect::<Option<Vec<_>>>()?,
                other => vec![shown_type(other)?],
            };
            Some(format!("{base}[{}]", arguments.join(", ")))
        }
        _ => None,
    }
}

/// What a value is known to be.
#[derive(Clone, PartialEq)]
enum Kind {
    None,
    Bool,
    Int,
    Float,
    Str,
    List,
    Dict,
    /// A record of this class, or of one of the classes in this union.
    Record(String),
    /// A value of this kind, or None (`TestRun.problem`).
    Optional(Box<Kind>),
}

impl Kind {
    fn shown(&self) -> String {
        match self {
            Kind::None => "None".to_string(),
            Kind::Bool => "a bool".to_string(),
            Kind::Int => "an int".to_string(),
            Kind::Float => "a float".to_string(),
            Kind::Str => "a str".to_string(),
            Kind::List => "a list".to_string(),
            Kind::Dict => "a dict".to_string(),
            Kind::Record(name) => format!("a record of type {name}"),
            Kind::Optional(kind) => format!("{} or None", kind.shown()),
        }
    }
}

#[derive(Clone)]
struct Known {
    kind: Kind,
    /// How the kind is known, for the error message. Empty for a literal.
    origin: String,
}

impl Known {
    fn literal(kind: Kind) -> Option<Known> {
        Some(Known {
            kind,
            origin: String::new(),
        })
    }

    /// `a str` or `a Fix record (its annotation says ...)`.
    fn shown(&self) -> String {
        if self.origin.is_empty() {
            self.kind.shown()
        } else {
            format!("{} ({})", self.kind.shown(), self.origin)
        }
    }
}

/// Variables known to hold a record, in one scope.
type Env = HashMap<String, Known>;

/// One binding of a name in a scope.
enum Binding<'a> {
    /// `name = value`.
    Value(&'a Expr),
    /// `def name`.
    Def,
    /// `from lib import name`.
    Import,
    /// A loop variable, an unpacking, `with ... as`, `except ... as`, `+=`.
    Other,
}

/// The names the statements of one scope bind, one entry per binding. Does
/// not descend into functions (scopes of their own) or linked modules.
fn scope_bindings<'a>(statements: &'a [Stmt], out: &mut Vec<(&'a str, Binding<'a>)>) {
    for statement in statements {
        match statement {
            Stmt::Assign {
                target: AssignTarget::Name(name),
                value,
            } => out.push((name, Binding::Value(value))),
            Stmt::Assign { target, .. } | Stmt::AugAssign { target, .. } => {
                target_names(target, out)
            }
            Stmt::For { targets, body, .. } => {
                out.extend(targets.iter().map(|name| (name.as_str(), Binding::Other)));
                scope_bindings(body, out);
            }
            Stmt::While { body, .. } => scope_bindings(body, out),
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                scope_bindings(then_branch, out);
                scope_bindings(else_branch, out);
            }
            Stmt::With { target, body, .. } => {
                if let Some(name) = target {
                    out.push((name, Binding::Other));
                }
                scope_bindings(body, out);
            }
            Stmt::Try { body, handlers } => {
                scope_bindings(body, out);
                for handler in handlers {
                    if let Some(name) = &handler.name {
                        out.push((name, Binding::Other));
                    }
                    scope_bindings(&handler.body, out);
                }
            }
            Stmt::FunctionDef(function) => out.push((&function.name, Binding::Def)),
            Stmt::Import { names, .. } => {
                out.extend(names.iter().map(|import| (import.local.as_str(), Binding::Import)));
            }
            _ => {}
        }
    }
}

/// The values of the `return` statements of one function body, not of the
/// functions defined inside it. `None` for a bare `return`.
fn returned_exprs<'a>(statements: &'a [Stmt], out: &mut Vec<Option<&'a Expr>>) {
    for statement in statements {
        match statement {
            Stmt::Return(value) => out.push(value.as_ref()),
            Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::With { body, .. } => {
                returned_exprs(body, out)
            }
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                returned_exprs(then_branch, out);
                returned_exprs(else_branch, out);
            }
            Stmt::Try { body, handlers } => {
                returned_exprs(body, out);
                for handler in handlers {
                    returned_exprs(&handler.body, out);
                }
            }
            _ => {}
        }
    }
}

fn target_names<'a>(target: &'a AssignTarget, out: &mut Vec<(&'a str, Binding<'a>)>) {
    match target {
        AssignTarget::Name(name) => out.push((name, Binding::Other)),
        AssignTarget::Tuple(names) => {
            out.extend(names.iter().map(|name| (name.as_str(), Binding::Other)))
        }
        AssignTarget::Unpack(targets) => {
            for target in targets {
                target_names(target, out);
            }
        }
        // `x[k] = v` and `x.f = v` read x; they do not bind it.
        AssignTarget::Subscript { .. } | AssignTarget::Attribute { .. } | AssignTarget::Expr(_) => {}
    }
}

/// What the whole program declares, collected before the walk.
struct Facts<'a> {
    /// Record classes of the program and its linked modules, by name.
    records: HashMap<&'a str, &'a RecordDef>,
    /// Top-level aliases that name a union of records, with the members.
    unions: HashMap<&'a str, Vec<&'a str>>,
    /// Functions a call can name: the program's top-level functions,
    /// imported module functions under their local names, and module
    /// functions under their qualified names.
    functions: HashMap<&'a str, &'a FunctionDef>,
    /// Names readable from anywhere in the program: top-level bindings,
    /// record classes, and what earlier calls in the session bound.
    globals: HashSet<&'a str>,
    /// For each local variable of some function, that function's name.
    locals_of: HashMap<&'a str, &'a str>,
}

impl<'a> Facts<'a> {
    fn collect(program: &'a Program, session: &'a [String]) -> Facts<'a> {
        let mut facts = Facts {
            records: HashMap::new(),
            unions: HashMap::new(),
            functions: HashMap::new(),
            globals: session.iter().map(String::as_str).collect(),
            locals_of: HashMap::new(),
        };
        let mut imports = Vec::new();
        facts.declarations(&program.statements, true, &mut imports);
        for statement in program.statements.iter() {
            if let Stmt::Module(module) = statement {
                facts.declarations(&module.body, false, &mut imports);
            }
        }
        for (local, qualified) in imports {
            if let Some(function) = facts.functions.get(qualified.as_str()).copied() {
                facts.functions.insert(local, function);
            }
        }

        // A name that is also assigned as a variable at the top level means
        // two things; leave it unchecked.
        let mut bindings = Vec::new();
        scope_bindings(&program.statements, &mut bindings);
        let mut assigned: HashMap<&str, usize> = HashMap::new();
        for (name, binding) in &bindings {
            facts.globals.insert(name);
            if matches!(binding, Binding::Value(_) | Binding::Other) {
                *assigned.entry(name).or_default() += 1;
            }
        }
        facts.functions.retain(|name, _| !assigned.contains_key(name));
        facts.records.retain(|name, _| !assigned.contains_key(name));
        facts.unions.retain(|name, members| {
            assigned.get(name).copied().unwrap_or(1) == 1
                && members.iter().all(|member| !assigned.contains_key(member))
        });
        // A union is of records this pass knows.
        let records = &facts.records;
        facts
            .unions
            .retain(|_, members| members.iter().all(|member| records.contains_key(member)));

        collect_locals(&program.statements, &mut facts.locals_of);
        nested_record_names(&program.statements, &mut facts.globals);
        facts
    }

    /// Record classes, record unions, and functions declared at the top
    /// level of the program (`main`) or of one linked module.
    fn declarations(
        &mut self,
        statements: &'a [Stmt],
        main: bool,
        imports: &mut Vec<(&'a str, String)>,
    ) {
        for statement in statements {
            match statement {
                Stmt::RecordDef(record) => {
                    self.records.insert(&record.name, record);
                    self.globals.insert(&record.name);
                }
                Stmt::FunctionDef(function)
                    if function.error_base.is_none()
                        && function.stage.is_none()
                        && !function.is_async =>
                {
                    self.functions.insert(&function.name, function);
                }
                Stmt::Assign {
                    target: AssignTarget::Name(name),
                    value: value @ Expr::BitOr { .. },
                } => {
                    let mut members = Vec::new();
                    if union_members(value, &mut members) {
                        self.unions.insert(name, members);
                    }
                }
                Stmt::Import { module, names } => {
                    for import in names {
                        if main {
                            self.globals.insert(&import.local);
                        }
                        if import.kind == ImportKind::Function {
                            imports.push((&import.local, format!("{module}.{}", import.name)));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn is_record_type(&self, name: &str) -> bool {
        self.records.contains_key(name) || self.unions.contains_key(name)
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

/// Note, for every function at any depth, which function each local
/// variable belongs to (the first one found).
fn collect_locals<'a>(statements: &'a [Stmt], locals_of: &mut HashMap<&'a str, &'a str>) {
    for statement in statements {
        match statement {
            Stmt::FunctionDef(function) => {
                let mut bindings = Vec::new();
                scope_bindings(&function.body, &mut bindings);
                for (name, binding) in bindings {
                    if !matches!(binding, Binding::Def) {
                        locals_of.entry(name).or_insert(&function.name);
                    }
                }
                collect_locals(&function.body, locals_of);
            }
            Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::With { body, .. } => {
                collect_locals(body, locals_of)
            }
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                collect_locals(then_branch, locals_of);
                collect_locals(else_branch, locals_of);
            }
            Stmt::Try { body, handlers } => {
                collect_locals(body, locals_of);
                for handler in handlers {
                    collect_locals(&handler.body, locals_of);
                }
            }
            _ => {}
        }
    }
}

/// A `class X(Record):` statement inside a function registers `X` for the
/// whole program when it runs, so the name is readable wherever it appears.
/// Only the name is recorded: the fields of such a class are not checked.
fn nested_record_names<'a>(statements: &'a [Stmt], names: &mut HashSet<&'a str>) {
    for statement in statements {
        match statement {
            Stmt::RecordDef(record) => {
                names.insert(&record.name);
            }
            Stmt::FunctionDef(function) => nested_record_names(&function.body, names),
            Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::With { body, .. } => {
                nested_record_names(body, names)
            }
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                nested_record_names(then_branch, names);
                nested_record_names(else_branch, names);
            }
            Stmt::Try { body, handlers } => {
                nested_record_names(body, names);
                for handler in handlers {
                    nested_record_names(&handler.body, names);
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn check_program(program: &Program, session: &[String]) -> Result<(), ShellError> {
    let facts = Facts::collect(program, session);
    let mut checker = Checker {
        facts: &facts,
        scopes: Vec::new(),
        check_names: true,
        inferring: std::cell::Cell::new(false),
    };
    let env = checker.scope_env(&program.statements, &Env::new(), Env::new());
    checker
        .check_block(&program.statements, &env)
        .map_err(|error| locate_in(error, &program.origin))
}

struct Checker<'a> {
    facts: &'a Facts<'a>,
    /// Names bound by the enclosing functions, lambdas, and comprehensions,
    /// innermost last. The top level is `facts.globals`.
    scopes: Vec<HashSet<String>>,
    /// False inside a linked module, whose names the linker checked.
    check_names: bool,
    /// Set while the returns of an unannotated function are read, so that
    /// reading does not follow a second function.
    inferring: std::cell::Cell<bool>,
}

impl<'a> Checker<'a> {
    fn is_local(&self, name: &str) -> bool {
        self.scopes.iter().any(|scope| scope.contains(name))
    }

    /// What this scope's variables are known to hold. `outer` is what the
    /// enclosing scopes know; `params` is what this scope's parameters are.
    fn scope_env(&self, statements: &[Stmt], outer: &Env, params: Env) -> Env {
        let mut bindings = Vec::new();
        scope_bindings(statements, &mut bindings);
        let mut sources: HashMap<&str, Vec<Option<Known>>> = HashMap::new();
        for (name, binding) in &bindings {
            let source = match binding {
                Binding::Value(value) => self.record_source(value),
                _ => None,
            };
            sources.entry(name).or_default().push(source);
        }

        let mut env = outer.clone();
        for name in sources.keys() {
            env.remove(*name);
        }
        for (name, known) in params {
            if !sources.contains_key(name.as_str()) {
                env.insert(name, known);
            }
        }
        for (name, sources) in sources {
            if let [Some(first), rest @ ..] = sources.as_slice() {
                if rest
                    .iter()
                    .all(|other| other.as_ref().is_some_and(|other| other.kind == first.kind))
                {
                    env.insert(name.to_string(), first.clone());
                }
            }
        }
        env
    }

    /// The record an expression is known to produce, whatever the variables
    /// hold: a constructor, a typed model answer, a host result, or a call
    /// to a function annotated to return a record. Also the text of a model
    /// answer asked for without `output=`.
    fn record_source(&self, expr: &Expr) -> Option<Known> {
        match expr {
            Expr::Call(call) if !self.is_local(&call.name) => {
                if self.facts.records.contains_key(call.name.as_str()) {
                    return Some(Known {
                        kind: Kind::Record(call.name.clone()),
                        origin: format!("it is built by `{}(...)`", call.name),
                    });
                }
                if let Some(function) = self.facts.functions.get(call.name.as_str()) {
                    if function.return_check.is_none() && function.return_type == StoneType::Any {
                        return self.returned_record(&call.name, function);
                    }
                    return match self.return_kind(function)? {
                        kind @ Kind::Record(_) => Some(Known {
                            origin: return_origin(&call.name, function),
                            kind,
                        }),
                        _ => None,
                    };
                }
                host_record_result(&call.name).map(|ty| Known {
                    kind: Kind::Record(ty.to_string()),
                    origin: format!("`{}()` returns one", call.name),
                })
            }
            Expr::MethodCall { method, named, .. } if method == "ask" => {
                let Some((_, output)) = named.iter().find(|(keyword, _)| keyword == "output") else {
                    // `ask` is only the model's method; without output= the
                    // answer is the reply text.
                    return Some(Known {
                        kind: Kind::Str,
                        origin: "`.ask(...)` without output= returns the reply text".to_string(),
                    });
                };
                match output {
                    Expr::Name(ty) if self.facts.is_record_type(ty) && !self.is_local(ty) => {
                        Some(Known {
                            kind: Kind::Record(ty.clone()),
                            origin: format!("`.ask(output={ty})` returns one"),
                        })
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The record an unannotated function returns, when its body ends in a
    /// `return` and every `return` in it hands back the same record from a
    /// source visible on that line (`return run_tests(...)`, `return
    /// Fix(...)`). One level only: a return of another unannotated
    /// function's call is not followed, so this stays linear.
    fn returned_record(&self, name: &str, function: &FunctionDef) -> Option<Known> {
        if self.inferring.get() || !matches!(function.body.last(), Some(Stmt::Return(Some(_)))) {
            return None;
        }
        let mut returns = Vec::new();
        returned_exprs(&function.body, &mut returns);
        // A parameter named like a builtin would change what the line calls.
        let shadowed = |expr: &Expr| match expr {
            Expr::Call(call) => function.params.iter().any(|param| param.name == call.name),
            _ => false,
        };
        self.inferring.set(true);
        let kinds: Option<Vec<Kind>> = returns
            .iter()
            .map(|value| match value {
                Some(value) if !shadowed(value) => match self.record_source(value)?.kind {
                    kind @ Kind::Record(_) => Some(kind),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        self.inferring.set(false);
        let kinds = kinds?;
        let first = kinds.first()?;
        if kinds.iter().any(|kind| kind != first) {
            return None;
        }
        let Kind::Record(ty) = first else {
            return None;
        };
        Some(Known {
            kind: first.clone(),
            origin: format!("every `return` of `{name}()` gives a {ty}"),
        })
    }

    /// What a function returns, when its annotation says. The runtime
    /// checks the annotation when the function returns.
    fn return_kind(&self, function: &FunctionDef) -> Option<Kind> {
        if let Some(check) = &function.return_check {
            return self.kind_of_type(check);
        }
        match function.return_type {
            StoneType::Str => Some(Kind::Str),
            StoneType::Int => Some(Kind::Int),
            StoneType::Bool => Some(Kind::Bool),
            StoneType::List => Some(Kind::List),
            StoneType::None => Some(Kind::None),
            _ => None,
        }
    }

    /// The kind every value of a declared type has. `float` has none: an
    /// int is accepted as a float.
    fn kind_of_type(&self, ty: &TypeExpr) -> Option<Kind> {
        match ty {
            TypeExpr::Str => Some(Kind::Str),
            TypeExpr::Int => Some(Kind::Int),
            TypeExpr::Bool => Some(Kind::Bool),
            TypeExpr::None => Some(Kind::None),
            TypeExpr::List(_) => Some(Kind::List),
            TypeExpr::Dict(_) => Some(Kind::Dict),
            TypeExpr::Named(name) if self.facts.is_record_type(name) => {
                Some(Kind::Record(name.clone()))
            }
            _ => None,
        }
    }

    /// What the value of `expr` is known to be.
    fn known(&self, expr: &Expr, env: &Env) -> Option<Known> {
        match expr {
            Expr::None => Known::literal(Kind::None),
            Expr::Bool(_) => Known::literal(Kind::Bool),
            Expr::Int(_) => Known::literal(Kind::Int),
            Expr::Float(_) => Known::literal(Kind::Float),
            Expr::String(_) | Expr::FormattedString(_) => Known::literal(Kind::Str),
            Expr::List(_) | Expr::ListComprehension { .. } => Known::literal(Kind::List),
            Expr::Record(_) | Expr::DictComprehension { .. } => Known::literal(Kind::Dict),
            Expr::Neg(inner) => match inner.as_ref() {
                Expr::Int(_) => Known::literal(Kind::Int),
                Expr::Float(_) => Known::literal(Kind::Float),
                _ => None,
            },
            Expr::Name(name) => env.get(name).cloned(),
            Expr::Attribute { value, attr } => {
                let Kind::Record(ty) = self.known(value, env)?.kind else {
                    return None;
                };
                if let Some((kind, origin)) = host_field_kind(&ty, attr) {
                    return Some(Known {
                        kind,
                        origin: origin.to_string(),
                    });
                }
                let record = self.facts.records.get(ty.as_str())?;
                let field = record.fields.iter().find(|field| field.name == *attr)?;
                Some(Known {
                    kind: self.kind_of_type(&field.ty)?,
                    origin: format!(
                        "`{ty}.{attr}` is declared `{}`",
                        type_text(&field.ty)
                    ),
                })
            }
            Expr::Call(call) => self.record_source(expr).or_else(|| {
                if self.is_local(&call.name) {
                    return None;
                }
                let function = self.facts.functions.get(call.name.as_str())?;
                Some(Known {
                    kind: self.return_kind(function)?,
                    origin: return_origin(&call.name, function),
                })
            }),
            Expr::MethodCall { .. } => self.record_source(expr),
            _ => None,
        }
    }

    fn check_block(&mut self, block: &Block, env: &Env) -> Result<(), ShellError> {
        // A mistake in one statement does not hide those in the next.
        let mut mistakes = Mistakes::default();
        for (offset, statement) in block.located() {
            mistakes.keep(
                self.check_statement(statement, env)
                    .map_err(|error| at_statement(error, offset)),
            );
        }
        mistakes.finish()
    }

    fn check_statement(&mut self, statement: &Stmt, env: &Env) -> Result<(), ShellError> {
        match statement {
            // `Ids = list[str]` and `MaybeText = str | None` name a type.
            Stmt::Assign { target, value }
                if matches!(value, Expr::BitOr { .. } | Expr::Subscript { .. }) =>
            {
                self.check_target(target, env)?;
                self.check_type_position(value, env)
            }
            Stmt::Assign { target, value } | Stmt::AugAssign { target, value, .. } => {
                self.check_target(target, env)?;
                self.check_expr(value, env)
            }
            Stmt::For { iter, body, .. } => {
                self.check_expr(iter, env)?;
                self.check_block(body, env)
            }
            Stmt::While { condition, body } => {
                self.check_expr(condition, env)?;
                self.check_block(body, env)
            }
            Stmt::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.check_expr(condition, env)?;
                self.check_block(then_branch, env)?;
                self.check_block(else_branch, env)
            }
            Stmt::With { context, body, .. } => {
                self.check_expr(context, env)?;
                self.check_block(body, env)
            }
            Stmt::Try { body, handlers } => {
                self.check_block(body, env)?;
                for handler in handlers {
                    self.check_block(&handler.body, env)?;
                }
                Ok(())
            }
            Stmt::FunctionDef(function) => self.check_function(function, env),
            Stmt::Raise(Some(value)) | Stmt::Return(Some(value)) | Stmt::Expr(value) => {
                self.check_expr(value, env)
            }
            Stmt::Module(module) => {
                let check_names = std::mem::replace(&mut self.check_names, false);
                let module_env = self.scope_env(&module.body, &Env::new(), Env::new());
                let result = self
                    .check_block(&module.body, &module_env)
                    .map_err(|error| locate_in(error, &module.origin));
                self.check_names = check_names;
                result
            }
            Stmt::Import { .. }
            | Stmt::RecordDef(_)
            | Stmt::Raise(None)
            | Stmt::Return(None)
            | Stmt::Break
            | Stmt::Continue
            | Stmt::Pass => Ok(()),
        }
    }

    fn check_function(&mut self, function: &FunctionDef, env: &Env) -> Result<(), ShellError> {
        // Defaults and decorator arguments are evaluated where the def runs.
        for param in &function.params {
            if let Some(default) = &param.default {
                self.check_expr(default, env)?;
            }
        }
        if let Some(stage) = &function.stage {
            for expr in [
                Some(&stage.evidence),
                stage.name.as_ref(),
                stage.goal.as_ref(),
                stage.inputs.as_ref(),
                stage.agent_loop.as_ref(),
                stage.repair.as_ref(),
                stage.max_attempts.as_ref(),
                stage.max_actions.as_ref(),
                stage.checkpoint.as_ref(),
                stage.on_fail.as_ref(),
                stage.max_returns.as_ref(),
                stage.when.as_ref(),
                // `output=` names a type, read as one; not a value.
                stage.validate.as_ref(),
            ]
            .into_iter()
            .flatten()
            {
                self.check_expr(expr, env)?;
            }
        }
        // The constructor of an error class has no body of its own.
        if function.error_base.is_some() {
            return Ok(());
        }

        let mut bindings = Vec::new();
        scope_bindings(&function.body, &mut bindings);
        let mut names = bindings
            .iter()
            .map(|(name, _)| name.to_string())
            .collect::<HashSet<_>>();
        names.extend(function.params.iter().map(|param| param.name.clone()));
        names.extend(function.scope.locals.iter().cloned());
        self.scopes.push(names);

        let mut outer = env.clone();
        let mut params = Env::new();
        for param in &function.params {
            outer.remove(&param.name);
            if let Some(TypeExpr::Named(ty)) = &param.check {
                if self.facts.is_record_type(ty) || HOST_RECORD_TYPES.contains(&ty.as_str()) {
                    params.insert(
                        param.name.clone(),
                        Known {
                            kind: Kind::Record(ty.clone()),
                            origin: format!("its annotation says `{}: {ty}`", param.name),
                        },
                    );
                }
            }
        }
        let inner = self.scope_env(&function.body, &outer, params);
        let result = self
            .check_block(&function.body, &inner)
            .map_err(|error| locate_in(error, &function.origin));
        self.scopes.pop();
        result
    }

    fn check_target(&mut self, target: &AssignTarget, env: &Env) -> Result<(), ShellError> {
        match target {
            AssignTarget::Name(_) | AssignTarget::Tuple(_) => Ok(()),
            AssignTarget::Unpack(targets) => {
                for target in targets {
                    self.check_target(target, env)?;
                }
                Ok(())
            }
            AssignTarget::Subscript { value, index } => {
                self.check_target_base(value, env)?;
                self.check_expr(index, env)
            }
            AssignTarget::Attribute { value, attr } => {
                self.check_target_base(value, env)?;
                if let AssignTarget::Name(name) = value.as_ref() {
                    if let Some(known) = env.get(name) {
                        self.check_field(known, name, attr)?;
                    }
                }
                Ok(())
            }
            AssignTarget::Expr(expr) => self.check_expr(expr, env),
        }
    }

    /// `x` in `x[k] = v` or `x.f = v` is read, not bound.
    fn check_target_base(&mut self, target: &AssignTarget, env: &Env) -> Result<(), ShellError> {
        match target {
            AssignTarget::Name(name) => self.check_name(name),
            other => self.check_target(other, env),
        }
    }

    fn check_expr(&mut self, expr: &Expr, env: &Env) -> Result<(), ShellError> {
        match expr {
            Expr::Name(name) => {
                self.check_name(name)?;
                if self.is_type_name(name) {
                    return Err(type_as_value(name, None));
                }
            }
            Expr::Attribute { value, attr } => {
                if let Some(known) = self.known(value, env) {
                    self.check_field(&known, &shown_expr(value), attr)?;
                }
            }
            Expr::Call(call)
                if matches!(call.name.as_str(), "hasattr" | "getattr")
                    && !self.is_local(&call.name)
                    && !self.facts.functions.contains_key(call.name.as_str()) =>
            {
                return Err(type_error(self.probe_message(call, env)));
            }
            Expr::Call(call) => {
                if call.name == "get" && !self.is_local("get") {
                    if let Some(subject) = call.positional.first() {
                        self.check_not_text(subject, "get(...)", env)?;
                    }
                }
                self.check_call(call, env)?
            }
            Expr::Subscript { value, index } if matches!(index.as_ref(), Expr::String(_)) => {
                self.check_not_text(value, "[\"...\"]", env)?;
            }
            Expr::MethodCall { receiver, method, .. }
                if matches!(method.as_str(), "get" | "keys" | "items" | "values") =>
            {
                self.check_not_text(receiver, &format!(".{method}()"), env)?;
            }
            Expr::MethodCall { method, named, .. } if method == "ask" => {
                if let Some((_, Expr::Record(fields))) =
                    named.iter().find(|(keyword, _)| keyword == "output")
                {
                    return Err(dict_as_output(fields));
                }
            }
            // `"%s" % x`: Stone strings have no `%` formatting.
            Expr::Mod { left, .. }
                if self.known(left, env).is_some_and(|known| known.kind == Kind::Str) =>
            {
                return Err(type_error(
                    "This line uses `%` on a string (`\"...%s...\" % x`). Stone has no `%` formatting of strings, so the program would stop here when the line runs. Write an f-string instead: f\"... {x} ...\"".to_string(),
                ));
            }
            Expr::Compare { left, ops, comparators } => {
                // `stat(p) is not None`: a host record is never None.
                if let ([op], [right]) = (ops.as_slice(), comparators.as_slice()) {
                    let other = match (left.as_ref(), right) {
                        (Expr::None, other) | (other, Expr::None) => Some(other),
                        _ => None,
                    };
                    if let (
                        CompareOp::Is | CompareOp::IsNot | CompareOp::Eq | CompareOp::NotEq,
                        Some(other),
                    ) = (op, other)
                    {
                        if let Some(Known { kind: Kind::Record(ty), .. }) = self.known(other, env) {
                            if HOST_RECORD_TYPES.contains(&ty.as_str()) {
                                return Err(never_none(other, &ty));
                            }
                        }
                    }
                }
                // `type(x) == str`: the comparison reads `str` as a value.
                let compared_type = std::iter::once(left.as_ref())
                    .chain(comparators)
                    .find_map(|side| match side {
                        Expr::Name(name) if self.is_type_name(name) => Some(name),
                        _ => None,
                    });
                if let Some(name) = compared_type {
                    return Err(type_as_value(
                        name,
                        Some(format!(
                            "To test what a value is, write `isinstance(x, {name})`"
                        )),
                    ));
                }
            }
            _ => {}
        }
        let mut result = Ok(());
        for_each_child(expr, &mut |child, bound| {
            if result.is_err() {
                return;
            }
            if bound.is_empty() {
                result = if takes_a_type(expr, child) {
                    self.check_type_position(child, env)
                } else {
                    self.check_expr(child, env)
                };
            } else {
                // Comprehension targets and lambda parameters.
                let mut inner = env.clone();
                for name in bound {
                    inner.remove(name);
                }
                self.scopes.push(bound.iter().cloned().collect());
                result = self.check_expr(child, &inner);
                self.scopes.pop();
            }
        });
        result
    }

    /// Why `hasattr(x, "f")` / `getattr(x, "f")` is not needed, answered
    /// for this `x` where the source says what it is: a writer probes when
    /// unsure whether a field exists, and in Stone the type decides that.
    fn probe_message(&self, call: &Call, env: &Env) -> String {
        let probe = call.name.as_str();
        let subject = call.positional.first();
        let attr = match call.positional.get(1) {
            Some(Expr::String(attr)) => attr.as_str(),
            _ => "f",
        };
        let shown = subject.map(shown_expr).unwrap_or_else(|| "x".to_string());
        let opening = if probe == "hasattr" {
            "Stone has no `hasattr`: a value's fields are fixed by its type, so there is nothing to probe."
                .to_string()
        } else {
            format!(
                "Stone has no `getattr`: write the field, `{shown}.{attr}`. A value's fields are fixed by its type, so a field cannot be missing."
            )
        };
        let answer = match subject {
            // `report.outputs.verify`: None, or the stage's output= record.
            Some(Expr::Attribute { value, attr: stage })
                if matches!(value.as_ref(), Expr::Attribute { attr: outputs, .. } if outputs == "outputs") =>
            {
                let fields = self
                    .stage_output_record(stage)
                    .map(|ty| format!(" Otherwise it is a record of type {ty}, and {}", self.field_answer(&shown, &ty, attr)))
                    .unwrap_or_default();
                format!(
                    "`{shown}` is None when stage `{stage}` never returned a value: write `{shown} is not None`.{fields}"
                )
            }
            // `report.outputs`: one field per stage, None when it never returned.
            Some(Expr::Attribute { attr: outputs, .. }) if outputs == "outputs" => format!(
                "`{shown}` has a field for every stage of the workflow, whether or not the stage returned a value; a stage that never returned one holds None there. To ask whether `{attr}` returned a value, write `{shown}.{attr} is not None`."
            ),
            // `step.returned.outcome`: the record that stage returned, or
            // the error it raised.
            Some(Expr::Attribute { attr: outcome, .. }) if outcome == "outcome" => format!(
                "`{shown}` is the record the stage that sent the workflow back returned (its output= type), or, when that stage raised an error, the error's record (`type`, `message`). Ask which with `isinstance({shown}, R)`, R being that stage's output= type, before reading its fields; the summary next to it says what went wrong in either case."
            ),
            Some(Expr::Attribute { value, attr: which })
                if matches!(value.as_ref(), Expr::Name(name) if name == "step")
                    && matches!(which.as_str(), "returned" | "previous") =>
            {
                format!(
                    "`{shown}` is None or a value whose fields are fixed: `step.returned` is None unless the workflow came back to this stage, and then always has `outcome`, `summary`, `failed_stage`, `returned_to`, `round`, `max_returns`; `step.previous` is None on the first attempt and otherwise the value this stage returned last. Write `{shown} is not None`."
                )
            }
            Some(Expr::Name(name)) if name == "step" => {
                let has = crate::stone_workflow_check::STAGE_CONTEXT_FIELDS.contains(&attr);
                format!(
                    "`step` is the stage context, and its fields are fixed; those a stage body reads are goal, stage, attempt, max_attempts, previous, returned, stage_outputs. `{attr}` is {}one of its fields. An earlier stage's value is read under that stage's name when this stage lists it in inputs=.{}",
                    if has { "" } else { "not " },
                    if matches!(attr, "returned" | "previous") {
                        format!(" It is None when there is nothing to show: write `step.{attr} is not None`.")
                    } else {
                        String::new()
                    }
                )
            }
            Some(subject) => match self.known(subject, env).map(|known| known.kind) {
                Some(Kind::Record(ty)) => format!("`{shown}` holds a record of type {ty}, and {}", self.field_answer(&shown, &ty, attr)),
                Some(Kind::Optional(inner)) => match *inner {
                    Kind::Record(ty) => format!(
                        "`{shown}` is None or a record of type {ty}: write `{shown} is not None`. A {ty}'s {}",
                        self.field_answer(&shown, &ty, attr)
                    ),
                    _ => String::new(),
                },
                _ => String::new(),
            },
            None => String::new(),
        };
        let general = "To ask whether a value is there, write `x is not None`; to ask which record it is, `isinstance(x, R)`; for a dict key that may be missing, `\"k\" in d` or `d.get(\"k\")`.";
        if answer.is_empty() {
            format!("{opening} {general}")
        } else {
            format!("{opening} {answer}")
        }
    }

    /// `its fields are a, b: `x.f` is always there ...`, for record `ty`.
    fn field_answer(&self, shown: &str, ty: &str, attr: &str) -> String {
        let fields: Vec<String> = match self.facts.records.get(ty) {
            Some(record) => record.fields.iter().map(|field| field.name.clone()).collect(),
            None => host_record_fields(ty)
                .unwrap_or_default()
                .iter()
                .map(|field| field.to_string())
                .collect(),
        };
        if fields.is_empty() {
            "its fields are fixed by its type.".to_string()
        } else if fields.iter().any(|field| field == attr) {
            format!(
                "its fields are {}: `{shown}.{attr}` is always there. To ask whether it holds a value, write `{shown}.{attr} is not None`.",
                fields.join(", ")
            )
        } else {
            format!("its fields are {}: it has no `{attr}`.", fields.join(", "))
        }
    }

    /// The output= record of stage `stage` of a `workflow` block, from the
    /// function that stands for its value in later stages.
    fn stage_output_record(&self, stage: &str) -> Option<String> {
        let suffix = format!("_output_{stage}");
        self.facts.functions.iter().find_map(|(name, function)| {
            if !(name.starts_with("__stone_workflow_") && name.ends_with(suffix.as_str())) {
                return None;
            }
            match self.return_kind(function)? {
                Kind::Record(ty) => Some(ty),
                Kind::Optional(inner) => match *inner {
                    Kind::Record(ty) => Some(ty),
                    _ => None,
                },
                _ => None,
            }
        })
    }

    /// `get(x, ...)`, `x["key"]`, or `x.get(...)` where `x` is known to be
    /// text: a str has no keys, so the line always stops. The common case is
    /// a model answer asked for without `output=`.
    fn check_not_text(&self, subject: &Expr, read: &str, env: &Env) -> Result<(), ShellError> {
        let Some(known) = self.known(subject, env) else {
            return Ok(());
        };
        if known.kind != Kind::Str {
            return Ok(());
        }
        let shown = shown_expr(subject);
        let hint = if known.origin.contains(".ask(") {
            " To get fields from the model, declare a record class with them and ask for it: `class Answer(Record): ...`, then `model.ask(..., output=Answer)` returns an Answer, read as `answer.field`."
        } else {
            ""
        };
        Err(type_error(format!(
            "This line reads `{shown}` with {read} as if it were a dict, but `{shown}` holds {}; a str has no keys, so the program would stop here when the line runs.{hint}",
            known.shown()
        )))
    }

    /// Whether `name` here means the type: one of [`TYPE_NAMES`] that the
    /// program has not bound to something of its own.
    fn is_type_name(&self, name: &str) -> bool {
        self.check_names
            && TYPE_NAMES.contains(&name)
            && !self.is_local(name)
            && !self.facts.globals.contains(name)
    }

    /// An expression where the runtime reads a type: the second argument of
    /// `isinstance`, `output=` of `.ask()`, the function of `map`, and the
    /// right side of an alias (`Ids = list[str]`). Type names are read as
    /// types through `A | B`, `list[A]`, and a tuple or list of types;
    /// anything else in it is an ordinary expression.
    fn check_type_position(&mut self, expr: &Expr, env: &Env) -> Result<(), ShellError> {
        match expr {
            Expr::Name(name) if self.is_type_name(name) => Ok(()),
            Expr::BitOr { left, right } => {
                self.check_type_position(left, env)?;
                self.check_type_position(right, env)
            }
            Expr::Subscript { value, index }
                if matches!(value.as_ref(), Expr::Name(base)
                    if TYPE_CONSTRUCTORS.contains(&base.as_str()) && self.is_type_name(base)) =>
            {
                self.check_type_position(index, env)
            }
            Expr::Tuple(items) | Expr::List(items) => {
                for item in items {
                    self.check_type_position(item, env)?;
                }
                Ok(())
            }
            other => self.check_expr(other, env),
        }
    }

    fn check_name(&self, name: &str) -> Result<(), ShellError> {
        if !self.check_names
            || self.is_local(name)
            || self.facts.globals.contains(name)
            || is_ambient_name(name)
        {
            return Ok(());
        }
        // A stage of a `workflow` block with output=: its value is bound,
        // under the stage's name, only in stages that list it in inputs=.
        let stage_value = self.facts.functions.keys().any(|function| {
            function
                .strip_prefix("__stone_workflow_")
                .and_then(|rest| rest.split_once("_output_"))
                .is_some_and(|(_, stage)| stage == name)
        });
        let hint = match self.facts.locals_of.get(name) {
            _ if stage_value => format!(
                "`{name}` is the value of stage `{name}`, which declares output=. A stage reads it under that name only when it lists the stage in inputs=: add \"{name}\" to this stage's inputs=. An `ensure` line or a stage header cannot use it: a gate is fixed when the stage is declared, before any body runs"
            ),
            // The generated function of a `stage` block: the writer never
            // saw its name, and the usual place this goes wrong is a gate.
            Some(function) if function.starts_with("__stone_workflow_") => format!(
                "`{name}` is a variable of a stage's body. A stage body's variables are not visible outside it, and the stage's own `ensure` line and header cannot use them either: a gate is fixed when the stage is declared, before its body runs, so it can only name values that exist by then. To hand a value to a later stage, declare output=R on this stage and return an R; a later stage that lists this one in inputs= reads it under this stage's name"
            ),
            Some(function) => format!(
                "`{name}` is a variable of `{function}()`, and a function's variables are not visible outside it: return it from `{function}()` and pass it to the code that needs it"
            ),
            None => {
                let mut candidates = self
                    .scopes
                    .iter()
                    .flatten()
                    .cloned()
                    .chain(self.facts.globals.iter().map(|name| name.to_string()))
                    .collect::<Vec<_>>();
                candidates.sort();
                candidates.dedup();
                match crate::stone_correction::nearest_names(name, &candidates).as_slice() {
                    [] => "Assign it before this line, pass it in as a parameter, or import it"
                        .to_string(),
                    nearest => format!(
                        "Did you mean {}? Otherwise assign it before this line, pass it in as a parameter, or import it",
                        nearest
                            .iter()
                            .map(|candidate| format!("`{candidate}`"))
                            .collect::<Vec<_>>()
                            .join(" or ")
                    ),
                }
            }
        };
        Err(type_error(format!(
            "unknown name `{name}`: nothing this code can see defines it: no assignment, parameter, `def`, or import, and no value kept from an earlier call in this session (open files and other handles are not kept). {hint}"
        )))
    }

    /// `shown.attr` on a value known to be a record: the class must declare
    /// the field. A host result is checked only when its fields are fixed
    /// (`host_record_fields`).
    fn check_field(&self, known: &Known, shown: &str, attr: &str) -> Result<(), ShellError> {
        let Kind::Record(ty) = &known.kind else {
            return Ok(());
        };
        // The classes the value may be: the members of a union, or one.
        let classes: Vec<&str> = match self.facts.unions.get(ty.as_str()) {
            Some(members) => members.clone(),
            None => vec![ty.as_str()],
        };
        let mut fields: Vec<&str> = Vec::new();
        for class in classes {
            let declared: Vec<&str> = match self.facts.records.get(class) {
                Some(record) => record.fields.iter().map(|field| field.name.as_str()).collect(),
                // A host result whose fields are fixed; any other host result
                // is not checked.
                None => match host_record_fields(class) {
                    Some(host) => host.to_vec(),
                    None => return Ok(()),
                },
            };
            for field in declared {
                if field == attr {
                    return Ok(());
                }
                if !fields.contains(&field) {
                    fields.push(field);
                }
            }
        }
        let fields = if fields.is_empty() {
            "none".to_string()
        } else {
            fields.join(", ")
        };
        Err(type_error(format!(
            "`{shown}.{attr}`: `{shown}` holds {}, and record `{ty}` has no field `{attr}`; its fields are: {fields}",
            known.shown()
        )))
    }

    fn check_call(&self, call: &Call, env: &Env) -> Result<(), ShellError> {
        if self.is_local(&call.name) {
            return Ok(());
        }
        if let Some(record) = self.facts.records.get(call.name.as_str()) {
            return self.check_constructor(call, record, env);
        }
        if let Some(function) = self.facts.functions.get(call.name.as_str()) {
            return self.check_arguments(call, function, env);
        }
        Ok(())
    }

    /// The rules of a call to a user function (`invoke_function_frame`).
    fn check_arguments(
        &self,
        call: &Call,
        function: &FunctionDef,
        env: &Env,
    ) -> Result<(), ShellError> {
        let name = &call.name;
        let params = &function.params;
        let signature = || {
            format!(
                "`def {name}({})`",
                params
                    .iter()
                    .map(|param| param.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        if call.positional.len() > params.len() {
            return Err(type_error(format!(
                "{name}() accepts at most {} positional argument(s), got {}; it is {}",
                params.len(),
                call.positional.len(),
                signature()
            )));
        }
        let mut supplied: Vec<Option<&Expr>> = vec![None; params.len()];
        for (index, value) in call.positional.iter().enumerate() {
            supplied[index] = Some(value);
        }
        for (keyword, value) in &call.named {
            let Some(index) = params.iter().position(|param| param.name == *keyword) else {
                let available = params
                    .iter()
                    .map(|param| param.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(type_error(format!(
                    "{name}() got unexpected keyword argument `{keyword}`; accepted parameters: {available}"
                )));
            };
            if supplied[index].is_some() {
                return Err(type_error(format!(
                    "{name}() got multiple values for argument `{keyword}`; it is {}",
                    signature()
                )));
            }
            supplied[index] = Some(value);
        }
        for (param, argument) in params.iter().zip(supplied) {
            let Some(argument) = argument else {
                if param.default.is_none() {
                    return Err(type_error(format!(
                        "{name}() missing required argument `{}`; it is {}. Pass `{}`, or give the parameter a default in the definition",
                        param.name,
                        signature(),
                        param.name
                    )));
                }
                continue;
            };
            let Some(known) = self.known(argument, env) else {
                continue;
            };
            let mismatch = stone_type_mismatch(&known.kind, param.ty)
                || param
                    .check
                    .as_ref()
                    .is_some_and(|check| self.type_mismatch(&known.kind, check));
            if mismatch {
                let expected = match &param.check {
                    Some(check) => type_text(check),
                    None => stone_type_text(param.ty).to_string(),
                };
                return Err(type_error(format!(
                    "{name}() argument `{}` expected {expected}, got {}{}",
                    param.name,
                    known.shown(),
                    record_hint(&known.kind, param.check.as_ref(), self.facts)
                )));
            }
        }
        Ok(())
    }

    /// The rules of a record constructor (`stone_records::construct`).
    fn check_constructor(&self, call: &Call, record: &RecordDef, env: &Env) -> Result<(), ShellError> {
        let name = &record.name;
        let fields = &record.fields;
        let field_names = || {
            if fields.is_empty() {
                return "none".to_string();
            }
            fields
                .iter()
                .map(|field| field.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        if call.positional.len() > fields.len() {
            return Err(type_error(format!(
                "{name}() takes {} field value(s) but {} positional argument(s) were given; its fields are: {}",
                fields.len(),
                call.positional.len(),
                field_names()
            )));
        }
        let mut supplied: Vec<Option<&Expr>> = vec![None; fields.len()];
        for (index, value) in call.positional.iter().enumerate() {
            supplied[index] = Some(value);
        }
        for (keyword, value) in &call.named {
            let Some(index) = fields.iter().position(|field| field.name == *keyword) else {
                return Err(type_error(format!(
                    "{name}() got an unexpected field `{keyword}`; its fields are: {}",
                    field_names()
                )));
            };
            if supplied[index].is_some() {
                return Err(type_error(format!("{name}() got field `{keyword}` more than once")));
            }
            supplied[index] = Some(value);
        }
        let missing = fields
            .iter()
            .zip(&supplied)
            .filter(|(field, value)| value.is_none() && field.default.is_none())
            .map(|(field, _)| field.name.as_str())
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Err(type_error(format!(
                "{name}() is missing required field(s): {}",
                missing.join(", ")
            )));
        }
        for (field, argument) in fields.iter().zip(supplied) {
            let Some(known) = argument.and_then(|argument| self.known(argument, env)) else {
                continue;
            };
            if self.type_mismatch(&known.kind, &field.ty) {
                return Err(type_error(format!(
                    "{name}() field {}: expected {}, got {}{}",
                    field.name,
                    type_text(&field.ty),
                    known.shown(),
                    record_hint(&known.kind, Some(&field.ty), self.facts)
                )));
            }
        }
        Ok(())
    }

    /// True when no value of `kind` is accepted where `ty` is declared
    /// (`stone_records::check`). False whenever that is not certain.
    fn type_mismatch(&self, kind: &Kind, ty: &TypeExpr) -> bool {
        if let Kind::Optional(inner) = kind {
            return self.type_mismatch(inner, ty) || self.type_mismatch(&Kind::None, ty);
        }
        match ty {
            TypeExpr::Any | TypeExpr::Literal(_) => false,
            TypeExpr::Str => *kind != Kind::Str,
            TypeExpr::Int => *kind != Kind::Int,
            TypeExpr::Float => !matches!(kind, Kind::Int | Kind::Float),
            TypeExpr::Bool => *kind != Kind::Bool,
            TypeExpr::None => *kind != Kind::None,
            TypeExpr::List(_) => *kind != Kind::List,
            TypeExpr::Dict(_) => *kind != Kind::Dict,
            TypeExpr::Union(members) => members.iter().all(|member| self.type_mismatch(kind, member)),
            TypeExpr::Model => true,
            TypeExpr::Named(name) => self.named_mismatch(kind, name),
        }
    }

    /// A value of `kind` where the record class, record union, or host
    /// result type `name` is declared. Any other name (an alias, a type an
    /// earlier call in the session defined) is not checked.
    fn named_mismatch(&self, kind: &Kind, name: &str) -> bool {
        let expected: Vec<&str> = if let Some(members) = self.facts.unions.get(name) {
            members.clone()
        } else if self.facts.records.contains_key(name) || HOST_RECORD_TYPES.contains(&name) {
            vec![name]
        } else {
            return false;
        };
        match kind {
            // The value is one of these classes; it fits when any of them
            // is expected.
            Kind::Record(actual) => {
                let actual: Vec<&str> = match self.facts.unions.get(actual.as_str()) {
                    Some(members) => members.clone(),
                    None => vec![actual.as_str()],
                };
                actual.iter().all(|class| !expected.contains(class))
            }
            _ => true,
        }
    }
}

/// True when no value of `kind` passes a simple annotation
/// (`ensure_runtime_type`). `dict` accepts a record's plain form, and the
/// attempt types are not values this pass knows.
fn stone_type_mismatch(kind: &Kind, ty: StoneType) -> bool {
    if let Kind::Optional(inner) = kind {
        return stone_type_mismatch(inner, ty) || stone_type_mismatch(&Kind::None, ty);
    }
    match ty {
        StoneType::Str => *kind != Kind::Str,
        StoneType::Int => *kind != Kind::Int,
        StoneType::Float => !matches!(kind, Kind::Int | Kind::Float),
        StoneType::Bool => *kind != Kind::Bool,
        StoneType::List => *kind != Kind::List,
        StoneType::None => *kind != Kind::None,
        StoneType::Record => !matches!(kind, Kind::Dict | Kind::Record(_)),
        _ => false,
    }
}

fn stone_type_text(ty: StoneType) -> &'static str {
    match ty {
        StoneType::Str => "str",
        StoneType::Int => "int",
        StoneType::Float => "float",
        StoneType::Bool => "bool",
        StoneType::List => "list",
        StoneType::None => "None",
        StoneType::Record => "dict",
        _ => "Any",
    }
}

fn type_text(ty: &TypeExpr) -> String {
    match ty {
        TypeExpr::Any => "Any".to_string(),
        TypeExpr::Str => "str".to_string(),
        TypeExpr::Int => "int".to_string(),
        TypeExpr::Float => "float".to_string(),
        TypeExpr::Bool => "bool".to_string(),
        TypeExpr::None => "None".to_string(),
        TypeExpr::List(element) => match element.as_ref() {
            TypeExpr::Any => "list".to_string(),
            element => format!("list[{}]", type_text(element)),
        },
        TypeExpr::Dict(element) => match element.as_ref() {
            TypeExpr::Any => "dict".to_string(),
            element => format!("dict[str, {}]", type_text(element)),
        },
        TypeExpr::Literal(values) => format!(
            "Literal[{}]",
            values
                .iter()
                .map(|value| match value {
                    LiteralValue::Str(text) => format!("{text:?}"),
                    LiteralValue::Int(number) => number.to_string(),
                    LiteralValue::Bool(true) => "True".to_string(),
                    LiteralValue::Bool(false) => "False".to_string(),
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
        TypeExpr::Union(members) => members.iter().map(type_text).collect::<Vec<_>>().join(" | "),
        TypeExpr::Named(name) => name.clone(),
        TypeExpr::Model => "Model".to_string(),
    }
}

fn return_text(function: &FunctionDef) -> String {
    match &function.return_check {
        Some(check) => type_text(check),
        None => stone_type_text(function.return_type).to_string(),
    }
}

/// The fix for a dict passed where a record is declared, as the runtime
/// gives it.
/// The kind of a host record field whose kind is the same for every value
/// the runtime builds, with how it is known. Only `TestRun` (built in one
/// place, `test_run_record`) is listed.
fn host_field_kind(ty: &str, attr: &str) -> Option<(Kind, &'static str)> {
    if ty != "TestRun" {
        return None;
    }
    let kind = match attr {
        "ok" | "timed_out" | "complete" => Kind::Bool,
        "passed" | "failed" | "skipped" | "xfailed" => Kind::Int,
        "runner" | "output" => Kind::Str,
        "passed_tests" | "failed_tests" | "skipped_tests" | "not_run_tests" | "command" => Kind::List,
        "problem" => {
            return Some((
                Kind::Optional(Box::new(Kind::Str)),
                "`TestRun.problem` is None when the run is ok; write `t.problem or \"\"` where text is needed",
            ))
        }
        _ => return None,
    };
    Some((kind, "a TestRun field"))
}

fn record_hint(kind: &Kind, expected: Option<&TypeExpr>, facts: &Facts) -> String {
    match (kind, expected) {
        (Kind::Dict, Some(TypeExpr::Named(name))) if facts.records.contains_key(name.as_str()) => {
            format!("; build the record with `{name}(field=value, ...)`")
        }
        _ => String::new(),
    }
}

/// `fix` or `fix.report`, for a message; `value` for anything else.
/// Whether `child`, an argument of `parent`, is read as a type.
fn takes_a_type(parent: &Expr, child: &Expr) -> bool {
    let is = |argument: Option<&Expr>| argument.is_some_and(|argument| std::ptr::eq(argument, child));
    match parent {
        Expr::Call(call) if call.name == "isinstance" => is(call.positional.get(1)),
        // `map(str, items)` converts each item; the runtime knows these by name.
        Expr::Call(call) if call.name == "map" => {
            is(call.positional.first())
                && matches!(child, Expr::Name(name) if matches!(name.as_str(), "str" | "int" | "float"))
        }
        Expr::MethodCall { method, named, .. } if method == "ask" => is(named
            .iter()
            .find(|(keyword, _)| keyword == "output")
            .map(|(_, value)| value)),
        _ => false,
    }
}

/// Where a value returned by one of the program's functions got its type.
/// A `workflow` block binds each stage input through a generated function
/// (`__stone_workflow_0_output_locate`); name the stage instead.
fn return_origin(name: &str, function: &FunctionDef) -> String {
    let stage = name
        .strip_prefix("__stone_workflow_")
        .and_then(|rest| rest.split_once("_output_"))
        .map(|(_, stage)| stage);
    match stage {
        Some(stage) => format!(
            "it is the output of stage `{stage}`, declared `output={}`",
            return_text(function)
        ),
        None => format!(
            "`{name}()` is annotated to return {}",
            return_text(function)
        ),
    }
}

fn type_as_value(name: &str, hint: Option<String>) -> ShellError {
    let hint = hint.unwrap_or_else(|| {
        let record = "to say what fields a value has, declare a record class (`class Answer(Record):` with fields such as `path: str`)";
        // The names that are also conversion functions.
        if matches!(name, "str" | "int" | "float" | "bool" | "list" | "dict" | "tuple" | "set") {
            format!(
                "To convert a value call it (`{name}(x)`, or `lambda x: {name}(x)` where a function is wanted); {record}"
            )
        } else {
            let mut record = record.to_string();
            record[..1].make_ascii_uppercase();
            record
        }
    });
    type_error(format!(
        "`{name}` is a type, and this line uses it as a value. Stone has no value for a type name, so the program would stop here when the line runs. A type is read as a type in an annotation (`path: str`), in `isinstance(x, str)`, in an alias (`Ids = list[str]`), and as `output=` of `.ask()`. {hint}"
    ))
}

/// `stat(p) is None`: a host builtin returns its record or raises.
fn never_none(value: &Expr, ty: &str) -> ShellError {
    let shown = shown_expr(value);
    let hint = if ty == "FileStat" {
        "stat() raises FileNotFoundError for a missing path. To test whether a path exists, write `exists(path)`, which returns True or False".to_string()
    } else {
        "Read the record's fields to see how it went (a command's `ok` or `exit_code`); an error it cannot recover from is raised, and try/except catches it".to_string()
    };
    type_error(format!(
        "`{shown}` is a {ty} record and is never None, so comparing it with None cannot tell anything. {hint}"
    ))
}

/// `.ask(output={{"path": str}})`: `output=` takes a type. The message shows
/// the class to declare, with the fields the dict lists.
fn dict_as_output(fields: &[(String, Expr)]) -> ShellError {
    let typed = fields
        .iter()
        .map(|(field, value)| {
            let is_name = field.chars().all(|c| c.is_alphanumeric() || c == '_')
                && field.chars().next().is_some_and(|c| !c.is_numeric());
            let ty = shown_type(value)?;
            is_name.then(|| format!("    {field}: {ty}"))
        })
        .collect::<Option<Vec<_>>>()
        .filter(|lines| !lines.is_empty());
    let (class, read) = match (&typed, fields.first()) {
        (Some(lines), Some((first, _))) => (
            format!("class Answer(Record):\n{}", lines.join("\n")),
            format!(" The answer is then a record: read `answer.{first}`, not `answer[\"{first}\"]`."),
        ),
        _ => ("class Answer(Record):\n    path: str\n    lines: list[str]".to_string(), String::new()),
    };
    type_error(format!(
        "`output=` of `.ask()` takes a type, not a dict: a dict that lists fields is not a type in Stone, so this call would fail when it runs. Declare a record class with the fields, above the code that uses it, and pass the class:\n\n{class}\n\n... .ask(..., output=Answer){read}"
    ))
}

fn shown_expr(expr: &Expr) -> String {
    match expr {
        Expr::Name(name) => name.clone(),
        Expr::Attribute { value, attr } => format!("{}.{attr}", shown_expr(value)),
        Expr::Call(call) => format!("{}(...)", call.name),
        _ => "value".to_string(),
    }
}

fn type_error(detail: String) -> ShellError {
    ShellError::Generic(
        GenericError::new_internal("Stone admission error", detail)
            .with_code("stone_admission_error")
            .with_help("Correct the source before evaluating it; no Stone statement was run."),
    )
}

#[cfg(test)]
mod tests {
    use crate::stone_admission::validate_program;
    use crate::stone_ast::{error_location_of, lower_source};
    use nu_protocol::ShellError;

    fn check_in_session(source: &str, session: &[&str]) -> Result<(), String> {
        let program = lower_source(source).expect("lower");
        let session = session.iter().map(|name| name.to_string()).collect::<Vec<_>>();
        validate_program(&program, &session).map_err(|error| match error {
            ShellError::Generic(error) => {
                let line = error_location_of(&error)
                    .map(|frame| frame["line"].to_string())
                    .unwrap_or_else(|| "?".to_string());
                format!("{} [{}] line {line}: {}", error.code, error.help.clone().unwrap_or_default(), error.msg)
            }
            other => format!("{other:?}"),
        })
    }

    fn check(source: &str) -> Result<(), String> {
        check_in_session(source, &[])
    }

    fn assert_rejected(cases: &[(&str, &str)]) {
        for (source, needle) in cases {
            let error = check(source).expect_err(source);
            assert!(
                error.starts_with("stone_admission_error") && error.contains(needle),
                "{source}\n  expected: {needle}\n  got: {error}"
            );
        }
    }

    fn assert_accepted(cases: &[&str]) {
        for source in cases {
            check(source).unwrap_or_else(|error| panic!("{source}\n  {error}"));
        }
    }

    const TYPES: &str = "class Fix(Record):\n    files: list[str]\n    why: str = \"\"\n\nclass Evidence(Record):\n    snippets: list[str]\n    fix: Fix\n\n";

    #[test]
    fn a_field_probe_is_answered_with_what_the_value_holds() {
        let workflow = "class Verdict(Record):\n    problems: list[str]\n\nworkflow task:\n    stage verify(goal=\"v\", output=Verdict):\n        return Verdict(problems=[])\n\nreport = workflow_run(task)\n";
        assert_rejected(&[
            (
                &format!("{workflow}ok = hasattr(report.outputs, \"verify\")\n"),
                "To ask whether `verify` returned a value, write `report.outputs.verify is not None`",
            ),
            (
                &format!("{workflow}ok = hasattr(report.outputs.verify, \"problems\")\n"),
                "Otherwise it is a record of type Verdict, and its fields are problems: `report.outputs.verify.problems` is always there",
            ),
            (
                &format!("{workflow}x = getattr(report.outputs.verify, \"notes\", [])\n"),
                "Stone has no `getattr`: write the field, `report.outputs.verify.notes`",
            ),
            (
                &format!("{TYPES}f = Fix(files=[])\nok = hasattr(f, \"reason\")\n"),
                "`f` holds a record of type Fix, and its fields are files, why: it has no `reason`",
            ),
            (
                "def go(step):\n    return hasattr(step.returned.outcome, \"problems\")\n",
                "Ask which with `isinstance(step.returned.outcome, R)`",
            ),
            (
                "def go(step):\n    return hasattr(step, \"inputs\")\n",
                "`inputs` is not one of its fields",
            ),
            (
                "def go(step):\n    return hasattr(step.returned, \"outcome\")\n",
                "Write `step.returned is not None`",
            ),
            ("def go(x):\n    return hasattr(x, \"y\")\n", "to ask which record it is, `isinstance(x, R)`"),
        ]);
        // A program's own `hasattr` is its own.
        assert_accepted(&["def hasattr(x, name):\n    return False\n\nok = hasattr(1, \"y\")\n"]);
    }

    #[test]
    fn a_type_name_used_as_a_value_is_rejected_before_the_run() {
        assert_rejected(&[
            ("fields = {\"path\": str}", "`str` is a type, and this line uses it as a value"),
            ("kinds = [int, float]", "`int` is a type"),
            ("fields = {\"lines\": list[str]}", "`list` is a type"),
            ("Text = str", "`str` is a type"),
            ("def show(kind):\n    return kind\nshow(dict)", "line 3: `dict` is a type"),
            ("names = sorted([\"b\"], key=str)", "`lambda x: str(x)` where a function is wanted"),
            ("x = 1\nsame = type(x) == int", "write `isinstance(x, int)`"),
            ("shapes = [Optional[int]]", "`Optional` is a type, and this line uses it as a value"),
            // `output=` takes a type; the message writes the class out.
            (
                "def plan():\n    return model.ask(\"q\", output={\"cmd\": list[str], \"expect_fail\": bool})",
                "class Answer(Record):\n    cmd: list[str]\n    expect_fail: bool\n\n... .ask(..., output=Answer) The answer is then a record: read `answer.cmd`",
            ),
            (
                "def plan():\n    return model.ask(\"q\", output={\"the path\": \"str\"})",
                "`output=` of `.ask()` takes a type, not a dict",
            ),
        ]);
        assert_accepted(&[
            "x = 1\nprint(isinstance(x, int), isinstance(x, (int, float)), isinstance(x, [str, bool]), isinstance(x, str | None))",
            "print(list(map(str, [1, 2])), list(map(int, [\"1\"])))",
            "Ids = list[str]\nMaybe = str | None\nKind = Literal[\"a\", \"b\"]\nPair = dict[str, int]\nEither = Union[str, int]\nOpt = Optional[float]",
            "def f(path: str, tags: list[str] | None = None) -> dict:\n    return {\"path\": str(path), \"n\": int(\"3\")}",
            "def ask():\n    return [model.ask(\"q\", output=str), model.ask(\"q\", output=list[str]), model.ask(\"q\", output=Fix | None)]",
            // The program's own binding of the name is an ordinary value.
            "list = [1, 2]\nprint(list)\ndef f(str):\n    return {\"s\": str}",
        ].map(|source| format!("{TYPES}{source}")).each_ref().map(String::as_str));
        // So is a value an earlier call in the session left under the name.
        check_in_session("print({\"kept\": set})", &["set"]).expect("a session value");
    }

    #[test]
    fn percent_formatting_of_a_string_is_rejected_before_the_run() {
        assert_rejected(&[
            ("kind = \"x\"\nprompt = \"Use the conventions for: %s.\" % kind", "Stone has no `%` formatting of strings"),
            ("n = 3\nline = f\"{n} of %d\" % n", "Write an f-string instead"),
        ]);
        assert_accepted(&["n = 7\nprint(n % 2, -7 % 2)", "def f(x):\n    return x % 3"]);
    }

    #[test]
    fn a_host_record_compared_with_none_is_rejected_before_the_run() {
        assert_rejected(&[
            (
                "has_django = stat(\"/testbed/tests/runtests.py\") is not None",
                "`stat(...)` is a FileStat record and is never None, so comparing it with None cannot tell anything. stat() raises FileNotFoundError for a missing path. To test whether a path exists, write `exists(path)`",
            ),
            ("def f(p):\n    info = stat(p)\n    if info == None:\n        return 0\n    return 1", "`info` is a FileStat record and is never None"),
            ("ok = None is run([\"true\"])", "`run(...)` is a RunResult record and is never None, so comparing it with None cannot tell anything. Read the record's fields"),
        ]);
        assert_accepted(&[
            "has_django = exists(\"/testbed/tests/runtests.py\")",
            "def f(x):\n    return x is None",
            "r = run([\"true\"])\nprint(r.ok is True, r.exit_code != 0)",
        ]);
    }

    #[test]
    fn a_text_answer_read_as_a_dict_is_rejected_before_the_run() {
        assert_rejected(&[
            (
                "ans = model.ask(\"edits?\")\nedits = get(ans, \"edits\", [])",
                "This line reads `ans` with get(...) as if it were a dict, but `ans` holds a str (`.ask(...)` without output= returns the reply text)",
            ),
            (
                "ans = model.ask(\"edits?\", system=\"JSON only\")\nprint(ans[\"edits\"])",
                "reads `ans` with [\"...\"] as if it were a dict",
            ),
            (
                "def f():\n    ans = model.ask(\"q\")\n    if ans is None:\n        return []\n    return ans.get(\"x\")",
                "reads `ans` with .get() as if it were a dict",
            ),
        ]);
        assert_accepted(&[
            // Parsed first, or typed with output=: not text.
            "ans = model.ask(\"q\")\nans = json_loads(ans)\nprint(get(ans, \"x\"))",
            "class A(Record):\n    x: str\nans = model.ask(\"q\", output=A)\nprint(ans.x)",
            "ans = model.ask(\"q\")\nparsed = json_loads(ans)\nprint(parsed[\"x\"], ans.strip())",
        ]);
    }

    #[test]
    fn a_test_run_problem_where_text_is_required_is_rejected_before_the_run() {
        assert_rejected(&[(
            "class Baseline(Record):\n    notes: str\nb = run_tests([\"pytest\"], runner=\"pytest\")\nx = Baseline(notes=b.problem)",
            "Baseline() field notes: expected str, got a str or None (`TestRun.problem` is None when the run is ok; write `t.problem or \"\"` where text is needed)",
        )]);
        assert_accepted(&[
            "class Baseline(Record):\n    notes: str | None\nb = run_tests([\"pytest\"], runner=\"pytest\")\nx = Baseline(notes=b.problem)",
            "class Baseline(Record):\n    notes: Optional[str]\n    failed: list[str]\n    passed: int\nb = run_tests([\"pytest\"], runner=\"pytest\")\nx = Baseline(notes=b.problem, failed=b.failed_tests, passed=b.passed)",
            "class Baseline(Record):\n    notes: str\nb = run_tests([\"pytest\"], runner=\"pytest\")\nx = Baseline(notes=b.problem or \"\")",
        ]);
    }

    #[test]
    fn a_helper_that_always_returns_one_record_passes_its_type_on() {
        let runner = "def run_for(kind, targets):\n    if kind == \"django\":\n        return run_tests([\"python\", \"tests/runtests.py\"] + targets, runner=\"django\")\n    return run_tests([\"pytest\"] + targets, runner=\"pytest\")\n";
        assert_rejected(&[
            (
                &format!("{runner}class Baseline(Record):\n    notes: str\nb = run_for(\"x\", [])\nx = Baseline(notes=b.problem)"),
                "Baseline() field notes: expected str, got a str or None",
            ),
            (
                &format!("{runner}print(run_for(\"x\", []).stderr)"),
                "record `TestRun` has no field `stderr`",
            ),
        ]);
        assert_accepted(&[
            // A path that falls off the end, a mix of records, or a value
            // that is not a visible record leaves the result unknown.
            "def f(k):\n    if k:\n        return run_tests([\"pytest\"], runner=\"pytest\")\nprint(f(1).stderr)",
            "def f(k):\n    if k:\n        return run([\"ls\"])\n    return run_tests([\"pytest\"], runner=\"pytest\")\nprint(f(1).stderr)",
            "def f(k):\n    if k:\n        return {\"stderr\": \"\"}\n    return run_tests([\"pytest\"], runner=\"pytest\")\nprint(f(1).stderr)",
            // Not followed through a second unannotated function.
            "def f():\n    return run_tests([\"pytest\"], runner=\"pytest\")\ndef g():\n    return f()\nprint(g().stderr)",
        ]);
    }

    #[test]
    fn a_misspelled_field_of_a_test_run_or_file_stat_is_rejected_before_the_run() {
        assert_rejected(&[
            (
                "t = run_tests([\"pytest\"], runner=\"pytest\")\nprint(t.error_count)",
                "record `TestRun` has no field `error_count`; its fields are: ok, runner, command, exit_code, timed_out, complete, passed, failed",
            ),
            ("print(stat(\"a.txt\").bytes)", "record `FileStat` has no field `bytes`; its fields are: path, type"),
        ]);
        assert_accepted(&[
            "t = run_tests([\"pytest\"], runner=\"pytest\")\nprint(t.failed, t.failed_tests, t.output, t.problem)",
            "print(stat(\"a.txt\").size)",
            // A command result's fields vary with how it ended; not checked.
            "r = run([\"true\"])\nprint(r.explanation)",
        ]);
    }

    #[test]
    fn a_read_of_an_undefined_name_is_rejected_before_the_run() {
        assert_rejected(&[
            // In a function that is never called, after an effect.
            ("def child():\n    return undefined_name + 1\nrun([\"true\"])", "line 2: unknown name `undefined_name`"),
            ("print(total)", "unknown name `total`"),
            ("items = [1]\nprint(itms)", "Did you mean `items`?"),
            // Another function's variable.
            (
                "def explore():\n    found = [1]\n    return 1\ndef fix():\n    return found\n",
                "`found` is a variable of `explore()`",
            ),
            // A stage body's variable named in the stage's own gate: the
            // message speaks of the stage, not of the generated function.
            (
                "workflow task:\n    stage verify(goal=\"v\"):\n        cmd = [\"true\"]\n        return run(cmd)\n        ensure command_succeeded(cmd)\n",
                "`cmd` is a variable of a stage's body",
            ),
            ("d[\"k\"] = 1", "unknown name `d`"),
            ("f = lambda x: x + y", "unknown name `y`"),
            ("xs = [a for a in range(3) if a > b]", "unknown name `b`"),
            ("def f(x=missing):\n    return x", "unknown name `missing`"),
            ("print(f\"{who}\")", "unknown name `who`"),
        ]);
    }

    #[test]
    fn names_that_something_binds_are_accepted() {
        assert_accepted(&[
            // Module variables, defined after the function that reads them.
            "def f():\n    return LIMIT + 1\nLIMIT = 3\nemit(f())",
            // Parameters, loop variables, with and except targets, nested defs.
            "def f(a, b=1):\n    for i, j in enumerate([a]):\n        b += i + j\n    try:\n        fail(\"x\")\n    except Exception as error:\n        b = str(error)\n    def inner():\n        return a\n    return [b, inner]",
            // Closures, lambdas, comprehensions.
            "def outer(n):\n    def inner(m):\n        return n + m\n    return [inner(k) for k in range(n) if k]\nf = lambda x, y: x + y\nemit({k: v for k, v in [[1, 2]]})",
            // Assigned in one branch only: the runtime decides.
            "if len([1]) > 0:\n    x = 1\nprint(x)",
            // Builtins, types, error types, the model, JSON spellings.
            // Type names stand where a type is read; as values they are
            // rejected (see `a_type_name_used_as_a_value_is_rejected_before_the_run`).
            "class Plan(Record):\n    steps: list[str]\nMaybePlan = Optional[Plan]\nKind = Literal[\"a\"]\ndef f(v):\n    if isinstance(v, (str, int, RunResult, Plan, ValueError)):\n        return model.ask(\"q\", output=list[Plan])\n    return [true, false, null]",
            // A record class defined inside a function, used there and in
            // another function: the class statement registers it when it runs.
            "def plan():\n    class Step(Record):\n        text: str\n    return model.ask(\"q\", output=Step)\ndef other(s):\n    return isinstance(s, Step)",
            // An unknown call keeps its own message.
            "x = 1\nx += 1\nemit(x)",
        ]);
        // What an earlier call in the session bound.
        check_in_session("emit(rows)", &["rows"]).expect("session name");
        let error = check("emit(rows)").expect_err("no session");
        assert!(error.contains("unknown name `rows`"), "{error}");
    }

    #[test]
    fn a_field_the_record_class_does_not_have_is_rejected_before_the_run() {
        let cases = [
            ("def f(pack: Evidence):\n    return pack.passages[0]\n", "`pack.passages`: `pack` holds a record of type Evidence (its annotation says `pack: Evidence`), and record `Evidence` has no field `passages`; its fields are: snippets, fix"),
            ("fix = Fix(files=[])\nemit(fix.reason)", "record `Fix` has no field `reason`; its fields are: files, why"),
            ("def f(m):\n    fix = m.ask(\"q\", output=Fix)\n    return fix.file", "`.ask(output=Fix)` returns one"),
            // Through a declared field, and on assignment.
            ("def f(pack: Evidence):\n    return pack.fix.reason", "`pack.fix.reason`"),
            ("fix = Fix(files=[])\nfix.reason = \"x\"", "record `Fix` has no field `reason`"),
            // The result of a function annotated to return a record.
            ("def make() -> Fix:\n    return Fix(files=[])\nemit(make().reason)", "`make()` is annotated to return Fix"),
            ("def make() -> Fix:\n    return Fix(files=[])\nfix = make()\nemit(fix.reason)", "record `Fix` has no field `reason`"),
        ];
        for (body, needle) in cases {
            assert_rejected(&[(&format!("{TYPES}{body}"), needle)]);
        }
        // A union: the field must be in no member.
        assert_rejected(&[(
            "class A(Record):\n    kind: Literal[\"a\"]\n    x: int\nclass B(Record):\n    kind: Literal[\"b\"]\n    y: int\nU = A | B\ndef f(m):\n    u = m.ask(\"q\", output=U)\n    return u.z",
            "record `U` has no field `z`; its fields are: kind, x, y",
        )]);
    }

    #[test]
    fn fields_are_left_alone_when_the_record_is_not_certain() {
        let cases = [
            "def f(pack: Evidence):\n    return [pack.snippets, pack.fix.files, pack.fix.why]",
            // Reassigned, so it may hold anything.
            "def f(pack: Evidence):\n    pack = other(pack)\n    return pack.passages\ndef other(p):\n    return p",
            "fix = Fix(files=[])\nif len(fix.files) == 0:\n    fix = run([\"true\"])\nemit(fix.stdout)",
            // Unannotated, a host result, a loop variable.
            "def f(pack):\n    return pack.passages",
            "r = run([\"true\"])\nemit(r.whatever)",
            "fix = Fix(files=[])\nemit([fix.reason for fix in [{}]])",
        ];
        for body in cases {
            assert_accepted(&[&format!("{TYPES}{body}")]);
        }
        assert_accepted(&[
            "class A(Record):\n    kind: Literal[\"a\"]\n    x: int\nclass B(Record):\n    kind: Literal[\"b\"]\n    y: int\nU = A | B\ndef f(m):\n    u = m.ask(\"q\", output=U)\n    return [u.kind, u.x, u.y]",
        ]);
    }

    #[test]
    fn a_call_with_the_wrong_arguments_is_rejected_before_the_run() {
        let functions = "def fix(understanding, attempts, note=\"\"):\n    return understanding\n";
        let cases = [
            ("print(\"effect\")\nfix(\"u\")", "line 4: fix() missing required argument `attempts`; it is `def fix(understanding, attempts, note)`"),
            ("fix(\"u\", 1, \"n\", 4)", "fix() accepts at most 3 positional argument(s), got 4"),
            ("fix(\"u\", attempt=1)", "fix() got unexpected keyword argument `attempt`; accepted parameters: understanding, attempts, note"),
            ("fix(\"u\", 1, understanding=\"v\")", "fix() got multiple values for argument `understanding`"),
            // Inside a function that is never called.
            ("def main():\n    return fix()", "line 4: fix() missing required argument `understanding`"),
        ];
        for (body, needle) in cases {
            assert_rejected(&[(&format!("{functions}{body}"), needle)]);
        }
        let cases = [
            ("Fix()", "Fix() is missing required field(s): files"),
            ("Fix(files=[], reason=\"x\")", "Fix() got an unexpected field `reason`; its fields are: files, why"),
            ("Fix([], \"w\", 3)", "Fix() takes 2 field value(s) but 3 positional argument(s) were given"),
            ("Fix([], files=[])", "Fix() got field `files` more than once"),
        ];
        for (body, needle) in cases {
            assert_rejected(&[(&format!("{TYPES}{body}"), needle)]);
        }
    }

    #[test]
    fn calls_the_pass_cannot_resolve_are_left_alone() {
        assert_accepted(&[
            "def fix(a, b=1):\n    return a\nfix(1)\nfix(1, 2)\nfix(a=1, b=2)\nfix(b=2, a=1)",
            // A local or a parameter with the function's name is another value.
            "def fix(a):\n    return a\ndef main(fix):\n    return fix()\ndef other():\n    fix = lambda: 1\n    return fix()",
            // Rebound at the top level: the name means two things.
            "def fix(a):\n    return a\nfix = len\n",
            // Passed as a value and called later.
            "def fix(a):\n    return a\nsteps = [fix]\nemit(steps[0](1))",
        ]);
        // A function an earlier call in the session defined.
        check_in_session("emit(prior())", &["prior"]).expect("session function");
    }

    #[test]
    fn a_visibly_wrong_argument_type_is_rejected_before_the_run() {
        let steps = "def compose(pack: Evidence, limit: int = 3, tags: list[str] = None, note: Optional[str] = None) -> str:\n    return \"\"\ndef make_fix() -> Fix:\n    return Fix(files=[])\ndef label() -> str:\n    return \"\"\ndef count(n: int, ratio: float = 1.0):\n    return n\n";
        let cases = [
            ("compose(\"just text\")", "compose() argument `pack` expected Evidence, got a str"),
            ("compose({\"snippets\": []})", "expected Evidence, got a dict; build the record with `Evidence(field=value, ...)`"),
            ("compose(None)", "expected Evidence, got None"),
            // The wrong record, as a variable, a call, and a parameter.
            ("fix = make_fix()\ncompose(fix)", "expected Evidence, got a record of type Fix (`make_fix()` is annotated to return Fix)"),
            ("compose(make_fix())", "expected Evidence, got a record of type Fix"),
            ("def step(fix: Fix):\n    return compose(fix)", "got a record of type Fix (its annotation says `fix: Fix`)"),
            ("def step(m):\n    fix = m.ask(\"q\", output=Fix)\n    return compose(fix)", "`.ask(output=Fix)` returns one"),
            ("compose(run([\"true\"]))", "got a record of type RunResult (`run()` returns one)"),
            // Scalars and containers.
            ("def step(pack: Evidence):\n    return compose(pack, \"3\")", "compose() argument `limit` expected int, got a str"),
            ("def step(pack: Evidence):\n    return compose(pack, tags=\"a\")", "argument `tags` expected list, got a str"),
            ("def step(pack: Evidence):\n    return compose(pack, note=3)", "argument `note` expected str | None, got an int"),
            ("count(label())", "count() argument `n` expected int, got a str (`label()` is annotated to return str)"),
            ("count(1.5)", "argument `n` expected int, got a float"),
            ("def step(pack: Evidence):\n    return count(pack.snippets)", "got a list (`Evidence.snippets` is declared `list[str]`)"),
            // Record fields.
            ("Fix(files=\"a.py\")", "Fix() field files: expected list[str], got a str"),
            ("Evidence(snippets=[], fix={\"files\": []})", "Evidence() field fix: expected Fix, got a dict; build the record with `Fix(field=value, ...)`"),
        ];
        for (body, needle) in cases {
            assert_rejected(&[(&format!("{TYPES}{steps}{body}"), needle)]);
        }
    }

    #[test]
    fn arguments_whose_type_is_not_visible_are_left_alone() {
        let steps = "def compose(pack: Evidence, limit: int = 3, note: Optional[str] = None, extra: dict = None) -> str:\n    return \"\"\ndef make() -> Evidence:\n    return Evidence(snippets=[], fix=Fix(files=[]))\ndef count(n: int, ratio: float = 1.0, kind: Literal[\"a\", \"b\"] = \"a\"):\n    return n\ndef anything(x):\n    return x\n";
        let cases = [
            // The right types.
            "compose(make(), 2, \"n\")\ncompose(pack=make(), note=None)\ncount(1, 2)\ncount(-1, 2.5, \"b\")",
            "pack = make()\ncompose(pack, extra={\"k\": 1})\ncount(len(pack.snippets))",
            "def step(pack: Evidence, m):\n    return compose(pack, note=pack.fix.why)",
            // Unknown values: unannotated parameters, results of other calls,
            // dict items, variables assigned more than one kind of thing.
            "def step(pack, n, rows):\n    return [compose(pack, n), compose(anything(1)), count(rows[0]), count(rows[0][\"n\"])]",
            "x = make()\nif len(x.snippets) == 0:\n    x = Fix(files=[])\ncompose(x)",
            "for pack in [make()]:\n    compose(pack)",
            // A union accepts any member.
            "class A(Record):\n    kind: Literal[\"a\"]\nclass B(Record):\n    kind: Literal[\"b\"]\nU = A | B\ndef take(u: U, v: A | None = None):\n    return u\ndef pick(m):\n    u = m.ask(\"q\", output=U)\n    return [take(A(kind=\"a\")), take(u), take(B(kind=\"b\"), None), take(u, A(kind=\"a\"))]",
        ];
        for body in cases {
            assert_accepted(&[&format!("{TYPES}{steps}{body}")]);
        }
    }

    #[test]
    fn the_repository_example_programs_pass() {
        for source in [
            include_str!("../../../examples/scripts/standard_stage_agent.stone"),
            include_str!("../../../examples/scripts/standard_attempt_agent_v15.stone"),
            include_str!("../../../examples/scripts/hello.stone"),
        ] {
            let program = lower_source(source).expect("lower");
            super::check_program(&program, &[]).expect("example program");
        }
    }
}
