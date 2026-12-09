// SPDX-License-Identifier: MIT OR Apache-2.0

//! The `model` value and typed model calls (design 5.6).
//!
//! `model.ask(prompt, output=T)` asks the Gateway model for an answer of
//! type `T`. The JSON Schema derived from `T` goes in a system message, the
//! answer is parsed and converted (`stone_records::convert_json`), and a
//! wrong answer is sent back with the problems found, a bounded number of
//! times. Every call goes through the same model transition as
//! `model_call`, so traces and hooks see each one.
//!
//! The model is a value bound to the name `model` at the top of every
//! program, so a function can take it as a parameter. Budgets
//! (`model.limit`, `model.remaining`) will hang off this value.

use serde_json::{json, Value as JsonValue};

/// The Gateway model. Each value charges its calls to a budget meter:
/// the attempt's for `model`, a narrowed one for `model.limit(...)`.
#[derive(Clone)]
pub(super) struct ModelValue {
    pub(super) meter: std::rc::Rc<super::stone_budget::Meter>,
    /// `model.last`: the most recent `model.ask` made through this value
    /// (shared by copies of the value, not by `model.limit(...)` children).
    pub(super) last: std::rc::Rc<std::cell::RefCell<Option<JsonValue>>>,
    /// A hash of each message the previous `model.ask` through this value
    /// sent, system messages included, for `model.last.reused_messages`.
    prefix: std::rc::Rc<std::cell::RefCell<Vec<u64>>>,
}

/// What `model.last` reports about a request besides its outcome.
pub(super) struct AskInfo {
    /// `{message, name, type, source}` for each named input the request's
    /// messages carried (design 5.9).
    pub(super) inputs: Vec<JsonValue>,
    /// Messages sent on the first attempt, system messages included.
    pub(super) messages: usize,
    /// How many of them, from the start, were identical to the previous
    /// ask through the same model value: the part a provider's prompt cache
    /// can reuse.
    pub(super) reused_messages: usize,
    /// `{input, left_out_chars, lines}` for each gap an `excerpt()` left in
    /// the text sent (design 5.15); `input` is the named input the gap sits
    /// in, or "prompt".
    pub(super) cuts: Vec<JsonValue>,
}

impl ModelValue {
    pub(super) fn new(meter: std::rc::Rc<super::stone_budget::Meter>) -> Self {
        Self {
            meter,
            last: Default::default(),
            prefix: Default::default(),
        }
    }

    /// Compare a request's messages with the previous ask's and remember
    /// them. Returns how many leading messages are unchanged.
    pub(super) fn reuse_prefix(&self, messages: &[JsonValue]) -> usize {
        use std::hash::{Hash, Hasher};
        let hashes = messages
            .iter()
            .map(|message| {
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                message.to_string().hash(&mut hasher);
                hasher.finish()
            })
            .collect::<Vec<_>>();
        let mut previous = self.prefix.borrow_mut();
        let reused = previous
            .iter()
            .zip(&hashes)
            .take_while(|(old, new)| old == new)
            .count();
        *previous = hashes;
        reused
    }

    /// Remember a finished `model.ask`: its transition ids (one per
    /// attempt, repairs included), the last reply text, and the request's
    /// inputs and reused prefix.
    pub(super) fn record_last(&self, transition_ids: Vec<String>, reply: &str, ok: bool, info: &AskInfo) {
        *self.last.borrow_mut() = Some(json!({
            "attempts": transition_ids.len(),
            "transition_ids": transition_ids,
            "reply": reply,
            "ok": ok,
            "inputs": info.inputs,
            "messages": info.messages,
            "reused_messages": info.reused_messages,
            "cuts": info.cuts,
        }));
    }
}

/// How the answer's type is shown unless `type_format=` says otherwise.
pub(super) const DEFAULT_TYPE_FORMAT: TypeFormat = TypeFormat::Python;
/// Default number of repairs after a wrong answer.
pub(super) const DEFAULT_RETRIES: i64 = 2;
pub(super) const MAX_RETRIES: i64 = 4;
/// Largest schema sent to the model.
pub(super) const MAX_SCHEMA_BYTES: usize = 64 * 1024;
/// Longest wrong answer echoed back in a repair turn.
pub(super) const MAX_REPAIR_CONTENT_CHARS: usize = 32 * 1024;

/// How `model.ask` shows the answer's type to the model.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TypeFormat {
    /// Python (pydantic) class definitions, as the author wrote them.
    Python,
    /// A JSON Schema derived from the type.
    JsonSchema,
}

impl TypeFormat {
    pub(super) fn parse(text: &str) -> Option<Self> {
        match text {
            "python" => Some(Self::Python),
            "json_schema" => Some(Self::JsonSchema),
            _ => None,
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Self::Python => "required type",
            Self::JsonSchema => "required JSON Schema",
        }
    }
}

/// The system message for `type_format="python"`: the type's name and the
/// pydantic definitions of the records it uses.
pub(super) fn python_instruction(type_name: &str, classes: &str, wrapped: bool) -> String {
    let shape = if wrapped {
        format!("Answer with exactly one JSON object of the form {{\"value\": V}}, where V has the Python type `{type_name}`.")
    } else {
        format!("Answer with exactly one JSON object of type `{type_name}`.")
    };
    if classes.is_empty() {
        return format!("{shape} Do not add prose or Markdown.");
    }
    format!(
        "{shape} The record types are these pydantic models; write each as a JSON object with its field names, and leave a field out to use its default. Do not add prose or Markdown.\n\n{classes}"
    )
}

/// The system message that states the answer's shape.
pub(super) fn output_instruction(schema: &JsonValue, wrapped: bool) -> String {
    let schema = serde_json::to_string(schema).unwrap_or_else(|_| "{}".to_string());
    let shape = if wrapped {
        "Answer with exactly one JSON object of the form {\"value\": ...}, where the value matches this JSON Schema"
    } else {
        "Answer with exactly one JSON object that matches this JSON Schema"
    };
    format!("{shape}. Do not add prose or Markdown.\nJSON Schema: {schema}")
}

/// The system message for `output=str`. The answer is the reply text, not
/// a JSON string: a whole file or patch inside JSON needs every quote and
/// newline escaped, which weaker models get wrong.
pub(super) const TEXT_INSTRUCTION: &str =
    "Answer with the text itself: no JSON around it and no Markdown code fence around the whole answer.";

/// The reply text of an `output=str` answer. One Markdown code fence
/// around the whole reply is removed, since models add one out of habit;
/// any other reply is returned as it is.
pub(super) fn text_answer(content: &str) -> String {
    let trimmed = content.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        if let Some((_, body)) = rest.split_once('\n') {
            if let Some(inner) = body.strip_suffix("```") {
                if !inner.contains("```") {
                    return inner.to_string();
                }
            }
        }
    }
    content.to_string()
}

/// The repair request after `validate=` rejected an `output=str` answer.
pub(super) fn text_validate_message(issues: &[JsonValue]) -> String {
    let mut message = String::from("The program checked your answer and found problems:\n");
    for issue in issues {
        let text = issue.get("message").and_then(JsonValue::as_str).unwrap_or("");
        message.push_str(&format!("- {text}\n"));
    }
    message.push_str("Fix them and return only the corrected text.");
    message
}

/// The user turn that asks for a corrected answer.
pub(super) fn repair_message(issues: &[JsonValue], format: TypeFormat) -> String {
    let mut message = format!(
        "Your answer does not match the {}. Problems:\n",
        format.noun()
    );
    for issue in issues {
        let path = issue.get("path").and_then(JsonValue::as_str).unwrap_or("$");
        let text = issue
            .get("message")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        message.push_str(&format!("- {path}: {text}\n"));
    }
    message.push_str("Return only the corrected JSON object.");
    message
}

/// The repair request after the program's `validate=` function rejected a
/// well-typed answer.
pub(super) fn validate_message(issues: &[JsonValue]) -> String {
    let mut message = String::from("The program checked your answer and found problems:\n");
    for issue in issues {
        let text = issue.get("message").and_then(JsonValue::as_str).unwrap_or("");
        message.push_str(&format!("- {text}\n"));
    }
    message.push_str("Fix them and return only the corrected JSON object.");
    message
}

/// Parse the model's text as one JSON value. A Markdown code fence around
/// the object is tolerated, since models add one out of habit.
pub(super) fn parse_answer(content: &str) -> Result<JsonValue, String> {
    let trimmed = content.trim();
    let body = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|rest| rest.trim_end().strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(trimmed);
    serde_json::from_str(body).map_err(|error| format!("the answer is not valid JSON: {error}"))
}

/// The `issues` entry for an answer that is not JSON at all.
pub(super) fn parse_issue(message: String) -> JsonValue {
    json!({"path": "$", "message": message})
}

/// Before-run warning: a `model.ask(..., output=str)` answer, or one with
/// no `output=`, passed to `json_loads`. The reply is plain text, so a JSON answer cut off or
/// malformed fails in `json_loads`, outside the ask's repair turns; asking
/// for the shape (`output=list[Edit]`) lets `model.ask` check the answer
/// and ask again. Names are matched across the program, not per scope.
pub(super) fn text_json_warnings(statements: &[crate::stone_ast::Stmt]) -> Vec<String> {
    use crate::stone_ast::{AssignTarget, Expr, Stmt};
    fn is_text_ask(expr: &Expr) -> bool {
        matches!(expr, Expr::MethodCall { method, named, .. }
            if method == "ask"
                && named.iter().all(|(name, value)| name != "output" || matches!(value, Expr::Name(ty) if ty == "str")))
    }
    fn each_statement<'a>(statements: &'a [Stmt], visit: &mut dyn FnMut(&'a Stmt)) {
        for statement in statements {
            visit(statement);
            match statement {
                Stmt::For { body, .. } | Stmt::While { body, .. } | Stmt::With { body, .. } => each_statement(body, visit),
                Stmt::If { then_branch, else_branch, .. } => {
                    each_statement(then_branch, visit);
                    each_statement(else_branch, visit);
                }
                Stmt::Try { body, handlers } => {
                    each_statement(body, visit);
                    for handler in handlers {
                        each_statement(&handler.body, visit);
                    }
                }
                Stmt::FunctionDef(function) => each_statement(&function.body, visit),
                _ => {}
            }
        }
    }
    let mut text_names = std::collections::HashSet::new();
    each_statement(statements, &mut |statement| {
        if let Stmt::Assign { target: AssignTarget::Name(name), value } = statement {
            if is_text_ask(value) {
                text_names.insert(name.clone());
            }
        }
    });
    let mut shown = Vec::new();
    crate::stone_excerpt::visit_statements(statements, &mut |expr| {
        let Expr::Call(call) = expr else { return };
        if call.name != "json_loads" {
            return;
        }
        let text = match call.positional.first() {
            Some(Expr::Name(name)) if text_names.contains(name) => name.clone(),
            Some(arg) if is_text_ask(arg) => "model.ask(...)".to_string(),
            _ => return,
        };
        if !shown.contains(&text) {
            shown.push(text);
        }
    });
    shown
        .into_iter()
        .map(|text| {
            format!(
                "json_loads({text}) parses a model.ask() answer asked for as text (output=str or no output=): a reply cut off or not quite JSON fails in json_loads, and the model is not asked again. Ask for the shape instead, e.g. `class Edit(Record)` with path, old and new fields and `output=list[Edit]`; model.ask then checks the answer and sends a wrong one back for repair"
            )
        })
        .collect()
}

/// Scripted model replies for unit tests, held by the session: each model
/// call takes the next reply instead of calling the Gateway.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct TestModel {
    pub(crate) replies: std::collections::VecDeque<String>,
    pub(crate) requests: Vec<JsonValue>,
}

/// Finish reasons that mean the provider stopped at the output-token limit:
/// Anthropic `max_tokens`, OpenAI and llama.cpp `length`, the Responses API's
/// `incomplete` / `max_output_tokens`.
const OUTPUT_LIMIT_REASONS: &[&str] = &["max_tokens", "length", "max_output_tokens", "incomplete"];

/// The finish reason of a reply the provider cut at the output-token limit.
pub(super) fn cut_at_output_limit(response: &nu_protocol::Value) -> Option<String> {
    let nu_protocol::Value::Record { val, .. } = response else {
        return None;
    };
    match val.get("finish_reason") {
        Some(nu_protocol::Value::String { val, .. }) if OUTPUT_LIMIT_REASONS.contains(&val.as_str()) => {
            Some(val.clone())
        }
        _ => None,
    }
}

/// Finish reasons that mean the provider declined to answer: Anthropic
/// `refusal`, OpenAI `content_filter`.
const REFUSAL_REASONS: &[&str] = &["refusal", "content_filter"];

/// The finish reason of a reply the provider declined to give.
pub(super) fn refused(response: &nu_protocol::Value) -> Option<String> {
    let nu_protocol::Value::Record { val, .. } = response else {
        return None;
    };
    match val.get("finish_reason") {
        Some(nu_protocol::Value::String { val, .. }) if REFUSAL_REASONS.contains(&val.as_str()) => Some(val.clone()),
        _ => None,
    }
}

#[cfg(test)]
impl TestModel {
    /// A reply starting with `[cut]` comes back with the finish reason of a
    /// reply cut at the output limit; one starting with `[refusal]`, with the
    /// finish reason of a refusal.
    pub(super) fn reply(&mut self, request: &JsonValue) -> nu_protocol::Value {
        self.requests.push(request.clone());
        let reply = self.replies.pop_front().unwrap_or_default();
        let (reply, finish_reason) = match (reply.strip_prefix("[cut]"), reply.strip_prefix("[refusal]")) {
            (Some(rest), _) => (rest.to_string(), "max_tokens"),
            (_, Some(rest)) => (rest.to_string(), "refusal"),
            _ => (reply, "stop"),
        };
        crate::json::json_to_nu_value(
            json!({
                "ok": true,
                "text": reply.clone(),
                "content": reply,
                "finish_reason": finish_reason,
                "provider": "test",
                "messages": [],
                "usage": {"input_tokens": 10, "cached_input_tokens": 4, "output_tokens": 5, "total_tokens": 15},
            }),
            nu_protocol::Span::unknown(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_answer, repair_message, text_json_warnings};
    use serde_json::json;

    #[test]
    fn answers_may_be_fenced() {
        assert_eq!(
            parse_answer("```json\n{\"a\": 1}\n```").unwrap(),
            json!({"a": 1})
        );
        assert_eq!(parse_answer(" {\"a\": 1} ").unwrap(), json!({"a": 1}));
        assert!(parse_answer("sure! {\"a\": 1}").is_err());
    }

    #[test]
    fn repair_lists_each_problem() {
        let message = repair_message(
            &[
                json!({"path": "$.steps[1]", "message": "expected string, got 3"}),
                json!({"path": "$", "message": "missing required field `risky` (boolean)"}),
            ],
            super::TypeFormat::JsonSchema,
        );
        assert!(message.contains("- $.steps[1]: expected string, got 3"));
        assert!(message.contains("missing required field `risky`"));
    }

    #[test]
    fn warns_when_a_text_answer_is_parsed_as_json() {
        let warnings_for = |source: &str| {
            let program = crate::stone_ast::lower_source(source).expect("program parses");
            text_json_warnings(&program.statements)
        };
        let named = warnings_for(
            "def fix():\n    plan = model.ask(\"edits\", output=str)\n    for e in json_loads(plan):\n        print(e)\n",
        );
        assert_eq!(named.len(), 1, "{named:?}");
        assert!(named[0].starts_with("json_loads(plan) parses a model.ask() answer asked for as text"), "{named:?}");
        let direct = warnings_for("x = json_loads(model.ask(\"edits\", output=str))\n");
        assert_eq!(direct.len(), 1, "{direct:?}");
        // No output= is text too; a later `plan = str(plan)` does not hide it.
        let untyped = warnings_for("plan = model.ask(\"edits\")\nplan = str(plan)\np = json_loads(plan)\n");
        assert_eq!(untyped.len(), 1, "{untyped:?}");
        assert!(warnings_for("plan = model.ask(\"edits\", output=list[str])\nx = json_loads(\"[1]\")\n").is_empty());
        assert!(warnings_for("plan = model.ask(\"a test file\", output=str)\nprint(plan)\n").is_empty());
    }
}
