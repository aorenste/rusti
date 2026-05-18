use proc_macro2::Span;

use super::BuiltinTable;
use crate::interp::{InterpError, Result};
use crate::value::Value;

fn str_push_str(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, "push_str: expected 1 argument".to_string()));
    }
    let to_add = match &args[0] {
        Value::Str(s) => s.clone(),
        other => format!("{other}"),
    };
    match receiver {
        Value::Str(s) => {
            s.push_str(&to_add);
            Ok(Value::Unit)
        }
        other => Err(InterpError::at(span, format!("push_str: not a String, got {other}"))),
    }
}

fn str_push(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, "push: expected 1 argument".to_string()));
    }
    let c = match &args[0] {
        Value::Char(c) => *c,
        other => return Err(InterpError::at(span, format!("push: expected char, got {other}"))),
    };
    match receiver {
        Value::Str(s) => {
            s.push(c);
            Ok(Value::Unit)
        }
        other => Err(InterpError::at(span, format!("push: not a String, got {other}"))),
    }
}

fn str_as_bytes(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Str(s) => Ok(Value::ByteStr(s.into_bytes())),
        Value::ByteStr(b) => Ok(Value::ByteStr(b)),
        other => Err(InterpError::at(span, format!("as_bytes: not a string, got {other}"))),
    }
}

fn str_chars(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Str(s) => Ok(Value::Vec(s.chars().map(Value::Char).collect())),
        other => Err(InterpError::at(span, format!("chars: not a string, got {other}"))),
    }
}

fn str_to_owned(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Str(s) => Ok(Value::Str(s)),
        other => Err(InterpError::at(span, format!("to_owned: not a string, got {other}"))),
    }
}

fn str_trim(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Str(s) => Ok(Value::Str(s.trim().to_string())),
        other => Err(InterpError::at(span, format!("trim: not a string, got {other}"))),
    }
}

fn str_trim_start(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Str(s) => Ok(Value::Str(s.trim_start().to_string())),
        other => Err(InterpError::at(span, format!("trim_start: not a string, got {other}"))),
    }
}

fn str_trim_end(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Str(s) => Ok(Value::Str(s.trim_end().to_string())),
        other => Err(InterpError::at(span, format!("trim_end: not a string, got {other}"))),
    }
}

fn str_to_uppercase(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Str(s) => Ok(Value::Str(s.to_uppercase())),
        other => Err(InterpError::at(span, format!("to_uppercase: not a string, got {other}"))),
    }
}

fn str_to_lowercase(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Str(s) => Ok(Value::Str(s.to_lowercase())),
        other => Err(InterpError::at(span, format!("to_lowercase: not a string, got {other}"))),
    }
}

fn str_contains(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, "contains: expected 1 argument".to_string()));
    }
    let needle = match &args[0] {
        Value::Str(s) => s.clone(),
        Value::Char(c) => c.to_string(),
        other => return Err(InterpError::at(span, format!("contains: expected str/char, got {other}"))),
    };
    match receiver {
        Value::Str(s) => Ok(Value::Bool(s.contains(&needle))),
        other => Err(InterpError::at(span, format!("contains: not a string, got {other}"))),
    }
}

fn str_starts_with(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, "starts_with: expected 1 argument".to_string()));
    }
    let needle = match &args[0] {
        Value::Str(s) => s.clone(),
        Value::Char(c) => c.to_string(),
        other => return Err(InterpError::at(span, format!("starts_with: expected str/char, got {other}"))),
    };
    match receiver {
        Value::Str(s) => Ok(Value::Bool(s.starts_with(&needle))),
        other => Err(InterpError::at(span, format!("starts_with: not a string, got {other}"))),
    }
}

fn str_ends_with(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, "ends_with: expected 1 argument".to_string()));
    }
    let needle = match &args[0] {
        Value::Str(s) => s.clone(),
        Value::Char(c) => c.to_string(),
        other => return Err(InterpError::at(span, format!("ends_with: expected str/char, got {other}"))),
    };
    match receiver {
        Value::Str(s) => Ok(Value::Bool(s.ends_with(&needle))),
        other => Err(InterpError::at(span, format!("ends_with: not a string, got {other}"))),
    }
}

fn str_strip_suffix(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, "strip_suffix: expected 1 argument".to_string()));
    }
    let suffix = match &args[0] {
        Value::Str(s) => s.clone(),
        Value::Char(c) => c.to_string(),
        other => return Err(InterpError::at(span, format!("strip_suffix: expected str/char, got {other}"))),
    };
    match receiver {
        Value::Str(s) => {
            let stripped = s.strip_suffix(&suffix);
            Ok(match stripped {
                Some(t) => Value::Enum {
                    type_name: "Option".into(),
                    variant: "Some".into(),
                    payload: crate::value::EnumPayload::Tuple(vec![Value::Str(t.to_string())]),
                },
                None => Value::Enum {
                    type_name: "Option".into(),
                    variant: "None".into(),
                    payload: crate::value::EnumPayload::Unit,
                },
            })
        }
        other => Err(InterpError::at(span, format!("strip_suffix: not a string, got {other}"))),
    }
}

fn str_strip_prefix(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, "strip_prefix: expected 1 argument".to_string()));
    }
    let prefix = match &args[0] {
        Value::Str(s) => s.clone(),
        Value::Char(c) => c.to_string(),
        other => return Err(InterpError::at(span, format!("strip_prefix: expected str/char, got {other}"))),
    };
    match receiver {
        Value::Str(s) => {
            let stripped = s.strip_prefix(&prefix);
            Ok(match stripped {
                Some(t) => Value::Enum {
                    type_name: "Option".into(),
                    variant: "Some".into(),
                    payload: crate::value::EnumPayload::Tuple(vec![Value::Str(t.to_string())]),
                },
                None => Value::Enum {
                    type_name: "Option".into(),
                    variant: "None".into(),
                    payload: crate::value::EnumPayload::Unit,
                },
            })
        }
        other => Err(InterpError::at(span, format!("strip_prefix: not a string, got {other}"))),
    }
}

fn str_eq(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, "eq: expected 1 argument".to_string()));
    }
    let other = match args[0].clone().unbox() {
        Value::Str(s) => s,
        Value::Char(c) => c.to_string(),
        v => return Err(InterpError::at(span, format!("eq: expected str/char, got {v}"))),
    };
    match receiver.unbox() {
        Value::Str(s) => Ok(Value::Bool(s == other)),
        v => Err(InterpError::at(span, format!("eq: not a string, got {v}"))),
    }
}

fn str_ne(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, "ne: expected 1 argument".to_string()));
    }
    let other = match args[0].clone().unbox() {
        Value::Str(s) => s,
        Value::Char(c) => c.to_string(),
        v => return Err(InterpError::at(span, format!("ne: expected str/char, got {v}"))),
    };
    match receiver.unbox() {
        Value::Str(s) => Ok(Value::Bool(s != other)),
        v => Err(InterpError::at(span, format!("ne: not a string, got {v}"))),
    }
}

fn str_replace(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 2 {
        return Err(InterpError::at(span, "replace: expected 2 arguments".to_string()));
    }
    let from = match &args[0] {
        Value::Str(s) => s.clone(),
        Value::Char(c) => c.to_string(),
        other => return Err(InterpError::at(span, format!("replace: expected str/char, got {other}"))),
    };
    let to = match &args[1] {
        Value::Str(s) => s.clone(),
        other => return Err(InterpError::at(span, format!("replace: expected str, got {other}"))),
    };
    match receiver {
        Value::Str(s) => Ok(Value::Str(s.replace(&from, &to))),
        other => Err(InterpError::at(span, format!("replace: not a string, got {other}"))),
    }
}

fn str_split(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, "split: expected 1 argument".to_string()));
    }
    let sep = match &args[0] {
        Value::Str(s) => s.clone(),
        Value::Char(c) => c.to_string(),
        other => return Err(InterpError::at(span, format!("split: expected str/char, got {other}"))),
    };
    match receiver {
        Value::Str(s) => Ok(Value::Vec(
            s.split(&sep).map(|p| Value::Str(p.to_string())).collect(),
        )),
        other => Err(InterpError::at(span, format!("split: not a string, got {other}"))),
    }
}

fn str_split_whitespace(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Str(s) => Ok(Value::Vec(
            s.split_whitespace().map(|p| Value::Str(p.to_string())).collect(),
        )),
        other => Err(InterpError::at(span, format!("split_whitespace: not a string, got {other}"))),
    }
}

fn str_split_ascii_whitespace(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Str(s) => Ok(Value::Vec(
            s.split_ascii_whitespace().map(|p| Value::Str(p.to_string())).collect(),
        )),
        other => Err(InterpError::at(span, format!("split_ascii_whitespace: not a string, got {other}"))),
    }
}

fn str_lines(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Str(s) => Ok(Value::Vec(
            s.lines().map(|p| Value::Str(p.to_string())).collect(),
        )),
        other => Err(InterpError::at(span, format!("lines: not a string, got {other}"))),
    }
}

fn str_repeat(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let n = match args.first() {
        Some(Value::Int(n)) => *n as usize,
        _ => return Err(InterpError::at(span, "repeat: expected integer".to_string())),
    };
    match receiver {
        Value::Str(s) => Ok(Value::Str(s.repeat(n))),
        other => Err(InterpError::at(span, format!("repeat: not a string, got {other}"))),
    }
}

fn str_parse(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    let s = match receiver {
        Value::Str(s) => s,
        other => return Err(InterpError::at(span, format!("parse: not a string, got {other}"))),
    };
    let trimmed = s.trim();
    let result = if let Ok(n) = trimmed.parse::<i64>() {
        Value::Enum {
            type_name: "Result".into(),
            variant: "Ok".into(),
            payload: crate::value::EnumPayload::Tuple(vec![Value::Int(n)]),
        }
    } else if let Ok(f) = trimmed.parse::<f64>() {
        Value::Enum {
            type_name: "Result".into(),
            variant: "Ok".into(),
            payload: crate::value::EnumPayload::Tuple(vec![Value::Float(f)]),
        }
    } else {
        Value::Enum {
            type_name: "Result".into(),
            variant: "Err".into(),
            payload: crate::value::EnumPayload::Tuple(vec![Value::Str(format!(
                "invalid: {s}"
            ))]),
        }
    };
    Ok(result)
}

fn str_len(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "len takes no arguments".to_string()));
    }
    match receiver {
        Value::Str(s) => Ok(Value::Int(s.len() as i64)),
        other => Err(InterpError::at(span, format!("len: not a string, got {other}"))),
    }
}

fn str_is_empty(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "is_empty takes no arguments".to_string()));
    }
    match receiver {
        Value::Str(s) => Ok(Value::Bool(s.is_empty())),
        other => Err(InterpError::at(span, format!("is_empty: not a string, got {other}"))),
    }
}

fn string_new(args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, format!("String::new: expected 0 arguments, got {}", args.len())));
    }
    Ok(Value::Str(String::new()))
}

fn string_from(args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("String::from: expected 1 argument, got {}", args.len())));
    }
    Ok(Value::Str(match &args[0] {
        Value::Str(s) => s.clone(),
        Value::Char(c) => c.to_string(),
        other => format!("{other}"),
    }))
}

fn string_with_capacity(args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("String::with_capacity: expected 1 argument, got {}", args.len())));
    }
    Ok(Value::Str(String::new()))
}

pub(super) fn register(t: &mut BuiltinTable) {
    // Constructors.
    t.register("String::new", string_new);
    t.register("std::string::String::new", string_new);
    t.register("String::from", string_from);
    t.register("std::string::String::from", string_from);
    t.register("String::with_capacity", string_with_capacity);
    t.register("std::string::String::with_capacity", string_with_capacity);

    // Mutating methods.
    t.register_mut_method("str", "push_str", str_push_str);
    t.register_mut_method("str", "push", str_push);

    // Read-only methods.
    t.register_method("str", "as_bytes", str_as_bytes);
    t.register_method("str", "into_bytes", str_as_bytes);
    t.register_method("str", "bytes", str_as_bytes);
    t.register_method("str", "chars", str_chars);
    t.register_method("str", "to_owned", str_to_owned);
    t.register_method("str", "to_string", str_to_owned);
    t.register_method("str", "into", str_to_owned);
    t.register_method("str", "as_str", str_to_owned);
    t.register_method("str", "as_ref", str_to_owned);
    t.register_method("str", "clone", str_to_owned);
    t.register_method("str", "trim", str_trim);
    t.register_method("str", "trim_start", str_trim_start);
    t.register_method("str", "trim_end", str_trim_end);
    t.register_method("str", "to_uppercase", str_to_uppercase);
    t.register_method("str", "to_ascii_uppercase", str_to_uppercase);
    t.register_method("str", "to_lowercase", str_to_lowercase);
    t.register_method("str", "to_ascii_lowercase", str_to_lowercase);
    t.register_method("str", "contains", str_contains);
    t.register_method("str", "starts_with", str_starts_with);
    t.register_method("str", "ends_with", str_ends_with);
    t.register_method("str", "strip_suffix", str_strip_suffix);
    t.register_method("str", "strip_prefix", str_strip_prefix);
    t.register_method("str", "eq", str_eq);
    t.register_method("str", "ne", str_ne);
    t.register_method("str", "replace", str_replace);
    t.register_method("str", "split", str_split);
    t.register_method("str", "split_whitespace", str_split_whitespace);
    t.register_method("str", "split_ascii_whitespace", str_split_ascii_whitespace);
    t.register_method("str", "lines", str_lines);
    t.register_method("str", "repeat", str_repeat);
    t.register_method("str", "parse", str_parse);
    t.register_method("str", "len", str_len);
    t.register_method("str", "is_empty", str_is_empty);
}
