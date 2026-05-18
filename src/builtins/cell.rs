use std::cell::RefCell;
use std::rc::Rc;

use proc_macro2::Span;

use super::BuiltinTable;
use crate::interp::{InterpError, Result};
use crate::value::Value;

pub(super) fn cell_new(args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("Cell::new: expected 1 argument, got {}", args.len())));
    }
    Ok(Value::Cell(Rc::new(RefCell::new(args[0].clone()))))
}

fn cell_get(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "Cell::get takes no arguments".to_string()));
    }
    match receiver {
        Value::Cell(rc) => Ok(rc.borrow().clone()),
        other => Err(InterpError::at(span, format!("not a Cell: {other}"))),
    }
}

/// `borrow` / `borrow_mut` / lock-family methods: return a `Value::Ref`
/// that shares storage with the cell, so `*x.borrow_mut() = v` writes
/// through to the cell rather than to a temporary clone.
fn cell_borrow_ref(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "Cell::borrow takes no arguments".to_string()));
    }
    match receiver {
        Value::Cell(rc) => Ok(Value::Ref(rc)),
        other => Err(InterpError::at(span, format!("not a Cell: {other}"))),
    }
}

fn cell_lock_ref_ok(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    let inner = cell_borrow_ref(receiver, &[], span)?;
    Ok(Value::Enum {
        type_name: "Result".into(),
        variant: "Ok".into(),
        payload: crate::value::EnumPayload::Tuple(vec![inner]),
    })
}

fn cell_clone(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "Cell::clone takes no arguments".to_string()));
    }
    match receiver {
        // Cell.clone() in real Rust clones the *value* into a new Cell;
        // we follow that (rather than just bumping the Rc).
        Value::Cell(rc) => Ok(Value::Cell(Rc::new(RefCell::new(rc.borrow().clone())))),
        other => Err(InterpError::at(span, format!("not a Cell: {other}"))),
    }
}

fn cell_set(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("Cell::set: expected 1 argument, got {}", args.len())));
    }
    match receiver {
        Value::Cell(rc) => {
            *rc.borrow_mut() = args[0].clone();
            Ok(Value::Unit)
        }
        other => Err(InterpError::at(span, format!("not a Cell: {other}"))),
    }
}

fn atomic_load(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    cell_get(receiver, &[], span)
}

fn atomic_store(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.is_empty() {
        return Err(InterpError::at(span, "store: expected 1+ arguments".to_string()));
    }
    match receiver {
        Value::Cell(rc) => {
            *rc.borrow_mut() = args[0].clone();
            Ok(Value::Unit)
        }
        other => Err(InterpError::at(span, format!("store: not a Cell, got {other}"))),
    }
}

fn atomic_swap(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.is_empty() {
        return Err(InterpError::at(span, "swap: expected 1+ arguments".to_string()));
    }
    match receiver {
        Value::Cell(rc) => {
            let old = std::mem::replace(&mut *rc.borrow_mut(), args[0].clone());
            Ok(old)
        }
        other => Err(InterpError::at(span, format!("swap: not a Cell, got {other}"))),
    }
}

fn atomic_fetch_op(
    receiver: Value,
    args: &[Value],
    span: Span,
    name: &str,
    op: fn(i64, i64) -> i64,
) -> Result<Value> {
    if args.is_empty() {
        return Err(InterpError::at(span, format!("{name}: expected 1+ arguments")));
    }
    let v = match &args[0] {
        Value::Int(n) => *n,
        other => return Err(InterpError::at(span, format!("{name}: expected int, got {other}"))),
    };
    match receiver {
        Value::Cell(rc) => {
            let mut b = rc.borrow_mut();
            let old = match &*b {
                Value::Int(n) => *n,
                Value::Bool(b) => i64::from(*b),
                _ => 0,
            };
            *b = Value::Int(op(old, v));
            Ok(Value::Int(old))
        }
        other => Err(InterpError::at(span, format!("{name}: not a Cell, got {other}"))),
    }
}

fn atomic_fetch_add(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    atomic_fetch_op(receiver, args, span, "fetch_add", |a, b| a.wrapping_add(b))
}

fn atomic_fetch_sub(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    atomic_fetch_op(receiver, args, span, "fetch_sub", |a, b| a.wrapping_sub(b))
}

fn atomic_fetch_and(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    atomic_fetch_op(receiver, args, span, "fetch_and", |a, b| a & b)
}

fn atomic_fetch_or(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    atomic_fetch_op(receiver, args, span, "fetch_or", |a, b| a | b)
}

fn atomic_fetch_xor(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    atomic_fetch_op(receiver, args, span, "fetch_xor", |a, b| a ^ b)
}

fn atomic_compare_exchange(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() < 2 {
        return Err(InterpError::at(span, "compare_exchange: expected 2+ args".to_string()));
    }
    let current = args[0].clone();
    let new = args[1].clone();
    match receiver {
        Value::Cell(rc) => {
            let mut b = rc.borrow_mut();
            if *b == current {
                let old = b.clone();
                *b = new;
                Ok(Value::Enum {
                    type_name: "Result".into(),
                    variant: "Ok".into(),
                    payload: crate::value::EnumPayload::Tuple(vec![old]),
                })
            } else {
                Ok(Value::Enum {
                    type_name: "Result".into(),
                    variant: "Err".into(),
                    payload: crate::value::EnumPayload::Tuple(vec![b.clone()]),
                })
            }
        }
        other => Err(InterpError::at(span, format!("compare_exchange: not a Cell, got {other}"))),
    }
}

fn atomic_compare_and_swap(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() < 2 {
        return Err(InterpError::at(span, "compare_and_swap: expected 2+ args".to_string()));
    }
    let current = args[0].clone();
    let new = args[1].clone();
    match receiver {
        Value::Cell(rc) => {
            let mut b = rc.borrow_mut();
            let old = b.clone();
            if *b == current {
                *b = new;
            }
            Ok(old)
        }
        other => Err(InterpError::at(span, format!("compare_and_swap: not a Cell, got {other}"))),
    }
}

fn cell_replace(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("Cell::replace: expected 1 argument, got {}", args.len())));
    }
    match receiver {
        Value::Cell(rc) => {
            let old = std::mem::replace(&mut *rc.borrow_mut(), args[0].clone());
            Ok(old)
        }
        other => Err(InterpError::at(span, format!("not a Cell: {other}"))),
    }
}

fn vec_as_slice_of_cells(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    // `Cell::from_mut(&mut [T]).as_slice_of_cells()` returns `&[Cell<T>]`.
    // Since `Cell::from_mut` is registered as identity we receive the
    // underlying `Value::Vec` here; wrap each element in a Cell so
    // `.set(...)` on an element flows back through the shared storage.
    match receiver {
        Value::Vec(v) => {
            let wrapped = v
                .into_iter()
                .map(|x| Value::Cell(Rc::new(RefCell::new(x))))
                .collect();
            Ok(Value::Vec(wrapped))
        }
        other => Err(InterpError::at(span, format!("as_slice_of_cells: not a Vec, got {other}"))),
    }
}

pub(super) fn register(t: &mut BuiltinTable) {
    // Constructors (Cell, RefCell, Mutex, RwLock, all atomics).
    t.register("Cell::new", cell_new);
    t.register("std::cell::Cell::new", cell_new);
    t.register("RefCell::new", cell_new);
    t.register("std::cell::RefCell::new", cell_new);
    t.register("UnsafeCell::new", cell_new);
    t.register("std::cell::UnsafeCell::new", cell_new);
    t.register("core::cell::UnsafeCell::new", cell_new);
    t.register("Mutex::new", cell_new);
    t.register("std::sync::Mutex::new", cell_new);
    t.register("RwLock::new", cell_new);
    t.register("std::sync::RwLock::new", cell_new);
    for name in &[
        "AtomicBool", "AtomicI8", "AtomicI16", "AtomicI32", "AtomicI64",
        "AtomicIsize", "AtomicU8", "AtomicU16", "AtomicU32", "AtomicU64",
        "AtomicUsize", "AtomicPtr",
    ] {
        t.register(format!("{name}::new"), cell_new);
        t.register(format!("std::sync::atomic::{name}::new"), cell_new);
        t.register(format!("atomic::{name}::new"), cell_new);
    }

    // `as_slice_of_cells` / `as_array_of_cells` are called on the result of
    // `Cell::from_mut(&mut [T])`. Since `Cell::from_mut` is registered as
    // identity, the receiver here is `Vec`, not `Cell`. Register against
    // the Vec type-name so dispatch reaches us.
    t.register_method("Vec", "as_slice_of_cells", vec_as_slice_of_cells);
    t.register_method("Vec", "as_array_of_cells", vec_as_slice_of_cells);

    t.register_method("Cell", "get", cell_get);
    t.register_method("Cell", "clone", cell_clone);
    t.register_method("Cell", "borrow", cell_borrow_ref);
    t.register_method("Cell", "borrow_mut", cell_borrow_ref);
    t.register_method("Cell", "into_inner", cell_get);
    t.register_method("Cell", "set", cell_set);
    t.register_method("Cell", "replace", cell_replace);
    // Mutex/RwLock locks return Result/Option wrappers in real Rust;
    // we wrap the cell in a `Value::Ref` so `*x.lock().unwrap() = v`
    // writes through to the cell.
    t.register_method("Cell", "lock", cell_lock_ref_ok);
    t.register_method("Cell", "read", cell_lock_ref_ok);
    t.register_method("Cell", "write", cell_lock_ref_ok);
    // Atomic load/store/fetch_*/swap/compare_exchange. We ignore the
    // Ordering argument since we don't model concurrency.
    t.register_method("Cell", "load", atomic_load);
    t.register_method("Cell", "store", atomic_store);
    t.register_method("Cell", "swap", atomic_swap);
    t.register_method("Cell", "fetch_add", atomic_fetch_add);
    t.register_method("Cell", "fetch_sub", atomic_fetch_sub);
    t.register_method("Cell", "fetch_and", atomic_fetch_and);
    t.register_method("Cell", "fetch_or", atomic_fetch_or);
    t.register_method("Cell", "fetch_xor", atomic_fetch_xor);
    t.register_method("Cell", "compare_exchange", atomic_compare_exchange);
    t.register_method("Cell", "compare_and_swap", atomic_compare_and_swap);
}
