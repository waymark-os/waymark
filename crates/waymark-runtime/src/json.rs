// SPDX-License-Identifier: MIT OR Apache-2.0

use nu_protocol::{
    shell_error::{generic::GenericError, io::ErrorKind, ErrorSite},
    PipelineData, Record, ShellError, Span, Value,
};
use serde_json::{json, Map, Number, Value as JsonValue};

use crate::stone_correction;

#[cfg(test)]
pub(crate) fn success_response(value: JsonValue, cwd: String) -> JsonValue {
    json!({
        "ok": true,
        "cwd": cwd,
        "value": value,
    })
}

pub(crate) fn success_response_with_output(
    value: JsonValue,
    cwd: String,
    stdout: String,
    stderr: String,
) -> JsonValue {
    json!({
        "ok": true,
        "cwd": cwd,
        "value": value,
        "output": {
            "stdout": stdout,
            "stderr": stderr,
        },
    })
}

/// The result of an attempt whose budget ran out (design 5.3): not a
/// program error, so it carries the host's `unfinished` record as data.
/// `error` is kept so clients that only read `ok` and `error` still see why.
pub(crate) fn unfinished_response(
    unfinished: JsonValue,
    cwd: String,
    output: Option<JsonValue>,
) -> JsonValue {
    let detail = unfinished
        .get("message")
        .and_then(JsonValue::as_str)
        .unwrap_or("the attempt's budget is used up")
        .to_string();
    let mut root = json!({
        "ok": false,
        "status": "unfinished",
        "cwd": cwd,
        "error": {
            "type": "Unfinished",
            "code": "stone_budget_exhausted",
            "message": "Stone attempt budget exhausted",
            "detail": detail,
        },
        "unfinished": unfinished,
    });
    if let Some(output) = output {
        root["output"] = output;
    }
    root
}

#[cfg(test)]
pub(crate) fn error_response(err: &ShellError, cwd: Option<String>) -> JsonValue {
    error_response_inner(err, cwd, None)
}

pub(crate) fn error_response_with_source(
    err: &ShellError,
    cwd: Option<String>,
    source: &str,
) -> JsonValue {
    error_response_inner(err, cwd, Some(source))
}

fn error_response_inner(err: &ShellError, cwd: Option<String>, source: Option<&str>) -> JsonValue {
    let mut root = Map::new();
    root.insert("ok".into(), JsonValue::Bool(false));
    if let Some(cwd) = cwd {
        root.insert("cwd".into(), JsonValue::String(cwd));
    }
    let mut error = shell_error_json(err);
    if let Some(source) = source {
        if let Some(correction) = stone_correction::correction_for_error(err, source) {
            if let Some(fields) = error.as_object_mut() {
                fields.insert("correction".into(), correction);
            }
        }
    }
    root.insert("error".into(), error);
    JsonValue::Object(root)
}

pub(crate) fn pipeline_to_json_value(
    data: PipelineData,
    span: Span,
) -> Result<JsonValue, ShellError> {
    let value = data.into_value(span)?;
    Ok(nu_to_json_value(&value))
}

pub(crate) fn parse_json_bytes(bytes: &[u8], span: Span) -> Result<Value, ShellError> {
    let json = serde_json::from_slice::<JsonValue>(bytes).map_err(|err| {
        ShellError::Generic(GenericError::new("Invalid JSON", err.to_string(), span))
    })?;
    Ok(json_to_nu_value(json, span))
}

pub(crate) fn nu_to_json_value(value: &Value) -> JsonValue {
    match value {
        Value::Nothing { .. } => JsonValue::Null,
        Value::Bool { val, .. } => JsonValue::Bool(*val),
        Value::Int { val, .. } => JsonValue::Number(Number::from(*val)),
        Value::Float { val, .. } => Number::from_f64(*val).map_or_else(
            || {
                json!({
                    "$type": "float",
                    "value": val.to_string(),
                })
            },
            JsonValue::Number,
        ),
        Value::String { val, .. } | Value::Glob { val, .. } => JsonValue::String(val.clone()),
        Value::Filesize { val, .. } => json!({
            "$type": "filesize",
            "bytes": i64::from(*val),
        }),
        Value::Duration { val, .. } => json!({
            "$type": "duration",
            "nanos": val,
        }),
        Value::Date { val, .. } => JsonValue::String(val.to_rfc3339()),
        Value::Range { val, .. } => json!({
            "$type": "range",
            "value": val.to_string(),
        }),
        Value::Binary { val, .. } => json!({
            "$type": "binary",
            "hex": encode_hex(val),
        }),
        Value::CellPath { val, .. } => json!({
            "$type": "cell-path",
            "value": val.to_string(),
        }),
        Value::Closure { .. } => json!({
            "$type": "closure",
        }),
        Value::Custom { val, .. } => json!({
            "$type": "custom",
            "name": val.type_name(),
        }),
        Value::Error { error, .. } => json!({
            "$type": "error",
            "error": shell_error_json(error),
        }),
        Value::List { vals, .. } => JsonValue::Array(vals.iter().map(nu_to_json_value).collect()),
        Value::Record { val, .. } => record_to_json(val),
    }
}

pub(crate) fn json_to_nu_value(value: JsonValue, span: Span) -> Value {
    match value {
        JsonValue::Null => Value::nothing(span),
        JsonValue::Bool(val) => Value::bool(val, span),
        JsonValue::Number(val) => {
            if let Some(int) = val.as_i64() {
                Value::int(int, span)
            } else if let Some(uint) = val.as_u64() {
                match i64::try_from(uint) {
                    Ok(int) => Value::int(int, span),
                    Err(_) => Value::float(uint as f64, span),
                }
            } else if let Some(float) = val.as_f64() {
                Value::float(float, span)
            } else {
                Value::string(val.to_string(), span)
            }
        }
        JsonValue::String(val) => Value::string(val, span),
        JsonValue::Array(vals) => Value::list(
            vals.into_iter()
                .map(|value| json_to_nu_value(value, span))
                .collect(),
            span,
        ),
        JsonValue::Object(map) => {
            let mut record = Record::with_capacity(map.len());
            for (key, value) in map {
                record.push(key, json_to_nu_value(value, span));
            }
            Value::record(record, span)
        }
    }
}

fn record_to_json(record: &Record) -> JsonValue {
    let mut map = Map::with_capacity(record.len());
    for (key, value) in record {
        map.insert(key.clone(), nu_to_json_value(value));
    }
    JsonValue::Object(map)
}

fn shell_error_json(err: &ShellError) -> JsonValue {
    let (kind, code) = error_kind_and_code(err);
    let task_failure = code == "task_failure";
    let mut map = Map::new();
    map.insert("kind".into(), JsonValue::String(kind.into()));
    map.insert("code".into(), JsonValue::String(code));
    map.insert("message".into(), JsonValue::String(err.to_string()));
    // The Stone error type (FileNotFoundError, ExpectationFailed, ...), so a
    // caller or parent attempt can branch on the kind of failure. A host
    // error also carries its structured check report.
    let (error_type, host_fields) = crate::stone_eval::stone_error_type_and_host_fields(err);
    map.insert("type".into(), JsonValue::String(error_type));
    for (key, value) in host_fields {
        map.insert(key, value);
    }
    // Rust-side detail (the error's debug form, the runtime source line
    // that raised it) is for runtime developers, not for programs.
    let internals = std::env::var_os("WAYMARK_ERROR_DEBUG").is_some_and(|value| value != "0");
    if internals {
        map.insert("debug".into(), JsonValue::String(format!("{err:?}")));
    }

    match err {
        ShellError::TypeMismatch { err_message, span } => {
            map.insert("detail".into(), JsonValue::String(err_message.clone()));
            insert_span(&mut map, *span);
        }
        ShellError::RuntimeTypeMismatch {
            expected,
            actual,
            span,
        } => {
            map.insert("expected".into(), JsonValue::String(expected.to_string()));
            map.insert("actual".into(), JsonValue::String(actual.to_string()));
            insert_span(&mut map, *span);
        }
        ShellError::MissingParameter { param_name, span } => {
            map.insert("parameter".into(), JsonValue::String(param_name.clone()));
            insert_span(&mut map, *span);
        }
        ShellError::NeedsPositiveValue { span } => {
            insert_span(&mut map, *span);
        }
        ShellError::PipelineEmpty { dst_span } => {
            insert_span(&mut map, *dst_span);
        }
        ShellError::ExternalNotSupported { span } => {
            insert_span(&mut map, *span);
        }
        ShellError::Io(err) => {
            map.insert(
                "io_kind".into(),
                JsonValue::String(io_kind_string(&err.kind)),
            );
            if let Some(path) = &err.path {
                map.insert("path".into(), JsonValue::String(path.display().to_string()));
            }
            if let Some(context) = &err.additional_context {
                map.insert("context".into(), JsonValue::String(context.to_string()));
            }
            if let (true, Some(location)) = (internals, &err.location) {
                map.insert("location".into(), JsonValue::String(location.clone()));
            }
            insert_span(&mut map, err.span);
        }
        ShellError::Generic(err) => {
            map.insert("detail".into(), JsonValue::String(err.msg.to_string()));
            if let Some(help) = &err.help {
                map.insert("help".into(), JsonValue::String(help.to_string()));
                if task_failure {
                    if let Some(declared_code) = help.strip_prefix("code=") {
                        if !declared_code.is_empty() {
                            map.insert(
                                "declared_code".into(),
                                JsonValue::String(declared_code.to_string()),
                            );
                        }
                    }
                }
            }
            match &err.site {
                ErrorSite::Span(span) => insert_span(&mut map, *span),
                ErrorSite::Location(location) => {
                    if internals {
                        map.insert("location".into(), JsonValue::String(location.clone()));
                    }
                }
            }
            // A host error's record travels as an inner error; its fields
            // are already at the top level, so it is not repeated here.
            let related = err
                .inner
                .iter()
                .filter(|inner| {
                    !matches!(inner, ShellError::Generic(generic) if generic.code.to_string() == "stone_host_error_record")
                        && !crate::stone_ast::is_location_marker(inner)
                        && !crate::stone_ast::is_more_mistakes(inner)
                })
                .map(shell_error_json)
                .collect::<Vec<_>>();
            if !related.is_empty() {
                map.insert("related".into(), JsonValue::Array(related));
            }
            // The other mistakes found before the run, each with its own
            // detail and line.
            let more = err
                .inner
                .iter()
                .filter_map(|inner| match inner {
                    ShellError::Generic(holder) if crate::stone_ast::is_more_mistakes(inner) => {
                        Some(holder.inner.iter().map(shell_error_json))
                    }
                    _ => None,
                })
                .flatten()
                .collect::<Vec<_>>();
            if !more.is_empty() {
                map.insert("more".into(), JsonValue::Array(more));
            }
            // An error found before the program ran (syntax, scope, imports,
            // admission) names its statement the way a runtime error's
            // trace does, as a one-frame trace.
            if let Some(frame) = crate::stone_ast::error_location_of(err) {
                map.insert("trace".into(), JsonValue::Array(vec![frame]));
            }
            if let Some(source) = &err.source {
                map.insert("source".into(), JsonValue::String(source.to_string()));
            }
        }
        _ => {}
    }

    JsonValue::Object(map)
}

fn error_kind_and_code(err: &ShellError) -> (&'static str, String) {
    match err {
        ShellError::TypeMismatch { .. } | ShellError::RuntimeTypeMismatch { .. } => {
            ("type_mismatch", "type_mismatch".into())
        }
        ShellError::MissingParameter { .. } => ("missing_parameter", "missing_parameter".into()),
        ShellError::NeedsPositiveValue { .. } => ("invalid_value", "needs_positive_value".into()),
        ShellError::PipelineEmpty { .. } => ("pipeline", "pipeline_empty".into()),
        ShellError::ExternalNotSupported { .. } => ("unsupported", "external_not_supported".into()),
        ShellError::Io(_) => ("io", "io_error".into()),
        ShellError::Generic(err) => match err.code.as_ref() {
            "parse_error" => ("parse", "parse_error".into()),
            "compile_error" => ("compile", "compile_error".into()),
            "nu::shell::error" => ("generic", "generic_error".into()),
            other => ("generic", other.to_string()),
        },
        _ => ("shell_error", "shell_error".into()),
    }
}

fn insert_span(map: &mut Map<String, JsonValue>, span: Span) {
    if span != Span::unknown() {
        map.insert(
            "span".into(),
            json!({
                "start": span.start,
                "end": span.end,
            }),
        );
    }
}

fn io_kind_string(kind: &ErrorKind) -> String {
    match kind {
        ErrorKind::Std(kind, ..) => std_error_kind_string(kind),
        other => to_snake_case(&format!("{other:?}")),
    }
}

fn std_error_kind_string(kind: &std::io::ErrorKind) -> String {
    to_snake_case(&format!("{kind:?}"))
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn to_snake_case(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for (index, ch) in name.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if index != 0 {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use nu_protocol::{Record, ShellError, Span, Value};
    use serde_json::json;

    use super::{
        encode_hex, error_response, json_to_nu_value, nu_to_json_value, parse_json_bytes,
        success_response, success_response_with_output, to_snake_case,
    };

    #[test]
    fn response_helpers_build_stable_envelopes() {
        assert_eq!(
            success_response(json!({"answer": 42}), "/work".to_string()),
            json!({
                "ok": true,
                "cwd": "/work",
                "value": {"answer": 42},
            })
        );
        assert_eq!(
            success_response_with_output(
                json!(["a", "b"]),
                "/work".to_string(),
                "out".to_string(),
                "err".to_string(),
            ),
            json!({
                "ok": true,
                "cwd": "/work",
                "value": ["a", "b"],
                "output": {
                    "stdout": "out",
                    "stderr": "err",
                },
            })
        );
    }

    #[test]
    fn nu_values_convert_to_json_losslessly_where_possible() {
        let span = Span::unknown();
        let mut record = Record::new();
        record.push("nothing", Value::nothing(span));
        record.push("bool", Value::bool(true, span));
        record.push("int", Value::int(-3, span));
        record.push("float", Value::float(1.5, span));
        record.push("string", Value::string("text", span));
        record.push("binary", Value::binary(vec![0, 15, 255], span));
        record.push(
            "list",
            Value::list(vec![Value::int(1, span), Value::string("two", span)], span),
        );

        assert_eq!(
            nu_to_json_value(&Value::record(record, span)),
            json!({
                "nothing": null,
                "bool": true,
                "int": -3,
                "float": 1.5,
                "string": "text",
                "binary": {
                    "$type": "binary",
                    "hex": "000fff",
                },
                "list": [1, "two"],
            })
        );
    }

    #[test]
    fn non_finite_nu_floats_use_typed_json_markers() {
        assert_eq!(
            nu_to_json_value(&Value::float(f64::INFINITY, Span::unknown())),
            json!({
                "$type": "float",
                "value": "inf",
            })
        );
        assert_eq!(
            nu_to_json_value(&Value::float(f64::NEG_INFINITY, Span::unknown())),
            json!({
                "$type": "float",
                "value": "-inf",
            })
        );
    }

    #[test]
    fn json_numbers_convert_to_nu_int_or_float() {
        let span = Span::unknown();

        assert_eq!(json_to_nu_value(json!(-7), span).as_int().expect("int"), -7);
        assert_eq!(
            json_to_nu_value(json!(u64::MAX), span)
                .as_float()
                .expect("large unsigned becomes float"),
            u64::MAX as f64
        );
        assert_eq!(
            json_to_nu_value(json!(1.25), span)
                .as_float()
                .expect("float"),
            1.25
        );
    }

    #[test]
    fn parse_json_bytes_reports_invalid_json() {
        let err = parse_json_bytes(b"{not-json", Span::unknown()).expect_err("invalid json");

        assert!(err.to_string().contains("Invalid JSON"));
    }

    #[test]
    fn generic_error_response_includes_cwd_and_related_errors() {
        let inner = ShellError::Generic(nu_protocol::shell_error::generic::GenericError::new(
            "Inner",
            "inner detail",
            Span::new(1, 2),
        ));
        let err = ShellError::Generic(
            nu_protocol::shell_error::generic::GenericError::new(
                "Outer",
                "outer detail",
                Span::new(3, 5),
            )
            .with_code("custom_code")
            .with_help("try another value")
            .with_inner(vec![inner]),
        );

        let response = error_response(&err, Some("/work".to_string()));
        assert_eq!(response["ok"], json!(false));
        assert_eq!(response["cwd"], json!("/work"));
        assert_eq!(response["error"]["kind"], json!("generic"));
        assert_eq!(response["error"]["code"], json!("custom_code"));
        assert_eq!(response["error"]["detail"], json!("outer detail"));
        assert_eq!(response["error"]["help"], json!("try another value"));
        assert_eq!(response["error"]["span"], json!({"start": 3, "end": 5}));
        assert_eq!(
            response["error"]["related"][0]["detail"],
            json!("inner detail")
        );
    }

    #[test]
    fn hex_and_snake_case_helpers_are_stable() {
        assert_eq!(encode_hex(&[0, 1, 10, 255]), "00010aff");
        assert_eq!(to_snake_case("AlreadyExists"), "already_exists");
        assert_eq!(to_snake_case("ioError"), "io_error");
        assert_eq!(to_snake_case("lowercase"), "lowercase");
    }
}
