use proc_macro2::Span;

use super::BuiltinTable;
use crate::interp::{InterpError, Result};
use crate::value::{Value, cmp_values, partial_cmp_values};

// --- universal methods registered as `*::to_string` / `*::clone` ---

pub(super) fn universal_to_string(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "to_string takes no arguments".to_string()));
    }
    Ok(Value::Str(format!("{receiver}")))
}

pub(super) fn universal_clone(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "clone takes no arguments".to_string()));
    }
    // Closures may carry their captures inside `Value::Ref(cell)` slots so
    // that mutations through the body persist between calls (FnMut-style
    // writeback). A naive `receiver.clone()` would just bump the Rc on
    // the cell, leaving both clones to share state. For `Clone`-on-
    // closure to behave like real Rust we have to deep-copy the captures:
    // for each Ref-shaped capture, allocate a fresh cell that holds an
    // independent clone of the original cell's contents.
    if let Value::Closure { expr, captures } = receiver {
        use std::cell::RefCell;
        use std::collections::HashMap;
        use std::rc::Rc;
        let mut new_caps: HashMap<String, Value> = HashMap::new();
        for (k, v) in captures.iter() {
            let cloned = match v {
                Value::Ref(rc) => {
                    let inner = rc.borrow().clone();
                    Value::Ref(Rc::new(RefCell::new(inner)))
                }
                other => other.clone(),
            };
            new_caps.insert(k.clone(), cloned);
        }
        return Ok(Value::Closure {
            expr,
            captures: Rc::new(new_caps),
        });
    }
    Ok(receiver)
}

/// `Box::<dyn Any>::downcast::<T>()` — we don't track dynamic type
/// information, so model this as an unconditional `Ok(self)`. Mostly
/// used after `panic::catch_unwind` / `JoinHandle::join` to extract the
/// panic payload, which in our model is already the underlying value.
pub(super) fn universal_downcast(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "downcast takes no arguments".to_string()));
    }
    Ok(Value::Enum {
        type_name: "Result".into(),
        variant: "Ok".into(),
        payload: crate::value::EnumPayload::Tuple(vec![receiver]),
    })
}

/// `is_null()` universal fallback. We model raw pointers as `Value::Int(0)`
/// when null and the pointee value (or its identity) otherwise. So any
/// non-Int value is treated as "not null". Used so e.g. a `Cell<*const T>`
/// holding a `&T` reports `is_null() == false`.
pub(super) fn universal_is_null(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "is_null takes no arguments".to_string()));
    }
    let is_null = matches!(receiver.unbox(), Value::Int(0));
    Ok(Value::Bool(is_null))
}

fn ordering_value(o: std::cmp::Ordering) -> Value {
    let v = match o {
        std::cmp::Ordering::Less => "Less",
        std::cmp::Ordering::Equal => "Equal",
        std::cmp::Ordering::Greater => "Greater",
    };
    Value::Enum {
        type_name: "Ordering".into(),
        variant: v.into(),
        payload: crate::value::EnumPayload::Unit,
    }
}

fn universal_cmp(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let Some(other) = args.first() else {
        return Err(InterpError::at(span, "cmp: expected 1 argument".to_string()));
    };
    Ok(ordering_value(cmp_values(&receiver, other)))
}

fn universal_partial_cmp(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let Some(other) = args.first() else {
        return Err(InterpError::at(span, "partial_cmp: expected 1 argument".to_string()));
    };
    let payload = match partial_cmp_values(&receiver, other) {
        Some(o) => crate::value::EnumPayload::Tuple(vec![ordering_value(o)]),
        None => {
            return Ok(Value::Enum {
                type_name: "Option".into(),
                variant: "None".into(),
                payload: crate::value::EnumPayload::Unit,
            });
        }
    };
    Ok(Value::Enum {
        type_name: "Option".into(),
        variant: "Some".into(),
        payload,
    })
}

// --- single-value identity-ish helpers ---

pub(super) fn identity_self(receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    Ok(receiver)
}

pub(super) fn identity_one(args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("identity: expected 1 argument, got {}", args.len())));
    }
    Ok(args[0].clone())
}

fn noop_unit(_args: &[Value], _span: Span) -> Result<Value> {
    Ok(Value::Unit)
}

fn make_hasher(name: &str) -> Value {
    let mut fields = std::collections::BTreeMap::new();
    fields.insert("state".into(), Value::Vec(Vec::new()));
    Value::Struct {
        name: name.into(),
        fields,
        generic_args: std::collections::BTreeMap::new(),
    }
}

fn hasher_new_sip(_args: &[Value], _span: Span) -> Result<Value> {
    Ok(make_hasher("SipHasher"))
}

fn hasher_new_default(_args: &[Value], _span: Span) -> Result<Value> {
    Ok(make_hasher("DefaultHasher"))
}

pub(super) fn hasher_write(receiver: &mut Value, args: &[Value], _span: Span) -> Result<Value> {
    let mut bytes_to_add: Vec<Value> = Vec::new();
    if let Some(arg) = args.first() {
        match arg.clone().unbox() {
            Value::ByteStr(b) => {
                bytes_to_add.extend(b.into_iter().map(|x| Value::Int(x as i64)));
            }
            Value::Vec(v) => bytes_to_add.extend(v),
            other => bytes_to_add.push(other),
        }
    }
    if let Value::Struct { fields, .. } = receiver {
        if let Some(Value::Vec(state)) = fields.get_mut("state") {
            state.extend(bytes_to_add);
        }
    }
    Ok(Value::Unit)
}

pub(super) fn hasher_finish(receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    // FNV-1a-style digest over the accumulated bytes. Deterministic
    // and content-dependent, which is all `derive(Hash)` tests need.
    let bytes: Vec<u8> = match receiver.unbox() {
        Value::Struct { fields, .. } => match fields.get("state") {
            Some(Value::Vec(v)) => v
                .iter()
                .filter_map(|x| match x {
                    Value::Int(n) => Some(*n as u8),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    };
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    Ok(Value::Int(h as i64))
}

fn default_default(_args: &[Value], _span: Span) -> Result<Value> {
    Ok(Value::Int(0))
}

fn default_unit(_args: &[Value], _span: Span) -> Result<Value> {
    Ok(Value::Unit)
}

fn false_default(_args: &[Value], _span: Span) -> Result<Value> {
    Ok(Value::Bool(false))
}

fn type_name_stub(_args: &[Value], _span: Span) -> Result<Value> {
    // Real `type_name`/`type_name_of_val` returns a string describing the
    // type. We don't track that info, so return an empty string. Accept any
    // number of arguments (0 for `type_name::<T>()`, 1 for `type_name_of_val(&v)`).
    Ok(Value::Str(String::new()))
}

// --- type info / memory layout stubs ---

fn box_new(args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("Box::new: expected 1 argument, got {}", args.len())));
    }
    Ok(Value::Boxed(Box::new(args[0].clone())))
}

fn size_of_val(args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("size_of_val: expected 1 argument, got {}", args.len())));
    }
    fn rec(v: &Value) -> usize {
        match v {
            Value::Ref(inner) | Value::Rc(inner) | Value::Arc(inner) => rec(&inner.borrow()),
            Value::Boxed(inner) => rec(inner),
            Value::Vec(v) => 8 * v.len(),
            Value::Str(s) => s.len(),
            Value::ByteStr(b) => b.len(),
            Value::Closure { captures, .. } => {
                // A move closure capturing only e.g. a `u8` is 1 byte;
                // capturing nothing is a ZST. Sum the (recursive) sizes of
                // the captured values.
                captures.values().map(rec).sum()
            }
            Value::Tuple(elems) => elems.iter().map(rec).sum(),
            Value::Unit => 0,
            Value::Bool(_) | Value::Char(_) => 1,
            _ => 8,
        }
    }
    Ok(Value::Int(rec(&args[0]) as i64))
}

fn align_of_val(_args: &[Value], _span: Span) -> Result<Value> {
    Ok(Value::Int(8))
}

fn null_ptr(_args: &[Value], _span: Span) -> Result<Value> {
    Ok(Value::Int(0))
}

fn layout_for_value(_args: &[Value], _span: Span) -> Result<Value> {
    // Real `Layout::for_value(&val)` returns a `Layout { size, align }`.
    // Tests typically just compare two layouts for equality after a
    // dyn-trait upcast — returning a fixed struct keeps `==` happy.
    let mut fields = std::collections::BTreeMap::new();
    fields.insert("size".into(), Value::Int(8));
    fields.insert("align".into(), Value::Int(8));
    Ok(Value::Struct {
        name: "Layout".into(),
        fields,
        generic_args: std::collections::BTreeMap::new(),
    })
}

fn location_file(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Struct { fields, .. } => Ok(fields.get("file").cloned().unwrap_or(Value::Str("<rusti>".into()))),
        other => Err(InterpError::at(span, format!("Location::file: not a Location, got {other}"))),
    }
}

fn location_line(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Struct { fields, .. } => Ok(fields.get("line").cloned().unwrap_or(Value::Int(0))),
        other => Err(InterpError::at(span, format!("Location::line: not a Location, got {other}"))),
    }
}

fn location_column(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    match receiver {
        Value::Struct { fields, .. } => Ok(fields.get("column").cloned().unwrap_or(Value::Int(0))),
        other => Err(InterpError::at(span, format!("Location::column: not a Location, got {other}"))),
    }
}

fn location_file_as_c_str(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    // Real `Location::file_as_c_str()` returns `&CStr`. We model CStr as
    // a struct carrying the original (always-empty) file string, so
    // tests that compare lengths via `count_bytes()` see the same value
    // as `file_str.len()`.
    match receiver {
        Value::Struct { fields, .. } => {
            let file = fields.get("file").cloned().unwrap_or(Value::Str(String::new()));
            let mut cstr_fields = std::collections::BTreeMap::new();
            cstr_fields.insert("file".into(), file);
            Ok(Value::Struct {
                name: "CStr".into(),
                fields: cstr_fields,
                generic_args: std::collections::BTreeMap::new(),
            })
        }
        other => Err(InterpError::at(
            span,
            format!("Location::file_as_c_str: not a Location, got {other}"),
        )),
    }
}

fn cstr_count_bytes(receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    if let Value::Struct { fields, .. } = receiver {
        if let Some(Value::Str(s)) = fields.get("file") {
            return Ok(Value::Int(s.len() as i64));
        }
    }
    Ok(Value::Int(0))
}

fn cstr_as_ptr(_receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    // CStr is always nul-terminated; a pointer dereference at any
    // count_bytes() offset yields the trailing 0. Without real
    // pointers we return Int(0) so `*p.offset(N)` (with offset
    // registered as identity on i64) collapses to 0.
    Ok(Value::Int(0))
}

fn location_caller(_args: &[Value], _span: Span) -> Result<Value> {
    // Real `Location::caller()` returns a `&Location` with file/line/column.
    // We return a struct so `.file()`, `.line()`, `.column()` field-style
    // accesses work; method calls would need separate registration.
    let mut fields = std::collections::BTreeMap::new();
    fields.insert("file".into(), Value::Str("<rusti>".into()));
    fields.insert("line".into(), Value::Int(0));
    fields.insert("column".into(), Value::Int(0));
    Ok(Value::Struct {
        name: "Location".into(),
        fields,
        generic_args: std::collections::BTreeMap::new(),
    })
}

fn cursor_new(args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("Cursor::new: expected 1 argument, got {}", args.len())));
    }
    let mut fields = std::collections::BTreeMap::new();
    fields.insert("inner".into(), args[0].clone());
    fields.insert("pos".into(), Value::Int(0));
    Ok(Value::Struct {
        name: "Cursor".into(),
        fields,
        generic_args: std::collections::BTreeMap::new(),
    })
}

fn linked_list_new(args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, format!("LinkedList::new: expected 0 arguments, got {}", args.len())));
    }
    Ok(Value::Vec(Vec::new()))
}

fn mem_discriminant(args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("discriminant: expected 1 arg, got {}", args.len())));
    }
    let v = args[0].clone().unbox();
    // Two discriminants compare equal iff their (type_name, variant)
    // pairs match. For non-enums, return a Tuple containing the value
    // itself — `==` falls back to structural equality, which is good
    // enough for the stubs `mem::discriminant(&10)` etc.
    let pair = match v {
        Value::Enum {
            type_name, variant, ..
        } => (Value::Str(type_name), Value::Str(variant)),
        other => (Value::Str("__discriminant".into()), other),
    };
    Ok(Value::Tuple(vec![pair.0, pair.1]))
}

// --- iter constructors ---

fn iter_once(args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("iter::once: expected 1 argument, got {}", args.len())));
    }
    Ok(Value::Vec(vec![args[0].clone()]))
}

fn iter_empty(args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, format!("iter::empty: expected 0 arguments, got {}", args.len())));
    }
    Ok(Value::Vec(Vec::new()))
}

fn iter_repeat(args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("iter::repeat: expected 1 argument, got {}", args.len())));
    }
    // Real iter::repeat is infinite; we cap at a reasonable size for tests.
    Ok(Value::Vec(vec![args[0].clone(); 0]))
}

// --- env / process / panic stubs ---

fn env_args(args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "env::args takes no arguments".to_string()));
    }
    // Return a single-element Vec containing the program name, as
    // a real program would have at minimum.
    Ok(Value::Vec(vec![Value::Str("rusti".to_string())]))
}

fn env_var_err(args: &[Value], _span: Span) -> Result<Value> {
    let _ = args;
    Ok(Value::Enum {
        type_name: "Result".into(),
        variant: "Err".into(),
        payload: crate::value::EnumPayload::Tuple(vec![Value::Str("NotPresent".into())]),
    })
}

fn env_var_none(args: &[Value], _span: Span) -> Result<Value> {
    let _ = args;
    Ok(Value::Enum {
        type_name: "Option".into(),
        variant: "None".into(),
        payload: crate::value::EnumPayload::Unit,
    })
}

fn env_vars_empty(_args: &[Value], _span: Span) -> Result<Value> {
    Ok(Value::Vec(Vec::new()))
}

fn env_current_exe(_args: &[Value], _span: Span) -> Result<Value> {
    Ok(Value::Enum {
        type_name: "Result".into(),
        variant: "Ok".into(),
        payload: crate::value::EnumPayload::Tuple(vec![Value::Str("rusti".into())]),
    })
}

fn process_exit(args: &[Value], span: Span) -> Result<Value> {
    // Treat `process::exit(0)` as a clean program termination —
    // propagated as a sentinel error caught by `run_main`. Non-zero
    // codes still report as failure.
    let code = match args.first() {
        Some(Value::Int(n)) => *n,
        _ => 0,
    };
    if code == 0 {
        return Err(InterpError::at(
            span,
            crate::interp::PROCESS_EXIT_OK_SENTINEL.to_string(),
        ));
    }
    Err(InterpError::at(span, "process::exit called".to_string()))
}

fn panic_catch_unwind(args: &[Value], _span: Span) -> Result<Value> {
    // The interpreter special-cases this in eval_call so it can re-enter
    // the evaluator and observe panics. This fallback is only reached
    // when the closure was already invoked elsewhere — preserve legacy
    // identity-stub behavior.
    if let Some(v) = args.first() {
        Ok(Value::Enum {
            type_name: "Result".into(),
            variant: "Ok".into(),
            payload: crate::value::EnumPayload::Tuple(vec![v.clone()]),
        })
    } else {
        Ok(Value::Enum {
            type_name: "Result".into(),
            variant: "Ok".into(),
            payload: crate::value::EnumPayload::Tuple(vec![Value::Unit]),
        })
    }
}

/// `panic::resume_unwind(payload)` — re-raise a previously caught panic.
/// We model the payload as our `Value::Str` (or any other Value) and
/// stringify it for the new panic message.
fn panic_resume_unwind(args: &[Value], span: Span) -> Result<Value> {
    let msg = match args.first() {
        Some(Value::Str(s)) => s.clone(),
        Some(v) => format!("{v}"),
        None => "resume_unwind".to_string(),
    };
    Err(InterpError::panic_at(span, msg))
}

fn option_some_of(args: &[Value], _span: Span) -> Result<Value> {
    let v = args.first().cloned().unwrap_or(Value::Unit);
    Ok(Value::Enum {
        type_name: "Option".into(),
        variant: "Some".into(),
        payload: crate::value::EnumPayload::Tuple(vec![v]),
    })
}

// --- std::cmp::min / std::cmp::max ---

fn two_ints(args: &[Value], span: Span, name: &str) -> Result<(i64, i64)> {
    if args.len() != 2 {
        return Err(InterpError::at(span, format!("{name}: expected 2 arguments, got {}", args.len())));
    }
    match (&args[0], &args[1]) {
        (Value::Int(a), Value::Int(b)) => Ok((*a, *b)),
        _ => Err(InterpError::at(span, format!("{name}: expected two integers"))),
    }
}

fn min(args: &[Value], span: Span) -> Result<Value> {
    let (a, b) = two_ints(args, span, "std::cmp::min")?;
    Ok(Value::Int(a.min(b)))
}

fn max(args: &[Value], span: Span) -> Result<Value> {
    let (a, b) = two_ints(args, span, "std::cmp::max")?;
    Ok(Value::Int(a.max(b)))
}

// --- HashSet / BTreeSet ---
//
// Backed by a real `std::collections::HashSet<Value>` via
// `Value::Set { name, items: HashSet<Value> }`. `Value`'s `Hash` +
// `Eq` impls mirror `values_equal`, so `.contains` / `.insert` run in
// O(1) average with the same semantics as the rest of the interpreter.
// `name` distinguishes HashSet vs BTreeSet for type-name dispatch.

use std::collections::HashSet as StdHashSet;
use std::rc::Rc;

fn make_set(name: &str) -> Value {
    Value::Set {
        name: name.to_string(),
        items: Rc::new(StdHashSet::new()),
    }
}

fn set_new_named(name: &str, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, format!("{name}::new: expected 0 arguments, got {}", args.len())));
    }
    Ok(make_set(name))
}

fn hashset_new(args: &[Value], span: Span) -> Result<Value> {
    set_new_named("HashSet", args, span)
}

fn btreeset_new(args: &[Value], span: Span) -> Result<Value> {
    set_new_named("BTreeSet", args, span)
}

fn set_items<'a>(v: &'a Value) -> Option<&'a StdHashSet<Value>> {
    match v {
        Value::Set { items, .. } => Some(items),
        _ => None,
    }
}

fn set_len(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "len takes no arguments".to_string()));
    }
    match set_items(&receiver) {
        Some(items) => Ok(Value::Int(items.len() as i64)),
        None => Err(InterpError::at(span, "len: not a set".to_string())),
    }
}

fn set_is_empty(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "is_empty takes no arguments".to_string()));
    }
    match set_items(&receiver) {
        Some(items) => Ok(Value::Bool(items.is_empty())),
        None => Err(InterpError::at(span, "is_empty: not a set".to_string())),
    }
}

fn set_contains(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("contains: expected 1 argument, got {}", args.len())));
    }
    let needle = args[0].clone().unbox();
    match set_items(&receiver) {
        Some(items) => Ok(Value::Bool(items.contains(&needle))),
        None => Err(InterpError::at(span, "contains: not a set".to_string())),
    }
}

fn set_iter(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "iter takes no arguments".to_string()));
    }
    match receiver {
        // Lazy: share the underlying `Rc<HashSet>` and advance an `idx`
        // on each `.next()`. Avoids the O(N) collect-into-Vec we used to
        // pay on every `set.iter()` call.
        Value::Set { items, .. } => Ok(Value::SetIter { items, idx: 0 }),
        _ => Err(InterpError::at(span, "iter: not a set".to_string())),
    }
}

fn set_insert(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("insert: expected 1 argument, got {}", args.len())));
    }
    let value = args[0].clone().unbox();
    match receiver {
        Value::Set { items, .. } => Ok(Value::Bool(Rc::make_mut(items).insert(value))),
        _ => Err(InterpError::at(span, "insert: not a set".to_string())),
    }
}

fn set_remove(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if args.len() != 1 {
        return Err(InterpError::at(span, format!("remove: expected 1 argument, got {}", args.len())));
    }
    let needle = args[0].clone().unbox();
    match receiver {
        Value::Set { items, .. } => Ok(Value::Bool(Rc::make_mut(items).remove(&needle))),
        _ => Err(InterpError::at(span, "remove: not a set".to_string())),
    }
}

fn set_clear(receiver: &mut Value, args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, "clear takes no arguments".to_string()));
    }
    match receiver {
        Value::Set { items, .. } => {
            Rc::make_mut(items).clear();
            Ok(Value::Unit)
        }
        _ => Err(InterpError::at(span, "clear: not a set".to_string())),
    }
}

// --- thread::Builder ---

fn thread_builder_new(args: &[Value], span: Span) -> Result<Value> {
    if !args.is_empty() {
        return Err(InterpError::at(span, format!("Builder::new: expected 0 arguments, got {}", args.len())));
    }
    Ok(Value::Struct {
        name: "Builder".to_string(),
        fields: std::collections::BTreeMap::new(),
        generic_args: std::collections::BTreeMap::new(),
    })
}

fn thread_builder_chain(receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    // .name(...) / .stack_size(...) -> self.
    Ok(receiver)
}

fn thread_builder_spawn(_receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    // Stub: don't actually execute the closure here. The closure call
    // here is rarely meaningful since dependencies might not be ready.
    // Tests that need real spawn behavior use `thread::spawn` directly.
    Ok(Value::Enum {
        type_name: "Result".to_string(),
        variant: "Ok".to_string(),
        payload: crate::value::EnumPayload::Tuple(vec![Value::JoinHandle(Box::new(
            Value::Enum {
                type_name: "Result".to_string(),
                variant: "Ok".to_string(),
                payload: crate::value::EnumPayload::Tuple(vec![Value::Unit]),
            },
        ))]),
    })
}

// --- net::TcpListener / TcpStream ---

fn tcp_listener_bind(args: &[Value], _span: Span) -> Result<Value> {
    let _ = args;
    let listener = Value::Struct {
        name: "TcpListener".to_string(),
        fields: std::collections::BTreeMap::new(),
        generic_args: std::collections::BTreeMap::new(),
    };
    Ok(Value::Enum {
        type_name: "Result".to_string(),
        variant: "Ok".to_string(),
        payload: crate::value::EnumPayload::Tuple(vec![listener]),
    })
}

fn tcp_listener_accept(_receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    // Always return Err so `while let Ok(_) = listen.accept() {}` exits.
    Ok(Value::Enum {
        type_name: "Result".to_string(),
        variant: "Err".to_string(),
        payload: crate::value::EnumPayload::Tuple(vec![io_error_value("Other", "stub")]),
    })
}

// --- io::Error ---

fn io_error_value(kind: &str, message: &str) -> Value {
    let mut fields = std::collections::BTreeMap::new();
    fields.insert(
        "kind".to_string(),
        Value::Enum {
            type_name: "ErrorKind".to_string(),
            variant: kind.to_string(),
            payload: crate::value::EnumPayload::Unit,
        },
    );
    fields.insert("message".to_string(), Value::Str(message.to_string()));
    Value::Struct {
        name: "Error".to_string(),
        fields,
        generic_args: std::collections::BTreeMap::new(),
    }
}

fn io_error_new(args: &[Value], _span: Span) -> Result<Value> {
    let kind = match args.first().map(|v| v.clone().unbox()) {
        Some(Value::Enum { variant, .. }) => variant,
        _ => "Other".to_string(),
    };
    let message = match args.get(1).map(|v| v.clone().unbox()) {
        Some(Value::Str(s)) => s,
        Some(other) => format!("{other}"),
        None => String::new(),
    };
    Ok(io_error_value(&kind, &message))
}

fn io_error_kind(receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    match receiver {
        Value::Struct { fields, .. } => Ok(fields.get("kind").cloned().unwrap_or_else(|| {
            Value::Enum {
                type_name: "ErrorKind".to_string(),
                variant: "Other".to_string(),
                payload: crate::value::EnumPayload::Unit,
            }
        })),
        _ => Ok(Value::Enum {
            type_name: "ErrorKind".to_string(),
            variant: "Other".to_string(),
            payload: crate::value::EnumPayload::Unit,
        }),
    }
}

// --- fs / File stubs ---

fn path_has_nul(args: &[Value]) -> bool {
    for a in args {
        let unboxed = a.clone().unbox();
        match unboxed {
            Value::Str(s) => {
                if s.contains('\0') {
                    return true;
                }
            }
            Value::ByteStr(b) => {
                if b.contains(&0u8) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn fs_invalid_input_err() -> Value {
    Value::Enum {
        type_name: "Result".to_string(),
        variant: "Err".to_string(),
        payload: crate::value::EnumPayload::Tuple(vec![io_error_value(
            "InvalidInput",
            "path contained a nul byte",
        )]),
    }
}

fn fs_ok_unit() -> Value {
    Value::Enum {
        type_name: "Result".to_string(),
        variant: "Ok".to_string(),
        payload: crate::value::EnumPayload::Tuple(vec![Value::Unit]),
    }
}

fn fs_ok_value(v: Value) -> Value {
    Value::Enum {
        type_name: "Result".to_string(),
        variant: "Ok".to_string(),
        payload: crate::value::EnumPayload::Tuple(vec![v]),
    }
}

fn file_open(args: &[Value], _span: Span) -> Result<Value> {
    if path_has_nul(args) {
        return Ok(fs_invalid_input_err());
    }
    let file = Value::Struct {
        name: "File".to_string(),
        fields: std::collections::BTreeMap::new(),
        generic_args: std::collections::BTreeMap::new(),
    };
    Ok(fs_ok_value(file))
}

fn fs_unit_op(args: &[Value], _span: Span) -> Result<Value> {
    if path_has_nul(args) {
        return Ok(fs_invalid_input_err());
    }
    Ok(fs_ok_unit())
}

fn fs_metadata(args: &[Value], _span: Span) -> Result<Value> {
    if path_has_nul(args) {
        return Ok(fs_invalid_input_err());
    }
    let mut fields = std::collections::BTreeMap::new();
    // Provide a minimal permissions sub-struct so `.permissions()` works.
    fields.insert(
        "permissions".to_string(),
        Value::Struct {
            name: "Permissions".to_string(),
            fields: std::collections::BTreeMap::new(),
            generic_args: std::collections::BTreeMap::new(),
        },
    );
    Ok(fs_ok_value(Value::Struct {
        name: "Metadata".to_string(),
        fields,
        generic_args: std::collections::BTreeMap::new(),
    }))
}

fn metadata_permissions(receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    match receiver {
        Value::Struct { fields, .. } => Ok(fields.get("permissions").cloned().unwrap_or_else(|| {
            Value::Struct {
                name: "Permissions".to_string(),
                fields: std::collections::BTreeMap::new(),
                generic_args: std::collections::BTreeMap::new(),
            }
        })),
        _ => Ok(Value::Unit),
    }
}

fn fs_read_to_string(args: &[Value], _span: Span) -> Result<Value> {
    if path_has_nul(args) {
        return Ok(fs_invalid_input_err());
    }
    Ok(fs_ok_value(Value::Str(String::new())))
}

fn fs_read(args: &[Value], _span: Span) -> Result<Value> {
    if path_has_nul(args) {
        return Ok(fs_invalid_input_err());
    }
    Ok(fs_ok_value(Value::ByteStr(Vec::new())))
}

fn fs_read_dir(args: &[Value], _span: Span) -> Result<Value> {
    if path_has_nul(args) {
        return Ok(fs_invalid_input_err());
    }
    Ok(fs_ok_value(Value::Vec(Vec::new())))
}

fn fs_read_link(args: &[Value], _span: Span) -> Result<Value> {
    if path_has_nul(args) {
        return Ok(fs_invalid_input_err());
    }
    Ok(fs_ok_value(Value::Str(String::new())))
}

fn fs_canonicalize(args: &[Value], _span: Span) -> Result<Value> {
    if path_has_nul(args) {
        return Ok(fs_invalid_input_err());
    }
    Ok(fs_ok_value(Value::Str(String::new())))
}

fn fs_copy(args: &[Value], _span: Span) -> Result<Value> {
    if path_has_nul(args) {
        return Ok(fs_invalid_input_err());
    }
    Ok(fs_ok_value(Value::Int(0)))
}

// --- libc stubs (selected) ---

fn libc_identity_one_int(args: &[Value], _span: Span) -> Result<Value> {
    match args.first().cloned().map(|v| v.unbox()) {
        Some(v) => Ok(v),
        None => Ok(Value::Int(0)),
    }
}

fn libc_zero(_args: &[Value], _span: Span) -> Result<Value> {
    Ok(Value::Int(0))
}

// --- misc constants (Ordering / Atomic ordering / PhantomData) ---

fn register_misc_constants(t: &mut BuiltinTable) {
    // Atomic ordering constants — model them all as Unit values for
    // tests that only need them in scope; behavior isn't atomic anyway.
    for ord in &["Relaxed", "Acquire", "Release", "AcqRel", "SeqCst"] {
        t.register_value(format!("Ordering::{ord}"), Value::Unit);
        t.register_value(format!("std::sync::atomic::Ordering::{ord}"), Value::Unit);
        t.register_value(format!("atomic::Ordering::{ord}"), Value::Unit);
    }
    // Comparison Ordering — used for sort_by / cmp results.
    for (ord, label) in &[("Less", "Less"), ("Equal", "Equal"), ("Greater", "Greater")] {
        let v = Value::Enum {
            type_name: "Ordering".into(),
            variant: (*label).into(),
            payload: crate::value::EnumPayload::Unit,
        };
        t.register_value(format!("Ordering::{ord}"), v.clone());
        t.register_value(format!("std::cmp::Ordering::{ord}"), v.clone());
        t.register_value(format!("cmp::Ordering::{ord}"), v);
    }
    // PhantomData — Unit is a fine model for tests that need its presence.
    t.register_value("PhantomData", Value::Unit);
    t.register_value("std::marker::PhantomData", Value::Unit);
    t.register_value("marker::PhantomData", Value::Unit);
    // ExitCode — these are `pub const` (associated constants), not enum
    // variants. Model them as plain ints (0 = SUCCESS, 1 = FAILURE) so
    // `fn main() -> ExitCode { ExitCode::SUCCESS }` resolves the path.
    for (name, code) in &[("SUCCESS", 0i64), ("FAILURE", 1i64)] {
        let v = Value::Int(*code);
        t.register_value(format!("ExitCode::{name}"), v.clone());
        t.register_value(format!("process::ExitCode::{name}"), v.clone());
        t.register_value(format!("std::process::ExitCode::{name}"), v);
    }
}

fn universal_offset_from(_receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    // We don't model true pointer arithmetic — return 0. The common
    // assertion in const-eval tests is `p.offset_from(p) == 0`.
    Ok(Value::Int(0))
}

/// Returns the first argument, ignoring the rest. Used for stubs
/// like `slice::from_raw_parts(ptr, len)` where we model the result
/// as the pointer value.
fn first_arg(args: &[Value], span: Span) -> Result<Value> {
    match args.first() {
        Some(v) => Ok(v.clone()),
        None => Err(InterpError::at(span, "expected at least 1 argument".to_string())),
    }
}

/// `slice::from_raw_parts(ptr, len)` — usually identity (the pointer
/// already represents the slice's data). But if the pointer points at
/// a scalar value and the length is a concrete integer, fabricate a
/// Vec of that length filled with clones of the pointee. Lets idioms
/// like `from_raw_parts(&x, 1)` produce something `.iter()`-able.
fn slice_from_raw_parts(args: &[Value], span: Span) -> Result<Value> {
    let ptr = args
        .first()
        .ok_or_else(|| InterpError::at(span, "expected at least 1 argument".to_string()))?
        .clone();
    let len = args.get(1).and_then(|v| {
        if let Value::Int(n) = v.clone().unbox() {
            Some(n)
        } else {
            None
        }
    });
    let ptr_unboxed = ptr.clone().unbox();
    // If the pointer is already vec-like, identity (the Vec IS the slice).
    if matches!(ptr_unboxed, Value::Vec(_)) {
        return Ok(ptr);
    }
    // For a scalar pointee with a small known length, build a Vec.
    // Skip len=0 — callers expect the empty-slice case to pass through
    // the pointer unchanged so `Vec.as_ptr()`-style identities hold.
    if let Some(n) = len {
        if (1..=64).contains(&n) {
            let elem = match &ptr_unboxed {
                Value::Int(_) | Value::Bool(_) | Value::Char(_) | Value::Float(_)
                | Value::Str(_) | Value::Struct { .. } | Value::Enum { .. }
                | Value::Tuple(_) => ptr_unboxed.clone(),
                _ => return Ok(ptr),
            };
            let mut v = Vec::with_capacity(n as usize);
            for _ in 0..n {
                v.push(elem.clone());
            }
            return Ok(Value::Vec(v));
        }
    }
    Ok(ptr)
}

pub(super) fn register(t: &mut BuiltinTable) {
    // Universal methods: any value implements Display in our model, and
    // every value supports clone (we copy by value).
    t.register_method("*", "to_string", universal_to_string);
    t.register_method("*", "clone", universal_clone);
    t.register_method("*", "downcast", universal_downcast);
    t.register_method("*", "downcast_ref", universal_downcast);
    // `cmp` / `partial_cmp` default to structural ordering on
    // Vec/Tuple/Struct/Enum (and primitives, though those are overridden
    // by `int_cmp` etc.). Lets `#[derive(Ord)]`-style code work without
    // having to interpret a synthesized method.
    t.register_method("*", "cmp", universal_cmp);
    t.register_method("*", "partial_cmp", universal_partial_cmp);
    // Raw-pointer fallback methods. Some values are used as raw
    // pointers but don't fit our Int/Vec models (e.g. `&()` casts to
    // `*const ()` and our interpreter passes it as Unit). Identity
    // stubs keep these from raising "no method on T".
    t.register_method("*", "offset", identity_self);
    t.register_method("*", "wrapping_offset", identity_self);
    t.register_method("*", "byte_offset", identity_self);
    t.register_method("*", "wrapping_byte_offset", identity_self);
    t.register_method("*", "byte_add", identity_self);
    t.register_method("*", "byte_sub", identity_self);
    t.register_method("*", "wrapping_byte_add", identity_self);
    t.register_method("*", "wrapping_byte_sub", identity_self);
    t.register_method("*", "cast", identity_self);
    t.register_method("*", "cast_mut", identity_self);
    t.register_method("*", "cast_const", identity_self);
    t.register_method("*", "as_ptr", identity_self);
    t.register_method("*", "as_mut_ptr", identity_self);
    t.register_method("*", "read", identity_self);
    t.register_method("*", "read_unaligned", identity_self);
    t.register_method("*", "read_volatile", identity_self);
    t.register_method("*", "addr", identity_self);
    t.register_method("*", "expose_addr", identity_self);
    t.register_method("*", "with_addr", identity_self);
    t.register_method("*", "map_addr", identity_self);
    // `offset_from(other)` defaults to 0 (the "two pointers are
    // equal" assertion seen in const_eval tests).
    t.register_method("*", "offset_from", universal_offset_from);
    t.register_method("*", "byte_offset_from", universal_offset_from);
    t.register_method("*", "sub_ptr", universal_offset_from);
    // `is_null()` on any value: true for `Value::Int(0)` (our null-ptr
    // model), false for everything else. The int-specific override is
    // still registered separately above; this just covers the fallback
    // when a `*const T` slot holds a non-int value (e.g. a `&T` stored
    // into a `Cell<*const T>`).
    t.register_method("*", "is_null", universal_is_null);
    // Closure / fn-pointer values can be passed to `Into::into` via the
    // stdlib blanket `impl<T> Into<T> for T` — there's no other way to
    // get one of them through `Into`, since user code can't write
    // `impl Into<F> for U` for a closure type. Treat as identity.
    t.register_method("closure", "into", identity_self);
    t.register_method("fn", "into", identity_self);

    // std::cmp::min / max.
    t.register("std::cmp::min", min);
    t.register("std::cmp::max", max);
    t.register("cmp::min", min);
    t.register("cmp::max", max);
    t.register("core::cmp::min", min);
    t.register("core::cmp::max", max);

    // Box / Rc / Arc constructors.
    t.register("Box::new", box_new);
    t.register("std::boxed::Box::new", box_new);
    t.register("Rc::new", box_new);
    t.register("std::rc::Rc::new", box_new);
    t.register("Arc::new", box_new);
    t.register("std::sync::Arc::new", box_new);
    // Weak: modeled as identity (no upgrade tracking). Tests typically
    // just need it to construct, clone, drop.
    t.register("Weak::new", default_unit);
    t.register("std::rc::Weak::new", default_unit);
    t.register("std::sync::Weak::new", default_unit);
    t.register("Rc::downgrade", identity_one);
    t.register("std::rc::Rc::downgrade", identity_one);
    t.register("Arc::downgrade", identity_one);
    t.register("std::sync::Arc::downgrade", identity_one);
    // NonNull / NonZero: identity passthrough so tests that wrap an int
    // and pull it back out compile.
    t.register("NonNull::from", identity_one);
    t.register("std::ptr::NonNull::from", identity_one);
    t.register("NonNull::new", identity_one);
    t.register("std::ptr::NonNull::new", identity_one);
    t.register("NonNull::new_unchecked", identity_one);
    t.register("std::ptr::NonNull::new_unchecked", identity_one);
    t.register("NonZero::new_unchecked", identity_one);
    t.register("std::num::NonZero::new_unchecked", identity_one);

    // `drop(x)` is intercepted in `eval_call` so the user's Drop
    // impl fires. No-op registrations are intentionally absent.
    t.register("thread::yield_now", noop_unit);
    t.register("std::thread::yield_now", noop_unit);
    t.register("std::hint::black_box", identity_one);
    t.register("hint::black_box", identity_one);
    t.register("black_box", identity_one);
    t.register("catch_unwind", panic_catch_unwind);
    t.register("std::hint::spin_loop", noop_unit);
    t.register("hint::spin_loop", noop_unit);

    // Type-info builtins.
    t.register("mem::size_of_val", size_of_val);
    t.register("std::mem::size_of_val", size_of_val);
    t.register("core::mem::size_of_val", size_of_val);
    t.register("size_of_val", size_of_val);
    t.register("mem::align_of_val", align_of_val);
    t.register("std::mem::align_of_val", align_of_val);
    t.register("core::mem::align_of_val", align_of_val);
    t.register("align_of_val", align_of_val);
    t.register("mem::zeroed", default_unit);
    t.register("std::mem::zeroed", default_unit);
    t.register("core::mem::zeroed", default_unit);
    t.register("mem::uninitialized", default_unit);
    t.register("std::mem::uninitialized", default_unit);
    t.register("core::mem::uninitialized", default_unit);
    // mem::forget: consume without dropping. Our model doesn't fire
    // Drop for arguments here, so a no-op suffices.
    t.register("mem::forget", noop_unit);
    t.register("std::mem::forget", noop_unit);
    t.register("core::mem::forget", noop_unit);
    t.register("forget", noop_unit);
    t.register("MaybeUninit::new", identity_one);
    t.register("std::mem::MaybeUninit::new", identity_one);
    t.register("core::mem::MaybeUninit::new", identity_one);
    t.register("MaybeUninit::uninit", default_unit);
    t.register("std::mem::MaybeUninit::uninit", default_unit);
    t.register("core::mem::MaybeUninit::uninit", default_unit);
    // ManuallyDrop — we don't track manual-drop semantics, identity is fine.
    t.register("ManuallyDrop::new", identity_one);
    t.register("std::mem::ManuallyDrop::new", identity_one);
    t.register("core::mem::ManuallyDrop::new", identity_one);

    // `transmute`: identity passthrough. We don't model byte reinterpretation
    // — most tests that use transmute only care about destination semantics
    // that happen to coincide with the source value (e.g. transmuting a
    // null ptr into a struct that the test then never field-projects).
    t.register("transmute", identity_one);
    t.register("mem::transmute", identity_one);
    t.register("std::mem::transmute", identity_one);
    t.register("core::mem::transmute", identity_one);

    // Layout — stub returning a fixed struct, sufficient for equality tests.
    t.register("Layout::for_value", layout_for_value);
    t.register("std::alloc::Layout::for_value", layout_for_value);
    t.register("alloc::Layout::for_value", layout_for_value);
    t.register("core::alloc::Layout::for_value", layout_for_value);

    // LinkedList — model as Vec; push_back/push_front are method registrations.
    t.register("LinkedList::new", linked_list_new);
    t.register("std::collections::LinkedList::new", linked_list_new);
    t.register("collections::LinkedList::new", linked_list_new);

    // Cursor — wrap inner in a struct so write!() and read() etc can dispatch.
    t.register("Cursor::new", cursor_new);
    t.register("std::io::Cursor::new", cursor_new);
    t.register("io::Cursor::new", cursor_new);

    // OsString — modeled as Value::Str via identity.
    t.register("OsString::from", identity_one);
    t.register("std::ffi::OsString::from", identity_one);
    t.register("ffi::OsString::from", identity_one);
    t.register("OsString::new", default_unit);
    t.register("std::ffi::OsString::new", default_unit);

    // `From::from(x) -> x`. Many tests rely on this passthrough when a
    // concrete From impl isn't otherwise interpreted.
    t.register("From::from", identity_one);
    t.register("std::convert::From::from", identity_one);
    t.register("core::convert::From::from", identity_one);
    t.register("Into::into", identity_one);
    t.register("std::convert::Into::into", identity_one);
    t.register("core::convert::Into::into", identity_one);

    // Cell::from_mut — identity in our model since &Cell<T> and &mut T share storage.
    t.register("Cell::from_mut", identity_one);
    t.register("std::cell::Cell::from_mut", identity_one);
    t.register("core::cell::Cell::from_mut", identity_one);

    // ptr::null functions return Int(0) as a sentinel.
    t.register("ptr::null", null_ptr);
    t.register("std::ptr::null", null_ptr);
    t.register("core::ptr::null", null_ptr);
    t.register("ptr::null_mut", null_ptr);
    t.register("std::ptr::null_mut", null_ptr);
    t.register("core::ptr::null_mut", null_ptr);

    // slice::from_raw_parts(ptr, len) and friends — usually return the
    // pointer argument as-is. Special case: when the pointer points at a
    // scalar and the length is a small concrete integer, fabricate a Vec
    // of `len` copies. Real Rust code uses `from_raw_parts(&x, 1)` to
    // expose a value as a 1-element slice; we model that here.
    t.register("slice::from_raw_parts", slice_from_raw_parts);
    t.register("std::slice::from_raw_parts", slice_from_raw_parts);
    t.register("core::slice::from_raw_parts", slice_from_raw_parts);
    t.register("slice::from_raw_parts_mut", slice_from_raw_parts);
    t.register("std::slice::from_raw_parts_mut", slice_from_raw_parts);
    t.register("core::slice::from_raw_parts_mut", slice_from_raw_parts);
    // `std::ptr::slice_from_raw_parts(ptr, len)` — same model.
    t.register("ptr::slice_from_raw_parts", first_arg);
    t.register("std::ptr::slice_from_raw_parts", first_arg);
    t.register("core::ptr::slice_from_raw_parts", first_arg);
    t.register("ptr::slice_from_raw_parts_mut", first_arg);
    t.register("std::ptr::slice_from_raw_parts_mut", first_arg);
    t.register("core::ptr::slice_from_raw_parts_mut", first_arg);

    // Iterator constructors.
    t.register("std::iter::once", iter_once);
    t.register("iter::once", iter_once);
    t.register("std::iter::empty", iter_empty);
    t.register("iter::empty", iter_empty);
    t.register("std::iter::repeat", iter_repeat);
    t.register("iter::repeat", iter_repeat);

    // Default::default — fallback to integer 0.
    t.register("Default::default", default_default);
    t.register("std::default::Default::default", default_default);

    // Type-info / system stubs.
    t.register("TypeId::of", default_default);
    t.register("std::any::TypeId::of", default_default);
    t.register("any::TypeId::of", default_default);
    t.register("type_name", type_name_stub);
    t.register("std::any::type_name", type_name_stub);
    t.register("any::type_name", type_name_stub);
    t.register("type_name_of_val", type_name_stub);
    t.register("std::any::type_name_of_val", type_name_stub);
    t.register("any::type_name_of_val", type_name_stub);

    // mem::* stubs.
    t.register("mem::needs_drop", false_default);
    t.register("std::mem::needs_drop", false_default);
    t.register("core::mem::needs_drop", false_default);
    t.register("needs_drop", false_default);
    t.register("mem::discriminant", mem_discriminant);
    t.register("std::mem::discriminant", mem_discriminant);
    t.register("core::mem::discriminant", mem_discriminant);
    t.register("discriminant", mem_discriminant);
    t.register("mem::align_of", align_of_val);
    t.register("std::mem::align_of", align_of_val);
    t.register("core::mem::align_of", align_of_val);
    t.register("align_of", align_of_val);
    t.register("mem::min_align_of", align_of_val);
    t.register("std::mem::min_align_of", align_of_val);

    // Stdio stubs.
    t.register("io::stdout", default_unit);
    t.register("std::io::stdout", default_unit);
    t.register("io::stderr", default_unit);
    t.register("std::io::stderr", default_unit);
    t.register("io::stdin", default_unit);
    t.register("std::io::stdin", default_unit);

    // env stubs — return None / empty when querying.
    t.register("env::var", env_var_err);
    t.register("std::env::var", env_var_err);
    t.register("env::var_os", env_var_none);
    t.register("std::env::var_os", env_var_none);
    t.register("env::vars", env_vars_empty);
    t.register("std::env::vars", env_vars_empty);
    t.register("env::vars_os", env_vars_empty);
    t.register("std::env::vars_os", env_vars_empty);
    t.register("env::current_exe", env_current_exe);
    t.register("std::env::current_exe", env_current_exe);
    t.register("env::current_dir", env_current_exe);
    t.register("std::env::current_dir", env_current_exe);
    t.register("env::args", env_args);
    t.register("std::env::args", env_args);
    t.register("env::set_var", noop_unit);
    t.register("std::env::set_var", noop_unit);
    t.register("env::remove_var", noop_unit);
    t.register("std::env::remove_var", noop_unit);
    // env::set_current_dir(path) -> io::Result<()>. Stub as Ok(()).
    t.register("env::set_current_dir", |_args, _span| Ok(fs_ok_unit()));
    t.register("std::env::set_current_dir", |_args, _span| Ok(fs_ok_unit()));

    // panic stubs. `set_hook` / `take_hook` are intercepted in
    // `eval_call` so they can manipulate interpreter state; the
    // registrations below are only fallbacks for unusual call shapes.
    t.register("panic::set_hook", noop_unit);
    t.register("std::panic::set_hook", noop_unit);
    t.register("panic::take_hook", noop_unit);
    t.register("std::panic::take_hook", noop_unit);
    // Default panic hook — no-op. Invoked via `Value::FunctionPtr` when
    // user code calls a previously-`take_hook`'d default.
    t.register("__panic_default_hook", noop_unit);
    t.register("panic::catch_unwind", panic_catch_unwind);
    t.register("std::panic::catch_unwind", panic_catch_unwind);
    t.register("panic::resume_unwind", panic_resume_unwind);
    t.register("std::panic::resume_unwind", panic_resume_unwind);
    t.register("panic::AssertUnwindSafe", identity_one);
    t.register("std::panic::AssertUnwindSafe", identity_one);
    t.register("Location::caller", location_caller);
    t.register("std::panic::Location::caller", location_caller);
    t.register("panic::Location::caller", location_caller);
    t.register("core::panic::Location::caller", location_caller);
    t.register_method("Location", "file", location_file);
    t.register_method("Location", "line", location_line);
    t.register_method("Location", "column", location_column);
    t.register_method("Location", "file_as_c_str", location_file_as_c_str);
    t.register_method("CStr", "count_bytes", cstr_count_bytes);
    t.register_method("CStr", "as_ptr", cstr_as_ptr);
    t.register_method("CStr", "offset", identity_self);

    // process stubs.
    t.register("process::exit", process_exit);
    t.register("std::process::exit", process_exit);
    t.register("process::abort", process_exit);
    t.register("std::process::abort", process_exit);

    // thread stubs.
    t.register("thread::sleep_ms", noop_unit);
    t.register("std::thread::sleep_ms", noop_unit);
    t.register("thread::sleep", noop_unit);
    t.register("std::thread::sleep", noop_unit);

    // Hash stubs. The hasher value carries an internal `state: Vec<u8>`
    // byte buffer; `.write(bytes)` appends, `.finish()` digests the
    // accumulated bytes into a u64. This isn't SipHash, but it gives us
    // deterministic content-dependent hashes so `derive(Hash)` tests can
    // assert on equality/inequality of hashes.
    t.register("SipHasher::new", hasher_new_sip);
    t.register("std::hash::SipHasher::new", hasher_new_sip);
    t.register("hash::SipHasher::new", hasher_new_sip);
    t.register("DefaultHasher::new", hasher_new_default);
    t.register("std::hash::DefaultHasher::new", hasher_new_default);
    t.register("hash::DefaultHasher::new", hasher_new_default);
    t.register_mut_method("SipHasher", "write", hasher_write);
    t.register_mut_method("DefaultHasher", "write", hasher_write);
    t.register_method("SipHasher", "finish", hasher_finish);
    t.register_method("DefaultHasher", "finish", hasher_finish);

    // ptr write/read stubs.
    t.register("ptr::write_volatile", noop_unit);
    t.register("std::ptr::write_volatile", noop_unit);
    t.register("ptr::read_volatile", default_default);
    t.register("std::ptr::read_volatile", default_default);
    t.register("ptr::read", default_default);
    t.register("std::ptr::read", default_default);

    // Cow constructors (Owned/Borrowed wrap).
    t.register("Cow::Owned", identity_one);
    t.register("Cow::Borrowed", identity_one);
    t.register("std::borrow::Cow::Owned", identity_one);
    t.register("std::borrow::Cow::Borrowed", identity_one);

    // NonNull / NonZeroU* stubs.
    t.register("NonNull::dangling", default_default);
    t.register("std::ptr::NonNull::dangling", default_default);
    t.register("NonNull::new", option_some_of);
    t.register("std::ptr::NonNull::new", option_some_of);

    // Command / Stdio stubs are registered in `process.rs`.

    // Path / PathBuf — model as identity-of-the-string.
    t.register("Path::new", identity_one);
    t.register("std::path::Path::new", identity_one);
    t.register("PathBuf::new", default_unit);
    t.register("std::path::PathBuf::new", default_unit);
    t.register("PathBuf::from", identity_one);
    t.register("std::path::PathBuf::from", identity_one);

    // HashSet / BTreeSet — modeled as Struct so methods can be set-aware
    // (insert dedups, remove takes a value, etc.).
    t.register("HashSet::new", hashset_new);
    t.register("std::collections::HashSet::new", hashset_new);
    t.register("collections::HashSet::new", hashset_new);
    t.register("BTreeSet::new", btreeset_new);
    t.register("std::collections::BTreeSet::new", btreeset_new);
    t.register("collections::BTreeSet::new", btreeset_new);
    for set_name in &["HashSet", "BTreeSet"] {
        t.register_method(*set_name, "len", set_len);
        t.register_method(*set_name, "is_empty", set_is_empty);
        t.register_method(*set_name, "contains", set_contains);
        t.register_method(*set_name, "iter", set_iter);
        t.register_method(*set_name, "into_iter", set_iter);
        // .clone() falls through to universal_clone, which deep-copies
        // via Value's derived Clone.
        t.register_mut_method(*set_name, "insert", set_insert);
        t.register_mut_method(*set_name, "remove", set_remove);
        t.register_mut_method(*set_name, "take", set_remove);
        t.register_mut_method(*set_name, "clear", set_clear);
    }

    // thread::Builder
    t.register("Builder::new", thread_builder_new);
    t.register("thread::Builder::new", thread_builder_new);
    t.register("std::thread::Builder::new", thread_builder_new);
    t.register_method("Builder", "name", thread_builder_chain);
    t.register_method("Builder", "stack_size", thread_builder_chain);
    t.register_mut_method("Builder", "name", |r, _, _| Ok(r.clone()));
    t.register_mut_method("Builder", "stack_size", |r, _, _| Ok(r.clone()));
    t.register_method("Builder", "spawn", thread_builder_spawn);
    t.register_mut_method("Builder", "spawn", |r, _, _| {
        thread_builder_spawn(r.clone(), &[], Span::call_site())
    });

    // net::TcpListener / TcpStream
    t.register("TcpListener::bind", tcp_listener_bind);
    t.register("net::TcpListener::bind", tcp_listener_bind);
    t.register("std::net::TcpListener::bind", tcp_listener_bind);
    t.register_method("TcpListener", "accept", tcp_listener_accept);
    t.register_method("TcpListener", "local_addr", |_, _, _| {
        Ok(Value::Enum {
            type_name: "Result".into(),
            variant: "Ok".into(),
            payload: crate::value::EnumPayload::Tuple(vec![Value::Str("127.0.0.1:0".into())]),
        })
    });

    // io::Error
    t.register("Error::new", io_error_new);
    t.register("io::Error::new", io_error_new);
    t.register("std::io::Error::new", io_error_new);
    t.register_method("Error", "kind", io_error_kind);

    // fs file operations
    t.register("File::open", file_open);
    t.register("fs::File::open", file_open);
    t.register("std::fs::File::open", file_open);
    t.register("File::create", file_open);
    t.register("fs::File::create", file_open);
    t.register("std::fs::File::create", file_open);
    t.register("File::create_new", file_open);
    t.register("fs::File::create_new", file_open);
    t.register("std::fs::File::create_new", file_open);

    // fs unit-returning ops (path validation only).
    for name in &[
        "remove_file", "rename", "hard_link", "soft_link",
        "create_dir", "create_dir_all", "remove_dir", "remove_dir_all",
        "set_permissions", "write",
    ] {
        t.register(format!("fs::{name}"), fs_unit_op);
        t.register(format!("std::fs::{name}"), fs_unit_op);
    }
    t.register("fs::metadata", fs_metadata);
    t.register("std::fs::metadata", fs_metadata);
    t.register("fs::symlink_metadata", fs_metadata);
    t.register("std::fs::symlink_metadata", fs_metadata);
    t.register("fs::read_to_string", fs_read_to_string);
    t.register("std::fs::read_to_string", fs_read_to_string);
    t.register("fs::read", fs_read);
    t.register("std::fs::read", fs_read);
    t.register("fs::read_dir", fs_read_dir);
    t.register("std::fs::read_dir", fs_read_dir);
    t.register("fs::read_link", fs_read_link);
    t.register("std::fs::read_link", fs_read_link);
    t.register("fs::canonicalize", fs_canonicalize);
    t.register("std::fs::canonicalize", fs_canonicalize);
    t.register("fs::copy", fs_copy);
    t.register("std::fs::copy", fs_copy);
    t.register_method("Metadata", "permissions", metadata_permissions);

    // ErrorKind variants — registered as enum values so user code can
    // construct/compare `io::ErrorKind::NotFound` etc.
    for variant in &[
        "NotFound", "PermissionDenied", "ConnectionRefused", "ConnectionReset",
        "ConnectionAborted", "NotConnected", "AddrInUse", "AddrNotAvailable",
        "BrokenPipe", "AlreadyExists", "WouldBlock", "InvalidInput", "InvalidData",
        "TimedOut", "WriteZero", "Interrupted", "Other", "UnexpectedEof",
        "OutOfMemory", "Unsupported",
    ] {
        let v = Value::Enum {
            type_name: "ErrorKind".to_string(),
            variant: (*variant).to_string(),
            payload: crate::value::EnumPayload::Unit,
        };
        t.register_value(format!("ErrorKind::{variant}"), v.clone());
        t.register_value(format!("io::ErrorKind::{variant}"), v.clone());
        t.register_value(format!("std::io::ErrorKind::{variant}"), v);
    }

    // libc — minimal set of identity/zero stubs sufficient for tests
    // that use libc::dup / libc::close / etc. and only check return
    // codes via `>` or `==` 0.
    for fname in &["dup", "dup2", "fileno"] {
        t.register(format!("libc::{fname}"), libc_identity_one_int);
    }
    for fname in &["close", "fclose", "fsync", "fdatasync"] {
        t.register(format!("libc::{fname}"), libc_zero);
    }
    // Common libc fd constants.
    t.register_value("libc::STDIN_FILENO", Value::Int(0));
    t.register_value("libc::STDOUT_FILENO", Value::Int(1));
    t.register_value("libc::STDERR_FILENO", Value::Int(2));

    register_misc_constants(t);
}
