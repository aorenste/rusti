use std::collections::HashMap;
use std::rc::Rc;

use proc_macro2::Span;

use super::BuiltinTable;
use crate::interp::{InterpError, Result};
use crate::value::Value;

fn map_iter(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "iter takes no arguments".to_string()));
    }
    match receiver {
        Value::Map(m) => Ok(Value::Iter {
            items: std::rc::Rc::new(
                m.iter()
                    .map(|(k, v)| Value::Tuple(vec![k.clone(), v.clone()]))
                    .collect(),
            ),
            idx: 0,
        }),
        other => Err(InterpError::at(span, format!("iter: not a map, got {other}"))),
    }
}

fn map_keys(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "keys takes no arguments".to_string()));
    }
    match receiver {
        Value::Map(m) => Ok(Value::Vec(m.keys().cloned().collect())),
        other => Err(InterpError::at(span, format!("keys: not a map, got {other}"))),
    }
}

fn map_values(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "values takes no arguments".to_string()));
    }
    match receiver {
        Value::Map(m) => Ok(Value::Vec(m.values().cloned().collect())),
        other => Err(InterpError::at(span, format!("values: not a map, got {other}"))),
    }
}

fn map_new(args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, format!("HashMap::new: expected 0 arguments, got {}", args.len())));
    }
    Ok(Value::Map(Rc::new(HashMap::new())))
}

fn map_len(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "len takes no arguments".to_string()));
    }
    match receiver {
        Value::Map(m) => Ok(Value::Int(m.len() as i64)),
        other => Err(InterpError::at(span, format!("len: not a map, got {other}"))),
    }
}

fn map_is_empty(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "is_empty takes no arguments".to_string()));
    }
    match receiver {
        Value::Map(m) => Ok(Value::Bool(m.is_empty())),
        other => Err(InterpError::at(span, format!("is_empty: not a map, got {other}"))),
    }
}

fn map_get(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("get: expected 1 argument, got {}", args.len())));
    }
    let key = args[0].clone().unbox();
    match receiver {
        Value::Map(m) => Ok(match m.get(&key) {
            Some(v) => Value::Enum {
                type_name: "Option".into(),
                variant: "Some".into(),
                payload: crate::value::EnumPayload::Tuple(vec![v.clone()]),
            },
            None => Value::Enum {
                type_name: "Option".into(),
                variant: "None".into(),
                payload: crate::value::EnumPayload::Unit,
            },
        }),
        other => Err(InterpError::at(span, format!("get: not a map, got {other}"))),
    }
}

fn map_contains_key(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("contains_key: expected 1 argument, got {}", args.len())));
    }
    let key = args[0].clone().unbox();
    match receiver {
        Value::Map(m) => Ok(Value::Bool(m.contains_key(&key))),
        other => Err(InterpError::at(span, format!("contains_key: not a map, got {other}"))),
    }
}

fn map_insert(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 2 {
        return Err(InterpError::at(span, format!("insert: expected 2 arguments, got {}", args.len())));
    }
    let (key, value) = (args[0].clone().unbox(), args[1].clone());
    match receiver {
        Value::Map(m) => match Rc::make_mut(m).insert(key, value) {
            Some(old) => Ok(Value::Enum {
                type_name: "Option".into(),
                variant: "Some".into(),
                payload: crate::value::EnumPayload::Tuple(vec![old]),
            }),
            None => Ok(Value::Enum {
                type_name: "Option".into(),
                variant: "None".into(),
                payload: crate::value::EnumPayload::Unit,
            }),
        },
        other => Err(InterpError::at(span, format!("insert: not a map, got {other}"))),
    }
}

fn map_remove(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("remove: expected 1 argument, got {}", args.len())));
    }
    let key = args[0].clone().unbox();
    match receiver {
        Value::Map(m) => match Rc::make_mut(m).remove(&key) {
            Some(v) => Ok(Value::Enum {
                type_name: "Option".into(),
                variant: "Some".into(),
                payload: crate::value::EnumPayload::Tuple(vec![v]),
            }),
            None => Ok(Value::Enum {
                type_name: "Option".into(),
                variant: "None".into(),
                payload: crate::value::EnumPayload::Unit,
            }),
        },
        other => Err(InterpError::at(span, format!("remove: not a map, got {other}"))),
    }
}

fn map_clear(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "clear takes no arguments".to_string()));
    }
    match receiver {
        Value::Map(m) => {
            Rc::make_mut(m).clear();
            Ok(Value::Unit)
        }
        other => Err(InterpError::at(span, format!("clear: not a map, got {other}"))),
    }
}

pub(super) fn register(t: &mut BuiltinTable) {
    t.register("HashMap::new", map_new);
    t.register("std::collections::HashMap::new", map_new);
    t.register("BTreeMap::new", map_new);
    t.register("std::collections::BTreeMap::new", map_new);

    t.register_method("HashMap", "len", map_len);
    t.register_method("HashMap", "is_empty", map_is_empty);
    t.register_method("HashMap", "get", map_get);
    t.register_method("HashMap", "get_mut", map_get);
    t.register_method("HashMap", "contains_key", map_contains_key);
    t.register_method("HashMap", "iter", map_iter);
    t.register_method("HashMap", "into_iter", map_iter);
    t.register_method("HashMap", "keys", map_keys);
    t.register_method("HashMap", "values", map_values);
    t.register_mut_method("HashMap", "insert", map_insert);
    t.register_mut_method("HashMap", "remove", map_remove);
    t.register_mut_method("HashMap", "clear", map_clear);
}
