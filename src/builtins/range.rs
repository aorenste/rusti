use proc_macro2::Span;

use super::BuiltinTable;
use crate::interp::{InterpError, Result};
use crate::value::{EnumPayload, Value};

/// Helper to construct `Option::Some(v)`.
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

/// Extract `(start, end, inclusive)` from a Range with integer endpoints,
/// or return None for unbounded / non-integer ranges.
fn unwrap_int_range(v: &Value) -> Option<(i64, i64, bool)> {
    if let Value::Range { start, end, inclusive } = v
        && let (Some(Value::Int(s)), Some(Value::Int(e))) =
            (start.as_deref(), end.as_deref())
    {
        return Some((*s, *e, *inclusive));
    }
    None
}

/// `Range::next`: pops the lowest element and advances start. For
/// inclusive ranges, the final element bumps start past end and
/// transitions to an empty exclusive range. Returns `None` when empty.
fn range_next(receiver: &mut Value, _args: &[Value], span: Span) -> Result<Value> {
    let (s, e, inclusive) = match unwrap_int_range(receiver) {
        Some(t) => t,
        None => {
            return Err(InterpError::at(
                span,
                "next: range requires integer endpoints",
            ));
        }
    };
    let empty = if inclusive { s > e } else { s >= e };
    if empty {
        return Ok(none());
    }
    let yielded = s;
    if inclusive && s == e {
        // Sentinel-emptied inclusive range: leave start > end.
        if let Value::Range { start, end: _, inclusive: incl } = receiver {
            *start = Some(Box::new(Value::Int(s + 1)));
            *incl = inclusive;
        }
    } else if let Value::Range { start, .. } = receiver {
        *start = Some(Box::new(Value::Int(s + 1)));
    }
    Ok(some(Value::Int(yielded)))
}

fn range_next_back(receiver: &mut Value, _args: &[Value], span: Span) -> Result<Value> {
    let (s, e, inclusive) = match unwrap_int_range(receiver) {
        Some(t) => t,
        None => {
            return Err(InterpError::at(
                span,
                "next_back: range requires integer endpoints",
            ));
        }
    };
    let empty = if inclusive { s > e } else { s >= e };
    if empty {
        return Ok(none());
    }
    let yielded = if inclusive { e } else { e - 1 };
    if inclusive {
        if s == e {
            // Sentinel-emptied inclusive range.
            if let Value::Range { start, .. } = receiver {
                *start = Some(Box::new(Value::Int(s + 1)));
            }
        } else if let Value::Range { end, .. } = receiver {
            *end = Some(Box::new(Value::Int(e - 1)));
        }
    } else if let Value::Range { end, .. } = receiver {
        *end = Some(Box::new(Value::Int(e - 1)));
    }
    Ok(some(Value::Int(yielded)))
}

fn range_len_value(receiver: &Value, span: Span, name: &str) -> Result<usize> {
    let (s, e, inclusive) = match unwrap_int_range(receiver) {
        Some(t) => t,
        None => {
            return Err(InterpError::at(
                span,
                format!("{name}: range requires integer endpoints"),
            ));
        }
    };
    let len = if inclusive {
        if s > e {
            0
        } else {
            // `e - s + 1` as usize, saturating.
            ((e as i128) - (s as i128) + 1).max(0) as usize
        }
    } else if s >= e {
        0
    } else {
        ((e as i128) - (s as i128)).max(0) as usize
    };
    Ok(len)
}

fn range_len(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    let n = range_len_value(&receiver, span, "len")?;
    Ok(Value::Int(n as i64))
}

fn range_is_empty(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    let n = range_len_value(&receiver, span, "is_empty")?;
    Ok(Value::Bool(n == 0))
}

fn range_size_hint(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    let n = range_len_value(&receiver, span, "size_hint")?;
    Ok(Value::Tuple(vec![
        Value::Int(n as i64),
        some(Value::Int(n as i64)),
    ]))
}

/// `Range::into_iter` / `iter` / `iter_mut`: a Range is already its own
/// iterator (via `next` above), so just return it unchanged.
fn range_into_iter(receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    Ok(receiver)
}

pub(super) fn register(t: &mut BuiltinTable) {
    // Mutating methods — advance the range state. Both ranges and
    // inclusive ranges share these.
    t.register_mut_method("Range", "next", range_next);
    t.register_mut_method("Range", "next_back", range_next_back);
    // Read-only methods.
    t.register_method("Range", "len", range_len);
    t.register_method("Range", "is_empty", range_is_empty);
    t.register_method("Range", "size_hint", range_size_hint);
    t.register_method("Range", "into_iter", range_into_iter);
    t.register_method("Range", "iter", range_into_iter);
    t.register_method("Range", "iter_mut", range_into_iter);
}
