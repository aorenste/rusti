use proc_macro2::Span;

use super::BuiltinTable;
use crate::interp::{InterpError, Result};
use crate::value::Value;

fn unwrap_char(v: &Value, span: Span, name: &str) -> Result<char> {
    match v {
        Value::Char(c) => Ok(*c),
        other => Err(InterpError::at(span, format!("{name}: not a char, got {other}"))),
    }
}

fn char_is_alphabetic(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Bool(unwrap_char(&receiver, span, "is_alphabetic")?.is_alphabetic()))
}

fn char_is_alphanumeric(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Bool(unwrap_char(&receiver, span, "is_alphanumeric")?.is_alphanumeric()))
}

fn char_is_ascii(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Bool(unwrap_char(&receiver, span, "is_ascii")?.is_ascii()))
}

fn char_is_ascii_digit(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Bool(unwrap_char(&receiver, span, "is_ascii_digit")?.is_ascii_digit()))
}

fn char_is_digit(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let radix = match args.first() {
        Some(Value::Int(n)) => *n as u32,
        _ => 10,
    };
    Ok(Value::Bool(unwrap_char(&receiver, span, "is_digit")?.is_digit(radix)))
}

fn char_is_numeric(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Bool(unwrap_char(&receiver, span, "is_numeric")?.is_numeric()))
}

fn char_is_whitespace(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Bool(unwrap_char(&receiver, span, "is_whitespace")?.is_whitespace()))
}

fn char_is_uppercase(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Bool(unwrap_char(&receiver, span, "is_uppercase")?.is_uppercase()))
}

fn char_is_lowercase(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Bool(unwrap_char(&receiver, span, "is_lowercase")?.is_lowercase()))
}

fn char_is_control(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Bool(unwrap_char(&receiver, span, "is_control")?.is_control()))
}

fn char_to_uppercase(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    let c = unwrap_char(&receiver, span, "to_uppercase")?;
    // Return a Vec of chars (which iterates).
    Ok(Value::Vec(c.to_uppercase().map(Value::Char).collect()))
}

fn char_to_lowercase(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    let c = unwrap_char(&receiver, span, "to_lowercase")?;
    Ok(Value::Vec(c.to_lowercase().map(Value::Char).collect()))
}

fn char_to_uppercase_one(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    let c = unwrap_char(&receiver, span, "to_ascii_uppercase")?;
    Ok(Value::Char(c.to_ascii_uppercase()))
}

fn char_to_lowercase_one(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    let c = unwrap_char(&receiver, span, "to_ascii_lowercase")?;
    Ok(Value::Char(c.to_ascii_lowercase()))
}

fn char_escape_unicode(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    let c = unwrap_char(&receiver, span, "escape_unicode")?;
    Ok(Value::Vec(c.escape_unicode().map(Value::Char).collect()))
}

fn char_escape_default(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    let c = unwrap_char(&receiver, span, "escape_default")?;
    Ok(Value::Vec(c.escape_default().map(Value::Char).collect()))
}

fn char_escape_debug(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    let c = unwrap_char(&receiver, span, "escape_debug")?;
    Ok(Value::Vec(c.escape_debug().map(Value::Char).collect()))
}

fn char_len_utf8(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Int(unwrap_char(&receiver, span, "len_utf8")?.len_utf8() as i64))
}

fn char_len_utf16(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Int(unwrap_char(&receiver, span, "len_utf16")?.len_utf16() as i64))
}

fn char_to_digit(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let c = unwrap_char(&receiver, span, "to_digit")?;
    let radix = match args.first() {
        Some(Value::Int(n)) => *n as u32,
        _ => 10,
    };
    Ok(match c.to_digit(radix) {
        Some(d) => Value::Enum {
            type_name: "Option".into(),
            variant: "Some".into(),
            payload: crate::value::EnumPayload::Tuple(vec![Value::Int(d as i64)]),
        },
        None => Value::Enum {
            type_name: "Option".into(),
            variant: "None".into(),
            payload: crate::value::EnumPayload::Unit,
        },
    })
}

pub(super) fn register(t: &mut BuiltinTable) {
    t.register_method("char", "is_alphabetic", char_is_alphabetic);
    t.register_method("char", "is_alphanumeric", char_is_alphanumeric);
    t.register_method("char", "is_ascii", char_is_ascii);
    t.register_method("char", "is_ascii_alphabetic", char_is_alphabetic);
    t.register_method("char", "is_ascii_alphanumeric", char_is_alphanumeric);
    t.register_method("char", "is_ascii_digit", char_is_ascii_digit);
    t.register_method("char", "is_digit", char_is_digit);
    t.register_method("char", "is_numeric", char_is_numeric);
    t.register_method("char", "is_whitespace", char_is_whitespace);
    t.register_method("char", "is_uppercase", char_is_uppercase);
    t.register_method("char", "is_lowercase", char_is_lowercase);
    t.register_method("char", "to_uppercase", char_to_uppercase);
    t.register_method("char", "to_lowercase", char_to_lowercase);
    t.register_method("char", "to_ascii_uppercase", char_to_uppercase_one);
    t.register_method("char", "to_ascii_lowercase", char_to_lowercase_one);
    t.register_method("char", "escape_unicode", char_escape_unicode);
    t.register_method("char", "escape_default", char_escape_default);
    t.register_method("char", "escape_debug", char_escape_debug);
    t.register_method("char", "len_utf8", char_len_utf8);
    t.register_method("char", "len_utf16", char_len_utf16);
    t.register_method("char", "to_digit", char_to_digit);
    t.register_method("char", "is_control", char_is_control);
}
