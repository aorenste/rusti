use proc_macro2::Span;

use super::BuiltinTable;
use super::option::{option_as_ref, option_payload_some};
use crate::interp::{InterpError, Result};
use crate::value::Value;

fn result_unwrap(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "unwrap takes no arguments".to_string()));
    }
    match receiver {
        Value::Enum { type_name, variant, payload } if type_name == "Result" => {
            if variant == "Ok" {
                if let Some(v) = option_payload_some(&payload) {
                    return Ok(v.clone());
                }
                Err(InterpError::at(span, "Ok payload not a single value".to_string()))
            } else {
                let inner = option_payload_some(&payload)
                    .map(|v| format!("{v}"))
                    .unwrap_or_else(|| "<unknown>".to_string());
                Err(InterpError::at(span, format!("called `Result::unwrap()` on an `Err` value: {inner}")))
            }
        }
        other => Err(InterpError::at(span, format!("unwrap: not a Result, got {other}"))),
    }
}

fn result_expect(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("expect: expected 1 argument, got {}", args.len())));
    }
    let msg = match &args[0] {
        Value::Str(s) => s.clone(),
        other => format!("{other}"),
    };
    match receiver {
        Value::Enum { type_name, variant, payload } if type_name == "Result" => {
            if variant == "Ok" {
                if let Some(v) = option_payload_some(&payload) {
                    return Ok(v.clone());
                }
                Err(InterpError::at(span, "Ok payload not a single value".to_string()))
            } else {
                Err(InterpError::at(span, msg))
            }
        }
        other => Err(InterpError::at(span, format!("expect: not a Result, got {other}"))),
    }
}

fn result_unwrap_err(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "unwrap_err takes no arguments".to_string()));
    }
    match receiver {
        Value::Enum { type_name, variant, payload } if type_name == "Result" => {
            if variant == "Err" {
                if let Some(v) = option_payload_some(&payload) {
                    return Ok(v.clone());
                }
                Err(InterpError::at(span, "Err payload not a single value".to_string()))
            } else {
                Err(InterpError::at(span, "called `Result::unwrap_err()` on an `Ok` value".to_string()))
            }
        }
        other => Err(InterpError::at(span, format!("unwrap_err: not a Result, got {other}"))),
    }
}

fn result_expect_err(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("expect_err: expected 1 argument, got {}", args.len())));
    }
    let msg = match &args[0] {
        Value::Str(s) => s.clone(),
        other => format!("{other}"),
    };
    match receiver {
        Value::Enum { type_name, variant, payload } if type_name == "Result" => {
            if variant == "Err" {
                if let Some(v) = option_payload_some(&payload) {
                    return Ok(v.clone());
                }
                Err(InterpError::at(span, "Err payload not a single value".to_string()))
            } else {
                Err(InterpError::at(span, msg))
            }
        }
        other => Err(InterpError::at(span, format!("expect_err: not a Result, got {other}"))),
    }
}

fn result_is_ok(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "is_ok takes no arguments".to_string()));
    }
    match receiver {
        Value::Enum { type_name, variant, .. } if type_name == "Result" => {
            Ok(Value::Bool(variant == "Ok"))
        }
        other => Err(InterpError::at(span, format!("is_ok: not a Result, got {other}"))),
    }
}

fn result_is_err(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "is_err takes no arguments".to_string()));
    }
    match receiver {
        Value::Enum { type_name, variant, .. } if type_name == "Result" => {
            Ok(Value::Bool(variant == "Err"))
        }
        other => Err(InterpError::at(span, format!("is_err: not a Result, got {other}"))),
    }
}

fn result_ok(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "ok takes no arguments".to_string()));
    }
    match receiver {
        Value::Enum { type_name, variant, payload } if type_name == "Result" => {
            if variant == "Ok" {
                if let Some(v) = option_payload_some(&payload) {
                    return Ok(Value::Enum {
                        type_name: "Option".into(),
                        variant: "Some".into(),
                        payload: crate::value::EnumPayload::Tuple(vec![v.clone()]),
                    });
                }
                Err(InterpError::at(span, "Ok payload not a single value".to_string()))
            } else {
                Ok(Value::Enum {
                    type_name: "Option".into(),
                    variant: "None".into(),
                    payload: crate::value::EnumPayload::Unit,
                })
            }
        }
        other => Err(InterpError::at(span, format!("ok: not a Result, got {other}"))),
    }
}

fn result_err(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "err takes no arguments".to_string()));
    }
    match receiver {
        Value::Enum { type_name, variant, payload } if type_name == "Result" => {
            if variant == "Err" {
                if let Some(v) = option_payload_some(&payload) {
                    return Ok(Value::Enum {
                        type_name: "Option".into(),
                        variant: "Some".into(),
                        payload: crate::value::EnumPayload::Tuple(vec![v.clone()]),
                    });
                }
                Err(InterpError::at(span, "Err payload not a single value".to_string()))
            } else {
                Ok(Value::Enum {
                    type_name: "Option".into(),
                    variant: "None".into(),
                    payload: crate::value::EnumPayload::Unit,
                })
            }
        }
        other => Err(InterpError::at(span, format!("err: not a Result, got {other}"))),
    }
}

fn result_unwrap_or(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("unwrap_or: expected 1 argument, got {}", args.len())));
    }
    match receiver {
        Value::Enum { type_name, variant, payload } if type_name == "Result" => {
            if variant == "Ok" {
                if let Some(v) = option_payload_some(&payload) {
                    return Ok(v.clone());
                }
                Err(InterpError::at(span, "Ok payload not a single value".to_string()))
            } else {
                Ok(args[0].clone())
            }
        }
        other => Err(InterpError::at(span, format!("unwrap_or: not a Result, got {other}"))),
    }
}

fn result_unwrap_or_default(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "unwrap_or_default takes no arguments".to_string()));
    }
    match receiver {
        Value::Enum { type_name, variant, payload } if type_name == "Result" => {
            if variant == "Ok" {
                if let Some(v) = option_payload_some(&payload) {
                    return Ok(v.clone());
                }
                Err(InterpError::at(span, "Ok payload not a single value".to_string()))
            } else {
                Ok(Value::Int(0))
            }
        }
        other => Err(InterpError::at(span, format!("unwrap_or_default: not a Result, got {other}"))),
    }
}

pub(super) fn register(t: &mut BuiltinTable) {
    t.register_method("Result", "unwrap", result_unwrap);
    t.register_method("Result", "expect", result_expect);
    t.register_method("Result", "unwrap_err", result_unwrap_err);
    t.register_method("Result", "expect_err", result_expect_err);
    t.register_method("Result", "is_ok", result_is_ok);
    t.register_method("Result", "is_err", result_is_err);
    t.register_method("Result", "ok", result_ok);
    t.register_method("Result", "err", result_err);
    t.register_method("Result", "unwrap_or", result_unwrap_or);
    t.register_method("Result", "unwrap_or_default", result_unwrap_or_default);
    t.register_method("Result", "as_ref", option_as_ref);
    t.register_method("Result", "as_mut", option_as_ref);
}
