use std::collections::HashMap;

use proc_macro2::Span;

use crate::interp::Result;
use crate::value::Value;

mod cell;
mod char;
mod float;
pub mod int;
mod iter;
mod map;
mod misc;
mod mpsc;
mod option;
mod process;
mod range;
mod result;
mod string;
mod vec;

pub use iter::iter_materialize;

/// A built-in function override. Looked up by the full `::`-joined path of
/// the call site before falling back to interpreted user code. Use these
/// for stdlib functions that are impossible (system calls, intrinsics) or
/// undesirable (large transitive deps) to interpret.
pub type Builtin = fn(&[Value], Span) -> Result<Value>;

/// Method-builtin: receives the unboxed receiver by value plus call args.
pub type MethodBuiltin = fn(Value, &[Value], Span) -> Result<Value>;

/// Mutating method-builtin: receives `&mut` to the receiver so it can
/// mutate the underlying storage. Requires the call site to be an lvalue.
pub type MutMethodBuiltin = fn(&mut Value, &[Value], Span) -> Result<Value>;

pub struct BuiltinTable {
    funcs: HashMap<String, Builtin>,
    /// Values reachable by canonical `::`-joined path. Used for stdlib
    /// constants like `i32::MAX` that appear as expressions in tests.
    values: HashMap<String, Value>,
    /// Read-only methods keyed `(type_name, method_name)`. Use the
    /// pseudo-type `"*"` to register a method available on every type
    /// (e.g. `to_string`).
    methods: HashMap<(String, String), MethodBuiltin>,
    /// Mutating methods, same keying.
    mut_methods: HashMap<(String, String), MutMethodBuiltin>,
}

impl Default for BuiltinTable {
    fn default() -> Self {
        let mut t = Self {
            funcs: HashMap::new(),
            values: HashMap::new(),
            methods: HashMap::new(),
            mut_methods: HashMap::new(),
        };
        // `misc` registers `*::to_string` / `*::clone`, which other domains
        // override for their concrete receiver types — register it first
        // so the per-type entries take precedence on insert.
        misc::register(&mut t);
        option::register(&mut t);
        result::register(&mut t);
        vec::register(&mut t);
        map::register(&mut t);
        string::register(&mut t);
        int::register(&mut t);
        float::register(&mut t);
        char::register(&mut t);
        cell::register(&mut t);
        mpsc::register(&mut t);
        iter::register(&mut t);
        range::register(&mut t);
        process::register(&mut t);
        t
    }
}

impl BuiltinTable {
    pub fn register(&mut self, path: impl Into<String>, f: Builtin) {
        self.funcs.insert(path.into(), f);
    }

    pub fn register_value(&mut self, path: impl Into<String>, v: Value) {
        self.values.insert(path.into(), v);
    }

    pub fn register_method(
        &mut self,
        type_name: impl Into<String>,
        method: impl Into<String>,
        f: MethodBuiltin,
    ) {
        self.methods.insert((type_name.into(), method.into()), f);
    }

    pub fn register_mut_method(
        &mut self,
        type_name: impl Into<String>,
        method: impl Into<String>,
        f: MutMethodBuiltin,
    ) {
        self.mut_methods
            .insert((type_name.into(), method.into()), f);
    }

    pub fn get(&self, path: &str) -> Option<Builtin> {
        self.funcs.get(path).copied()
    }

    pub fn get_value(&self, path: &str) -> Option<&Value> {
        self.values.get(path)
    }

    /// Iterate over all registered free-function builtin paths. Used by
    /// `use foo::*` glob expansion to find every builtin matching the
    /// imported prefix.
    pub fn func_keys(&self) -> impl Iterator<Item = &String> {
        self.funcs.keys()
    }

    /// Iterate over all registered builtin value paths. Used by glob use.
    pub fn value_keys(&self) -> impl Iterator<Item = &String> {
        self.values.keys()
    }

    /// Looks up a read-only method-builtin for `type_name` first, then
    /// falls back to the universal `"*"` table.
    pub fn get_method(&self, type_name: &str, method: &str) -> Option<MethodBuiltin> {
        self.methods
            .get(&(type_name.into(), method.into()))
            .or_else(|| self.methods.get(&("*".into(), method.into())))
            .copied()
    }

    pub fn get_mut_method(&self, type_name: &str, method: &str) -> Option<MutMethodBuiltin> {
        self.mut_methods
            .get(&(type_name.into(), method.into()))
            .or_else(|| self.mut_methods.get(&("*".into(), method.into())))
            .copied()
    }

    /// True iff some type has registered `method` as a mutating builtin.
    /// Used by `eval_method_call`'s `(*x).meth()` fast path to decide
    /// whether speculatively calling `DerefMut::deref_mut` is safe.
    pub fn is_any_mut_method(&self, method: &str) -> bool {
        self.mut_methods.keys().any(|(_, m)| m == method)
    }

    /// True iff some type has registered `method` as a read-only builtin.
    /// Used together with `is_any_mut_method` to detect names that have
    /// *both* shapes (in which case the fast path can't safely fire).
    pub fn is_any_method(&self, method: &str) -> bool {
        self.methods.keys().any(|(_, m)| m == method)
    }
}
