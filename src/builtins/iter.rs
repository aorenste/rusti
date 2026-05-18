use std::rc::Rc;

use proc_macro2::Span;

use super::BuiltinTable;
use crate::interp::{InterpError, Result};
use crate::value::{EnumPayload, Value};

fn some(v: Value) -> Value {
    Value::Enum {
        type_name: "Option".into(),
        variant: "Some".into(),
        payload: EnumPayload::Tuple(vec![v]),
    }
}

fn none() -> Value {
    Value::Enum {
        type_name: "Option".into(),
        variant: "None".into(),
        payload: EnumPayload::Unit,
    }
}

fn iter_next(receiver: &mut Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Iter { items, idx } => {
            if *idx < items.len() {
                let v = items[*idx].clone();
                *idx += 1;
                Ok(some(v))
            } else {
                Ok(none())
            }
        }
        Value::SetIter { items, idx } => {
            // O(idx) per call via `.nth()` — fine when callers only
            // pluck the first one or two elements (which is the common
            // pattern: `set.iter().next()`). Full traversal is O(N^2);
            // callers that materialise (`collect`, `for` loops) take
            // the explicit Vec snapshot path instead.
            if let Some(v) = items.iter().nth(*idx) {
                let v = v.clone();
                *idx += 1;
                Ok(some(v))
            } else {
                Ok(none())
            }
        }
        other => Err(InterpError::at(span, format!("Iter::next: {other}"))),
    }
}

fn iter_next_back(receiver: &mut Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Iter { items, idx } => {
            let len = items.len();
            if *idx < len {
                let v = items[len - 1].clone();
                // Logically shrink the back. Cheap: build a sub-Rc
                // pointing at the same Vec by stealing into a new one
                // — but for simplicity, just make a smaller snapshot.
                let mut new = (**items).clone();
                new.pop();
                *items = Rc::new(new);
                Ok(some(v))
            } else {
                Ok(none())
            }
        }
        Value::SetIter { .. } => {
            // Materialise into a Vec so the back-cursor logic can run.
            let materialised = iter_materialize(receiver.clone());
            *receiver = materialised;
            iter_next_back(receiver, _args, span)
        }
        other => Err(InterpError::at(span, format!("Iter::next_back: {other}"))),
    }
}

fn iter_len(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Iter { items, idx } => Ok(Value::Int((items.len() - idx) as i64)),
        Value::SetIter { items, idx } => Ok(Value::Int((items.len() - idx) as i64)),
        other => Err(InterpError::at(span, format!("Iter::len: {other}"))),
    }
}

fn iter_count(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    iter_len(receiver, &[], span)
}

fn iter_collect(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Iter { items, idx } => Ok(Value::Vec(items[idx..].to_vec())),
        Value::SetIter { items, idx } => {
            Ok(Value::Vec(items.iter().skip(idx).cloned().collect()))
        }
        other => Err(InterpError::at(span, format!("Iter::collect: {other}"))),
    }
}

fn iter_size_hint(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    let remaining = match &receiver {
        Value::Iter { items, idx } => items.len() - idx,
        Value::SetIter { items, idx } => items.len() - idx,
        other => return Err(InterpError::at(span, format!("Iter::size_hint: {other}"))),
    };
    Ok(Value::Tuple(vec![
        Value::Int(remaining as i64),
        Value::Enum {
            type_name: "Option".into(),
            variant: "Some".into(),
            payload: EnumPayload::Tuple(vec![Value::Int(remaining as i64)]),
        },
    ]))
}

fn iter_clone(receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    Ok(receiver)
}

/// Drain an Iter into a Vec so legacy iterator-method dispatch (which
/// expects `Value::Vec`) can handle the rest. Used by `eval_iterator_method`
/// when it sees a non-snapshot-friendly call on `Value::Iter` or
/// `Value::SetIter`.
pub fn iter_materialize(v: Value) -> Value {
    match v {
        Value::Iter { items, idx } => Value::Vec(items[idx..].to_vec()),
        Value::SetIter { items, idx } => {
            Value::Vec(items.iter().skip(idx).cloned().collect())
        }
        other => other,
    }
}

pub(super) fn register(t: &mut BuiltinTable) {
    t.register_mut_method("Iter", "next", iter_next);
    t.register_mut_method("Iter", "next_back", iter_next_back);
    t.register_method("Iter", "len", iter_len);
    t.register_method("Iter", "count", iter_count);
    t.register_method("Iter", "collect", iter_collect);
    t.register_method("Iter", "size_hint", iter_size_hint);
    t.register_method("Iter", "clone", iter_clone);
    t.register_method("Iter", "into_iter", iter_clone);
    t.register_method("Iter", "iter", iter_clone);

    // SetIter shares the same Iter method surface — the implementations
    // above branch on the concrete variant.
    t.register_mut_method("SetIter", "next", iter_next);
    t.register_mut_method("SetIter", "next_back", iter_next_back);
    t.register_method("SetIter", "len", iter_len);
    t.register_method("SetIter", "count", iter_count);
    t.register_method("SetIter", "collect", iter_collect);
    t.register_method("SetIter", "size_hint", iter_size_hint);
    t.register_method("SetIter", "clone", iter_clone);
    t.register_method("SetIter", "into_iter", iter_clone);
    t.register_method("SetIter", "iter", iter_clone);
}
