use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use syn::ExprClosure;

#[derive(Debug, Clone)]
pub enum Value {
    Unit,
    Int(i64),
    Float(f64),
    Bool(bool),
    Char(char),
    Str(String),
    ByteStr(Vec<u8>),
    Struct {
        name: String,
        fields: BTreeMap<String, Value>,
        /// Per-instance const-generic arguments: `Foo::<5>` stores
        /// `{"N": 5}` here. Empty for non-generic structs. Methods on
        /// the instance bind these names in their local scope so
        /// `fn get(&self) -> usize { N }` returns the instance's N.
        generic_args: BTreeMap<String, Value>,
    },
    Tuple(Vec<Value>),
    /// Used for both `[T; N]` arrays and `Vec<T>` — our model erases that
    /// distinction since neither owns memory in any meaningful way here.
    Vec(Vec<Value>),
    /// Used for `HashMap<K, V>` and `BTreeMap<K, V>`. Backed by a real
    /// `std::collections::HashMap<Value, Value>` so `get`/`insert`/
    /// `contains_key` are O(1) via `Value`'s `Hash` + `Eq` impls
    /// (which mirror `values_equal`). Wrapped in `Rc` so read-method
    /// dispatch (which clones the receiver) is O(1); mutations use
    /// `Rc::make_mut` which clones lazily only when the map is actually
    /// shared, preserving Rust's deep-copy `.clone()` semantics: a
    /// post-clone mutation on one side doesn't affect the other.
    Map(Rc<HashMap<Value, Value>>),
    /// Represents `start..end`, `start..=end`, `..end`, `start..`, and `..`.
    /// Endpoints are `Option<Box<Value>>` so we can model unbounded
    /// (`None`) and non-integer (`Float`, struct, etc.) ranges. Iteration
    /// paths still require both endpoints to be `Some(Value::Int(_))`.
    Range {
        start: Option<Box<Value>>,
        end: Option<Box<Value>>,
        inclusive: bool,
    },
    Boxed(Box<Value>),
    /// First-class closure value. `expr` is the parsed `|args| body` form;
    /// `captures` is a snapshot of the defining scope (move-style — we
    /// don't model reference captures).
    Closure {
        expr: Rc<ExprClosure>,
        captures: Rc<HashMap<String, Value>>,
    },
    /// Bare function name captured as a value (`let f = foo;`). Calls
    /// dispatch through `Interpreter::functions[name]`. Two `FunctionPtr`s
    /// compare equal iff their names match.
    FunctionPtr(String),
    /// Shared interior-mutable cell. Used for `Cell<T>` and `RefCell<T>`
    /// (we don't enforce borrow semantics). `.set` / `.replace` mutate
    /// the inner value in place; clones of the value share state.
    Cell(Rc<RefCell<Value>>),
    /// Borrowed reference (`&T` or `&mut T`). Produced by `&x` / `&mut x`
    /// when the operand is a place expression: the source slot is
    /// promoted to share an `Rc<RefCell<…>>` cell with the reference,
    /// so mutations through the reference flow back to the source.
    /// References auto-deref everywhere a value's shape is inspected.
    Ref(Rc<RefCell<Value>>),
    /// `std::rc::Rc<T>` — owning shared pointer. Cloning bumps the
    /// refcount; the inner value's `Drop` fires when the last `Rc` is
    /// released.
    Rc(Rc<RefCell<Value>>),
    /// `std::sync::Arc<T>` — same internals as `Rc` in our
    /// single-threaded model, but a distinct variant so type-name
    /// dispatch and (eventually) thread semantics can diverge.
    Arc(Rc<RefCell<Value>>),
    /// `mpsc::Sender<T>` half. Shares a queue with the matching receiver.
    ChannelSender(Rc<RefCell<VecDeque<Value>>>),
    /// `mpsc::Receiver<T>` half. Shares a queue with the matching sender.
    ChannelReceiver(Rc<RefCell<VecDeque<Value>>>),
    /// Result of `thread::spawn` — in our single-threaded model the
    /// closure runs synchronously and the result is captured here.
    JoinHandle(Box<Value>),
    /// Enum variant value. `type_name` is the enum (`"Option"`),
    /// `variant` is the constructor (`"Some"`), and `payload` carries the
    /// data — none for unit variants, ordered values for tuple variants,
    /// named values for struct variants.
    Enum {
        type_name: String,
        variant: String,
        payload: EnumPayload,
    },
    /// `HashSet<T>` / `BTreeSet<T>` — O(1) contains/insert via Value's
    /// `Hash` + `Eq` (which mirror `values_equal`). Type-name dispatch
    /// goes through the `name` field. Wrapped in `Rc` so read-method
    /// dispatch (which clones the receiver) is O(1); mutations use
    /// `Rc::make_mut` which clones lazily only when the set is actually
    /// shared, preserving Rust's deep-copy `.clone()` semantics: a
    /// post-clone mutation on one side doesn't affect the other.
    Set {
        name: String,
        items: Rc<std::collections::HashSet<Value>>,
    },
    /// Lazy iterator: a shared snapshot of the source's items plus a
    /// per-clone cursor. `Rc<Vec<…>>` makes a fresh `iter()` call O(1)
    /// (just bumps a refcount); `idx` advances on each `.next()`. Clone
    /// gives an independent cursor over the same snapshot (matches
    /// real `Iterator`-clone semantics).
    Iter {
        items: Rc<Vec<Value>>,
        idx: usize,
    },
    /// Lazy iterator over a `HashSet` snapshot. Holding the original
    /// `Rc<HashSet>` lets `set.iter().next()` skip materialising the
    /// whole set into a Vec — critical for tests that flood-fill a
    /// set with thousands of items and pick one element per iteration.
    /// `idx` is the count of items already yielded; iteration order is
    /// determined by `HashSet::iter()` on the snapshot (deterministic
    /// for an unchanged set, undefined across mutations — but the
    /// snapshot can't be mutated since the Set drops its handle).
    SetIter {
        items: Rc<std::collections::HashSet<Value>>,
        idx: usize,
    },
}

#[derive(Debug, Clone)]
pub enum EnumPayload {
    Unit,
    Tuple(Vec<Value>),
    Struct(BTreeMap<String, Value>),
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Unit => write!(f, "()"),
            Value::Int(n) => write!(f, "{n}"),
            Value::Float(x) => write!(f, "{x}"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Char(c) => write!(f, "{c}"),
            Value::Str(s) => write!(f, "{s}"),
            Value::ByteStr(bytes) => {
                // No `Display` for `&[u8]` in real Rust; pick the
                // `Debug`-flavoured `b"..."` form so this is at least
                // recognisable when it accidentally hits a format string.
                write!(f, "b\"")?;
                for &byte in bytes {
                    if byte.is_ascii_graphic() || byte == b' ' {
                        write!(f, "{}", byte as char)?;
                    } else {
                        write!(f, "\\x{byte:02x}")?;
                    }
                }
                write!(f, "\"")
            }
            Value::Struct { name, fields, .. } => {
                if fields.is_empty() {
                    // Empty struct (unit-like or `struct S {}`): print only
                    // the name, matching real Rust's derived `Debug`.
                    return write!(f, "{name}");
                }
                // Tuple-struct shape: keys "0".."len-1". Render `Foo(a, b)`.
                let is_tuple_struct =
                    (0..fields.len()).all(|i| fields.contains_key(&i.to_string()));
                if is_tuple_struct {
                    write!(f, "{name}(")?;
                    for i in 0..fields.len() {
                        if i > 0 {
                            write!(f, ", ")?;
                        }
                        write!(f, "{}", fields[&i.to_string()])?;
                    }
                    return write!(f, ")");
                }
                write!(f, "{name} {{ ")?;
                for (i, (k, v)) in fields.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                write!(f, " }}")
            }
            Value::Tuple(elems) => {
                write!(f, "(")?;
                for (i, v) in elems.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{v}")?;
                }
                // Singleton tuples render with trailing comma to match
                // Rust's `Debug` output and distinguish them from `(expr)`.
                if elems.len() == 1 {
                    write!(f, ",")?;
                }
                write!(f, ")")
            }
            Value::Vec(elems) => {
                write!(f, "[")?;
                for (i, v) in elems.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{v}")?;
                }
                write!(f, "]")
            }
            Value::Map(entries) => {
                write!(f, "{{")?;
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                write!(f, "}}")
            }
            Value::Range {
                start,
                end,
                inclusive,
            } => {
                if let Some(s) = start {
                    write!(f, "{s}")?;
                }
                if *inclusive {
                    write!(f, "..=")?;
                } else {
                    write!(f, "..")?;
                }
                if let Some(e) = end {
                    write!(f, "{e}")?;
                }
                Ok(())
            }
            // `Display` for `Box<T>` in real Rust forwards to `T::fmt`.
            Value::Boxed(inner) => write!(f, "{inner}"),
            Value::Closure { .. } => write!(f, "<closure>"),
            Value::FunctionPtr(name) => write!(f, "<fn {name}>"),
            Value::Cell(rc) => write!(f, "{}", rc.borrow()),
            Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) => write!(f, "{}", rc.borrow()),
            Value::ChannelSender(_) => write!(f, "<Sender>"),
            Value::ChannelReceiver(_) => write!(f, "<Receiver>"),
            Value::JoinHandle(v) => write!(f, "<JoinHandle {v}>"),
            Value::Enum {
                variant, payload, ..
            } => match payload {
                EnumPayload::Unit => write!(f, "{variant}"),
                EnumPayload::Tuple(elems) => {
                    if elems.is_empty() {
                        return write!(f, "{variant}");
                    }
                    write!(f, "{variant}(")?;
                    for (i, v) in elems.iter().enumerate() {
                        if i > 0 {
                            write!(f, ", ")?;
                        }
                        write!(f, "{v}")?;
                    }
                    write!(f, ")")
                }
                EnumPayload::Struct(fields) => {
                    if fields.is_empty() {
                        return write!(f, "{variant}");
                    }
                    write!(f, "{variant} {{ ")?;
                    for (i, (k, v)) in fields.iter().enumerate() {
                        if i > 0 {
                            write!(f, ", ")?;
                        }
                        write!(f, "{k}: {v}")?;
                    }
                    write!(f, " }}")
                }
            },
            Value::Set { items, .. } => {
                write!(f, "{{")?;
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{v}")?;
                }
                write!(f, "}}")
            }
            Value::Iter { items, idx } => {
                write!(f, "<iter @ {}/{}>", idx, items.len())
            }
            Value::SetIter { items, idx } => {
                write!(f, "<set-iter @ {}/{}>", idx, items.len())
            }
        }
    }
}

impl Value {
    /// Peel any `Boxed` / `Ref` / `Rc` / `Arc` wrappers off a value.
    /// Mimics how `Deref` coercion auto-derefs `Box<T>` / `&T` /
    /// `Rc<T>` through to `T` for things like field access and method
    /// dispatch.
    pub fn unbox(self) -> Value {
        let mut v = self;
        loop {
            v = match v {
                Value::Boxed(inner) => *inner,
                Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) => rc.borrow().clone(),
                other => return other,
            };
        }
    }
}

/// Mutable counterpart of `Value::unbox`: peel off layers of `Boxed` so
/// `*b` style assignment can reach the wrapped value through any number
/// of box wrappers. Note: does NOT peel `Ref`/`Rc`/`Arc` — those wrap an
/// `Rc<RefCell<…>>` and we can't return a `&mut Value` across the
/// `RefCell` boundary. Callers that need to mutate through a `Ref` use
/// `with_lvalue_mut` which handles the cell-walking.
pub fn unbox_mut(v: &mut Value) -> &mut Value {
    match v {
        Value::Boxed(inner) => unbox_mut(inner.as_mut()),
        other => other,
    }
}

/// Pick a reasonable default Value for `mem::take`. Real Rust uses
/// `Default::default()`; we approximate by inspecting the current value.
pub fn default_value_for(v: &Value) -> Value {
    match v {
        Value::Int(_) => Value::Int(0),
        Value::Float(_) => Value::Float(0.0),
        Value::Bool(_) => Value::Bool(false),
        Value::Char(_) => Value::Char('\0'),
        Value::Str(_) => Value::Str(String::new()),
        Value::ByteStr(_) => Value::ByteStr(Vec::new()),
        Value::Vec(_) => Value::Vec(Vec::new()),
        Value::Map(_) => Value::Map(Rc::new(HashMap::new())),
        Value::Enum { type_name, .. } if type_name == "Option" => Value::Enum {
            type_name: "Option".into(),
            variant: "None".into(),
            payload: EnumPayload::Unit,
        },
        _ => Value::Unit,
    }
}

// `==` on Value matches the interpreter's equivalence model: peels
// reference/box wrappers, accepts ByteStr ↔ Vec<Int(byte)>, and treats
// floats with their `partial_cmp` semantics. `Eq` is asserted (even
// though NaN is non-reflexive in IEEE 754) so Value can be used as a
// HashSet/HashMap key — Hash canonicalises NaN to a single bit pattern
// so the Eq/Hash contract holds.
impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        values_equal(self, other)
    }
}
impl Eq for Value {}

impl PartialEq for EnumPayload {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (EnumPayload::Unit, EnumPayload::Unit) => true,
            (EnumPayload::Tuple(a), EnumPayload::Tuple(b)) => {
                a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| values_equal(x, y))
            }
            (EnumPayload::Struct(a), EnumPayload::Struct(b)) => {
                a.len() == b.len()
                    && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| values_equal(v, w)))
            }
            _ => false,
        }
    }
}
impl Eq for EnumPayload {}

/// Canonical hash for a Value, consistent with `values_equal`.
///
/// Equivalence classes that must hash the same:
/// - `Ref(rc) ≡ Rc(rc) ≡ Arc(rc) ≡ Boxed(_)` ≡ inner
/// - `ByteStr(b)` ≡ `Vec(v)` where every v[i] is `Int(byte)` in 0..256
/// - `+0.0` ≡ `-0.0`; all NaN bit patterns hash to a single value
fn vec_as_bytes(v: &[Value]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(v.len());
    for x in v {
        match x {
            Value::Int(n) if *n >= 0 && *n < 256 => out.push(*n as u8),
            _ => return None,
        }
    }
    Some(out)
}

impl Hash for Value {
    fn hash<H: Hasher>(&self, state: &mut H) {
        // Peel wrappers — they don't participate in equality, so they
        // shouldn't participate in hashing either.
        match self {
            Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) | Value::Cell(rc) => {
                rc.borrow().hash(state);
                return;
            }
            Value::Boxed(inner) => {
                inner.hash(state);
                return;
            }
            _ => {}
        }
        // A "kind" tag chosen so that ByteStr and a byte-shaped Vec hash
        // with the same prefix — they need to land in the same bucket.
        match self {
            Value::Unit => 0u8.hash(state),
            Value::Int(n) => {
                1u8.hash(state);
                n.hash(state);
            }
            Value::Float(f) => {
                2u8.hash(state);
                let bits = if f.is_nan() {
                    // All NaNs hash to a single canonical pattern.
                    0x7ff8_0000_0000_0001u64
                } else if *f == 0.0 {
                    // +0.0 == -0.0
                    0
                } else {
                    f.to_bits()
                };
                bits.hash(state);
            }
            Value::Bool(b) => {
                3u8.hash(state);
                b.hash(state);
            }
            Value::Char(c) => {
                4u8.hash(state);
                c.hash(state);
            }
            Value::Str(s) => {
                5u8.hash(state);
                s.hash(state);
            }
            Value::ByteStr(bs) => {
                6u8.hash(state); // shared with byte-shaped Vec below
                bs.hash(state);
            }
            Value::Vec(v) => {
                if let Some(bs) = vec_as_bytes(v) {
                    6u8.hash(state); // ByteStr-compatible
                    bs.hash(state);
                } else {
                    7u8.hash(state);
                    v.len().hash(state);
                    for elt in v {
                        elt.hash(state);
                    }
                }
            }
            Value::Tuple(v) => {
                8u8.hash(state);
                v.len().hash(state);
                for elt in v {
                    elt.hash(state);
                }
            }
            Value::Struct { name, fields, .. } => {
                9u8.hash(state);
                name.hash(state);
                // BTreeMap iterates in sorted key order — deterministic.
                fields.len().hash(state);
                for (k, v) in fields {
                    k.hash(state);
                    v.hash(state);
                }
            }
            Value::Enum { type_name, variant, payload } => {
                10u8.hash(state);
                type_name.hash(state);
                variant.hash(state);
                match payload {
                    EnumPayload::Unit => 0u8.hash(state),
                    EnumPayload::Tuple(v) => {
                        1u8.hash(state);
                        v.len().hash(state);
                        for elt in v {
                            elt.hash(state);
                        }
                    }
                    EnumPayload::Struct(fields) => {
                        2u8.hash(state);
                        fields.len().hash(state);
                        for (k, v) in fields {
                            k.hash(state);
                            v.hash(state);
                        }
                    }
                }
            }
            Value::Map(entries) => {
                11u8.hash(state);
                // Map equality is order-independent, so sum per-entry
                // hashes (addition is commutative).
                let mut acc: u64 = 0;
                for (k, v) in entries.iter() {
                    let mut h = std::hash::DefaultHasher::new();
                    k.hash(&mut h);
                    v.hash(&mut h);
                    acc = acc.wrapping_add(h.finish());
                }
                entries.len().hash(state);
                acc.hash(state);
            }
            Value::Range { start, end, inclusive } => {
                12u8.hash(state);
                start.hash(state);
                end.hash(state);
                inclusive.hash(state);
            }
            Value::Closure { .. } => {
                13u8.hash(state);
            }
            Value::FunctionPtr(n) => {
                14u8.hash(state);
                n.hash(state);
            }
            Value::ChannelSender(_) => 15u8.hash(state),
            Value::ChannelReceiver(_) => 16u8.hash(state),
            Value::JoinHandle(_) => 17u8.hash(state),
            Value::Set { name, items } => {
                18u8.hash(state);
                name.hash(state);
                // Set equality is order-independent — commutative hash.
                let mut acc: u64 = 0;
                for v in items.iter() {
                    let mut h = std::hash::DefaultHasher::new();
                    v.hash(&mut h);
                    acc = acc.wrapping_add(h.finish());
                }
                items.len().hash(state);
                acc.hash(state);
            }
            Value::Iter { items, idx } => {
                19u8.hash(state);
                // Hash the remaining tail in order.
                let len = items.len();
                (len - *idx).hash(state);
                for v in &items[*idx..] {
                    v.hash(state);
                }
            }
            Value::SetIter { items, idx } => {
                19u8.hash(state);
                // Hash the remaining tail in iteration order (matches
                // `Iter` so an equality-converted snapshot would round
                // trip if anyone ever needs it).
                (items.len() - *idx).hash(state);
                for v in items.iter().skip(*idx) {
                    v.hash(state);
                }
            }
            // Unreachable: wrappers were already handled at the top.
            Value::Ref(_)
            | Value::Rc(_)
            | Value::Arc(_)
            | Value::Cell(_)
            | Value::Boxed(_) => unreachable!(),
        }
    }
}

/// Equality that crosses ByteStr / Vec<Int> and a few other equivalent
/// shapes (mostly to handle Rust's various string/byte slice types).
/// Auto-derefs through `Box`/`Ref`/`Rc`/`Arc` so `&x == y` etc. work.
pub fn values_equal(a: &Value, b: &Value) -> bool {
    // Self-referential pointers (e.g. `static mut S: *const u8 =
    // &S as ...`) would otherwise recurse forever — short-circuit when
    // both sides are the same shared cell. Two distinct `Ref`s with
    // equal contents still go through structural comparison below.
    if let (
        Value::Ref(a_rc) | Value::Rc(a_rc) | Value::Arc(a_rc),
        Value::Ref(b_rc) | Value::Rc(b_rc) | Value::Arc(b_rc),
    ) = (a, b)
    {
        if Rc::ptr_eq(a_rc, b_rc) {
            return true;
        }
    }
    if let Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) = a {
        return values_equal(&rc.borrow(), b);
    }
    if let Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) = b {
        return values_equal(a, &rc.borrow());
    }
    if let Value::Boxed(inner) = a {
        return values_equal(inner, b);
    }
    if let Value::Boxed(inner) = b {
        return values_equal(a, inner);
    }
    match (a, b) {
        (Value::ByteStr(bs), Value::Vec(v)) | (Value::Vec(v), Value::ByteStr(bs)) => {
            if bs.len() != v.len() {
                return false;
            }
            for (b, x) in bs.iter().zip(v.iter()) {
                match x {
                    Value::Int(n) if *n as i64 == *b as i64 => continue,
                    _ => return false,
                }
            }
            true
        }
        // Recurse into composite values so nested Refs (e.g.
        // `Some(&v) == Some(v)`) compare correctly.
        (Value::Tuple(x), Value::Tuple(y)) | (Value::Vec(x), Value::Vec(y)) => {
            x.len() == y.len() && x.iter().zip(y.iter()).all(|(a, b)| values_equal(a, b))
        }
        (
            Value::Struct { name: n1, fields: f1, .. },
            Value::Struct { name: n2, fields: f2, .. },
        ) => {
            n1 == n2
                && f1.len() == f2.len()
                && f1.iter().all(|(k, v)| f2.get(k).is_some_and(|w| values_equal(v, w)))
        }
        (
            Value::Enum { type_name: t1, variant: v1, payload: p1 },
            Value::Enum { type_name: t2, variant: v2, payload: p2 },
        ) => {
            t1 == t2 && v1 == v2 && match (p1, p2) {
                (EnumPayload::Unit, EnumPayload::Unit) => true,
                (EnumPayload::Tuple(a), EnumPayload::Tuple(b)) => {
                    a.len() == b.len()
                        && a.iter().zip(b.iter()).all(|(x, y)| values_equal(x, y))
                }
                (EnumPayload::Struct(a), EnumPayload::Struct(b)) => {
                    a.len() == b.len()
                        && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| values_equal(v, w)))
                }
                _ => false,
            }
        }
        // Map equality is order-independent on entries: same length and
        // every entry in `a` has a values_equal counterpart in `b`.
        (Value::Map(ea), Value::Map(eb)) => {
            ea.len() == eb.len()
                && ea.iter().all(|(k, v)| {
                    eb.iter()
                        .any(|(k2, v2)| values_equal(k, k2) && values_equal(v, v2))
                })
        }
        (Value::Unit, Value::Unit) => true,
        (Value::Int(x), Value::Int(y)) => x == y,
        // Float `==` follows IEEE: NaN != NaN. This matches what real
        // Rust does for `f64: PartialEq`, and tests rely on it. NB:
        // this breaks the Hash↔Eq contract for NaN keys in
        // HashSet/HashMap — Rust avoids the conflict by making f64
        // `!Eq`, but our `Value: Eq` is one trait so we get IEEE
        // semantics for `==` and accept that NaN keys are unsafe.
        (Value::Float(x), Value::Float(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Char(x), Value::Char(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::ByteStr(x), Value::ByteStr(y)) => x == y,
        (Value::FunctionPtr(x), Value::FunctionPtr(y)) => x == y,
        (Value::Range { start: s1, end: e1, inclusive: i1 },
         Value::Range { start: s2, end: e2, inclusive: i2 }) => {
            s1 == s2 && e1 == e2 && i1 == i2
        }
        // Closures, channels, cells, join handles: identity-based at best.
        // We don't try to compare them — treat as never equal.
        _ => false,
    }
}

pub fn structurally_comparable(a: &Value, b: &Value) -> bool {
    matches!(
        (a, b),
        (Value::Vec(_), Value::Vec(_))
            | (Value::Tuple(_), Value::Tuple(_))
            | (Value::Struct { .. }, Value::Struct { .. })
            | (Value::Enum { .. }, Value::Enum { .. })
    )
}

pub fn cmp_values(a: &Value, b: &Value) -> std::cmp::Ordering {
    partial_cmp_values(a, b).unwrap_or(std::cmp::Ordering::Equal)
}

pub fn partial_cmp_values(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering;
    // Peel reference/box wrappers — `&5 < &7` should compare as `5 < 7`.
    if let Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) = a {
        return partial_cmp_values(&rc.borrow(), b);
    }
    if let Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) = b {
        return partial_cmp_values(a, &rc.borrow());
    }
    if let Value::Boxed(inner) = a {
        return partial_cmp_values(inner, b);
    }
    if let Value::Boxed(inner) = b {
        return partial_cmp_values(a, inner);
    }
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Float(x), Value::Float(y)) => x.partial_cmp(y),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        (Value::Char(x), Value::Char(y)) => Some(x.cmp(y)),
        (Value::Str(x), Value::Str(y)) => Some(x.cmp(y)),
        (Value::Tuple(x), Value::Tuple(y)) | (Value::Vec(x), Value::Vec(y)) => {
            for (a, b) in x.iter().zip(y.iter()) {
                match partial_cmp_values(a, b)? {
                    Ordering::Equal => continue,
                    other => return Some(other),
                }
            }
            Some(x.len().cmp(&y.len()))
        }
        (
            Value::Struct {
                name: n1,
                fields: f1,
                ..
            },
            Value::Struct {
                name: n2,
                fields: f2,
                ..
            },
        ) if n1 == n2 => {
            // BTreeMap iteration is in key order — sorted lexicographically.
            // For comparison this is approximate but consistent. Walk fields
            // in tuple order if all keys are numeric, otherwise in BTreeMap
            // order.
            let all_numeric =
                !f1.is_empty() && (0..f1.len()).all(|i| f1.contains_key(&i.to_string()));
            if all_numeric {
                for i in 0..f1.len() {
                    let k = i.to_string();
                    let x = f1.get(&k)?;
                    let y = f2.get(&k)?;
                    match partial_cmp_values(x, y)? {
                        Ordering::Equal => continue,
                        other => return Some(other),
                    }
                }
                return Some(Ordering::Equal);
            }
            for (k, x) in f1 {
                let y = f2.get(k)?;
                match partial_cmp_values(x, y)? {
                    Ordering::Equal => continue,
                    other => return Some(other),
                }
            }
            Some(Ordering::Equal)
        }
        (
            Value::Enum {
                type_name: t1,
                variant: v1,
                payload: p1,
            },
            Value::Enum {
                type_name: t2,
                variant: v2,
                payload: p2,
            },
        ) if t1 == t2 => {
            // Compare by variant name first (approximation of discriminant
            // order — accurate when variants are alphabetically ordered),
            // then by payload values for matching variants.
            match v1.cmp(v2) {
                Ordering::Equal => match (p1, p2) {
                    (EnumPayload::Unit, EnumPayload::Unit) => Some(Ordering::Equal),
                    (EnumPayload::Tuple(a), EnumPayload::Tuple(b)) => {
                        for (x, y) in a.iter().zip(b.iter()) {
                            match partial_cmp_values(x, y)? {
                                Ordering::Equal => continue,
                                other => return Some(other),
                            }
                        }
                        Some(a.len().cmp(&b.len()))
                    }
                    (EnumPayload::Struct(a), EnumPayload::Struct(b)) => {
                        for (k, x) in a {
                            let y = b.get(k)?;
                            match partial_cmp_values(x, y)? {
                                Ordering::Equal => continue,
                                other => return Some(other),
                            }
                        }
                        Some(Ordering::Equal)
                    }
                    _ => Some(Ordering::Equal),
                },
                other => Some(other),
            }
        }
        _ => Some(Ordering::Equal),
    }
}

pub fn value_type_name(v: &Value) -> Option<String> {
    match v {
        Value::Struct { name, .. } => Some(name.clone()),
        Value::Boxed(inner) => value_type_name(inner),
        // References auto-deref for type-name purposes — `r.method()`
        // where `r: &T` should dispatch as if calling on `T`.
        Value::Ref(rc) => value_type_name(&rc.borrow()),
        Value::Rc(_) => Some("Rc".to_string()),
        Value::Arc(_) => Some("Arc".to_string()),
        Value::Int(_) => Some("i64".to_string()),
        Value::Float(_) => Some("f64".to_string()),
        Value::Bool(_) => Some("bool".to_string()),
        Value::Char(_) => Some("char".to_string()),
        Value::Str(_) => Some("str".to_string()),
        Value::ByteStr(_) => Some("[u8]".to_string()),
        Value::Vec(_) => Some("Vec".to_string()),
        Value::Map(_) => Some("HashMap".to_string()),
        Value::Range { .. } => Some("Range".to_string()),
        Value::Enum { type_name, .. } => Some(type_name.clone()),
        Value::Cell(_) => Some("Cell".to_string()),
        Value::ChannelSender(_) => Some("Sender".to_string()),
        Value::ChannelReceiver(_) => Some("Receiver".to_string()),
        Value::JoinHandle(_) => Some("JoinHandle".to_string()),
        Value::Tuple(_) => Some("tuple".to_string()),
        Value::Unit => Some("()".to_string()),
        Value::Closure { .. } => Some("closure".to_string()),
        Value::FunctionPtr(_) => Some("fn".to_string()),
        Value::Set { name, .. } => Some(name.clone()),
        Value::Iter { .. } => Some("Iter".to_string()),
        Value::SetIter { .. } => Some("SetIter".to_string()),
    }
}
