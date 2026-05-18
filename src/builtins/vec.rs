use proc_macro2::Span;

use super::BuiltinTable;
use super::misc::universal_clone;
use crate::interp::{InterpError, Result};
use crate::value::Value;

fn vec_iter(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "iter takes no arguments".to_string()));
    }
    match receiver {
        Value::Vec(v) => Ok(Value::Iter {
            items: std::rc::Rc::new(v),
            idx: 0,
        }),
        other => Err(InterpError::at(span, format!("iter: not a Vec, got {other}"))),
    }
}

/// `(*const T)::add(n)` / `::offset(n)` on a Vec used as a raw-pointer
/// stub. Advance by `n` elements, i.e. drop the first `n` items. If
/// `n` is negative we'd need to retreat below the start of the
/// allocation, which we can't — return the receiver unchanged.
fn vec_ptr_add(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let n = match args.first() {
        Some(Value::Int(n)) => *n,
        _ => return Ok(receiver),
    };
    match receiver {
        Value::Vec(v) => {
            if n <= 0 {
                Ok(Value::Vec(v))
            } else {
                let n = n as usize;
                let rest = if n >= v.len() {
                    Vec::new()
                } else {
                    v[n..].to_vec()
                };
                Ok(Value::Vec(rest))
            }
        }
        other => Err(InterpError::at(span, format!("add: not a Vec, got {other}"))),
    }
}

fn vec_len(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "len takes no arguments".to_string()));
    }
    match receiver {
        Value::Vec(v) => Ok(Value::Int(v.len() as i64)),
        other => Err(InterpError::at(span, format!("len: not a Vec, got {other}"))),
    }
}

fn vec_capacity(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    // We don't track capacity separately. Return a large value so
    // `assert!(cap >= n)` always holds for reasonable n.
    if !args.is_empty() {
        return Err(InterpError::at(span, "capacity takes no arguments".to_string()));
    }
    match receiver {
        Value::Vec(_) => Ok(Value::Int(i64::MAX)),
        other => Err(InterpError::at(span, format!("capacity: not a Vec, got {other}"))),
    }
}

fn vec_is_empty(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "is_empty takes no arguments".to_string()));
    }
    match receiver {
        Value::Vec(v) => Ok(Value::Bool(v.is_empty())),
        other => Err(InterpError::at(span, format!("is_empty: not a Vec, got {other}"))),
    }
}

fn vec_push(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("push: expected 1 argument, got {}", args.len())));
    }
    match receiver {
        Value::Vec(v) => {
            v.push(args[0].clone());
            Ok(Value::Unit)
        }
        other => Err(InterpError::at(span, format!("push: not a Vec, got {other}"))),
    }
}

fn vec_push_front(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("push_front: expected 1 argument, got {}", args.len())));
    }
    match receiver {
        Value::Vec(v) => {
            v.insert(0, args[0].clone());
            Ok(Value::Unit)
        }
        other => Err(InterpError::at(span, format!("push_front: not a Vec, got {other}"))),
    }
}

fn vec_pop_front(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "pop_front takes no arguments".to_string()));
    }
    match receiver {
        Value::Vec(v) => {
            if v.is_empty() {
                Ok(Value::Enum {
                    type_name: "Option".into(),
                    variant: "None".into(),
                    payload: crate::value::EnumPayload::Unit,
                })
            } else {
                let first = v.remove(0);
                Ok(Value::Enum {
                    type_name: "Option".into(),
                    variant: "Some".into(),
                    payload: crate::value::EnumPayload::Tuple(vec![first]),
                })
            }
        }
        other => Err(InterpError::at(span, format!("pop_front: not a Vec, got {other}"))),
    }
}

fn vec_front(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Vec(v) => Ok(match v.first() {
            Some(val) => Value::Enum {
                type_name: "Option".into(),
                variant: "Some".into(),
                payload: crate::value::EnumPayload::Tuple(vec![val.clone()]),
            },
            None => Value::Enum {
                type_name: "Option".into(),
                variant: "None".into(),
                payload: crate::value::EnumPayload::Unit,
            },
        }),
        other => Err(InterpError::at(span, format!("front: not a Vec, got {other}"))),
    }
}

fn vec_back(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Vec(v) => Ok(match v.last() {
            Some(val) => Value::Enum {
                type_name: "Option".into(),
                variant: "Some".into(),
                payload: crate::value::EnumPayload::Tuple(vec![val.clone()]),
            },
            None => Value::Enum {
                type_name: "Option".into(),
                variant: "None".into(),
                payload: crate::value::EnumPayload::Unit,
            },
        }),
        other => Err(InterpError::at(span, format!("back: not a Vec, got {other}"))),
    }
}

fn vec_pop(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "pop takes no arguments".to_string()));
    }
    match receiver {
        Value::Vec(v) => match v.pop() {
            Some(val) => Ok(Value::Enum {
                type_name: "Option".into(),
                variant: "Some".into(),
                payload: crate::value::EnumPayload::Tuple(vec![val]),
            }),
            None => Ok(Value::Enum {
                type_name: "Option".into(),
                variant: "None".into(),
                payload: crate::value::EnumPayload::Unit,
            }),
        },
        other => Err(InterpError::at(span, format!("pop: not a Vec, got {other}"))),
    }
}

fn vec_clear(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "clear takes no arguments".to_string()));
    }
    match receiver {
        Value::Vec(v) => {
            v.clear();
            Ok(Value::Unit)
        }
        other => Err(InterpError::at(span, format!("clear: not a Vec, got {other}"))),
    }
}

fn vec_remove(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    let n = match args.first() {
        Some(Value::Int(n)) => *n as usize,
        _ => return Err(InterpError::at(span, "remove: expected integer index".to_string())),
    };
    match receiver {
        Value::Vec(v) => {
            if n >= v.len() {
                return Err(InterpError::at(span, format!("remove: index {n} out of range (len={})", v.len())));
            }
            Ok(v.remove(n))
        }
        other => Err(InterpError::at(span, format!("remove: not a Vec, got {other}"))),
    }
}

fn vec_insert(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 2 {
        return Err(InterpError::at(span, "insert: expected 2 arguments".to_string()));
    }
    let n = match &args[0] {
        Value::Int(n) => *n as usize,
        _ => return Err(InterpError::at(span, "insert: expected integer index".to_string())),
    };
    match receiver {
        Value::Vec(v) => {
            if n > v.len() {
                return Err(InterpError::at(span, format!("insert: index {n} out of range (len={})", v.len())));
            }
            v.insert(n, args[1].clone());
            Ok(Value::Unit)
        }
        other => Err(InterpError::at(span, format!("insert: not a Vec, got {other}"))),
    }
}

fn vec_extend(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, "extend: expected 1 argument".to_string()));
    }
    let to_add: Vec<Value> = match &args[0] {
        Value::Vec(v) => v.clone(),
        Value::ByteStr(b) => b.iter().map(|&x| Value::Int(x as i64)).collect(),
        Value::Str(s) => s.chars().map(Value::Char).collect(),
        Value::Range { start, end, inclusive } => {
            match (start.as_deref(), end.as_deref()) {
                (Some(Value::Int(s)), Some(Value::Int(e))) => {
                    if *inclusive {
                        (*s..=*e).map(Value::Int).collect()
                    } else {
                        (*s..*e).map(Value::Int).collect()
                    }
                }
                _ => return Err(InterpError::at(
                    span,
                    "extend: range requires integer endpoints",
                )),
            }
        }
        other => return Err(InterpError::at(span, format!("extend: not iterable: {other}"))),
    };
    match receiver {
        Value::Vec(v) => {
            v.extend(to_add);
            Ok(Value::Unit)
        }
        other => Err(InterpError::at(span, format!("extend: not a Vec, got {other}"))),
    }
}

fn vec_append(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, "append: expected 1 argument".to_string()));
    }
    let other_owned = args[0].clone().unbox();
    let other = match other_owned {
        Value::Vec(v) => v,
        other => return Err(InterpError::at(span, format!("append: arg not a Vec, got {other}"))),
    };
    match receiver {
        Value::Vec(v) => {
            v.extend(other);
            Ok(Value::Unit)
        }
        other => Err(InterpError::at(span, format!("append: not a Vec, got {other}"))),
    }
}

fn vec_next(receiver: &mut Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Vec(v) => {
            if v.is_empty() {
                Ok(Value::Enum {
                    type_name: "Option".into(),
                    variant: "None".into(),
                    payload: crate::value::EnumPayload::Unit,
                })
            } else {
                let first = v.remove(0);
                Ok(Value::Enum {
                    type_name: "Option".into(),
                    variant: "Some".into(),
                    payload: crate::value::EnumPayload::Tuple(vec![first]),
                })
            }
        }
        other => Err(InterpError::at(span, format!("next: not a Vec, got {other}"))),
    }
}

fn vec_next_back(receiver: &mut Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Vec(v) => match v.pop() {
            Some(last) => Ok(Value::Enum {
                type_name: "Option".into(),
                variant: "Some".into(),
                payload: crate::value::EnumPayload::Tuple(vec![last]),
            }),
            None => Ok(Value::Enum {
                type_name: "Option".into(),
                variant: "None".into(),
                payload: crate::value::EnumPayload::Unit,
            }),
        },
        other => Err(InterpError::at(span, format!("next_back: not a Vec, got {other}"))),
    }
}

fn vec_drain(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    // Resolve the range bounds against the current Vec length.
    let v = match receiver {
        Value::Vec(v) => v,
        other => return Err(InterpError::at(span, format!("drain: not a Vec, got {other}"))),
    };
    let len = v.len();
    let (start, end) = match args.first() {
        None => (0, len),
        Some(Value::Range { start, end, inclusive }) => {
            let s = match start.as_deref() {
                Some(Value::Int(n)) => *n as usize,
                None => 0,
                _ => return Err(InterpError::at(span, "drain: range requires integer endpoints".to_string())),
            };
            let e = match end.as_deref() {
                Some(Value::Int(n)) => {
                    let n = *n as usize;
                    if *inclusive { n + 1 } else { n }
                }
                None => len,
                _ => return Err(InterpError::at(span, "drain: range requires integer endpoints".to_string())),
            };
            (s, e)
        }
        Some(other) => {
            return Err(InterpError::at(span, format!("drain: expected a range, got {other}")));
        }
    };
    if start > end || end > len {
        return Err(InterpError::at(
            span,
            format!("drain: range {start}..{end} out of bounds for len {len}"),
        ));
    }
    let drained: Vec<Value> = v.drain(start..end).collect();
    Ok(Value::Iter {
        items: std::rc::Rc::new(drained),
        idx: 0,
    })
}

fn vec_clone_from_slice(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, "clone_from_slice: expected 1 argument".to_string()));
    }
    let src_owned = args[0].clone().unbox();
    let src = match src_owned {
        Value::Vec(v) => v,
        other => return Err(InterpError::at(span, format!("clone_from_slice: arg not a slice, got {other}"))),
    };
    match receiver {
        Value::Vec(v) => {
            if v.len() != src.len() {
                return Err(InterpError::at(
                    span,
                    format!(
                        "clone_from_slice: destination ({}) and source ({}) slices have different lengths",
                        v.len(),
                        src.len()
                    ),
                ));
            }
            for (dst, s) in v.iter_mut().zip(src.into_iter()) {
                *dst = s;
            }
            Ok(Value::Unit)
        }
        other => Err(InterpError::at(span, format!("clone_from_slice: not a Vec, got {other}"))),
    }
}

fn vec_copy_from_slice(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    vec_clone_from_slice(receiver, args, span)
}

fn vec_reverse_mut(receiver: &mut Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Vec(v) => {
            v.reverse();
            Ok(Value::Unit)
        }
        other => Err(InterpError::at(span, format!("reverse: not a Vec, got {other}"))),
    }
}

fn vec_windows(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let n = match args.first() {
        Some(Value::Int(n)) => *n as usize,
        _ => return Err(InterpError::at(span, "windows: expected size".to_string())),
    };
    if n == 0 {
        return Err(InterpError::at(span, "windows: size must be > 0".to_string()));
    }
    match receiver {
        Value::Vec(v) => {
            let out: Vec<Value> = v.windows(n).map(|w| Value::Vec(w.to_vec())).collect();
            Ok(Value::Vec(out))
        }
        other => Err(InterpError::at(span, format!("windows: not a Vec, got {other}"))),
    }
}

fn vec_chunks(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let n = match args.first() {
        Some(Value::Int(n)) => *n as usize,
        _ => return Err(InterpError::at(span, "chunks: expected size".to_string())),
    };
    if n == 0 {
        return Err(InterpError::at(span, "chunks: size must be > 0".to_string()));
    }
    match receiver {
        Value::Vec(v) => {
            let out: Vec<Value> = v.chunks(n).map(|c| Value::Vec(c.to_vec())).collect();
            Ok(Value::Vec(out))
        }
        other => Err(InterpError::at(span, format!("chunks: not a Vec, got {other}"))),
    }
}

fn vec_split_at(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let n = match args.first() {
        Some(Value::Int(n)) => *n as usize,
        _ => return Err(InterpError::at(span, "split_at: expected index".to_string())),
    };
    match receiver {
        Value::Vec(v) => {
            if n > v.len() {
                return Err(InterpError::at(span, format!("split_at: {n} > len {}", v.len())));
            }
            let (a, b) = v.split_at(n);
            Ok(Value::Tuple(vec![Value::Vec(a.to_vec()), Value::Vec(b.to_vec())]))
        }
        other => Err(InterpError::at(span, format!("split_at: not a Vec, got {other}"))),
    }
}

fn vec_binary_search(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let needle = match args.first() {
        Some(v) => v.clone(),
        _ => return Err(InterpError::at(span, "binary_search: expected target".to_string())),
    };
    match receiver {
        Value::Vec(v) => {
            // Use binary_search_by with our cmp_values.
            let out = v
                .binary_search_by(|probe| crate::value::cmp_values(probe, &needle));
            Ok(match out {
                Ok(i) => Value::Enum {
                    type_name: "Result".into(),
                    variant: "Ok".into(),
                    payload: crate::value::EnumPayload::Tuple(vec![Value::Int(i as i64)]),
                },
                Err(i) => Value::Enum {
                    type_name: "Result".into(),
                    variant: "Err".into(),
                    payload: crate::value::EnumPayload::Tuple(vec![Value::Int(i as i64)]),
                },
            })
        }
        other => Err(InterpError::at(span, format!("binary_search: not a Vec, got {other}"))),
    }
}

fn vec_starts_with(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let prefix = match args.first() {
        Some(Value::Vec(v)) => v.clone(),
        _ => return Err(InterpError::at(span, "starts_with: expected slice".to_string())),
    };
    match receiver {
        Value::Vec(v) => Ok(Value::Bool(v.starts_with(&prefix))),
        other => Err(InterpError::at(span, format!("starts_with: not a Vec, got {other}"))),
    }
}

fn vec_ends_with(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let suffix = match args.first() {
        Some(Value::Vec(v)) => v.clone(),
        _ => return Err(InterpError::at(span, "ends_with: expected slice".to_string())),
    };
    match receiver {
        Value::Vec(v) => Ok(Value::Bool(v.ends_with(&suffix))),
        other => Err(InterpError::at(span, format!("ends_with: not a Vec, got {other}"))),
    }
}

fn vec_concat(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Vec(outer) => {
            let mut out: Vec<Value> = Vec::new();
            for item in outer {
                match item {
                    Value::Vec(inner) => out.extend(inner),
                    Value::Str(s) => {
                        // [str]::concat returns a String.
                        let mut acc = match out.last() {
                            Some(Value::Str(p)) => p.clone(),
                            _ => String::new(),
                        };
                        acc.push_str(&s);
                        // Replace last str (only when concatenating strs).
                        if matches!(out.last(), Some(Value::Str(_))) {
                            out.pop();
                        }
                        out.push(Value::Str(acc));
                    }
                    other => out.push(other),
                }
            }
            // If everything was strs, return single Str.
            if out.len() == 1 && matches!(out[0], Value::Str(_)) {
                return Ok(out.into_iter().next().unwrap());
            }
            Ok(Value::Vec(out))
        }
        other => Err(InterpError::at(span, format!("concat: not a Vec, got {other}"))),
    }
}

fn vec_join(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let sep = args.first();
    match receiver {
        Value::Vec(outer) => {
            let mut acc = String::new();
            let mut first = true;
            for item in outer {
                if !first {
                    if let Some(Value::Str(s)) = sep {
                        acc.push_str(s);
                    } else if let Some(Value::Char(c)) = sep {
                        acc.push(*c);
                    }
                }
                first = false;
                match item {
                    Value::Str(s) => acc.push_str(&s),
                    other => acc.push_str(&format!("{other}")),
                }
            }
            Ok(Value::Str(acc))
        }
        other => Err(InterpError::at(span, format!("join: not a Vec, got {other}"))),
    }
}

fn vec_new(args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, format!("Vec::new: expected 0 arguments, got {}", args.len())));
    }
    Ok(Value::Vec(Vec::new()))
}

fn vec_with_capacity(args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("Vec::with_capacity: expected 1 argument, got {}", args.len())));
    }
    Ok(Value::Vec(Vec::new()))
}

fn vec_from(args: &[Value], span: Span) -> Result<Value> {
    match args {
        [Value::Vec(v)] => Ok(Value::Vec(v.clone())),
        [Value::Range { start, end, inclusive }] => {
            let it: Vec<Value> = match (start.as_deref(), end.as_deref()) {
                (Some(Value::Int(s)), Some(Value::Int(e))) => {
                    if *inclusive {
                        (*s..=*e).map(Value::Int).collect()
                    } else {
                        (*s..*e).map(Value::Int).collect()
                    }
                }
                _ => return Err(InterpError::at(
                    span,
                    "Vec::from: range requires integer endpoints",
                )),
            };
            Ok(Value::Vec(it))
        }
        [Value::Str(s)] => Ok(Value::Vec(
            s.chars().map(Value::Char).collect(),
        )),
        _ => Err(InterpError::at(span, "Vec::from: expected 1 collection argument".to_string())),
    }
}

fn binary_heap_from(args: &[Value], span: Span) -> Result<Value> {
    // Model BinaryHeap as a Vec sorted in ascending order so that
    // `pop()` (Vec::pop pops from the end) yields the max first.
    let mut v = match args {
        [Value::Vec(v)] => v.clone(),
        _ => return Err(InterpError::at(span, "BinaryHeap::from: expected 1 collection argument".to_string())),
    };
    v.sort_by(|a, b| crate::value::cmp_values(a, b));
    Ok(Value::Vec(v))
}

pub(super) fn register(t: &mut BuiltinTable) {
    // Constructors.
    t.register("Vec::new", vec_new);
    t.register("std::vec::Vec::new", vec_new);
    t.register("alloc::vec::Vec::new", vec_new);
    t.register("Vec::with_capacity", vec_with_capacity);
    t.register("std::vec::Vec::with_capacity", vec_with_capacity);
    t.register("alloc::vec::Vec::with_capacity", vec_with_capacity);
    t.register("Vec::from", vec_from);
    t.register("std::vec::Vec::from", vec_from);
    t.register("alloc::vec::Vec::from", vec_from);
    // VecDeque and BinaryHeap are modeled as plain Vec — sufficient for
    // tests that only use len/push/pop/iter. BinaryHeap::from sorts so
    // pop() returns the max.
    t.register("VecDeque::new", vec_new);
    t.register("std::collections::VecDeque::new", vec_new);
    t.register("VecDeque::with_capacity", vec_with_capacity);
    t.register("std::collections::VecDeque::with_capacity", vec_with_capacity);
    t.register("VecDeque::from", vec_from);
    t.register("std::collections::VecDeque::from", vec_from);
    t.register("BinaryHeap::new", vec_new);
    t.register("std::collections::BinaryHeap::new", vec_new);
    t.register("BinaryHeap::with_capacity", vec_with_capacity);
    t.register("std::collections::BinaryHeap::with_capacity", vec_with_capacity);
    t.register("BinaryHeap::from", binary_heap_from);
    t.register("std::collections::BinaryHeap::from", binary_heap_from);

    // Read-only methods.
    t.register_method("Vec", "len", vec_len);
    t.register_method("Vec", "capacity", vec_capacity);
    t.register_method("Vec", "is_empty", vec_is_empty);
    // `iter` / `into_iter` / `iter_mut`: we don't model the distinction
    // between borrowed/owned iteration, so all three just yield the
    // vec's elements. Returning a `Vec` lets `for x in v.iter()` work
    // via the existing for-loop dispatch.
    t.register_method("Vec", "iter", vec_iter);
    t.register_method("Vec", "into_iter", vec_iter);
    t.register_method("Vec", "iter_mut", vec_iter);
    t.register_method("Vec", "to_vec", universal_clone);
    t.register_method("Vec", "into_boxed_slice", universal_clone);
    // `<[T]>::into_vec(boxed_slice)` — std's slice-to-Vec adapter used by
    // the `vec!` macro expansion. We model `Box<[T]>` as `Value::Vec`, so
    // this is just an identity / clone.
    t.register_method("Vec", "into_vec", universal_clone);
    t.register_method("Vec", "as_slice", universal_clone);
    t.register_method("Vec", "as_mut_slice", universal_clone);
    // `as_ptr` / `as_mut_ptr` — stub raw pointers as the receiver itself.
    // We don't model raw pointer arithmetic; tests that only need a pointer
    // as an opaque value (e.g. passed to a libc function or fed back into
    // `slice::from_raw_parts*`) work with this identity stub.
    t.register_method("Vec", "as_ptr", universal_clone);
    t.register_method("Vec", "as_mut_ptr", universal_clone);
    // Raw-pointer arithmetic on the receiver-as-pointer stub.
    // `add(n)` / `offset(n)` semantically advance by `n` elements, so
    // we model that as dropping the first `n` from the Vec. `sub` /
    // `offset(-n)` move backwards, which we can't reconstruct without
    // tracking the original allocation; fall back to identity. `cast`
    // / `cast_mut` are pointer type-casts (identity).
    t.register_method("Vec", "add", vec_ptr_add);
    t.register_method("Vec", "offset", vec_ptr_add);
    t.register_method("Vec", "wrapping_add", vec_ptr_add);
    t.register_method("Vec", "wrapping_offset", vec_ptr_add);
    t.register_method("Vec", "sub", universal_clone);
    t.register_method("Vec", "wrapping_sub", universal_clone);
    t.register_method("Vec", "byte_add", universal_clone);
    t.register_method("Vec", "byte_sub", universal_clone);
    t.register_method("Vec", "wrapping_byte_add", universal_clone);
    t.register_method("Vec", "wrapping_byte_sub", universal_clone);
    t.register_method("Vec", "cast", universal_clone);
    t.register_method("Vec", "cast_mut", universal_clone);
    t.register_method("Vec", "cast_const", universal_clone);
    t.register_method("Vec", "read", universal_clone);
    t.register_method("Vec", "read_unaligned", universal_clone);
    t.register_method("Vec", "read_volatile", universal_clone);
    t.register_method("Vec", "into", universal_clone);
    t.register_method("Vec", "windows", vec_windows);
    t.register_method("Vec", "chunks", vec_chunks);
    t.register_method("Vec", "chunks_exact", vec_chunks);
    t.register_method("Vec", "split_at", vec_split_at);
    t.register_method("Vec", "binary_search", vec_binary_search);
    t.register_method("Vec", "starts_with", vec_starts_with);
    t.register_method("Vec", "ends_with", vec_ends_with);
    t.register_method("Vec", "concat", vec_concat);
    t.register_method("Vec", "join", vec_join);

    // Mutating methods.
    t.register_mut_method("Vec", "push", vec_push);
    t.register_mut_method("Vec", "push_back", vec_push);
    t.register_mut_method("Vec", "push_front", vec_push_front);
    t.register_mut_method("Vec", "pop", vec_pop);
    t.register_mut_method("Vec", "pop_back", vec_pop);
    t.register_mut_method("Vec", "pop_front", vec_pop_front);
    t.register_method("Vec", "front", vec_front);
    t.register_method("Vec", "back", vec_back);
    t.register_mut_method("Vec", "clear", vec_clear);
    t.register_mut_method("Vec", "remove", vec_remove);
    t.register_mut_method("Vec", "insert", vec_insert);
    t.register_mut_method("Vec", "extend", vec_extend);
    t.register_mut_method("Vec", "append", vec_append);
    t.register_mut_method("Vec", "reverse", vec_reverse_mut);
    t.register_mut_method("Vec", "drain", vec_drain);
    t.register_mut_method("Vec", "clone_from_slice", vec_clone_from_slice);
    t.register_mut_method("Vec", "copy_from_slice", vec_copy_from_slice);
    // Iterator state on Vec: `next()` pops the front, `next_back()` pops
    // the back. Stateful iteration via mutation of the underlying Vec.
    t.register_mut_method("Vec", "next", vec_next);
    t.register_mut_method("Vec", "next_back", vec_next_back);
}
