use proc_macro2::Span;

use super::BuiltinTable;
use crate::interp::{InterpError, Result};
use crate::value::Value;

pub(super) fn option_payload_some(payload: &crate::value::EnumPayload) -> Option<&Value> {
    match payload {
        crate::value::EnumPayload::Tuple(t) if t.len() == 1 => Some(&t[0]),
        _ => None,
    }
}

fn option_unwrap(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "unwrap takes no arguments".to_string()));
    }
    match receiver {
        Value::Enum { type_name, variant, payload } if type_name == "Option" => {
            if variant == "Some" {
                if let Some(v) = option_payload_some(&payload) {
                    return Ok(v.clone());
                }
                Err(InterpError::at(span, "Some payload not a single value".to_string()))
            } else {
                Err(InterpError::at(span, "called `Option::unwrap()` on a `None` value".to_string()))
            }
        }
        other => Err(InterpError::at(span, format!("unwrap: not an Option, got {other}"))),
    }
}

fn option_expect(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("expect: expected 1 argument, got {}", args.len())));
    }
    let msg = match &args[0] {
        Value::Str(s) => s.clone(),
        other => format!("{other}"),
    };
    match receiver {
        Value::Enum { type_name, variant, payload } if type_name == "Option" => {
            if variant == "Some" {
                if let Some(v) = option_payload_some(&payload) {
                    return Ok(v.clone());
                }
                Err(InterpError::at(span, "Some payload not a single value".to_string()))
            } else {
                Err(InterpError::at(span, msg))
            }
        }
        other => Err(InterpError::at(span, format!("expect: not an Option, got {other}"))),
    }
}

fn option_is_some(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "is_some takes no arguments".to_string()));
    }
    match receiver {
        Value::Enum { type_name, variant, .. } if type_name == "Option" => {
            Ok(Value::Bool(variant == "Some"))
        }
        other => Err(InterpError::at(span, format!("is_some: not an Option, got {other}"))),
    }
}

fn option_is_none(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "is_none takes no arguments".to_string()));
    }
    match receiver {
        Value::Enum { type_name, variant, .. } if type_name == "Option" => {
            Ok(Value::Bool(variant == "None"))
        }
        other => Err(InterpError::at(span, format!("is_none: not an Option, got {other}"))),
    }
}

fn option_unwrap_or(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("unwrap_or: expected 1 argument, got {}", args.len())));
    }
    match receiver {
        Value::Enum { type_name, variant, payload } if type_name == "Option" => {
            if variant == "Some" {
                if let Some(v) = option_payload_some(&payload) {
                    return Ok(v.clone());
                }
                Err(InterpError::at(span, "Some payload not a single value".to_string()))
            } else {
                Ok(args[0].clone())
            }
        }
        other => Err(InterpError::at(span, format!("unwrap_or: not an Option, got {other}"))),
    }
}

fn option_unwrap_or_default(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "unwrap_or_default takes no arguments".to_string()));
    }
    match receiver {
        Value::Enum { type_name, variant, payload } if type_name == "Option" => {
            if variant == "Some" {
                if let Some(v) = option_payload_some(&payload) {
                    return Ok(v.clone());
                }
                Err(InterpError::at(span, "Some payload not a single value".to_string()))
            } else {
                Ok(Value::Int(0))
            }
        }
        other => Err(InterpError::at(span, format!("unwrap_or_default: not an Option, got {other}"))),
    }
}

fn option_ok_or(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("ok_or: expected 1 argument, got {}", args.len())));
    }
    match receiver {
        Value::Enum { type_name, variant, payload } if type_name == "Option" => {
            if variant == "Some" {
                if let Some(v) = option_payload_some(&payload) {
                    return Ok(Value::Enum {
                        type_name: "Result".into(),
                        variant: "Ok".into(),
                        payload: crate::value::EnumPayload::Tuple(vec![v.clone()]),
                    });
                }
                Err(InterpError::at(span, "Some payload not a single value".to_string()))
            } else {
                Ok(Value::Enum {
                    type_name: "Result".into(),
                    variant: "Err".into(),
                    payload: crate::value::EnumPayload::Tuple(vec![args[0].clone()]),
                })
            }
        }
        other => Err(InterpError::at(span, format!("ok_or: not an Option, got {other}"))),
    }
}

pub(super) fn option_as_ref(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "as_ref takes no arguments".to_string()));
    }
    Ok(receiver)
}

fn option_take(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "take takes no arguments".to_string()));
    }
    match receiver {
        Value::Enum { type_name, .. } if type_name == "Option" => {
            let old = std::mem::replace(receiver, Value::Enum {
                type_name: "Option".into(),
                variant: "None".into(),
                payload: crate::value::EnumPayload::Unit,
            });
            Ok(old)
        }
        other => Err(InterpError::at(span, format!("take: not an Option, got {other}"))),
    }
}

fn option_replace(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("replace: expected 1 argument, got {}", args.len())));
    }
    match receiver {
        Value::Enum { type_name, .. } if type_name == "Option" => {
            let old = std::mem::replace(receiver, Value::Enum {
                type_name: "Option".into(),
                variant: "Some".into(),
                payload: crate::value::EnumPayload::Tuple(vec![args[0].clone()]),
            });
            Ok(old)
        }
        other => Err(InterpError::at(span, format!("replace: not an Option, got {other}"))),
    }
}

pub(super) fn register(t: &mut BuiltinTable) {
    t.register_method("Option", "unwrap", option_unwrap);
    t.register_method("Option", "expect", option_expect);
    t.register_method("Option", "is_some", option_is_some);
    t.register_method("Option", "is_none", option_is_none);
    // `is_null` is a `*const T` / `*mut T` method, not `Option`, but
    // tests in the wild cast `Option<&T>` reps through raw pointers and
    // call `.is_null()` on what — to the interpreter — is still an
    // `Option`. Treat as `is_none`.
    t.register_method("Option", "is_null", option_is_none);
    t.register_method("Option", "unwrap_or", option_unwrap_or);
    t.register_method("Option", "unwrap_or_default", option_unwrap_or_default);
    t.register_method("Option", "ok_or", option_ok_or);
    t.register_method("Option", "as_ref", option_as_ref);
    t.register_method("Option", "as_mut", option_as_ref);
    t.register_method("Option", "as_deref", option_as_ref);
    t.register_method("Option", "cloned", option_as_ref);
    t.register_method("Option", "copied", option_as_ref);
    t.register_mut_method("Option", "take", option_take);
    t.register_mut_method("Option", "replace", option_replace);
}
