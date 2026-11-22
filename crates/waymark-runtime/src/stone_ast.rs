// SPDX-License-Identifier: MIT OR Apache-2.0

use std::borrow::Cow;

use nu_protocol::{shell_error::generic::GenericError, ShellError};
use ruff_python_ast as py;

#[derive(Debug, Clone, PartialEq)]
pub struct Program {
    pub statements: Block,
    /// The file the program came from, for error locations.
    pub origin: Origin,
}

/// A sequence of statements with each statement's byte offset in its source
/// file, so a runtime error can name the line it came from. Offsets are
/// metadata: two blocks with the same statements are equal.
#[derive(Debug, Clone, Default)]
pub struct Block {
    stmts: Vec<Stmt>,
    offsets: Vec<u32>,
}

impl Block {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a statement with no source location.
    pub fn push(&mut self, statement: Stmt) {
        self.stmts.push(statement);
    }

    /// Add a statement found at byte `offset` of the block's source.
    pub fn push_at(&mut self, statement: Stmt, offset: u32) {
        if self.offsets.len() == self.stmts.len() {
            self.offsets.push(offset);
        }
        self.stmts.push(statement);
    }

    /// Each statement's source offset; empty when they are unknown (a
    /// block built in code rather than lowered from source).
    pub fn offsets(&self) -> &[u32] {
        if self.offsets.len() == self.stmts.len() {
            &self.offsets
        } else {
            &[]
        }
    }

    /// Put `other`'s statements (the linked modules) ahead of this
    /// block's. Each module statement runs its own located block, so it
    /// needs no offset of its own; it gets 0.
    pub fn prepend(&mut self, other: Block) {
        let known = self.offsets.len() == self.stmts.len();
        let added = other.stmts.len();
        let mut stmts = other.stmts;
        stmts.append(&mut self.stmts);
        self.stmts = stmts;
        if known {
            let mut offsets = vec![0; added];
            offsets.append(&mut self.offsets);
            self.offsets = offsets;
        }
    }

    pub fn into_vec(self) -> Vec<Stmt> {
        self.stmts
    }

    pub fn as_slice(&self) -> &[Stmt] {
        &self.stmts
    }

    /// Each statement with its source offset (None when unknown).
    pub fn located(&self) -> impl Iterator<Item = (Option<u32>, &Stmt)> {
        let offsets = self.offsets();
        self.stmts
            .iter()
            .enumerate()
            .map(move |(index, statement)| (offsets.get(index).copied(), statement))
    }

    pub fn located_mut(&mut self) -> impl Iterator<Item = (Option<u32>, &mut Stmt)> {
        let known = self.offsets.len() == self.stmts.len();
        let offsets = &self.offsets;
        self.stmts
            .iter_mut()
            .enumerate()
            .map(move |(index, statement)| (known.then(|| offsets[index]), statement))
    }
}

impl PartialEq for Block {
    fn eq(&self, other: &Self) -> bool {
        self.stmts == other.stmts
    }
}

impl std::ops::Deref for Block {
    type Target = [Stmt];
    fn deref(&self) -> &[Stmt] {
        &self.stmts
    }
}

impl std::ops::DerefMut for Block {
    fn deref_mut(&mut self) -> &mut [Stmt] {
        &mut self.stmts
    }
}

impl From<Vec<Stmt>> for Block {
    fn from(stmts: Vec<Stmt>) -> Self {
        Self {
            stmts,
            offsets: Vec::new(),
        }
    }
}

impl FromIterator<Stmt> for Block {
    fn from_iter<I: IntoIterator<Item = Stmt>>(iter: I) -> Self {
        iter.into_iter().collect::<Vec<_>>().into()
    }
}

impl IntoIterator for Block {
    type Item = Stmt;
    type IntoIter = std::vec::IntoIter<Stmt>;
    fn into_iter(self) -> Self::IntoIter {
        self.stmts.into_iter()
    }
}

impl<'a> IntoIterator for &'a Block {
    type Item = &'a Stmt;
    type IntoIter = std::slice::Iter<'a, Stmt>;
    fn into_iter(self) -> Self::IntoIter {
        self.stmts.iter()
    }
}

impl<'a> IntoIterator for &'a mut Block {
    type Item = &'a mut Stmt;
    type IntoIter = std::slice::IterMut<'a, Stmt>;
    fn into_iter(self) -> Self::IntoIter {
        self.stmts.iter_mut()
    }
}

/// A source file: its name as shown in errors (`<program>` for the main
/// program, the module path for a module) and the text the parser read.
#[derive(Debug)]
pub struct SourceFile {
    pub name: String,
    /// The text the parser read; offsets index it.
    pub text: Box<str>,
    /// Set when `text` is the expansion of `workflow` blocks: what the
    /// author wrote, and for each line of `text` the 1-based line of the
    /// author's text it came from.
    pub written: Option<(Box<str>, Box<[u32]>)>,
}

impl SourceFile {
    /// The 1-based line number and the trimmed text of the line holding
    /// byte `offset`, as the author wrote it.
    pub fn line_at(&self, offset: u32) -> (usize, &str) {
        let offset = (offset as usize).min(self.text.len());
        let start = self.text[..offset].rfind('\n').map_or(0, |i| i + 1);
        let end = self.text[offset..]
            .find('\n')
            .map_or(self.text.len(), |i| offset + i);
        let line = self.text[..offset].matches('\n').count() + 1;
        if let Some((written, lines)) = &self.written {
            if let Some(&written_line) = lines.get(line - 1) {
                let code = written
                    .lines()
                    .nth(written_line as usize - 1)
                    .unwrap_or_default();
                return (written_line as usize, code.trim());
            }
        }
        (line, self.text[start..end].trim())
    }
}

/// The inner error that carries where an error found before the program
/// runs (syntax, lowering, scope, imports, admission) came from: `@offset`
/// while only the statement's offset is known, then the JSON frame
/// `{file, line, code}` once the file's text is.
const SOURCE_LOCATION_CODE: &str = "stone_source_location";

fn location_marker(error: &GenericError) -> Option<&str> {
    error.inner.iter().find_map(|inner| match inner {
        ShellError::Generic(inner) if inner.code.as_ref() == SOURCE_LOCATION_CODE => {
            Some(inner.msg.as_ref())
        }
        _ => None,
    })
}

fn with_marker(mut error: GenericError, text: String) -> GenericError {
    error.inner.push(ShellError::Generic(
        GenericError::new_internal("Stone source location", text).with_code(SOURCE_LOCATION_CODE),
    ));
    error
}

/// Note that `error` came from the statement at `offset`, unless an inner
/// statement already said where.
pub(crate) fn at_statement(error: ShellError, offset: Option<u32>) -> ShellError {
    match (error, offset) {
        (ShellError::Generic(generic), Some(offset)) if location_marker(&generic).is_none() => {
            ShellError::Generic(with_marker(generic, format!("@{offset}")))
        }
        (error, _) => error,
    }
}

fn location_frame(file: &SourceFile, offset: u32) -> String {
    let (mut line, mut code) = file.line_at(offset);
    // A syntax error at the end of the file (an unclosed bracket) points
    // past the last line; name the last line with code instead.
    let mut start = file.text[..(offset as usize).min(file.text.len())]
        .rfind('\n')
        .unwrap_or(0);
    while code.is_empty() && start > 0 {
        let (previous, text) = file.line_at(start as u32 - 1);
        line = previous;
        code = text;
        start = file.text[..start].rfind('\n').unwrap_or(0);
    }
    serde_json::json!({"file": file.name, "line": line, "code": code}).to_string()
}

/// Turn a noted statement offset into the file, line, and code of
/// `origin`, the file the statement is in.
pub(crate) fn locate_in(error: ShellError, origin: &Origin) -> ShellError {
    let (mut generic, file) = match (error, &origin.0) {
        (ShellError::Generic(generic), Some(file)) => (generic, file),
        (error, _) => return error,
    };
    for inner in &mut generic.inner {
        if let ShellError::Generic(inner) = inner {
            if inner.code.as_ref() == SOURCE_LOCATION_CODE {
                if let Some(offset) = inner.msg.strip_prefix('@').and_then(|o| o.parse().ok()) {
                    inner.msg = location_frame(file, offset).into();
                }
            } else if inner.code.as_ref() == MORE_MISTAKES_CODE {
                let more = std::mem::take(&mut inner.inner);
                inner.inner = more.into_iter().map(|mistake| locate_in(mistake, origin)).collect();
            }
        }
    }
    ShellError::Generic(generic)
}

/// Where an error found before the program ran came from, as a
/// `{file, line, code}` frame.
pub(crate) fn error_location_of(error: &GenericError) -> Option<serde_json::Value> {
    let frame = location_marker(error)?;
    if frame.starts_with('@') {
        return None;
    }
    serde_json::from_str(frame).ok()
}

pub(crate) fn is_location_marker(error: &ShellError) -> bool {
    matches!(error, ShellError::Generic(generic) if generic.code.as_ref() == SOURCE_LOCATION_CODE)
}

/// The code of the inner error that holds the further mistakes a check
/// found after the first: the program is reported with all of them, so a
/// writer can correct them in one round.
pub(crate) const MORE_MISTAKES_CODE: &str = "stone_more_mistakes";
/// At most this many mistakes are reported together.
const MAX_MISTAKES: usize = 12;

pub(crate) fn is_more_mistakes(error: &ShellError) -> bool {
    matches!(error, ShellError::Generic(generic) if generic.code.as_ref() == MORE_MISTAKES_CODE)
}

/// The mistakes a check has found so far. Each check carries on after a
/// mistake with the next statement, whose checking does not depend on the
/// one that failed; only one mistake per statement is kept, so a mistake
/// is not reported again by a later check as something else.
#[derive(Default)]
pub(crate) struct Mistakes(Vec<ShellError>);

impl Mistakes {
    /// Add `error`, and the further mistakes it carries.
    pub(crate) fn push(&mut self, error: ShellError) {
        for mistake in split_mistakes(error) {
            if self.0.len() >= MAX_MISTAKES {
                return;
            }
            let at = match &mistake {
                ShellError::Generic(generic) => location_marker(generic),
                _ => None,
            };
            let seen = at.is_some()
                && self.0.iter().any(|known| match known {
                    ShellError::Generic(generic) => location_marker(generic) == at,
                    _ => false,
                });
            if !seen {
                self.0.push(mistake);
            }
        }
    }

    /// Keep the error of `result`, if any; the value otherwise.
    pub(crate) fn keep<T>(&mut self, result: Result<T, ShellError>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.push(error);
                None
            }
        }
    }

    /// The mistakes in the order of the source: the program's lines first,
    /// then each module's.
    pub(crate) fn in_source_order(mut self) -> Self {
        let key = |error: &ShellError| -> (bool, String, u64) {
            let frame = match error {
                ShellError::Generic(generic) => error_location_of(generic),
                _ => None,
            };
            match frame {
                Some(frame) => {
                    let file = frame["file"].as_str().unwrap_or_default().to_string();
                    (file != PROGRAM_FILE, file, frame["line"].as_u64().unwrap_or(u64::MAX))
                }
                None => (true, String::new(), u64::MAX),
            }
        };
        self.0.sort_by_cached_key(key);
        self
    }

    /// The first mistake, carrying the others; Ok when there were none.
    pub(crate) fn finish(self) -> Result<(), ShellError> {
        let mut mistakes = self.0.into_iter();
        let Some(first) = mistakes.next() else {
            return Ok(());
        };
        let more: Vec<ShellError> = mistakes.collect();
        match first {
            ShellError::Generic(mut generic) if !more.is_empty() => {
                let mut holder = GenericError::new_internal(
                    "further mistakes",
                    format!("{} more mistake(s) found before the run", more.len()),
                )
                .with_code(MORE_MISTAKES_CODE);
                holder.inner = more;
                generic.inner.push(ShellError::Generic(holder));
                Err(ShellError::Generic(generic))
            }
            first => Err(first),
        }
    }
}

/// `error` and the further mistakes it carries, each on its own.
fn split_mistakes(error: ShellError) -> Vec<ShellError> {
    let ShellError::Generic(mut generic) = error else {
        return vec![error];
    };
    let mut more = Vec::new();
    generic.inner.retain_mut(|inner| {
        if is_more_mistakes(inner) {
            if let ShellError::Generic(holder) = inner {
                more.append(&mut holder.inner);
            }
            false
        } else {
            true
        }
    });
    let mut all = vec![ShellError::Generic(generic)];
    all.extend(more);
    all
}

/// Where a piece of code came from. Metadata: always equal.
#[derive(Debug, Clone, Default)]
pub struct Origin(pub Option<std::sync::Arc<SourceFile>>);

impl PartialEq for Origin {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Stmt {
    Assign {
        target: AssignTarget,
        value: Expr,
    },
    AugAssign {
        target: AssignTarget,
        op: AugOp,
        value: Expr,
    },
    For {
        targets: Vec<String>,
        iter: Expr,
        body: Block,
    },
    While {
        condition: Expr,
        body: Block,
    },
    If {
        condition: Expr,
        then_branch: Block,
        else_branch: Block,
    },
    With {
        is_async: bool,
        target: Option<String>,
        context: Expr,
        body: Block,
    },
    Try {
        body: Block,
        handlers: Vec<ExceptHandler>,
    },
    FunctionDef(FunctionDef),
    Raise(Option<Expr>),
    Return(Option<Expr>),
    Break,
    Continue,
    Pass,
    Expr(Expr),
    /// `from lib import name, other as alias`. The link step
    /// (`stone_modules`) fills in what each name is; running the statement
    /// binds the local names.
    Import {
        module: String,
        names: Vec<ImportName>,
    },
    /// A linked module's top level, placed ahead of the program that imports
    /// it. Running it defines the module's functions and error classes and
    /// freezes its constants. It never records session bindings.
    Module(Box<ModuleInit>),
    /// `class Plan(Record):` with typed fields. Running it defines the record
    /// type; its name is global, like an error type's.
    RecordDef(Box<RecordDef>),
}

/// A record class: typed fields only (design L5).
#[derive(Debug, Clone, PartialEq)]
pub struct RecordDef {
    pub name: String,
    pub doc: Option<String>,
    pub fields: Vec<RecordFieldDef>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecordFieldDef {
    pub name: String,
    pub ty: TypeExpr,
    /// A literal default, evaluated afresh for each new record.
    pub default: Option<Expr>,
    /// Limits and a description from pydantic's `Field(...)`.
    pub limits: FieldLimits,
}

/// `x: int = Field(None, ge=1, le=120000, description="...")`. Number
/// bounds apply to int and float values, length bounds to strings (in
/// characters), lists, and dicts; other values (such as `None` in an
/// `Optional` field) are not limited.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FieldLimits {
    pub ge: Option<f64>,
    pub gt: Option<f64>,
    pub le: Option<f64>,
    pub lt: Option<f64>,
    pub min_length: Option<u64>,
    pub max_length: Option<u64>,
    pub description: Option<String>,
}

impl FieldLimits {
    pub fn has_number_bounds(&self) -> bool {
        self.ge.is_some() || self.gt.is_some() || self.le.is_some() || self.lt.is_some()
    }

    pub fn has_length_bounds(&self) -> bool {
        self.min_length.is_some() || self.max_length.is_some()
    }
}

/// A type written in an annotation: a record field, or a function parameter
/// or return type that the simple `StoneType` cannot express.
#[derive(Debug, Clone, PartialEq)]
pub enum TypeExpr {
    Any,
    Str,
    Int,
    Float,
    Bool,
    None,
    /// `list[T]`; a bare `list` is `list[Any]`.
    List(Box<TypeExpr>),
    /// `dict[str, T]`; a bare `dict` is `dict[str, Any]`.
    Dict(Box<TypeExpr>),
    Literal(Vec<LiteralValue>),
    Union(Vec<TypeExpr>),
    /// A record type or a type alias, looked up by name when used.
    Named(String),
    /// The model capability (`def solve(task: str, model: Model)`).
    Model,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LiteralValue {
    Str(String),
    Int(i64),
    Bool(bool),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImportName {
    pub name: String,
    /// The name bound in the importing file (`alias` in `name as alias`).
    pub local: String,
    pub kind: ImportKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportKind {
    /// Not linked yet.
    Unresolved,
    /// A module function, bound as a callable value.
    Function,
    /// A module constant or a name the module itself imported, bound as the
    /// module's (frozen) value.
    Value,
    /// An error class. Error types are global and known by name, so nothing
    /// is bound.
    ErrorClass,
    /// A record class. Record types are global by name too.
    Record,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModuleInit {
    /// Dotted module name, such as `lib` or `pkg.util`.
    pub name: String,
    pub path: String,
    pub sha256: String,
    pub body: Block,
    pub origin: Origin,
    /// Qualified names (`lib.LIMIT`) of the module's constants, frozen after
    /// the body runs.
    pub constants: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FunctionDef {
    pub name: String,
    pub is_async: bool,
    pub params: Vec<FunctionParam>,
    pub return_type: StoneType,
    /// A return annotation `StoneType` cannot express (a record, a union,
    /// a `Literal`); checked when the function returns.
    pub return_check: Option<TypeExpr>,
    pub body: Block,
    /// The file this function was written in, for error locations.
    pub origin: Origin,
    pub stage: Option<Box<StageDecorator>>,
    /// Set when this function is the constructor of a model-defined error
    /// class (`class ConfigError(Exception): path: str`); holds the base type.
    pub error_base: Option<String>,
    /// Filled by the scope resolver (`stone_scope`) after lowering.
    pub scope: std::sync::Arc<FunctionScope>,
    /// The default argument values, evaluated once when the `def` statement
    /// runs (as in Python) and stored here by the evaluator. Empty in the
    /// lowered AST.
    pub defaults: DefaultValues,
}

/// Evaluated default argument values. The evaluator owns their type; the
/// AST only carries them.
#[derive(Clone, Default)]
pub struct DefaultValues(pub Option<std::rc::Rc<dyn std::any::Any>>);

impl std::fmt::Debug for DefaultValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() { "DefaultValues(evaluated)" } else { "DefaultValues(none)" })
    }
}

impl PartialEq for DefaultValues {
    /// Evaluated values are not part of a function's syntax.
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

/// What lexical scope resolution found for one function.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FunctionScope {
    /// Parameters and every name the body binds, sorted.
    pub locals: Vec<String>,
    /// Free names that are locals of an enclosing function, sorted. These are
    /// shared with the enclosing call as read-only cells.
    pub captures: Vec<String>,
}

impl FunctionScope {
    pub fn declares(&self, name: &str) -> bool {
        self.locals
            .binary_search_by(|local| local.as_str().cmp(name))
            .is_ok()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StageDecorator {
    pub evidence: Expr,
    pub name: Option<Expr>,
    pub goal: Option<Expr>,
    pub inputs: Option<Expr>,
    pub agent_loop: Option<Expr>,
    pub repair: Option<Expr>,
    pub max_attempts: Option<Expr>,
    pub max_actions: Option<Expr>,
    pub checkpoint: Option<Expr>,
    /// The earlier stage to go back to when this stage's gate stays unmet.
    pub on_fail: Option<Expr>,
    /// How many times this stage may send the workflow back.
    pub max_returns: Option<Expr>,
    /// A one-argument function; `False` skips the stage.
    pub when: Option<Expr>,
    /// The record type the stage body returns and later stages read.
    pub output: Option<Expr>,
    /// A one-argument function given the returned value; it returns the
    /// list of problems with it (empty when the value is acceptable).
    pub validate: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FunctionParam {
    pub name: String,
    pub ty: StoneType,
    pub default: Option<Expr>,
    /// An annotation `StoneType` cannot express (a record, a union, a
    /// `Literal`); `ty` is then `Any` and this is checked at the call.
    pub check: Option<TypeExpr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoneType {
    Any,
    AttemptAcceptance,
    AttemptBest,
    AttemptFailure,
    AttemptHandle,
    AttemptOutcome,
    AttemptScope,
    Bool,
    Float,
    Int,
    List,
    None,
    Record,
    SemanticFrontier,
    Str,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AssignTarget {
    Name(String),
    Tuple(Vec<String>),
    /// `a, d["k"] = ...` or `x.f, y = ...`: unpacking where some item is not
    /// a plain name. Items are assigned left to right after the value is
    /// evaluated (Python). All-name unpacking stays `Tuple`.
    Unpack(Vec<AssignTarget>),
    Subscript {
        value: Box<AssignTarget>,
        index: Expr,
    },
    /// `record.field = value`; only records have assignable attributes.
    Attribute {
        value: Box<AssignTarget>,
        attr: String,
    },
    /// The base of `f()[0] = v` or `d.setdefault(k, {})[j] = v`: any
    /// expression other than a name, evaluated once to the object that
    /// the rest of the target changes. Never a whole target by itself.
    Expr(Expr),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    None,
    Bool(bool),
    Int(String),
    Float(f64),
    String(String),
    FormattedString(Vec<FormattedStringPart>),
    List(Vec<Expr>),
    Tuple(Vec<Expr>),
    ListComprehension {
        elt: Box<Expr>,
        clauses: Vec<ComprehensionClause>,
    },
    Record(Vec<(String, Expr)>),
    DictComprehension {
        key: Box<Expr>,
        value: Box<Expr>,
        clauses: Vec<ComprehensionClause>,
    },
    Name(String),
    Subscript {
        value: Box<Expr>,
        index: Box<Expr>,
    },
    Attribute {
        value: Box<Expr>,
        attr: String,
    },
    Slice {
        lower: Option<Box<Expr>>,
        upper: Option<Box<Expr>>,
        step: Option<Box<Expr>>,
    },
    Compare {
        left: Box<Expr>,
        ops: Vec<CompareOp>,
        comparators: Vec<Expr>,
    },
    BoolOp {
        op: BoolOp,
        values: Vec<Expr>,
    },
    Conditional {
        then_expr: Box<Expr>,
        condition: Box<Expr>,
        else_expr: Box<Expr>,
    },
    Not(Box<Expr>),
    Neg(Box<Expr>),
    Invert(Box<Expr>),
    Await(Box<Expr>),
    Add {
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Sub {
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Mul {
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Div {
        left: Box<Expr>,
        right: Box<Expr>,
    },
    FloorDiv {
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Mod {
        left: Box<Expr>,
        right: Box<Expr>,
    },
    BitAnd {
        left: Box<Expr>,
        right: Box<Expr>,
    },
    BitOr {
        left: Box<Expr>,
        right: Box<Expr>,
    },
    BitXor {
        left: Box<Expr>,
        right: Box<Expr>,
    },
    LShift {
        left: Box<Expr>,
        right: Box<Expr>,
    },
    RShift {
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Generator {
        elt: Box<Expr>,
        clauses: Vec<ComprehensionClause>,
    },
    Lambda {
        params: Vec<String>,
        body: Box<Expr>,
        /// Filled by the scope resolver: enclosing-function locals the body
        /// reads.
        captures: Vec<String>,
    },
    MethodCall {
        receiver: Box<Expr>,
        method: String,
        positional: Vec<Expr>,
        named: Vec<(String, Expr)>,
    },
    Call(Call),
    /// Calling the value of an expression: `make(2)(3)`, `handlers[0](x)`.
    CallValue {
        callee: Box<Expr>,
        positional: Vec<Expr>,
        named: Vec<(String, Expr)>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum FormattedStringPart {
    Literal(String),
    Expr(Expr),
    Formatted { expr: Expr, spec: StoneFormatSpec },
}

#[derive(Debug, Clone, PartialEq)]
pub enum StoneFormatSpec {
    Fixed { precision: usize },
    ZeroPadInt { width: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareOp {
    Eq,
    NotEq,
    Lt,
    LtE,
    Gt,
    GtE,
    In,
    NotIn,
    Is,
    IsNot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AugOp {
    Add,
    Sub,
    Mul,
    Div,
    FloorDiv,
    Mod,
    BitAnd,
    BitOr,
    BitXor,
    LShift,
    RShift,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExceptHandler {
    /// Error types this handler catches, in source order. Never empty: bare
    /// `except:` is rejected at parse time.
    pub types: Vec<String>,
    pub name: Option<String>,
    pub body: Block,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoolOp {
    And,
    Or,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub name: String,
    pub positional: Vec<Expr>,
    pub named: Vec<(String, Expr)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ComprehensionClause {
    pub targets: Vec<String>,
    pub iter: Expr,
    pub filters: Vec<Expr>,
}

/// The name the main program goes by in error locations.
pub const PROGRAM_FILE: &str = "<program>";

pub fn lower_source(source: &str) -> Result<Program, ShellError> {
    lower_source_as(source, true, PROGRAM_FILE)
}

/// Lower a module's source without resolving scopes. The linker resolves it
/// (`stone_scope::resolve_module`) once its own imports are known. `file` is
/// the module's path as errors show it.
pub(crate) fn lower_module_source(source: &str, file: &str) -> Result<Program, ShellError> {
    lower_source_as(source, false, file)
}

/// Record `origin` on every function defined in `statements`, at any depth.
fn set_function_origins(statements: &mut [Stmt], origin: &Origin) {
    for statement in statements {
        match statement {
            Stmt::FunctionDef(function) => {
                function.origin = origin.clone();
                set_function_origins(&mut function.body, origin);
            }
            Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::With { body, .. } => {
                set_function_origins(body, origin);
            }
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                set_function_origins(then_branch, origin);
                set_function_origins(else_branch, origin);
            }
            Stmt::Try { body, handlers } => {
                set_function_origins(body, origin);
                for handler in handlers {
                    set_function_origins(&mut handler.body, origin);
                }
            }
            _ => {}
        }
    }
}

fn lower_source_as(source: &str, resolve: bool, file: &str) -> Result<Program, ShellError> {
    let (expanded, written_lines) = expand_workflow_block_syntax(source)?;
    let source_file = std::sync::Arc::new(SourceFile {
        name: file.to_string(),
        text: expanded.as_ref().into(),
        written: written_lines.map(|lines| (source.into(), lines.into())),
    });
    let parsed = ruff_python_parser::parse_module(&expanded).map_err(|err| {
        let offset = u32::from(err.location.start());
        let mut error = with_marker(
            GenericError::new_internal("python parse error", err.error.to_string())
                .with_code("stone_parse_error"),
            location_frame(&source_file, offset),
        );
        let at = (offset as usize).min(expanded.len());
        let line_start = expanded[..at].rfind('\n').map_or(0, |index| index + 1);
        let failing_line = expanded[line_start..].lines().next().unwrap_or("");
        if failing_line.trim_start().starts_with("ensure ") {
            error = error.with_help(
                "`ensure` only works directly inside a `stage` block of a `workflow`: it is that stage's gate, which the runner checks after the stage body has finished. It is not a statement, so it cannot be written in a function. Move it into the stage block, at the stage body's indentation.",
            );
        } else if (failing_line.contains("f\"") || failing_line.contains("f'"))
            && (failing_line.contains("{\\\"") || failing_line.contains("{\"") || failing_line.contains("{'"))
        {
            error = error.with_help(
                "In an f-string, `{` starts an expression. Write a literal brace as `{{` or `}}` (f\"Return JSON: {{\\\"old\\\": ...}}\"), or build the text without an f-string; for data, pass it with message(text, inputs={...}) or model.ask(prompt, inputs={...}).",
            );
        } else if source
            .lines()
            .any(|line| line.trim_start().starts_with("//"))
        {
            error = error.with_help(
                "Stone comments use #. The // operator is floor division, not a comment.",
            );
        }
        ShellError::Generic(error)
    })?;

    // Offsets index the text the parser read (the workflow-block expansion
    // when the program uses that syntax).
    let origin = Origin(Some(source_file));
    lower_module(parsed.into_syntax(), resolve, origin.clone()).map_err(|err| locate_in(err, &origin))
}

/// Lines of the expansion, each with the 1-based line it was written on.
struct Expansion {
    lines: Vec<String>,
    written: Vec<u32>,
}

impl Expansion {
    fn push(&mut self, line: String, written_index: usize) {
        self.lines.push(line);
        self.written.push(written_index as u32 + 1);
    }
}

/// Rewrite `workflow` blocks and `run name` into ordinary Stone. Returns
/// the text to parse and, when anything was rewritten, the written line of
/// each of its lines.
fn expand_workflow_block_syntax(
    source: &str,
) -> Result<(Cow<'_, str>, Option<Vec<u32>>), ShellError> {
    if !source
        .lines()
        .any(|line| line.starts_with("workflow ") || line.starts_with("run "))
    {
        return Ok((Cow::Borrowed(source), None));
    }

    let lines = source.lines().collect::<Vec<_>>();
    let mut output = Expansion {
        lines: Vec::with_capacity(lines.len()),
        written: Vec::with_capacity(lines.len()),
    };
    let mut workflows = Vec::new();
    // Written line numbers of `ensure` lines nested inside a statement.
    let mut misplaced = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        if let Some(name) = workflow_block_name(line)? {
            if workflows.iter().any(|known| known == &name) {
                return Err(workflow_syntax_error(format!(
                    "duplicate workflow block `{name}`"
                )));
            }
            workflows.push(name.clone());
            let workflow_index = workflows.len() - 1;
            let workflow_line = index;
            index += 1;
            let mut stages = Vec::new();
            let mut stage_bindings = Vec::new();
            // For each stage so far: its output= type as written, and
            // whether when= may skip it.
            let mut stage_outputs: Vec<(String, Option<String>, bool)> = Vec::new();
            while index < lines.len() {
                let current = lines[index];
                if current.trim().is_empty() || current.trim_start().starts_with('#') {
                    index += 1;
                    continue;
                }
                let indent = leading_spaces(current)?;
                if indent == 0 {
                    break;
                }
                if indent != 4 || !current.trim_start().starts_with("stage ") {
                    return Err(workflow_syntax_error(format!(
                        "workflow `{name}` accepts stage blocks indented by four spaces; found `{}`",
                        current.trim()
                    )));
                }

                let header_start = index;
                let mut header = current.trim().to_string();
                while !stage_header_complete(&header) {
                    index += 1;
                    if index >= lines.len() {
                        return Err(workflow_syntax_error(format!(
                            "unterminated stage header in workflow `{name}`"
                        )));
                    }
                    let continuation = lines[index];
                    if leading_spaces(continuation)? < 4 {
                        return Err(workflow_syntax_error(format!(
                            "unterminated stage header beginning on line {}",
                            header_start + 1
                        )));
                    }
                    header.push(' ');
                    header.push_str(continuation.trim());
                }
                let (stage_name, arguments) = parse_stage_header(&header)?;
                let keywords = stage_header_keywords(&arguments);
                let keyword = |key: &str| {
                    keywords
                        .iter()
                        .find(|(name, _)| name == key)
                        .map(|(_, value)| value.as_str())
                        .filter(|value| *value != "None")
                };
                let output_type = keyword("output").map(str::to_string);
                let conditional = keyword("when").is_some();
                let input_names = keyword("inputs").map(stage_input_names).unwrap_or_default();
                if stages.iter().any(|known| known == &stage_name) {
                    return Err(workflow_syntax_error(format!(
                        "workflow `{name}` has duplicate stage `{stage_name}`"
                    )));
                }
                stages.push(stage_name.clone());
                let stage_binding = format!(
                    "__stone_workflow_{workflow_index}_stage_{}",
                    stage_bindings.len()
                );
                stage_bindings.push(stage_binding.clone());
                index += 1;

                let body_start = index;
                // A multi-line string's text belongs to the body even when
                // it is written at the left margin.
                let mut in_string = None;
                while index < lines.len() {
                    let body_line = lines[index];
                    if in_string.is_none() {
                        if body_line.trim().is_empty() {
                            index += 1;
                            continue;
                        }
                        if leading_spaces(body_line)? <= 4 {
                            break;
                        }
                    }
                    in_string = open_triple_quote(body_line, in_string);
                    index += 1;
                }
                let misplaced_before = misplaced.len();
                let (actions, contracts, has_agent_loop) = parse_stage_body(
                    &name,
                    &stage_name,
                    &lines[body_start..index],
                    body_start,
                    &mut misplaced,
                )?;
                if misplaced.len() > misplaced_before {
                    // Reported once for the whole program, below.
                    continue;
                }
                if contracts.is_empty() && output_type.is_none() {
                    let elsewhere = if lines.iter().any(|line| {
                        leading_spaces(line).is_ok_and(|indent| indent != 8)
                            && line.trim_start().starts_with("ensure ")
                    }) {
                        " An `ensure` inside a function the stage calls does not count: it only works written in the stage block itself."
                    } else {
                        ""
                    };
                    return Err(workflow_syntax_error(format!(
                        "workflow `{name}` stage `{stage_name}` (line {}) has no `ensure` line. Every stage needs a gate: either output= naming the record type the body returns (the returned value is then the gate, with validate= for more checks), or an `ensure` line written in the stage block at the stage body's indentation (eight spaces), for example `ensure file_nonempty(path)`.{elsewhere}",
                        header_start + 1
                    )));
                }

                // A stage with output= and no `ensure` is gated by its value.
                let evidence = if contracts.is_empty() {
                    String::new()
                } else {
                    format!("evidence=all_evidence({}), ", contracts.join(", "))
                };
                let generated = if has_agent_loop {
                    "agent_loop=True"
                } else {
                    "agent_loop=False"
                };
                let decorator = if arguments.trim().is_empty() {
                    format!("@stage({evidence}name={stage_name:?}, {generated})")
                } else {
                    format!(
                        "@stage({evidence}name={stage_name:?}, {generated}, {arguments})"
                    )
                };
                output.push(decorator, header_start);
                output.push(format!("def {stage_binding}(step):"), header_start);
                // Each input from an earlier stage with output= is a local of
                // that stage's name, typed by the stage's output=.
                if !has_agent_loop {
                    for input in &input_names {
                        if stage_outputs
                            .iter()
                            .any(|(known, ty, _)| known == input && ty.is_some())
                        {
                            output.push(
                                format!(
                                    "    {input} = {}()",
                                    stage_output_accessor(workflow_index, input)
                                ),
                                header_start,
                            );
                        }
                    }
                }
                if has_agent_loop {
                    output.push(
                        "    return agent_loop(step)".to_string(),
                        header_start,
                    );
                } else {
                    let mut emitted_action = false;
                    for (action, offset) in actions {
                        if action.trim().is_empty() {
                            output.push(String::new(), body_start + offset);
                        } else {
                            output.push(action, body_start + offset);
                            emitted_action = true;
                        }
                    }
                    if !emitted_action {
                        output.push("    pass".to_string(), header_start);
                    }
                    // A stage with output= returns its value; falling off
                    // the end is reported by the runner.
                    if output_type.is_none() {
                        output.push(
                            "    return {\"ok\": True, \"kind\": \"stage_action\"}".to_string(),
                            header_start,
                        );
                    }
                }
                output.push(String::new(), header_start);
                if let Some(ty) = &output_type {
                    // What later stages read: the value, typed for the
                    // before-run check, through stage_output().
                    let optional = if conditional { " | None" } else { "" };
                    output.push(
                        format!(
                            "def {}() -> {ty}{optional}:",
                            stage_output_accessor(workflow_index, &stage_name)
                        ),
                        header_start,
                    );
                    output.push(
                        format!("    return stage_output({stage_name:?})"),
                        header_start,
                    );
                    output.push(String::new(), header_start);
                }
                stage_outputs.push((stage_name.clone(), output_type, conditional));
            }
            if stages.is_empty() {
                return Err(workflow_syntax_error(format!(
                    "workflow `{name}` requires at least one stage"
                )));
            }
            output.push(
                format!(
                    "{name} = workflow(\"{name}\", {})",
                    stage_bindings.join(", ")
                ),
                workflow_line,
            );
            output.push(String::new(), workflow_line);
            continue;
        }

        if let Some(name) = run_workflow_name(line)? {
            if !workflows.iter().any(|known| known == &name) {
                return Err(workflow_syntax_error(format!(
                    "`run {name}` does not name a preceding workflow block"
                )));
            }
            output.push(format!("emit(workflow_main({name}))"), index);
        } else {
            output.push(line.to_string(), index);
        }
        index += 1;
    }

    if let Some(first) = misplaced.first() {
        let others = match &misplaced[1..] {
            [] => String::new(),
            rest => format!(
                " The same holds for line{} {}.",
                if rest.len() == 1 { "" } else { "s" },
                rest.iter()
                    .map(|line| line.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        return Err(workflow_syntax_error(format!(
            "line {first}: `{}` is inside an `if`, a loop, a `try`, or another nested block.{others} An `ensure` line is the stage's gate, not a statement: the runner checks it after the stage body has finished, whichever path the body took. Write each gate once, at the stage body's own indentation (eight spaces), and have every path through the body produce what the gate checks, for example by writing the gate's file before an early `return`.",
            lines[first - 1].trim()
        )));
    }

    let mut expanded = output.lines.join("\n");
    if source.ends_with('\n') {
        expanded.push('\n');
    }
    Ok((Cow::Owned(expanded), Some(output.written)))
}

fn workflow_block_name(line: &str) -> Result<Option<String>, ShellError> {
    if !line.starts_with("workflow ") {
        return Ok(None);
    }
    let Some(name) = line
        .strip_prefix("workflow ")
        .and_then(|rest| rest.strip_suffix(':'))
        .map(str::trim)
    else {
        return Err(workflow_syntax_error(
            "workflow block header must be `workflow <name>:`",
        ));
    };
    validate_workflow_syntax_identifier(name, "workflow")?;
    Ok(Some(name.to_string()))
}

fn run_workflow_name(line: &str) -> Result<Option<String>, ShellError> {
    if !line.starts_with("run ") || line.contains('(') {
        return Ok(None);
    }
    let name = line
        .strip_prefix("run ")
        .expect("run prefix checked")
        .trim();
    validate_workflow_syntax_identifier(name, "run target")?;
    Ok(Some(name.to_string()))
}

/// The generated function through which a stage reads an earlier stage's
/// output (`stone_typecheck` names the stage in messages about it).
fn stage_output_accessor(workflow_index: usize, stage: &str) -> String {
    format!("__stone_workflow_{workflow_index}_output_{stage}")
}

/// A stage header's keyword arguments as written, split at top-level
/// commas: (keyword, value text). Positional parts are skipped; the
/// decorator reports them.
fn stage_header_keywords(arguments: &str) -> Vec<(String, String)> {
    split_top_level(arguments)
        .into_iter()
        .filter_map(|part| {
            let (key, value) = part.split_once('=')?;
            let key = key.trim();
            let simple = !key.is_empty()
                && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            (simple && !value.starts_with('=')).then(|| (key.to_string(), value.trim().to_string()))
        })
        .collect()
}

/// The stage names of an `inputs=[...]` list written with string literals;
/// empty for any other form (a dict of fields, a variable).
fn stage_input_names(value: &str) -> Vec<String> {
    let Some(inner) = value
        .trim()
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
    else {
        return Vec::new();
    };
    split_top_level(inner)
        .into_iter()
        .filter_map(|item| {
            let item = item.trim();
            ['"', '\'']
                .into_iter()
                .find_map(|quote| {
                    item.strip_prefix(quote)
                        .and_then(|rest| rest.strip_suffix(quote))
                })
                .filter(|name| !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
                .map(str::to_string)
        })
        .collect()
}

/// Split at commas outside brackets and strings.
fn split_top_level(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut depth = 0_i32;
    let mut quote = None;
    let mut escaped = false;
    for character in text.chars() {
        if let Some(active) = quote {
            current.push(character);
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == active {
                quote = None;
            }
            continue;
        }
        match character {
            '\'' | '"' => {
                quote = Some(character);
                current.push(character);
            }
            '(' | '[' | '{' => {
                depth += 1;
                current.push(character);
            }
            ')' | ']' | '}' => {
                depth -= 1;
                current.push(character);
            }
            ',' if depth == 0 => {
                if !current.trim().is_empty() {
                    parts.push(current.trim().to_string());
                }
                current.clear();
            }
            _ => current.push(character),
        }
    }
    if !current.trim().is_empty() {
        parts.push(current.trim().to_string());
    }
    parts
}

fn stage_header_complete(header: &str) -> bool {
    header.ends_with(':') && delimiter_balance(header.trim_end_matches(':')) == Some(0)
}

fn parse_stage_header(header: &str) -> Result<(String, String), ShellError> {
    let Some(rest) = header
        .strip_prefix("stage ")
        .and_then(|value| value.strip_suffix(':'))
        .map(str::trim)
    else {
        return Err(workflow_syntax_error(
            "stage header must be `stage <name>(...):`",
        ));
    };
    let (name, arguments) = match rest.find('(') {
        Some(open) => {
            if !rest.ends_with(')') {
                return Err(workflow_syntax_error("stage arguments must end with `):`"));
            }
            (rest[..open].trim(), rest[open + 1..rest.len() - 1].trim())
        }
        None => (rest, ""),
    };
    validate_workflow_syntax_identifier(name, "stage")?;
    Ok((name.to_string(), arguments.to_string()))
}

/// Split a stage block's body into its action lines and its `ensure` gates.
/// `first_line` is the index of `lines[0]` in the program; an `ensure`
/// nested inside a statement is noted in `misplaced` by its line number.
fn parse_stage_body(
    workflow: &str,
    stage: &str,
    lines: &[&str],
    first_line: usize,
    misplaced: &mut Vec<usize>,
) -> Result<(Vec<(String, usize)>, Vec<String>, bool), ShellError> {
    let mut actions = Vec::new();
    let mut contracts = Vec::new();
    let mut agent_loop = false;
    let mut other_action = false;
    let mut in_string = None;
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index];
        // Text of a multi-line string: kept as written, since moving it
        // would change the string.
        let string_text = in_string.is_some();
        in_string = open_triple_quote(line, in_string);
        if string_text {
            actions.push((line.to_string(), index));
            index += 1;
            continue;
        }
        if line.trim().is_empty() {
            actions.push((String::new(), index));
            index += 1;
            continue;
        }
        let indent = leading_spaces(line)?;
        if indent < 8 {
            return Err(workflow_syntax_error(format!(
                "workflow `{workflow}` stage `{stage}` body must be indented by eight spaces"
            )));
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with("ensure ") {
            if indent != 8 {
                misplaced.push(first_line + index + 1);
                index += 1;
                continue;
            }
            let contract = trimmed
                .strip_prefix("ensure ")
                .expect("ensure prefix checked")
                .trim();
            if contract.is_empty() {
                return Err(workflow_syntax_error(format!(
                    "workflow `{workflow}` stage `{stage}` ensure requires a typed evidence expression"
                )));
            }
            let mut contract = contract.to_string();
            while delimiter_balance(&contract).is_some_and(|balance| balance > 0) {
                index += 1;
                if index >= lines.len() {
                    return Err(workflow_syntax_error(format!(
                        "workflow `{workflow}` stage `{stage}` has an unterminated ensure expression"
                    )));
                }
                let continuation = lines[index];
                if continuation.trim().is_empty() || leading_spaces(continuation)? < 8 {
                    return Err(workflow_syntax_error(format!(
                        "workflow `{workflow}` stage `{stage}` multiline ensure continuation must remain inside the stage body"
                    )));
                }
                contract.push(' ');
                contract.push_str(continuation.trim());
            }
            if delimiter_balance(&contract) != Some(0) {
                return Err(workflow_syntax_error(format!(
                    "workflow `{workflow}` stage `{stage}` ensure contract has unbalanced delimiters"
                )));
            }
            contracts.push(contract);
            index += 1;
            continue;
        }
        if indent == 8 && trimmed == "agent_loop()" {
            if agent_loop {
                return Err(workflow_syntax_error(format!(
                    "workflow `{workflow}` stage `{stage}` may contain at most one agent_loop()"
                )));
            }
            agent_loop = true;
            index += 1;
            continue;
        }
        if !trimmed.starts_with('#') {
            other_action = true;
        }
        actions.push((line[4..].to_string(), index));
        index += 1;
    }
    if agent_loop && other_action {
        return Err(workflow_syntax_error(format!(
            "workflow `{workflow}` stage `{stage}` agent_loop() must be the only executable stage action; move setup into another stage or an agent-loop adapter"
        )));
    }
    Ok((actions, contracts, agent_loop))
}

fn leading_spaces(line: &str) -> Result<usize, ShellError> {
    if line.as_bytes().contains(&b'\t') {
        return Err(workflow_syntax_error(
            "workflow block syntax requires spaces, not tabs",
        ));
    }
    Ok(line.len() - line.trim_start_matches(' ').len())
}

/// The triple quote (`"""` or `'''`) still open at the end of `line`, given
/// the one open at its start. A line that starts inside such a string is
/// text of the string, whatever its indentation.
fn open_triple_quote(line: &str, mut open: Option<&'static str>) -> Option<&'static str> {
    let mut rest = line;
    // The quote of a string that ends on this line.
    let mut single: Option<char> = None;
    while let Some(character) = rest.chars().next() {
        if let Some(delimiter) = open {
            if rest.starts_with('\\') {
                rest = &rest[1..];
                rest = rest.chars().next().map_or("", |next| &rest[next.len_utf8()..]);
            } else if rest.starts_with(delimiter) {
                open = None;
                rest = &rest[3..];
            } else {
                rest = &rest[character.len_utf8()..];
            }
            continue;
        }
        if let Some(quote) = single {
            if character == '\\' {
                rest = &rest[1..];
                rest = rest.chars().next().map_or("", |next| &rest[next.len_utf8()..]);
                continue;
            }
            if character == quote {
                single = None;
            }
            rest = &rest[character.len_utf8()..];
            continue;
        }
        if character == '#' {
            break;
        }
        if rest.starts_with("\"\"\"") {
            open = Some("\"\"\"");
            rest = &rest[3..];
        } else if rest.starts_with("'''") {
            open = Some("'''");
            rest = &rest[3..];
        } else {
            if character == '"' || character == '\'' {
                single = Some(character);
            }
            rest = &rest[character.len_utf8()..];
        }
    }
    open
}

fn delimiter_balance(source: &str) -> Option<i32> {
    let mut balance = 0_i32;
    let mut quote = None;
    let mut escaped = false;
    for character in source.chars() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == active {
                quote = None;
            }
            continue;
        }
        match character {
            '\'' | '"' => quote = Some(character),
            '(' | '[' | '{' => balance += 1,
            ')' | ']' | '}' => {
                balance -= 1;
                if balance < 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    (quote.is_none()).then_some(balance)
}

fn validate_workflow_syntax_identifier(name: &str, kind: &str) -> Result<(), ShellError> {
    let mut characters = name.chars();
    let valid = characters
        .next()
        .map(|character| character == '_' || character.is_ascii_alphabetic())
        .unwrap_or(false)
        && characters.all(|character| character == '_' || character.is_ascii_alphanumeric());
    if !valid {
        return Err(workflow_syntax_error(format!(
            "{kind} name `{name}` must be a Stone identifier"
        )));
    }
    Ok(())
}

fn workflow_syntax_error(message: impl Into<String>) -> ShellError {
    ShellError::Generic(
        GenericError::new_internal("Stone workflow syntax error", message.into())
            .with_code("stone_workflow_syntax_error")
            .with_help(
                "Use `workflow name:`, four-space `stage name(...):` blocks, direct `ensure evidence(...)` contracts, and `run name`.",
            ),
    )
}

fn lower_module(
    module: py::ModModule,
    resolve: bool,
    origin: Origin,
) -> Result<Program, ShellError> {
    let statements = lower_stmt_block(module.body)?;
    let mut program = Program { statements, origin };
    set_function_origins(&mut program.statements, &program.origin);
    if resolve {
        crate::stone_scope::resolve_program(&mut program)?;
    }
    Ok(program)
}

fn lower_stmt(statement: py::Stmt) -> Result<Stmt, ShellError> {
    match statement {
        py::Stmt::Assign(assign) => lower_assign(assign),
        py::Stmt::AugAssign(assign) => lower_aug_assign(assign),
        py::Stmt::Break(_) => Ok(Stmt::Break),
        py::Stmt::Continue(_) => Ok(Stmt::Continue),
        py::Stmt::For(for_stmt) => lower_for(for_stmt),
        py::Stmt::FunctionDef(function) => lower_function_def(function),
        py::Stmt::ClassDef(class) => lower_class(class),
        py::Stmt::If(if_stmt) => lower_if(if_stmt),
        py::Stmt::Import(import) => Err(unsupported_import_statement(&import.names)),
        py::Stmt::ImportFrom(import) => lower_import_from(import),
        py::Stmt::Pass(_) => Ok(Stmt::Pass),
        py::Stmt::Raise(raise_stmt) => lower_raise(raise_stmt),
        py::Stmt::Return(return_stmt) => lower_return(return_stmt),
        py::Stmt::Try(try_stmt) => lower_try(try_stmt),
        py::Stmt::While(while_stmt) => lower_while(while_stmt),
        py::Stmt::With(with_stmt) => lower_with(with_stmt),
        py::Stmt::Expr(expr) => Ok(Stmt::Expr(lower_expr(*expr.value)?)),
        py::Stmt::Global(_) => Err(unsupported_message(
            "global",
            "Stone has no `global`: functions read module variables but do not rebind them. Return the new value and assign it at module level (`total = add(total, x)`), or keep shared state in a dict (`state[\"total\"] += x`)",
        )),
        py::Stmt::Nonlocal(_) => Err(unsupported_message(
            "nonlocal",
            "Stone has no `nonlocal`: closures read enclosing variables but do not rebind them. Keep the state in a list or dict (`count = [0]`, then `count[0] += 1`), or return the new value",
        )),
        unsupported => Err(unsupported_statement(&unsupported)),
    }
}

fn lower_function_def(function: py::StmtFunctionDef) -> Result<Stmt, ShellError> {
    let is_async = function.is_async;
    let stage = lower_function_stage_decorator(function.decorator_list)?;
    if is_async && stage.is_some() {
        return Err(unsupported_message(
            "function definition",
            "@stage on async def is not supported yet; put async attempt control inside an undecorated helper",
        ));
    }
    if function.type_params.is_some() {
        return Err(unsupported_message(
            "function definition",
            "type parameters are not supported",
        ));
    }
    let parameters = function.parameters;
    if !parameters.posonlyargs.is_empty()
        || parameters.vararg.is_some()
        || !parameters.kwonlyargs.is_empty()
        || parameters.kwarg.is_some()
    {
        return Err(unsupported_message(
            "function definition",
            "only simple positional parameters are supported",
        ));
    }
    let mut params = Vec::with_capacity(parameters.args.len());
    for parameter in parameters.args {
        let name = parameter.name().to_string();
        let (ty, check) = match parameter.parameter.annotation.as_deref() {
            Some(annotation) => lower_annotation(annotation)?,
            None => (StoneType::Any, None),
        };
        let default = parameter
            .default
            .map(|default| lower_function_default(&name, *default))
            .transpose()?;
        params.push(FunctionParam {
            name,
            ty,
            default,
            check,
        });
    }
    let (return_type, return_check) = match function.returns {
        Some(return_type) => lower_annotation(&return_type)?,
        None => (StoneType::Any, None),
    };
    Ok(Stmt::FunctionDef(FunctionDef {
        name: function.name.to_string(),
        is_async,
        params,
        return_type,
        return_check,
        body: lower_stmt_block(function.body)?,
        origin: Origin::default(),
        stage: stage.map(Box::new),
        error_base: None,
        scope: Default::default(),
        defaults: Default::default(),
    }))
}

fn lower_function_stage_decorator(
    decorators: Vec<py::Decorator>,
) -> Result<Option<StageDecorator>, ShellError> {
    let [] = decorators.as_slice() else {
        if decorators.len() != 1 {
            return Err(unsupported_message(
                "function definition",
                "a Stone function accepts at most one @stage(...) decorator",
            ));
        }
        let decorator = decorators
            .into_iter()
            .next()
            .expect("one decorator checked");
        let py::Expr::Call(call) = decorator.expression else {
            return Err(unsupported_message(
                "function definition",
                "only @stage(...) decorators are supported; include parentheses and evidence=",
            ));
        };
        let py::Expr::Name(name) = *call.func else {
            return Err(unsupported_message(
                "function definition",
                "only the built-in @stage(...) decorator is supported",
            ));
        };
        if name.id.as_str() != "stage" {
            return Err(unsupported_message(
                "function definition",
                format!(
                    "unsupported decorator @{}; only @stage(...) is supported",
                    name.id
                ),
            ));
        }
        if !call.arguments.args.is_empty() {
            return Err(unsupported_message(
                "stage declaration",
                "@stage(...) accepts only evidence=, name=, goal=, inputs=, agent_loop=, repair=, max_attempts=, max_actions=, checkpoint=, on_fail=, max_returns=, when=, output=, and validate= keyword arguments",
            ));
        }
        let mut evidence = None;
        let mut stage_name = None;
        let mut goal = None;
        let mut inputs = None;
        let mut agent_loop = None;
        let mut repair = None;
        let mut max_attempts = None;
        let mut max_actions = None;
        let mut checkpoint = None;
        let mut on_fail = None;
        let mut max_returns = None;
        let mut when = None;
        let mut output = None;
        let mut validate = None;
        for keyword in call.arguments.keywords {
            let Some(name) = keyword.arg else {
                return Err(unsupported_message(
                    "stage declaration",
                    "@stage(...) does not support keyword spread",
                ));
            };
            let slot = match name.as_str() {
                "evidence" => &mut evidence,
                "name" => &mut stage_name,
                "goal" => &mut goal,
                "inputs" => &mut inputs,
                "agent_loop" => &mut agent_loop,
                "repair" => &mut repair,
                "max_attempts" => &mut max_attempts,
                "max_actions" => &mut max_actions,
                "checkpoint" => &mut checkpoint,
                "on_fail" => &mut on_fail,
                "max_returns" => &mut max_returns,
                "when" => &mut when,
                "output" => &mut output,
                "validate" => &mut validate,
                other => {
                    return Err(unsupported_message(
                        "stage declaration",
                        format!(
                            "unsupported @stage field `{other}`; expected evidence, name, goal, inputs, agent_loop, repair, max_attempts, max_actions, checkpoint, on_fail, max_returns, when, output, or validate"
                        ),
                    ));
                }
            };
            if slot.is_some() {
                return Err(unsupported_message(
                    "stage declaration",
                    format!("duplicate @stage field `{name}`"),
                ));
            }
            *slot = Some(lower_expr(keyword.value)?);
        }
        // A stage with output= is gated by the value it returns; evidence=
        // is then optional (None: no further gate).
        let evidence = match (evidence, &output) {
            (Some(evidence), _) => evidence,
            (None, Some(_)) => Expr::None,
            (None, None) => {
                return Err(unsupported_message(
                    "stage declaration",
                    "@stage(...) requires evidence= so advancement is explicitly gated, or output= naming the record type the stage returns",
                ))
            }
        };
        if validate.is_some() && output.is_none() {
            return Err(unsupported_message(
                "stage declaration",
                "@stage validate= checks the value the stage returns, so it needs output= naming that value's record type",
            ));
        }
        return Ok(Some(StageDecorator {
            evidence,
            name: stage_name,
            goal,
            inputs,
            agent_loop,
            repair,
            max_attempts,
            max_actions,
            checkpoint,
            on_fail,
            max_returns,
            when,
            output,
            validate,
        }));
    };
    Ok(None)
}

fn lower_function_default(name: &str, default: py::Expr) -> Result<Expr, ShellError> {
    let literal = match &default {
        py::Expr::List(list) if list.elts.is_empty() => "[]",
        py::Expr::List(_) => "[...]",
        py::Expr::Dict(dict) if dict.items.is_empty() => "{}",
        py::Expr::Dict(_) => "{...}",
        py::Expr::Set(_) => "{...}",
        _ => return lower_expr(default),
    };
    Err(unsupported_message(
        "function definition",
        mutable_default_message(name, literal),
    ))
}

/// Prescriptive rejection of `def f(name=[])`. Python evaluates a default once
/// and shares it across calls, which models rarely intend.
pub(crate) fn mutable_default_message(name: &str, literal: &str) -> String {
    format!(
        "mutable default parameter value `{name}={literal}` is not supported: Python creates the default once and shares it across calls. Use `{name}=None` and create the value inside the function: `if {name} is None: {name} = {literal}`"
    )
}

/// Prescriptive rejection of `finally`. Runtime resources are released by the
/// host when an attempt ends, so cleanup code is only needed for the program's
/// own state; Joe-E's catch-clean-reraise form covers that.
pub(crate) const FINALLY_UNSUPPORTED: &str = "`finally` is not part of Stone: the host releases runtime resources (attempts, daemons, open files) when an attempt ends. For your own cleanup, use `except Exception as error:` with the cleanup followed by `raise error`, and repeat the cleanup after the try statement for the success path";

/// Prescriptive rejection of bare `except:`. Stone has no `BaseException`,
/// so the only difference from `except Exception` would be hiding which
/// error the handler expects; requiring a type keeps handlers explicit.
pub(crate) const BARE_EXCEPT_UNSUPPORTED: &str = "bare `except:` is not supported: name the error type. Use `except Exception as error:` to handle any error, or a narrower type such as `except FileNotFoundError as error:` or `except (KeyError, IndexError) as error:`";

const EXCEPT_TYPE_SHAPE_UNSUPPORTED: &str = "an except handler names an error type or a tuple of error types, such as `except ValueError as error:` or `except (KeyError, IndexError) as error:`";

const CLASS_UNSUPPORTED: &str = "a class is a record (`class Plan(Record):` with typed fields such as `steps: list[str]`) or an error type (`class ConfigError(Exception):` with typed fields). Use def functions for behavior";

/// Base names that make a class a record. `BaseModel` is accepted so that
/// pydantic-style code works; only typed fields are supported.
const RECORD_BASES: &[&str] = &["Record", "BaseModel"];

/// `class X(Record):`, `class X(BaseModel):`, or `@dataclass class X:` is a
/// record; any other base makes an error class.
fn lower_class(class: py::StmtClassDef) -> Result<Stmt, ShellError> {
    let base = match class.arguments.as_deref() {
        None => None,
        Some(arguments) if arguments.keywords.is_empty() && arguments.args.is_empty() => None,
        Some(arguments) if arguments.keywords.is_empty() && arguments.args.len() == 1 => {
            match &arguments.args[0] {
                py::Expr::Name(base) => Some(base.id.to_string()),
                _ => return Err(unsupported_message("class definition", CLASS_UNSUPPORTED)),
            }
        }
        Some(arguments) if !arguments.keywords.is_empty() => {
            return Err(unsupported_message(
                "class definition",
                format!(
                    "class `{}` takes no keyword arguments: write `class {}(Record):` with typed fields",
                    class.name, class.name
                ),
            ));
        }
        Some(_) => {
            return Err(unsupported_message(
                "class definition",
                format!(
                    "class `{}` has more than one base: a record has the single base `Record`, an error class a single error type",
                    class.name
                ),
            ))
        }
    };
    let dataclass = match class.decorator_list.as_slice() {
        [] => false,
        [decorator] if matches!(&decorator.expression, py::Expr::Name(name) if name.id.as_str() == "dataclass") => {
            true
        }
        _ => {
            return Err(unsupported_message(
                "class definition",
                format!(
                    "class `{}` decorators are not supported; a record is `class {}(Record):` (plain `@dataclass` is accepted too)",
                    class.name, class.name
                ),
            ))
        }
    };
    if class.type_params.is_some() {
        return Err(unsupported_message(
            "class definition",
            "generic classes (`class X[T]`) are not supported",
        ));
    }
    match (dataclass, base.as_deref()) {
        (true, None) => lower_record_class(class),
        (true, Some(base)) => Err(unsupported_message(
            "class definition",
            format!(
                "`@dataclass class {}({base})` is not supported: a record is `@dataclass class {}:` or `class {}(Record):`, and records do not inherit",
                class.name, class.name, class.name
            ),
        )),
        (false, Some(base)) if RECORD_BASES.contains(&base) => lower_record_class(class),
        (false, Some(_)) => lower_error_class(class),
        (false, None) => Err(unsupported_message("class definition", CLASS_UNSUPPORTED)),
    }
}

fn lower_record_class(class: py::StmtClassDef) -> Result<Stmt, ShellError> {
    let name = class.name.to_string();
    let mut doc = None;
    let mut fields: Vec<RecordFieldDef> = Vec::new();
    for (index, statement) in class.body.into_iter().enumerate() {
        match statement {
            py::Stmt::Pass(_) => {}
            py::Stmt::Expr(expr) if index == 0 => match *expr.value {
                py::Expr::StringLiteral(text) => doc = Some(text.value.to_string()),
                _ => return Err(record_body_error(&name)),
            },
            py::Stmt::AnnAssign(field) => {
                let py::Expr::Name(target) = *field.target else {
                    return Err(unsupported_message(
                        "class definition",
                        format!("record `{name}` fields are simple names: `path: str`"),
                    ));
                };
                let field_name = target.id.to_string();
                if fields.iter().any(|field| field.name == field_name) {
                    return Err(unsupported_message(
                        "class definition",
                        format!("record `{name}` declares field `{field_name}` twice"),
                    ));
                }
                let ty = lower_type_expr(&field.annotation)?;
                let (default, limits) = match field.value.map(|value| *value) {
                    Some(py::Expr::Call(call)) if is_field_call(&call) => {
                        lower_field_call(&name, &field_name, &ty, call)?
                    }
                    Some(value) => (
                        Some(lower_record_default(&name, &field_name, value)?),
                        FieldLimits::default(),
                    ),
                    None => (None, FieldLimits::default()),
                };
                fields.push(RecordFieldDef {
                    name: field_name,
                    ty,
                    default,
                    limits,
                });
            }
            py::Stmt::Assign(assign) => {
                let target = match assign.targets.as_slice() {
                    [py::Expr::Name(target)] => target.id.to_string(),
                    _ => "name".to_string(),
                };
                return Err(unsupported_message(
                    "class definition",
                    format!(
                        "record `{name}` field `{target}` needs a type: `{target}: int = ...`. Records have typed fields only"
                    ),
                ));
            }
            py::Stmt::FunctionDef(method) => {
                return Err(unsupported_message(
                    "class definition",
                    format!(
                        "record `{name}` cannot define method `{}`: records have typed fields only. Write a def function that takes the record: `def {}(item: {name}):`",
                        method.name, method.name
                    ),
                ));
            }
            _ => return Err(record_body_error(&name)),
        }
    }
    Ok(Stmt::RecordDef(Box::new(RecordDef { name, doc, fields })))
}

fn record_body_error(name: &str) -> ShellError {
    unsupported_message(
        "class definition",
        format!(
            "record `{name}` body may contain only a docstring, `pass`, and typed fields such as `path: str` or `retries: int = 0`"
        ),
    )
}

/// A record field default is a literal (`0`, `"x"`, `None`, `[]`, `{}`, or a
/// list or dict of literals). It is evaluated for each new record, so a
/// default list is never shared between records.
fn lower_record_default(record: &str, field: &str, value: py::Expr) -> Result<Expr, ShellError> {
    let expr = lower_expr(value)?;
    if is_literal_expr(&expr) {
        Ok(expr)
    } else {
        Err(unsupported_message(
            "class definition",
            format!(
                "record `{record}` field `{field}` default must be a literal such as `0`, `\"\"`, `None`, `[]`, or `{{}}`; compute other values when you create the record"
            ),
        ))
    }
}

fn is_field_call(call: &py::ExprCall) -> bool {
    matches!(call.func.as_ref(), py::Expr::Name(name) if name.id.as_str() == "Field")
}

const FIELD_KEYWORDS: &str =
    "default, default_factory, ge, gt, le, lt, min_length, max_length, description";

/// pydantic's `Field(default, ge=..., le=..., min_length=..., max_length=...,
/// description=...)` as a record field's default. `Field(...)` and
/// `Field()` without a default mean the field is required.
fn lower_field_call(
    record: &str,
    field: &str,
    ty: &TypeExpr,
    call: py::ExprCall,
) -> Result<(Option<Expr>, FieldLimits), ShellError> {
    let error = |message: String| {
        unsupported_message(
            "class definition",
            format!("record `{record}` field `{field}`: {message}"),
        )
    };
    let mut default = None;
    let mut limits = FieldLimits::default();
    let set_default = |value: py::Expr, default: &mut Option<Expr>| -> Result<(), ShellError> {
        if default.is_some() {
            return Err(error("Field() got its default twice".to_string()));
        }
        if !matches!(value, py::Expr::EllipsisLiteral(_)) {
            *default = Some(lower_record_default(record, field, value)?);
        }
        Ok(())
    };
    let arguments = call.arguments;
    let mut positional = arguments.args.into_vec().into_iter();
    if let Some(value) = positional.next() {
        set_default(value, &mut default)?;
    }
    if positional.next().is_some() {
        return Err(error(format!(
            "Field() takes at most one positional value, the default; name the others: {FIELD_KEYWORDS}"
        )));
    }
    for keyword in arguments.keywords.into_vec() {
        let Some(name) = keyword.arg.map(|arg| arg.to_string()) else {
            return Err(error(
                "Field(**options) is not supported; write each option".to_string(),
            ));
        };
        let value = keyword.value;
        match name.as_str() {
            "default" => set_default(value, &mut default)?,
            "default_factory" => {
                let empty = match &value {
                    py::Expr::Name(factory) if factory.id.as_str() == "list" => Expr::List(Vec::new()),
                    py::Expr::Name(factory) if factory.id.as_str() == "dict" => Expr::Record(Vec::new()),
                    _ => {
                        return Err(error(
                            "default_factory may be `list` or `dict`; for other values use a literal default".to_string(),
                        ))
                    }
                };
                if default.replace(empty).is_some() {
                    return Err(error("Field() got its default twice".to_string()));
                }
            }
            "ge" | "gt" | "le" | "lt" => {
                let bound = match lower_expr(value)? {
                    Expr::Int(text) => text.parse::<f64>().ok(),
                    Expr::Float(number) => Some(number),
                    Expr::Neg(inner) => match *inner {
                        Expr::Int(text) => text.parse::<f64>().ok().map(|number| -number),
                        Expr::Float(number) => Some(-number),
                        _ => None,
                    },
                    _ => None,
                };
                let Some(bound) = bound else {
                    return Err(error(format!("{name}= must be a number literal")));
                };
                let slot = match name.as_str() {
                    "ge" => &mut limits.ge,
                    "gt" => &mut limits.gt,
                    "le" => &mut limits.le,
                    _ => &mut limits.lt,
                };
                *slot = Some(bound);
            }
            "min_length" | "max_length" => {
                let length = match lower_expr(value)? {
                    Expr::Int(text) => text.parse::<u64>().ok(),
                    _ => None,
                };
                let Some(length) = length else {
                    return Err(error(format!(
                        "{name}= must be a whole number, zero or more"
                    )));
                };
                if name == "min_length" {
                    limits.min_length = Some(length);
                } else {
                    limits.max_length = Some(length);
                }
            }
            "description" => match lower_expr(value)? {
                Expr::String(text) => limits.description = Some(text),
                _ => return Err(error("description= must be a string literal".to_string())),
            },
            other => {
                return Err(error(format!(
                    "Field() option `{other}` is not supported; Stone accepts {FIELD_KEYWORDS}"
                )))
            }
        }
    }
    if limits.has_number_bounds()
        && !type_expr_has(ty, &|ty| matches!(ty, TypeExpr::Int | TypeExpr::Float))
    {
        return Err(error(
            "ge/gt/le/lt limit numbers, but the field's type has no int or float".to_string(),
        ));
    }
    if limits.has_length_bounds()
        && !type_expr_has(ty, &|ty| {
            matches!(ty, TypeExpr::Str | TypeExpr::List(_) | TypeExpr::Dict(_))
        })
    {
        return Err(error(
            "min_length/max_length limit strings, lists, and dicts, but the field's type has none of them".to_string(),
        ));
    }
    Ok((default, limits))
}

/// Whether a type, or a member of a union, satisfies `test`. A named type
/// may be an alias, so it is given the benefit of the doubt.
fn type_expr_has(ty: &TypeExpr, test: &dyn Fn(&TypeExpr) -> bool) -> bool {
    match ty {
        TypeExpr::Union(members) => members.iter().any(|member| type_expr_has(member, test)),
        TypeExpr::Named(_) | TypeExpr::Any => true,
        other => test(other),
    }
}

fn is_literal_expr(expr: &Expr) -> bool {
    match expr {
        Expr::None | Expr::Bool(_) | Expr::Int(_) | Expr::Float(_) | Expr::String(_) => true,
        Expr::Neg(inner) => matches!(**inner, Expr::Int(_) | Expr::Float(_)),
        Expr::List(items) | Expr::Tuple(items) => items.iter().all(is_literal_expr),
        Expr::Record(entries) => entries.iter().all(|(_, value)| is_literal_expr(value)),
        _ => false,
    }
}

/// Lower a model-defined error class to the constructor function that builds
/// its record. The class has fields only, so the constructor is the whole
/// class: `ConfigError("bad", path="x")` returns
/// `{"type": "ConfigError", "message": "bad", "path": "x"}`.
fn lower_error_class(class: py::StmtClassDef) -> Result<Stmt, ShellError> {
    let name = class.name.to_string();
    if !class.decorator_list.is_empty() || class.type_params.is_some() {
        return Err(unsupported_message("class definition", CLASS_UNSUPPORTED));
    }
    let base = match class.arguments.as_deref() {
        Some(arguments) if arguments.keywords.is_empty() && arguments.args.len() == 1 => {
            match &arguments.args[0] {
                py::Expr::Name(base) => base.id.to_string(),
                _ => return Err(unsupported_message("class definition", CLASS_UNSUPPORTED)),
            }
        }
        _ => return Err(unsupported_message("class definition", CLASS_UNSUPPORTED)),
    };
    let mut params = vec![FunctionParam {
        name: "message".to_string(),
        ty: StoneType::Str,
        default: Some(Expr::String(String::new())),
        check: None,
    }];
    let mut fields = vec![
        ("type".to_string(), Expr::String(name.clone())),
        ("message".to_string(), Expr::Name("message".to_string())),
    ];
    for (index, statement) in class.body.into_iter().enumerate() {
        match statement {
            py::Stmt::Pass(_) => {}
            py::Stmt::Expr(expr)
                if index == 0 && matches!(*expr.value, py::Expr::StringLiteral(_)) => {}
            py::Stmt::AnnAssign(field) => {
                let py::Expr::Name(target) = *field.target else {
                    return Err(unsupported_message(
                        "class definition",
                        format!("error class `{name}` fields are simple names: `path: str`"),
                    ));
                };
                let field_name = target.id.to_string();
                if matches!(field_name.as_str(), "type" | "message") {
                    return Err(unsupported_message(
                        "class definition",
                        format!(
                            "error class `{name}` cannot redefine the `{field_name}` field; every error already carries `type` and `message`"
                        ),
                    ));
                }
                let ty = lower_type_annotation(&field.annotation)?;
                let default = field
                    .value
                    .map(|value| lower_function_default(&field_name, *value))
                    .transpose()?;
                fields.push((field_name.clone(), Expr::Name(field_name.clone())));
                params.push(FunctionParam {
                    name: field_name,
                    ty,
                    default,
                    check: None,
                });
            }
            py::Stmt::FunctionDef(method) => {
                return Err(unsupported_message(
                    "class definition",
                    format!(
                        "error class `{name}` cannot define method `{}`: error classes have typed fields only. Pass values as fields (`{name}(\"message\", field=value)`) and use def functions for behavior",
                        method.name
                    ),
                ));
            }
            _ => {
                return Err(unsupported_message(
                    "class definition",
                    format!(
                        "error class `{name}` body may contain only a docstring, `pass`, and typed fields such as `path: str` or `retries: int = 0`"
                    ),
                ));
            }
        }
    }
    Ok(Stmt::FunctionDef(FunctionDef {
        name,
        is_async: false,
        params,
        return_type: StoneType::Record,
        return_check: None,
        body: vec![Stmt::Return(Some(Expr::Record(fields)))].into(),
        origin: Origin::default(),
        stage: None,
        error_base: Some(base),
        scope: Default::default(),
        defaults: Default::default(),
    }))
}

fn lower_return(return_stmt: py::StmtReturn) -> Result<Stmt, ShellError> {
    Ok(Stmt::Return(
        return_stmt
            .value
            .map(|value| lower_expr(*value))
            .transpose()?,
    ))
}

fn lower_raise(raise_stmt: py::StmtRaise) -> Result<Stmt, ShellError> {
    if raise_stmt.cause.is_some() {
        return Err(unsupported_message(
            "raise statement",
            "raise ... from ... is not supported; raise a string or structured error record directly",
        ));
    }
    Ok(Stmt::Raise(
        raise_stmt.exc.map(|value| lower_expr(*value)).transpose()?,
    ))
}

fn lower_type_annotation(annotation: &py::Expr) -> Result<StoneType, ShellError> {
    match annotation {
        py::Expr::Name(name) => match name.id.as_str() {
            "Any" | "any" => Ok(StoneType::Any),
            "attempt_acceptance" => Ok(StoneType::AttemptAcceptance),
            "attempt_best" => Ok(StoneType::AttemptBest),
            "attempt_failure" => Ok(StoneType::AttemptFailure),
            "attempt_handle" => Ok(StoneType::AttemptHandle),
            "attempt_outcome" => Ok(StoneType::AttemptOutcome),
            "attempt_scope" => Ok(StoneType::AttemptScope),
            "bool" => Ok(StoneType::Bool),
            "float" => Ok(StoneType::Float),
            "int" => Ok(StoneType::Int),
            "list" => Ok(StoneType::List),
            "None" => Ok(StoneType::None),
            "record" | "dict" => Ok(StoneType::Record),
            "semantic_frontier" => Ok(StoneType::SemanticFrontier),
            "str" => Ok(StoneType::Str),
            other => Err(unsupported_message(
                "type annotation",
                format!("unsupported type `{other}`"),
            )),
        },
        py::Expr::NoneLiteral(_) => Ok(StoneType::None),
        py::Expr::Subscript(subscript) => match subscript.value.as_ref() {
            py::Expr::Name(name) if name.id.as_str() == "list" => Ok(StoneType::List),
            _ => Err(unsupported_message(
                "type annotation",
                "only list[T] generic annotations are supported",
            )),
        },
        unsupported => Err(unsupported_message(
            "type annotation",
            format!(
                "`{}` cannot be used as an annotation; use str, int, float, bool, None, list[T], dict, a record class, or a union such as `str | None`",
                python_node_name(unsupported)
            ),
        )),
    }
}

/// A parameter or return annotation: the simple `StoneType` when it can
/// express it (unchanged behavior), otherwise a `TypeExpr` checked at the
/// call (`Plan`, `Plan | None`, `Literal["a", "b"]`).
fn lower_annotation(annotation: &py::Expr) -> Result<(StoneType, Option<TypeExpr>), ShellError> {
    if let Ok(ty) = lower_type_annotation(annotation) {
        return Ok((ty, None));
    }
    Ok((StoneType::Any, Some(lower_type_expr(annotation)?)))
}

const TUPLE_TYPE_UNSUPPORTED: &str = "tuple and set types are not supported in annotations; use `list[T]`, or a record for a fixed group of fields";

/// A type annotation as a `TypeExpr` (record fields, `output=` types, and
/// annotations `StoneType` cannot express).
pub(crate) fn lower_type_expr(annotation: &py::Expr) -> Result<TypeExpr, ShellError> {
    match annotation {
        py::Expr::Name(name) => type_expr_for_name(name.id.as_str()),
        py::Expr::NoneLiteral(_) => Ok(TypeExpr::None),
        py::Expr::StringLiteral(text) => {
            // A forward reference such as `children: list["Tree"]`.
            let text = text.value.to_string();
            if is_type_name(&text) {
                type_expr_for_name(&text)
            } else {
                Err(unsupported_message(
                    "type annotation",
                    format!("the string annotation {text:?} is not a type name; write the type itself, such as `list[str]`"),
                ))
            }
        }
        py::Expr::BinOp(bin_op) if matches!(bin_op.op, py::Operator::BitOr) => Ok(type_union(vec![
            lower_type_expr(&bin_op.left)?,
            lower_type_expr(&bin_op.right)?,
        ])),
        py::Expr::Subscript(subscript) => {
            let py::Expr::Name(base) = subscript.value.as_ref() else {
                return Err(type_expr_shape_error());
            };
            let args = match subscript.slice.as_ref() {
                py::Expr::Tuple(tuple) => tuple.elts.iter().collect::<Vec<_>>(),
                other => vec![other],
            };
            let base = base.id.as_str();
            match base {
                "list" | "List" => match args.as_slice() {
                    [element] => Ok(TypeExpr::List(Box::new(lower_type_expr(element)?))),
                    _ => Err(unsupported_message(
                        "type annotation",
                        "`list[T]` takes one element type, such as `list[str]`",
                    )),
                },
                "dict" | "Dict" => match args.as_slice() {
                    [key, value] => {
                        if lower_type_expr(key)? != TypeExpr::Str {
                            return Err(unsupported_message(
                                "type annotation",
                                "dict keys are strings in Stone: write `dict[str, T]`",
                            ));
                        }
                        Ok(TypeExpr::Dict(Box::new(lower_type_expr(value)?)))
                    }
                    _ => Err(unsupported_message(
                        "type annotation",
                        "`dict[K, V]` takes a key and a value type, such as `dict[str, int]`",
                    )),
                },
                "Optional" => match args.as_slice() {
                    [inner] => Ok(type_union(vec![lower_type_expr(inner)?, TypeExpr::None])),
                    _ => Err(unsupported_message(
                        "type annotation",
                        "`Optional[T]` takes one type; it means `T | None`",
                    )),
                },
                "Union" => Ok(type_union(
                    args.into_iter()
                        .map(lower_type_expr)
                        .collect::<Result<Vec<_>, _>>()?,
                )),
                "Literal" => lower_literal_type(&args),
                "Annotated" => Err(unsupported_message(
                    "type annotation",
                    "`Annotated[T, Field(...)]` is not supported; in a record write the limits as the default: `count: int = Field(ge=0)`",
                )),
                "tuple" | "Tuple" | "set" | "Set" | "frozenset" | "FrozenSet" => Err(
                    unsupported_message("type annotation", TUPLE_TYPE_UNSUPPORTED),
                ),
                other => Err(unsupported_message(
                    "type annotation",
                    format!(
                        "`{other}[...]` is not a supported type; use `list[T]`, `dict[str, T]`, `Literal[...]`, `Optional[T]`, or `A | B`"
                    ),
                )),
            }
        }
        py::Expr::Attribute(attribute) => Err(unsupported_message(
            "type annotation",
            format!(
                "write `{}` without the module prefix (add `from typing import {}` if you like; it is accepted and changes nothing)",
                attribute.attr, attribute.attr
            ),
        )),
        _ => Err(type_expr_shape_error()),
    }
}

fn type_expr_shape_error() -> ShellError {
    unsupported_message(
        "type annotation",
        "a type is a name (`str`, `int`, `float`, `bool`, `None`, `Any`, or a record), `list[T]`, `dict[str, T]`, `Literal[...]`, `Optional[T]`, or a union `A | B`",
    )
}

fn type_expr_for_name(name: &str) -> Result<TypeExpr, ShellError> {
    Ok(match name {
        "Any" | "any" | "object" => TypeExpr::Any,
        "str" => TypeExpr::Str,
        "int" => TypeExpr::Int,
        "float" => TypeExpr::Float,
        "bool" => TypeExpr::Bool,
        "None" => TypeExpr::None,
        "Model" => TypeExpr::Model,
        "list" | "List" => TypeExpr::List(Box::new(TypeExpr::Any)),
        "dict" | "Dict" | "record" => TypeExpr::Dict(Box::new(TypeExpr::Any)),
        "Optional" | "Union" | "Literal" => {
            return Err(unsupported_message(
                "type annotation",
                format!("`{name}` needs its types in brackets, such as `{name}[str]`"),
            ))
        }
        "tuple" | "Tuple" | "set" | "Set" | "frozenset" | "FrozenSet" => {
            return Err(unsupported_message("type annotation", TUPLE_TYPE_UNSUPPORTED))
        }
        "attempt_acceptance" | "attempt_best" | "attempt_failure" | "attempt_handle"
        | "attempt_outcome" | "attempt_scope" | "semantic_frontier" => {
            return Err(unsupported_message(
                "type annotation",
                format!("`{name}` can be used only on its own as an annotation, not inside another type"),
            ))
        }
        other => TypeExpr::Named(other.to_string()),
    })
}

fn is_type_name(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn lower_literal_type(args: &[&py::Expr]) -> Result<TypeExpr, ShellError> {
    let mut values = Vec::new();
    let mut has_none = false;
    for arg in args {
        match lower_expr((*arg).clone())? {
            Expr::String(text) => values.push(LiteralValue::Str(text)),
            Expr::Bool(value) => values.push(LiteralValue::Bool(value)),
            Expr::None => has_none = true,
            Expr::Int(text) => values.push(LiteralValue::Int(parse_literal_int(&text)?)),
            Expr::Neg(inner) => match *inner {
                Expr::Int(text) => values.push(LiteralValue::Int(-parse_literal_int(&text)?)),
                _ => return Err(literal_type_error()),
            },
            _ => return Err(literal_type_error()),
        }
    }
    if values.is_empty() && !has_none {
        return Err(literal_type_error());
    }
    let mut members = Vec::new();
    if !values.is_empty() {
        members.push(TypeExpr::Literal(values));
    }
    if has_none {
        members.push(TypeExpr::None);
    }
    Ok(type_union(members))
}

fn parse_literal_int(text: &str) -> Result<i64, ShellError> {
    text.parse::<i64>().map_err(|_| literal_type_error())
}

fn literal_type_error() -> ShellError {
    unsupported_message(
        "type annotation",
        "`Literal[...]` takes strings, integers, booleans, or None, such as `Literal[\"read\", \"edit\"]`",
    )
}

/// Flatten nested unions and drop duplicates; one member is just that type.
pub(crate) fn type_union(members: Vec<TypeExpr>) -> TypeExpr {
    let mut flat: Vec<TypeExpr> = Vec::new();
    for member in members {
        let parts = match member {
            TypeExpr::Union(parts) => parts,
            other => vec![other],
        };
        for part in parts {
            if !flat.contains(&part) {
                flat.push(part);
            }
        }
    }
    if flat.len() == 1 {
        flat.pop().expect("one member")
    } else {
        TypeExpr::Union(flat)
    }
}

fn lower_assign(assign: py::StmtAssign) -> Result<Stmt, ShellError> {
    let [target] = assign.targets.as_slice() else {
        return Err(unsupported_message(
            "assignment",
            "multiple assignment targets are not supported yet",
        ));
    };

    let target = lower_assign_target(target)?;

    Ok(Stmt::Assign {
        target,
        value: lower_expr(*assign.value)?,
    })
}

fn lower_assign_target(target: &py::Expr) -> Result<AssignTarget, ShellError> {
    match target {
        py::Expr::Name(name) => Ok(AssignTarget::Name(name.id.to_string())),
        py::Expr::Tuple(tuple) => lower_tuple_assign_targets(&tuple.elts),
        py::Expr::List(list) => lower_tuple_assign_targets(&list.elts),
        py::Expr::Subscript(subscript) => Ok(AssignTarget::Subscript {
            value: Box::new(lower_assign_base(subscript.value.as_ref())?),
            index: lower_expr(*subscript.slice.clone())?,
        }),
        py::Expr::Attribute(attribute) => Ok(AssignTarget::Attribute {
            value: Box::new(lower_assign_base(attribute.value.as_ref())?),
            attr: attribute.attr.to_string(),
        }),
        _ => Err(unsupported_message(
            "assignment",
            "cannot assign to this expression; assign to a name, `x[key]`, `x.field`, or unpack into `a, b`",
        )),
    }
}

/// The object `base[...] = v` or `base.f = v` changes: a name or a chain of
/// items and fields of one, or any other expression (`f()`, `d.get(k)`),
/// evaluated once.
fn lower_assign_base(base: &py::Expr) -> Result<AssignTarget, ShellError> {
    match base {
        py::Expr::Name(_) | py::Expr::Subscript(_) | py::Expr::Attribute(_) => {
            lower_assign_target(base)
        }
        py::Expr::Tuple(_) | py::Expr::List(_) => lower_assign_target(base),
        other => Ok(AssignTarget::Expr(lower_expr(other.clone())?)),
    }
}

fn lower_tuple_assign_targets(elements: &[py::Expr]) -> Result<AssignTarget, ShellError> {
    if elements.iter().any(|element| !matches!(element, py::Expr::Name(_))) {
        let mut targets = Vec::with_capacity(elements.len());
        for element in elements {
            match element {
                py::Expr::Name(_) | py::Expr::Subscript(_) | py::Expr::Attribute(_) => {
                    targets.push(lower_assign_target(element)?)
                }
                py::Expr::Starred(_) => {
                    return Err(unsupported_message(
                        "assignment",
                        "starred unpacking (`a, *rest = ...`) is not supported; slice instead: `a = xs[0]` and `rest = xs[1:]`",
                    ))
                }
                _ => {
                    return Err(unsupported_message(
                        "assignment",
                        "unpacking targets must be names, `x[key]`, or `x.field`; nested unpacking is not supported",
                    ))
                }
            }
        }
        return Ok(AssignTarget::Unpack(targets));
    }
    let mut targets = Vec::with_capacity(elements.len());
    for element in elements {
        if let py::Expr::Name(name) = element {
            targets.push(name.id.to_string());
        }
    }
    if targets.is_empty() {
        return Err(unsupported_message(
            "assignment",
            "empty tuple/list destructuring is not supported",
        ));
    }
    Ok(AssignTarget::Tuple(targets))
}

fn lower_aug_assign(assign: py::StmtAugAssign) -> Result<Stmt, ShellError> {
    let target = lower_assign_target(&assign.target)?;
    let op = match assign.op {
        py::Operator::Add => AugOp::Add,
        py::Operator::Sub => AugOp::Sub,
        py::Operator::Mult => AugOp::Mul,
        py::Operator::Div => AugOp::Div,
        py::Operator::FloorDiv => AugOp::FloorDiv,
        py::Operator::Mod => AugOp::Mod,
        py::Operator::BitAnd => AugOp::BitAnd,
        py::Operator::BitOr => AugOp::BitOr,
        py::Operator::BitXor => AugOp::BitXor,
        py::Operator::LShift => AugOp::LShift,
        py::Operator::RShift => AugOp::RShift,
        py::Operator::Pow => {
            return Err(unsupported_message(
                "augmented assignment",
                "Stone has no `**=` (no power operator); multiply instead, such as `x = x * x`",
            ));
        }
        unsupported => {
            return Err(unsupported_message(
                "augmented assignment",
                format!("Stone has no `{}=` operator", operator_text(&unsupported)),
            ));
        }
    };
    Ok(Stmt::AugAssign {
        target,
        op,
        value: lower_expr(*assign.value)?,
    })
}

fn lower_try(try_stmt: py::StmtTry) -> Result<Stmt, ShellError> {
    if try_stmt.is_star {
        return Err(unsupported_message(
            "try statement",
            "except* handlers are not supported",
        ));
    }
    if !try_stmt.orelse.is_empty() {
        return Err(unsupported_message(
            "try statement",
            "try/else is not supported yet",
        ));
    }
    if !try_stmt.finalbody.is_empty() {
        return Err(unsupported_message("try statement", FINALLY_UNSUPPORTED));
    }
    if try_stmt.handlers.is_empty() {
        return Err(unsupported_message(
            "try statement",
            "try requires at least one except handler",
        ));
    }
    let mut handlers = Vec::with_capacity(try_stmt.handlers.len());
    for handler in try_stmt.handlers {
        let py::ExceptHandler::ExceptHandler(handler) = handler;
        let types = match handler.type_.as_deref() {
            None => {
                return Err(unsupported_message(
                    "try statement",
                    BARE_EXCEPT_UNSUPPORTED,
                ));
            }
            Some(py::Expr::Name(name)) => {
                let name = name.id.as_str();
                if name.starts_with(|c: char| c.is_ascii_lowercase()) {
                    // Error types are CapWords; a lowercase name is almost
                    // always an attempt to bind the error (`except error:`).
                    return Err(unsupported_message(
                        "try statement",
                        format!(
                            "unsupported exception handler `except {name}:`; Stone does not treat a handler name as an error binding; use `except Exception as {name}:` to bind the error, or a specific type such as `except FileNotFoundError as {name}:`",
                        ),
                    ));
                }
                vec![name.to_string()]
            }
            Some(py::Expr::Tuple(tuple)) if !tuple.elts.is_empty() => {
                let mut types = Vec::with_capacity(tuple.elts.len());
                for element in &tuple.elts {
                    let py::Expr::Name(name) = element else {
                        return Err(unsupported_message(
                            "try statement",
                            EXCEPT_TYPE_SHAPE_UNSUPPORTED,
                        ));
                    };
                    types.push(name.id.to_string());
                }
                types
            }
            Some(_) => {
                return Err(unsupported_message(
                    "try statement",
                    EXCEPT_TYPE_SHAPE_UNSUPPORTED,
                ));
            }
        };
        handlers.push(ExceptHandler {
            types,
            name: handler.name.map(|name| name.to_string()),
            body: lower_stmt_block(handler.body)?,
        });
    }
    Ok(Stmt::Try {
        body: lower_stmt_block(try_stmt.body)?,
        handlers,
    })
}

fn lower_for(for_stmt: py::StmtFor) -> Result<Stmt, ShellError> {
    if for_stmt.is_async {
        return Err(unsupported_message(
            "for statement",
            "async for statements are not supported",
        ));
    }
    if !for_stmt.orelse.is_empty() {
        return Err(unsupported_message(
            "for statement",
            "for/else is not supported yet",
        ));
    }
    let offset = u32::from(ruff_text_size::Ranged::start(&for_stmt));
    let (targets, unpacks) = lower_loop_targets(*for_stmt.target)?;
    let body = lower_stmt_block(for_stmt.body)?;
    let body = if unpacks.is_empty() {
        body
    } else {
        // `for a, (b, c) in xs:` runs as `for a, item in xs:` with
        // `b, c = item` first in the body.
        let offsets = body.offsets().to_vec();
        let mut block = Block::new();
        for (hidden, names) in unpacks {
            block.push_at(
                Stmt::Assign {
                    target: AssignTarget::Tuple(names),
                    value: Expr::Name(hidden),
                },
                offset,
            );
        }
        for (index, statement) in body.into_vec().into_iter().enumerate() {
            block.push_at(statement, offsets.get(index).copied().unwrap_or(offset));
        }
        block
    };
    Ok(Stmt::For {
        targets,
        iter: lower_expr(*for_stmt.iter)?,
        body,
    })
}

/// A loop target's names. A nested tuple (`for a, (b, c) in ...`) is bound
/// to a hidden name, returned with the names to unpack from it, outer
/// tuples first.
fn lower_loop_targets(
    target: py::Expr,
) -> Result<(Vec<String>, Vec<(String, Vec<String>)>), ShellError> {
    let mut unpacks = Vec::new();
    let targets = match target {
        py::Expr::Name(target) => vec![target.id.to_string()],
        py::Expr::Tuple(_) | py::Expr::List(_) => flatten_loop_target(target, &mut unpacks)?,
        _ => {
            return Err(unsupported_message(
                "for statement",
                "a loop target is a name or a tuple of names, such as `for k, v in d.items()` or `for i, (k, v) in enumerate(pairs)`",
            ))
        }
    };
    Ok((targets, unpacks))
}

fn flatten_loop_target(
    target: py::Expr,
    unpacks: &mut Vec<(String, Vec<String>)>,
) -> Result<Vec<String>, ShellError> {
    let elements = match target {
        py::Expr::Tuple(tuple) => tuple.elts,
        py::Expr::List(list) => list.elts,
        _ => unreachable!("only tuples and lists are flattened"),
    };
    if elements.is_empty() {
        return Err(unsupported_message(
            "for statement",
            "empty tuple loop targets are not supported",
        ));
    }
    let mut names = Vec::with_capacity(elements.len());
    for element in elements {
        match element {
            py::Expr::Name(name) => names.push(name.id.to_string()),
            nested @ (py::Expr::Tuple(_) | py::Expr::List(_)) => {
                // Named after where the tuple is written, so it is unique
                // within the source and the same on every lowering.
                let offset = u32::from(ruff_text_size::Ranged::start(&nested));
                let hidden = format!("__loop_item_{offset}");
                names.push(hidden.clone());
                let slot = unpacks.len();
                unpacks.push((hidden, Vec::new()));
                let inner = flatten_loop_target(nested, unpacks)?;
                unpacks[slot].1 = inner;
            }
            py::Expr::Starred(_) => {
                return Err(unsupported_message(
                    "for statement",
                    "starred loop targets (`for a, *rest in ...`) are not supported; bind the item (`for item in ...`) and slice it (`a = item[0]`, `rest = item[1:]`)",
                ))
            }
            _ => {
                return Err(unsupported_message(
                    "for statement",
                    "a loop target is a name or a tuple of names, such as `for k, v in d.items()` or `for i, (k, v) in enumerate(pairs)`",
                ))
            }
        }
    }
    Ok(names)
}

fn lower_if(if_stmt: py::StmtIf) -> Result<Stmt, ShellError> {
    let mut else_branch = Block::new();
    for clause in if_stmt.elif_else_clauses.into_iter().rev() {
        let offset = u32::from(ruff_text_size::Ranged::start(&clause));
        else_branch = match clause.test {
            Some(test) => {
                let mut block = Block::new();
                block.push_at(
                    Stmt::If {
                        condition: lower_expr(test)?,
                        then_branch: lower_stmt_block(clause.body)?,
                        else_branch,
                    },
                    offset,
                );
                block
            }
            None => {
                if !else_branch.is_empty() {
                    return Err(unsupported_message(
                        "if statement",
                        "else before elif is not supported",
                    ));
                }
                lower_stmt_block(clause.body)?
            }
        }
    }

    Ok(Stmt::If {
        condition: lower_expr(*if_stmt.test)?,
        then_branch: lower_stmt_block(if_stmt.body)?,
        else_branch,
    })
}

fn lower_while(while_stmt: py::StmtWhile) -> Result<Stmt, ShellError> {
    if !while_stmt.orelse.is_empty() {
        return Err(unsupported_message(
            "while statement",
            "while/else is not supported",
        ));
    }
    Ok(Stmt::While {
        condition: lower_expr(*while_stmt.test)?,
        body: lower_stmt_block(while_stmt.body)?,
    })
}

fn lower_with(with_stmt: py::StmtWith) -> Result<Stmt, ShellError> {
    let is_async = with_stmt.is_async;
    let [item] = with_stmt.items.as_slice() else {
        return Err(unsupported_message(
            "with statement",
            "only a single with item is supported yet",
        ));
    };
    let target = match &item.optional_vars {
        Some(var) => {
            let py::Expr::Name(name) = var.as_ref() else {
                return Err(unsupported_message(
                    "with statement",
                    "only simple name with targets are supported yet",
                ));
            };
            Some(name.id.to_string())
        }
        None => None,
    };
    Ok(Stmt::With {
        is_async,
        target,
        context: lower_expr(item.context_expr.clone())?,
        body: lower_stmt_block(with_stmt.body)?,
    })
}

fn lower_stmt_block(statements: Vec<py::Stmt>) -> Result<Block, ShellError> {
    let mut block = Block::new();
    // A statement that cannot be lowered does not stop the others: every
    // such statement is reported together.
    let mut mistakes = Mistakes::default();
    for statement in statements {
        let offset = u32::from(ruff_text_size::Ranged::start(&statement));
        if let Some(lowered) =
            mistakes.keep(lower_stmt(statement).map_err(|err| at_statement(err, Some(offset))))
        {
            block.push_at(lowered, offset);
        }
    }
    mistakes.in_source_order().finish()?;
    Ok(block)
}

fn lower_expr(expression: py::Expr) -> Result<Expr, ShellError> {
    match expression {
        py::Expr::NoneLiteral(_) => Ok(Expr::None),
        py::Expr::BooleanLiteral(boolean) => Ok(Expr::Bool(boolean.value)),
        py::Expr::NumberLiteral(number) => lower_number(number.value),
        py::Expr::StringLiteral(string) => Ok(Expr::String(string.value.to_string())),
        py::Expr::FString(fstring) => lower_fstring(fstring),
        py::Expr::Name(name) => Ok(Expr::Name(name.id.to_string())),
        py::Expr::List(list) => list
            .elts
            .into_iter()
            .map(lower_expr)
            .collect::<Result<Vec<_>, _>>()
            .map(Expr::List),
        py::Expr::Tuple(tuple) => tuple
            .elts
            .into_iter()
            .map(lower_expr)
            .collect::<Result<Vec<_>, _>>()
            .map(Expr::Tuple),
        py::Expr::ListComp(list_comp) => lower_list_comprehension(list_comp),
        py::Expr::Dict(dict) => lower_dict(dict),
        py::Expr::DictComp(dict_comp) => lower_dict_comprehension(dict_comp),
        py::Expr::Call(call) => lower_expr_call(call),
        py::Expr::BinOp(bin_op) if matches!(bin_op.op, py::Operator::Add) => Ok(Expr::Add {
            left: Box::new(lower_expr(*bin_op.left)?),
            right: Box::new(lower_expr(*bin_op.right)?),
        }),
        py::Expr::BinOp(bin_op) if matches!(bin_op.op, py::Operator::Sub) => Ok(Expr::Sub {
            left: Box::new(lower_expr(*bin_op.left)?),
            right: Box::new(lower_expr(*bin_op.right)?),
        }),
        py::Expr::BinOp(bin_op) if matches!(bin_op.op, py::Operator::Mult) => Ok(Expr::Mul {
            left: Box::new(lower_expr(*bin_op.left)?),
            right: Box::new(lower_expr(*bin_op.right)?),
        }),
        py::Expr::BinOp(bin_op) if matches!(bin_op.op, py::Operator::Div) => Ok(Expr::Div {
            left: Box::new(lower_expr(*bin_op.left)?),
            right: Box::new(lower_expr(*bin_op.right)?),
        }),
        py::Expr::BinOp(bin_op) if matches!(bin_op.op, py::Operator::FloorDiv) => {
            Ok(Expr::FloorDiv {
                left: Box::new(lower_expr(*bin_op.left)?),
                right: Box::new(lower_expr(*bin_op.right)?),
            })
        }
        py::Expr::BinOp(bin_op) if matches!(bin_op.op, py::Operator::Mod) => Ok(Expr::Mod {
            left: Box::new(lower_expr(*bin_op.left)?),
            right: Box::new(lower_expr(*bin_op.right)?),
        }),
        py::Expr::BinOp(bin_op) if matches!(bin_op.op, py::Operator::BitAnd) => Ok(Expr::BitAnd {
            left: Box::new(lower_expr(*bin_op.left)?),
            right: Box::new(lower_expr(*bin_op.right)?),
        }),
        py::Expr::BinOp(bin_op) if matches!(bin_op.op, py::Operator::BitOr) => Ok(Expr::BitOr {
            left: Box::new(lower_expr(*bin_op.left)?),
            right: Box::new(lower_expr(*bin_op.right)?),
        }),
        py::Expr::BinOp(bin_op) if matches!(bin_op.op, py::Operator::BitXor) => Ok(Expr::BitXor {
            left: Box::new(lower_expr(*bin_op.left)?),
            right: Box::new(lower_expr(*bin_op.right)?),
        }),
        py::Expr::BinOp(bin_op) if matches!(bin_op.op, py::Operator::LShift) => Ok(Expr::LShift {
            left: Box::new(lower_expr(*bin_op.left)?),
            right: Box::new(lower_expr(*bin_op.right)?),
        }),
        py::Expr::BinOp(bin_op) if matches!(bin_op.op, py::Operator::RShift) => Ok(Expr::RShift {
            left: Box::new(lower_expr(*bin_op.left)?),
            right: Box::new(lower_expr(*bin_op.right)?),
        }),
        py::Expr::Compare(compare) => lower_compare(compare),
        py::Expr::If(if_expr) => Ok(Expr::Conditional {
            then_expr: Box::new(lower_expr(*if_expr.body)?),
            condition: Box::new(lower_expr(*if_expr.test)?),
            else_expr: Box::new(lower_expr(*if_expr.orelse)?),
        }),
        py::Expr::BoolOp(bool_op) => lower_bool_op(bool_op),
        py::Expr::UnaryOp(unary_op) if matches!(unary_op.op, py::UnaryOp::Not) => {
            Ok(Expr::Not(Box::new(lower_expr(*unary_op.operand)?)))
        }
        py::Expr::UnaryOp(unary_op) if matches!(unary_op.op, py::UnaryOp::USub) => {
            Ok(Expr::Neg(Box::new(lower_expr(*unary_op.operand)?)))
        }
        py::Expr::UnaryOp(unary_op) if matches!(unary_op.op, py::UnaryOp::Invert) => {
            Ok(Expr::Invert(Box::new(lower_expr(*unary_op.operand)?)))
        }
        py::Expr::Await(await_expr) => Ok(Expr::Await(Box::new(lower_expr(*await_expr.value)?))),
        py::Expr::Lambda(lambda) => lower_lambda(lambda),
        py::Expr::Generator(generator) => lower_generator(generator),
        // `{a, b}` and `{x for x in xs}` are sets, as in Python.
        py::Expr::Set(set) => Ok(Expr::Call(Call {
            name: "set".to_string(),
            positional: vec![Expr::List(
                set.elts.into_iter().map(lower_expr).collect::<Result<Vec<_>, _>>()?,
            )],
            named: Vec::new(),
        })),
        py::Expr::SetComp(set_comp) => Ok(Expr::Call(Call {
            name: "set".to_string(),
            positional: vec![Expr::ListComprehension {
                elt: Box::new(lower_expr(*set_comp.elt)?),
                clauses: lower_comprehension_clauses("set comprehension", &set_comp.generators)?,
            }],
            named: Vec::new(),
        })),
        py::Expr::Subscript(subscript) => Ok(Expr::Subscript {
            value: Box::new(lower_expr(*subscript.value)?),
            index: Box::new(lower_expr(*subscript.slice)?),
        }),
        py::Expr::Attribute(attribute) => Ok(Expr::Attribute {
            value: Box::new(lower_expr(*attribute.value)?),
            attr: attribute.attr.to_string(),
        }),
        py::Expr::Slice(slice) => lower_slice(slice),
        unsupported => Err(unsupported_expression(&unsupported)),
    }
}

fn lower_slice(slice: py::ExprSlice) -> Result<Expr, ShellError> {
    Ok(Expr::Slice {
        step: slice
            .step
            .map(|value| lower_expr(*value).map(Box::new))
            .transpose()?,
        lower: slice
            .lower
            .map(|value| lower_expr(*value).map(Box::new))
            .transpose()?,
        upper: slice
            .upper
            .map(|value| lower_expr(*value).map(Box::new))
            .transpose()?,
    })
}

fn lower_lambda(lambda: py::ExprLambda) -> Result<Expr, ShellError> {
    let Some(parameters) = lambda.parameters else {
        return Ok(Expr::Lambda {
            params: Vec::new(),
            body: Box::new(lower_expr(*lambda.body)?),
            captures: Vec::new(),
        });
    };
    if parameters.vararg.is_some()
        || parameters.kwarg.is_some()
        || !parameters.kwonlyargs.is_empty()
    {
        return Err(unsupported_message(
            "lambda",
            "lambda supports only positional parameters for now",
        ));
    }
    let mut params = Vec::with_capacity(parameters.posonlyargs.len() + parameters.args.len());
    for parameter in parameters.posonlyargs.iter().chain(parameters.args.iter()) {
        if parameter.default.is_some() || parameter.parameter.annotation.is_some() {
            return Err(unsupported_message(
                "lambda",
                "lambda defaults and annotations are not supported yet",
            ));
        }
        let name = parameter.parameter.name.to_string();
        if params.iter().any(|param| param == &name) {
            return Err(unsupported_message(
                "lambda",
                format!("duplicate lambda parameter `{name}`"),
            ));
        }
        params.push(name);
    }
    Ok(Expr::Lambda {
        params,
        body: Box::new(lower_expr(*lambda.body)?),
        captures: Vec::new(),
    })
}

fn lower_number(number: py::Number) -> Result<Expr, ShellError> {
    match number {
        py::Number::Int(value) => Ok(Expr::Int(value.to_string())),
        py::Number::Float(value) => Ok(Expr::Float(value)),
        py::Number::Complex { .. } => Err(unsupported_message(
            "number literal",
            "complex numbers are not supported yet",
        )),
    }
}

fn lower_compare(compare: py::ExprCompare) -> Result<Expr, ShellError> {
    let ops = compare
        .ops
        .into_vec()
        .into_iter()
        .map(lower_compare_op)
        .collect::<Result<Vec<_>, _>>()?;
    let comparators = compare
        .comparators
        .into_vec()
        .into_iter()
        .map(lower_expr)
        .collect::<Result<Vec<_>, _>>()?;
    let left = lower_expr(*compare.left)?;
    // `is` asks for identity. Against a literal other than None, True, or
    // False (`x is 1`, `x is "a"`, `x is []`) it is meant as `==`; Python
    // warns, Stone rejects before running.
    let mut previous = &left;
    for (op, comparator) in ops.iter().zip(&comparators) {
        if matches!(op, CompareOp::Is | CompareOp::IsNot)
            && (is_value_literal(previous) || is_value_literal(comparator))
        {
            let (word, replacement) = if *op == CompareOp::Is {
                ("is", "==")
            } else {
                ("is not", "!=")
            };
            return Err(unsupported_message(
                "identity comparison",
                format!(
                    "`{word}` with a literal asks whether two objects are the same object, not whether they are equal; use `{replacement}`. `{word}` is for None, True, False (`x {word} None`) and for asking whether two names hold the same list, dict, or record"
                ),
            ));
        }
        previous = comparator;
    }
    Ok(Expr::Compare {
        left: Box::new(left),
        ops,
        comparators,
    })
}

/// A literal whose identity means nothing: numbers, strings, and new
/// containers. None, True, and False are not in it.
fn is_value_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Int(_)
        | Expr::Float(_)
        | Expr::String(_)
        | Expr::FormattedString(_)
        | Expr::List(_)
        | Expr::Tuple(_)
        | Expr::Record(_)
        | Expr::ListComprehension { .. }
        | Expr::DictComprehension { .. } => true,
        Expr::Neg(operand) => is_value_literal(operand),
        _ => false,
    }
}

fn lower_compare_op(op: py::CmpOp) -> Result<CompareOp, ShellError> {
    match op {
        py::CmpOp::Eq => Ok(CompareOp::Eq),
        py::CmpOp::NotEq => Ok(CompareOp::NotEq),
        py::CmpOp::Lt => Ok(CompareOp::Lt),
        py::CmpOp::LtE => Ok(CompareOp::LtE),
        py::CmpOp::Gt => Ok(CompareOp::Gt),
        py::CmpOp::GtE => Ok(CompareOp::GtE),
        py::CmpOp::In => Ok(CompareOp::In),
        py::CmpOp::NotIn => Ok(CompareOp::NotIn),
        py::CmpOp::Is => Ok(CompareOp::Is),
        py::CmpOp::IsNot => Ok(CompareOp::IsNot),
    }
}

fn lower_bool_op(bool_op: py::ExprBoolOp) -> Result<Expr, ShellError> {
    let op = match bool_op.op {
        py::BoolOp::And => BoolOp::And,
        py::BoolOp::Or => BoolOp::Or,
    };
    let values = bool_op
        .values
        .into_iter()
        .map(lower_expr)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Expr::BoolOp { op, values })
}

fn lower_fstring(fstring: py::ExprFString) -> Result<Expr, ShellError> {
    let mut parts = Vec::new();
    for element in fstring.value.elements() {
        match element {
            py::InterpolatedStringElement::Literal(literal) => {
                parts.push(FormattedStringPart::Literal(literal.value.to_string()));
            }
            py::InterpolatedStringElement::Interpolation(interpolation) => {
                if interpolation.debug_text.is_some() {
                    return Err(unsupported_message(
                        "f-string",
                        "debug expressions are not supported",
                    ));
                }
                let expr = lower_expr(interpolation.expression.as_ref().clone())?;
                if let Some(format_spec) = interpolation.format_spec.as_ref() {
                    parts.push(FormattedStringPart::Formatted {
                        expr,
                        spec: lower_fstring_format_spec(format_spec)?,
                    });
                } else {
                    parts.push(FormattedStringPart::Expr(expr));
                }
            }
        }
    }
    Ok(Expr::FormattedString(parts))
}

fn lower_fstring_format_spec(
    format_spec: &py::InterpolatedStringFormatSpec,
) -> Result<StoneFormatSpec, ShellError> {
    let mut spec = String::new();
    for element in &format_spec.elements {
        match element {
            py::InterpolatedStringElement::Literal(literal) => {
                spec.push_str(&literal.value);
            }
            py::InterpolatedStringElement::Interpolation(_) => {
                return Err(unsupported_message(
                    "f-string",
                    "dynamic format specifiers are not supported",
                ));
            }
        }
    }
    if let Some(precision) = spec
        .strip_prefix('.')
        .and_then(|rest| rest.strip_suffix('f'))
    {
        let precision = precision.parse::<usize>().map_err(|err| {
            unsupported_message(
                "f-string",
                format!("invalid fixed precision `{spec}`: {err}"),
            )
        })?;
        return Ok(StoneFormatSpec::Fixed { precision });
    }
    if spec.starts_with('0') && spec.ends_with('d') && spec.len() > 2 {
        let width = spec[1..spec.len() - 1].parse::<usize>().map_err(|err| {
            unsupported_message("f-string", format!("invalid zero-pad spec `{spec}`: {err}"))
        })?;
        return Ok(StoneFormatSpec::ZeroPadInt { width });
    }
    Err(unsupported_message(
        "f-string",
        format!("unsupported format specifier `{spec}`"),
    ))
}

fn lower_generator(generator: py::ExprGenerator) -> Result<Expr, ShellError> {
    Ok(Expr::Generator {
        elt: Box::new(lower_expr(*generator.elt)?),
        clauses: lower_comprehension_clauses("generator expression", &generator.generators)?,
    })
}

fn lower_list_comprehension(list_comp: py::ExprListComp) -> Result<Expr, ShellError> {
    Ok(Expr::ListComprehension {
        elt: Box::new(lower_expr(*list_comp.elt)?),
        clauses: lower_comprehension_clauses("list comprehension", &list_comp.generators)?,
    })
}

fn lower_dict_comprehension(dict_comp: py::ExprDictComp) -> Result<Expr, ShellError> {
    Ok(Expr::DictComprehension {
        key: Box::new(lower_expr(*dict_comp.key)?),
        value: Box::new(lower_expr(*dict_comp.value)?),
        clauses: lower_comprehension_clauses("dict comprehension", &dict_comp.generators)?,
    })
}

fn lower_comprehension_clauses(
    context: &str,
    comprehensions: &[py::Comprehension],
) -> Result<Vec<ComprehensionClause>, ShellError> {
    if comprehensions.is_empty() {
        return Err(unsupported_message(
            context,
            "at least one for clause is required",
        ));
    }
    let mut clauses = Vec::with_capacity(comprehensions.len());
    for comprehension in comprehensions {
        if comprehension.is_async {
            return Err(unsupported_message(
                context,
                "async comprehension clauses are not supported",
            ));
        }
        let (targets, unpacks) = lower_loop_targets(comprehension.target.clone())?;
        clauses.push(ComprehensionClause {
            targets,
            iter: lower_expr(comprehension.iter.clone())?,
            filters: Vec::new(),
        });
        // `for a, (b, c) in xs` reads as `for a, item in xs for b, c in [item]`.
        for (hidden, names) in unpacks {
            clauses.push(ComprehensionClause {
                targets: names,
                iter: Expr::List(vec![Expr::Name(hidden)]),
                filters: Vec::new(),
            });
        }
        if let Some(last) = clauses.last_mut() {
            last.filters = comprehension
                .ifs
                .iter()
                .cloned()
                .map(lower_expr)
                .collect::<Result<Vec<_>, _>>()?;
        }
    }
    Ok(clauses)
}

fn lower_dict(dict: py::ExprDict) -> Result<Expr, ShellError> {
    let mut items = Vec::with_capacity(dict.items.len());
    for item in dict.items {
        let Some(key) = item.key else {
            return Err(unsupported_message(
                "record literal",
                "dictionary spread is not supported yet",
            ));
        };

        // Dict keys are strings (they are JSON object keys). Python would
        // keep `{1: "a"}` keyed by the int 1; turning it into "1" silently
        // breaks `d[1]` later, so a non-string key is rejected here.
        let key = match key {
            py::Expr::StringLiteral(string) => DictKey::Text(string.value.to_string()),
            py::Expr::NumberLiteral(_) | py::Expr::BooleanLiteral(_) => {
                let written = source_key_text(&key);
                return Err(unsupported_message(
                    "dict key",
                    format!(
                        "dict keys in Stone are strings, so `{{{written}: ...}}` cannot keep {written} as a key; write the key as a string (`{{\"{written}\": ...}}`) and look it up with that string, or use a list if the numbers are positions"
                    ),
                ));
            }
            // A key held in a variable (or computed) must be a string when
            // the literal runs; dict() checks it and says what to write.
            other => DictKey::Computed(lower_expr(other)?),
        };

        items.push((key, lower_expr(item.value)?));
    }

    if items.iter().all(|(key, _)| matches!(key, DictKey::Text(_))) {
        return Ok(Expr::Record(
            items
                .into_iter()
                .map(|(key, value)| match key {
                    DictKey::Text(text) => (text, value),
                    DictKey::Computed(_) => unreachable!("all keys are text"),
                })
                .collect(),
        ));
    }
    // `{k: v, "a": 1}` runs as `dict([[k, v], ["a", 1]])`, in order.
    let pairs = items
        .into_iter()
        .map(|(key, value)| {
            let key = match key {
                DictKey::Text(text) => Expr::String(text),
                DictKey::Computed(expr) => expr,
            };
            Expr::List(vec![key, value])
        })
        .collect();
    Ok(Expr::Call(Call {
        name: "dict".to_string(),
        positional: vec![Expr::List(pairs)],
        named: Vec::new(),
    }))
}

enum DictKey {
    Text(String),
    Computed(Expr),
}

/// How a literal key was written, for messages.
fn source_key_text(key: &py::Expr) -> String {
    match key {
        py::Expr::NumberLiteral(number) => match &number.value {
            py::Number::Int(value) => value.to_string(),
            py::Number::Float(value) => value.to_string(),
            py::Number::Complex { .. } => "a complex number".to_string(),
        },
        py::Expr::BooleanLiteral(boolean) => {
            if boolean.value { "True" } else { "False" }.to_string()
        }
        _ => "the key".to_string(),
    }
}

fn lower_expr_call(call: py::ExprCall) -> Result<Expr, ShellError> {
    // A generator expression passed straight to a call (`max(x for x in
    // xs)`, `list(...)`, `f(...)`) runs as a list comprehension: the call
    // sees the same values Python's would. sum/any/all/join/set evaluate
    // their generator argument themselves (any and all stop early).
    let own_generator = match call.func.as_ref() {
        py::Expr::Name(name) => matches!(name.id.as_str(), "sum" | "any" | "all" | "join" | "set"),
        py::Expr::Attribute(attribute) => attribute.attr.as_str() == "join",
        _ => false,
    };
    let positional = call
        .arguments
        .args
        .into_vec()
        .into_iter()
        .map(|argument| {
            Ok(match lower_expr(argument)? {
                Expr::Generator { elt, clauses } if !own_generator => {
                    Expr::ListComprehension { elt, clauses }
                }
                other => other,
            })
        })
        .collect::<Result<Vec<_>, ShellError>>()?;

    match *call.func {
        py::Expr::Name(name) => {
            let named = call
                .arguments
                .keywords
                .into_vec()
                .into_iter()
                .map(|keyword| {
                    let Some(name) = keyword.arg else {
                        return Err(unsupported_message(
                            "command call",
                            "keyword spread is not supported yet",
                        ));
                    };
                    Ok((name.to_string(), lower_expr(keyword.value)?))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Expr::Call(Call {
                name: name.id.to_string(),
                positional,
                named,
            }))
        }
        py::Expr::Attribute(attribute) => {
            let method = attribute.attr.to_string();
            if !matches!(
                method.as_str(),
                "append"
                    | "ask"
                    | "add"
                    | "limit"
                    | "close"
                    | "find"
                    | "rfind"
                    | "get"
                    | "items"
                    | "index"
                    | "join"
                    | "keys"
                    | "isdigit"
                    | "isalpha"
                    | "isalnum"
                    | "isidentifier"
                    | "lstrip"
                    | "lower"
                    | "read"
                    | "readlines"
                    | "accept"
                    | "branch"
                    | "discard"
                    | "inspect"
                    | "release"
                    | "wait"
                    | "wait_any"
                    | "wait_all"
                    | "replace"
                    | "rsplit"
                    | "rstrip"
                    | "count"
                    | "extend"
                    | "sort"
                    | "strip"
                    | "split"
                    | "splitlines"
                    | "startswith"
                    | "endswith"
                    | "upper"
                    | "values"
                    | "remove"
                    | "update"
                    | "pop"
                    | "insert"
                    | "reverse"
                    | "setdefault"
                    | "clear"
                    | "copy"
                    | "union"
                    | "intersection"
                    | "difference"
                    | "symmetric_difference"
                    | "issubset"
                    | "issuperset"
                    | "isdisjoint"
                    | "write"
                    | "zfill"
            ) {
                return Err(unsupported_message(
                    "method call",
                    unsupported_method_text(&method),
                ));
            }
            let mut positional = positional;
            let mut named = Vec::new();
            if !call.arguments.keywords.is_empty() {
                if method == "split" {
                    // str.split(sep=None, maxsplit=-1), as in Python.
                    let mut slots: Vec<Option<Expr>> = positional.drain(..).map(Some).collect();
                    for keyword in call.arguments.keywords.into_vec() {
                        let Some(name) = keyword.arg else {
                            return Err(unsupported_message(
                                "method call",
                                "keyword spread is not supported yet",
                            ));
                        };
                        let index = match name.as_str() {
                            "sep" | "separator" => 0,
                            "maxsplit" => 1,
                            _ => {
                                return Err(unsupported_message(
                                    "method call",
                                    format!("unsupported split() keyword argument `{name}`; split accepts sep= and maxsplit="),
                                ));
                            }
                        };
                        if slots.len() <= index {
                            slots.resize(index + 1, None);
                        }
                        if slots[index].is_some() {
                            return Err(unsupported_message(
                                "method call",
                                format!("split() got multiple values for `{name}`"),
                            ));
                        }
                        slots[index] = Some(lower_expr(keyword.value)?);
                    }
                    positional = slots.into_iter().map(|slot| slot.unwrap_or(Expr::None)).collect();
                } else if method == "sort" {
                    for keyword in call.arguments.keywords.into_vec() {
                        let Some(name) = keyword.arg else {
                            return Err(unsupported_message(
                                "method call",
                                "keyword spread is not supported yet",
                            ));
                        };
                        match name.as_str() {
                            "key" | "reverse" => {
                                named.push((name.to_string(), lower_expr(keyword.value)?));
                            }
                            _ => {
                                return Err(unsupported_message(
                                    "method call",
                                    format!("unsupported sort() keyword argument `{name}`"),
                                ));
                            }
                        }
                    }
                } else if matches!(
                    method.as_str(),
                    "accept"
                        | "ask"
                        | "branch"
                        | "limit"
                        | "discard"
                        | "inspect"
                        | "release"
                        | "wait"
                        | "wait_any"
                        | "wait_all"
                        | "update"
                ) {
                    for keyword in call.arguments.keywords.into_vec() {
                        let Some(name) = keyword.arg else {
                            return Err(unsupported_message(
                                "method call",
                                "keyword spread is not supported yet",
                            ));
                        };
                        named.push((name.to_string(), lower_expr(keyword.value)?));
                    }
                } else {
                    for keyword in call.arguments.keywords.into_vec() {
                        let Some(name) = keyword.arg else {
                            return Err(unsupported_message(
                                "method call",
                                "keyword spread is not supported yet",
                            ));
                        };
                        return Err(unsupported_message(
                            "method call",
                            format!(
                                "unsupported {method}() keyword argument `{name}`; keyword arguments are supported on split, sort, dict update, and nominal attempt-resource methods"
                            ),
                        ));
                    }
                }
            }
            Ok(Expr::MethodCall {
                receiver: Box::new(lower_expr(*attribute.value)?),
                method,
                positional,
                named,
            })
        }
        callee @ (py::Expr::Call(_) | py::Expr::Subscript(_) | py::Expr::Lambda(_)) => {
            let named = call
                .arguments
                .keywords
                .into_vec()
                .into_iter()
                .map(|keyword| {
                    let Some(name) = keyword.arg else {
                        return Err(unsupported_message(
                            "call",
                            "keyword spread is not supported yet",
                        ));
                    };
                    Ok((name.to_string(), lower_expr(keyword.value)?))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Expr::CallValue {
                callee: Box::new(lower_expr(callee)?),
                positional,
                named,
            })
        }
        unsupported => Err(unsupported_message(
            "command call",
            format!(
                "Stone can call a name, a method, an index, or a call result, not `{}`; assign the function to a name first",
                python_node_name(&unsupported)
            ),
        )),
    }
}

/// The parser's name for a node (`Yield`, `Match`), never its full dump.
fn python_node_name(value: &impl std::fmt::Debug) -> String {
    let text = format!("{value:?}");
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("this form")
        .to_string()
}

fn operator_text(op: &py::Operator) -> &'static str {
    match op {
        py::Operator::Add => "+",
        py::Operator::Sub => "-",
        py::Operator::Mult => "*",
        py::Operator::MatMult => "@",
        py::Operator::Div => "/",
        py::Operator::Mod => "%",
        py::Operator::Pow => "**",
        py::Operator::LShift => "<<",
        py::Operator::RShift => ">>",
        py::Operator::BitOr => "|",
        py::Operator::BitXor => "^",
        py::Operator::BitAnd => "&",
        py::Operator::FloorDiv => "//",
    }
}

/// A Python statement Stone does not have, with what to write instead.
fn unsupported_statement(statement: &py::Stmt) -> ShellError {
    let (kind, message) = match statement {
        py::Stmt::Delete(_) => (
            "del",
            "Stone has no `del`. To drop a dict key, rebuild the dict: `d = {k: v for k, v in d.items() if k != key}`; to drop a list item, `xs = xs[:i] + xs[i + 1:]`".to_string(),
        ),
        py::Stmt::Assert(_) => (
            "assert",
            "Stone has no `assert` statement; raise explicitly: `if not ok: raise AssertionError(\"why\")`, or check a command with expect=Expect(...)".to_string(),
        ),
        py::Stmt::AnnAssign(_) => (
            "annotated assignment",
            "annotations like `x: int = 5` are only for record fields (`class Plan(Record):`); write `x = 5`".to_string(),
        ),
        py::Stmt::Match(_) => (
            "match",
            "Stone has no `match` statement; use `if`/`elif` chains".to_string(),
        ),
        py::Stmt::TypeAlias(_) => (
            "type alias",
            "Stone has no `type X = ...` statement; write `X = A | B`".to_string(),
        ),
        other => {
            let name = python_node_name(other);
            ("statement", format!("Stone does not support Python's `{name}` statement"))
        }
    };
    unsupported_message(kind, message)
}

/// A Python expression Stone does not have, with what to write instead.
fn unsupported_expression(expression: &py::Expr) -> ShellError {
    let (kind, message) = match expression {
        py::Expr::Starred(_) => (
            "star unpacking",
            "Stone has no `*` unpacking in calls or literals; pass the list itself, or join lists with `xs + ys`".to_string(),
        ),
        py::Expr::BinOp(bin_op) if matches!(bin_op.op, py::Operator::Pow) => (
            "power operator",
            "Stone has no `**` power operator; multiply instead, such as `x * x`".to_string(),
        ),
        py::Expr::BinOp(bin_op) => (
            "operator",
            format!("Stone has no `{}` operator", operator_text(&bin_op.op)),
        ),
        py::Expr::Named(_) => (
            "assignment expression",
            "Stone has no `:=`; assign on its own line first (`m = find(x)`), then test it (`if m:`)".to_string(),
        ),
        py::Expr::Yield(_) | py::Expr::YieldFrom(_) => (
            "yield",
            "Stone has no generator functions; build a list and return it".to_string(),
        ),
        py::Expr::EllipsisLiteral(_) => (
            "ellipsis",
            "Stone has no `...` value; use `pass` for an empty body and None for a placeholder".to_string(),
        ),
        py::Expr::BytesLiteral(_) => (
            "bytes literal",
            "Stone has no bytes literals; use a str".to_string(),
        ),
        other => {
            let name = python_node_name(other);
            ("expression", format!("Stone does not support Python's `{name}` expression"))
        }
    };
    unsupported_message(kind, message)
}

fn lower_import_from(import: py::StmtImportFrom) -> Result<Stmt, ShellError> {
    let names = import
        .names
        .iter()
        .map(|alias| alias.name.to_string())
        .collect::<Vec<_>>();
    let Some(module) = import.module.as_ref().map(|module| module.to_string()) else {
        return Err(unsupported_message(
            "import",
            format!(
                "relative imports are not supported: from . import {}. Name the module from the search path instead, e.g. `from lib import {}`",
                names.join(", "),
                names.join(", ")
            ),
        ));
    };
    if import.level > 0 {
        return Err(unsupported_message(
            "import",
            format!(
                "relative imports are not supported: from {}{module} import {}. Name the module from the search path instead: `from {module} import {}`",
                ".".repeat(import.level as usize),
                names.join(", "),
                names.join(", ")
            ),
        ));
    }
    if names.iter().any(|name| name == "*") {
        return Err(unsupported_message(
            "import",
            format!(
                "`from {module} import *` is not supported: name what you use, e.g. `from {module} import name, other`"
            ),
        ));
    }
    if let Some(accepted) = python_typing_imports(&module) {
        // Python typing habits (design L10): these names are part of Stone's
        // annotation syntax already, so importing them changes nothing.
        if let Some(unknown) = names.iter().find(|name| !accepted.contains(&name.as_str())) {
            if unknown == "Annotated" {
                return Err(unsupported_message(
                    "import",
                    "`Annotated` is not supported; in a record, write limits as the field's default: `count: int = Field(ge=0)` (with `from pydantic import BaseModel, Field`)",
                ));
            }
            return Err(unsupported_message(
                "import",
                format!(
                    "`from {module} import {unknown}` is not supported. From `{module}`, Stone accepts {} (and needs none of them). {}",
                    accepted
                        .iter()
                        .map(|name| format!("`{name}`"))
                        .collect::<Vec<_>>()
                        .join(", "),
                    TYPING_IMPORT_HINT
                ),
            ));
        }
        return Ok(Stmt::Pass);
    }
    Ok(Stmt::Import {
        module,
        names: import
            .names
            .iter()
            .map(|alias| ImportName {
                name: alias.name.to_string(),
                local: alias
                    .asname
                    .as_ref()
                    .map(|name| name.to_string())
                    .unwrap_or_else(|| alias.name.to_string()),
                kind: ImportKind::Unresolved,
            })
            .collect(),
    })
}

const TYPING_IMPORT_HINT: &str = "Records are `class Plan(Record):` with typed fields; types are `str`, `int`, `float`, `bool`, `None`, `Any`, `list[T]`, `dict[str, T]`, `Literal[...]`, `Optional[T]`, and `A | B`";

/// Modules whose imports are accepted as no-ops, with the names accepted.
fn python_typing_imports(module: &str) -> Option<&'static [&'static str]> {
    match module {
        "typing" => Some(&["Any", "Dict", "List", "Literal", "Optional", "Union"]),
        "pydantic" => Some(&["BaseModel", "Field"]),
        "dataclasses" => Some(&["dataclass"]),
        "__future__" => Some(&["annotations"]),
        _ => None,
    }
}

fn unsupported_import_statement(aliases: &[py::Alias]) -> ShellError {
    let modules = aliases
        .iter()
        .map(|alias| alias.name.to_string())
        .collect::<Vec<_>>();
    unsupported_import_modules("import", &modules)
}

fn unsupported_import_modules(kind: &str, modules: &[String]) -> ShellError {
    let modules_text = if modules.is_empty() {
        "<unknown>".to_owned()
    } else {
        modules.join(", ")
    };
    let suggestions = modules
        .iter()
        .map(|module| import_suggestions_for_module(module))
        .collect::<Vec<_>>()
        .join(" ");
    let first = modules.first().map(String::as_str).unwrap_or("lib");
    unsupported_message(
        "import",
        format!(
            "Python {kind} is not supported: {modules_text}. Stone modules are imported by name: `from {first} import name`. {suggestions}"
        ),
    )
}

pub(crate) fn import_suggestions_for_module(module: &str) -> &'static str {
    match module.split('.').next().unwrap_or(module) {
        "os" => {
            "Stone replacements for os: use ls(path) or find(path, \"*\") for directory listings; use string concatenation for simple path joins; use pwd()/cd(path) for cwd."
        }
        "pathlib" => {
            "Stone replacements for pathlib: use string paths directly, ls(path)/find(path, \"*\"), read_file(path), write_file(path, text), and path string concatenation."
        }
        "json" => {
            "Stone replacements for json: use json_loads(text), json_dumps(value), read_json(path), and read_jsonl(path)."
        }
        "csv" => {
            "Stone replacements for csv: use read_csv(path) for record rows and write_csv(path, rows) for CSV outputs."
        }
        "glob" => {
            "Stone replacements for glob: use find(root, pattern) for recursive matches or ls(path) for directory entries."
        }
        "base64" => {
            "Stone has no base64 builtin yet; use run([\"base64\", ...]) only when the task explicitly allows POSIX tools."
        }
        "hashlib" => {
            "Stone replacements for hashlib: use md5(text), sha1(text), or sha256(text) for lowercase hexadecimal digests."
        }
        "re" => {
            "Stone has no regex module yet; use search(root, needle) for literal file search or string split/find/startswith/endswith for simple parsing."
        }
        "datetime" | "time" => {
            "Stone has no datetime module yet; parse fixed-format dates with string split/slice and int() when possible."
        }
        "math" => {
            "Stone has typed numeric operators and round(value, ndigits), but no math module."
        }
        _ => "Use help() to inspect Stone builtins and replace module APIs with typed Stone file, JSON, CSV, text, and run helpers.",
    }
}

/// The methods Stone has, by the kind of value they are called on.
const METHODS_BY_KIND: &[(&str, &[&str])] = &[
    (
        "strings",
        &[
            "strip", "lstrip", "rstrip", "split", "rsplit", "splitlines", "replace", "join",
            "lower", "upper", "zfill", "startswith", "endswith", "find", "rfind", "index",
            "count", "isdigit", "isalpha", "isalnum", "isidentifier",
        ],
    ),
    (
        "lists",
        &["append", "extend", "insert", "pop", "remove", "index", "count", "sort", "reverse", "clear", "copy"],
    ),
    ("dicts", &["get", "keys", "values", "items", "update", "pop", "setdefault", "clear", "copy"]),
    (
        "sets",
        &[
            "add", "discard", "remove", "union", "intersection", "difference",
            "symmetric_difference", "issubset", "issuperset", "isdisjoint",
        ],
    ),
    ("the model", &["ask", "limit"]),
    ("files from open()", &["read", "readlines", "write", "close"]),
];

/// Names a writer reaches for to call a model; Stone's is `model.ask`.
const MODEL_METHOD_GUESSES: &[&str] = &[
    "infer", "complete", "completion", "chat", "generate", "call", "invoke", "query", "prompt",
    "predict", "ask_json", "json", "structured", "run",
];

/// The message for a method Stone does not have: what was probably meant,
/// then the methods there are.
pub(crate) fn unsupported_method_text(method: &str) -> String {
    let mut text = format!("unsupported method `{method}`");
    let runtime_fields = ["TestRun", "FileStat"].into_iter().find(|ty| {
        crate::stone_record_access::host_record_fields(ty).is_some_and(|fields| fields.contains(&method))
    });
    let run_fields = ["ok", "exit_code", "stdout", "stderr", "timed_out", "command"];
    if let Some(ty) = runtime_fields.or(run_fields.contains(&method).then_some("RunResult")) {
        text.push_str(&format!(
            ": `{method}` is a field of a {ty}, not a method; read it without parentheses (`x.{method}`)."
        ));
    } else if MODEL_METHOD_GUESSES.contains(&method) {
        text.push_str(
            ": to call the model, use `model.ask(prompt, output=Type)`, where Type is a record class for a typed answer (leave out output= for text).",
        );
    } else {
        let known = METHODS_BY_KIND
            .iter()
            .flat_map(|(_, methods)| methods.iter().map(|name| name.to_string()))
            .collect::<Vec<_>>();
        match crate::stone_correction::nearest_names(method, &known).as_slice() {
            [] => text.push('.'),
            [one] => text.push_str(&format!("; did you mean `{one}`?")),
            [one, two, ..] => text.push_str(&format!("; did you mean `{one}` or `{two}`?")),
        }
    }
    let listing = METHODS_BY_KIND
        .iter()
        .map(|(kind, methods)| format!("{kind}: {}", methods.join(", ")))
        .collect::<Vec<_>>()
        .join("; ");
    text.push_str(&format!(" Methods Stone has, by value: {listing}. Anything else is a builtin function (help() lists them) or a field."));
    text
}

fn unsupported_message(kind: &str, message: impl Into<String>) -> ShellError {
    ShellError::Generic(
        GenericError::new_internal(format!("unsupported Stone {kind}"), message.into())
            .with_code("stone_script_unsupported"),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        lower_source, AssignTarget, AugOp, BoolOp, Call, CompareOp, Expr, Program, Stmt, StoneType,
    };

    #[test]
    fn lowers_command_call() {
        let program = lower_source(r#"pwd()"#).expect("lower source");
        assert_eq!(
            program,
            Program {
                statements: vec![Stmt::Expr(Expr::Call(Call {
                    name: "pwd".to_string(),
                    positional: vec![],
                    named: vec![],
                }))].into(),
                origin: Default::default(),
            }
        );
    }

    #[test]
    fn lowers_assignment_and_bitwise_or() {
        let program = lower_source("mask = left | right").expect("lower source");
        assert_eq!(program.statements.len(), 1);
        let Stmt::Assign { target, value } = &program.statements[0] else {
            panic!("expected assignment");
        };
        assert_eq!(target, &AssignTarget::Name("mask".to_string()));
        assert!(matches!(value, Expr::BitOr { .. }));
    }

    #[test]
    fn lowers_integer_operator_expressions() {
        for source in [
            "value = a * b",
            "value = a // b",
            "value = a & b",
            "value = a | b",
            "value = a ^ b",
            "value = a << b",
            "value = a >> b",
        ] {
            lower_source(source).expect(source);
        }
    }

    #[test]
    fn lowers_unary_bitwise_invert() {
        let program = lower_source("value = ~mask").expect("lower source");
        let Stmt::Assign { value, .. } = &program.statements[0] else {
            panic!("expected assignment");
        };
        assert!(matches!(value, Expr::Invert(_)));
    }

    #[test]
    fn accepts_v0_literals_and_collections() {
        let cases = [
            ("None", Expr::None),
            ("True", Expr::Bool(true)),
            ("False", Expr::Bool(false)),
            ("42", Expr::Int("42".to_string())),
            ("1.5", Expr::Float(1.5)),
            (r#""hello""#, Expr::String("hello".to_string())),
            (
                r#"[1, "two", False]"#,
                Expr::List(vec![
                    Expr::Int("1".to_string()),
                    Expr::String("two".to_string()),
                    Expr::Bool(false),
                ]),
            ),
            (
                r#"(1, "two", False)"#,
                Expr::Tuple(vec![
                    Expr::Int("1".to_string()),
                    Expr::String("two".to_string()),
                    Expr::Bool(false),
                ]),
            ),
            (
                r#"{"name": "demo", "kind": "file"}"#,
                Expr::Record(vec![
                    ("name".to_string(), Expr::String("demo".to_string())),
                    ("kind".to_string(), Expr::String("file".to_string())),
                ]),
            ),
        ];

        for (source, expected) in cases {
            let program = lower_source(source).expect(source);
            assert_eq!(
                program,
                Program {
                    statements: vec![Stmt::Expr(expected)].into(),
                    origin: Default::default(),
                },
                "source: {source}"
            );
        }
    }

    #[test]
    fn unsupported_python_forms_get_a_correction_not_a_parser_dump() {
        for (source, needle) in [
            ("d = {}\ndel d[\"a\"]", "Stone has no `del`"),
            ("assert x, \"why\"", "raise AssertionError"),
            ("x: int = 5", "write `x = 5`"),
            ("match x:\n    case 1:\n        pass", "`if`/`elif`"),
            ("def g():\n    yield 1", "build a list"),
            ("emit(...)", "no `...` value"),
            ("x **= 2", "`**=`"),
            ("emit(2 ** 3)", "no `**` power operator"),
            ("emit(b\"a\")", "no bytes literals"),
            ("emit(f(*xs))", "no `*` unpacking"),
            ("if (n := 3):\n    pass", "no `:=`"),
            ("emit(a @ b)", "no `@` operator"),
        ] {
            let err = lower_source(source).expect_err(source);
            let text = format!("{err:?}");
            assert!(text.contains(needle), "{source}: {text}");
            assert!(!text.contains("NodeIndex") && !text.contains("range:"), "{source}: {text}");
        }
    }

    #[test]
    fn dict_literals_reject_non_string_keys() {
        for (source, needle) in [
            (r#"{1: "one"}"#, r#"`{"1": ...}`"#),
            (r#"{2.5: "two"}"#, r#"`{"2.5": ...}`"#),
            (r#"{True: "yes"}"#, r#"`{"True": ...}`"#),
        ] {
            let source = source.replace("\\n", "\n");
            let err = lower_source(&source).expect_err(&source);
            let text = format!("{err:?}").replace('\\', "");
            assert!(text.contains(needle), "{source}: {text}");
            assert!(!text.contains("ExprName") && !text.contains("NodeIndex"), "{source}: {text}");
        }
    }

    #[test]
    fn accepts_agent_expression_features() {
        let cases = [
            (
                r#"item["name"]"#,
                Expr::Subscript {
                    value: Box::new(Expr::Name("item".to_string())),
                    index: Box::new(Expr::String("name".to_string())),
                },
            ),
            (
                "count >= 2",
                Expr::Compare {
                    left: Box::new(Expr::Name("count".to_string())),
                    ops: vec![CompareOp::GtE],
                    comparators: vec![Expr::Int("2".to_string())],
                },
            ),
            (
                r#""needle" in text"#,
                Expr::Compare {
                    left: Box::new(Expr::String("needle".to_string())),
                    ops: vec![CompareOp::In],
                    comparators: vec![Expr::Name("text".to_string())],
                },
            ),
            (
                "ready and not blocked",
                Expr::BoolOp {
                    op: BoolOp::And,
                    values: vec![
                        Expr::Name("ready".to_string()),
                        Expr::Not(Box::new(Expr::Name("blocked".to_string()))),
                    ],
                },
            ),
        ];

        for (source, expected) in cases {
            let program = lower_source(source).expect(source);
            assert_eq!(
                program,
                Program {
                    statements: vec![Stmt::Expr(expected)].into(),
                    origin: Default::default(),
                },
                "source: {source}"
            );
        }
    }

    #[test]
    fn accepts_slices_and_python_helper_calls() {
        let program = lower_source(
            r#"items[1:]
"a\nb".splitlines()
",".join(["a", "b"])
range(3)
enumerate(items)
read_json("/app/data.json")
write_json("/work/out.json", {"ok": True})
write_jsonl("/work/out.jsonl", [{"ok": True}])
json_loads("{\"ok\": true}")
json_dumps({"ok": True})
"#,
        )
        .expect("lower helper calls");

        assert_eq!(program.statements.len(), 10);
        assert!(matches!(
            program.statements[0],
            Stmt::Expr(Expr::Subscript { ref index, .. })
                if matches!(index.as_ref(), Expr::Slice { .. })
        ));
    }

    #[test]
    fn accepts_simple_list_comprehensions() {
        let program = lower_source(
            r#"numbers = [int(text) for text in items if text.strip()]
trimmed = [item.strip() for item in items]
"#,
        )
        .expect("lower list comprehensions");

        assert_eq!(program.statements.len(), 2);
        assert!(matches!(
            program.statements[0],
            Stmt::Assign {
                value:
                    Expr::ListComprehension {
                        ref clauses,
                        ..
                    },
                ..
            } if clauses.len() == 1
                && clauses[0].targets == vec!["text".to_string()]
                && clauses[0].filters.len() == 1
        ));
    }

    #[test]
    fn accepts_llm_compatibility_shapes() {
        let program = lower_source(
            r#"value = row["size"] if "size" in row else 0
total = 10
total -= 1
total *= 2
total /= 3
total //= 2
total %= 2
mask = 1
mask |= 2
mask &= 3
mask ^= 1
mask <<= 2
mask >>= 1
def head(path, limit=10):
    return limit
try:
    text = read_text(path)
except Exception as e:
    text = e.message
pairs = [name + ":" + str(count) for name, count in counts.items()]
flat = [item for row in rows for item in row["items"]]
total = sum(int(x) for x in values if x)
"#,
        )
        .expect("lower llm compatibility features");

        assert!(matches!(
            program.statements[0],
            Stmt::Assign {
                value: Expr::Conditional { .. },
                ..
            }
        ));
        let aug_ops = program
            .statements
            .iter()
            .filter_map(|statement| match statement {
                Stmt::AugAssign { op, .. } => Some(*op),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(aug_ops.len(), 10);
        for (actual, op) in aug_ops.into_iter().zip(
            [
                AugOp::Sub,
                AugOp::Mul,
                AugOp::Div,
                AugOp::FloorDiv,
                AugOp::Mod,
                AugOp::BitOr,
                AugOp::BitAnd,
                AugOp::BitXor,
                AugOp::LShift,
                AugOp::RShift,
            ]
            .into_iter(),
        ) {
            assert_eq!(actual, op);
        }
        let Stmt::FunctionDef(function) = &program.statements[13] else {
            panic!("expected function definition");
        };
        assert!(matches!(function.params[1].default, Some(Expr::Int(_))));
        assert!(matches!(
            program.statements[14],
            Stmt::Try { ref handlers, .. } if handlers[0].name.as_deref() == Some("e")
        ));
        assert!(matches!(
            program.statements[15],
            Stmt::Assign {
                value: Expr::ListComprehension { ref clauses, .. },
                ..
            } if clauses[0].targets == vec!["name".to_string(), "count".to_string()]
        ));
        assert!(matches!(
            program.statements[16],
            Stmt::Assign {
                value: Expr::ListComprehension { ref clauses, .. },
                ..
            } if clauses.len() == 2
        ));
        assert!(matches!(
            program.statements[17],
            Stmt::Assign {
                value: Expr::Call(ref call),
                ..
            } if matches!(call.positional[0], Expr::Generator { ref clauses, .. } if clauses[0].filters.len() == 1)
        ));
    }

    #[test]
    fn lowers_string_record_and_bare_raise() {
        let program = lower_source(
            r#"raise "plain failure"
raise {"message": "structured failure", "code": "bad_candidate"}
try:
    fail("inner")
except Exception:
    raise
"#,
        )
        .expect("lower preliminary raise forms");

        assert!(matches!(
            &program.statements[0],
            Stmt::Raise(Some(Expr::String(message))) if message == "plain failure"
        ));
        assert!(matches!(
            &program.statements[1],
            Stmt::Raise(Some(Expr::Record(_)))
        ));
        assert!(matches!(
            &program.statements[2],
            Stmt::Try { handlers, .. }
                if matches!(handlers[0].body.as_slice(), [Stmt::Raise(None)])
        ));
    }

    #[test]
    fn rejects_raise_with_explicit_cause() {
        let error = lower_source("raise error from cause").expect_err("raise cause unsupported");
        assert!(format!("{error:?}").contains("raise ... from ... is not supported"));
    }

    #[test]
    fn accepts_for_augassign_and_method_calls() {
        let program = lower_source(
            r#"total = 0
rows = []
for line in open("/app/numbers.txt"):
    total += int(line.strip())
    rows.append(line.split(","))
emit({"total": total, "rows": len(rows)})
"#,
        )
        .expect("lower source");

        assert_eq!(program.statements.len(), 4);
        assert!(matches!(
            program.statements[2],
            Stmt::For {
                ref targets,
                ref body,
                ..
            } if targets == &vec!["line".to_string()]
                && matches!(body[0], Stmt::AugAssign { op: AugOp::Add, .. })
                && matches!(body[1], Stmt::Expr(Expr::MethodCall { .. }))
        ));
    }

    #[test]
    fn accepts_local_item_assignment_and_index_method() {
        let program = lower_source(
            r#"row = {}
row["region"] = "west"
items = ["a", "b"]
items[1] = "bee"
idx = items.index("bee")
pos = "alpha beta".find("beta")
for i, item in enumerate(items):
    idx = i + 1
"#,
        )
        .expect("lower source");

        assert_eq!(program.statements.len(), 7);
        assert!(matches!(
            program.statements[1],
            Stmt::Assign {
                target: AssignTarget::Subscript {
                    ref value,
                    ..
                },
                ..
            } if matches!(value.as_ref(), AssignTarget::Name(name) if name == "row")
        ));
        assert!(matches!(
            program.statements[4],
            Stmt::Assign {
                value: Expr::MethodCall { ref method, .. },
                ..
            } if method == "index"
        ));
        assert!(matches!(
            program.statements[5],
            Stmt::Assign {
                value: Expr::MethodCall { ref method, .. },
                ..
            } if method == "find"
        ));
        assert!(matches!(
            program.statements[6],
            Stmt::For {
                ref targets,
                ref body,
                ..
            } if targets == &vec!["i".to_string(), "item".to_string()]
                && matches!(
                    body[0],
                    Stmt::Assign {
                        value: Expr::Add { .. },
                        ..
                    }
                )
        ));
    }

    #[test]
    fn attribute_assignment_lowers_for_record_fields() {
        // Records have assignable fields; on a dict the runtime suggests
        // item assignment instead.
        let program = lower_source("plan.risky = True\nplan.steps[0] = \"x\"\n")
            .expect("attribute assignment");
        assert!(matches!(
            &program.statements[0],
            Stmt::Assign {
                target: AssignTarget::Attribute { attr, .. },
                ..
            } if attr == "risky"
        ));
        assert!(matches!(
            &program.statements[1],
            Stmt::Assign {
                target: AssignTarget::Subscript { value, .. },
                ..
            } if matches!(value.as_ref(), AssignTarget::Attribute { .. })
        ));
    }

    #[test]
    fn accepts_common_python_shaped_ergonomics() {
        let program = lower_source(
            r#"a, b = line.split(",")
message = f"{a}:{b}"
lookup = {row["name"]: row["score"] for row in rows if row["score"]}
while a != b:
    break
values = sorted([3, 1, 2])
"#,
        )
        .expect("lower common ergonomics");

        assert_eq!(program.statements.len(), 5);
        assert!(matches!(
            program.statements[0],
            Stmt::Assign {
                target: AssignTarget::Tuple(ref targets),
                ..
            } if targets == &vec!["a".to_string(), "b".to_string()]
        ));
        assert!(matches!(
            program.statements[1],
            Stmt::Assign {
                value: Expr::FormattedString(_),
                ..
            }
        ));
        assert!(matches!(
            program.statements[2],
            Stmt::Assign {
                value: Expr::DictComprehension { .. },
                ..
            }
        ));
        assert!(matches!(program.statements[3], Stmt::While { .. }));
    }

    #[test]
    fn lowers_stage_decorator_to_typed_function_metadata() {
        let program = lower_source(
            r#"@stage(evidence=file_nonempty("artifact.txt"), goal="build the artifact", inputs=["inspect"], repair=repair_artifact, max_attempts=2, max_actions=6, checkpoint="workspace")
def artifact(step):
    return run(["make", "artifact"])
"#,
        )
        .expect("lower stage declaration");
        let Stmt::FunctionDef(function) = &program.statements[0] else {
            panic!("expected function definition");
        };
        let stage = function.stage.as_ref().expect("stage metadata");
        assert!(matches!(
            stage.evidence,
            Expr::Call(ref call) if call.name == "file_nonempty"
        ));
        assert!(
            matches!(stage.goal, Some(Expr::String(ref value)) if value == "build the artifact")
        );
        assert!(matches!(
            stage.inputs,
            Some(Expr::List(ref values))
                if matches!(values.as_slice(), [Expr::String(value)] if value == "inspect")
        ));
        assert!(matches!(stage.repair, Some(Expr::Name(ref name)) if name == "repair_artifact"));
        assert!(matches!(stage.max_attempts, Some(Expr::Int(ref value)) if value == "2"));
        assert!(matches!(stage.max_actions, Some(Expr::Int(ref value)) if value == "6"));
        assert!(matches!(stage.checkpoint, Some(Expr::String(ref value)) if value == "workspace"));
    }

    #[test]
    fn lowers_workflow_blocks_and_ensure_contracts_to_typed_kernel() {
        let program = lower_source(
            r#"workflow task:
    stage build(
        goal="produce the artifact",
        max_actions=8,
        checkpoint="repairable",
    ):
        run(["sh", "-c", "printf ready > artifact.txt"])
        ensure file_nonempty("artifact.txt")

    stage verify(goal="verify output", inputs=["build"], max_actions=2):
        ensure all_evidence(
            file_nonempty("artifact.txt"),
            file_nonempty("artifact.txt"),
        )

run task
"#,
        )
        .expect("lower workflow block");

        assert_eq!(program.statements.len(), 4);
        let Stmt::FunctionDef(build) = &program.statements[0] else {
            panic!("expected build stage function");
        };
        let build_stage = build.stage.as_ref().expect("build stage metadata");
        assert_eq!(build.name, "__stone_workflow_0_stage_0");
        assert!(matches!(
            build_stage.name,
            Some(Expr::String(ref value)) if value == "build"
        ));
        assert!(matches!(
            build_stage.evidence,
            Expr::Call(ref call) if call.name == "all_evidence" && call.positional.len() == 1
        ));
        assert!(matches!(
            build_stage.max_actions,
            Some(Expr::Int(ref value)) if value == "8"
        ));
        assert!(matches!(build.body.last(), Some(Stmt::Return(Some(_)))));

        let Stmt::FunctionDef(verify) = &program.statements[1] else {
            panic!("expected verify stage function");
        };
        assert!(matches!(
            verify.stage.as_ref().and_then(|stage| stage.inputs.as_ref()),
            Some(Expr::List(values))
                if matches!(values.as_slice(), [Expr::String(value)] if value == "build")
        ));

        let Stmt::Assign { value, .. } = &program.statements[2] else {
            panic!("expected workflow construction");
        };
        assert!(
            matches!(value, Expr::Call(call) if call.name == "workflow" && call.positional.len() == 3)
        );
        assert!(matches!(
            program.statements[3],
            Stmt::Expr(Expr::Call(ref emit))
                if emit.name == "emit"
                    && matches!(emit.positional[0], Expr::Call(ref run) if run.name == "workflow_main")
        ));
    }

    #[test]
    fn workflow_block_agent_loop_lowers_to_stage_context_call() {
        let program = lower_source(
            r#"workflow task:
    stage build(goal="build", max_actions=4):
        agent_loop()
        ensure file_nonempty("artifact.txt")

run task
"#,
        )
        .expect("lower workflow agent loop");
        let Stmt::FunctionDef(function) = &program.statements[0] else {
            panic!("expected stage function");
        };
        assert!(matches!(
            function.body.as_slice(),
            [Stmt::Return(Some(Expr::Call(call)))]
                if call.name == "agent_loop"
                    && matches!(call.positional.as_slice(), [Expr::Name(name)] if name == "step")
        ));
    }

    #[test]
    fn workflow_stage_names_do_not_shadow_builtin_calls() {
        let program = lower_source(
            r#"workflow task:
    stage run(goal="execute command", max_actions=1):
        run(["true"])
        ensure command_succeeded(["true"])

run task
"#,
        )
        .expect("lower stage named after builtin");
        let Stmt::FunctionDef(function) = &program.statements[0] else {
            panic!("expected stage function");
        };
        assert_eq!(function.name, "__stone_workflow_0_stage_0");
        assert!(function.body.iter().any(|statement| matches!(
            statement,
            Stmt::Expr(Expr::Call(call)) if call.name == "run"
        )));
    }

    #[test]
    fn workflow_block_keeps_a_multiline_string_written_at_the_left_margin() {
        // The prompt's text starts at column 0, as a triple-quoted string's
        // text usually does. It is part of the stage body, unchanged, and
        // the `ensure` after it is still the stage's gate.
        let source = r#"workflow task:
    stage locate(goal="find it"):
        prompt = f"""Find the file.

Issue:
    ensure this line is text, as is 'this quote
{issue}
"""
        note = '''one
two'''  # """ in a comment opens nothing
        write_text("out.txt", prompt + note)
        ensure file_nonempty("out.txt")

    stage fix(goal="fix it"):
        write_text("fix.txt", "x")
        ensure file_nonempty("fix.txt")
"#;
        let program = lower_source(source).expect("workflow lowers");
        let stages = program
            .statements
            .iter()
            .filter_map(|statement| match statement {
                Stmt::FunctionDef(function) if function.stage.is_some() => Some(function),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(stages.len(), 2);
        let Some(Stmt::Assign { value: Expr::FormattedString(parts), .. }) = stages[0].body.first()
        else {
            panic!("the prompt is the body's first statement: {:?}", stages[0].body.first());
        };
        assert!(
            matches!(parts.first(), Some(super::FormattedStringPart::Literal(text))
                if text == "Find the file.\n\nIssue:\n    ensure this line is text, as is 'this quote\n"),
            "{parts:?}"
        );
        let Some(Stmt::Assign { value: Expr::String(note), .. }) = stages[0].body.get(1) else {
            panic!("the note is the second statement");
        };
        assert_eq!(note, "one\ntwo");
    }

    #[test]
    fn workflow_block_rejects_missing_or_nested_contracts() {
        let missing = lower_source(
            r#"workflow task:
    stage build(goal="build"):
        pass
"#,
        )
        .expect_err("missing ensure");
        assert!(format!("{missing:?}").contains("stage `build` (line 2) has no `ensure` line"));

        let nested = lower_source(
            r#"workflow task:
    stage build(goal="build"):
        if True:
            ensure file_nonempty("artifact.txt")
"#,
        )
        .expect_err("nested ensure");
        let nested = format!("{nested:?}").replace("\\\"", "\"");
        assert!(
            nested.contains("line 4: `ensure file_nonempty(\"artifact.txt\")` is inside an `if`"),
            "{nested}"
        );

        // Every misplaced gate is named at once, across stages, so one
        // correction round can fix them all.
        let several = lower_source(
            r#"workflow task:
    stage build(goal="build"):
        if True:
            ensure file_nonempty("a.txt")
            return
        ensure file_nonempty("a.txt")

    stage check(goal="check"):
        try:
            pass
        except OSError as error:
            ensure file_nonempty("b.txt")
"#,
        )
        .expect_err("nested ensures");
        let several = format!("{several:?}");
        assert!(several.contains("line 4: `ensure"), "{several}");
        assert!(several.contains("The same holds for line 12."), "{several}");

        // A gate written in a helper function is not a gate.
        let helper = lower_source(
            r#"def build_body(step):
    write_text("a.txt", "x")
    ensure file_nonempty("a.txt")

workflow task:
    stage build(goal="build"):
        build_body(step)
"#,
        )
        .expect_err("ensure in a helper");
        assert!(
            format!("{helper:?}").contains("inside a function the stage calls does not count"),
            "{helper:?}"
        );
        let stray = lower_source("def f(step):\n    ensure file_nonempty(\"a.txt\")\n")
            .expect_err("ensure outside a workflow");
        assert!(
            format!("{stray:?}").contains("only works directly inside a `stage` block"),
            "{stray:?}"
        );
    }

    #[test]
    fn standard_stage_agent_library_is_valid_visible_stone() {
        let source = include_str!("../../../examples/scripts/standard_stage_agent.stone");
        let program = lower_source(source).expect("lower standard stage agent library");
        let names = program
            .statements
            .iter()
            .filter_map(|statement| match statement {
                Stmt::FunctionDef(function) => Some(function.name.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(names.contains(&"stage_agent_messages"));
        assert!(names.contains(&"stage_agent_dispatch"));
        assert!(names.contains(&"agent_loop"));
        assert_eq!(
            source.matches("model_infer(").count(),
            1,
            "one stage callback must make one visible model decision"
        );
        assert!(!source.contains("react_control("));
    }

    #[test]
    fn blind_authored_staged_doom_reference_is_admitted() {
        let library = include_str!("../../../examples/scripts/standard_stage_agent.stone");
        let harness = include_str!("../../../examples/references/staged_doom_harness.stone");
        let program = lower_source(&format!("{library}\n{harness}"))
            .expect("lower staged Doom reference with visible control library");
        assert!(program.statements.iter().any(|statement| matches!(
            statement,
            Stmt::Expr(Expr::Call(call))
                if call.name == "emit"
                    && matches!(call.positional.as_slice(), [Expr::Call(run)] if run.name == "workflow_main")
        )));
    }

    #[test]
    fn stage_scoped_doom_repair_is_admitted_with_larger_budget() {
        let library = include_str!("../../../examples/scripts/standard_stage_agent.stone");
        let harness =
            include_str!("../../../examples/references/staged_doom_harness_repair_v1.stone");
        let program = lower_source(&format!("{library}\n{harness}"))
            .expect("lower staged Doom repair with visible control library");
        assert!(program.statements.iter().any(|statement| matches!(
            statement,
            Stmt::FunctionDef(function)
                if function.stage.as_ref().is_some_and(|stage| {
                    matches!(stage.name, Some(Expr::String(ref name)) if name == "build")
                        && matches!(stage.max_actions, Some(Expr::Int(ref value)) if value == "12")
                })
        )));
    }

    #[test]
    fn rejects_unknown_or_underspecified_decorators() {
        let unknown = lower_source(
            r#"@cache()
def artifact(step):
    return step
"#,
        )
        .expect_err("unknown decorator");
        assert!(format!("{unknown:?}").contains("only @stage"));

        let missing_evidence = lower_source(
            r#"@stage(max_attempts=2)
def artifact(step):
    return step
"#,
        )
        .expect_err("stage without evidence");
        assert!(format!("{missing_evidence:?}").contains("requires evidence="));
    }

    #[test]
    fn accepts_nested_item_assignment() {
        let program = lower_source(
            r#"stats = {"alice": {"count": 1}}
stats["alice"]["count"] += 1
"#,
        )
        .expect("lower source");

        assert!(matches!(
            program.statements[1],
            Stmt::AugAssign {
                target: AssignTarget::Subscript {
                    ref value,
                    ..
                },
                ..
            } if matches!(value.as_ref(), AssignTarget::Subscript { .. })
        ));
    }

    #[test]
    fn accepts_record_helper_methods() {
        let program = lower_source(
            r#"record = {"a": 1}
value = record.get("a", 0)
keys = record.keys()
values = record.values()
for key, value in record.items():
    emit(key)
"#,
        )
        .expect("lower source");

        assert_eq!(program.statements.len(), 5);
        assert!(matches!(
            program.statements[4],
            Stmt::For {
                ref targets,
                ..
            } if targets == &vec!["key".to_string(), "value".to_string()]
        ));
    }

    #[test]
    fn accepts_pass_statement() {
        let program = lower_source(
            r#"if True:
    pass
else:
    emit("unused")
"#,
        )
        .expect("lower source");

        assert!(matches!(
            program.statements[0],
            Stmt::If {
                ref then_branch,
                ..
            } if matches!(then_branch.as_slice(), [Stmt::Pass])
        ));
    }

    #[test]
    fn accepts_typed_function_definition() {
        let program = lower_source(
            r#"def normalize(text: str) -> str:
    parts = text.split("/")
    return parts[2] + "-" + parts[0] + "-" + parts[1]

value = normalize("01/02/2024")
"#,
        )
        .expect("lower source");

        let Stmt::FunctionDef(function) = &program.statements[0] else {
            panic!("expected function definition");
        };
        assert_eq!(function.name, "normalize");
        assert_eq!(function.params.len(), 1);
        assert_eq!(function.params[0].name, "text");
        assert_eq!(function.params[0].ty, StoneType::Str);
        assert_eq!(function.params[0].default, None);
        assert_eq!(function.return_type, StoneType::Str);
        assert!(matches!(function.body.last(), Some(Stmt::Return(Some(_)))));
    }

    #[test]
    fn accepts_nominal_attempt_control_annotations() {
        let program = lower_source(
            r#"def select(
    frontier: semantic_frontier,
    scope: attempt_scope,
    best: attempt_best,
    failed: attempt_failure,
    child: attempt_handle,
    outcome: attempt_outcome,
    accepted: attempt_acceptance,
) -> attempt_handle:
    return accepted.selected
"#,
        )
        .expect("lower nominal attempt types");

        let Stmt::FunctionDef(function) = &program.statements[0] else {
            panic!("expected function definition");
        };
        assert_eq!(
            function
                .params
                .iter()
                .map(|param| param.ty)
                .collect::<Vec<_>>(),
            vec![
                StoneType::SemanticFrontier,
                StoneType::AttemptScope,
                StoneType::AttemptBest,
                StoneType::AttemptFailure,
                StoneType::AttemptHandle,
                StoneType::AttemptOutcome,
                StoneType::AttemptAcceptance,
            ]
        );
        assert_eq!(function.return_type, StoneType::AttemptHandle);
    }

    #[test]
    fn accepts_no_arg_untyped_function_with_any_return() {
        let program = lower_source(
            r#"def solve():
    pass

solve()
"#,
        )
        .expect("lower source");

        let Stmt::FunctionDef(function) = &program.statements[0] else {
            panic!("expected function definition");
        };
        assert_eq!(function.name, "solve");
        assert!(function.params.is_empty());
        assert_eq!(function.return_type, StoneType::Any);
    }

    #[test]
    fn accepts_untyped_function_with_parameters_as_any() {
        let program = lower_source(
            r#"def normalize(text):
    return text
"#,
        )
        .expect("lower source");
        let Stmt::FunctionDef(function) = &program.statements[0] else {
            panic!("expected function definition");
        };
        assert_eq!(function.params[0].ty, StoneType::Any);
        assert_eq!(function.return_type, StoneType::Any);
    }

    #[test]
    fn accepts_minimal_if_else() {
        let program = lower_source(
            r#"if item["ready"]:
    emit({"status": "ready"})
else:
    emit({"status": "blocked"})
"#,
        )
        .expect("lower if");

        assert_eq!(program.statements.len(), 1);
        let Stmt::If {
            condition,
            then_branch,
            else_branch,
        } = &program.statements[0]
        else {
            panic!("expected if statement");
        };
        assert!(matches!(condition, Expr::Subscript { .. }));
        assert_eq!(then_branch.len(), 1);
        assert_eq!(else_branch.len(), 1);
    }

    #[test]
    fn accepts_elif_break_continue_and_with() {
        let program = lower_source(
            r#"with open("/app/input.txt") as f:
    for line in f:
        if line == "stop":
            break
        elif line == "skip":
            continue
        else:
            emit(line)
"#,
        )
        .expect("lower control flow");

        let [Stmt::With {
            target,
            context,
            body,
            ..
        }] = program.statements.as_slice()
        else {
            panic!("expected with statement");
        };
        assert_eq!(target.as_deref(), Some("f"));
        assert!(matches!(context, Expr::Call(call) if call.name == "open"));
        let Stmt::For { body: for_body, .. } = &body[0] else {
            panic!("expected for in with body");
        };
        let Stmt::If { else_branch, .. } = &for_body[0] else {
            panic!("expected if in for body");
        };
        assert!(matches!(else_branch[0], Stmt::If { .. }));
    }

    #[test]
    fn accepts_nominal_attempt_resource_methods_with_keywords() {
        let program = lower_source(
            r#"with semantic_frontier(checkpoint) as frontier:
    with attempt_scope() as scope:
        child = scope.branch(frontier, entrypoint="worker", start=True)
        outcome = child.wait(timeout_ms=30000)
        batch = scope.wait_all(timeout_ms=30000)
        detail = child.inspect(include_details=True)
        accepted = root.accept(child)
        child.discard(reason="not selected")
        frontier.release()
"#,
        )
        .expect("lower nominal resource methods");

        let [Stmt::With { body, .. }] = program.statements.as_slice() else {
            panic!("expected frontier with statement");
        };
        let [Stmt::With { body, .. }] = body.as_slice() else {
            panic!("expected attempt-scope with statement");
        };
        assert_eq!(body.len(), 7);
        assert!(body.iter().all(|statement| matches!(
            statement,
            Stmt::Assign {
                value: Expr::MethodCall { .. },
                ..
            } | Stmt::Expr(Expr::MethodCall { .. })
        )));
    }

    #[test]
    fn accepts_v0_call_arguments() {
        let program =
            lower_source(r#"save(["a"], "/work/out.json", force=True)"#).expect("lower source");

        assert_eq!(
            program,
            Program {
                statements: vec![Stmt::Expr(Expr::Call(Call {
                    name: "save".to_string(),
                    positional: vec![
                        Expr::List(vec![Expr::String("a".to_string())]),
                        Expr::String("/work/out.json".to_string()),
                    ],
                    named: vec![("force".to_string(), Expr::Bool(true))],
                }))].into(),
                origin: Default::default(),
            }
        );
    }

    #[test]
    fn accepts_sum_int_generator_expression() {
        let program = lower_source(r#"sum(int(line) for line in open("/app/numbers.txt"))"#)
            .expect("lower source");

        let Stmt::Expr(Expr::Call(call)) = &program.statements[0] else {
            panic!("expected call");
        };
        assert_eq!(call.name, "sum");
        assert!(matches!(call.positional[0], Expr::Generator { .. }));
    }

    #[test]
    fn rejects_unsupported_python_statements() {
        for source in [
            "import os",
            "from . import util",
            "from json import *",
            "class C:\n    pass",
            "try:\n    x = 1\nfinally:\n    x = 2",
            "try:\n    x = 1\nexcept:\n    x = 2",
            "class Config(object):\n    def load(self):\n        pass",
            "def f(x=[]):\n    return x",
        ] {
            assert_unsupported(source);
        }
    }

    #[test]
    fn mutable_default_names_parameter_and_none_idiom() {
        for (source, received, init) in [
            ("def f(acc=[]):\n    return acc", "`acc=[]`", "acc = []"),
            ("def f(seen={}):\n    return seen", "`seen={}`", "seen = {}"),
            (
                "def f(xs=[1, 2]):\n    return xs",
                "`xs=[...]`",
                "xs = [...]",
            ),
        ] {
            let detail = format!("{:?}", lower_source(source).expect_err("mutable default"));
            assert!(detail.contains(received), "{detail}");
            assert!(detail.contains("shares it across calls"), "{detail}");
            assert!(
                detail.contains(&format!(
                    "`{}=None`",
                    &received[1..received.find('=').unwrap()]
                )),
                "{detail}"
            );
            assert!(detail.contains(init), "{detail}");
        }
    }

    #[test]
    fn finally_explains_host_cleanup_and_reraise_form() {
        let detail = format!(
            "{:?}",
            lower_source(
                "try:\n    x = 1\nexcept Exception as error:\n    x = 2\nfinally:\n    x = 3"
            )
            .expect_err("finally")
        );
        assert!(
            detail.contains("`finally` is not part of Stone"),
            "{detail}"
        );
        assert!(
            detail.contains("host releases runtime resources"),
            "{detail}"
        );
        assert!(detail.contains("`raise error`"), "{detail}");
    }

    #[test]
    fn exception_name_as_handler_gets_binding_specific_guidance() {
        let error = lower_source(
            "try:\n    read_file(\"missing\")\nexcept error:\n    emit(error.message)",
        )
        .expect_err("except name is not an error binding");
        let detail = format!("{error:?}");
        assert!(detail.contains("unsupported exception handler `except error:`"));
        assert!(detail.contains("`except Exception as error:`"));
        assert!(!detail.contains("`except:`"), "{detail}");
    }

    #[test]
    fn bare_except_is_rejected_with_typed_handler_fix() {
        let detail = format!(
            "{:?}",
            lower_source("try:\n    x = 1\nexcept:\n    x = 2").expect_err("bare except")
        );
        assert!(
            detail.contains("bare `except:` is not supported"),
            "{detail}"
        );
        assert!(detail.contains("`except Exception as error:`"), "{detail}");
    }

    #[test]
    fn handlers_carry_types_in_source_order() {
        let program = lower_source(
            "try:\n    x = 1\nexcept (KeyError, IndexError) as error:\n    x = 2\nexcept ValueError:\n    x = 3\nexcept Exception as error:\n    x = 4",
        )
        .expect("typed handlers");
        let Stmt::Try { handlers, .. } = &program.statements[0] else {
            panic!("expected try");
        };
        let types = handlers
            .iter()
            .map(|handler| handler.types.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            types,
            vec![
                vec!["KeyError".to_string(), "IndexError".to_string()],
                vec!["ValueError".to_string()],
                vec!["Exception".to_string()],
            ]
        );
        assert_eq!(handlers[1].name, None);
    }

    #[test]
    fn error_class_lowers_to_typed_record_constructor() {
        let program = lower_source(
            "class ConfigError(ValueError):\n    \"Bad config.\"\n    path: str\n    retries: int = 0",
        )
        .expect("error class");
        let Stmt::FunctionDef(function) = &program.statements[0] else {
            panic!("expected constructor");
        };
        assert_eq!(function.name, "ConfigError");
        assert_eq!(function.error_base.as_deref(), Some("ValueError"));
        let params = function
            .params
            .iter()
            .map(|param| (param.name.as_str(), param.ty, param.default.is_some()))
            .collect::<Vec<_>>();
        assert_eq!(
            params,
            vec![
                ("message", StoneType::Str, true),
                ("path", StoneType::Str, false),
                ("retries", StoneType::Int, true),
            ]
        );
        let [Stmt::Return(Some(Expr::Record(fields)))] = function.body.as_slice() else {
            panic!("expected record return");
        };
        assert_eq!(
            fields[0],
            ("type".to_string(), Expr::String("ConfigError".to_string()))
        );
    }

    #[test]
    fn error_class_methods_and_plain_classes_get_prescriptive_errors() {
        let method = format!(
            "{:?}",
            lower_source(
                "class ConfigError(Exception):\n    def describe(self):\n        return 1"
            )
            .expect_err("method")
        );
        assert!(
            method.contains("cannot define method `describe`"),
            "{method}"
        );
        let plain = format!(
            "{:?}",
            lower_source("class Point:\n    x: int").expect_err("plain class")
        );
        assert!(plain.contains("a class is a record"), "{plain}");
        assert!(plain.contains("or an error type"), "{plain}");
    }

    #[test]
    fn accepts_narrow_async_attempt_control_syntax() {
        let program = lower_source(
            r#"async def main() -> attempt_outcome:
    async with attempt_scope() as scope:
        child = scope.branch(frontier, entrypoint="worker")
        outcome = await child.wait(timeout_ms=30000)
    return outcome
"#,
        )
        .expect("lower async attempt control");

        let [Stmt::FunctionDef(function)] = program.statements.as_slice() else {
            panic!("expected async function");
        };
        assert!(function.is_async);
        let [Stmt::With { is_async, body, .. }, Stmt::Return(_)] = function.body.as_slice() else {
            panic!("expected async with followed by return");
        };
        assert!(*is_async);
        assert!(matches!(
            body.get(1),
            Some(Stmt::Assign {
                value: Expr::Await(_),
                ..
            })
        ));
    }

    #[test]
    fn import_errors_include_module_specific_suggestions() {
        let os_error = lower_source("import os").expect_err("import os");
        let os_debug = format!("{os_error:?}");
        assert!(os_debug.contains("Python import is not supported"));
        assert!(os_debug.contains("ls(path)"));
        assert!(os_debug.contains("find(path"));

        // `from json import loads` parses as a Stone module import; the link
        // step reports the missing module with the same suggestions
        // (`stone_eval` tests cover it).
        assert!(matches!(
            lower_source("from json import loads")
                .expect("parses")
                .statements
                .as_slice(),
            [Stmt::Import { module, .. }] if module == "json"
        ));

        let hashlib_error = lower_source("import hashlib").expect_err("import hashlib");
        let hashlib_debug = format!("{hashlib_error:?}");
        assert!(hashlib_debug.contains("Python import is not supported"));
        assert!(hashlib_debug.contains("md5(text)"));
        assert!(hashlib_debug.contains("sha1(text)"));
        assert!(hashlib_debug.contains("sha256(text)"));
    }

    #[test]
    fn parse_errors_suggest_hash_comments_for_slash_comments() {
        let err = lower_source("// inspect input\nrows = []").expect_err("slash comment");
        let debug = format!("{err:?}");
        assert!(debug.contains("stone_parse_error"));
        assert!(debug.contains("Stone comments use #"));
        assert!(debug.contains("// operator is floor division"));
    }

    #[test]
    fn a_literal_brace_in_an_f_string_is_explained() {
        // e29 w01: the parser's own message is about a line continuation.
        let err = lower_source("x = f\"Return JSON: {\\\"k\\\": 1}\"\n").expect_err("brace");
        let debug = format!("{err:?}");
        assert!(debug.contains("stone_parse_error"), "{debug}");
        assert!(debug.contains("Write a literal brace as `{{`"), "{debug}");
    }

    #[test]
    fn an_unknown_method_says_what_was_meant_and_what_there_is() {
        let message = |source: &str| format!("{:?}", lower_source(source).expect_err(source));
        let infer = message("a = model.infer(\"hi\")\n");
        assert!(infer.contains("use `model.ask(prompt, output=Type)`"), "{infer}");
        let field = message("d = stat(\".\").is_dir()\n");
        assert!(field.contains("`is_dir` is a field of a FileStat, not a method"), "{field}");
        let typo = message("ok = \"a\".isidentifer()\n");
        assert!(typo.contains("did you mean `isidentifier`?"), "{typo}");
        // Every message lists the methods by kind of value.
        for text in [&infer, &field, &typo, &message("x = [].collected_is_zero()\n")] {
            assert!(text.contains("the model: ask, limit"), "{text}");
        }
    }

    #[test]
    fn rejects_unsupported_python_expressions() {
        for source in ["b'abc'"] {
            assert_unsupported(source);
        }
    }

    #[test]
    fn rejects_unsupported_stone_shapes() {
        for source in [
            "obj.method()",
            "module.command()",
            "f(*args)",
            "f(**kwargs)",
            "a = b = 1",
            "for a, *rest in items:\n    emit(a)",
            "for item in items:\n    emit(item)\nelse:\n    emit(None)",
        ] {
            assert_unsupported(source);
        }
    }

    fn assert_unsupported(source: &str) {
        let err = lower_source(source).expect_err(source);
        let debug = format!("{err:?}");
        assert!(
            debug.contains("stone_script_unsupported"),
            "source: {source}\nunexpected error: {debug}"
        );
    }
}
