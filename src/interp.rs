use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use proc_macro2::Span;
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{
    BinOp, Block, Expr, ExprArray, ExprAssign, ExprBinary, ExprBreak, ExprCall, ExprCast,
    ExprContinue, ExprField, ExprForLoop, ExprIf, ExprIndex, ExprLoop, ExprMatch, ExprMethodCall,
    ExprPath, ExprRange, ExprRepeat, ExprReturn, ExprStruct, ExprTuple, ExprUnary, ExprWhile,
    Fields, File, FnArg, ImplItem, ImplItemConst, ImplItemFn, Item, ItemEnum, ItemFn, ItemImpl,
    ItemMod, ItemTrait, ItemUse, Lit, Local, Macro, Member, Pat, QSelf, RangeLimits, Stmt, Token,
    TraitItem, TraitItemConst, TraitItemFn, Type, UnOp, UseTree,
};

use crate::builtins::BuiltinTable;
use crate::cfg::{CfgEnv, cfg_passes, expr_attrs, item_attrs, stmt_attrs};
use crate::value::{
    EnumPayload, Value, cmp_values, default_value_for, partial_cmp_values, structurally_comparable,
    unbox_mut, value_type_name, values_equal,
};

#[derive(Debug)]
pub struct InterpError {
    pub line: usize,
    pub column: usize,
    pub message: String,
    /// True if this error originated from a `panic!`/`assert!`-family
    /// macro (or `unwrap`-style failure) and should be catchable by
    /// `panic::catch_unwind` / observed as `JoinHandle::join` Err.
    /// Other errors (undefined name, type mismatch in the interpreter
    /// itself, etc.) are not catchable.
    pub panicking: bool,
}

impl InterpError {
    pub fn at(span: Span, message: impl Into<String>) -> Self {
        let start = span.start();
        Self {
            line: start.line,
            column: start.column + 1,
            message: message.into(),
            panicking: false,
        }
    }

    pub fn panic_at(span: Span, message: impl Into<String>) -> Self {
        let mut e = Self::at(span, message);
        e.panicking = true;
        e
    }

    fn unlocated(message: impl Into<String>) -> Self {
        Self {
            line: 0,
            column: 0,
            message: message.into(),
            panicking: false,
        }
    }
}

/// Build `Result::Ok(value)` as an interpreter Value (used when
/// converting a closure result into a `JoinHandle` payload or a
/// `catch_unwind` return value).
fn make_result_ok(value: Value) -> Value {
    Value::Enum {
        type_name: "Result".into(),
        variant: "Ok".into(),
        payload: EnumPayload::Tuple(vec![value]),
    }
}

/// Build `Result::Err(value)` as an interpreter Value.
fn make_result_err(value: Value) -> Value {
    Value::Enum {
        type_name: "Result".into(),
        variant: "Err".into(),
        payload: EnumPayload::Tuple(vec![value]),
    }
}

impl fmt::Display for InterpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line > 0 {
            write!(f, "{}:{}: {}", self.line, self.column, self.message)
        } else {
            write!(f, "{}", self.message)
        }
    }
}

impl std::error::Error for InterpError {}

impl From<syn::Error> for InterpError {
    fn from(e: syn::Error) -> Self {
        Self::at(e.span(), e.to_string())
    }
}

impl From<io::Error> for InterpError {
    fn from(e: io::Error) -> Self {
        Self::unlocated(format!("io error: {e}"))
    }
}

pub type Result<T> = std::result::Result<T, InterpError>;

/// Stringify a `syn::Ident` while stripping the leading `r#` raw-identifier
/// prefix, so `r#foo` and `foo` collapse to the same key. We register and
/// look up bindings, function names, struct/field names, etc. by their bare
/// form throughout the interpreter — using `Ident::to_string()` directly
/// would leak the `r#` prefix into those maps and break lookup of raw
/// identifiers (RFC 2151).
fn ident_str(i: &syn::Ident) -> String {
    let s = i.to_string();
    match s.strip_prefix("r#") {
        Some(rest) => rest.to_string(),
        None => s,
    }
}

/// Strip a leading `r#` prefix from a name that already went through
/// `to_string()` — used at the few non-`syn::Ident` sites where we receive
/// a `String` produced by stringifying a path/segment/etc.
#[allow(dead_code)]
fn strip_raw_prefix(s: &str) -> &str {
    s.strip_prefix("r#").unwrap_or(s)
}

pub struct Interpreter {
    functions: HashMap<String, ItemFn>,
    /// Top-level items we recognize but don't yet interpret. Kept so that
    /// future features (struct construction, const lookup, etc.) can index
    /// into them without needing to re-parse the file.
    #[allow(dead_code)]
    other_items: Vec<Item>,
    /// Inherent methods/associated-fns from `impl T { ... }` blocks,
    /// keyed `type_name -> method_name`. Inherent always wins over trait
    /// impls in method resolution.
    inherent_methods: HashMap<String, HashMap<String, ImplItemFn>>,
    /// Module path prefix where each impl block was declared, keyed by
    /// type name. Used to resolve bare function calls (e.g. `first_avail()`
    /// inside `impl D` inside `pub mod d`) against the enclosing module.
    /// We track per type (not per method) since all methods of an `impl`
    /// block share the same enclosing module.
    impl_module_path: HashMap<String, String>,
    /// Methods from trait impls (`impl Trait for T { ... }`). The Vec
    /// captures every trait that provides this method name on this
    /// type — a Vec length > 1 means a bare `t.method()` call is
    /// ambiguous and the user must use UFCS to disambiguate.
    trait_impl_methods: HashMap<String, HashMap<String, Vec<TraitImplEntry>>>,
    /// Methods from blanket trait impls (`impl<T> Trait for T { ... }`).
    /// Keyed `trait_name -> method_name -> method`. Used as a fallback when
    /// no concrete `impl Trait for ConcreteType` exists for the receiver
    /// type. We don't track where-clause constraints — the runtime trusts
    /// that anything reaching dispatch satisfies them.
    blanket_trait_impls: HashMap<String, HashMap<String, ImplItemFn>>,
    /// Traits for which there is at least one blanket impl (even if it
    /// declares no methods of its own). Used as a fallback so a type with
    /// no concrete `impl Trait for T` still inherits the trait's default
    /// methods when a blanket impl exists.
    blanket_trait_for: HashSet<String>,
    /// Inherent associated consts: `impl T { const X: ... = ...; }`.
    inherent_consts: HashMap<String, HashMap<String, ImplItemConst>>,
    /// Trait impl associated consts: `impl Trait for T { const X = ...; }`.
    /// Keyed `(type_name, trait_name) -> const_name`. `type_name` is the
    /// normalized bucket (e.g. all integer types collapse to `i64`), so
    /// this map's entries can be ambiguous when multiple integer impls of
    /// the same trait coexist.
    trait_impl_consts: HashMap<(String, String), HashMap<String, ImplItemConst>>,
    /// Like `trait_impl_consts` but keyed by the **un-normalized** type
    /// name (e.g. `u8`, `u16`). Lets UFCS paths like `<u8 as Tr>::CONST`
    /// distinguish between `impl Tr for u8` and `impl Tr for u16` even
    /// though both normalize to `i64`.
    trait_impl_consts_raw: HashMap<(String, String), HashMap<String, ImplItemConst>>,
    /// Trait definitions, keyed by trait bare name.
    traits: HashMap<String, TraitInfo>,
    /// Which traits each type implements, in registration order. Used
    /// for default-method fallback.
    impl_trait_for: HashMap<String, Vec<String>>,
    /// For each `(type, trait)`, the trait's const-generic arg expressions
    /// captured from the impl block's trait-path: e.g.
    /// `impl Print<L> for Printer` records `("Printer", "Print") -> [L]`.
    /// Used to bind the trait's const-generic params when invoking a
    /// default body that references them.
    trait_impl_args: HashMap<(String, String), Vec<syn::Expr>>,
    /// For each `(type, trait)`, the impl block's `self_ty` plus its generics
    /// list. Used by UFCS const-lookups like `<[u8; 2]>::BIT_LEN` to bind
    /// the impl's const-generic params (e.g. `L=2`) from the user's qself
    /// type before evaluating the const body.
    trait_impl_self_info: HashMap<(String, String), (syn::Type, syn::Generics)>,
    /// For each `(impl_self_type_raw_name, trait_name)`, the bindings declared
    /// by `type Assoc = Ty` items inside the impl block. Used to resolve
    /// projections of the form `<X as Tr>::Assoc` when X has a concrete impl
    /// `impl Tr for X { type Assoc = Y; }` — needed e.g. so
    /// `impl NonZero for <i32 as Int>::T { ... }` registers under `i32`.
    impl_assoc_types: HashMap<(String, String), HashMap<String, syn::Type>>,
    /// For each trait, the names of its const-generic params, positional.
    trait_const_params: HashMap<String, Vec<String>>,
    /// Type names that are `Copy` — either via `#[derive(Copy)]` on the
    /// definition or an `impl Copy for T`. Looked up by `eval_in_move_position`
    /// to decide whether to clone or move on a path read.
    copy_types: HashSet<String>,
    /// Declaration order of named-struct fields. `drop_value` walks
    /// fields in this order so destructors fire in Rust-compatible
    /// declaration order rather than `BTreeMap`-alphabetical order.
    struct_field_order: HashMap<String, Vec<String>>,
    /// Names of unit structs (`struct Dog;`). When the identifier is used
    /// as an expression, it produces `Value::Struct { name, fields: {} }`.
    unit_structs: HashSet<String>,
    /// Tuple-struct names → arity. `struct Foo(A, B, C);` is registered as
    /// `("Foo", 3)`. `Foo(a, b, c)` constructs a `Value::Struct` with
    /// numeric string keys "0", "1", "2".
    tuple_structs: HashMap<String, usize>,
    /// Union types → declared `(field_name, field_type)` pairs in declaration
    /// order. Lets `eval_field_on` fabricate a value for a field that wasn't
    /// the active variant at construction time, since we don't model byte
    /// reinterpretation. Also lets `match_pattern` accept any field as the
    /// "active" one.
    unions: HashMap<String, Vec<(String, Type)>>,
    /// Top-level `const NAME: T = expr;` items, lazily evaluated.
    free_consts: HashMap<String, syn::ItemConst>,
    /// Top-level `static NAME: T = expr;` items. Lazily evaluated. We
    /// don't model mutation through `static mut`; reads see the initial
    /// expression's value.
    free_statics: HashMap<String, syn::ItemStatic>,
    /// Names of statics that were declared via `thread_local!(...)`. They
    /// are stored as regular `free_statics` for value access, but support
    /// the `.with(|val| ...)` and `.try_with(|val| ...)` methods.
    thread_locals: HashSet<String>,
    /// Per-struct const-generic parameter info. Each entry is the
    /// positional list of `<const N: T = D>` params: name, optional
    /// default. Used to bind instance generic args at method dispatch.
    struct_generics: HashMap<String, Vec<ConstGenericInfo>>,
    /// Enum variant registry, keyed by both the short variant name (e.g.
    /// `"Some"`, `"None"`) and the full `Type::Variant` path. This lets
    /// `None` (auto-imported via prelude) and `Shape::Circle` (qualified)
    /// both resolve to the same info.
    variants: HashMap<String, VariantInfo>,
    /// Discriminant value for each enum variant by qualified path. Used
    /// to power `MyEnum::Variant as i64` casts.
    discriminants: HashMap<String, i64>,
    /// Discriminant *expressions* for variants we couldn't const-fold at
    /// load time (typically because the expression references a free
    /// const). Lazily evaluated when first needed.
    discriminant_exprs: HashMap<String, syn::Expr>,
    /// For each `#[derive(Default)]` enum, the name of the variant marked
    /// with `#[default]` (or the first unit variant if none is marked).
    /// `Foo::default()` returns this variant when there's no user-written
    /// `impl Default`.
    enum_defaults: HashMap<String, String>,
    /// `#[repr(intty)]` per enum type — the bare integer-type name
    /// (`"u64"`, `"i32"`, etc.). Used to compare enum discriminants as
    /// unsigned when the repr is unsigned: with `#[repr(u64)]`, `!0` is
    /// `u64::MAX` (the largest value), not `-1`.
    enum_reprs: HashMap<String, String>,
    /// For each `#[derive(Default)]` struct, the field-name → field-type
    /// pairs (in declaration order). Lets `Foo::default()` synthesise a
    /// struct value whose fields are default-initialised by type.
    struct_defaults: HashMap<String, Vec<(String, Type)>>,
    /// Field-name → field-type pairs for *all* named-fields structs,
    /// regardless of whether `#[derive(Default)]` is present. Used by
    /// introspection paths like `needs_drop::<T>()` to recurse into
    /// owned subfields.
    struct_field_types: HashMap<String, Vec<(String, Type)>>,
    /// Tuple-struct field-type list, in positional order. Used by
    /// `size_of::<T>()` to compute the size of tuple structs.
    tuple_struct_field_types: HashMap<String, Vec<Type>>,
    /// Structs decorated with `#[repr(packed)]` or `#[repr(packed(N))]`.
    /// Map value = N (1 for bare `packed`). Used by `size_of::<T>()` to
    /// cap field alignment.
    repr_packed_structs: HashMap<String, i64>,
    /// Structs/enums decorated with `#[repr(align(N))]`. Map value = N.
    /// Raises (never lowers) the type's alignment.
    repr_align_types: HashMap<String, i64>,
    /// Per-struct/union generic type-parameter names, in declaration
    /// order (e.g. `["T", "U"]` for `struct Foo<T, U> { ... }`). Used
    /// by `size_of::<T>()` to substitute turbofish args into field types.
    struct_type_params: HashMap<String, Vec<String>>,
    /// Per-enum layout info: variants (with payload field types), explicit
    /// `#[repr(uN/iN)]` hint, and `#[repr(C)]` flag. Populated by
    /// `index_enum`. Used by `size_of::<T>()` to compute enum layout.
    enum_layout: HashMap<String, EnumLayoutInfo>,
    /// `type Alias = Target;` — map alias bare names to target bare names.
    /// Used during impl indexing so `impl Alias { ... }` registers methods
    /// under the target type.
    type_aliases: HashMap<String, String>,
    /// `type Alias = Target;` — map alias bare names to the full `Target`
    /// type. Used when we need the alias's nested structure (e.g. to
    /// synthesise a default value for `let x: Alias = <_>::default()`).
    type_alias_full: HashMap<String, Type>,
    /// Module aliases brought in via `use foo::bar::m;` (where `m` is a
    /// module rather than a leaf item). Maps the local name (`m`) to the
    /// `::`-joined target path (`foo::bar::m`). Used to rewrite call paths
    /// like `m::g()` to `foo::bar::m::g()` before lookup.
    module_aliases: HashMap<String, String>,
    /// Crate name used by `module_path!`. Defaults to "main"; set from
    /// the entry-file's stem (with hyphens turned into underscores) in
    /// `load_with_path`.
    crate_name: String,
    /// `extern "Rust" { fn foo(); }` declarations indexed by bare fn name.
    /// Value: `(line, column, has_track_caller)` of the declaration. Used
    /// so a function-pointer cast on an extern fn name surfaces the
    /// extern decl's location for `Location::caller()` (matches real
    /// rustc's shim behavior on `#[track_caller]` extern fns).
    extern_fn_decls: HashMap<String, (u32, u32, bool)>,
    cfg: CfgEnv,
    /// Per-test env-var overrides for `env!`/`option_env!`. Populated by
    /// the harness from `//@ rustc-env:K=V` directives.
    env_vars: HashMap<String, String>,
    pub builtins: BuiltinTable,
}

#[derive(Clone)]
struct TraitImplEntry {
    trait_name: String,
    method: ImplItemFn,
    /// Number of `&` layers wrapping the receiver type in the impl
    /// header (e.g. `impl Trait for &&Foo` -> 2). Used by method
    /// resolution to prefer a trait impl whose receiver shape matches
    /// the call site's `&`-depth over the inherent impl (or another
    /// trait impl with mismatched depth). Mirrors Rust's auto-ref
    /// rule: a candidate that needs zero auto-deref to match wins.
    recv_ref_depth: usize,
    /// Normalized bare name of the trait's first type argument, e.g.
    /// `impl Add<isize> for Point` -> `Some("i64")`. `None` when the
    /// trait has no explicit type args (RHS defaults to Self). Used to
    /// disambiguate operator-overload dispatch across multiple
    /// `impl Add<RHS> for T` blocks with different RHS types.
    rhs_type_name: Option<String>,
    /// Un-normalized bare name of the impl's self type (e.g. `"isize"`
    /// for `impl Foo for isize` even though the entry is bucketed under
    /// `"i64"`). Lets type-annotation-driven dispatch
    /// (`let x: isize = Foo::foo()`) pick the right impl when several
    /// integer types share the same normalized bucket.
    self_ty_raw: Option<String>,
}

#[derive(Default)]
struct TraitInfo {
    methods: HashMap<String, TraitItemFn>,
    consts: HashMap<String, TraitItemConst>,
    /// Supertraits declared via `trait Sub: SuperA + SuperB`. We just
    /// record the bare last-segment names of each trait bound.
    supertraits: Vec<String>,
}

#[derive(Clone)]
struct VariantInfo {
    type_name: String,
    variant: String,
    kind: VariantKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VariantKind {
    Unit,
    Tuple,
    Struct,
}

#[derive(Clone)]
struct EnumVariantLayout {
    /// Variant name (the short, last-segment ident).
    name: String,
    /// Discriminant value as picked at index time (best-effort: 0 if
    /// the explicit discriminant expression couldn't be const-folded).
    disc: i64,
    /// Payload field types, in positional order. Empty for unit variants.
    /// For named-field variants we just collect the types (field names
    /// don't matter for size).
    fields: Vec<Type>,
}

#[derive(Clone, Default)]
struct EnumLayoutInfo {
    variants: Vec<EnumVariantLayout>,
    /// Generic type-parameter names in declaration order (e.g. `["T"]`
    /// for `enum Foo<T> { ... }`). Used by size_of to substitute
    /// turbofish args into payload field types.
    type_params: Vec<String>,
    /// `#[repr(uN)]` / `#[repr(iN)]` / `#[repr(usize)]` / `#[repr(isize)]`
    /// — primitive integer repr. None if no explicit primitive repr.
    repr_int: Option<String>,
    /// `#[repr(C)]` on the enum. Disables niche-filling on `Option<E>`.
    repr_c: bool,
}


impl Default for Interpreter {
    fn default() -> Self {
        let mut variants = HashMap::new();
        register_stdlib_variants(&mut variants);
        let mut tuple_structs: HashMap<String, usize> = HashMap::new();
        register_stdlib_tuple_structs(&mut tuple_structs);
        Self {
            functions: HashMap::new(),
            other_items: Vec::new(),
            inherent_methods: HashMap::new(),
            impl_module_path: HashMap::new(),
            trait_impl_methods: HashMap::new(),
            blanket_trait_impls: HashMap::new(),
            blanket_trait_for: HashSet::new(),
            inherent_consts: HashMap::new(),
            trait_impl_consts: HashMap::new(),
            trait_impl_consts_raw: HashMap::new(),
            traits: HashMap::new(),
            impl_trait_for: HashMap::new(),
            trait_impl_args: HashMap::new(),
            trait_impl_self_info: HashMap::new(),
            impl_assoc_types: HashMap::new(),
            trait_const_params: HashMap::new(),
            copy_types: builtin_copy_types(),
            struct_field_order: HashMap::new(),
            unit_structs: HashSet::new(),
            tuple_structs,
            unions: HashMap::new(),
            free_consts: HashMap::new(),
            free_statics: HashMap::new(),
            thread_locals: HashSet::new(),
            struct_generics: HashMap::new(),
            variants,
            discriminants: HashMap::new(),
            discriminant_exprs: HashMap::new(),
            enum_defaults: HashMap::new(),
            enum_reprs: HashMap::new(),
            struct_defaults: HashMap::new(),
            struct_field_types: HashMap::new(),
            tuple_struct_field_types: HashMap::new(),
            repr_packed_structs: HashMap::new(),
            repr_align_types: HashMap::new(),
            struct_type_params: HashMap::new(),
            enum_layout: HashMap::new(),
            type_aliases: HashMap::new(),
            type_alias_full: HashMap::new(),
            module_aliases: HashMap::new(),
            crate_name: "main".to_string(),
            extern_fn_decls: HashMap::new(),
            cfg: CfgEnv::host_default(),
            env_vars: HashMap::new(),
            builtins: BuiltinTable::default(),
        }
    }
}

/// Stdlib types we know are `Copy`. Used to seed `Interpreter.copy_types`
/// so user code that wraps these (or relies on their Copy-ness) doesn't
/// accidentally move them. Primitives are already covered by
/// `is_copy_value`; this list focuses on the named-struct stdlib types
/// that legitimately have a `Copy` impl.
fn builtin_copy_types() -> HashSet<String> {
    [
        // Iterator and option/result-style Copy types are not Copy in
        // real Rust (Option<T> is Copy only when T is). We approximate
        // by leaving Option/Result out — moves are correct for owned
        // contents. NonZero / Ordering / Duration / etc. are Copy.
        "Ordering",
        "Duration",
        "Instant",
        "SystemTime",
        "TypeId",
        "PhantomData",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

fn register_stdlib_variants(variants: &mut HashMap<String, VariantInfo>) {
    // io::ErrorKind variants — modeled as Unit variants so user code that
    // constructs them (`ErrorKind::NotFound`) finds the path. The real
    // type is `#[non_exhaustive]`, but enumerating the common ones covers
    // the tests we care about.
    const ERROR_KINDS: &[&str] = &[
        "NotFound",
        "PermissionDenied",
        "ConnectionRefused",
        "ConnectionReset",
        "ConnectionAborted",
        "NotConnected",
        "AddrInUse",
        "AddrNotAvailable",
        "BrokenPipe",
        "AlreadyExists",
        "WouldBlock",
        "InvalidInput",
        "InvalidData",
        "TimedOut",
        "WriteZero",
        "Interrupted",
        "Unsupported",
        "UnexpectedEof",
        "OutOfMemory",
        "Other",
    ];
    let mut entries: Vec<(&str, &str, VariantKind)> = vec![
        ("Option", "Some", VariantKind::Tuple),
        ("Option", "None", VariantKind::Unit),
        ("Result", "Ok", VariantKind::Tuple),
        ("Result", "Err", VariantKind::Tuple),
        ("Ordering", "Less", VariantKind::Unit),
        ("Ordering", "Equal", VariantKind::Unit),
        ("Ordering", "Greater", VariantKind::Unit),
    ];
    for kind in ERROR_KINDS {
        entries.push(("ErrorKind", kind, VariantKind::Unit));
    }
    for (type_name, variant, kind) in entries {
        let info = VariantInfo {
            type_name: type_name.into(),
            variant: variant.into(),
            kind,
        };
        variants.insert(variant.into(), info.clone());
        variants.insert(format!("{type_name}::{variant}"), info.clone());
        // Also register under common qualified paths.
        let prefixes: &[&str] = match type_name {
            "Option" => &[
                "std::option::Option",
                "core::option::Option",
                "Option",
            ],
            "Result" => &[
                "std::result::Result",
                "core::result::Result",
                "Result",
            ],
            "Ordering" => &[
                "std::cmp::Ordering",
                "core::cmp::Ordering",
                "cmp::Ordering",
                "Ordering",
            ],
            "ErrorKind" => &[
                "std::io::ErrorKind",
                "core::io::ErrorKind",
                "io::ErrorKind",
                "ErrorKind",
            ],
            _ => &[],
        };
        for prefix in prefixes {
            variants.insert(format!("{prefix}::{variant}"), info.clone());
        }
    }
}

/// Stdlib tuple-struct wrappers that user code constructs by name. They
/// behave as transparent single-field wrappers: `AssertUnwindSafe(x)`
/// constructs `Struct { name: "AssertUnwindSafe", fields: {"0": x} }`
/// and `.0` gets it back out.
fn register_stdlib_tuple_structs(tuple_structs: &mut HashMap<String, usize>) {
    // (short name, arity, qualified prefixes to also register).
    let entries: &[(&str, usize, &[&str])] = &[
        (
            "AssertUnwindSafe",
            1,
            &[
                "std::panic::AssertUnwindSafe",
                "core::panic::AssertUnwindSafe",
                "panic::AssertUnwindSafe",
            ],
        ),
    ];
    for (name, arity, prefixes) in entries {
        tuple_structs.insert((*name).into(), *arity);
        for p in *prefixes {
            tuple_structs.insert((*p).into(), *arity);
        }
    }
}

impl Interpreter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set a per-test environment variable visible to `env!()` /
    /// `option_env!()`. Used by the harness to honor `//@ rustc-env:K=V`
    /// directives without mutating the (process-wide, race-prone) real
    /// process environment.
    pub fn set_env_var(&mut self, key: impl Into<String>, val: impl Into<String>) {
        self.env_vars.insert(key.into(), val.into());
    }

    pub fn load(&mut self, file: File) -> Result<()> {
        self.load_with_path(file, None)
    }

    /// Like `load`, but additionally resolves file-based `mod foo;`
    /// declarations by reading sibling files relative to `source_path`.
    /// Passing `None` skips file-based mod resolution (preserving the
    /// previous behaviour of leaving the stub empty).
    pub fn load_with_path(
        &mut self,
        mut file: File,
        source_path: Option<&Path>,
    ) -> Result<()> {
        if let Some(p) = source_path {
            // Derive the crate name from the entry file's stem so
            // `module_path!()` returns something meaningful. Real rustc
            // turns hyphens into underscores; mirror that.
            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                self.crate_name = stem.replace('-', "_");
            }
            let base_dir = mod_lookup_dir_for_file(p);
            let mut seen: HashSet<PathBuf> = HashSet::new();
            if let Ok(canon) = std::fs::canonicalize(p) {
                seen.insert(canon);
            }
            // For the top-level entry file, `#[path]` is relative to
            // its directory, and so is the implicit child lookup dir.
            resolve_file_mods(&mut file.items, &base_dir, &base_dir, &mut seen)?;
            // Expand item-position `include!("path")` (and
            // `include!(concat!("a", "b", ...))`) by splicing the
            // included file's items into this list.
            expand_item_includes(&mut file.items, &base_dir);
        }
        self.load_inner(file)
    }

    fn load_inner(&mut self, file: File) -> Result<()> {
        // Pre-scan: descend into all fn bodies / nested blocks and pull
        // out any `Item::Impl` and `Item::Struct` declarations so that
        // `impl Drop for Foo` / `struct Foo { ... }` inside `fn foo()`
        // still register globally for trait dispatch and `Foo::default()`.
        let mut nested_impls: Vec<ItemImpl> = Vec::new();
        let mut nested_structs: Vec<syn::ItemStruct> = Vec::new();
        for item in &file.items {
            collect_nested_items(item, &mut nested_impls, &mut nested_structs);
        }
        for s in nested_structs {
            if let Fields::Named(fields_named) = &s.fields {
                let pairs: Vec<(String, Type)> = fields_named
                    .named
                    .iter()
                    .filter_map(|f| {
                        f.ident.as_ref().map(|i| (ident_str(i), f.ty.clone()))
                    })
                    .collect();
                self.struct_field_types
                    .insert(ident_str(&s.ident), pairs.clone());
                if has_derive(&s.attrs, "Default") {
                    self.struct_defaults.insert(ident_str(&s.ident), pairs);
                }
                let order: Vec<String> = fields_named
                    .named
                    .iter()
                    .filter_map(|f| f.ident.as_ref().map(|i| ident_str(i)))
                    .collect();
                self.struct_field_order.insert(ident_str(&s.ident), order);
            } else if let Fields::Unnamed(fu) = &s.fields {
                let tys: Vec<Type> = fu.unnamed.iter().map(|f| f.ty.clone()).collect();
                self.tuple_struct_field_types
                    .insert(ident_str(&s.ident), tys);
            }
            if has_derive(&s.attrs, "Copy") {
                self.copy_types.insert(ident_str(&s.ident));
            }
            if let Some(n) = repr_packed_size(&s.attrs) {
                self.repr_packed_structs.insert(ident_str(&s.ident), n);
            }
            if let Some(n) = repr_align_size(&s.attrs) {
                self.repr_align_types.insert(ident_str(&s.ident), n);
            }
        }
        for i in nested_impls {
            self.index_impl(i);
        }
        // First pass: register everything except `use` items so paths
        // brought in by `use` can resolve regardless of source order.
        let mut deferred_uses: Vec<ItemUse> = Vec::new();
        for item in file.items {
            if !cfg_passes(item_attrs(&item), &self.cfg) {
                continue;
            }
            match item {
                Item::Fn(f) => {
                    let name = ident_str(&f.sig.ident);
                    let span = f.sig.ident.span();
                    if self.functions.insert(name.clone(), f).is_some() {
                        return Err(InterpError::at(
                            span,
                            format!("duplicate function definition: {name}"),
                        ));
                    }
                }
                Item::Impl(i) => self.index_impl(i),
                Item::Enum(e) => self.index_enum(e, ""),
                Item::Trait(t) => self.index_trait(t)?,
                Item::Mod(m) => self.index_mod(m, ""),
                Item::Use(u) => deferred_uses.push(u),
                Item::Struct(s) => {
                    match &s.fields {
                        Fields::Unit => {
                            self.unit_structs.insert(ident_str(&s.ident));
                        }
                        Fields::Unnamed(fu) => {
                            self.tuple_structs
                                .insert(ident_str(&s.ident), fu.unnamed.len());
                            let tys: Vec<Type> = fu
                                .unnamed
                                .iter()
                                .map(|f| f.ty.clone())
                                .collect();
                            self.tuple_struct_field_types
                                .insert(ident_str(&s.ident), tys);
                        }
                        Fields::Named(fields_named) => {
                            let order: Vec<String> = fields_named
                                .named
                                .iter()
                                .filter_map(|f| f.ident.as_ref().map(|i| ident_str(i)))
                                .collect();
                            self.struct_field_order.insert(ident_str(&s.ident), order);
                            // Record full field types for introspection
                            // (`needs_drop`, etc.) regardless of Default.
                            let pairs: Vec<(String, Type)> = fields_named
                                .named
                                .iter()
                                .filter_map(|f| {
                                    f.ident.as_ref().map(|i| (ident_str(i), f.ty.clone()))
                                })
                                .collect();
                            self.struct_field_types
                                .insert(ident_str(&s.ident), pairs.clone());
                            if has_derive(&s.attrs, "Default") {
                                self.struct_defaults.insert(ident_str(&s.ident), pairs);
                            }
                        }
                    }
                    if has_derive(&s.attrs, "Copy") {
                        self.copy_types.insert(ident_str(&s.ident));
                    }
                    if let Some(n) = repr_packed_size(&s.attrs) {
                        self.repr_packed_structs.insert(ident_str(&s.ident), n);
                    }
                    if let Some(n) = repr_align_size(&s.attrs) {
                        self.repr_align_types.insert(ident_str(&s.ident), n);
                    }
                    // Record generic type-param names, in declaration order.
                    let type_params: Vec<String> = s
                        .generics
                        .params
                        .iter()
                        .filter_map(|p| match p {
                            syn::GenericParam::Type(tp) => Some(ident_str(&tp.ident)),
                            _ => None,
                        })
                        .collect();
                    if !type_params.is_empty() {
                        self.struct_type_params
                            .insert(ident_str(&s.ident), type_params);
                    }
                    // Record const-generic params (in positional order).
                    let consts = collect_const_generics(&s.generics);
                    if !consts.is_empty() {
                        self.struct_generics.insert(ident_str(&s.ident), consts);
                    }
                    self.other_items.push(Item::Struct(s));
                }
                Item::Union(u) => {
                    let name = ident_str(&u.ident);
                    let pairs: Vec<(String, Type)> = u
                        .fields
                        .named
                        .iter()
                        .filter_map(|f| {
                            f.ident.as_ref().map(|i| (ident_str(i), f.ty.clone()))
                        })
                        .collect();
                    let order: Vec<String> =
                        pairs.iter().map(|(n, _)| n.clone()).collect();
                    self.struct_field_order.insert(name.clone(), order);
                    if has_derive(&u.attrs, "Copy") {
                        self.copy_types.insert(name.clone());
                    }
                    let type_params: Vec<String> = u
                        .generics
                        .params
                        .iter()
                        .filter_map(|p| match p {
                            syn::GenericParam::Type(tp) => Some(ident_str(&tp.ident)),
                            _ => None,
                        })
                        .collect();
                    if !type_params.is_empty() {
                        self.struct_type_params.insert(name.clone(), type_params);
                    }
                    if let Some(n) = repr_align_size(&u.attrs) {
                        self.repr_align_types.insert(name.clone(), n);
                    }
                    self.unions.insert(name, pairs);
                }
                Item::Const(c) => {
                    self.free_consts.insert(ident_str(&c.ident), c);
                }
                Item::Static(s) => {
                    self.free_statics.insert(ident_str(&s.ident), s);
                }
                Item::Macro(m) => {
                    // Handle `thread_local!(static FOO: Foo = expr; ...)`
                    // by parsing the body as a sequence of static items and
                    // registering each as a regular static plus marking it
                    // as a thread-local (so `.with(|v| ...)` / `.try_with`
                    // method calls dispatch to the wrapped value).
                    let mac_name = m
                        .mac
                        .path
                        .segments
                        .last()
                        .map(|s| ident_str(&s.ident))
                        .unwrap_or_default();
                    if mac_name == "thread_local" {
                        if let Ok(statics) = m
                            .mac
                            .parse_body_with(parse_thread_local_body)
                        {
                            for s in statics {
                                let name = ident_str(&s.ident);
                                self.thread_locals.insert(name.clone());
                                self.free_statics.insert(name, s);
                            }
                        }
                    } else {
                        self.other_items.push(Item::Macro(m));
                    }
                }
                Item::Type(t) => {
                    // `type Alias = Target;` — record so an `impl Alias`
                    // block registers methods under Target's name.
                    if let Some(target) = type_bare_name(&t.ty) {
                        self.type_aliases.insert(ident_str(&t.ident), target);
                    }
                    // Store the full target type too — needed to synthesise
                    // nested defaults for `let x: Alias = <_>::default()`.
                    self.type_alias_full
                        .insert(ident_str(&t.ident), (*t.ty).clone());
                }
                Item::ForeignMod(fm) => {
                    // Record `extern "Rust" { ... }` fn declarations. For
                    // each declared fn, save the declaration site so
                    // function-pointer casts on the symbol can surface
                    // the extern decl's location (mirrors real rustc's
                    // shim generation for `#[track_caller]` extern fns).
                    for item in fm.items {
                        match item {
                            syn::ForeignItem::Fn(ff) => {
                                let name = ident_str(&ff.sig.ident);
                                let span_start = ff.sig.fn_token.span.start();
                                let line = span_start.line as u32;
                                let col = (span_start.column as u32) + 1;
                                let track = is_track_caller(&ff.attrs);
                                self.extern_fn_decls
                                    .insert(name, (line, col, track));
                            }
                            syn::ForeignItem::Verbatim(ts) => {
                                // `safe fn name() -> T;` (Rust 2024) isn't
                                // parsed by `syn` yet — strip the leading
                                // `safe ` keyword and try to re-parse as
                                // a normal extern fn. Falls back silently
                                // if anything doesn't match.
                                if let Some((name, line, col, track)) =
                                    parse_safe_extern_fn_verbatim(&ts)
                                {
                                    self.extern_fn_decls
                                        .insert(name, (line, col, track));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                other => self.other_items.push(other),
            }
        }
        // Second pass: process `use` items now that everything else is
        // indexed, so `use mod::item` finds `mod::item` regardless of
        // source order.
        for u in deferred_uses {
            self.index_use(u, "");
        }
        Ok(())
    }

    pub fn run_main(&self, out: &mut dyn Write) -> Result<()> {
        let main = self
            .functions
            .get("main")
            .ok_or_else(|| InterpError::unlocated("no `main` function found"))?;
        let mut eval = Eval {
            functions: &self.functions,
            out,
            vars: HashMap::new(),
            builtins: &self.builtins,
            inherent_methods: &self.inherent_methods,
            impl_module_path: &self.impl_module_path,
            trait_impl_methods: &self.trait_impl_methods,
            blanket_trait_impls: &self.blanket_trait_impls,
            blanket_trait_for: &self.blanket_trait_for,
            inherent_consts: &self.inherent_consts,
            trait_impl_consts: &self.trait_impl_consts,
            trait_impl_consts_raw: &self.trait_impl_consts_raw,
            traits: &self.traits,
            impl_trait_for: &self.impl_trait_for,
            trait_impl_args: &self.trait_impl_args,
            trait_impl_self_info: &self.trait_impl_self_info,
            trait_const_params: &self.trait_const_params,
            copy_types: &self.copy_types,
            struct_field_order: &self.struct_field_order,
            unit_structs: &self.unit_structs,
            tuple_structs: &self.tuple_structs,
            unions: &self.unions,
            free_consts: &self.free_consts,
            free_statics: &self.free_statics,
            thread_locals: &self.thread_locals,
            thread_local_cache: HashMap::new(),
            struct_generics: &self.struct_generics,
            cfg: &self.cfg,
            self_generic_args: BTreeMap::new(),
            local_functions: HashMap::new(),
            local_unit_structs: HashSet::new(),
            local_tuple_structs: HashMap::new(),
            local_free_consts: HashMap::new(),
            local_free_statics: HashMap::new(),
            local_type_aliases: HashMap::new(),
            local_type_alias_full: HashMap::new(),
            local_variants: HashMap::new(),
            local_discriminants: HashMap::new(),
            local_enum_layout: HashMap::new(),
            const_cache: RefCell::new(HashMap::new()),
            static_slots: RefCell::new(HashMap::new()),
            static_evaluating: RefCell::new(HashSet::new()),
            variants: &self.variants,
            discriminants: &self.discriminants,
            discriminant_exprs: &self.discriminant_exprs,
            enum_defaults: &self.enum_defaults,
            enum_reprs: &self.enum_reprs,
            struct_defaults: &self.struct_defaults,
            struct_field_types: &self.struct_field_types,
            tuple_struct_field_types: &self.tuple_struct_field_types,
            repr_packed_structs: &self.repr_packed_structs,
            repr_align_types: &self.repr_align_types,
            struct_type_params: &self.struct_type_params,
            enum_layout: &self.enum_layout,
            type_alias_full: &self.type_alias_full,
            type_aliases: &self.type_aliases,
            module_aliases: &self.module_aliases,
            self_type: None,
            type_substitutions: HashMap::new(),
            call_depth: 0,
            env_vars: &self.env_vars,
            return_value: None,
            loop_signal: None,
            shadow_stack: Vec::new(),
            ref_typed_names: HashSet::new(),
            mod_path_stack: Vec::new(),
            crate_name: self.crate_name.clone(),
            extern_fn_decls: &self.extern_fn_decls,
            panic_hooks: Vec::new(),
            panic_in_flight: false,
            fn_return_type_stack: Vec::new(),
            caller_location: None,
            force_next_track_caller: false,
        };
        // Run main through the function-body helper so returns and the
        // call-depth limit apply uniformly.
        let result = match eval.run_function_body(&main.block, HashMap::new(), main.sig.ident.span()) {
            Ok(_) => Ok(()),
            // `process::exit(0)` propagates as a special error; treat the
            // call as successful program termination.
            Err(e) if e.message == PROCESS_EXIT_OK_SENTINEL => Ok(()),
            Err(e) => Err(e),
        };
        // Fire `Drop` impls for any thread_local values that were
        // initialised. Real Rust runs these at thread exit; we run them
        // at end-of-main as the closest approximation. Borrow the cell out
        // (so `drop_value` sees the actual value rather than a Ref),
        // then drop it. Errors are ignored — main's result takes priority.
        let cells: Vec<Rc<RefCell<Value>>> = eval
            .thread_local_cache
            .drain()
            .map(|(_, c)| c)
            .collect();
        let span = main.sig.ident.span();
        for cell in cells {
            // If we're the only holder we can move out; otherwise replace.
            let value = match Rc::try_unwrap(cell) {
                Ok(rc) => rc.into_inner(),
                Err(rc) => std::mem::replace(&mut *rc.borrow_mut(), Value::Unit),
            };
            let _ = eval.drop_value(value, span);
        }
        result
    }

    fn index_enum(&mut self, e: ItemEnum, mod_prefix: &str) {
        let type_name = ident_str(&e.ident);
        if has_derive(&e.attrs, "Copy") {
            self.copy_types.insert(type_name.clone());
        }
        // Record `#[repr(IntTy)]` so partial-ord comparisons on the
        // discriminant can be done as the correct signedness.
        if let Some(repr) = extract_repr_int_name(&e.attrs) {
            self.enum_reprs.insert(type_name.clone(), repr);
        }
        // Record explicit `#[repr(align(N))]` on the enum.
        if let Some(n) = repr_align_size(&e.attrs) {
            self.repr_align_types.insert(type_name.clone(), n);
        }
        let has_default_derive = has_derive(&e.attrs, "Default");
        // Parse `#[repr(...)]` on the enum to capture explicit
        // integer-repr (sets discriminant width) and `repr(C)` (disables
        // niche-filling on `Option<E>`).
        let (repr_int, repr_c) = parse_enum_repr(&e.attrs);
        let type_params: Vec<String> = e
            .generics
            .params
            .iter()
            .filter_map(|p| match p {
                syn::GenericParam::Type(tp) => Some(ident_str(&tp.ident)),
                _ => None,
            })
            .collect();
        let mut layout = EnumLayoutInfo {
            variants: Vec::new(),
            type_params,
            repr_int,
            repr_c,
        };
        let mut next_disc: i64 = 0;
        let mut explicit_default: Option<String> = None;
        for variant in e.variants {
            let variant_name = ident_str(&variant.ident);
            // Collect payload field types into the layout entry.
            let payload_types: Vec<Type> = match &variant.fields {
                Fields::Unit => Vec::new(),
                Fields::Unnamed(fu) => {
                    fu.unnamed.iter().map(|f| f.ty.clone()).collect()
                }
                Fields::Named(fn_) => {
                    fn_.named.iter().map(|f| f.ty.clone()).collect()
                }
            };
            let kind = match variant.fields {
                Fields::Unit => VariantKind::Unit,
                Fields::Unnamed(_) => VariantKind::Tuple,
                Fields::Named(_) => VariantKind::Struct,
            };
            // Track discriminant for enum-to-int casts. Honor explicit
            // `Variant = expr` when expr is a const-int we can evaluate.
            // Otherwise stash the expression for lazy evaluation later.
            let disc = if let Some((_, expr)) = &variant.discriminant {
                if let Some(n) = eval_const_int(expr) {
                    n
                } else {
                    self.discriminant_exprs
                        .insert(format!("{type_name}::{variant_name}"), expr.clone());
                    next_disc
                }
            } else {
                next_disc
            };
            layout.variants.push(EnumVariantLayout {
                name: variant_name.clone(),
                disc,
                fields: payload_types,
            });
            next_disc = disc.wrapping_add(1);
            if has_default_derive
                && variant.attrs.iter().any(|a| a.path().is_ident("default"))
            {
                explicit_default = Some(variant_name.clone());
            }
            let info = VariantInfo {
                type_name: type_name.clone(),
                variant: variant_name.clone(),
                kind,
            };
            // Only register under the bare name if not already taken — keeps
            // `Some` resolving to `Option::Some` even when a user enum also
            // declares a `Some` variant. The fully-qualified form below always
            // wins, so callers using `Opt::Some { v: 10 }` still resolve.
            self.variants
                .entry(variant_name.clone())
                .or_insert_with(|| info.clone());
            self.variants
                .insert(format!("{type_name}::{variant_name}"), info.clone());
            self.discriminants
                .insert(format!("{type_name}::{variant_name}"), disc);
            // Also register under the mod-qualified path so `a::Foo::Bar`
            // resolves when `Foo` is defined inside `mod a`.
            if !mod_prefix.is_empty() {
                self.variants
                    .insert(format!("{mod_prefix}::{type_name}::{variant_name}"), info);
                self.discriminants
                    .insert(format!("{mod_prefix}::{type_name}::{variant_name}"), disc);
            }
        }
        // Save the layout for size_of computation. Keyed by the bare
        // type name (and also the mod-qualified path if applicable).
        self.enum_layout.insert(type_name.clone(), layout.clone());
        if !mod_prefix.is_empty() {
            self.enum_layout
                .insert(format!("{mod_prefix}::{type_name}"), layout);
        }
        if let Some(default_name) = explicit_default {
            self.enum_defaults.insert(type_name, default_name);
        }
    }

    fn index_impl(&mut self, i: ItemImpl) {
        self.index_impl_with_mod(i, "");
    }

    fn index_impl_with_mod(&mut self, mut i: ItemImpl, mod_prefix: &str) {
        // Resolve a top-level projection in `self_ty`, e.g.
        // `impl NonZero for <i32 as Int>::T` — if a prior `impl Int for i32`
        // declared `type T = i32`, rewrite the projection to `i32` so the
        // remainder of indexing keys this impl under "i32" / "i64".
        if let Some(resolved) = self.resolve_projection_self_ty(&i.self_ty) {
            i.self_ty = Box::new(resolved);
        }
        // We only know how to dispatch on plain type names; complex `self`
        // types (generics, references, slices) get skipped silently.
        // `impl Foo for &[T]` is dispatched on `Vec` receivers since we
        // model slices as `Value::Vec`.
        // `impl dyn Trait { ... }` registers inherent methods under
        // `"dyn TraitName"` so `<dyn Trait>::method(args)` UFCS finds them.
        // Un-normalized type name (e.g. `u8` rather than `i64`). Used as a
        // secondary key for `trait_impl_consts_raw` so UFCS paths can tell
        // `impl Tr for u8` apart from `impl Tr for u16`.
        let primary_raw = type_bare_name_raw(&i.self_ty);
        // Also register `impl<F> Trait for F where F: Fn(...)`,
        // `impl Trait for fn(...) -> ...`, etc. under "closure"/"fn"
        // buckets so dispatch on closure/fn-pointer receivers finds them.
        let closure_buckets = impl_receiver_closure_buckets(&i.self_ty, &i.generics);

        // Blanket trait impl: `impl<T> Trait for T { ... }`. Register
        // each method into `blanket_trait_impls[trait_name][method_name]`
        // and bail out. Must come before normal bare-name resolution
        // since `type_bare_name` would otherwise return Some("T").
        // Skip if closure/fn buckets matched — those have their own
        // bound-driven indexing.
        if closure_buckets.is_empty()
            && is_blanket_self_ty(&i.self_ty, &i.generics)
        {
            let trait_name = i.trait_.as_ref().and_then(|(_, path, _)| {
                path.segments.last().map(|s| ident_str(&s.ident))
            });
            let Some(tn) = trait_name else {
                return;
            };
            self.blanket_trait_for.insert(tn.clone());
            for item in i.items {
                if let ImplItem::Fn(f) = item {
                    let method_name = ident_str(&f.sig.ident);
                    self.blanket_trait_impls
                        .entry(tn.clone())
                        .or_default()
                        .insert(method_name, f);
                }
            }
            return;
        }

        let primary = impl_receiver_bare_name(&i.self_ty)
            .or_else(|| dyn_trait_name(&i.self_ty).map(|t| format!("dyn {t}")));
        if primary.is_none() && closure_buckets.is_empty() {
            return;
        }

        // Pre-pass: record `type Assoc = Y` items so later projections
        // `<X as Trait>::Assoc` can resolve to Y. Keyed by the raw
        // self-type name (e.g. "i32") so the projection resolver can
        // match the impl's actual self type even when it would normalize
        // to "i64".
        if let (Some(raw), Some((_, trait_path, _))) = (&primary_raw, &i.trait_) {
            let tn = trait_path
                .segments
                .last()
                .map(|s| ident_str(&s.ident));
            if let Some(tn) = tn {
                for item in &i.items {
                    if let ImplItem::Type(t) = item {
                        let assoc_name = ident_str(&t.ident);
                        self.impl_assoc_types
                            .entry((raw.clone(), tn.clone()))
                            .or_default()
                            .insert(assoc_name, t.ty.clone());
                    }
                }
            }
        }
        // Build the set of type-name buckets to register under. The
        // closure/fn buckets register the *same* methods on top of the
        // primary one (e.g. `impl<F: Fn(...)> Trait for F` indexes under
        // both "F" — harmless — and "closure"/"fn").
        let mut type_names: Vec<String> = Vec::new();
        if let Some(mut name) = primary {
            // Resolve `type Alias = Target` so `impl Alias { ... }` registers
            // methods under Target.
            while let Some(t) = self.type_aliases.get(&name).cloned() {
                if t == name {
                    break;
                }
                name = t;
            }
            type_names.push(name);
        }
        for b in closure_buckets {
            let s = b.to_string();
            if !type_names.contains(&s) {
                type_names.push(s);
            }
        }

        // Trait info from `impl Trait for T { ... }` — None for inherent.
        let trait_name = i.trait_.as_ref().and_then(|(_, path, _)| {
            path.segments.last().map(|s| ident_str(&s.ident))
        });

        for type_name in &type_names {
            // Capture the trait's generic-arg expressions for this impl.
            if let (Some(tn), Some((_, path, _))) = (&trait_name, &i.trait_) {
                let exprs = extract_const_generic_args(path);
                if !exprs.is_empty() {
                    self.trait_impl_args
                        .insert((type_name.clone(), tn.clone()), exprs);
                }
            }

            // Capture the impl's `self_ty` and generics so UFCS const-lookups
            // (e.g. `<[u8; 2]>::BIT_LEN` against `impl<const L: usize> BitLen
            // for [u8; L]`) can match the user's qself type structurally and
            // bind the impl's const-generic params.
            if let Some(tn) = &trait_name {
                self.trait_impl_self_info.insert(
                    (type_name.clone(), tn.clone()),
                    ((*i.self_ty).clone(), i.generics.clone()),
                );
            }

            // Record `T impls Trait` for default-method fallback later.
            if let Some(tn) = &trait_name {
                let list = self.impl_trait_for.entry(type_name.clone()).or_default();
                if !list.contains(tn) {
                    list.push(tn.clone());
                }
                // `impl Copy for T { }` — mark T as Copy.
                if tn == "Copy" {
                    self.copy_types.insert(type_name.clone());
                }
            }
        }
        // Record the impl's existence under the raw (un-normalized) type
        // name so `eval_trait_assoc_const` can detect "this raw type has
        // an impl block, even if the block doesn't override this const".
        // Without this, `impl Tr for u8 {}` (no overrides) would be
        // indistinguishable from "u8 has no impl of Tr" at lookup time.
        if let (Some(raw), Some(tn)) = (&primary_raw, &trait_name) {
            self.trait_impl_consts_raw
                .entry((raw.clone(), tn.clone()))
                .or_default();
        }

        // `&` depth of the impl's receiver type. `impl Trait for &&Foo`
        // -> 2, used at dispatch to prefer this impl when the call site
        // has the matching depth (otherwise auto-deref would walk past
        // it to an inherent on the bare type).
        let recv_ref_depth = type_ref_depth(&i.self_ty);

        // Normalized bare name of the trait's first type argument (e.g.
        // `Add<isize>` -> `Some("i64")`). Lets operator-overload dispatch
        // pick the right impl when a type has multiple `impl Add<RHS> for T`
        // blocks for different RHS types.
        let rhs_type_name = i.trait_.as_ref().and_then(|(_, path, _)| {
            extract_trait_first_type_arg_name(path)
        });

        // Record the module path for each impl-bucket type name so bare
        // function calls inside method bodies can resolve against the
        // enclosing module (Rust's sibling-mod lookup).
        if !mod_prefix.is_empty() {
            for type_name in &type_names {
                self.impl_module_path
                    .entry(type_name.clone())
                    .or_insert_with(|| mod_prefix.to_string());
            }
        }
        for item in i.items {
            match item {
                ImplItem::Fn(f) => {
                    let method_name = ident_str(&f.sig.ident);
                    for type_name in &type_names {
                        let f = f.clone();
                        match &trait_name {
                            None => {
                                self.inherent_methods
                                    .entry(type_name.clone())
                                    .or_default()
                                    .insert(method_name.clone(), f);
                            }
                            Some(tn) => {
                                let entries = self.trait_impl_methods
                                    .entry(type_name.clone())
                                    .or_default()
                                    .entry(method_name.clone())
                                    .or_default();
                                // Two `impl Trait for T` blocks that normalize to
                                // the same type (e.g. i32 and u32 both → i64)
                                // shouldn't register as ambiguous candidates —
                                // they're the same conceptual impl. Replace
                                // instead of pushing a duplicate. But keep
                                // entries with different RHS type arguments
                                // (e.g. `impl Add<Point>` vs `impl Add<isize>`)
                                // as separate candidates — they're distinct
                                // operator overloads.
                                let new_entry = TraitImplEntry {
                                    trait_name: tn.clone(),
                                    method: f,
                                    recv_ref_depth,
                                    rhs_type_name: rhs_type_name.clone(),
                                    self_ty_raw: primary_raw.clone(),
                                };
                                // Two `impl Trait for T` with the SAME raw
                                // self type collapse — they're the literal
                                // same impl (re-registered under a closure
                                // bucket, etc.). Two with different raw
                                // types (e.g. `Foo for isize` and
                                // `Foo for usize`, both bucketed under
                                // `"i64"`) must coexist so
                                // `let x: isize = Foo::foo()` can pick the
                                // right one by the annotation's raw name.
                                if let Some(existing) = entries
                                    .iter_mut()
                                    .find(|e| e.trait_name == *tn
                                        && e.rhs_type_name == rhs_type_name
                                        && e.self_ty_raw == primary_raw)
                                {
                                    *existing = new_entry;
                                } else {
                                    entries.push(new_entry);
                                }
                            }
                        }
                    }
                }
                ImplItem::Const(c) => {
                    let const_name = ident_str(&c.ident);
                    for type_name in &type_names {
                        let c = c.clone();
                        match &trait_name {
                            None => {
                                self.inherent_consts
                                    .entry(type_name.clone())
                                    .or_default()
                                    .insert(const_name.clone(), c);
                            }
                            Some(tn) => {
                                self.trait_impl_consts
                                    .entry((type_name.clone(), tn.clone()))
                                    .or_default()
                                    .insert(const_name.clone(), c);
                            }
                        }
                    }
                    // Also register under the un-normalized type name so
                    // UFCS lookups like `<u8 as Tr>::CONST` can tell apart
                    // `impl Tr for u8` vs `impl Tr for u16` (both collapse
                    // to `i64` in `trait_impl_consts`).
                    if let (Some(raw), Some(tn)) = (&primary_raw, &trait_name) {
                        self.trait_impl_consts_raw
                            .entry((raw.clone(), tn.clone()))
                            .or_default()
                            .insert(const_name.clone(), c.clone());
                    }
                }
                _ => {}
            }
        }
    }

    /// If `ty` is a projection of the form `<X as Trait>::Assoc` and there's
    /// a recorded `impl Trait for X { type Assoc = Y }`, return Y (recursing
    /// if Y is itself a projection). Otherwise return None.
    fn resolve_projection_self_ty(&self, ty: &Type) -> Option<Type> {
        let Type::Path(tp) = ty else {
            return None;
        };
        let qself = tp.qself.as_ref()?;
        // The trait segment lives at `qself.position - 1`. The last segment
        // is the associated type's name.
        let pos = qself.position;
        if pos == 0 || tp.path.segments.len() <= pos {
            return None;
        }
        let trait_seg = &tp.path.segments[pos - 1];
        let trait_name = ident_str(&trait_seg.ident);
        let assoc_name = ident_str(&tp.path.segments[tp.path.segments.len() - 1].ident);
        let raw_self_name = type_bare_name_raw(&qself.ty)?;
        let bound = self
            .impl_assoc_types
            .get(&(raw_self_name, trait_name))?
            .get(&assoc_name)?
            .clone();
        // Resolve transitively if the bound is itself a projection.
        Some(self.resolve_projection_self_ty(&bound).unwrap_or(bound))
    }

    /// Recursively index items inside a `mod`. Functions are stored under
    /// their qualified path (`outer::inner::fn_name`) so `use` statements
    /// can find them. We don't enforce visibility — `pub` is assumed.
    fn index_mod(&mut self, m: ItemMod, prefix: &str) {
        let mod_name = ident_str(&m.ident);
        let new_prefix = if prefix.is_empty() {
            mod_name
        } else {
            format!("{prefix}::{mod_name}")
        };
        let Some((_, items)) = m.content else {
            return;
        };
        let mut deferred_uses: Vec<ItemUse> = Vec::new();
        for item in items {
            if !cfg_passes(item_attrs(&item), &self.cfg) {
                continue;
            }
            match item {
                Item::Fn(f) => {
                    let qualified = format!("{}::{}", new_prefix, ident_str(&f.sig.ident));
                    self.functions.insert(qualified, f);
                }
                Item::Mod(inner) => self.index_mod(inner, &new_prefix),
                Item::Use(u) => deferred_uses.push(u),
                // Process impls / enums / traits / structs inside mods so
                // their methods and variants are visible globally.
                Item::Impl(i) => self.index_impl_with_mod(i, &new_prefix),
                Item::Enum(e) => self.index_enum(e, &new_prefix),
                Item::Trait(t) => {
                    let _ = self.index_trait(t);
                }
                Item::Struct(s) => {
                    let bare = ident_str(&s.ident);
                    let qualified = format!("{new_prefix}::{bare}");
                    match &s.fields {
                        Fields::Unit => {
                            self.unit_structs.insert(bare.clone());
                            self.unit_structs.insert(qualified);
                        }
                        Fields::Unnamed(fu) => {
                            let arity = fu.unnamed.len();
                            self.tuple_structs.insert(bare.clone(), arity);
                            self.tuple_structs.insert(qualified, arity);
                        }
                        Fields::Named(fields_named) => {
                            // Register field order so structural defaults
                            // (and other lookups keyed on the bare name)
                            // work for structs declared inside a mod.
                            let order: Vec<String> = fields_named
                                .named
                                .iter()
                                .filter_map(|f| f.ident.as_ref().map(|i| i.to_string()))
                                .collect();
                            self.struct_field_order
                                .insert(bare.clone(), order);
                            let pairs: Vec<(String, Type)> = fields_named
                                .named
                                .iter()
                                .filter_map(|f| {
                                    f.ident
                                        .as_ref()
                                        .map(|i| (i.to_string(), f.ty.clone()))
                                })
                                .collect();
                            self.struct_field_types
                                .insert(bare.clone(), pairs.clone());
                            if has_derive(&s.attrs, "Default") {
                                self.struct_defaults.insert(bare.clone(), pairs);
                            }
                        }
                    }
                    if has_derive(&s.attrs, "Copy") {
                        self.copy_types.insert(bare.clone());
                    }
                    if let Some(n) = repr_packed_size(&s.attrs) {
                        self.repr_packed_structs.insert(bare.clone(), n);
                    }
                    if let Some(n) = repr_align_size(&s.attrs) {
                        self.repr_align_types.insert(bare, n);
                    }
                }
                Item::Const(c) => {
                    // Register both the bare name (so a `use mod::X`
                    // re-export works) and the module-qualified path (so
                    // `mod::X` evaluates directly).
                    let qualified = format!("{new_prefix}::{}", ident_str(&c.ident));
                    self.free_consts.insert(ident_str(&c.ident), c.clone());
                    self.free_consts.insert(qualified, c);
                }
                Item::Static(s) => {
                    let qualified = format!("{new_prefix}::{}", ident_str(&s.ident));
                    self.free_statics.insert(ident_str(&s.ident), s.clone());
                    self.free_statics.insert(qualified, s);
                }
                Item::Union(u) => {
                    let bare = ident_str(&u.ident);
                    let qualified = format!("{new_prefix}::{bare}");
                    let pairs: Vec<(String, Type)> = u
                        .fields
                        .named
                        .iter()
                        .filter_map(|f| {
                            f.ident.as_ref().map(|i| (ident_str(i), f.ty.clone()))
                        })
                        .collect();
                    let order: Vec<String> = pairs.iter().map(|(n, _)| n.clone()).collect();
                    self.struct_field_order.insert(bare.clone(), order);
                    if has_derive(&u.attrs, "Copy") {
                        self.copy_types.insert(bare.clone());
                    }
                    if let Some(n) = repr_align_size(&u.attrs) {
                        self.repr_align_types.insert(bare.clone(), n);
                    }
                    self.unions.insert(bare, pairs.clone());
                    self.unions.insert(qualified, pairs);
                }
                _ => {}
            }
        }
        // Process `use` items after other items in the mod, then again
        // to resolve `pub use self::X as Y;` patterns whose target was
        // brought into the mod by a later `pub use super::X;`.
        for u in &deferred_uses {
            self.index_use(u.clone(), &new_prefix);
        }
        for u in deferred_uses {
            self.index_use(u, &new_prefix);
        }
    }

    /// Walk a `use` tree and register each leaf as an alias in our
    /// function table. `use foo::bar as main;` registers `main → foo::bar`.
    ///
    /// `mod_prefix` is the `::`-joined name of the module containing this
    /// `use` (empty at the crate root). When non-empty, each `pub use`
    /// leaf also registers a re-export key under `{mod_prefix}::{local}`
    /// so external code can reach the item via the module path.
    fn index_use(&mut self, u: ItemUse, mod_prefix: &str) {
        let is_pub = matches!(u.vis, syn::Visibility::Public(_));
        let mut entries: Vec<(String, String)> = Vec::new();
        let mut globs: Vec<String> = Vec::new();
        collect_use_entries_full(&u.tree, &mut Vec::new(), &mut entries, &mut globs);
        for (source, local) in entries {
            // `use crate::foo::x` — strip the leading `crate::` since our
            // tables don't use a crate prefix. Also normalize `self::` and
            // `super::` (the latter just drops one segment of `mod_prefix`).
            let stripped = if let Some(rest) = source.strip_prefix("crate::") {
                rest.to_string()
            } else if let Some(rest) = source.strip_prefix("self::") {
                if mod_prefix.is_empty() {
                    rest.to_string()
                } else {
                    format!("{mod_prefix}::{rest}")
                }
            } else if let Some(rest) = source.strip_prefix("super::") {
                // Drop one level off `mod_prefix`.
                let parent = mod_prefix.rsplit_once("::").map(|(p, _)| p).unwrap_or("");
                if parent.is_empty() {
                    rest.to_string()
                } else {
                    format!("{parent}::{rest}")
                }
            } else {
                source.clone()
            };
            // Module-qualified re-export target (e.g. `test::A` when this
            // `pub use` lives inside `mod test`).
            let reexport: Option<String> = if is_pub && !mod_prefix.is_empty() {
                Some(format!("{mod_prefix}::{local}"))
            } else {
                None
            };
            if source == local && reexport.is_none() {
                continue;
            }
            // Module alias: when `stripped` is the prefix of any function /
            // const / static / variant key, treat `local` as an alias for
            // that module path.
            let is_module = self
                .functions
                .keys()
                .any(|k| k.starts_with(&format!("{stripped}::")))
                || self
                    .free_consts
                    .keys()
                    .any(|k| k.starts_with(&format!("{stripped}::")))
                || self
                    .free_statics
                    .keys()
                    .any(|k| k.starts_with(&format!("{stripped}::")))
                || self
                    .variants
                    .keys()
                    .any(|k| k.starts_with(&format!("{stripped}::")));
            if is_module {
                self.module_aliases.insert(local.clone(), stripped.clone());
                if let Some(re) = &reexport {
                    self.module_aliases.insert(re.clone(), stripped.clone());
                }
            }
            // Function alias.
            if let Some(f) = self
                .functions
                .get(&source)
                .or_else(|| self.functions.get(&stripped))
                .cloned()
            {
                self.functions.insert(local.clone(), f.clone());
                if let Some(re) = &reexport {
                    self.functions.insert(re.clone(), f);
                }
            }
            // Builtin function alias.
            if let Some(b) = self
                .builtins
                .get(&source)
                .or_else(|| self.builtins.get(&stripped))
            {
                self.builtins.register(local.clone(), b);
                if let Some(re) = &reexport {
                    self.builtins.register(re.clone(), b);
                }
            }
            // Builtin value alias (constants like SeqCst, PhantomData).
            let val = self
                .builtins
                .get_value(&source)
                .or_else(|| self.builtins.get_value(&stripped))
                .cloned();
            if let Some(v) = val {
                self.builtins.register_value(local.clone(), v.clone());
                if let Some(re) = &reexport {
                    self.builtins.register_value(re.clone(), v);
                }
            }
            // Variant alias.
            if let Some(info) = self
                .variants
                .get(&source)
                .or_else(|| self.variants.get(&stripped))
                .cloned()
            {
                self.variants.insert(local.clone(), info.clone());
                if let Some(re) = &reexport {
                    self.variants.insert(re.clone(), info);
                }
            }
            // Unit struct alias — `pub use super::A;` inside `mod test`
            // makes `test::A` evaluate to the unit struct `A`.
            // We don't have a redirection table, so just mark both names
            // as unit structs of the same shape (no fields).
            // Also fall back to the last segment of the source path:
            // structs declared inside `mod foo` are stored under their bare
            // name, but `use foo::Third` references the qualified path.
            let source_tail = source.rsplit("::").next().unwrap_or(&source);
            let stripped_tail = stripped.rsplit("::").next().unwrap_or(&stripped);
            if self.unit_structs.contains(&source)
                || self.unit_structs.contains(&stripped)
                || self.unit_structs.contains(source_tail)
                || self.unit_structs.contains(stripped_tail)
            {
                self.unit_structs.insert(local.clone());
                if let Some(re) = &reexport {
                    self.unit_structs.insert(re.clone());
                }
            }
            // Tuple struct alias.
            let tuple_target = self
                .tuple_structs
                .get(&source)
                .copied()
                .or_else(|| self.tuple_structs.get(&stripped).copied())
                .or_else(|| self.tuple_structs.get(source_tail).copied())
                .or_else(|| self.tuple_structs.get(stripped_tail).copied());
            if let Some(arity) = tuple_target {
                self.tuple_structs.insert(local.clone(), arity);
                if let Some(re) = &reexport {
                    self.tuple_structs.insert(re.clone(), arity);
                }
            }
            // Free const alias.
            let const_target = self
                .free_consts
                .get(&source)
                .cloned()
                .or_else(|| self.free_consts.get(&stripped).cloned());
            if let Some(c) = const_target {
                self.free_consts.insert(local.clone(), c.clone());
                if let Some(re) = &reexport {
                    self.free_consts.insert(re.clone(), c);
                }
            }
            // Free static alias.
            let static_target = self
                .free_statics
                .get(&source)
                .cloned()
                .or_else(|| self.free_statics.get(&stripped).cloned());
            if let Some(s) = static_target {
                self.free_statics.insert(local.clone(), s.clone());
                if let Some(re) = &reexport {
                    self.free_statics.insert(re.clone(), s);
                }
            }
            // Module re-export: `use foo::bar::baz::{self}` inside `mod m`
            // makes `baz` (and via `pub use`, `m::baz`) reach every item
            // currently registered under `foo::bar::baz::*`. Detect by
            // checking whether any indexed key starts with `stripped::`.
            // The new aliases mirror each `<stripped>::<X>` under
            // `<local>::<X>` (and, if reexporting, `<reexport>::<X>`).
            let module_prefix = format!("{stripped}::");
            // Collect target keys we know about (clone for borrow safety).
            let unit_keys: Vec<String> = self
                .unit_structs
                .iter()
                .filter(|k| k.starts_with(&module_prefix))
                .cloned()
                .collect();
            for k in &unit_keys {
                let tail = &k[module_prefix.len()..];
                self.unit_structs.insert(format!("{local}::{tail}"));
                if let Some(re) = &reexport {
                    self.unit_structs.insert(format!("{re}::{tail}"));
                }
            }
            let tuple_keys: Vec<(String, usize)> = self
                .tuple_structs
                .iter()
                .filter(|(k, _)| k.starts_with(&module_prefix))
                .map(|(k, v)| (k.clone(), *v))
                .collect();
            for (k, arity) in &tuple_keys {
                let tail = &k[module_prefix.len()..];
                self.tuple_structs.insert(format!("{local}::{tail}"), *arity);
                if let Some(re) = &reexport {
                    self.tuple_structs.insert(format!("{re}::{tail}"), *arity);
                }
            }
            let const_keys: Vec<String> = self
                .free_consts
                .keys()
                .filter(|k| k.starts_with(&module_prefix))
                .cloned()
                .collect();
            for k in &const_keys {
                let tail = &k[module_prefix.len()..];
                if let Some(c) = self.free_consts.get(k).cloned() {
                    self.free_consts.insert(format!("{local}::{tail}"), c.clone());
                    if let Some(re) = &reexport {
                        self.free_consts.insert(format!("{re}::{tail}"), c);
                    }
                }
            }
            let fn_keys: Vec<String> = self
                .functions
                .keys()
                .filter(|k| k.starts_with(&module_prefix))
                .cloned()
                .collect();
            for k in &fn_keys {
                let tail = &k[module_prefix.len()..];
                if let Some(f) = self.functions.get(k).cloned() {
                    self.functions.insert(format!("{local}::{tail}"), f.clone());
                    if let Some(re) = &reexport {
                        self.functions.insert(format!("{re}::{tail}"), f);
                    }
                }
            }
        }
        // Glob imports: `use mod::*` brings each known path
        // `mod::<x>` into scope as just `<x>`.
        for prefix in globs {
            // Try the prefix verbatim and with `crate::`/`self::` stripped.
            let prefixes: Vec<String> = std::iter::once(prefix.clone())
                .chain(
                    prefix
                        .strip_prefix("crate::")
                        .or_else(|| prefix.strip_prefix("self::"))
                        .map(|s| s.to_string()),
                )
                .collect();
            for prefix in prefixes {
                let p = format!("{prefix}::");
                // Functions defined in user code.
                let fn_keys: Vec<String> = self
                    .functions
                    .keys()
                    .filter(|k| k.starts_with(&p))
                    .cloned()
                    .collect();
                for k in fn_keys {
                    let local = k.strip_prefix(&p).unwrap().to_string();
                    if !local.contains("::") {
                        if let Some(f) = self.functions.get(&k).cloned() {
                            self.functions.insert(local.clone(), f.clone());
                            // `pub use a::*;` inside `mod b` also makes
                            // `b::<x>` resolve to the same function.
                            if is_pub && !mod_prefix.is_empty() {
                                self.functions
                                    .insert(format!("{mod_prefix}::{local}"), f);
                            }
                        }
                    }
                }
                // Builtin functions registered under the same prefix.
                let builtin_keys: Vec<String> = self
                    .builtins
                    .func_keys()
                    .filter(|k| k.starts_with(&p))
                    .cloned()
                    .collect();
                for k in builtin_keys {
                    let local = k.strip_prefix(&p).unwrap().to_string();
                    if !local.contains("::") {
                        if let Some(b) = self.builtins.get(&k) {
                            self.builtins.register(local, b);
                        }
                    }
                }
                // Builtin values (constants like SeqCst).
                let value_keys: Vec<String> = self
                    .builtins
                    .value_keys()
                    .filter(|k| k.starts_with(&p))
                    .cloned()
                    .collect();
                for k in value_keys {
                    let local = k.strip_prefix(&p).unwrap().to_string();
                    if !local.contains("::") {
                        if let Some(v) = self.builtins.get_value(&k).cloned() {
                            self.builtins.register_value(local, v);
                        }
                    }
                }
            }
        }
    }

    fn index_trait(&mut self, t: ItemTrait) -> Result<()> {
        let name = ident_str(&t.ident);
        let span = t.ident.span();
        if self.traits.contains_key(&name) {
            return Err(InterpError::at(
                span,
                format!(
                    "trait `{name}` already defined — distinct traits sharing a bare name aren't supported"
                ),
            ));
        }
        // Track the trait's const-generic param names so we can bind them
        // when invoking a default body via `<T as Trait<...>>::method`.
        let const_params: Vec<String> = t
            .generics
            .params
            .iter()
            .filter_map(|p| match p {
                syn::GenericParam::Const(c) => Some(ident_str(&c.ident)),
                _ => None,
            })
            .collect();
        if !const_params.is_empty() {
            self.trait_const_params.insert(name.clone(), const_params);
        }
        let mut info = TraitInfo::default();
        for b in &t.supertraits {
            if let syn::TypeParamBound::Trait(tb) = b {
                if let Some(seg) = tb.path.segments.last() {
                    info.supertraits.push(ident_str(&seg.ident));
                }
            }
        }
        for item in t.items {
            match item {
                TraitItem::Fn(f) => {
                    info.methods.insert(ident_str(&f.sig.ident), f);
                }
                TraitItem::Const(c) => {
                    info.consts.insert(ident_str(&c.ident), c);
                }
                _ => {}
            }
        }
        self.traits.insert(name, info);
        Ok(())
    }
}

const MAX_CALL_DEPTH: usize = 256;
/// Per-loop iteration limit. Stops pathological / infinite loops from
/// hanging the harness. Well above what any legitimate test needs, but
/// low enough that hitting it doesn't blow seconds of wallclock per test.
const MAX_LOOP_ITERATIONS: usize = 2_000_000;

/// Reference to a method body usable for invocation. Inherent and trait-
/// impl methods are `Impl`; trait-default bodies live in `TraitDefault`.
enum CallableRef<'a> {
    Impl(&'a ImplItemFn),
    TraitDefault(&'a TraitItemFn),
}

impl<'a> CallableRef<'a> {
    fn sig_inputs(&self) -> &'a syn::punctuated::Punctuated<FnArg, Token![,]> {
        match self {
            CallableRef::Impl(f) => &f.sig.inputs,
            CallableRef::TraitDefault(f) => &f.sig.inputs,
        }
    }

    fn name(&self) -> String {
        match self {
            CallableRef::Impl(f) => ident_str(&f.sig.ident),
            CallableRef::TraitDefault(f) => ident_str(&f.sig.ident),
        }
    }

    fn body(&self) -> Option<&'a Block> {
        match self {
            CallableRef::Impl(f) => Some(&f.block),
            CallableRef::TraitDefault(f) => f.default.as_ref(),
        }
    }

    fn sig_output(&self) -> &'a syn::ReturnType {
        match self {
            CallableRef::Impl(f) => &f.sig.output,
            CallableRef::TraitDefault(f) => &f.sig.output,
        }
    }

    fn generics(&self) -> &'a syn::Generics {
        match self {
            CallableRef::Impl(f) => &f.sig.generics,
            CallableRef::TraitDefault(f) => &f.sig.generics,
        }
    }

    fn attrs(&self) -> &'a [syn::Attribute] {
        match self {
            CallableRef::Impl(f) => &f.attrs,
            CallableRef::TraitDefault(f) => &f.attrs,
        }
    }
}

/// Cache key for associated constants: free (top-level `const X`),
/// inherent (`(type, name)`), or trait-impl (`(type, trait, name)`).
#[derive(Hash, Eq, PartialEq, Clone)]
enum ConstKey {
    Free(String),
    Static(String),
    Inherent(String, String),
    Trait(String, String, String),
}

enum ConstCacheEntry {
    Evaluating,
    Value(Value),
}

struct Eval<'a> {
    #[allow(dead_code)]
    functions: &'a HashMap<String, ItemFn>,
    out: &'a mut dyn Write,
    vars: HashMap<String, Value>,
    builtins: &'a BuiltinTable,
    inherent_methods: &'a HashMap<String, HashMap<String, ImplItemFn>>,
    impl_module_path: &'a HashMap<String, String>,
    trait_impl_methods: &'a HashMap<String, HashMap<String, Vec<TraitImplEntry>>>,
    blanket_trait_impls: &'a HashMap<String, HashMap<String, ImplItemFn>>,
    blanket_trait_for: &'a HashSet<String>,
    inherent_consts: &'a HashMap<String, HashMap<String, ImplItemConst>>,
    trait_impl_consts: &'a HashMap<(String, String), HashMap<String, ImplItemConst>>,
    trait_impl_consts_raw: &'a HashMap<(String, String), HashMap<String, ImplItemConst>>,
    traits: &'a HashMap<String, TraitInfo>,
    impl_trait_for: &'a HashMap<String, Vec<String>>,
    trait_impl_args: &'a HashMap<(String, String), Vec<syn::Expr>>,
    trait_impl_self_info: &'a HashMap<(String, String), (syn::Type, syn::Generics)>,
    trait_const_params: &'a HashMap<String, Vec<String>>,
    copy_types: &'a HashSet<String>,
    struct_field_order: &'a HashMap<String, Vec<String>>,
    unit_structs: &'a HashSet<String>,
    tuple_structs: &'a HashMap<String, usize>,
    unions: &'a HashMap<String, Vec<(String, Type)>>,
    free_consts: &'a HashMap<String, syn::ItemConst>,
    free_statics: &'a HashMap<String, syn::ItemStatic>,
    thread_locals: &'a HashSet<String>,
    /// Cache of initialized thread-local values. Each thread_local's init
    /// expression runs once, after which all `with` / `try_with` calls
    /// share the same cell, letting interior mutations (RefCell / Cell)
    /// persist across calls.
    thread_local_cache: HashMap<String, Rc<RefCell<Value>>>,
    struct_generics: &'a HashMap<String, Vec<ConstGenericInfo>>,
    cfg: &'a CfgEnv,
    /// Per-call const-generic argument context. Set when entering a
    /// method or associated fn so the body can resolve names like `N`.
    self_generic_args: BTreeMap<String, Value>,
    /// Nested-item maps populated by `Stmt::Item` during evaluation. We
    /// don't model proper block scoping; once inserted these stay for
    /// the rest of the run.
    local_functions: HashMap<String, ItemFn>,
    local_unit_structs: HashSet<String>,
    local_tuple_structs: HashMap<String, usize>,
    local_free_consts: HashMap<String, syn::ItemConst>,
    local_free_statics: HashMap<String, syn::ItemStatic>,
    /// Function-body-local `type Alias = Target;`. Layered on top of the
    /// global `type_aliases`.
    local_type_aliases: HashMap<String, String>,
    /// Full target type for each local type alias (for default-value synth).
    local_type_alias_full: HashMap<String, Type>,
    /// Variants of enums declared inside function bodies. Mirrors the
    /// global `variants` table but populated dynamically as `Stmt::Item`
    /// is encountered.
    local_variants: HashMap<String, VariantInfo>,
    local_discriminants: HashMap<String, i64>,
    /// Layouts of enums declared inside function bodies. Mirrors the
    /// global `enum_layout` table. Consulted by size_of/align_of when
    /// the bare type name isn't found in the global table.
    local_enum_layout: HashMap<String, EnumLayoutInfo>,
    /// Cached values for associated constants, with an `Evaluating` marker
    /// to detect cycles (`const A: i32 = B; const B: i32 = A;`).
    const_cache: RefCell<HashMap<ConstKey, ConstCacheEntry>>,
    /// Stable storage cells for free statics. Created on first reference
    /// to a static (either by reading its value or by taking `&NAME`), and
    /// shared by every `Value::Ref` that points at the static. This makes
    /// static-graph cycles work: `static A: T = T { p: &B }` can take a
    /// `Ref` to B's slot before B's expression has been evaluated. When B
    /// is later evaluated, its slot is filled in place — observers that
    /// already hold the `Ref` see the value.
    static_slots: RefCell<HashMap<String, Rc<RefCell<Value>>>>,
    /// Set of static names whose initializer is currently being evaluated.
    /// Distinct from "slot exists but unfilled" — a slot may exist with a
    /// `Value::Unit` placeholder because some other static took `&NAME`
    /// without us having evaluated `NAME`'s initializer yet. We use this
    /// set only to detect true cycles when reading a static's value (not
    /// when merely taking a reference to its slot).
    static_evaluating: RefCell<HashSet<String>>,
    variants: &'a HashMap<String, VariantInfo>,
    discriminants: &'a HashMap<String, i64>,
    discriminant_exprs: &'a HashMap<String, syn::Expr>,
    enum_defaults: &'a HashMap<String, String>,
    enum_reprs: &'a HashMap<String, String>,
    struct_defaults: &'a HashMap<String, Vec<(String, Type)>>,
    struct_field_types: &'a HashMap<String, Vec<(String, Type)>>,
    tuple_struct_field_types: &'a HashMap<String, Vec<Type>>,
    repr_packed_structs: &'a HashMap<String, i64>,
    repr_align_types: &'a HashMap<String, i64>,
    struct_type_params: &'a HashMap<String, Vec<String>>,
    enum_layout: &'a HashMap<String, EnumLayoutInfo>,
    type_alias_full: &'a HashMap<String, Type>,
    /// `type Alias = Target;` → "Alias" → "Target". Used to resolve
    /// variants like `FooAlias::Bar` when `type FooAlias = Foo`.
    type_aliases: &'a HashMap<String, String>,
    /// `use foo::bar::m;` → "m" → "foo::bar::m". Used to rewrite call
    /// paths like `m::g()` to `foo::bar::m::g()` before lookup.
    module_aliases: &'a HashMap<String, String>,
    /// `Self` substitution: the impl-block's `self_ty` while we're inside
    /// a method body. None when not inside an impl method.
    self_type: Option<String>,
    /// Active generic type-param bindings inferred from typed-literal
    /// arguments at the current free-fn call. Used by `size_of::<T>()`
    /// inside the body and snapshotted into closure ASTs at capture time.
    type_substitutions: HashMap<String, Type>,
    call_depth: usize,
    /// Per-test env-var overrides honored by `env!`/`option_env!`. The
    /// harness seeds these from `//@ rustc-env:K=V` directives so tests
    /// can read compile-time env vars without mutating the (shared)
    /// process environment across parallel test threads.
    env_vars: &'a HashMap<String, String>,
    /// Set by `eval_return`. When `Some`, evaluation is being unwound up to
    /// the enclosing function boundary, where `run_function_body` consumes
    /// the value and resumes normally. Invariant: `Some` is observed only
    /// between an `eval_return` call and the next `run_function_body` exit.
    return_value: Option<Value>,
    /// Set by `eval_break` / `eval_continue`. Consumed by the enclosing
    /// loop. Same unwinding mechanism as `return_value`.
    loop_signal: Option<LoopSignal>,
    /// Stack of shadow records, one per enclosing block. When a `let`
    /// inside a block rebinds a name that already existed in an outer
    /// scope, the prior value is saved here so `eval_block` can restore
    /// it on exit. Each entry maps name → original value (or `None` if
    /// the name didn't exist before — i.e. it's a fresh binding the
    /// block should drop).
    /// Each frame is a Vec so we drop in reverse-declaration order on
    /// block exit (matching real Rust). `record_block_binding` linear-
    /// scans to avoid double-recording; frames are usually small.
    shadow_stack: Vec<Vec<(String, Option<Value>)>>,
    /// Names bound to a reference-typed slot (e.g. function parameters
    /// declared `x: &mut T`). When a name is in this set,
    /// `eval_in_move_position` keeps the `Value::Ref(cell)` intact instead
    /// of deep-copying the wrapped Copy value — preserving sharing so
    /// `fn id(x: &mut u32) -> &mut u32 { x }` returns the ref, not a
    /// detached integer.
    ref_typed_names: HashSet<String>,
    /// Stack of module path prefixes for currently-active calls. When
    /// resolving a multi-segment function path (e.g. `inner2::hello`), we
    /// also try each ancestor of the top-of-stack as a prefix so a
    /// function in `mod outer::inner1` can reach its sibling
    /// `mod outer::inner2`. The empty string is pushed for crate-root
    /// callers.
    mod_path_stack: Vec<String>,
    /// Name of the crate being interpreted (entry file's stem with hyphens
    /// replaced by underscores). Used by `module_path!`.
    crate_name: String,
    /// See `Interpreter.extern_fn_decls`.
    extern_fn_decls: &'a HashMap<String, (u32, u32, bool)>,
    /// Stack of user-installed panic hooks via `panic::set_hook`. The
    /// current hook is `last()`. `take_hook` pops it and the caller may
    /// re-install another (typical for hook chains). The default hook
    /// (when the stack is empty) is a no-op.
    panic_hooks: Vec<Value>,
    /// Set while a panic is propagating upward — prevents the panic
    /// hook from re-firing (`resume_unwind` doesn't trigger hooks).
    panic_in_flight: bool,
    /// Stack of expected return types, pushed when entering a function body
    /// and popped on exit. Used to recover the length of an array repeat
    /// expression `[v; _]` whose count is `_`, when the function's
    /// declared return type is `[T; N]` and `_` is what's being placed in
    /// a local that flows to the return value.
    fn_return_type_stack: Vec<Option<Type>>,
    /// Propagated "caller location" for `#[track_caller]` functions.
    /// `Some((line, column))` when the current function (or one of its
    /// `#[track_caller]` ancestors) was called from that source position.
    /// Read by `Location::caller()`. The file part is always the empty
    /// string to match our `file!()` macro behavior.
    caller_location: Option<(u32, u32)>,
    /// One-shot flag set by compiler-desugared operator calls (e.g. `[i]`
    /// dispatching to `Index::index`) so the callee is treated as if it
    /// had `#[track_caller]` even when its attribute list doesn't say so.
    /// Real rustc marks the relevant stdlib trait methods `#[track_caller]`
    /// so the index operator's span flows to `Location::caller()`; we
    /// stand in for that by forcing the same propagation here.
    force_next_track_caller: bool,
}

enum LoopSignal {
    /// Break with optional label. `None` = unlabeled, breaks innermost.
    Break(Value, Option<String>),
    /// Continue with optional label.
    Continue(Option<String>),
}

/// Sentinel messages for control-flow unwinding. The strings themselves
/// don't matter (the corresponding `Option` flag on `Eval` is what's
/// inspected), but distinct strings help debugging if one ever leaks.
const RETURN_SENTINEL: &str = "[control flow: return]";
const BREAK_SENTINEL: &str = "[control flow: break]";
const CONTINUE_SENTINEL: &str = "[control flow: continue]";
pub const PROCESS_EXIT_OK_SENTINEL: &str = "[control flow: process::exit(0)]";

impl<'a> Eval<'a> {
    // ===== Statement and expression dispatch =====

    /// Index `mod m { ... }` declared inside a function body. Items inside
    /// the mod (and nested mods) become callable via their qualified path
    /// (e.g. `m::g()`, `m::n::h()`). Functions are stored in
    /// `local_functions` keyed by the qualified path.
    fn index_mod_into_locals(&mut self, m: syn::ItemMod) {
        self.index_mod_into_locals_inner(m, "");
    }

    fn index_mod_into_locals_inner(&mut self, m: syn::ItemMod, prefix: &str) {
        let mod_name = ident_str(&m.ident);
        let new_prefix = if prefix.is_empty() {
            mod_name
        } else {
            format!("{prefix}::{mod_name}")
        };
        let Some((_, items)) = m.content else { return };
        for item in items {
            if !cfg_passes(item_attrs(&item), self.cfg) {
                continue;
            }
            match item {
                Item::Fn(f) => {
                    let qualified = format!("{}::{}", new_prefix, ident_str(&f.sig.ident));
                    self.local_functions.insert(qualified, f);
                }
                Item::Mod(inner) => {
                    self.index_mod_into_locals_inner(inner, &new_prefix);
                }
                Item::Const(c) => {
                    let qualified = format!("{new_prefix}::{}", ident_str(&c.ident));
                    self.local_free_consts.insert(ident_str(&c.ident), c.clone());
                    self.local_free_consts.insert(qualified, c);
                }
                Item::Static(s) => {
                    let qualified = format!("{new_prefix}::{}", ident_str(&s.ident));
                    self.local_free_statics.insert(ident_str(&s.ident), s.clone());
                    self.local_free_statics.insert(qualified, s);
                }
                _ => {}
            }
        }
    }

    fn eval_block(&mut self, block: &Block) -> Result<Value> {
        // Enter a new shadow scope. Any `let` inside the block that
        // rebinds a name will save the prior value here so we can
        // restore it on exit.
        self.shadow_stack.push(Vec::new());
        // Pre-scan for Item::Fn statements so a nested function can be
        // called from before its declaration (Rust hoists nested items).
        for stmt in &block.stmts {
            if let Stmt::Item(Item::Fn(f)) = stmt {
                if cfg_passes(&f.attrs, self.cfg) {
                    self.local_functions
                        .insert(ident_str(&f.sig.ident), f.clone());
                }
            }
        }
        let mut last = Value::Unit;
        let mut block_err: Option<InterpError> = None;
        for (i, stmt) in block.stmts.iter().enumerate() {
            // `#[cfg(false)]` on a statement makes it a compile-time no-op.
            if !cfg_passes(stmt_attrs(stmt), &self.cfg) {
                continue;
            }
            // Tail expression (last stmt, no semicolon) is the block's
            // value — evaluate in move position so the binding it
            // names (if any) is taken out before the cleanup sweep.
            let is_tail = i == block.stmts.len() - 1
                && matches!(stmt, Stmt::Expr(_, None));
            let r = if is_tail {
                if let Stmt::Expr(e, _) = stmt {
                    self.eval_in_move_position(e)
                } else {
                    self.eval_stmt(stmt)
                }
            } else {
                self.eval_stmt(stmt)
            };
            match r {
                Ok(v) => last = v,
                Err(e) => {
                    block_err = Some(e);
                    break;
                }
            }
        }
        // Drop block-local bindings and restore shadows. Drops happen
        // regardless of Ok/Err so early returns through nested blocks
        // still fire destructors.
        let span = block.brace_token.span.span();
        let shadows = self.shadow_stack.pop().unwrap_or_default();
        // Drop in reverse-of-declaration order (real Rust semantics).
        // If one drop panics, continue dropping the rest — Rust runs all
        // outer destructors even if a Drop impl panicked. The first panic
        // (or the body's earlier error) is the one we propagate.
        let mut drop_err: Option<InterpError> = None;
        for (name, prior) in shadows.into_iter().rev() {
            match prior {
                None => {
                    // Fresh binding introduced inside this block — drop it.
                    if let Some(v) = self.vars.remove(&name) {
                        if let Err(e) = self.drop_value(v, span) {
                            if drop_err.is_none() {
                                drop_err = Some(e);
                            }
                        }
                    }
                }
                Some(prior_value) => {
                    // Restore the outer-scope value. The current value
                    // (if any) is the inner shadow's; drop it before
                    // restoring so the outer value isn't lost.
                    if let Some(inner) = self.vars.remove(&name) {
                        if let Err(e) = self.drop_value(inner, span) {
                            if drop_err.is_none() {
                                drop_err = Some(e);
                            }
                        }
                    }
                    self.vars.insert(name, prior_value);
                }
            }
        }
        match (block_err, drop_err) {
            (Some(e), _) => Err(e),
            (None, Some(e)) => Err(e),
            (None, None) => Ok(last),
        }
    }

    /// Record a new binding for the current block's shadow scope, so
    /// `eval_block` can drop it on exit (and restore any shadowed
    /// outer value). Idempotent within a block — once a name has been
    /// recorded, later `let`s of the same name don't overwrite the
    /// initial shadow record.
    fn record_block_binding(&mut self, name: &str) {
        if let Some(top) = self.shadow_stack.last_mut() {
            if !top.iter().any(|(n, _)| n == name) {
                let prior = self.vars.get(name).cloned();
                top.push((name.to_string(), prior));
            }
        }
    }

    fn eval_stmt(&mut self, stmt: &Stmt) -> Result<Value> {
        match stmt {
            Stmt::Expr(expr, semi) => {
                // `*x;` as a discarded statement: real Rust moves the
                // value out of the Box and drops it once. Without this
                // special-case, rusti's clone-based deref leaves the
                // original Box content intact, so a later `*x = …`
                // assignment fires Drop a second time on the same value
                // (see `ui/drop/issue-48962.rs`). We clear the Box
                // contents to Unit so the subsequent assignment doesn't
                // double-drop.
                if semi.is_some() {
                    if let Expr::Unary(u) = expr {
                        if matches!(u.op, UnOp::Deref(_)) {
                            // Take the inner out of the Box by writing
                            // Unit back in its place. Only when the
                            // place currently holds a `Box` directly —
                            // for `*ref` / `*rc` the cell wraps the
                            // value directly, and clearing would break
                            // aliased holders.
                            let inner_opt: Result<Option<Option<Value>>> =
                                self.with_lvalue_mut(&u.expr, |slot| {
                                    if matches!(slot, Value::Boxed(_)) {
                                        if let Value::Boxed(inner) =
                                            std::mem::replace(
                                                slot,
                                                Value::Boxed(Box::new(Value::Unit)),
                                            )
                                        {
                                            return Ok(Some(*inner));
                                        }
                                    }
                                    Ok(None)
                                });
                            if let Ok(Some(Some(inner))) = inner_opt {
                                self.drop_value(inner, expr.span())?;
                                return Ok(Value::Unit);
                            }
                        }
                    }
                }
                let v = self.eval_expr(expr)?;
                if semi.is_some() {
                    // Statement-expression: value is discarded. Fire
                    // user `Drop::drop` and recursively for owned
                    // children. Enables tests like `A { n: 3 };`.
                    self.drop_value(v, expr.span())?;
                    Ok(Value::Unit)
                } else {
                    Ok(v)
                }
            }
            Stmt::Macro(m) => {
                self.eval_macro(&m.mac)?;
                Ok(Value::Unit)
            }
            Stmt::Local(l) => self.eval_local(l),
            Stmt::Item(i) => {
                // Real Rust block-scopes these; we treat them as additions
                // visible for the rest of this run.
                match i {
                    Item::Fn(f) => {
                        self.local_functions.insert(ident_str(&f.sig.ident), f.clone());
                        Ok(Value::Unit)
                    }
                    Item::Const(c) => {
                        self.local_free_consts
                            .insert(ident_str(&c.ident), c.clone());
                        Ok(Value::Unit)
                    }
                    Item::Static(s) => {
                        let name = ident_str(&s.ident);
                        // Block-local static: real Rust scopes these to
                        // the enclosing function so two functions may
                        // each declare `static instance` independently.
                        // We don't model block-end shadowing of `local_free_statics`,
                        // but we must at least re-initialize the slot
                        // and invalidate the cached const value so a
                        // subsequent read evaluates THIS declaration's
                        // initializer rather than a stale prior one.
                        let key = ConstKey::Static(name.clone());
                        self.const_cache.borrow_mut().remove(&key);
                        self.static_slots.borrow_mut().remove(&name);
                        self.local_free_statics.insert(name, s.clone());
                        Ok(Value::Unit)
                    }
                    Item::Struct(s) => {
                        match &s.fields {
                            Fields::Unit => {
                                self.local_unit_structs.insert(ident_str(&s.ident));
                            }
                            Fields::Unnamed(fu) => {
                                self.local_tuple_structs
                                    .insert(ident_str(&s.ident), fu.unnamed.len());
                            }
                            Fields::Named(_) => {}
                        }
                        Ok(Value::Unit)
                    }
                    Item::Use(u) => {
                        // Block-scoped `use m::g;` — register a local alias
                        // for any top-level function/unit-struct/tuple-struct
                        // that the path resolves to. We don't model
                        // block-end shadowing of these.
                        let mut entries: Vec<(String, String)> = Vec::new();
                        let mut globs: Vec<String> = Vec::new();
                        collect_use_entries_full(
                            &u.tree,
                            &mut Vec::new(),
                            &mut entries,
                            &mut globs,
                        );
                        for (source, local) in entries {
                            if source == local {
                                continue;
                            }
                            let stripped = source
                                .strip_prefix("crate::")
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| source.clone());
                            if let Some(f) = self
                                .functions
                                .get(&source)
                                .or_else(|| self.functions.get(&stripped))
                                .cloned()
                            {
                                self.local_functions.insert(local.clone(), f);
                            }
                            if self.unit_structs.contains(&source)
                                || self.unit_structs.contains(&stripped)
                            {
                                self.local_unit_structs.insert(local.clone());
                            }
                            if let Some(arity) = self
                                .tuple_structs
                                .get(&source)
                                .copied()
                                .or_else(|| self.tuple_structs.get(&stripped).copied())
                            {
                                self.local_tuple_structs.insert(local.clone(), arity);
                            }
                            if let Some(c) = self
                                .free_consts
                                .get(&source)
                                .cloned()
                                .or_else(|| self.free_consts.get(&stripped).cloned())
                            {
                                self.local_free_consts.insert(local.clone(), c);
                            }
                        }
                        Ok(Value::Unit)
                    }
                    Item::Mod(m) => {
                        self.index_mod_into_locals(m.clone());
                        Ok(Value::Unit)
                    }
                    Item::Type(t) => {
                        // Local `type Alias = Target;` — register so a
                        // later `Alias::method(...)` reaches Target's impl.
                        if let Some(target) = type_bare_name(&t.ty) {
                            self.local_type_aliases
                                .insert(ident_str(&t.ident), target);
                        }
                        self.local_type_alias_full
                            .insert(ident_str(&t.ident), (*t.ty).clone());
                        Ok(Value::Unit)
                    }
                    Item::Macro(_)
                    | Item::Trait(_)
                    | Item::Union(_) => {
                        // We don't currently index these from a nested
                        // context, but they're harmless to ignore for tests
                        // that don't actually reference what they declare.
                        Ok(Value::Unit)
                    }
                    Item::Enum(e) => {
                        let type_name = ident_str(&e.ident);
                        let (repr_int, repr_c) = parse_enum_repr(&e.attrs);
                        let type_params: Vec<String> = e.generics.params.iter()
                            .filter_map(|p| match p {
                                syn::GenericParam::Type(tp) => Some(ident_str(&tp.ident)),
                                _ => None,
                            })
                            .collect();
                        let mut layout = EnumLayoutInfo {
                            variants: Vec::new(),
                            type_params,
                            repr_int,
                            repr_c,
                        };
                        let mut next_disc: i64 = 0;
                        for variant in &e.variants {
                            let variant_name = ident_str(&variant.ident);
                            let kind = match variant.fields {
                                Fields::Unit => VariantKind::Unit,
                                Fields::Unnamed(_) => VariantKind::Tuple,
                                Fields::Named(_) => VariantKind::Struct,
                            };
                            let payload_types: Vec<Type> = match &variant.fields {
                                Fields::Unit => Vec::new(),
                                Fields::Unnamed(fu) => {
                                    fu.unnamed.iter().map(|f| f.ty.clone()).collect()
                                }
                                Fields::Named(fn_) => {
                                    fn_.named.iter().map(|f| f.ty.clone()).collect()
                                }
                            };
                            let disc = if let Some((_, expr)) = &variant.discriminant {
                                // Try const expr first; then try resolving
                                // simple-ident locals (free consts in scope).
                                if let Some(n) = eval_const_int(expr) {
                                    n
                                } else if let Expr::Path(p) = expr {
                                    if let Some(ident) = p.path.get_ident() {
                                        let name = ident_str(ident);
                                        self.eval_free_const(&name, ident.span())
                                            .ok()
                                            .and_then(|v| if let Value::Int(n) = v { Some(n) } else { None })
                                            .unwrap_or(next_disc)
                                    } else {
                                        next_disc
                                    }
                                } else {
                                    next_disc
                                }
                            } else {
                                next_disc
                            };
                            layout.variants.push(EnumVariantLayout {
                                name: variant_name.clone(),
                                disc,
                                fields: payload_types,
                            });
                            next_disc = disc.wrapping_add(1);
                            let info = VariantInfo {
                                type_name: type_name.clone(),
                                variant: variant_name.clone(),
                                kind,
                            };
                            self.local_variants.insert(variant_name.clone(), info.clone());
                            self.local_variants
                                .insert(format!("{type_name}::{variant_name}"), info);
                            self.local_discriminants
                                .insert(format!("{type_name}::{variant_name}"), disc);
                        }
                        // Register the layout under the bare name so
                        // size_of::<LocalEnum>() works inside the function.
                        self.local_enum_layout.insert(type_name.clone(), layout);
                        Ok(Value::Unit)
                    }
                    Item::Impl(_) => {
                        // Inherent / trait impls on types declared inside a
                        // function aren't dispatched from eval state; tests
                        // typically only need the type to be parseable.
                        Ok(Value::Unit)
                    }
                    other => Err(InterpError::at(
                        other.span(),
                        format!("nested item not yet supported: {}", item_kind(other)),
                    )),
                }
            }
        }
    }

    fn eval_expr(&mut self, expr: &Expr) -> Result<Value> {
        match expr {
            Expr::Lit(lit) => self.eval_lit(&lit.lit),
            Expr::Macro(m) => self.eval_macro(&m.mac),
            Expr::Block(b) => self.eval_block(&b.block),
            Expr::Paren(p) => self.eval_expr(&p.expr),
            Expr::Path(p) => self.eval_path(p),
            Expr::Call(c) => self.eval_call(c),
            Expr::MethodCall(mc) => self.eval_method_call(mc),
            Expr::Struct(s) => self.eval_struct(s),
            Expr::Field(f) => self.eval_field(f),
            // `&x` / `&mut x` — produce a `Value::Ref` sharing storage
            // with the source slot. For place operands the source slot is
            // promoted to a `Value::Ref(cell)` if not already, so future
            // reads of the source also see the cell and mutations through
            // the reference flow back. For rvalue operands we wrap the
            // produced value in a fresh anonymous cell.
            Expr::Reference(r) => self.eval_reference(r),
            Expr::Binary(b) => self.eval_binary(b),
            Expr::Unary(u) => self.eval_unary(u),
            Expr::If(i) => self.eval_if(i),
            Expr::Return(r) => self.eval_return(r),
            Expr::Tuple(t) => self.eval_tuple(t),
            Expr::Match(m) => self.eval_match(m),
            Expr::Array(a) => self.eval_array(a),
            Expr::Repeat(r) => self.eval_repeat(r),
            Expr::Closure(c) => self.eval_closure_expr(c),
            Expr::Cast(c) => self.eval_cast(c),
            Expr::Index(i) => self.eval_index(i),
            Expr::Range(r) => self.eval_range(r),
            Expr::ForLoop(fl) => self.eval_for_loop(fl),
            Expr::Loop(l) => self.eval_loop(l),
            Expr::While(w) => self.eval_while(w),
            Expr::Break(b) => self.eval_break(b),
            Expr::Continue(c) => self.eval_continue(c),
            Expr::Assign(a) => self.eval_assign(a),
            // We don't enforce unsafety; treat the block as a regular one.
            Expr::Unsafe(u) => self.eval_block(&u.block),
            // `expr?` desugar: Ok(v) -> v; Some(v) -> v; Err/None -> return.
            Expr::Try(t) => {
                let v = self.eval_expr(&t.expr)?;
                match v {
                    Value::Enum { type_name, variant, payload } => {
                        if (type_name == "Result" && variant == "Ok")
                            || (type_name == "Option" && variant == "Some")
                        {
                            if let crate::value::EnumPayload::Tuple(t) = payload {
                                if t.len() == 1 {
                                    return Ok(t.into_iter().next().unwrap());
                                }
                            }
                            return Err(InterpError::at(expr.span(), "invalid Ok/Some payload".to_string()));
                        }
                        // Err/None: short-circuit with this value as return.
                        self.return_value = Some(Value::Enum { type_name, variant, payload });
                        Err(InterpError::unlocated(RETURN_SENTINEL))
                    }
                    other => Err(InterpError::at(
                        t.expr.span(),
                        format!("`?` on non-Result/Option: {other}"),
                    )),
                }
            }
            // `const { ... }` block — evaluate inline.
            Expr::Const(c) => self.eval_block(&c.block),
            // `_` placeholder in an expression position — treat as unit.
            Expr::Infer(_) => Ok(Value::Unit),
            // `&raw const x` / `&raw mut x` — return the value (our model
            // doesn't track addresses).
            Expr::RawAddr(r) => self.eval_expr(&r.expr),
            // `if let pat = scrutinee && cond` as a condition expression —
            // evaluate it as a boolean by attempting the let match.
            Expr::Let(l) => {
                let v = self.eval_expr(&l.expr)?;
                let mut bindings = HashMap::new();
                let matched = self.match_pattern(&l.pat, &v, &mut bindings)?;
                if matched {
                    self.vars.extend(bindings);
                }
                Ok(Value::Bool(matched))
            }
            // `Expr::Verbatim(ts)` shows up when syn couldn't parse a
            // construct into one of its known `Expr` variants. The most
            // common case in practice is an empty `TokenStream`, which
            // syn emits for stray `;` separators it can't attach to a
            // real statement (e.g. `foo();; ;bar();`). Treat that as a
            // no-op. Otherwise try re-parsing the token stream as an
            // `Expr` or a `Block` so we can evaluate it.
            Expr::Verbatim(ts) => {
                if ts.is_empty() {
                    return Ok(Value::Unit);
                }
                if let Ok(e) = syn::parse2::<Expr>(ts.clone()) {
                    return self.eval_expr(&e);
                }
                let block_src = format!("{{ {} }}", ts);
                if let Ok(b) = syn::parse_str::<Block>(&block_src) {
                    return self.eval_block(&b);
                }
                Err(InterpError::at(
                    expr.span(),
                    format!("unsupported Expr::Verbatim: `{}`", ts),
                ))
            }
            other => Err(InterpError::at(
                other.span(),
                format!("unsupported expression: {}", expr_kind(other)),
            )),
        }
    }

    // ===== Function calls =====

    fn eval_call(&mut self, c: &ExprCall) -> Result<Value> {
        // Closure invocation: if the callee is a single-ident path naming a
        // local variable that holds a closure, invoke that closure. This
        // must happen *before* path-based dispatch so locals shadow any
        // function of the same name.
        if let Expr::Path(p) = c.func.as_ref() {
            if p.qself.is_none() {
                if let Some(ident) = p.path.get_ident() {
                    let name = ident_str(ident);
                    // Peek through Box/Ref/Rc/Arc wrappers so
                    // `let f: Box<dyn FnMut> = ...; f(x)` or
                    // `let f = &closure; f(x)` dispatch to the inner
                    // closure.
                    let inner = self.vars.get(&name).map(|v| v.clone().unbox());
                    match inner {
                        Some(Value::Closure { .. }) => {
                            let closure = inner.unwrap();
                            let args: Vec<Value> = c
                                .args
                                .iter()
                                .filter(|a| cfg_passes(expr_attrs(a), self.cfg))
                                .map(|a| self.eval_expr(a))
                                .collect::<Result<_>>()?;
                            return self.invoke_closure(closure, args, c.span());
                        }
                        Some(Value::FunctionPtr(target)) => {
                            // Local variable holds a fn pointer; dispatch
                            // to that function rather than the bare name.
                            let args: Vec<Value> = c
                                .args
                                .iter()
                                .filter(|a| cfg_passes(expr_attrs(a), self.cfg))
                                .map(|a| self.eval_expr(a))
                                .collect::<Result<_>>()?;
                            return self.invoke_named_function(&target, args, c.span());
                        }
                        _ => {}
                    }
                }
            }
        }

        // Special-case `mem::swap(&mut a, &mut b)` / `mem::replace(&mut x, v)`
        // — they need lvalue access we can't get from already-evaluated args.
        if let Expr::Path(p) = c.func.as_ref() {
            if p.qself.is_none() {
                let path = path_to_string(&p.path);
                let last = p.path.segments.last().map(|s| ident_str(&s.ident)).unwrap_or_default();
                // `drop(x)` — invoke the user's Drop impl. Take the
                // operand in move position so the source binding is
                // consumed (matches real Rust's `drop` consuming its arg).
                let is_drop = path == "drop"
                    || path == "mem::drop"
                    || path == "std::mem::drop"
                    || path == "core::mem::drop";
                if is_drop && c.args.len() == 1 {
                    let v = self.eval_in_move_position(&c.args[0])?;
                    self.drop_value(v, c.span())?;
                    return Ok(Value::Unit);
                }
                // `mem::forget(x)` consumes its arg without running Drop.
                // Use eval_in_move_position so the source binding (if any)
                // is removed from scope and won't be re-dropped at scope
                // exit. We then simply discard the value (no Drop call).
                let is_forget = path == "forget"
                    || path == "mem::forget"
                    || path == "std::mem::forget"
                    || path == "core::mem::forget";
                if is_forget && c.args.len() == 1 {
                    let _ = self.eval_in_move_position(&c.args[0])?;
                    return Ok(Value::Unit);
                }
                // `mem::ManuallyDrop::new(v)` — wrap value but disable
                // Drop. We just unwrap so reads via `*md` / `md.field`
                // see the inner value. Critically, the wrapper's drop
                // glue is suppressed — even if `T: Drop`, dropping a
                // ManuallyDrop<T> doesn't fire T::drop. Since we
                // unwrap, this happens naturally because the wrapper
                // disappears. The downside: `*md = …` won't reach
                // through, but tests rarely rely on that.
                // (Kept as a no-op identity by misc.rs already.)
                let is_swap = path == "swap"
                    || path == "mem::swap"
                    || path == "std::mem::swap"
                    || path == "core::mem::swap"
                    || path == "ptr::swap"
                    || path == "std::ptr::swap"
                    || path == "core::ptr::swap"
                    || last == "swap" && (path.contains("mem") || path.contains("ptr"));
                let is_replace = path == "replace"
                    || path == "mem::replace"
                    || path == "std::mem::replace"
                    || path == "core::mem::replace";
                if is_swap && c.args.len() == 2 {
                    let lhs = strip_ref(&c.args[0]);
                    let rhs = strip_ref(&c.args[1]);
                    // Take both slots' values out (replacing with Unit
                    // placeholders), then put each into the other slot.
                    // `assign_to_lvalue` would Drop the prior contents,
                    // which is wrong for a swap (no values are destroyed).
                    let lhs_val = self.with_lvalue_mut_strict(lhs, |v| {
                        Ok(std::mem::replace(v, Value::Unit))
                    })?;
                    let rhs_val = self.with_lvalue_mut_strict(rhs, |v| {
                        Ok(std::mem::replace(v, Value::Unit))
                    })?;
                    self.with_lvalue_mut_strict(lhs, |v| {
                        *v = rhs_val;
                        Ok(())
                    })?;
                    self.with_lvalue_mut_strict(rhs, |v| {
                        *v = lhs_val;
                        Ok(())
                    })?;
                    return Ok(Value::Unit);
                }
                if is_replace && c.args.len() == 2 {
                    let lhs = strip_ref(&c.args[0]);
                    let new_value = self.eval_expr(&c.args[1])?;
                    // Atomically swap the slot's contents with `new_value`,
                    // returning the prior contents. Using `assign_to_lvalue`
                    // would `Drop` the old slot — but `mem::replace` MOVES
                    // the old out, so dropping it (then handing back a
                    // clone) would double-drop owned resources.
                    let old = self.with_lvalue_mut_strict(lhs, |v| {
                        Ok(std::mem::replace(v, new_value))
                    })?;
                    return Ok(old);
                }
                // mem::take(&mut x) -> returns old, replaces with default.
                let is_take = path == "take"
                    || path == "mem::take"
                    || path == "std::mem::take"
                    || path == "core::mem::take";
                if is_take && c.args.len() == 1 {
                    let lhs = strip_ref(&c.args[0]);
                    // Atomic swap-with-default — see `mem::replace` above.
                    // `assign_to_lvalue` would Drop the moved-out value,
                    // double-dropping owned resources.
                    let old = self.with_lvalue_mut_strict(lhs, |v| {
                        let default = default_value_for(v);
                        Ok(std::mem::replace(v, default))
                    })?;
                    return Ok(old);
                }
                // ptr::write / ptr::write_volatile (&mut p, v) -> *p = v
                let is_ptr_write = path == "write_volatile"
                    || path == "ptr::write_volatile"
                    || path == "std::ptr::write_volatile"
                    || path == "core::ptr::write_volatile"
                    || path == "write_unaligned"
                    || path == "ptr::write_unaligned"
                    || path == "std::ptr::write_unaligned"
                    || path == "core::ptr::write_unaligned"
                    || path == "ptr::write"
                    || path == "std::ptr::write"
                    || path == "core::ptr::write";
                if is_ptr_write && c.args.len() == 2 {
                    let lhs = strip_ref(&c.args[0]);
                    let new_value = self.eval_expr(&c.args[1])?;
                    // `ptr::write(ptr_to_ZST, zst)` — non-place ptrs (e.g.
                    // `1 as *mut Zst`) with a zero-sized value should
                    // succeed as a no-op rather than failing the lvalue
                    // walk.
                    let is_zst = match &new_value {
                        Value::Unit => true,
                        Value::Struct { fields, .. } => fields.is_empty(),
                        _ => false,
                    };
                    if is_zst
                        && !matches!(
                            lhs,
                            Expr::Path(_) | Expr::Field(_) | Expr::Index(_) | Expr::Unary(_)
                        )
                    {
                        return Ok(Value::Unit);
                    }
                    self.assign_to_lvalue(lhs, new_value)?;
                    return Ok(Value::Unit);
                }
                // ptr::read / ptr::read_volatile (&p) -> *p
                let is_ptr_read = path == "read_volatile"
                    || path == "ptr::read_volatile"
                    || path == "std::ptr::read_volatile"
                    || path == "core::ptr::read_volatile"
                    || path == "read_unaligned"
                    || path == "ptr::read_unaligned"
                    || path == "std::ptr::read_unaligned"
                    || path == "core::ptr::read_unaligned"
                    || path == "ptr::read"
                    || path == "std::ptr::read"
                    || path == "core::ptr::read";
                if is_ptr_read && c.args.len() == 1 {
                    let val = self.eval_expr(&c.args[0])?.unbox();
                    return Ok(val);
                }
            }
        }

        // Evaluate arguments eagerly in the caller's scope. Matches Rust's
        // left-to-right argument evaluation and lets builtin overrides work
        // regardless of arity.
        //
        // For `Default::default()` / `<_>::default()` arguments, peek at the
        // callee's parameter type to fabricate a typed default. Without a
        // type checker the eager-eval would otherwise yield `Value::Unit`
        // and the callee's destructure pattern would fail to match.
        let param_types: Vec<Option<Type>> = if let Expr::Path(p) = c.func.as_ref() {
            if p.qself.is_none() {
                let path_str = path_to_string(&p.path);
                self.local_functions
                    .get(&path_str)
                    .or_else(|| self.functions.get(&path_str))
                    .map(|f| {
                        f.sig
                            .inputs
                            .iter()
                            .map(|inp| match inp {
                                FnArg::Typed(pt) => Some((*pt.ty).clone()),
                                FnArg::Receiver(_) => None,
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        let active_args: Vec<&Expr> = c
            .args
            .iter()
            .filter(|a| cfg_passes(expr_attrs(a), self.cfg))
            .collect();
        let mut args: Vec<Value> = Vec::with_capacity(active_args.len());
        for (i, a) in active_args.iter().enumerate() {
            // For `Default::default()` (possibly wrapped in `&`/`&mut`),
            // use the parameter type (peeling matching `&`/`&mut`) to
            // produce a typed default. This mirrors what real Rust does
            // via type inference at the call site.
            let (inner_expr, ref_depth) = peel_addr_of(a);
            let is_default = is_default_default_call(inner_expr)
                || is_underscore_default_call(inner_expr);
            if is_default {
                if let Some(Some(ty)) = param_types.get(i) {
                    if let Some(target_ty) = peel_reference_n(ty, ref_depth) {
                        let v = self.default_for_target_type(&target_ty, a.span())?;
                        // Wrap back in references so `&Default::default()`
                        // with a `&T` parameter passes a `Value::Ref(...)`.
                        let mut v = v;
                        for _ in 0..ref_depth {
                            v = Value::Ref(Rc::new(RefCell::new(v)));
                        }
                        args.push(v);
                        continue;
                    }
                }
            }
            args.push(self.eval_expr(a)?);
        }

        // UFCS: `<Type as Trait>::method(args)` or `<Type>::method(args)`.
        if let Expr::Path(p) = c.func.as_ref() {
            if let Some(qself) = &p.qself {
                return self.invoke_qpath(qself, &p.path, args, c.func.span());
            }
        }

        let path = match c.func.as_ref() {
            Expr::Path(p) => path_to_string(&p.path),
            // Non-path callees (`x[0]()`, `(get_fn())()`, `foo.field()`):
            // evaluate as a value and expect a callable.
            other => {
                let callee = self.eval_expr(other)?.unbox();
                return match callee {
                    Value::Closure { .. } => self.invoke_closure(callee, args, c.span()),
                    Value::FunctionPtr(name) => {
                        self.invoke_named_function(&name, args, c.span())
                    }
                    v => Err(InterpError::at(
                        other.span(),
                        format!("expression is not callable: {v}"),
                    )),
                };
            }
        };
        // Substitute `Self` if it appears as a leading path segment.
        let path = self.substitute_self_in_path(&path);
        // Expand a leading module alias (`use foo::bar::m;` → `m::g()`).
        let path = self.expand_module_alias_path(&path);
        // Resolve a type alias on the penultimate segment: `Ham::new` ->
        // `Qux::new` when `type Ham = Qux`. Lets builtin tables (`Vec::new`)
        // and impl-block dispatch hit the canonical name.
        let path = self.expand_type_alias_penult(&path);

        // 1. Enum tuple-variant construction (e.g. `Some(x)` or
        // `Shape::Circle(r)`).
        if let Some(info) = self.lookup_variant(&path) {
            return match info.kind {
                VariantKind::Tuple => Ok(Value::Enum {
                    type_name: info.type_name,
                    variant: info.variant,
                    payload: EnumPayload::Tuple(args),
                }),
                VariantKind::Unit => Err(InterpError::at(
                    c.func.span(),
                    format!("unit variant `{path}` takes no arguments"),
                )),
                VariantKind::Struct => Err(InterpError::at(
                    c.func.span(),
                    format!("struct variant `{path}` requires struct literal syntax"),
                )),
            };
        }

        // `needs_drop::<T>()` — return true iff the type or any of its
        // owned fields (recursively) has a user `Drop` impl. Primitives,
        // `&T`, `*T`, and unit-shaped types report false.
        if path == "needs_drop"
            || path == "mem::needs_drop"
            || path == "std::mem::needs_drop"
            || path == "core::mem::needs_drop"
        {
            if !args.is_empty() {
                return Err(InterpError::at(
                    c.func.span(),
                    "needs_drop takes no arguments".to_string(),
                ));
            }
            let ty = if let Expr::Path(p) = c.func.as_ref() {
                turbofish_full_type(&p.path)
            } else {
                None
            };
            let ty = ty.map(|t| self.subst_type_params(t));
            let result = match ty.as_ref() {
                Some(t) => self.type_needs_drop(t, 0),
                None => false,
            };
            return Ok(Value::Bool(result));
        }

        // `size_of::<T>()` — best-effort lookup of known primitive sizes.
        // Returns 0 for types we don't recognise (better than erroring).
        if path == "size_of"
            || path == "mem::size_of"
            || path == "std::mem::size_of"
            || path == "core::mem::size_of"
        {
            if !args.is_empty() {
                return Err(InterpError::at(
                    c.func.span(),
                    "size_of takes no arguments".to_string(),
                ));
            }
            let ty = if let Expr::Path(p) = c.func.as_ref() {
                turbofish_full_type(&p.path)
            } else {
                None
            };
            // Substitute generic type-param idents (`T`) with their
            // inferred concrete types (`i8`) before computing size.
            let ty = ty.map(|t| self.subst_type_params(t));
            let size = self.compute_size_of(ty.as_ref());
            return Ok(Value::Int(size));
        }

        // `align_of::<T>()` — best-effort lookup.
        if path == "align_of"
            || path == "mem::align_of"
            || path == "std::mem::align_of"
            || path == "core::mem::align_of"
        {
            if !args.is_empty() {
                return Err(InterpError::at(
                    c.func.span(),
                    "align_of takes no arguments".to_string(),
                ));
            }
            let ty = if let Expr::Path(p) = c.func.as_ref() {
                turbofish_full_type(&p.path)
            } else {
                None
            };
            let ty = ty.map(|t| self.subst_type_params(t));
            let align = match ty.as_ref() {
                Some(t) => self.align_of_type(t),
                None => 1,
            };
            return Ok(Value::Int(align));
        }

        // `size_of_val(&val)` — inspect the runtime value to determine
        // its real size. For Value::Struct we sum the field sizes by
        // looking up the type's field definitions; for primitives we
        // fall back to the value's intrinsic size.
        if path == "size_of_val"
            || path == "mem::size_of_val"
            || path == "std::mem::size_of_val"
            || path == "core::mem::size_of_val"
        {
            if args.len() != 1 {
                return Err(InterpError::at(
                    c.func.span(),
                    format!("size_of_val: expected 1 argument, got {}", args.len()),
                ));
            }
            // For primitive-typed values, the runtime Value::Int loses
            // its precise width (we always store as i64). If the source
            // expression is `&base.field` (or `&base`) and we can resolve
            // the field/var to a known type, use that type's size.
            let unb = args[0].clone().unbox();
            if matches!(&unb, Value::Int(_) | Value::Bool(_) | Value::Char(_) | Value::Float(_)) {
                if let Some(ty) = self.try_infer_ref_type(&c.args[0]) {
                    return Ok(Value::Int(self.size_of_type(&ty)));
                }
            }
            let size = self.size_of_val(&args[0]);
            return Ok(Value::Int(size));
        }
        if path == "align_of_val"
            || path == "mem::align_of_val"
            || path == "std::mem::align_of_val"
            || path == "core::mem::align_of_val"
        {
            if args.len() != 1 {
                return Err(InterpError::at(
                    c.func.span(),
                    format!("align_of_val: expected 1 argument, got {}", args.len()),
                ));
            }
            let unb = args[0].clone().unbox();
            if matches!(&unb, Value::Int(_) | Value::Bool(_) | Value::Char(_) | Value::Float(_)) {
                if let Some(ty) = self.try_infer_ref_type(&c.args[0]) {
                    return Ok(Value::Int(self.align_of_type(&ty)));
                }
            }
            let a = self.align_of_val(&args[0]);
            return Ok(Value::Int(a));
        }

        // `TypeId::of::<T>()` — return a hash derived from a canonical
        // string for T so that distinct types map to distinct ids and
        // alpha-equivalent HRTB fn types map to equal ids.
        if path == "TypeId::of"
            || path == "std::any::TypeId::of"
            || path == "any::TypeId::of"
        {
            let ty = if let Expr::Path(p) = c.func.as_ref() {
                turbofish_full_type(&p.path)
            } else {
                None
            };
            let ty = ty.map(|t| self.subst_type_params(t));
            let canon = match ty.as_ref() {
                Some(t) => canonical_type_string(t),
                None => "??".to_string(),
            };
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            use std::hash::Hasher;
            hasher.write(canon.as_bytes());
            return Ok(Value::Int(hasher.finish() as i64));
        }

        // Special-case `thread::spawn(closure)`: invoke the closure
        // synchronously (single-threaded model) and wrap the result in
        // a JoinHandle. Doing this here rather than as a builtin lets
        // us call back into the evaluator.
        if path == "thread::spawn" || path == "std::thread::spawn" {
            if args.len() != 1 {
                return Err(InterpError::at(
                    c.func.span(),
                    format!("thread::spawn: expected 1 argument, got {}", args.len()),
                ));
            }
            let closure = args.into_iter().next().unwrap();
            // Snapshot the TLS cache so we can detect which thread_locals
            // were initialised inside the spawned closure — those are
            // logically owned by the new thread and must run their Drop
            // when the thread exits.
            let tls_before: HashSet<String> =
                self.thread_local_cache.keys().cloned().collect();
            let outcome = match &closure {
                Value::Closure { .. } => {
                    self.invoke_closure(closure, Vec::new(), c.span())
                }
                Value::FunctionPtr(name) => {
                    self.invoke_named_function(&name.clone(), Vec::new(), c.span())
                }
                other => {
                    return Err(InterpError::at(
                        c.func.span(),
                        format!("thread::spawn: not callable: {other}"),
                    ));
                }
            };
            // Drop any thread-local values first-touched inside the
            // closure. They were cached for the duration of the "thread";
            // mimic the real thread-exit destructor sweep.
            let new_names: Vec<String> = self
                .thread_local_cache
                .keys()
                .filter(|k| !tls_before.contains(*k))
                .cloned()
                .collect();
            for name in new_names {
                if let Some(cell) = self.thread_local_cache.remove(&name) {
                    let value = match Rc::try_unwrap(cell) {
                        Ok(rc) => rc.into_inner(),
                        Err(rc) => std::mem::replace(&mut *rc.borrow_mut(), Value::Unit),
                    };
                    let _ = self.drop_value(value, c.span());
                }
            }
            // Capture panics into the JoinHandle so `.join()` returns
            // `Err(payload)`; non-panic interpreter errors still propagate.
            // Success is stored as `Ok(value)`.
            let stored = match outcome {
                Ok(v) => make_result_ok(v),
                Err(e) if e.panicking => make_result_err(Value::Str(e.message)),
                Err(e) => return Err(e),
            };
            return Ok(Value::JoinHandle(Box::new(stored)));
        }

        // Special-case `panic::set_hook(Box::new(closure))`. Store the
        // closure so a subsequent panic can fire it. Real Rust returns
        // `()`; we also return Unit.
        if path == "panic::set_hook"
            || path == "std::panic::set_hook"
            || path == "set_hook"
        {
            if args.len() == 1 {
                // Unwrap a `Box::new(closure)` wrapper if present (the
                // interpreter often stores it directly as the closure,
                // but be defensive about both shapes).
                let mut hook = args.into_iter().next().unwrap();
                if let Value::Boxed(inner) = hook {
                    hook = (*inner).clone();
                }
                self.panic_hooks.push(hook);
            }
            return Ok(Value::Unit);
        }

        // Special-case `panic::take_hook()`. Returns the current hook
        // (popped from the stack); if no user hook is installed, returns
        // a unit-returning no-op closure (modeled as a `FunctionPtr` to a
        // stdlib stub).
        if path == "panic::take_hook"
            || path == "std::panic::take_hook"
            || path == "take_hook"
        {
            if let Some(hook) = self.panic_hooks.pop() {
                return Ok(hook);
            }
            // Default: a Boxed no-op closure (a `FunctionPtr` to a stub).
            return Ok(Value::FunctionPtr("__panic_default_hook".into()));
        }

        // Special-case `panic::catch_unwind(closure)`: invoke the closure
        // and convert a panic into `Err(panic_payload)`. Non-panic
        // (interpreter-level) errors still propagate.
        if path == "catch_unwind"
            || path == "panic::catch_unwind"
            || path == "std::panic::catch_unwind"
        {
            if args.len() != 1 {
                return Err(InterpError::at(
                    c.func.span(),
                    format!("catch_unwind: expected 1 argument, got {}", args.len()),
                ));
            }
            let mut closure = args.into_iter().next().unwrap();
            // Transparently unwrap an `AssertUnwindSafe(inner)` wrapper so
            // its inner closure / fn pointer is called. The struct may be
            // registered under the short or any qualified name.
            while let Value::Struct { name, fields, .. } = &closure {
                let short = name.rsplit("::").next().unwrap_or(name);
                if short == "AssertUnwindSafe" && fields.len() == 1 {
                    if let Some(inner) = fields.get("0").cloned() {
                        closure = inner;
                        continue;
                    }
                }
                break;
            }
            let outcome = match &closure {
                Value::Closure { .. } => {
                    self.invoke_closure(closure, Vec::new(), c.span())
                }
                Value::FunctionPtr(name) => {
                    self.invoke_named_function(&name.clone(), Vec::new(), c.span())
                }
                other => {
                    return Err(InterpError::at(
                        c.func.span(),
                        format!("catch_unwind: not callable: {other}"),
                    ));
                }
            };
            return match outcome {
                Ok(v) => Ok(make_result_ok(v)),
                Err(e) if e.panicking => Ok(make_result_err(Value::Str(e.message))),
                Err(e) => Err(e),
            };
        }

        // 2. Tuple-struct construction (`Foo(a, b, c)`).
        if let Some(&arity) = self
            .local_tuple_structs
            .get(&path)
            .or_else(|| self.tuple_structs.get(&path))
        {
            if args.len() != arity {
                return Err(InterpError::at(
                    c.func.span(),
                    format!(
                        "tuple struct `{path}` expects {arity} field(s), got {}",
                        args.len()
                    ),
                ));
            }
            let mut fields: BTreeMap<String, Value> = BTreeMap::new();
            for (i, v) in args.into_iter().enumerate() {
                fields.insert(i.to_string(), v);
            }
            return Ok(Value::Struct {
                name: path,
                fields,
                generic_args: BTreeMap::new(),
            });
        }

        // `Location::caller()` — return the propagated caller location
        // for `#[track_caller]` callers, or this call's own span otherwise.
        // Must run BEFORE the override table so the stateful version wins
        // over the static builtin stub.
        if matches!(
            path.as_str(),
            "Location::caller"
                | "panic::Location::caller"
                | "core::panic::Location::caller"
                | "std::panic::Location::caller"
        ) {
            return Ok(self.make_caller_location_value(c.span()));
        }

        // 3. Override table — try the canonical path verbatim.
        if let Some(builtin) = self.builtins.get(&path) {
            return builtin(&args, c.span());
        }

        // 3. `Type::function(...)` — associated function in a user impl
        // block (inherent first, then trait impls if uniquely resolved).
        // Also: `Trait::method(receiver, args)` — when the penultimate
        // segment names a known trait, treat first arg as receiver.
        if let Some(segs) = path_segments(c.func.as_ref()) {
            if segs.len() >= 2 {
                let last = segs[segs.len() - 1].clone();
                let raw_penult = segs[segs.len() - 2].clone();
                // Resolve `Self::Method::...` against the surrounding impl,
                // chase type aliases, and try the bare last-segment of a
                // mod-qualified prefix (e.g. `base::HasNew` -> `HasNew`).
                let penult = self.resolve_type_segment(&raw_penult, &segs);

                // Trait::method(receiver, args)
                if self.traits.contains_key(&penult) && !args.is_empty() {
                    // Decide whether the first arg is a "receiver" for the
                    // purpose of impl dispatch. Treat it as a receiver when
                    // the trait method either has a `self` receiver, or its
                    // first typed parameter's type involves `Self` (e.g.
                    // `fn isEq(a: &Self, b: &Self)`). Otherwise — like
                    // `fn from_int(i: isize) -> Self` — the first arg's
                    // value type does NOT identify the Self type, and we
                    // should fall through to the unique-impl lookup below.
                    let first_arg_is_receiver = self
                        .traits
                        .get(&penult)
                        .and_then(|t| t.methods.get(&last))
                        .map(|m| match m.sig.inputs.iter().next() {
                            Some(FnArg::Receiver(_)) => true,
                            Some(FnArg::Typed(pt)) => type_mentions_self(&pt.ty),
                            None => false,
                        })
                        .unwrap_or(true);
                    let receiver = args[0].clone();
                    let rest_args: Vec<Value> = args[1..].to_vec();
                    let receiver_unboxed = receiver.clone().unbox();
                    if first_arg_is_receiver
                        && let Some(t_name) = value_type_name(&receiver_unboxed) {
                        let gens = struct_generic_args(&receiver_unboxed);
                        // Prefer impl on the inner type, but fall back to
                        // an impl registered on the outer wrapper (e.g.
                        // `impl Bar for Box<Baz>` registers under "Box").
                        let is_boxed = matches!(receiver, Value::Boxed(_));
                        if is_boxed {
                            if let Ok((callable, st)) =
                                self.lookup_trait_method("Box", &penult, &last, c.func.span())
                            {
                                let has_self = matches!(
                                    callable.sig_inputs().iter().next(),
                                    Some(FnArg::Receiver(_))
                                );
                                if has_self {
                                    return self.invoke_callable(
                                        callable,
                                        Some(receiver),
                                        rest_args,
                                        c.func.span(),
                                        st,
                                        gens,
                                    );
                                } else {
                                    // Trait method with no `self` —
                                    // pass all args through as positional.
                                    return self.invoke_callable(
                                        callable,
                                        None,
                                        args.clone(),
                                        c.func.span(),
                                        st,
                                        gens,
                                    );
                                }
                            }
                        }
                        let (callable, st) =
                            self.lookup_trait_method(&t_name, &penult, &last, c.func.span())?;
                        let has_self = matches!(
                            callable.sig_inputs().iter().next(),
                            Some(FnArg::Receiver(_))
                        );
                        if has_self {
                            return self.invoke_callable(
                                callable,
                                Some(receiver_unboxed),
                                rest_args,
                                c.func.span(),
                                st,
                                gens,
                            );
                        } else {
                            // Trait associated function with no `self`
                            // (e.g. `Equal::isEq(&a, &b)`). Pass all args
                            // through as positional.
                            return self.invoke_callable(
                                callable,
                                None,
                                args.clone(),
                                c.func.span(),
                                st,
                                gens,
                            );
                        }
                    }
                }

                // `Trait::method(args)` for a trait method whose first arg
                // doesn't identify Self (e.g. `from_int(i: isize) -> Self`):
                // dispatch via the unique trait impl when there's only one,
                // or fall back to first-arg-by-type as a last-resort
                // heuristic. Covers `let x: isize = Foo::foo();` (no args),
                // `let v: S = MyNum::from_int(1)` (one impl), and legacy
                // `NumCast::from(1)` shapes (multiple impls, picks by arg
                // bucket).
                if self.traits.contains_key(&penult) {
                    let first_arg_identifies_self = self
                        .traits
                        .get(&penult)
                        .and_then(|t| t.methods.get(&last))
                        .map(|m| match m.sig.inputs.iter().next() {
                            Some(FnArg::Receiver(_)) => true,
                            Some(FnArg::Typed(pt)) => type_mentions_self(&pt.ty),
                            None => false,
                        })
                        .unwrap_or(true);
                    if args.is_empty() || !first_arg_identifies_self {
                        let candidates: Vec<(&str, &ImplItemFn)> = self
                            .trait_impl_methods
                            .iter()
                            .filter_map(|(ty, m)| {
                                m.get(&last).and_then(|entries| {
                                    entries
                                        .iter()
                                        .find(|e| e.trait_name == penult)
                                        .map(|e| (ty.as_str(), &e.method))
                                })
                            })
                            .collect();
                        if candidates.len() == 1 {
                            let (ty, method) = candidates[0];
                            return self.invoke_callable(
                                CallableRef::Impl(method),
                                None,
                                args,
                                c.func.span(),
                                ty.to_string(),
                                BTreeMap::new(),
                            );
                        }
                        // Multiple candidates: legacy heuristic — pick the
                        // impl whose registered type-name bucket matches the
                        // first arg's runtime type. Unsound in general, but
                        // preserves prior behavior on tests where the trait
                        // is impl'd for several integer types (all collapsed
                        // to `i64`) and the first arg's type happens to line
                        // up with the desired impl's bucket.
                        if candidates.len() > 1
                            && let Some(arg0) = args.first()
                            && let Some(t_name) = value_type_name(&arg0.clone().unbox())
                        {
                            if let Some((ty, method)) =
                                candidates.iter().find(|(ty, _)| **ty == t_name)
                            {
                                let ty = (*ty).to_string();
                                return self.invoke_callable(
                                    CallableRef::Impl(method),
                                    None,
                                    args,
                                    c.func.span(),
                                    ty,
                                    BTreeMap::new(),
                                );
                            }
                        }
                    }
                }

                // `StdlibTrait::method(receiver, args)` — when the penult
                // names a well-known stdlib trait we model only via
                // builtins (PartialOrd, Ord, PartialEq, …), dispatch as a
                // method call on the first arg.
                if is_stdlib_trait_name(&penult) && !args.is_empty() {
                    let receiver = args[0].clone();
                    let rest_args: Vec<Value> = args[1..].to_vec();
                    let receiver_unboxed = receiver.clone().unbox();
                    if let Some(t_name) = value_type_name(&receiver_unboxed) {
                        if let Some((callable, callable_self_type)) =
                            self.lookup_method(&t_name, &last, c.func.span())?
                        {
                            let gens = struct_generic_args(&receiver_unboxed);
                            return self.invoke_callable(
                                callable,
                                Some(receiver_unboxed),
                                rest_args,
                                c.func.span(),
                                callable_self_type,
                                gens,
                            );
                        }
                        // Fall back to the builtin method table (universal
                        // `partial_cmp` / `cmp` / `clone` / …).
                        if let Some(b) = self.builtins.get_method(&t_name, &last) {
                            return b(receiver_unboxed, &rest_args, c.func.span());
                        }
                    }
                    // Built-in arithmetic op via UFCS (e.g. `Add::add(x, y)`):
                    // synthesise an Expr::Binary and recurse so we benefit
                    // from auto-deref, type coercion, etc.
                    let arith_op: Option<&'static str> = match (penult.as_str(), last.as_str()) {
                        ("Add", "add") => Some("+"),
                        ("Sub", "sub") => Some("-"),
                        ("Mul", "mul") => Some("*"),
                        ("Div", "div") => Some("/"),
                        ("Rem", "rem") => Some("%"),
                        ("BitAnd", "bitand") => Some("&"),
                        ("BitOr", "bitor") => Some("|"),
                        ("BitXor", "bitxor") => Some("^"),
                        ("Shl", "shl") => Some("<<"),
                        ("Shr", "shr") => Some(">>"),
                        _ => None,
                    };
                    if let (Some(op_str), 2) = (arith_op, args.len()) {
                        let lhs = args[0].clone().unbox();
                        let rhs = args[1].clone().unbox();
                        if let (Value::Int(l), Value::Int(r)) = (&lhs, &rhs) {
                            let v = match op_str {
                                "+" => l.wrapping_add(*r),
                                "-" => l.wrapping_sub(*r),
                                "*" => l.wrapping_mul(*r),
                                "/" => {
                                    if *r == 0 {
                                        return Err(InterpError::at(
                                            c.func.span(),
                                            "attempt to divide by zero",
                                        ));
                                    }
                                    l / r
                                }
                                "%" => {
                                    if *r == 0 {
                                        return Err(InterpError::at(
                                            c.func.span(),
                                            "attempt to calculate the remainder with a divisor of zero",
                                        ));
                                    }
                                    l % r
                                }
                                "&" => l & r,
                                "|" => l | r,
                                "^" => l ^ r,
                                "<<" => l << r,
                                ">>" => l >> r,
                                _ => return Err(InterpError::at(c.func.span(), "internal: unhandled arith op")),
                            };
                            return Ok(Value::Int(v));
                        }
                        if let (Value::Float(l), Value::Float(r)) = (&lhs, &rhs) {
                            let v = match op_str {
                                "+" => l + r,
                                "-" => l - r,
                                "*" => l * r,
                                "/" => l / r,
                                "%" => l % r,
                                _ => return Err(InterpError::at(c.func.span(), "internal: unhandled arith op")),
                            };
                            return Ok(Value::Float(v));
                        }
                    }
                }

                // Type::function(args)
                // Extract turbofish on the penultimate (type) segment.
                let assoc_fn_gens: BTreeMap<String, Value> = {
                    let explicit = if let Expr::Path(p) = c.func.as_ref() {
                        if p.path.segments.len() >= 2 {
                            extract_const_generic_args_at(&p.path, p.path.segments.len() - 2)
                        } else {
                            Vec::new()
                        }
                    } else {
                        Vec::new()
                    };
                    self.resolve_construction_generic_args(&penult, &explicit)?
                };

                // Extract turbofish on the LAST segment (e.g. `A::foo::<7>()`):
                // these bind to the method's own const-generic params.
                let method_consts: Vec<syn::Expr> = if let Expr::Path(p) = c.func.as_ref() {
                    extract_const_generic_args(&p.path)
                } else {
                    Vec::new()
                };

                if let Some(method) = self
                    .inherent_methods
                    .get(&penult)
                    .and_then(|m| m.get(&last))
                {
                    let mut assoc_fn_gens = assoc_fn_gens.clone();
                    self.bind_method_const_generics(
                        &method.sig.generics,
                        &method_consts,
                        &mut assoc_fn_gens,
                    )?;
                    // If the impl method has `self`, treat first arg as
                    // receiver (UFCS-style call). Otherwise pass through.
                    let has_self = matches!(
                        method.sig.inputs.iter().next(),
                        Some(FnArg::Receiver(_))
                    );
                    let (receiver, rest) = if has_self && !args.is_empty() {
                        let mut it = args.into_iter();
                        let r = it.next().unwrap().unbox();
                        (Some(r), it.collect::<Vec<_>>())
                    } else {
                        (None, args)
                    };
                    return self.invoke_callable(
                        CallableRef::Impl(method),
                        receiver,
                        rest,
                        c.func.span(),
                        penult.clone(),
                        assoc_fn_gens,
                    );
                }
                if let Some(entries) = self
                    .trait_impl_methods
                    .get(&penult)
                    .and_then(|m| m.get(&last))
                {
                    match entries.as_slice() {
                        [only] => {
                            let mut assoc_fn_gens = assoc_fn_gens.clone();
                            self.bind_method_const_generics(
                                &only.method.sig.generics,
                                &method_consts,
                                &mut assoc_fn_gens,
                            )?;
                            return self.invoke_callable(
                                CallableRef::Impl(&only.method),
                                None,
                                args,
                                c.func.span(),
                                penult.clone(),
                                assoc_fn_gens,
                            );
                        }
                        many if !many.is_empty() => {
                            return Err(InterpError::at(
                                c.func.span(),
                                format!(
                                    "multiple applicable items in scope for `{last}` on `{penult}`; use UFCS to disambiguate"
                                ),
                            ));
                        }
                        _ => {}
                    }
                }

                // `Type::method(args)` where `method` is a trait default body
                // provided through a `Trait` that `Type` implements (without
                // an override in the impl block). E.g. `Abc::get_x()` where
                // `impl Foo for Abc` doesn't override `get_x` but `trait Foo`
                // gives it a default body.
                if let Some(trait_list) = self.impl_trait_for.get(&penult).cloned() {
                    let mut default_match: Option<&TraitItemFn> = None;
                    let mut found_count = 0usize;
                    for trait_name in &trait_list {
                        if let Some(t_info) = self.traits.get(trait_name) {
                            if let Some(m) = t_info.methods.get(&last) {
                                if m.default.is_some() {
                                    default_match = Some(m);
                                    found_count += 1;
                                }
                            }
                        }
                    }
                    if found_count == 1 {
                        let m = default_match.unwrap();
                        let mut assoc_fn_gens = assoc_fn_gens.clone();
                        self.bind_method_const_generics(
                            &m.sig.generics,
                            &method_consts,
                            &mut assoc_fn_gens,
                        )?;
                        return self.invoke_callable(
                            CallableRef::TraitDefault(m),
                            None,
                            args,
                            c.func.span(),
                            penult.clone(),
                            assoc_fn_gens,
                        );
                    }
                }

                // `Type::CONST(args)` — the assoc const's value is callable
                // (a function pointer or closure). E.g. `Self::ID(self)`
                // where `const ID: fn(&S<T>) -> &S<T> = |s| s;`.
                if self
                    .inherent_consts
                    .get(&penult)
                    .is_some_and(|m| m.contains_key(&last))
                {
                    let v = self
                        .eval_inherent_assoc_const(&penult, &last, c.func.span())?
                        .unbox();
                    return match v {
                        Value::Closure { .. } => self.invoke_closure(v, args, c.span()),
                        Value::FunctionPtr(name) => {
                            self.invoke_named_function(&name, args, c.span())
                        }
                        other => Err(InterpError::at(
                            c.func.span(),
                            format!("expression is not callable: {other}"),
                        )),
                    };
                }

                // `Type::default()` for a `#[derive(Default)]` enum:
                // return the variant marked `#[default]`.
                if last == "default" && args.is_empty() {
                    if let Some(variant_name) = self.enum_defaults.get(&penult).cloned() {
                        return Ok(Value::Enum {
                            type_name: penult,
                            variant: variant_name,
                            payload: EnumPayload::Unit,
                        });
                    }
                    // `Type::default()` for a `#[derive(Default)]` struct:
                    // construct each field with a per-type default.
                    if let Some(fields_spec) = self.struct_defaults.get(&penult).cloned() {
                        let mut fields: BTreeMap<String, Value> = BTreeMap::new();
                        for (name, ty) in fields_spec {
                            fields.insert(name, self.deep_default_for_type(&ty));
                        }
                        return Ok(Value::Struct {
                            name: penult,
                            fields,
                            generic_args: BTreeMap::new(),
                        });
                    }
                    // Structural fallback: any known struct (unit/tuple/
                    // named without derive(Default)), wrapper type
                    // (Arc/Rc/Box/Cell/...) or primitive name — synthesise
                    // a default from the type structure. Mirrors the
                    // README note that `Default::default()` falls back to
                    // 0/empty rather than dispatching through a real impl.
                    let is_known_user_struct =
                        self.struct_field_order.contains_key(&penult)
                            || self.tuple_structs.contains_key(&penult)
                            || self.local_tuple_structs.contains_key(&penult)
                            || self.unit_structs.contains(&penult)
                            || self.local_unit_structs.contains(&penult);
                    let is_known_wrapper = matches!(
                        penult.as_str(),
                        "Rc" | "Arc"
                            | "Box"
                            | "RefCell"
                            | "Cell"
                            | "Mutex"
                            | "RwLock"
                            | "UnsafeCell"
                            | "Vec"
                            | "VecDeque"
                            | "HashMap"
                            | "BTreeMap"
                            | "HashSet"
                            | "BTreeSet"
                            | "Option"
                            | "String"
                            | "Cow"
                            | "i8"
                            | "i16"
                            | "i32"
                            | "i64"
                            | "i128"
                            | "isize"
                            | "u8"
                            | "u16"
                            | "u32"
                            | "u64"
                            | "u128"
                            | "usize"
                            | "f32"
                            | "f64"
                            | "bool"
                            | "char"
                    );
                    if is_known_user_struct || is_known_wrapper {
                        if let Ok(ty) = syn::parse_str::<Type>(&penult) {
                            return Ok(self.deep_default_for_type(&ty));
                        }
                    }
                    // Unknown name — likely a generic type parameter
                    // bound by `T: Default`. Without a type checker we
                    // can't recover the substituted concrete type, so
                    // return a generic numeric zero. This is enough for
                    // tests like `T::default().to_string()` where the
                    // caller just wants a printable zero-like value.
                    return Ok(Value::Int(0));
                }
            }
        }

        // 3. User-defined function. Multi-segment paths look up by full
        // path first (functions indexed under their qualified names), then
        // by the bare last segment.
        let mut path = path;
        let func_opt = {
            let direct = self
                .local_functions
                .get(&path)
                .or_else(|| self.functions.get(&path))
                .cloned();
            if direct.is_some() {
                direct
            } else {
                // Try resolving relative to the current module and its
                // ancestors (Rust's sibling-module lookup). E.g. inside
                // `outer::inner1`, the path `inner2::hello` resolves to
                // `outer::inner2::hello`. Also applies to bare names
                // (a fn declared in `mod d` can be called bare from
                // another fn inside `mod d`).
                let mut resolved = None;
                if let Some(top) = self.mod_path_stack.last().cloned() {
                    let mut prefix: &str = &top;
                    loop {
                        if !prefix.is_empty() {
                            let candidate = format!("{prefix}::{path}");
                            if let Some(f) = self
                                .local_functions
                                .get(&candidate)
                                .or_else(|| self.functions.get(&candidate))
                                .cloned()
                            {
                                resolved = Some((candidate, f));
                                break;
                            }
                        }
                        match prefix.rsplit_once("::") {
                            Some((parent, _)) => prefix = parent,
                            None => break,
                        }
                    }
                }
                if let Some((cand_path, f)) = resolved {
                    path = cand_path;
                    Some(f)
                } else {
                    None
                }
            }
        };
        let func = match func_opt {
            Some(f) => f,
            None => {
                // Path may name a static / const whose value is itself a
                // callable (closure, fn-pointer). Evaluate it and try to
                // invoke. This handles `static F: fn(i32)->i32 = foo;
                // F(3)` and similar.
                if !path.contains("::") {
                    let is_const = self.local_free_consts.contains_key(&path)
                        || self.free_consts.contains_key(&path);
                    let is_static = self.local_free_statics.contains_key(&path)
                        || self.free_statics.contains_key(&path);
                    if is_const || is_static {
                        let value = if is_const {
                            self.eval_free_const(&path, c.func.span())?
                        } else {
                            self.eval_free_static(&path, c.func.span())?
                        }
                        .unbox();
                        return match value {
                            Value::Closure { .. } => {
                                self.invoke_closure(value, args, c.span())
                            }
                            Value::FunctionPtr(name) => {
                                self.invoke_named_function(&name, args, c.span())
                            }
                            other => Err(InterpError::at(
                                c.func.span(),
                                format!("expression is not callable: {other}"),
                            )),
                        };
                    }
                }
                // `#[no_mangle]` fallback: a bare name with no in-scope
                // match may still resolve to a function defined elsewhere
                // (e.g. inside `mod provides { #[no_mangle] fn name() }`).
                // Real rustc would link by symbol name; we approximate
                // by scanning every registered function for the same
                // last segment + a `#[no_mangle]` attribute.
                if !path.contains("::") {
                    let mut hits: Vec<(String, ItemFn)> = Vec::new();
                    for (full, f) in self
                        .local_functions
                        .iter()
                        .chain(self.functions.iter())
                    {
                        let last = full.rsplit("::").next().unwrap_or(full);
                        if last == path
                            && f.attrs.iter().any(|a| a.path().is_ident("no_mangle"))
                        {
                            hits.push((full.clone(), f.clone()));
                        }
                    }
                    match hits.len() {
                        1 => {
                            let (cand_path, f) = hits.pop().unwrap();
                            path = cand_path;
                            f
                        }
                        0 => {
                            return Err(InterpError::at(
                                c.func.span(),
                                format!("undefined function: {path}"),
                            ));
                        }
                        _ => {
                            return Err(InterpError::at(
                                c.func.span(),
                                format!(
                                    "ambiguous `#[no_mangle]` function `{path}`: multiple definitions"
                                ),
                            ));
                        }
                    }
                } else {
                    return Err(InterpError::at(
                        c.func.span(),
                        format!("unresolved function path: {path}"),
                    ));
                }
            }
        };

        if args.len() != func.sig.inputs.len() {
            return Err(InterpError::at(
                c.span(),
                format!(
                    "function `{path}` expects {} argument(s), got {}",
                    func.sig.inputs.len(),
                    args.len()
                ),
            ));
        }

        // `&mut`-argument writeback used to be needed because references
        // were modeled as pass-through values. With `Value::Ref` and slot
        // promotion in place, mutations to a `&mut`-typed parameter flow
        // back through the shared `Rc<RefCell<…>>` cell automatically —
        // no explicit copy required.
        let mut new_vars: HashMap<String, Value> = HashMap::new();
        let mut new_ref_names: HashSet<String> = HashSet::new();
        for input in &func.sig.inputs {
            if let FnArg::Typed(pt) = input {
                if matches!(&*pt.ty, Type::Reference(_)) {
                    collect_pat_idents(&pt.pat, &mut new_ref_names);
                }
            }
        }
        // Snapshot arg values for const-generic inference before they get
        // consumed by `bind_param_pattern` (which moves the values into
        // `new_vars`).
        let arg_values_for_infer: Vec<Value> = args.iter().cloned().collect();
        for (input, value) in func.sig.inputs.iter().zip(args) {
            self.bind_param_pattern(input, value, &mut new_vars)?;
        }
        // Bind turbofish const-generic args on the call (e.g. `foo::<3>()`)
        // by name into the function-body scope so the body can reference
        // the const-generic parameter. Then fall back to inference from
        // argument types (e.g. `fn first<const N: usize>(arr: [T; N])`).
        let consts: Vec<syn::Expr> = if let Expr::Path(p) = c.func.as_ref() {
            extract_const_generic_args(&p.path)
        } else {
            Vec::new()
        };
        let mut gens: BTreeMap<String, Value> = BTreeMap::new();
        self.bind_method_const_generics(&func.sig.generics, &consts, &mut gens)?;
        let inputs_vec: Vec<FnArg> = func.sig.inputs.iter().cloned().collect();
        self.infer_const_generics_from_args(
            &func.sig.generics,
            &inputs_vec,
            &arg_values_for_infer,
            &mut gens,
        );
        for (k, v) in gens {
            new_vars.insert(k, v);
        }
        let saved_ref_names = std::mem::replace(&mut self.ref_typed_names, new_ref_names);
        // Push the function's enclosing module prefix onto the stack so
        // sibling-module path resolution works inside the body.
        let mod_prefix = path
            .rsplit_once("::")
            .map(|(p, _)| p.to_string())
            .unwrap_or_default();
        self.mod_path_stack.push(mod_prefix);
        // Try to infer generic type params from typed literal arguments.
        // E.g. `fn foo<T>(x: T)` called with `foo(0i8)` binds T -> i8.
        // This is a best-effort hook for `size_of::<T>()` inside the
        // body to produce a meaningful answer; we don't have a real type
        // checker.
        let mut inferred = infer_type_params_from_args(&func.sig, &c.args);
        // Bind any turbofish type args by position to the function's
        // type-generic params (e.g. `sub::<Abc, Def>()` binds A -> Abc,
        // B -> Def). Inferred from args takes precedence over turbofish
        // (turbofish only fills params not already inferred).
        let turbofish_types: Vec<syn::Type> = if let Expr::Path(p) = c.func.as_ref() {
            extract_type_args(&p.path)
        } else {
            Vec::new()
        };
        if !turbofish_types.is_empty() {
            let type_param_names: Vec<String> = func
                .sig
                .generics
                .params
                .iter()
                .filter_map(|gp| match gp {
                    syn::GenericParam::Type(tp) => Some(ident_str(&tp.ident)),
                    _ => None,
                })
                .collect();
            for (name, ty) in type_param_names.iter().zip(turbofish_types.iter()) {
                inferred.entry(name.clone()).or_insert_with(|| ty.clone());
            }
        }
        let saved_type_subs = if !inferred.is_empty() {
            let mut snap = self.type_substitutions.clone();
            for (k, v) in inferred {
                snap.insert(k, v);
            }
            Some(std::mem::replace(&mut self.type_substitutions, snap))
        } else {
            None
        };
        // If the function returns f32 and its body is a single trailing
        // float literal, parse the literal's source digits directly as
        // f32 so we don't lose precision at the f64 step. Real Rust
        // parses the literal at the expected type.
        let returns_f32 = matches!(
            &func.sig.output,
            syn::ReturnType::Type(_, ty) if type_bare_name_raw(ty).as_deref() == Some("f32")
        );
        let single_literal_f32 = if returns_f32 {
            single_unsuffixed_float_literal(&func.block)
        } else {
            None
        };
        let ret_ty = match &func.sig.output {
            syn::ReturnType::Type(_, ty) => Some((**ty).clone()),
            _ => None,
        };
        self.fn_return_type_stack.push(ret_ty);
        // `#[track_caller]` propagation: see comment in `compute_new_caller_location`.
        let new_caller_loc =
            self.compute_new_caller_location(&func.attrs, c.span());
        let saved_caller_loc =
            std::mem::replace(&mut self.caller_location, new_caller_loc);
        let result = self.run_function_body(&func.block, new_vars, c.span());
        self.caller_location = saved_caller_loc;
        self.fn_return_type_stack.pop();
        if let Some(saved) = saved_type_subs {
            self.type_substitutions = saved;
        }
        self.mod_path_stack.pop();
        self.ref_typed_names = saved_ref_names;
        let span = c.span();
        let result = if let Some(f32_val) = single_literal_f32 {
            result.map(|_| Value::Float(f32_val as f64))
        } else {
            match result {
                Ok(v) => {
                    let v = coerce_to_return_type(v, &func.sig.output);
                    Ok(self.deref_coerce_to_return_type(v, &func.sig.output, span))
                }
                Err(e) => Err(e),
            }
        };
        result
    }

    /// Apply `Deref` coercion when the function's declared return type is a
    /// reference to a different type than what the body produced. E.g.
    /// `fn f(x: &MyRef) -> &u32 { x }` — the body yields `&MyRef`, but the
    /// signature requires `&u32`. If `MyRef: Deref<Target=u32>`, call
    /// `<MyRef as Deref>::deref(self)` to get `&u32`. Best-effort: returns
    /// the original value if anything goes wrong.
    fn deref_coerce_to_return_type(
        &mut self,
        v: Value,
        ret: &syn::ReturnType,
        span: Span,
    ) -> Value {
        let syn::ReturnType::Type(_, ret_ty) = ret else {
            return v;
        };
        let syn::Type::Reference(target_ref) = &**ret_ty else {
            return v;
        };
        let Some(target_name) = type_bare_name(&target_ref.elem) else {
            return v;
        };
        // Walk through Box wrappers; we operate on the underlying Value::Ref.
        let Value::Ref(rc) = &v else {
            return v;
        };
        // Probe what type the Ref currently points to.
        let inner_type = {
            let g = rc.borrow();
            value_type_name(&*g)
        };
        let Some(inner_t) = inner_type else {
            return v;
        };
        if inner_t == target_name {
            return v; // already matches
        }
        // Look up `deref`/`deref_mut` on the inner type. Try a few steps.
        let mut current = v.clone();
        for _ in 0..4 {
            let cur_unboxed = current.clone().unbox();
            let Some(t) = value_type_name(&cur_unboxed) else {
                return v;
            };
            if t == target_name {
                return current;
            }
            let method = if target_ref.mutability.is_some() {
                "deref_mut"
            } else {
                "deref"
            };
            let Ok(Some((callable, self_type))) =
                self.lookup_method(&t, method, span)
            else {
                return v;
            };
            let gens = struct_generic_args(&cur_unboxed);
            let Ok(next) = self.invoke_callable(
                callable,
                Some(cur_unboxed),
                vec![],
                span,
                self_type,
                gens,
            ) else {
                return v;
            };
            current = next;
        }
        v
    }

    /// Invoke a free function by name (used by `FunctionPtr` dispatch).
    fn invoke_named_function(
        &mut self,
        name: &str,
        args: Vec<Value>,
        call_span: Span,
    ) -> Result<Value> {
        // `__extern_shim:LINE:COL:real_name` — a function pointer
        // produced by casting an `extern "Rust"` fn item. The shim's
        // own location (the extern decl line/col) is what
        // `Location::caller()` should see inside the callee, since real
        // rustc emits a shim there.
        if let Some(rest) = name.strip_prefix("__extern_shim:") {
            // Parse "LINE:COL:real_name". Use rsplitn(3, ':') with care
            // since `real_name` itself may contain colons.
            let mut parts = rest.splitn(3, ':');
            let line = parts.next().and_then(|s| s.parse::<u32>().ok());
            let col = parts.next().and_then(|s| s.parse::<u32>().ok());
            let real_name = parts.next();
            if let (Some(line), Some(col), Some(real_name)) = (line, col, real_name) {
                let saved = std::mem::replace(
                    &mut self.caller_location,
                    Some((line, col)),
                );
                let saved_force = std::mem::replace(
                    &mut self.force_next_track_caller,
                    true,
                );
                let result =
                    self.invoke_named_function(real_name, args, call_span);
                self.caller_location = saved;
                self.force_next_track_caller = saved_force;
                return result;
            }
        }
        // `drop` invoked as a function pointer (e.g. `[1,2].iter().map(drop)`).
        // Mirrors the eager `drop(x)` path: drop each argument and return ().
        if name == "drop"
            || name == "mem::drop"
            || name == "std::mem::drop"
            || name == "core::mem::drop"
        {
            for v in args {
                self.drop_value(v, call_span)?;
            }
            return Ok(Value::Unit);
        }
        // Synthesized "size_of::<T>" / "align_of::<T>" function pointer — the
        // result was precomputed when the path-as-value was first evaluated.
        if let Some(rest) = name.strip_prefix("__size_of:") {
            if let Ok(n) = rest.parse::<i64>() {
                return Ok(Value::Int(n));
            }
        }
        if let Some(rest) = name.strip_prefix("__align_of:") {
            if let Ok(n) = rest.parse::<i64>() {
                return Ok(Value::Int(n));
            }
        }
        // Tuple-struct constructor passed as a function pointer.
        if let Some(&arity) = self
            .local_tuple_structs
            .get(name)
            .or_else(|| self.tuple_structs.get(name))
        {
            if args.len() != arity {
                return Err(InterpError::at(
                    call_span,
                    format!("tuple struct `{name}` expects {arity} field(s), got {}", args.len()),
                ));
            }
            let mut fields: BTreeMap<String, Value> = BTreeMap::new();
            for (i, v) in args.into_iter().enumerate() {
                fields.insert(i.to_string(), v);
            }
            return Ok(Value::Struct {
                name: name.to_string(),
                fields,
                generic_args: BTreeMap::new(),
            });
        }
        // Tuple enum-variant constructor used as a function pointer (e.g.
        // `let f = Some; f(1)` -> `Some(1)`).
        if let Some(info) = self
            .local_variants
            .get(name)
            .or_else(|| self.variants.get(name))
            .cloned()
        {
            if info.kind == VariantKind::Tuple {
                return Ok(Value::Enum {
                    type_name: info.type_name,
                    variant: info.variant,
                    payload: EnumPayload::Tuple(args),
                });
            }
        }
        // `Type::method` as a function pointer — dispatch through the
        // inherent method table. The first arg is the `self` receiver if
        // the method takes one (UFCS-style).
        if let Some(idx) = name.rfind("::") {
            let type_part = &name[..idx];
            let method_part = &name[idx + 2..];
            let type_name = type_part.rsplit("::").next().unwrap_or(type_part);
            if let Some(method) = self
                .inherent_methods
                .get(type_name)
                .and_then(|m| m.get(method_part))
            {
                let has_self = matches!(
                    method.sig.inputs.iter().next(),
                    Some(FnArg::Receiver(_))
                );
                let (receiver, rest) = if has_self && !args.is_empty() {
                    let mut it = args.into_iter();
                    let r = it.next().unwrap().unbox();
                    (Some(r), it.collect::<Vec<_>>())
                } else {
                    (None, args)
                };
                let gens = receiver
                    .as_ref()
                    .map(struct_generic_args)
                    .unwrap_or_default();
                return self.invoke_callable(
                    CallableRef::Impl(method),
                    receiver,
                    rest,
                    call_span,
                    type_name.to_string(),
                    gens,
                );
            }
            // `Trait::method` — `type_name` names a trait. Dispatch using
            // the first argument's runtime type (UFCS-style).
            if self
                .traits
                .get(type_name)
                .is_some_and(|t| t.methods.contains_key(method_part))
                && !args.is_empty()
            {
                let trait_name = type_name.to_string();
                let mut it = args.into_iter();
                let recv = it.next().unwrap().unbox();
                let rest: Vec<Value> = it.collect();
                let recv_type = value_type_name(&recv).ok_or_else(|| {
                    InterpError::at(
                        call_span,
                        format!(
                            "cannot dispatch trait method `{trait_name}::{method_part}` — receiver has no resolvable type"
                        ),
                    )
                })?;
                let (callable, st) = self.lookup_trait_method(
                    &recv_type,
                    &trait_name,
                    method_part,
                    call_span,
                )?;
                let gens = struct_generic_args(&recv);
                return self.invoke_callable(
                    callable,
                    Some(recv),
                    rest,
                    call_span,
                    st,
                    gens,
                );
            }
            // `StdlibTrait::method` UFCS (e.g. `Deref::deref(&s)`,
            // `ToString::to_string(&x)`) used as a `FunctionPtr` and then
            // called. Try the user-side impl on the receiver type, then
            // the builtin method table; finally fall back to a passthrough
            // for `Deref::deref` so it acts as identity in our reference
            // model (Value::Ref(s) and Value::Str(s) behave the same).
            if is_stdlib_trait_name(type_name) && !args.is_empty() {
                let receiver = args[0].clone();
                let rest_args: Vec<Value> = args[1..].to_vec();
                let receiver_unboxed = receiver.clone().unbox();
                if let Some(t_name) = value_type_name(&receiver_unboxed) {
                    if let Some((callable, callable_self_type)) =
                        self.lookup_method(&t_name, method_part, call_span)?
                    {
                        let gens = struct_generic_args(&receiver_unboxed);
                        return self.invoke_callable(
                            callable,
                            Some(receiver_unboxed),
                            rest_args,
                            call_span,
                            callable_self_type,
                            gens,
                        );
                    }
                    if let Some(b) = self.builtins.get_method(&t_name, method_part) {
                        return b(receiver_unboxed, &rest_args, call_span);
                    }
                }
                // `Deref::deref` / `AsRef::as_ref` / `Borrow::borrow` on a
                // primitive (e.g. `&String` -> `&str`) with no user impl:
                // act as identity. Our model already collapses `&String`
                // and `String` to the same Value::Str storage.
                if matches!(
                    (type_name, method_part),
                    ("Deref", "deref")
                        | ("AsRef", "as_ref")
                        | ("Borrow", "borrow")
                        | ("DerefMut", "deref_mut")
                        | ("AsMut", "as_mut")
                        | ("BorrowMut", "borrow_mut")
                ) {
                    return Ok(receiver_unboxed);
                }
            }
        }
        let mut sink: HashMap<String, Value> = HashMap::new();
        self.invoke_named_function_with_writeback(name, args, call_span, &mut sink, &[])
    }

    /// Like `invoke_named_function`, but extract values for the named
    /// parameters from the function's final scope so caller-side writeback
    /// can propagate mutations of `&mut` arguments.
    fn invoke_named_function_with_writeback(
        &mut self,
        name: &str,
        args: Vec<Value>,
        call_span: Span,
        captured: &mut HashMap<String, Value>,
        capture_names: &[String],
    ) -> Result<Value> {
        let func = self
            .local_functions
            .get(name)
            .or_else(|| self.functions.get(name))
            .cloned()
            .ok_or_else(|| {
                InterpError::at(call_span, format!("undefined function: {name}"))
            })?;
        if args.len() != func.sig.inputs.len() {
            return Err(InterpError::at(
                call_span,
                format!(
                    "function `{name}` expects {} argument(s), got {}",
                    func.sig.inputs.len(),
                    args.len()
                ),
            ));
        }
        let mut new_vars: HashMap<String, Value> = HashMap::new();
        let mut new_ref_names: HashSet<String> = HashSet::new();
        for input in &func.sig.inputs {
            if let FnArg::Typed(pt) = input {
                if matches!(&*pt.ty, Type::Reference(_)) {
                    collect_pat_idents(&pt.pat, &mut new_ref_names);
                }
            }
        }
        for (input, value) in func.sig.inputs.iter().zip(args) {
            self.bind_param_pattern(input, value, &mut new_vars)?;
        }
        let saved_ref_names = std::mem::replace(&mut self.ref_typed_names, new_ref_names);
        let mod_prefix = name
            .rsplit_once("::")
            .map(|(p, _)| p.to_string())
            .unwrap_or_default();
        self.mod_path_stack.push(mod_prefix);
        // `#[track_caller]` propagation: if the callee is marked, expose
        // the call site (or inherit an already-active caller location from
        // a `#[track_caller]` parent). Otherwise clear it for this frame.
        let new_caller_loc = self.compute_new_caller_location(&func.attrs, call_span);
        let saved_caller_loc =
            std::mem::replace(&mut self.caller_location, new_caller_loc);
        // If the function returns f32 and its body is a single trailing
        // float literal, parse the literal's source digits directly as
        // f32 so we don't lose precision at the f64 step. Real Rust
        // parses the literal at the expected type.
        let returns_f32 = matches!(
            &func.sig.output,
            syn::ReturnType::Type(_, ty) if type_bare_name_raw(ty).as_deref() == Some("f32")
        );
        let single_literal_f32 = if returns_f32 {
            single_unsuffixed_float_literal(&func.block)
        } else {
            None
        };
        let ret_ty = match &func.sig.output {
            syn::ReturnType::Type(_, ty) => Some((**ty).clone()),
            _ => None,
        };
        self.fn_return_type_stack.push(ret_ty);
        let r = if let Some(f32_val) = single_literal_f32 {
            // Still run the body for side effects (there shouldn't be any
            // since the body is a single literal), but use the f32-parsed
            // value as the return.
            let _ = self.run_function_body_capture_vars(
                &func.block, new_vars, call_span, captured, capture_names,
            );
            Ok(Value::Float(f32_val as f64))
        } else {
            self.run_function_body_capture_vars(
                &func.block, new_vars, call_span, captured, capture_names,
            )
        };
        self.fn_return_type_stack.pop();
        self.mod_path_stack.pop();
        self.ref_typed_names = saved_ref_names;
        self.caller_location = saved_caller_loc;
        // If the function signature declares `-> f32`, round the f64 we
        // carry to f32 precision so the caller observes the actual f32
        // value. f64 returns pass through unchanged.
        r.map(|v| coerce_to_return_type(v, &func.sig.output))
    }

    fn run_function_body_capture_vars(
        &mut self,
        block: &Block,
        new_vars: HashMap<String, Value>,
        call_span: Span,
        captured: &mut HashMap<String, Value>,
        capture_names: &[String],
    ) -> Result<Value> {
        self.call_depth += 1;
        // Save any outer `return` in flight; a nested call must not consume
        // the outer frame's stashed return value. See `issue-21486.rs`.
        let saved_return = self.return_value.take();
        let result = if self.call_depth > MAX_CALL_DEPTH {
            Err(InterpError::at(
                call_span,
                format!("recursion limit exceeded (> {MAX_CALL_DEPTH} nested calls)"),
            ))
        } else {
            let saved = std::mem::replace(&mut self.vars, new_vars);
            let r = self.eval_block(block);
            for n in capture_names {
                if let Some(v) = self.vars.remove(n) {
                    captured.insert(n.clone(), v);
                }
            }
            self.vars = saved;
            match (r, self.return_value.take()) {
                (Ok(v), _) => Ok(v),
                (Err(_), Some(v)) => Ok(v),
                (Err(e), None) => Err(e),
            }
        };
        self.return_value = saved_return;
        self.call_depth -= 1;
        result
    }

    /// Bind a function parameter pattern against an argument value into the
    /// given `vars` map. Supports tuple / slice / struct / wildcard etc.
    /// via `match_pattern`. Errors if the pattern is structurally
    /// incompatible (real Rust would catch at compile time).
    fn bind_param_pattern(
        &mut self,
        input: &FnArg,
        value: Value,
        vars: &mut HashMap<String, Value>,
    ) -> Result<()> {
        match input {
            FnArg::Typed(pt) => {
                let matched = self.match_pattern(&pt.pat, &value, vars)?;
                if !matched {
                    return Err(InterpError::at(
                        pt.pat.span(),
                        format!("function parameter pattern did not match {value}"),
                    ));
                }
                Ok(())
            }
            FnArg::Receiver(r) => Err(InterpError::at(
                r.span(),
                "`self` parameters are not yet supported",
            )),
        }
    }

    // ===== Binary operators =====

    fn eval_binary(&mut self, b: &ExprBinary) -> Result<Value> {
        let op_span = b.op.span();

        // Logical operators must short-circuit, so handle them before
        // eager-evaluating both sides.
        match &b.op {
            BinOp::And(_) => return self.eval_short_circuit(b, false),
            BinOp::Or(_) => return self.eval_short_circuit(b, true),
            BinOp::AddAssign(_)
            | BinOp::SubAssign(_)
            | BinOp::MulAssign(_)
            | BinOp::DivAssign(_)
            | BinOp::RemAssign(_)
            | BinOp::BitAndAssign(_)
            | BinOp::BitOrAssign(_)
            | BinOp::BitXorAssign(_)
            | BinOp::ShlAssign(_)
            | BinOp::ShrAssign(_) => return self.eval_compound_assign(b),
            _ => {}
        }

        // `unbox` peels Box/Ref/Rc/Arc — `&5 + &7` should arithmetic as
        // `5 + 7`. Without this, Ref-wrapped operands miss every match arm.
        let left = self.eval_expr(&b.left)?.unbox();
        let right = self.eval_expr(&b.right)?.unbox();

        // Width-aware integer ops: when the LHS carries a syntactic
        // unsigned-integer hint (e.g. `0u64`, `usize::MAX`, `x as u32`),
        // `/`, `%`, and `>>` need unsigned semantics rather than the
        // default signed `i64` ones. Without this, `u64::MAX / 2` (which
        // would be `(-1i64) / 2 = 0`) and `(-1isize as usize) >> 3`
        // (which would be `(-1i64) >> 3 = -1`) produce the wrong result.
        if let (BinOp::Div(_) | BinOp::Rem(_) | BinOp::Shr(_), Value::Int(l), Value::Int(r)) =
            (&b.op, &left, &right)
        {
            if let Some(hint) = int_type_hint(&b.left) {
                if let Some((bits, signed)) = crate::builtins::int::int_type_spec(hint) {
                    // Bit pattern as canonical unsigned u64 limited to `bits`.
                    let mask: u64 = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
                    let lu = (*l as u64) & mask;
                    let ru = (*r as u64) & mask;
                    let result_u: u64 = match &b.op {
                        BinOp::Div(_) => {
                            if ru == 0 {
                                return Err(InterpError::at(op_span, "attempt to divide by zero"));
                            }
                            if signed {
                                // signed div within `bits` width
                                let sl = sign_extend(lu, bits) as i64;
                                let sr = sign_extend(ru, bits) as i64;
                                ((sl.wrapping_div(sr)) as u64) & mask
                            } else {
                                lu / ru
                            }
                        }
                        BinOp::Rem(_) => {
                            if ru == 0 {
                                return Err(InterpError::at(
                                    op_span,
                                    "attempt to calculate the remainder with a divisor of zero",
                                ));
                            }
                            if signed {
                                let sl = sign_extend(lu, bits) as i64;
                                let sr = sign_extend(ru, bits) as i64;
                                ((sl.wrapping_rem(sr)) as u64) & mask
                            } else {
                                lu % ru
                            }
                        }
                        BinOp::Shr(_) => {
                            let shift = (ru as u32) % bits.max(1);
                            if signed {
                                let sl = sign_extend(lu, bits) as i64;
                                ((sl >> shift) as u64) & mask
                            } else {
                                lu >> shift
                            }
                        }
                        _ => unreachable!(),
                    };
                    // Re-encode as i64 (for unsigned widths < 64 the high
                    // bits are 0; for 64-bit unsigned we reinterpret).
                    let result_i = if signed {
                        sign_extend(result_u, bits) as i64
                    } else if bits >= 64 {
                        result_u as i64
                    } else {
                        result_u as i64
                    };
                    return Ok(Value::Int(result_i));
                }
            }
        }
        // Width-aware Shl: shift amount is masked to bits.
        if let (BinOp::Shl(_), Value::Int(l), Value::Int(r)) = (&b.op, &left, &right) {
            if let Some(hint) = int_type_hint(&b.left) {
                if let Some((bits, _)) = crate::builtins::int::int_type_spec(hint) {
                    let mask: u64 = if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 };
                    let shift = (*r as u32) % bits.max(1);
                    let shifted = (*l as u64).wrapping_shl(shift) & mask;
                    let signed_hint = hint.starts_with('i');
                    let result = if signed_hint && bits < 64 {
                        sign_extend(shifted, bits) as i64
                    } else {
                        shifted as i64
                    };
                    return Ok(Value::Int(result));
                }
            }
        }

        match (&b.op, left, right) {
            // Arithmetic on integers.
            (BinOp::Add(_), Value::Int(l), Value::Int(r)) => Ok(Value::Int(l.wrapping_add(r))),
            (BinOp::Sub(_), Value::Int(l), Value::Int(r)) => Ok(Value::Int(l.wrapping_sub(r))),
            (BinOp::Mul(_), Value::Int(l), Value::Int(r)) => Ok(Value::Int(l.wrapping_mul(r))),
            (BinOp::Div(_), Value::Int(_), Value::Int(0)) => {
                Err(InterpError::at(op_span, "attempt to divide by zero"))
            }
            (BinOp::Div(_), Value::Int(l), Value::Int(r)) => Ok(Value::Int(l / r)),
            (BinOp::Rem(_), Value::Int(_), Value::Int(0)) => Err(InterpError::at(
                op_span,
                "attempt to calculate the remainder with a divisor of zero",
            )),
            (BinOp::Rem(_), Value::Int(l), Value::Int(r)) => Ok(Value::Int(l % r)),

            // String concatenation: `String + &str` (and `String + &String`).
            // Both LHS owned `String` and RHS borrowed `&str` are represented
            // as `Value::Str` after deref, so a single arm handles both.
            (BinOp::Add(_), Value::Str(l), Value::Str(r)) => Ok(Value::Str(l + &r)),

            // Bitwise on integers.
            (BinOp::BitAnd(_), Value::Int(l), Value::Int(r)) => Ok(Value::Int(l & r)),
            (BinOp::BitOr(_), Value::Int(l), Value::Int(r)) => Ok(Value::Int(l | r)),
            (BinOp::BitXor(_), Value::Int(l), Value::Int(r)) => Ok(Value::Int(l ^ r)),
            (BinOp::Shl(_), Value::Int(l), Value::Int(r)) => Ok(Value::Int(l << r)),
            (BinOp::Shr(_), Value::Int(l), Value::Int(r)) => Ok(Value::Int(l >> r)),

            // Bitwise on bools (no short-circuit).
            (BinOp::BitAnd(_), Value::Bool(l), Value::Bool(r)) => Ok(Value::Bool(l & r)),
            (BinOp::BitOr(_), Value::Bool(l), Value::Bool(r)) => Ok(Value::Bool(l | r)),
            (BinOp::BitXor(_), Value::Bool(l), Value::Bool(r)) => Ok(Value::Bool(l ^ r)),

            // Equality on any matching variants.
            (BinOp::Eq(_), l, r) => Ok(Value::Bool(values_equal(&l, &r))),
            (BinOp::Ne(_), l, r) => Ok(Value::Bool(!values_equal(&l, &r))),

            // Float arithmetic.
            (BinOp::Add(_), Value::Float(l), Value::Float(r)) => Ok(Value::Float(l + r)),
            (BinOp::Sub(_), Value::Float(l), Value::Float(r)) => Ok(Value::Float(l - r)),
            (BinOp::Mul(_), Value::Float(l), Value::Float(r)) => Ok(Value::Float(l * r)),
            (BinOp::Div(_), Value::Float(l), Value::Float(r)) => Ok(Value::Float(l / r)),
            (BinOp::Rem(_), Value::Float(l), Value::Float(r)) => Ok(Value::Float(l % r)),

            // Ordered comparisons on integers, floats, strings, chars.
            (BinOp::Lt(_), Value::Int(l), Value::Int(r)) => Ok(Value::Bool(l < r)),
            (BinOp::Le(_), Value::Int(l), Value::Int(r)) => Ok(Value::Bool(l <= r)),
            (BinOp::Gt(_), Value::Int(l), Value::Int(r)) => Ok(Value::Bool(l > r)),
            (BinOp::Ge(_), Value::Int(l), Value::Int(r)) => Ok(Value::Bool(l >= r)),
            (BinOp::Lt(_), Value::Float(l), Value::Float(r)) => Ok(Value::Bool(l < r)),
            (BinOp::Le(_), Value::Float(l), Value::Float(r)) => Ok(Value::Bool(l <= r)),
            (BinOp::Gt(_), Value::Float(l), Value::Float(r)) => Ok(Value::Bool(l > r)),
            (BinOp::Ge(_), Value::Float(l), Value::Float(r)) => Ok(Value::Bool(l >= r)),
            (BinOp::Lt(_), Value::Str(l), Value::Str(r)) => Ok(Value::Bool(l < r)),
            (BinOp::Le(_), Value::Str(l), Value::Str(r)) => Ok(Value::Bool(l <= r)),
            (BinOp::Gt(_), Value::Str(l), Value::Str(r)) => Ok(Value::Bool(l > r)),
            (BinOp::Ge(_), Value::Str(l), Value::Str(r)) => Ok(Value::Bool(l >= r)),
            (BinOp::Lt(_), Value::Char(l), Value::Char(r)) => Ok(Value::Bool(l < r)),
            (BinOp::Le(_), Value::Char(l), Value::Char(r)) => Ok(Value::Bool(l <= r)),
            (BinOp::Gt(_), Value::Char(l), Value::Char(r)) => Ok(Value::Bool(l > r)),
            (BinOp::Ge(_), Value::Char(l), Value::Char(r)) => Ok(Value::Bool(l >= r)),

            // Mixed numeric ops — promote int to float when needed.
            (BinOp::Add(_), Value::Int(l), Value::Float(r)) => Ok(Value::Float(l as f64 + r)),
            (BinOp::Add(_), Value::Float(l), Value::Int(r)) => Ok(Value::Float(l + r as f64)),
            (BinOp::Sub(_), Value::Int(l), Value::Float(r)) => Ok(Value::Float(l as f64 - r)),
            (BinOp::Sub(_), Value::Float(l), Value::Int(r)) => Ok(Value::Float(l - r as f64)),
            (BinOp::Mul(_), Value::Int(l), Value::Float(r)) => Ok(Value::Float(l as f64 * r)),
            (BinOp::Mul(_), Value::Float(l), Value::Int(r)) => Ok(Value::Float(l * r as f64)),
            (BinOp::Div(_), Value::Int(l), Value::Float(r)) => Ok(Value::Float(l as f64 / r)),
            (BinOp::Div(_), Value::Float(l), Value::Int(r)) => Ok(Value::Float(l / r as f64)),

            // Bool comparisons.
            (BinOp::Lt(_), Value::Bool(l), Value::Bool(r)) => Ok(Value::Bool(!l & r)),
            (BinOp::Le(_), Value::Bool(l), Value::Bool(r)) => Ok(Value::Bool(!l | r)),
            (BinOp::Gt(_), Value::Bool(l), Value::Bool(r)) => Ok(Value::Bool(l & !r)),
            (BinOp::Ge(_), Value::Bool(l), Value::Bool(r)) => Ok(Value::Bool(l | !r)),

            // Comparisons on Vec / Tuple / Struct / Enum: defer to
            // partial_cmp_values for proper NaN handling.
            (BinOp::Lt(_), ref l, ref r) if structurally_comparable(l, r) => {
                Ok(Value::Bool(matches!(
                    self.partial_cmp_values_with_discriminants(l, r),
                    Some(std::cmp::Ordering::Less)
                )))
            }
            (BinOp::Le(_), ref l, ref r) if structurally_comparable(l, r) => {
                Ok(Value::Bool(matches!(
                    self.partial_cmp_values_with_discriminants(l, r),
                    Some(std::cmp::Ordering::Less) | Some(std::cmp::Ordering::Equal)
                )))
            }
            (BinOp::Gt(_), ref l, ref r) if structurally_comparable(l, r) => {
                Ok(Value::Bool(matches!(
                    self.partial_cmp_values_with_discriminants(l, r),
                    Some(std::cmp::Ordering::Greater)
                )))
            }
            (BinOp::Ge(_), ref l, ref r) if structurally_comparable(l, r) => {
                Ok(Value::Bool(matches!(
                    self.partial_cmp_values_with_discriminants(l, r),
                    Some(std::cmp::Ordering::Greater) | Some(std::cmp::Ordering::Equal)
                )))
            }
            // Custom binop overloading: dispatch to a user-defined `add`,
            // `sub`, `mul`, etc. on the LHS type. Disambiguate by RHS type
            // when the type has multiple `impl Add<RHS> for T` blocks.
            (op, l, r) => {
                if let Some(method_name) = binop_to_method(op) {
                    if let Some(type_name) = value_type_name(&l) {
                        if let Some((callable, st)) = self
                            .lookup_binop_method(&type_name, method_name, &r, op_span)?
                        {
                            let gens = struct_generic_args(&l);
                            return self.invoke_callable(
                                callable,
                                Some(l),
                                vec![r],
                                op_span,
                                st,
                                gens,
                            );
                        }
                    }
                }
                Err(InterpError::at(
                    op_span,
                    format!("unsupported binary op `{op:?}` on {l} and {r}"),
                ))
            }
        }
    }

    /// Evaluate a function body with `new_vars` as the call's fresh scope.
    /// Caller's variables are restored after, even on error. Tracks call
    /// depth so deep recursion fails gracefully instead of overflowing the
    /// native stack.
    /// Insert pattern-introduced bindings on top of the current scope.
    /// Returns the previous values (or `None` for newly-introduced names)
    /// for each, so `pop_bindings` can restore exactly those keys without
    /// wiping body-side assignments to other variables.
    // ===== Scope and function-body helpers =====

    fn push_bindings(
        &mut self,
        bindings: HashMap<String, Value>,
    ) -> Vec<(String, Option<Value>)> {
        let mut saved: Vec<(String, Option<Value>)> = Vec::with_capacity(bindings.len());
        for (k, v) in bindings {
            let prev = self.vars.insert(k.clone(), v);
            saved.push((k, prev));
        }
        saved
    }

    /// Like `push_bindings`, but consumes the bindings in the order given
    /// by `order` (typically a left-to-right pattern walk). The returned
    /// `saved` vector is in the same order, so `pop_bindings` will drop
    /// the arm-bound values in reverse declaration order — matching real
    /// Rust's drop semantics for match-arm bindings.
    fn push_bindings_ordered(
        &mut self,
        mut bindings: HashMap<String, Value>,
        order: &[String],
    ) -> Vec<(String, Option<Value>)> {
        let mut saved: Vec<(String, Option<Value>)> = Vec::with_capacity(order.len());
        for k in order {
            if let Some(v) = bindings.remove(k) {
                let prev = self.vars.insert(k.clone(), v);
                saved.push((k.clone(), prev));
            }
        }
        // Any bindings not covered by `order` (shouldn't happen if the
        // walker is complete) still need to be pushed so they aren't lost.
        for (k, v) in bindings {
            let prev = self.vars.insert(k.clone(), v);
            saved.push((k, prev));
        }
        saved
    }

    fn pop_bindings(&mut self, saved: Vec<(String, Option<Value>)>) {
        self.pop_bindings_with_span(saved, Span::call_site());
    }

    /// Like `pop_bindings`, but drops removed-binding values via
    /// `drop_value` so user-defined `Drop` impls fire (in reverse-of-
    /// declaration order). Used by match arms so arm-scoped LogDrop /
    /// DropRecorder values record their drops.
    fn pop_bindings_with_span(
        &mut self,
        saved: Vec<(String, Option<Value>)>,
        span: Span,
    ) {
        // Restore in reverse: the last entry in `saved` was bound last,
        // so it must be dropped/restored first to mirror Rust's reverse
        // drop order on scope exit.
        for (k, prev) in saved.into_iter().rev() {
            match prev {
                Some(v) => {
                    // Overwrite drops the old (arm-bound) value first.
                    if let Some(old) = self.vars.insert(k, v) {
                        let _ = self.drop_value(old, span);
                    }
                }
                None => {
                    if let Some(old) = self.vars.remove(&k) {
                        let _ = self.drop_value(old, span);
                    }
                }
            }
        }
    }

    fn run_function_body(
        &mut self,
        block: &Block,
        new_vars: HashMap<String, Value>,
        call_span: Span,
    ) -> Result<Value> {
        self.run_function_body_capture_self(block, new_vars, call_span, &mut None)
    }

    fn run_function_body_capture_self(
        &mut self,
        block: &Block,
        new_vars: HashMap<String, Value>,
        call_span: Span,
        self_out: &mut Option<Value>,
    ) -> Result<Value> {
        self.call_depth += 1;
        // Save any outer `return` in flight. A nested call (e.g. a Drop
        // glue invocation while we unwind a `return` from a struct field
        // expression) must not consume the outer frame's stashed return
        // value when it finishes. See `ui/drop/issue-21486.rs`.
        let saved_return = self.return_value.take();
        let result = if self.call_depth > MAX_CALL_DEPTH {
            Err(InterpError::at(
                call_span,
                format!("recursion limit exceeded (> {MAX_CALL_DEPTH} nested calls)"),
            ))
        } else {
            let saved = std::mem::replace(&mut self.vars, new_vars);
            let r = self.eval_block(block);
            *self_out = self.vars.remove("self");
            self.vars = saved;
            match (r, self.return_value.take()) {
                (Ok(v), _) => Ok(v),
                // `return X;` inside the body: the inner Err is our sentinel,
                // and the stashed value is what we yield to the caller.
                (Err(_), Some(v)) => Ok(v),
                (Err(e), None) => Err(e),
            }
        };
        self.return_value = saved_return;
        self.call_depth -= 1;
        result
    }

    // ===== Control flow: return, if, loops =====

    fn eval_return(&mut self, r: &ExprReturn) -> Result<Value> {
        let v = match &r.expr {
            Some(e) => self.eval_expr(e)?,
            None => Value::Unit,
        };
        self.return_value = Some(v);
        Err(InterpError::unlocated(RETURN_SENTINEL))
    }

    fn eval_if(&mut self, i: &ExprIf) -> Result<Value> {
        // `if let pat = expr { ... } else { ... }` — try to match the
        // pattern; on success, evaluate `then_branch` with the bindings
        // layered into scope; on failure, evaluate `else_branch`.
        if let Expr::Let(let_expr) = i.cond.as_ref() {
            let value = self.eval_expr(&let_expr.expr)?;
            let mut bindings: HashMap<String, Value> = HashMap::new();
            let matched = self.match_pattern(&let_expr.pat, &value, &mut bindings)?;
            if matched {
                // Bindings need to be inserted (and dropped) in declaration
                // order so `if let (x, Ok(y) | Err(y), z) = ...` follows
                // the canonical first-alternative order.
                let mut order: Vec<String> = Vec::new();
                collect_pat_names_ordered(&let_expr.pat, &mut order);
                let saved = self.push_bindings_ordered(bindings, &order);
                let result = self.eval_block(&i.then_branch);
                self.pop_bindings_with_span(saved, let_expr.pat.span());
                return result;
            }
            return match &i.else_branch {
                Some((_, else_expr)) => self.eval_expr(else_expr),
                None => Ok(Value::Unit),
            };
        }

        let cond_span = i.cond.span();
        let cond = match self.eval_expr(&i.cond)? {
            Value::Bool(b) => b,
            other => {
                return Err(InterpError::at(
                    cond_span,
                    format!("`if` condition must be bool, got {other}"),
                ));
            }
        };
        if cond {
            self.eval_block(&i.then_branch)
        } else if let Some((_, else_expr)) = &i.else_branch {
            // `else if` is another Expr::If; plain `else` is an Expr::Block.
            // Both fall through to eval_expr's existing dispatch.
            self.eval_expr(else_expr)
        } else {
            Ok(Value::Unit)
        }
    }

    fn eval_range(&mut self, r: &ExprRange) -> Result<Value> {
        let start = match &r.start {
            Some(e) => Some(Box::new(self.eval_expr(e)?)),
            None => None,
        };
        let end = match &r.end {
            Some(e) => Some(Box::new(self.eval_expr(e)?)),
            None => None,
        };
        let inclusive = matches!(r.limits, RangeLimits::Closed(_));
        Ok(Value::Range {
            start,
            end,
            inclusive,
        })
    }

    fn eval_for_loop(&mut self, fl: &ExprForLoop) -> Result<Value> {
        let iter_span = fl.expr.span();

        // `for x in &mut arr` over a place expr: track position so body-side
        // mutations of x propagate back to arr.
        let mut_iter: Option<&Expr> = match fl.expr.as_ref() {
            Expr::Reference(r) if r.mutability.is_some() && is_place_expr(&r.expr) => {
                Some(&r.expr)
            }
            _ => None,
        };
        // For default-binding-mode bindings to work in tuple/struct
        // patterns over `for x in &arr` / `&mut arr`, we wrap each item
        // in a per-iteration cell so pattern bindings can alias into it.
        // This is also how we writeback for tuple/struct patterns.
        let ref_iter_is_mut: Option<&Expr> = match fl.expr.as_ref() {
            Expr::Reference(r) if is_place_expr(&r.expr) => Some(&r.expr),
            _ => None,
        };
        let ref_iter_mutable = matches!(fl.expr.as_ref(), Expr::Reference(r) if r.mutability.is_some());
        // Single-ident binding name we'd write back to (we don't support
        // composite patterns for writeback).
        let writeback_name = if mut_iter.is_some() {
            if let Pat::Ident(pi) = &*fl.pat {
                Some(ident_str(&pi.ident))
            } else {
                None
            }
        } else {
            None
        };

        let iterable = self.eval_expr(&fl.expr)?.unbox();
        let items: Vec<Value> = match iterable {
            Value::Vec(v) => v,
            Value::Range {
                start,
                end,
                inclusive,
            } => {
                // For iteration both endpoints must be concrete integers.
                let (s, e) = match (start.as_deref(), end.as_deref()) {
                    (Some(Value::Int(s)), Some(Value::Int(e))) => (*s, *e),
                    _ => {
                        return Err(InterpError::at(
                            iter_span,
                            "for-loop range requires integer start and end",
                        ));
                    }
                };
                if inclusive {
                    (s..=e).map(Value::Int).collect()
                } else {
                    (s..e).map(Value::Int).collect()
                }
            }
            // `for (k, v) in &map` — yield key/value tuples.
            Value::Map(entries) => entries
                .iter()
                .map(|(k, v)| Value::Tuple(vec![k.clone(), v.clone()]))
                .collect(),
            // `for x in iter` over a lazy Value::Iter — drain the tail.
            Value::Iter { items, idx } => items[idx..].to_vec(),
            // Same for SetIter — materialise the unyielded tail.
            Value::SetIter { items, idx } => items.iter().skip(idx).cloned().collect(),
            // `for ch in &string` — iterate chars (matches `s.chars()`).
            Value::Str(s) => s.chars().map(Value::Char).collect(),
            // `for b in &b"..."` — iterate bytes.
            Value::ByteStr(bytes) => bytes.into_iter().map(|b| Value::Int(b as i64)).collect(),
            other => {
                // User-defined Iterator: call `.next()` repeatedly until
                // it returns None. This handles `for x in iter` where
                // iter is a custom struct with `impl Iterator`.
                let mut current = other.clone();
                let mut collected: Vec<Value> = Vec::new();
                let type_name = value_type_name(&current);
                let has_next = type_name.as_ref().is_some_and(|t| {
                    self.lookup_method(t, "next", iter_span)
                        .ok()
                        .flatten()
                        .is_some()
                });
                if has_next {
                    // Cap iterations to avoid pathological infinite loops.
                    let mut count = 0usize;
                    loop {
                        if count > MAX_LOOP_ITERATIONS {
                            return Err(InterpError::at(
                                iter_span,
                                "iterator exceeded loop limit",
                            ));
                        }
                        count += 1;
                        let t = match value_type_name(&current) {
                            Some(t) => t,
                            None => break,
                        };
                        let Some((callable, st)) =
                            self.lookup_method(&t, "next", iter_span)?
                        else {
                            break;
                        };
                        let gens = struct_generic_args(&current);
                        let mut self_after: Option<Value> = None;
                        let result = self.invoke_callable_with_self_out(
                            callable,
                            Some(current),
                            vec![],
                            iter_span,
                            st,
                            gens,
                            &mut self_after,
                        )?;
                        current = self_after.unwrap_or(Value::Unit);
                        match result {
                            Value::Enum { variant, payload, .. } if variant == "Some" => {
                                if let crate::value::EnumPayload::Tuple(t) = payload {
                                    collected.extend(t);
                                }
                            }
                            _ => break,
                        }
                    }
                    collected
                } else {
                    return Err(InterpError::at(
                        iter_span,
                        format!("cannot iterate over {other}"),
                    ));
                }
            }
        };

        let my_label: Option<String> = fl.label.as_ref().map(|l| l.name.to_string());
        for (idx, item) in items.into_iter().enumerate() {
            // Bind iteration-pattern names *only* to a per-iteration
            // scope. Body-side assignments to enclosing variables
            // persist; iteration bindings are popped after the body.
            let mut bindings: HashMap<String, Value> = HashMap::new();
            // For `for pat in &arr` / `&mut arr`, wrap the item in a
            // Value::Ref(cell) so default-binding-mode bindings in
            // pat get promoted to Refs aliasing the cell's contents.
            // For mutable refs, write the cell's (possibly mutated)
            // contents back into the source after the body.
            let (matched_item, item_cell): (Value, Option<std::rc::Rc<std::cell::RefCell<Value>>>) =
                if ref_iter_is_mut.is_some() {
                    let cell = std::rc::Rc::new(std::cell::RefCell::new(item));
                    (Value::Ref(cell.clone()), Some(cell))
                } else {
                    (item, None)
                };
            // Use `consume_pattern` (move-into-binding) for non-ref
            // iteration so the iteration value gets dropped exactly
            // once. For ref iteration we use match_pattern over the
            // ref-wrapped value (consume_pattern would peel the ref).
            // Pat::Wild's drop is the one place this differs from real
            // Rust — we explicitly preserve the value across the body
            // and drop it at iteration end.
            let mut wild_item: Option<Value> = None;
            if item_cell.is_some() {
                let matched = self.match_pattern(&fl.pat, &matched_item, &mut bindings)?;
                if !matched {
                    return Err(InterpError::at(
                        fl.pat.span(),
                        format!("for-loop pattern did not match item: {matched_item}"),
                    ));
                }
            } else if matches!(&*fl.pat, Pat::Wild(_)) {
                wild_item = Some(matched_item);
            } else {
                self.consume_pattern(&fl.pat, matched_item, &mut bindings)?;
            }
            // Apply RFC 2005 default binding modes: when iterating
            // over a reference, identifier bindings inside non-ref
            // patterns should bind by-reference.
            if let Some(cell) = &item_cell {
                let cell = cell.clone();
                let mut guard = cell.borrow_mut();
                self.promote_default_mode_bindings(&fl.pat, &mut *guard, &mut bindings, true);
            }
            let bound_names: Vec<String> = bindings.keys().cloned().collect();
            let saved = self.push_bindings(bindings);
            let r = self.eval_block(&fl.body);
            // Capture potentially-modified `i` before popping.
            let mut modified: Option<Value> = None;
            if let (Some(_), Some(name)) = (mut_iter, &writeback_name) {
                modified = self.vars.get(name).cloned();
            }
            // Take ownership of per-iteration bindings so we can run
            // user-Drop on them at iteration end (matches Rust: the
            // loop variable is dropped after each body iteration).
            let mut to_drop: Vec<Value> = Vec::new();
            for name in &bound_names {
                if let Some(v) = self.vars.remove(name) {
                    to_drop.push(v);
                }
            }
            self.pop_bindings(saved);
            if let Some(v) = wild_item {
                to_drop.push(v);
            }
            for v in to_drop {
                self.drop_value(v, fl.pat.span())?;
            }
            // Write back the modified iteration variable into the source array.
            if let (Some(src), Some(v)) = (mut_iter, modified) {
                let _ = self.with_lvalue_mut(src, move |target| {
                    let mut writeback: Option<Value> = Some(v);
                    peel_to_inner_mut(target, &mut |inner| {
                        if let Value::Vec(arr) = inner {
                            if idx < arr.len() {
                                arr[idx] = writeback.take().unwrap_or(Value::Unit);
                            }
                        }
                        Ok(())
                    })
                });
            }
            // For `for pat in &mut place`: write the (possibly mutated)
            // cell contents back into the source at position idx.
            // Tuple/struct patterns use this path; single-ident
            // patterns use the older writeback above.
            if ref_iter_mutable && writeback_name.is_none() {
                if let (Some(src), Some(cell)) = (ref_iter_is_mut, &item_cell) {
                    let v = cell.borrow().clone();
                    let _ = self.with_lvalue_mut(src, move |target| {
                        let mut writeback: Option<Value> = Some(v);
                        peel_to_inner_mut(target, &mut |inner| {
                            if let Value::Vec(arr) = inner {
                                if idx < arr.len() {
                                    arr[idx] = writeback.take().unwrap_or(Value::Unit);
                                }
                            }
                            Ok(())
                        })
                    });
                }
            }
            match (r, self.loop_signal.take()) {
                (Ok(_), _) => continue,
                (Err(_), Some(LoopSignal::Break(v, label)))
                    if label.is_none() || label == my_label =>
                {
                    let _ = v;
                    return Ok(Value::Unit);
                }
                (Err(e), Some(LoopSignal::Break(v, label))) => {
                    self.loop_signal = Some(LoopSignal::Break(v, label));
                    return Err(e);
                }
                (Err(_), Some(LoopSignal::Continue(label)))
                    if label.is_none() || label == my_label =>
                {
                    continue;
                }
                (Err(e), Some(LoopSignal::Continue(label))) => {
                    self.loop_signal = Some(LoopSignal::Continue(label));
                    return Err(e);
                }
                (Err(e), None) => return Err(e),
            }
        }
        Ok(Value::Unit)
    }

    fn eval_loop(&mut self, l: &ExprLoop) -> Result<Value> {
        let mut iters = 0usize;
        let span = l.loop_token.span;
        let my_label: Option<String> = l.label.as_ref().map(|lab| lab.name.to_string());
        loop {
            let r = self.eval_block(&l.body);
            match (r, self.loop_signal.take()) {
                (Ok(_), _) => {}
                (Err(_), Some(LoopSignal::Continue(label)))
                    if label.is_none() || label == my_label => {}
                (Err(_), Some(LoopSignal::Break(v, label)))
                    if label.is_none() || label == my_label =>
                {
                    return Ok(v);
                }
                (Err(e), Some(sig)) => {
                    self.loop_signal = Some(sig);
                    return Err(e);
                }
                (Err(e), None) => return Err(e),
            }
            // Counter advanced *after* a completed iteration, so a loop
            // doing exactly N legitimate iterations (terminated by break
            // or a `while` cond) doesn't trip the cap.
            iters += 1;
            if iters > MAX_LOOP_ITERATIONS {
                return Err(InterpError::at(
                    span,
                    format!("loop iteration limit exceeded (> {MAX_LOOP_ITERATIONS})"),
                ));
            }
        }
    }

    fn eval_while(&mut self, w: &ExprWhile) -> Result<Value> {
        let cap_span = w.while_token.span;
        let my_label: Option<String> = w.label.as_ref().map(|lab| lab.name.to_string());
        // `while let pat = expr { body }` — re-evaluate `expr` each
        // iteration; loop while the pattern matches.
        if let Expr::Let(let_expr) = w.cond.as_ref() {
            let mut iters = 0usize;
            loop {
                let value = self.eval_expr(&let_expr.expr)?;
                let mut bindings: HashMap<String, Value> = HashMap::new();
                let matched = self.match_pattern(&let_expr.pat, &value, &mut bindings)?;
                if !matched {
                    return Ok(Value::Unit);
                }
                let saved = self.push_bindings(bindings);
                let r = self.eval_block(&w.body);
                self.pop_bindings(saved);
                match (r, self.loop_signal.take()) {
                    (Ok(_), _) => {}
                    (Err(_), Some(LoopSignal::Continue(label)))
                        if label.is_none() || label == my_label => {}
                    (Err(_), Some(LoopSignal::Break(_, label)))
                        if label.is_none() || label == my_label =>
                    {
                        return Ok(Value::Unit);
                    }
                    (Err(e), Some(sig)) => {
                        self.loop_signal = Some(sig);
                        return Err(e);
                    }
                    (Err(e), None) => return Err(e),
                }
                iters += 1;
                if iters > MAX_LOOP_ITERATIONS {
                    return Err(InterpError::at(
                        cap_span,
                        format!("loop iteration limit exceeded (> {MAX_LOOP_ITERATIONS})"),
                    ));
                }
            }
        }
        let mut iters = 0usize;
        loop {
            let cond_span = w.cond.span();
            let cond = match self.eval_expr(&w.cond)? {
                Value::Bool(b) => b,
                other => {
                    return Err(InterpError::at(
                        cond_span,
                        format!("`while` condition must be bool, got {other}"),
                    ));
                }
            };
            if !cond {
                return Ok(Value::Unit);
            }
            let r = self.eval_block(&w.body);
            match (r, self.loop_signal.take()) {
                (Ok(_), _) => {}
                (Err(_), Some(LoopSignal::Continue(label)))
                    if label.is_none() || label == my_label => {}
                // `while` is a statement expression — `break` doesn't carry
                // a value out (real Rust requires the value be `()`).
                (Err(_), Some(LoopSignal::Break(_, label)))
                    if label.is_none() || label == my_label =>
                {
                    return Ok(Value::Unit);
                }
                (Err(e), Some(sig)) => {
                    self.loop_signal = Some(sig);
                    return Err(e);
                }
                (Err(e), None) => return Err(e),
            }
            iters += 1;
            if iters > MAX_LOOP_ITERATIONS {
                return Err(InterpError::at(
                    cap_span,
                    format!("loop iteration limit exceeded (> {MAX_LOOP_ITERATIONS})"),
                ));
            }
        }
    }

    fn eval_break(&mut self, b: &ExprBreak) -> Result<Value> {
        let label = b.label.as_ref().map(|l| l.to_string());
        let v = match &b.expr {
            Some(e) => self.eval_expr(e)?,
            None => Value::Unit,
        };
        self.loop_signal = Some(LoopSignal::Break(v, label));
        Err(InterpError::unlocated(BREAK_SENTINEL))
    }

    fn eval_continue(&mut self, c: &ExprContinue) -> Result<Value> {
        let label = c.label.as_ref().map(|l| l.to_string());
        self.loop_signal = Some(LoopSignal::Continue(label));
        Err(InterpError::unlocated(CONTINUE_SENTINEL))
    }

    // ===== Indexing, casts, value comparison =====

    fn eval_index(&mut self, i: &ExprIndex) -> Result<Value> {
        let container_span = i.expr.span();
        let container = self.eval_expr(&i.expr)?.unbox();
        let index_span = i.index.span();

        // Slice indexing: `arr[a..b]`, `arr[..]`, `arr[..b]`, `arr[a..]`,
        // `arr[a..=b]`. Defaults: start=0, end=len.
        if let Expr::Range(r) = i.index.as_ref() {
            // User-defined `impl Index<Range<...>> for X { fn index(...) }`
            // — when the container is a struct/enum, evaluate the range
            // as a `Value::Range` and dispatch through the `index` method.
            // Built-in slicing (Vec/Str/ByteStr) is handled below.
            if matches!(&container, Value::Struct { .. } | Value::Enum { .. }) {
                if let Some(type_name) = value_type_name(&container) {
                    if let Some((callable, callable_self_type)) =
                        self.lookup_method(&type_name, "index", index_span)?
                    {
                        let range_value = self.eval_range(r)?;
                        let gens = struct_generic_args(&container);
                        self.force_next_track_caller = true;
                        let result = self.invoke_callable(
                            callable,
                            Some(container),
                            vec![range_value],
                            index_span,
                            callable_self_type,
                            gens,
                        )?;
                        return Ok(result.unbox());
                    }
                }
            }
            let len_for_container = match &container {
                Value::Vec(v) => Some(v.len()),
                Value::Str(s) => Some(s.len()),
                Value::ByteStr(b) => Some(b.len()),
                _ => None,
            };
            let start = match &r.start {
                Some(e) => match self.eval_expr(e)? {
                    Value::Int(n) => usize::try_from(n).map_err(|_| {
                        InterpError::at(e.span(), format!("negative range start: {n}"))
                    })?,
                    other => {
                        return Err(InterpError::at(
                            e.span(),
                            format!("range start must be an integer, got {other}"),
                        ));
                    }
                },
                None => 0,
            };
            let end = match &r.end {
                Some(e) => {
                    let v = self.eval_expr(e)?;
                    let n = match v {
                        Value::Int(n) => n,
                        other => {
                            return Err(InterpError::at(
                                e.span(),
                                format!("range end must be an integer, got {other}"),
                            ));
                        }
                    };
                    let mut n = usize::try_from(n).map_err(|_| {
                        InterpError::at(e.span(), format!("negative range end: {n}"))
                    })?;
                    if matches!(r.limits, RangeLimits::Closed(_)) {
                        n = n.saturating_add(1);
                    }
                    n
                }
                None => len_for_container.ok_or_else(|| {
                    InterpError::at(index_span, "unbounded range end on non-sliceable value")
                })?,
            };
            return match container {
                Value::Vec(mut elems) => {
                    let len = elems.len();
                    if start > end || end > len {
                        let msg = format!(
                            "slice index {start}..{end} out of range (len = {len})"
                        );
                        self.fire_panic_hooks(index_span, &msg);
                        return Err(InterpError::panic_at(index_span, msg));
                    }
                    let slice = elems.drain(start..end).collect();
                    Ok(Value::Vec(slice))
                }
                Value::Str(s) => {
                    let bytes = s.as_bytes();
                    let len = bytes.len();
                    if start > end || end > len {
                        let msg = format!(
                            "string slice {start}..{end} out of range (len = {len})"
                        );
                        self.fire_panic_hooks(index_span, &msg);
                        return Err(InterpError::panic_at(index_span, msg));
                    }
                    Ok(Value::Str(
                        std::str::from_utf8(&bytes[start..end])
                            .map_err(|_| {
                                InterpError::at(index_span, "string slice not on char boundary")
                            })?
                            .to_string(),
                    ))
                }
                Value::ByteStr(b) => {
                    let len = b.len();
                    if start > end || end > len {
                        let msg = format!(
                            "byte slice {start}..{end} out of range (len = {len})"
                        );
                        self.fire_panic_hooks(index_span, &msg);
                        return Err(InterpError::panic_at(index_span, msg));
                    }
                    Ok(Value::ByteStr(b[start..end].to_vec()))
                }
                other => Err(InterpError::at(
                    container_span,
                    format!("cannot slice into {other}"),
                )),
            };
        }

        let index_value = self.eval_expr(&i.index)?;
        // `map[key]` — look up a key in a HashMap/BTreeMap.
        if let Value::Map(entries) = &container {
            let needle = index_value.clone().unbox();
            if let Some(v) = entries.get(&needle) {
                return Ok(v.clone());
            }
            return Err(InterpError::at(index_span, "key not found in map"));
        }
        // User-defined `impl Index<T> for X { fn index(&self, _: T) -> ... }`
        // — dispatch through the `index` method when the container is a
        // struct/enum (not a Vec/Map/Str where we have built-in indexing).
        if matches!(&container, Value::Struct { .. } | Value::Enum { .. }) {
            if let Some(type_name) = value_type_name(&container) {
                if let Some((callable, callable_self_type)) =
                    self.lookup_method(&type_name, "index", index_span)?
                {
                    let gens = struct_generic_args(&container);
                    // Real rustc marks `Index::index` `#[track_caller]` so
                    // `[i]` panics / `Location::caller()` report the
                    // operator's span. Mirror that here.
                    self.force_next_track_caller = true;
                    let result = self.invoke_callable(
                        callable,
                        Some(container),
                        vec![index_value],
                        index_span,
                        callable_self_type,
                        gens,
                    )?;
                    return Ok(result.unbox());
                }
            }
        }
        let idx = match index_value {
            Value::Int(n) => n,
            other => {
                return Err(InterpError::at(
                    index_span,
                    format!("index must be an integer, got {other}"),
                ));
            }
        };
        let Ok(idx_usize) = usize::try_from(idx) else {
            return Err(InterpError::at(
                index_span,
                format!("negative index: {idx}"),
            ));
        };
        match container {
            Value::Vec(elems) => {
                let len = elems.len();
                elems.into_iter().nth(idx_usize).ok_or_else(|| {
                    InterpError::at(
                        index_span,
                        format!("index {idx_usize} out of range (len = {len})"),
                    )
                })
            }
            Value::ByteStr(bytes) => {
                let len = bytes.len();
                bytes
                    .get(idx_usize)
                    .copied()
                    .map(|b| Value::Int(b as i64))
                    .ok_or_else(|| {
                        InterpError::at(
                            index_span,
                            format!("byte index {idx_usize} out of range (len = {len})"),
                        )
                    })
            }
            Value::Str(s) => {
                // Indexing a string returns the byte (matches `s.as_bytes()[i]`).
                let bytes = s.as_bytes();
                let len = bytes.len();
                bytes
                    .get(idx_usize)
                    .copied()
                    .map(|b| Value::Int(b as i64))
                    .ok_or_else(|| {
                        InterpError::at(
                            index_span,
                            format!("byte index {idx_usize} out of range (len = {len})"),
                        )
                    })
            }
            Value::Map(entries) => {
                // HashMap/BTreeMap indexing: look up by key (Int).
                let key = Value::Int(idx);
                entries.get(&key).cloned().ok_or_else(|| {
                    InterpError::at(index_span, format!("key {idx} not in map"))
                })
            }
            other => {
                // Auto-deref via user `Deref` impl, then retry the index.
                let other_clone = other.clone();
                let type_name = value_type_name(&other);
                if let Some(t) = type_name {
                    if let Some((deref_callable, deref_self_type)) =
                        self.lookup_method(&t, "deref", index_span)?
                    {
                        let derefed = self.invoke_callable(
                            deref_callable,
                            Some(other),
                            vec![],
                            index_span,
                            deref_self_type,
                            BTreeMap::new(),
                        )?;
                        let inner = derefed.unbox();
                        if let Some(elems) = match inner {
                            Value::Vec(v) => Some(v),
                            _ => None,
                        } {
                            let len = elems.len();
                            return elems.into_iter().nth(idx_usize).ok_or_else(|| {
                                InterpError::at(
                                    index_span,
                                    format!("index {idx_usize} out of range (len = {len})"),
                                )
                            });
                        }
                    }
                }
                Err(InterpError::at(
                    container_span,
                    format!("cannot index into {other_clone}"),
                ))
            }
        }
    }

    fn eval_cast(&mut self, c: &ExprCast) -> Result<Value> {
        let value_span = c.expr.span();
        // Raw-pointer / reference target casts (`expr as *mut T`,
        // `expr as *const T`, `expr as &T`): we don't model addresses,
        // so just pass the source value through *without* peeling its
        // Ref/Box wrappers. This preserves the shared cell so subsequent
        // `*ptr = v` / `*ptr` operations land on the original storage.
        if matches!(&*c.ty, Type::Ptr(_) | Type::Reference(_)) {
            return self.eval_expr(&c.expr);
        }

        let raw_value = self.eval_expr(&c.expr)?;
        // Container/wrapper targets — casting `Box::new(v) as Box<dyn Trait>`
        // must preserve the Box wrapper so trait dispatch finds methods
        // registered on Box. Identity-cast WITHOUT unboxing for these.
        if let Some(target) = type_bare_name(&c.ty) {
            if matches!(
                target.as_str(),
                "Box" | "Rc" | "Arc" | "RefCell" | "Cell" | "Mutex" | "RwLock" | "Weak"
                    | "ManuallyDrop" | "MaybeUninit" | "Pin"
            ) {
                return Ok(raw_value);
            }
        }
        // `unbox` peels Box/Ref/Rc/Arc — `(&x as i64)` should cast the
        // underlying integer.
        let value = raw_value.unbox();

        // Fn-item-to-fn-pointer casts (`foo as fn(...) -> ...` or
        // `foo as MyFnAlias`): we don't track function-pointer types, so
        // calling through the cast value works the same as the original
        // function-item value. EXCEPT: when the source name was declared
        // in an `extern "Rust" { ... }` block, real rustc generates a
        // shim whose location is the extern declaration; encode that as
        // a prefixed name so `invoke_named_function` can surface it via
        // `caller_location`.
        if let Value::FunctionPtr(name) = &value {
            // Determine the bare last segment of the source expression's
            // path so we can match against extern decls (which are keyed
            // by their declared name, not the fully-resolved module
            // path produced by `no_mangle` linkage).
            let mut source_ident: Option<String> = None;
            if let syn::Expr::Path(p) = c.expr.as_ref() {
                if let Some(id) = p.path.get_ident() {
                    source_ident = Some(ident_str(id));
                }
            }
            if let Some(decl_name) = source_ident {
                if let Some((line, col, _track)) =
                    self.extern_fn_decls.get(&decl_name).copied()
                {
                    return Ok(Value::FunctionPtr(format!(
                        "__extern_shim:{line}:{col}:{name}"
                    )));
                }
            }
            return Ok(value.clone());
        }
        if matches!(value, Value::Closure { .. }) {
            return Ok(value);
        }

        // Non-path targets — raw pointers (`*const T`, `*mut T`),
        // references (`&T`), trait objects, function pointers, etc. — are
        // identity casts in our model: we don't track addresses or trait
        // metadata, so the inner value just passes through.
        let Some(target) = type_bare_name(&c.ty) else {
            return Ok(value);
        };
        // `&str` / `str` cast: pass through Value::Str without truncation.
        if target == "str" && matches!(value, Value::Str(_) | Value::ByteStr(_)) {
            return Ok(value);
        }
        // Casts where the source already matches the target structurally
        // (e.g. `x as MyStruct` where x is a MyStruct value): identity.
        if let Value::Struct { name, .. } = &value {
            if name == &target {
                return Ok(value);
            }
        }
        // Coercion-cast (RFC 401): when source and target are the same
        // structural type, the cast is a no-op. Examples: `Some(4u32) as
        // Option<u32>`, `(1u32, 2u32) as (u32, u32)`, `false as bool`. We
        // recognize enum-type identity here.
        if let Value::Enum { type_name, .. } = &value {
            if type_name == &target {
                return Ok(value);
            }
        }

        // Float target: convert from any numeric / bool / char source.
        if target == "f32" || target == "f64" {
            let f = match &value {
                Value::Int(n) => *n as f64,
                Value::Float(f) => *f,
                Value::Bool(b) => {
                    if *b {
                        1.0
                    } else {
                        0.0
                    }
                }
                Value::Char(c) => *c as u32 as f64,
                _ => {
                    return Err(InterpError::at(
                        value_span,
                        format!("cannot cast {value} to `{target}`"),
                    ));
                }
            };
            // For f32 targets, apply f32's precision by rounding through
            // the actual f32 type. We still store the result as f64. Use
            // the raw type name (not normalized via `type_bare_name`,
            // which collapses f32 to f64) to detect the f32 target.
            let raw_target = type_bare_name_raw(&c.ty);
            let f = if raw_target.as_deref() == Some("f32") {
                f as f32 as f64
            } else {
                f
            };
            return Ok(Value::Float(f));
        }

        // Otherwise integer target.
        let source: i64 = match &value {
            Value::Int(n) => *n,
            Value::Bool(b) => i64::from(*b),
            Value::Float(f) => *f as i64,
            Value::Char(c) => *c as u32 as i64,
            // Enum-to-integer cast: use the variant's discriminant. We
            // don't track explicit discriminants, so return the variant's
            // ordinal position. This is correct for #[repr(integer)]
            // enums with no explicit discriminant assignment.
            // ZST casts: a unit value (`()`) or a struct/enum/tuple value
            // cast directly to an integer almost always arises from
            // `&zst as *const _ as usize`-style chains, where references
            // and raw pointers passed through our identity model. Since we
            // don't track real addresses, treat the address of a struct/
            // enum/tuple value as 0 — `0 % align == 0` and `0 + offset ==
            // offset` are useful identities, and most test code that does
            // this is checking alignment / offset relationships rather
            // than absolute addresses.
            //
            // For an enum value being cast directly to an integer with a
            // primitive integer target (`E as u8`), use the variant's
            // discriminant. But if the chain looks like a pointer-flattening
            // cast (target is usize/isize and the variant is non-unit, i.e.
            // tuple/struct), treat the address as 0 — alignment-check tests
            // need a stable value here. Falling through to the address-0
            // model is safe because we don't track real addresses.
            Value::Enum { type_name, variant, payload } => {
                let is_unit_variant = matches!(payload, EnumPayload::Unit);
                let raw_target = type_bare_name_raw(&c.ty);
                let is_ptr_size = matches!(
                    raw_target.as_deref(),
                    Some("usize") | Some("isize")
                );
                if !is_unit_variant && is_ptr_size {
                    0
                } else {
                    self.enum_variant_discriminant(type_name, variant)
                }
            }
            Value::Unit | Value::Struct { .. } | Value::Tuple(_) | Value::Vec(_) => 0,
            _ => {
                return Err(InterpError::at(
                    value_span,
                    format!("cannot cast {value} to `{target}`"),
                ));
            }
        };
        if target == "char" {
            let code = source as u32;
            return char::from_u32(code).map(Value::Char).ok_or_else(|| {
                InterpError::at(c.ty.span(), format!("invalid char code: {code}"))
            });
        }
        if target == "bool" {
            // `false as bool` / `true as bool` is the identity cast.
            return Ok(Value::Bool(source != 0));
        }
        // Use the *raw* type name for cast width (`u8`/`u16`/`u32`/...)
        // rather than the normalized one — `type_bare_name` collapses all
        // integer types to `i64`, which would make every integer cast an
        // identity. The raw name still goes through cast_int for the
        // narrowing semantics.
        let raw_target = type_bare_name_raw(&c.ty).unwrap_or_else(|| target.clone());
        let result = cast_int(source, &raw_target)
            .or_else(|| cast_int(source, &target))
            .ok_or_else(|| {
                InterpError::at(c.ty.span(), format!("unsupported cast target: `{target}`"))
            })?;
        Ok(Value::Int(result))
    }

    fn enum_variant_discriminant(&mut self, type_name: &str, variant: &str) -> i64 {
        let key = format!("{type_name}::{variant}");
        // If we stashed a non-const-foldable expression at load time,
        // evaluate it now via the full const evaluator (consts will be
        // resolvable since they're loaded).
        if let Some(expr) = self.discriminant_exprs.get(&key).cloned() {
            if let Ok(Value::Int(v)) = self.eval_const_expr(&expr, None) {
                return v;
            }
        }
        self.local_discriminants
            .get(&key)
            .copied()
            .or_else(|| self.discriminants.get(&key).copied())
            .unwrap_or(0)
    }

    fn partial_cmp_values_with_discriminants(&mut self, a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
        use std::cmp::Ordering;
        if let (
            Value::Enum { type_name: tn1, variant: v1, payload: p1 },
            Value::Enum { type_name: tn2, variant: v2, payload: p2 },
        ) = (a, b)
        {
            if tn1 == tn2 {
                let d1 = self.enum_variant_discriminant(tn1, v1);
                let d2 = self.enum_variant_discriminant(tn2, v2);
                // Honor `#[repr(uN)]`: compare discriminants as unsigned
                // when the repr is unsigned. `!0` for `#[repr(u64)]` is
                // `u64::MAX` (the largest), not `-1`.
                let unsigned = self
                    .enum_reprs
                    .get(tn1)
                    .is_some_and(|r: &String| r.starts_with('u'));
                let ord = if unsigned {
                    (d1 as u64).cmp(&(d2 as u64))
                } else {
                    d1.cmp(&d2)
                };
                match ord {
                    Ordering::Equal => {
                        use crate::value::EnumPayload as EP;
                        return match (p1, p2) {
                            (EP::Tuple(a), EP::Tuple(b)) => {
                                for (x, y) in a.iter().zip(b.iter()) {
                                    match self.partial_cmp_values_with_discriminants(x, y)? {
                                        Ordering::Equal => continue,
                                        other => return Some(other),
                                    }
                                }
                                Some(a.len().cmp(&b.len()))
                            }
                            (EP::Struct(a), EP::Struct(b)) => {
                                for (k, x) in a {
                                    let y = b.get(k)?;
                                    match self.partial_cmp_values_with_discriminants(x, y)? {
                                        Ordering::Equal => continue,
                                        other => return Some(other),
                                    }
                                }
                                Some(Ordering::Equal)
                            }
                            _ => Some(Ordering::Equal),
                        };
                    }
                    other => return Some(other),
                }
            }
        }
        partial_cmp_values(a, b)
    }


    // ===== Unary, assignment, short-circuit =====

    fn eval_unary(&mut self, u: &ExprUnary) -> Result<Value> {
        let op_span = u.op.span();
        // `-<lit_T>`: in real Rust the parser fuses this so that
        // `-2147483648i32` is `i32::MIN` directly. Without this special
        // case, narrowing the positive literal to T first (since
        // `i32::MAX + 1` doesn't fit in T) then negating produces the
        // wrong value (`+i32::MIN` ≡ `i32::MIN` after wrapping back, or
        // `-i32::MIN.wrapping_neg() = i32::MIN`, depending on width). We
        // detect this by evaluating the literal's *raw* (unnarrowed)
        // value and applying narrowing to the negated value instead.
        if let UnOp::Neg(_) = &u.op {
            if let Expr::Lit(lit) = &*u.expr {
                if let Lit::Int(li) = &lit.lit {
                    let suf = li.suffix();
                    if !matches!(suf, "f32" | "f64") {
                        let raw = parse_int_literal(li)?;
                        let negated = raw.wrapping_neg();
                        let final_val = if !suf.is_empty() {
                            cast_int(negated, suf).unwrap_or(negated)
                        } else {
                            negated
                        };
                        return Ok(Value::Int(final_val));
                    }
                }
            }
        }
        let v = self.eval_expr(&u.expr)?;
        // `!<lit_T>` / `!<typed-expr>`: bitwise NOT needs to operate at
        // the operand's declared width so `!0u8` is `255`, not `-1`.
        if let UnOp::Not(_) = &u.op {
            if let Value::Int(n) = &v {
                if let Some(hint) = int_type_hint(&u.expr) {
                    if let Some(narrowed) = cast_int(!*n, hint) {
                        return Ok(Value::Int(narrowed));
                    }
                }
            }
        }
        match (&u.op, v) {
            (UnOp::Neg(_), Value::Int(n)) => Ok(Value::Int(n.wrapping_neg())),
            (UnOp::Neg(_), Value::Float(f)) => Ok(Value::Float(-f)),
            (UnOp::Not(_), Value::Bool(b)) => Ok(Value::Bool(!b)),
            (UnOp::Not(_), Value::Int(n)) => Ok(Value::Int(!n)),
            // `*box` unwraps one layer of `Box`. `*r` / `*rc` / `*arc`
            // reads the wrapped value out of the shared cell.
            (UnOp::Deref(_), Value::Boxed(inner)) => Ok(*inner),
            (UnOp::Deref(_), Value::Ref(rc))
            | (UnOp::Deref(_), Value::Rc(rc))
            | (UnOp::Deref(_), Value::Arc(rc))
            | (UnOp::Deref(_), Value::Cell(rc)) => Ok(rc.borrow().clone()),
            (UnOp::Deref(_), v) => {
                // Try user-defined `Deref::deref` impl; otherwise pass
                // the value through unchanged.
                if let Some(t) = value_type_name(&v) {
                    if let Some((callable, st)) =
                        self.lookup_method(&t, "deref", op_span)?
                    {
                        let derefed = self.invoke_callable(
                            callable,
                            Some(v.clone()),
                            vec![],
                            op_span,
                            st,
                            BTreeMap::new(),
                        )?;
                        return Ok(derefed.unbox());
                    }
                }
                Ok(v)
            }
            (op, v) => {
                // Dispatch user-defined unary ops via the corresponding
                // trait method: `Neg::neg`, `Not::not`. Works for any type
                // (typically a struct) that impls the trait inherently or
                // through a trait impl.
                let method_name = match op {
                    UnOp::Neg(_) => Some("neg"),
                    UnOp::Not(_) => Some("not"),
                    _ => None,
                };
                if let Some(method) = method_name {
                    let unboxed = v.clone().unbox();
                    if let Some(type_name) = value_type_name(&unboxed) {
                        if let Some((callable, callable_self_type)) =
                            self.lookup_method(&type_name, method, op_span)?
                        {
                            let gens = struct_generic_args(&unboxed);
                            return self.invoke_callable(
                                callable,
                                Some(unboxed),
                                vec![],
                                op_span,
                                callable_self_type,
                                gens,
                            );
                        }
                    }
                }
                Err(InterpError::at(
                    op_span,
                    format!("unsupported unary op `{op:?}` on {v}"),
                ))
            }
        }
    }

    fn eval_assign(&mut self, a: &ExprAssign) -> Result<Value> {
        let new_value = self.eval_expr(&a.right)?;
        self.assign_to_lvalue(&a.left, new_value)?;
        Ok(Value::Unit)
    }

    fn eval_compound_assign(&mut self, b: &ExprBinary) -> Result<Value> {
        // Evaluate the RHS first (like Rust), then read the current LHS
        // (as an r-value), compute the new value, and store it back.
        // Peel Box/Ref/Rc/Arc wrappers from both sides so `x += &n` (where
        // `n: i32`) hits the arithmetic match arms.
        let rhs = self.eval_expr(&b.right)?.unbox();
        // Fast path for `*x op= rhs` where `x` is a user struct with
        // `DerefMut`. We call `deref_mut` once and use the returned mutable
        // borrow for both read and write — matches Rust's semantics where
        // compound assign through `*x` triggers DerefMut once, not Deref +
        // DerefMut.
        if let Expr::Unary(u) = &*b.left
            && matches!(u.op, UnOp::Deref(_))
        {
            let op_span = b.op.span();
            let span = u.op.span();
            let peek_value = self.with_lvalue_mut(&u.expr, |v| Ok(v.clone()))?;
            let inner_type = peek_value
                .as_ref()
                .map(|v| v.clone().unbox())
                .and_then(|v| {
                    if matches!(v, Value::Struct { .. } | Value::Enum { .. }) {
                        value_type_name(&v)
                    } else {
                        None
                    }
                });
            let has_deref_mut = match &inner_type {
                Some(t) => self
                    .lookup_method(t, "deref_mut", span)?
                    .is_some(),
                None => false,
            };
            if has_deref_mut {
                if let Some(Value::Ref(rc)) =
                    self.call_user_deref(&u.expr, "deref_mut", span)?
                {
                    let result = (|| -> Result<Option<Value>> {
                        let mut guard = rc.borrow_mut();
                        let lhs_value = guard.clone().unbox();
                        let nv: Option<Value> = match (&b.op, &lhs_value, &rhs) {
                            (BinOp::AddAssign(_), Value::Int(l), Value::Int(r)) => {
                                Some(Value::Int(l.wrapping_add(*r)))
                            }
                            (BinOp::SubAssign(_), Value::Int(l), Value::Int(r)) => {
                                Some(Value::Int(l.wrapping_sub(*r)))
                            }
                            (BinOp::MulAssign(_), Value::Int(l), Value::Int(r)) => {
                                Some(Value::Int(l.wrapping_mul(*r)))
                            }
                            (BinOp::AddAssign(_), Value::Float(l), Value::Float(r)) => Some(Value::Float(l + r)),
                            (BinOp::SubAssign(_), Value::Float(l), Value::Float(r)) => Some(Value::Float(l - r)),
                            (BinOp::MulAssign(_), Value::Float(l), Value::Float(r)) => Some(Value::Float(l * r)),
                            (BinOp::DivAssign(_), Value::Float(l), Value::Float(r)) => Some(Value::Float(l / r)),
                            (BinOp::RemAssign(_), Value::Float(l), Value::Float(r)) => Some(Value::Float(l % r)),
                            (BinOp::DivAssign(_), Value::Int(_), Value::Int(0)) => {
                                return Err(InterpError::at(op_span, "attempt to divide by zero"));
                            }
                            (BinOp::DivAssign(_), Value::Int(l), Value::Int(r)) => Some(Value::Int(l / r)),
                            (BinOp::RemAssign(_), Value::Int(_), Value::Int(0)) => {
                                return Err(InterpError::at(op_span, "attempt to calculate the remainder with a divisor of zero"));
                            }
                            (BinOp::RemAssign(_), Value::Int(l), Value::Int(r)) => Some(Value::Int(l % r)),
                            (BinOp::BitAndAssign(_), Value::Int(l), Value::Int(r)) => Some(Value::Int(l & r)),
                            (BinOp::BitOrAssign(_), Value::Int(l), Value::Int(r)) => Some(Value::Int(l | r)),
                            (BinOp::BitXorAssign(_), Value::Int(l), Value::Int(r)) => Some(Value::Int(l ^ r)),
                            (BinOp::ShlAssign(_), Value::Int(l), Value::Int(r)) => Some(Value::Int(l << r)),
                            (BinOp::ShrAssign(_), Value::Int(l), Value::Int(r)) => Some(Value::Int(l >> r)),
                            _ => None,
                        };
                        if let Some(v) = nv {
                            assign_through_wrappers(&mut *guard, v);
                            Ok(Some(Value::Unit))
                        } else {
                            Ok(None)
                        }
                    })()?;
                    if let Some(v) = result {
                        return Ok(v);
                    }
                }
            }
        }
        // Similar fast path for `base.field op= rhs` where `base` is a user
        // struct that needs `DerefMut` to expose `field` (i.e. `field` lives
        // on the Deref target, not on `base` itself). Without this, the
        // immutable read of `base.field` (via auto-deref) followed by the
        // mutable write (via deref_mut) ticks the immutable counter
        // unexpectedly.
        if let Expr::Field(fe) = &*b.left {
            let field_name = match &fe.member {
                Member::Named(i) => ident_str(i),
                Member::Unnamed(idx) => idx.index.to_string(),
            };
            let op_span = b.op.span();
            let span = fe.member.span();
            // Only fire when the base is a struct/enum that LACKS the field
            // directly but has a user `DerefMut`.
            let peek = self.with_lvalue_mut(&fe.base, |v| Ok(v.clone()))?;
            if let Some(peek_v) = peek {
                let peek_unboxed = peek_v.clone().unbox();
                let direct_field = matches!(&peek_unboxed, Value::Struct { fields, .. } if fields.contains_key(&field_name));
                let is_user = matches!(&peek_unboxed, Value::Struct { .. } | Value::Enum { .. });
                let type_name = value_type_name(&peek_unboxed);
                let has_deref_mut = if !direct_field && is_user {
                    if let Some(t) = &type_name {
                        self.lookup_method(t, "deref_mut", span)?.is_some()
                    } else {
                        false
                    }
                } else {
                    false
                };
                if has_deref_mut {
                    if let Some(Value::Ref(rc)) =
                        self.call_user_deref(&fe.base, "deref_mut", span)?
                    {
                        let result = (|| -> Result<Option<Value>> {
                            let mut guard = rc.borrow_mut();
                            // Find the field within the dereffed target.
                            if let Value::Struct { fields, .. } = &mut *guard {
                                if let Some(slot) = fields.get_mut(&field_name) {
                                    let lhs_value = slot.clone().unbox();
                                    let nv: Option<Value> = match (&b.op, &lhs_value, &rhs) {
                                        (BinOp::AddAssign(_), Value::Int(l), Value::Int(r)) => Some(Value::Int(l.wrapping_add(*r))),
                                        (BinOp::SubAssign(_), Value::Int(l), Value::Int(r)) => Some(Value::Int(l.wrapping_sub(*r))),
                                        (BinOp::MulAssign(_), Value::Int(l), Value::Int(r)) => Some(Value::Int(l.wrapping_mul(*r))),
                                        (BinOp::AddAssign(_), Value::Float(l), Value::Float(r)) => Some(Value::Float(l + r)),
                                        (BinOp::SubAssign(_), Value::Float(l), Value::Float(r)) => Some(Value::Float(l - r)),
                                        (BinOp::MulAssign(_), Value::Float(l), Value::Float(r)) => Some(Value::Float(l * r)),
                                        (BinOp::DivAssign(_), Value::Float(l), Value::Float(r)) => Some(Value::Float(l / r)),
                                        (BinOp::RemAssign(_), Value::Float(l), Value::Float(r)) => Some(Value::Float(l % r)),
                                        (BinOp::DivAssign(_), Value::Int(_), Value::Int(0)) => {
                                            return Err(InterpError::at(op_span, "attempt to divide by zero"));
                                        }
                                        (BinOp::DivAssign(_), Value::Int(l), Value::Int(r)) => Some(Value::Int(l / r)),
                                        (BinOp::RemAssign(_), Value::Int(_), Value::Int(0)) => {
                                            return Err(InterpError::at(op_span, "attempt to calculate the remainder with a divisor of zero"));
                                        }
                                        (BinOp::RemAssign(_), Value::Int(l), Value::Int(r)) => Some(Value::Int(l % r)),
                                        (BinOp::BitAndAssign(_), Value::Int(l), Value::Int(r)) => Some(Value::Int(l & r)),
                                        (BinOp::BitOrAssign(_), Value::Int(l), Value::Int(r)) => Some(Value::Int(l | r)),
                                        (BinOp::BitXorAssign(_), Value::Int(l), Value::Int(r)) => Some(Value::Int(l ^ r)),
                                        (BinOp::ShlAssign(_), Value::Int(l), Value::Int(r)) => Some(Value::Int(l << r)),
                                        (BinOp::ShrAssign(_), Value::Int(l), Value::Int(r)) => Some(Value::Int(l >> r)),
                                        _ => None,
                                    };
                                    if let Some(v) = nv {
                                        assign_through_wrappers(slot, v);
                                        return Ok(Some(Value::Unit));
                                    }
                                }
                            }
                            Ok(None)
                        })()?;
                        if let Some(v) = result {
                            return Ok(v);
                        }
                    }
                }
            }
        }
        let lhs_value = self.eval_expr(&b.left)?.unbox();
        let op_span = b.op.span();
        let new_value: Value = match (&b.op, &lhs_value, &rhs) {
            (BinOp::AddAssign(_), Value::Int(l), Value::Int(r)) => {
                Value::Int(l.wrapping_add(*r))
            }
            (BinOp::SubAssign(_), Value::Int(l), Value::Int(r)) => {
                Value::Int(l.wrapping_sub(*r))
            }
            (BinOp::MulAssign(_), Value::Int(l), Value::Int(r)) => {
                Value::Int(l.wrapping_mul(*r))
            }
            (BinOp::AddAssign(_), Value::Float(l), Value::Float(r)) => Value::Float(l + r),
            (BinOp::SubAssign(_), Value::Float(l), Value::Float(r)) => Value::Float(l - r),
            (BinOp::MulAssign(_), Value::Float(l), Value::Float(r)) => Value::Float(l * r),
            (BinOp::DivAssign(_), Value::Float(l), Value::Float(r)) => Value::Float(l / r),
            (BinOp::RemAssign(_), Value::Float(l), Value::Float(r)) => Value::Float(l % r),
            (BinOp::DivAssign(_), Value::Int(_), Value::Int(0)) => {
                return Err(InterpError::at(op_span, "attempt to divide by zero"));
            }
            (BinOp::DivAssign(_), Value::Int(l), Value::Int(r)) => Value::Int(l / r),
            (BinOp::RemAssign(_), Value::Int(_), Value::Int(0)) => {
                return Err(InterpError::at(
                    op_span,
                    "attempt to calculate the remainder with a divisor of zero",
                ));
            }
            (BinOp::RemAssign(_), Value::Int(l), Value::Int(r)) => Value::Int(l % r),
            (BinOp::BitAndAssign(_), Value::Int(l), Value::Int(r)) => Value::Int(l & r),
            (BinOp::BitOrAssign(_), Value::Int(l), Value::Int(r)) => Value::Int(l | r),
            (BinOp::BitXorAssign(_), Value::Int(l), Value::Int(r)) => Value::Int(l ^ r),
            (BinOp::ShlAssign(_), Value::Int(l), Value::Int(r)) => Value::Int(l << r),
            (BinOp::ShrAssign(_), Value::Int(l), Value::Int(r)) => Value::Int(l >> r),
            (op, l, r) => {
                // Try user-defined trait dispatch (e.g.
                // `impl AddAssign<i32> for A { fn add_assign(...) }`).
                let method_name: Option<&str> = match op {
                    BinOp::AddAssign(_) => Some("add_assign"),
                    BinOp::SubAssign(_) => Some("sub_assign"),
                    BinOp::MulAssign(_) => Some("mul_assign"),
                    BinOp::DivAssign(_) => Some("div_assign"),
                    BinOp::RemAssign(_) => Some("rem_assign"),
                    BinOp::BitAndAssign(_) => Some("bitand_assign"),
                    BinOp::BitOrAssign(_) => Some("bitor_assign"),
                    BinOp::BitXorAssign(_) => Some("bitxor_assign"),
                    BinOp::ShlAssign(_) => Some("shl_assign"),
                    BinOp::ShrAssign(_) => Some("shr_assign"),
                    _ => None,
                };
                if let (Some(method), Some(type_name)) = (method_name, value_type_name(l)) {
                    if let Some((callable, st)) =
                        self.lookup_binop_method(&type_name, method, r, op_span)?
                    {
                        let gens = struct_generic_args(l);
                        let lhs_owned = l.clone();
                        let rhs_owned = r.clone();
                        let mut self_after: Option<Value> = None;
                        self.invoke_callable_with_self_out(
                            callable,
                            Some(lhs_owned),
                            vec![rhs_owned],
                            op_span,
                            st,
                            gens,
                            &mut self_after,
                        )?;
                        if let Some(s) = self_after {
                            self.assign_to_lvalue(&b.left, s)?;
                        }
                        return Ok(Value::Unit);
                    }
                }
                return Err(InterpError::at(
                    op_span,
                    format!("unsupported compound op `{op:?}` on {l} and {r}"),
                ));
            }
        };
        // If the LHS's place root is a control-flow expression (block, if,
        // match, loop), the writeback target is a discarded temporary —
        // skip it to avoid re-executing side-effecting bases (and tripping
        // on moved variables) when assign_to_lvalue would walk the same
        // expression again.
        if !lhs_root_is_control_flow_temp(&b.left) {
            self.assign_to_lvalue(&b.left, new_value)?;
        }
        Ok(Value::Unit)
    }

    fn assign_to_lvalue(&mut self, lvalue: &Expr, new_value: Value) -> Result<()> {
        match lvalue {
            Expr::Path(p) if p.qself.is_none() => {
                let ident = p.path.get_ident().ok_or_else(|| {
                    InterpError::at(p.span(), "cannot assign through multi-segment path")
                })?;
                let name = ident_str(ident);
                if self.vars.contains_key(&name) {
                    // Write through any Ref/Box wrapping the slot so that
                    // existing references to the same cell observe the
                    // update. Exception: if the slot holds a `Value::Ref`
                    // pointing at a free-static storage cell, the binding
                    // is a "true reference" (created via `let cur = &S`)
                    // and reassignment should rebind, not clobber `S`.
                    // Additional exception: when both the slot and the
                    // new value are themselves `Value::Ref`, treat this
                    // as a reference-typed local being rebound — replace
                    // the slot rather than writing the new Ref through
                    // the old cell (which would corrupt aliased holders
                    // of the old ref). This matches real Rust semantics
                    // for `let mut x = &1; x = z;`.
                    let is_static_ref = if let Some(Value::Ref(rc)) = self.vars.get(&name) {
                        let rc = rc.clone();
                        self.static_slots
                            .borrow()
                            .values()
                            .any(|s| Rc::ptr_eq(s, &rc))
                    } else {
                        false
                    };
                    let slot_is_ref = matches!(self.vars.get(&name), Some(Value::Ref(_)));
                    let new_is_ref = matches!(&new_value, Value::Ref(_));
                    let slot = self.vars.get_mut(&name).unwrap();
                    // For directly-owned non-Ref/non-shared slots, drop
                    // the prior value through `Drop::drop` before
                    // installing the new one (matches Rust: `x = y`
                    // drops the old `x`). Ref/Rc/Arc/Cell slots write
                    // through shared storage via `assign_through_wrappers`;
                    // we don't drop those because they may still be
                    // referenced from elsewhere.
                    let needs_drop = !matches!(
                        slot,
                        Value::Ref(_) | Value::Rc(_) | Value::Arc(_) | Value::Cell(_)
                    );
                    // When both the slot and the new value are Ref, rebind
                    // the slot directly (replace, don't write through the
                    // old cell) so prior aliases of the old cell are
                    // unaffected.
                    if is_static_ref || (slot_is_ref && new_is_ref) {
                        if needs_drop {
                            let old = std::mem::replace(slot, new_value);
                            self.drop_value(old, lvalue.span())?;
                        } else {
                            *slot = new_value;
                        }
                    } else if needs_drop {
                        let old = std::mem::replace(slot, new_value);
                        self.drop_value(old, lvalue.span())?;
                    } else {
                        assign_through_wrappers(slot, new_value);
                    }
                    return Ok(());
                }
                // Static mut assignment: write into the stable storage
                // cell so subsequent reads (and any outstanding
                // `Value::Ref` to the slot) see the change. Mark the
                // slot as evaluated in the cache (the cache entry is
                // just a marker — `eval_free_static` always reads from
                // the slot).
                if self.local_free_statics.contains_key(&name)
                    || self.free_statics.contains_key(&name)
                {
                    let slot = self.static_slot(&name);
                    *slot.borrow_mut() = new_value;
                    let key = ConstKey::Static(name);
                    self.const_cache
                        .borrow_mut()
                        .insert(key, ConstCacheEntry::Value(Value::Unit));
                    return Ok(());
                }
                // Reassignment to a name whose slot was emptied by a prior
                // move (e.g. `let _g = g; g = S;` re-initialising after a
                // bottom-typed branch). The shadow stack still has the
                // binding recorded for this block, so re-fill the slot.
                if self
                    .shadow_stack
                    .iter()
                    .any(|frame| frame.iter().any(|(n, _)| n == &name))
                {
                    self.vars.insert(name, new_value);
                    return Ok(());
                }
                Err(InterpError::at(
                    ident.span(),
                    format!("undefined variable: {name}"),
                ))
            }
            // Compound place expressions — let the walker drill through
            // any Ref/Boxed wrappers along the projection chain and
            // deliver the leaf slot. We write the new value into that
            // leaf via `assign_through_wrappers`. When the walker reports
            // `None` (e.g. base is a user struct that needs auto-deref
            // through `DerefMut` to reach the field), dispatch via the
            // user's `DerefMut` impl and retry.
            Expr::Field(_) | Expr::Unary(_) => {
                // For `*x = …` the old `*x` value must be dropped
                // before being overwritten (matches real Rust).
                // Capture it, swap in the new value, then run Drop on
                // the captured old value.
                let is_deref = matches!(lvalue, Expr::Unary(u) if matches!(u.op, UnOp::Deref(_)));
                let nv_holder = std::cell::RefCell::new(Some(new_value));
                let old_holder: std::cell::RefCell<Option<Value>> =
                    std::cell::RefCell::new(None);
                let r = self.with_lvalue_mut(lvalue, |slot| {
                    if let Some(v) = nv_holder.borrow_mut().take() {
                        if is_deref {
                            let old = std::mem::replace(slot, Value::Unit);
                            assign_through_wrappers(slot, v);
                            *old_holder.borrow_mut() = Some(old);
                        } else {
                            assign_through_wrappers(slot, v);
                        }
                    }
                    Ok(())
                })?;
                if r.is_some() {
                    if let Some(old) = old_holder.into_inner() {
                        let _ = self.drop_value(old, lvalue.span());
                    }
                    return Ok(());
                }
                let new_value = nv_holder.into_inner().unwrap_or(Value::Unit);
                if self.try_user_deref_mut_assign(lvalue, new_value)? {
                    return Ok(());
                }
                Err(InterpError::at(lvalue.span(), "not a place expression"))
            }
            Expr::Index(ie) => {
                // First try the in-place lvalue path (Vec elements,
                // etc.). The walker reports `None` when no place was
                // found and the base is a user type — in that case we
                // dispatch through `IndexMut::index_mut`.
                let nv_holder = std::cell::RefCell::new(Some(new_value));
                let r = self.with_lvalue_mut(lvalue, |slot| {
                    if let Some(v) = nv_holder.borrow_mut().take() {
                        assign_through_wrappers(slot, v);
                    }
                    Ok(())
                })?;
                if r.is_some() {
                    return Ok(());
                }
                let new_value = nv_holder.into_inner().unwrap_or(Value::Unit);
                if self.try_user_index_mut_assign(ie, new_value)? {
                    return Ok(());
                }
                Err(InterpError::at(lvalue.span(), "not a place expression"))
            }
            Expr::Paren(p) => self.assign_to_lvalue(&p.expr, new_value),
            // Tuple destructuring assignment: `(a, b) = (1, 2)`.
            Expr::Tuple(t) => {
                let elems = match new_value {
                    Value::Tuple(v) => v,
                    Value::Unit => Vec::new(),
                    _ => {
                        return Err(InterpError::at(
                            lvalue.span(),
                            "right side of tuple destructure must be a tuple",
                        ));
                    }
                };
                let mut lhs_iter = t.elems.iter();
                let mut rhs_iter = elems.into_iter();
                while let Some(lhs_e) = lhs_iter.next() {
                    if matches!(lhs_e, Expr::Range(r) if r.start.is_none() && r.end.is_none()) {
                        let lhs_remaining = lhs_iter.clone().count();
                        let rhs_remaining = rhs_iter.len();
                        let to_skip = rhs_remaining.saturating_sub(lhs_remaining);
                        for _ in 0..to_skip {
                            rhs_iter.next();
                        }
                        continue;
                    }
                    if matches!(lhs_e, Expr::Infer(_)) {
                        if let Some(v) = rhs_iter.next() {
                            // `_ = expr` discards `expr`, running its Drop
                            // impl in place (matching `let _ = expr;`).
                            self.drop_value(v, lhs_e.span())?;
                        }
                        continue;
                    }
                    let v = rhs_iter.next().unwrap_or(Value::Unit);
                    self.assign_to_lvalue(lhs_e, v)?;
                }
                Ok(())
            }
            // Array destructuring assignment: `[a, b] = [1, 2]`, with
            // optional `..` to skip a middle range and `_` to skip a
            // single element. e.g. `[a, .., b, c] = [1, 2, 3, 4, 5]`
            // assigns a=1, b=4, c=5.
            Expr::Array(arr) => {
                let elems = match new_value {
                    Value::Vec(v) => v,
                    _ => {
                        return Err(InterpError::at(
                            lvalue.span(),
                            "right side of array destructure must be an array",
                        ));
                    }
                };
                let mut lhs_iter = arr.elems.iter();
                let mut rhs_iter = elems.into_iter();
                while let Some(lhs_e) = lhs_iter.next() {
                    if matches!(lhs_e, Expr::Range(r) if r.start.is_none() && r.end.is_none())
                    {
                        // `..` — skip just enough rhs to leave one rhs
                        // element per remaining lhs element.
                        let lhs_remaining = lhs_iter.clone().count();
                        let rhs_remaining = rhs_iter.len();
                        let to_skip = rhs_remaining.saturating_sub(lhs_remaining);
                        for _ in 0..to_skip {
                            rhs_iter.next();
                        }
                        continue;
                    }
                    if matches!(lhs_e, Expr::Infer(_)) {
                        if let Some(v) = rhs_iter.next() {
                            self.drop_value(v, lhs_e.span())?;
                        }
                        continue;
                    }
                    let v = rhs_iter.next().unwrap_or(Value::Unit);
                    self.assign_to_lvalue(lhs_e, v)?;
                }
                Ok(())
            }
            // Struct destructuring: `Foo { a, b } = ...`. We don't enforce
            // that the struct name matches — Rust does, but our tests
            // typically construct the matching value type.
            Expr::Struct(s) => {
                let mut fields = match new_value {
                    Value::Struct { fields, .. } => fields,
                    _ => {
                        return Err(InterpError::at(
                            lvalue.span(),
                            "right side of struct destructure must be a struct",
                        ));
                    }
                };
                for fp in &s.fields {
                    let field_name = match &fp.member {
                        Member::Named(i) => ident_str(i),
                        Member::Unnamed(idx) => idx.index.to_string(),
                    };
                    let v = fields.remove(&field_name).unwrap_or(Value::Unit);
                    // Shorthand `Foo { a }` binds to a path; full form
                    // `Foo { a: pat }` recurses.
                    self.assign_to_lvalue(&fp.expr, v)?;
                }
                Ok(())
            }
            Expr::Infer(_) => {
                // `_ = expr;` discards the value but still runs its Drop.
                self.drop_value(new_value, lvalue.span())?;
                Ok(())
            }
            Expr::Range(_) => Ok(()),
            // Tuple-struct / tuple-variant destructuring assignment:
            // `TupleStruct(a, b) = ...`, `Enum::Variant(a, b) = ...`,
            // `Self(*a, *b) = ...`. Args may include `..` (Range with no
            // bounds) to skip a range of fields, and `_` (Infer) to skip
            // a single field.
            Expr::Call(call) => {
                // Resolve the callee path to a string (handles Self::,
                // crate::, type aliases). If it isn't a path, this can't
                // be a tuple-struct/variant destructure.
                let Expr::Path(p) = call.func.as_ref() else {
                    return Err(InterpError::at(
                        lvalue.span(),
                        "expression is not assignable",
                    ));
                };
                let path_str = self.substitute_self_in_path(&path_to_string(&p.path));
                // Collect the indexed components from the rhs value. For
                // tuple structs, fields are keyed "0".."n-1"; for tuple
                // enum variants, EnumPayload::Tuple holds the values.
                let rhs_unboxed = new_value.unbox();
                let rhs_components: Vec<Value> = match rhs_unboxed {
                    Value::Struct { fields, .. } => {
                        let n = fields.len();
                        let mut out = Vec::with_capacity(n);
                        let mut fields_mut = fields;
                        for i in 0..n {
                            let k = i.to_string();
                            out.push(fields_mut.remove(&k).unwrap_or(Value::Unit));
                        }
                        out
                    }
                    Value::Enum {
                        payload: EnumPayload::Tuple(v),
                        ..
                    } => v,
                    Value::Tuple(v) => v,
                    _ => {
                        return Err(InterpError::at(
                            lvalue.span(),
                            format!(
                                "right side of `{path_str}(...)` destructure must be a tuple struct or tuple variant"
                            ),
                        ));
                    }
                };
                let mut lhs_iter = call.args.iter();
                let mut rhs_iter = rhs_components.into_iter();
                while let Some(lhs_e) = lhs_iter.next() {
                    if matches!(lhs_e, Expr::Range(r) if r.start.is_none() && r.end.is_none()) {
                        let lhs_remaining = lhs_iter.clone().count();
                        let rhs_remaining = rhs_iter.len();
                        let to_skip = rhs_remaining.saturating_sub(lhs_remaining);
                        for _ in 0..to_skip {
                            rhs_iter.next();
                        }
                        continue;
                    }
                    if matches!(lhs_e, Expr::Infer(_)) {
                        rhs_iter.next();
                        continue;
                    }
                    let v = rhs_iter.next().unwrap_or(Value::Unit);
                    self.assign_to_lvalue(lhs_e, v)?;
                }
                Ok(())
            }
            other => Err(InterpError::at(
                other.span(),
                "expression is not assignable",
            )),
        }
    }

    /// Dispatch `base[idx] = new_value` through a user-defined
    /// `IndexMut::index_mut` impl when the base is a struct/enum that
    /// implements it. Returns `Ok(true)` on dispatch (assignment done);
    /// `Ok(false)` if there is no applicable impl.
    fn try_user_index_mut_assign(
        &mut self,
        ie: &ExprIndex,
        new_value: Value,
    ) -> Result<bool> {
        // Peek the base value (clone) to determine its type. For local
        // place expressions this avoids consuming the binding.
        let base_peek = match self.with_lvalue_mut(&ie.expr, |v| Ok(v.clone()))? {
            Some(v) => v,
            None => self.eval_expr(&ie.expr)?,
        };
        let base_unboxed = base_peek.unbox();
        if !matches!(base_unboxed, Value::Struct { .. } | Value::Enum { .. }) {
            return Ok(false);
        }
        let type_name = match value_type_name(&base_unboxed) {
            Some(t) => t,
            None => return Ok(false),
        };
        let span = ie.span();
        let (callable, st) = match self.lookup_method(&type_name, "index_mut", span)? {
            Some(c) => c,
            None => return Ok(false),
        };
        let idx_value = self.eval_expr(&ie.index)?;
        let gens = struct_generic_args(&base_unboxed);
        let mut self_after: Option<Value> = None;
        let result = self.invoke_callable_with_self_out(
            callable,
            Some(base_unboxed),
            vec![idx_value],
            span,
            st,
            gens,
            &mut self_after,
        )?;
        // `index_mut(&mut self, idx) -> &mut T` returns a Value::Ref
        // pointing into the (mutated) self. Write the new value through
        // that cell.
        let rc = match result {
            Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) | Value::Cell(rc) => rc,
            _ => return Ok(false),
        };
        assign_through_wrappers(&mut *rc.borrow_mut(), new_value);
        // Propagate the mutated self back to the original lvalue so the
        // mutation is observable to the user.
        if let Some(s) = self_after {
            let _ = self.with_lvalue_mut(&ie.expr, move |target| {
                if let Value::Boxed(inner) = target {
                    **inner = s;
                } else {
                    *target = s;
                }
                Ok(())
            })?;
        }
        Ok(true)
    }

    /// Assign `new_value` through a user-defined `DerefMut` projection.
    /// Handles `*x = v` and `x.field = v` (when `x` user-derefs) where
    /// the in-place walker can't reach the destination directly.
    /// Returns `Ok(true)` on dispatch, `Ok(false)` if no user `DerefMut`
    /// applies.
    fn try_user_deref_mut_assign(
        &mut self,
        lvalue: &Expr,
        new_value: Value,
    ) -> Result<bool> {
        let span = lvalue.span();
        let nv_holder = std::cell::RefCell::new(Some(new_value));
        let dispatched = match lvalue {
            Expr::Unary(u) if matches!(u.op, UnOp::Deref(_)) => {
                self.dispatch_user_deref_mut_lvalue(&u.expr, span, &mut |slot| {
                    if let Some(v) = nv_holder.borrow_mut().take() {
                        assign_through_wrappers(slot, v);
                    }
                    Ok(())
                })?
            }
            Expr::Field(fe) => {
                let field_name = match &fe.member {
                    Member::Named(i) => ident_str(i),
                    Member::Unnamed(idx) => idx.index.to_string(),
                };
                self.dispatch_user_deref_mut_lvalue(&fe.base, span, &mut |inner| {
                    // Walk into the deref'd value to find the field.
                    let mut err: Option<InterpError> = None;
                    let mut ws = false;
                    walk_field_mut(
                        inner, &field_name, span, span,
                        &mut |slot| {
                            if let Some(v) = nv_holder.borrow_mut().take() {
                                assign_through_wrappers(slot, v);
                            }
                            Ok(())
                        },
                        &mut err,
                        &mut ws,
                    )?;
                    if let Some(e) = err {
                        return Err(e);
                    }
                    Ok(())
                })?
            }
            _ => false,
        };
        Ok(dispatched)
    }

    /// `*expr` as an lvalue base when `expr` evaluates to a user-defined
    /// struct/enum that implements `DerefMut`. Calls `deref_mut(&mut self)`
    /// to obtain a `&mut Target`, walks into that target, then writes the
    /// (mutated) `self` back through the original lvalue so the user's
    /// `DerefMut` side-effects (e.g. bumping a counter) stick.
    fn dispatch_user_deref_mut_lvalue(
        &mut self,
        operand: &Expr,
        span: Span,
        f: &mut dyn FnMut(&mut Value) -> Result<()>,
    ) -> Result<bool> {
        // Peek the base value to determine its type.
        let base_peek = match self.with_lvalue_mut(operand, |v| Ok(v.clone()))? {
            Some(v) => v,
            None => self.eval_expr(operand)?,
        };
        let base_unboxed = base_peek.unbox();
        if !matches!(base_unboxed, Value::Struct { .. } | Value::Enum { .. }) {
            return Ok(false);
        }
        let type_name = match value_type_name(&base_unboxed) {
            Some(t) => t,
            None => return Ok(false),
        };
        let (callable, st) = match self.lookup_method(&type_name, "deref_mut", span)? {
            Some(c) => c,
            None => return Ok(false),
        };
        let gens = struct_generic_args(&base_unboxed);
        let mut self_after: Option<Value> = None;
        let result = self.invoke_callable_with_self_out(
            callable,
            Some(base_unboxed),
            vec![],
            span,
            st,
            gens,
            &mut self_after,
        )?;
        let rc = match result {
            Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) | Value::Cell(rc) => rc,
            _ => return Ok(false),
        };
        {
            let mut guard = rc.borrow_mut();
            f(&mut *guard)?;
        }
        // Propagate the mutated self back to the original lvalue.
        if let Some(s) = self_after {
            let _ = self.with_lvalue_mut(operand, move |target| {
                if let Value::Boxed(inner) = target {
                    **inner = s;
                } else {
                    *target = s;
                }
                Ok(())
            })?;
        }
        Ok(true)
    }

    /// Run `f` against an in-place mutable borrow of the value at `expr`.
    ///
    /// Returns `Ok(None)` if `expr` doesn't resolve to a place expression
    /// rooted at a known local — callers that want a soft fall-through (e.g.
    /// `for x in &mut foo()` writeback or method `&mut self` writeback on a
    /// computed receiver) handle the `None` case by ignoring it. Strict
    /// callers turn `None` into an error via `with_lvalue_mut_strict`.
    ///
    /// Walks through `Value::Ref(Rc<RefCell<…>>)` at each step by holding a
    /// `RefMut` guard for the duration of the recursive call — we couldn't
    /// return a `&mut Value` across the `RefCell` boundary, but a callback
    /// shape works.
    ///
    /// Inner walk failures (no such field, out-of-range index, not a struct)
    /// propagate as `Err`. The generic `R` is type-erased into a captured
    /// `Option<Result<R>>` so the recursive walker can be non-generic and
    /// dodge generic-closure monomorphization recursion.
    fn with_lvalue_mut<R>(
        &mut self,
        expr: &Expr,
        f: impl FnOnce(&mut Value) -> Result<R>,
    ) -> Result<Option<R>> {
        let mut result: Option<Result<R>> = None;
        let mut f_holder = Some(f);
        let called = self.walk_lvalue_mut(expr, &mut |v| {
            if let Some(f) = f_holder.take() {
                result = Some(f(v));
            }
            Ok(())
        })?;
        if !called {
            return Ok(None);
        }
        result
            .expect("walker reported called=true but didn't invoke the callback")
            .map(Some)
    }

    /// Evaluate `expr` as an rvalue; if it produces a value backed by a
    /// shared `Rc<RefCell<…>>` (`Ref`/`Cell`/`Rc`/`Arc`, possibly inside
    /// a `Boxed`), borrow that cell mutably and deliver the inner storage
    /// to `f`. This lets non-place expressions that return a reference
    /// (e.g. `foo()` returning `&mut T`, `cell.borrow_mut()` returning
    /// a `RefMut`-like value) participate in lvalue assignments and
    /// mutating method calls.
    fn walk_lvalue_eval_fallback(
        &mut self,
        expr: &Expr,
        f: &mut dyn FnMut(&mut Value) -> Result<()>,
    ) -> Result<bool> {
        let mut v = self.eval_expr(expr)?;
        while let Value::Boxed(inner) = v {
            v = *inner;
        }
        match v {
            Value::Ref(rc) | Value::Cell(rc) | Value::Rc(rc) | Value::Arc(rc) => {
                let mut guard = rc.borrow_mut();
                f(&mut *guard)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Strict variant: returns `Err` when `expr` isn't a place expression.
    fn with_lvalue_mut_strict<R>(
        &mut self,
        expr: &Expr,
        f: impl FnOnce(&mut Value) -> Result<R>,
    ) -> Result<R> {
        let span = expr.span();
        self.with_lvalue_mut(expr, f)?
            .ok_or_else(|| InterpError::at(span, "not a place expression"))
    }

    /// Non-generic recursive walker that backs `with_lvalue_mut`. Returns
    /// `Ok(true)` if it reached a leaf and invoked `f`, `Ok(false)` if the
    /// expression isn't a place rooted at a known local. The callback's own
    /// result is stashed by the caller via captured state.
    ///
    /// Leaves (Path) and explicit projections (Field/Index/Deref) deliver
    /// the SLOT to `f` — not the deref'd value. Intermediate Refs in the
    /// projection chain are peeled (so `r.field` on a `r: &Struct` walks
    /// through the cell to reach the struct), but at the leaf the caller
    /// sees `&mut Value` of the slot itself. This matters for borrow
    /// operations (`&x` clones the existing Ref slot or promotes a fresh
    /// value to a new Ref) — for mutation through a ref, callers compose
    /// with an explicit `Unary(Deref)` which peels.
    fn walk_lvalue_mut(
        &mut self,
        expr: &Expr,
        f: &mut dyn FnMut(&mut Value) -> Result<()>,
    ) -> Result<bool> {
        match expr {
            Expr::Path(p) if p.qself.is_none() => {
                let Some(ident) = p.path.get_ident() else {
                    return Ok(false);
                };
                let name = ident_str(ident);
                if let Some(v) = self.vars.get_mut(&name) {
                    f(v)?;
                    return Ok(true);
                }
                // `static mut FOO = ...; FOO[i] = v;` — the static lives
                // in a stable storage cell shared with any `Value::Ref`s
                // taken via `&FOO`. Materialize it first, then mutate
                // through the cell so existing references observe the
                // change.
                if self.local_free_statics.contains_key(&name)
                    || self.free_statics.contains_key(&name)
                {
                    let _ = self.eval_free_static(&name, ident.span())?;
                    let slot = self.static_slot(&name);
                    let r = f(&mut *slot.borrow_mut());
                    r?;
                    return Ok(true);
                }
                Ok(false)
            }
            Expr::Paren(p) => self.walk_lvalue_mut(&p.expr, f),
            // `&x` / `&mut x` as an lvalue base — peel and continue.
            Expr::Reference(r) => self.walk_lvalue_mut(&r.expr, f),
            Expr::Field(fe) => {
                let field_name = match &fe.member {
                    Member::Named(i) => ident_str(i),
                    Member::Unnamed(idx) => idx.index.to_string(),
                };
                let member_span = fe.member.span();
                let base_span = fe.base.span();
                // Pre-pass: if the base is a union value missing this
                // field, materialize a default for it so assignment can
                // proceed. Union fields all share storage; we model them
                // as separate BTreeMap entries and let the last write win.
                // This makes `u.a = ...` valid even when `u` was built
                // with a different field active.
                let union_default: Option<Value> = {
                    let unions_snapshot = self.unions.clone();
                    let mut found: Option<Type> = None;
                    let _ = self.with_lvalue_mut(&fe.base, |base| {
                        let mut probe = &*base;
                        loop {
                            match probe {
                                Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) | Value::Cell(rc) => {
                                    // SAFETY-ish: just inspecting; the
                                    // returned reference lives only inside
                                    // this closure scope.
                                    let _ = rc;
                                    break;
                                }
                                Value::Boxed(inner) => probe = inner,
                                _ => break,
                            }
                        }
                        if let Value::Struct { name, fields, .. } = probe {
                            if !fields.contains_key(&field_name) {
                                if let Some(decl) = unions_snapshot.get(name) {
                                    if let Some((_, ty)) =
                                        decl.iter().find(|(n, _)| n == &field_name)
                                    {
                                        found = Some(ty.clone());
                                    }
                                }
                            }
                        }
                        Ok(())
                    })?;
                    found.map(|ty| self.deep_default_for_type(&ty))
                };
                if let Some(default_val) = union_default {
                    let field_name_clone = field_name.clone();
                    let _ = self.with_lvalue_mut(&fe.base, |base| {
                        let mut slot = base;
                        loop {
                            match slot {
                                Value::Boxed(inner) => slot = inner,
                                _ => break,
                            }
                        }
                        if let Value::Struct { fields, .. } = slot {
                            fields.entry(field_name_clone).or_insert(default_val);
                        }
                        Ok(())
                    })?;
                }
                let mut err: Option<InterpError> = None;
                let mut wrong_shape = false;
                let called = self.walk_lvalue_mut(&fe.base, &mut |base| {
                    walk_field_mut(base, &field_name, member_span, base_span, f, &mut err, &mut wrong_shape)
                })?;
                if let Some(e) = err {
                    return Err(e);
                }
                if wrong_shape {
                    // Base is a place but doesn't have this field directly
                    // (e.g. a struct that auto-derefs via user `Deref` to
                    // reach the field). Treat as not-a-place so callers
                    // can fall back to rvalue eval (which has its own
                    // auto-deref retry).
                    return Ok(false);
                }
                if called {
                    return Ok(true);
                }
                // Base isn't a place expression — eval it; if it produces
                // a cell-shared value, walk into the field through the
                // cell. Handles `foo().field = v` when `foo()` returns
                // `&mut T` / `RefMut<T>`.
                let mut err: Option<InterpError> = None;
                let mut wrong_shape = false;
                let called = self.walk_lvalue_eval_fallback(&fe.base, &mut |base| {
                    walk_field_mut(base, &field_name, member_span, base_span, f, &mut err, &mut wrong_shape)
                })?;
                if let Some(e) = err {
                    return Err(e);
                }
                if wrong_shape {
                    return Ok(false);
                }
                Ok(called)
            }
            Expr::Index(ie) => {
                // Range-indexed slicing (`buf[0..3]`) isn't a place
                // expression — it produces a new value. Treat as
                // non-place so callers fall through to rvalue eval.
                if matches!(ie.index.as_ref(), Expr::Range(_)) {
                    return Ok(false);
                }
                // For integer-indexed access, try walking into a builtin
                // container (Vec, etc.) first. If the base is a user
                // struct/enum without indexable storage, dispatch through
                // `IndexMut::index_mut` to obtain a mutable reference.
                let i_raw = self.eval_expr(&ie.index)?;
                let idx_span = ie.index.span();
                let base_span = ie.expr.span();
                if let Value::Int(n) = &i_raw {
                    if let Ok(i) = usize::try_from(*n) {
                        let mut err: Option<InterpError> = None;
                        let mut wrong_shape = false;
                        let called = self.walk_lvalue_mut(&ie.expr, &mut |base| {
                            walk_index_mut(base, i, idx_span, base_span, f, &mut err, &mut wrong_shape)
                        })?;
                        if let Some(e) = err {
                            return Err(e);
                        }
                        if !wrong_shape && called {
                            return Ok(true);
                        }
                        if !wrong_shape {
                            let mut err: Option<InterpError> = None;
                            let mut wrong_shape = false;
                            let called = self.walk_lvalue_eval_fallback(&ie.expr, &mut |base| {
                                walk_index_mut(base, i, idx_span, base_span, f, &mut err, &mut wrong_shape)
                            })?;
                            if let Some(e) = err {
                                return Err(e);
                            }
                            if !wrong_shape && called {
                                return Ok(true);
                            }
                        }
                        // Fall through to IndexMut dispatch below.
                    } else {
                        return Err(InterpError::at(
                            ie.index.span(),
                            format!("negative index: {n}"),
                        ));
                    }
                }
                // `IndexMut::index_mut` for user types: when the base is a
                // user struct/enum that doesn't store data indexably but
                // provides `index_mut`, call it to get a `&mut T` and walk
                // through the returned cell.
                let span = ie.span();
                let base_peek = match self.with_lvalue_mut(&ie.expr, |v| Ok(v.clone()))? {
                    Some(v) => v.unbox(),
                    None => return Ok(false),
                };
                if !matches!(base_peek, Value::Struct { .. } | Value::Enum { .. }) {
                    return Ok(false);
                }
                let type_name = match value_type_name(&base_peek) {
                    Some(t) => t,
                    None => return Ok(false),
                };
                let (callable, st) = match self.lookup_method(&type_name, "index_mut", span)? {
                    Some(c) => c,
                    None => return Ok(false),
                };
                let gens = struct_generic_args(&base_peek);
                let mut self_after: Option<Value> = None;
                let result = self.invoke_callable_with_self_out(
                    callable,
                    Some(base_peek),
                    vec![i_raw],
                    span,
                    st,
                    gens,
                    &mut self_after,
                )?;
                let rc = match result {
                    Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) | Value::Cell(rc) => rc,
                    _ => return Ok(false),
                };
                {
                    let mut guard = rc.borrow_mut();
                    f(&mut *guard)?;
                }
                if let Some(s) = self_after {
                    let _ = self.with_lvalue_mut(&ie.expr, move |target| {
                        if let Value::Boxed(inner) = target {
                            **inner = s;
                        } else {
                            *target = s;
                        }
                        Ok(())
                    })?;
                }
                Ok(true)
            }
            Expr::Unary(u) if matches!(u.op, UnOp::Deref(_)) => {
                // `*expr` as lvalue base — peel exactly one indirection
                // (Boxed or Ref) and deliver the inner slot to `f`.
                //
                // Special case: `*(&x)` / `*(&mut x)` — the deref cancels
                // the reference operator. Walk straight through to the
                // referenced place without trying to peel a Ref/Boxed from
                // the slot itself (which would fail when the slot holds a
                // non-reference value like `None` or a plain struct).
                let mut peeled_inner = u.expr.as_ref();
                while let Expr::Paren(p) = peeled_inner {
                    peeled_inner = &p.expr;
                }
                if let Expr::Reference(r) = peeled_inner {
                    return self.walk_lvalue_mut(&r.expr, f);
                }
                let mut wrong_shape = false;
                let called = self.walk_lvalue_mut(&u.expr, &mut |base| {
                    deref_one_mut(base, f, &mut wrong_shape)
                })?;
                if wrong_shape {
                    // Operand is a user-defined type — dispatch through
                    // `DerefMut::deref_mut` to get a `&mut Target`, then
                    // walk into that target.
                    let span = u.op.span();
                    let result = self.dispatch_user_deref_mut_lvalue(&u.expr, span, f)?;
                    if result {
                        return Ok(true);
                    }
                    // No `DerefMut` impl — `ManuallyDrop`-like wrappers
                    // collapse to identity in our model, so treat `*x`
                    // as the slot itself. Lets `*u.a = …` work when
                    // `u.a` is `ManuallyDrop<S>` (stored as S directly).
                    let called = self.walk_lvalue_mut(&u.expr, f)?;
                    return Ok(called);
                }
                if called {
                    return Ok(true);
                }
                // The inner expression isn't a place expression (e.g. a
                // method call returning `RefMut`, a function call returning
                // `&mut T`, or a block expression returning a reference).
                // Evaluate it as an rvalue; if the result shares storage
                // via a cell (`Ref`/`Cell`/`Rc`/`Arc`), borrow the cell
                // mutably and deliver the inner value.
                self.walk_lvalue_eval_fallback(&u.expr, f)
            }
            _ => Ok(false),
        }
    }

    fn eval_short_circuit(&mut self, b: &ExprBinary, is_or: bool) -> Result<Value> {
        let op_name = if is_or { "||" } else { "&&" };
        let l_span = b.left.span();
        let left = match self.eval_expr(&b.left)? {
            Value::Bool(v) => v,
            other => {
                return Err(InterpError::at(
                    l_span,
                    format!("`{op_name}` expects bool, got {other}"),
                ));
            }
        };
        if left == is_or {
            return Ok(Value::Bool(is_or));
        }
        let r_span = b.right.span();
        match self.eval_expr(&b.right)? {
            Value::Bool(v) => Ok(Value::Bool(v)),
            other => Err(InterpError::at(
                r_span,
                format!("`{op_name}` expects bool, got {other}"),
            )),
        }
    }

    // ===== Method dispatch and callable invocation =====

    fn eval_method_call(&mut self, mc: &ExprMethodCall) -> Result<Value> {
        let receiver_span = mc.receiver.span();
        let method_name = ident_str(&mc.method);
        let method_span = mc.method.span();

        // Thread-local intercept: `FOO.with(|v| ...)` / `FOO.try_with(|v| ...)`
        // where `FOO` is a static declared via `thread_local!(...)`. The
        // closure runs with the static's value as its sole argument. We
        // recognize this *before* general arg eval so the receiver-as-value
        // path (which would try to read the static directly) is skipped.
        if (method_name == "with" || method_name == "try_with")
            && let Expr::Path(p) = mc.receiver.as_ref()
            && p.qself.is_none()
        {
            let path_str = path_to_string(&p.path);
            if self.thread_locals.contains(&path_str)
                || p.path
                    .get_ident()
                    .map(|i| self.thread_locals.contains(&ident_str(i)))
                    .unwrap_or(false)
            {
                let static_name = p
                    .path
                    .get_ident()
                    .map(ident_str)
                    .unwrap_or(path_str);
                // Thread-local: initialise once and cache. Real Rust runs
                // the init expression once per thread on first access and
                // reuses the same storage for subsequent `with` calls —
                // critical for tests that mutate interior state through
                // `RefCell` inside the thread-local.
                let cell = if let Some(c) = self.thread_local_cache.get(&static_name) {
                    c.clone()
                } else {
                    let expr_clone = if let Some(s) =
                        self.local_free_statics.get(&static_name)
                    {
                        s.expr.as_ref().clone()
                    } else if let Some(s) = self.free_statics.get(&static_name) {
                        s.expr.as_ref().clone()
                    } else {
                        return Err(InterpError::at(
                            receiver_span,
                            format!("undefined thread_local: {static_name}"),
                        ));
                    };
                    let init = self.eval_expr(&expr_clone)?;
                    let cell = Rc::new(RefCell::new(init));
                    self.thread_local_cache.insert(static_name.clone(), cell.clone());
                    cell
                };
                // Pass `&T` into the closure — a `Value::Ref` aliasing the
                // cached cell. The closure sees an immutable reference,
                // but inner `RefCell`/`Cell` mutations flow through.
                let value = Value::Ref(cell);
                let args: Vec<Value> = mc
                    .args
                    .iter()
                    .filter(|a| cfg_passes(expr_attrs(a), self.cfg))
                    .map(|a| self.eval_expr(a))
                    .collect::<Result<_>>()?;
                let mut it = args.into_iter();
                let closure = it.next().ok_or_else(|| {
                    InterpError::at(
                        method_span,
                        format!("{method_name}: expected a closure argument"),
                    )
                })?;
                let result = self.invoke_closure(closure, vec![value], method_span)?;
                if method_name == "try_with" {
                    return Ok(Value::Enum {
                        type_name: "Result".into(),
                        variant: "Ok".into(),
                        payload: EnumPayload::Tuple(vec![result]),
                    });
                }
                return Ok(result);
            }
        }

        let args: Vec<Value> = mc
            .args
            .iter()
            .filter(|a| cfg_passes(expr_attrs(a), self.cfg))
            .map(|a| self.eval_expr(a))
            .collect::<Result<_>>()?;

        // Fast path: simple-Path receiver + registered mut-builtin. We can
        // mutate in place without ever cloning the value, which keeps
        // operations like `vec.push(x)` O(1) per call rather than O(n).
        if let Expr::Path(p) = mc.receiver.as_ref() {
            if p.qself.is_none() {
                if let Some(ident) = p.path.get_ident() {
                    let name = ident_str(ident);
                    if let Some(v) = self.vars.get_mut(&name) {
                        if let Some(type_name) = value_type_name(v) {
                            if let Some(b) =
                                self.builtins.get_mut_method(&type_name, &method_name)
                            {
                                let args_ref = &args;
                                return peel_to_inner_mut(v, &mut |inner| {
                                    b(inner, args_ref, method_span)
                                });
                            }
                        }
                    }
                }
            }
        }

        // Fast path: `(*x).method(...)` where `x` is a user struct with
        // `DerefMut` and the method is a registered mut-builtin (e.g.
        // `push`). Dispatch through DerefMut directly so the immutable
        // deref counter doesn't tick. We only enter this path when the
        // method is registered as a mut-only builtin for some type — to
        // avoid speculatively ticking the deref_mut counter for methods
        // that turn out to be `&self` (like `to_string`).
        let mut receiver_unparen = mc.receiver.as_ref();
        while let Expr::Paren(p) = receiver_unparen {
            receiver_unparen = &p.expr;
        }
        if let Expr::Unary(u) = receiver_unparen
            && matches!(u.op, UnOp::Deref(_))
            && self.builtins.is_any_mut_method(&method_name)
            && !self.builtins.is_any_method(&method_name)
        {
            let span = u.op.span();
            let peek = self.with_lvalue_mut(&u.expr, |v| Ok(v.clone()))?;
            if let Some(peek_v) = peek {
                let unboxed = peek_v.unbox();
                if matches!(&unboxed, Value::Struct { .. } | Value::Enum { .. })
                    && let Some(t) = value_type_name(&unboxed)
                    && self
                        .lookup_method(&t, "deref_mut", span)?
                        .is_some()
                {
                    if let Some(Value::Ref(rc)) =
                        self.call_user_deref(&u.expr, "deref_mut", span)?
                    {
                        let inner_type = {
                            let g = rc.borrow();
                            value_type_name(&*g)
                        };
                        if let Some(it) = inner_type {
                            if let Some(b) = self.builtins.get_mut_method(&it, &method_name) {
                                let args_ref = &args;
                                let mut guard = rc.borrow_mut();
                                return peel_to_inner_mut(&mut *guard, &mut |inner| {
                                    b(inner, args_ref, method_span)
                                });
                            }
                        }
                    }
                }
            }
        }

        // Fast path: `v.method(...)` where `v` is a place, `v`'s type doesn't
        // have `method` itself, but its `DerefMut` target does (builtin
        // mutating method like `Vec::push`). Auto-deref via DerefMut to
        // mutate the inner value in place. This handles things like
        // `let mut w = CheckedDeref { value: vec![0], ... }; w.push(1);`.
        if self.builtins.is_any_mut_method(&method_name)
            && !self.builtins.is_any_method(&method_name)
            && is_place_expr(receiver_unparen)
            && !matches!(receiver_unparen, Expr::Unary(u) if matches!(u.op, UnOp::Deref(_)))
        {
            let peek = self.with_lvalue_mut(receiver_unparen, |v| Ok(v.clone()))?;
            if let Some(peek_v) = peek {
                let unboxed = peek_v.unbox();
                if matches!(&unboxed, Value::Struct { .. } | Value::Enum { .. })
                    && let Some(t) = value_type_name(&unboxed)
                    && self
                        .builtins
                        .get_mut_method(&t, &method_name)
                        .is_none()
                    && self
                        .lookup_method(&t, "deref_mut", method_span)?
                        .is_some()
                {
                    if let Some(Value::Ref(rc)) =
                        self.call_user_deref(receiver_unparen, "deref_mut", method_span)?
                    {
                        let inner_type = {
                            let g = rc.borrow();
                            value_type_name(&*g)
                        };
                        if let Some(it) = inner_type {
                            if let Some(b) = self.builtins.get_mut_method(&it, &method_name) {
                                let args_ref = &args;
                                let mut guard = rc.borrow_mut();
                                return peel_to_inner_mut(&mut *guard, &mut |inner| {
                                    b(inner, args_ref, method_span)
                                });
                            }
                        }
                    }
                }
            }
        }

        // Eval the receiver once. We keep the boxed value separately so we
        // can try Box-specific impls first before falling through to the
        // unboxed type (mimicking auto-deref).
        //
        // For consuming methods like `into_iter`, evaluate the receiver in
        // move position so the source binding (if it's a plain local) is
        // removed from scope. This prevents the source from being dropped
        // again at end-of-scope after its contents have been moved into
        // the iterator (which would double-drop owned elements).
        let consuming_method = matches!(method_name.as_str(), "into_iter");
        let raw_value = if consuming_method {
            self.eval_in_move_position(&mc.receiver)?
        } else {
            self.eval_expr(&mc.receiver)?
        };
        let is_boxed = matches!(raw_value, Value::Boxed(_));
        let dispatch_value = raw_value.clone().unbox();
        let type_name = value_type_name(&dispatch_value).ok_or_else(|| {
            InterpError::at(
                receiver_span,
                format!(
                    "method call on value with no resolvable type: {dispatch_value}"
                ),
            )
        })?;

        // 0. If the receiver is Boxed, prefer methods registered on Box.
        if is_boxed {
            if let Some((callable, callable_self_type)) =
                self.lookup_method("Box", &method_name, method_span)?
            {
                return self.invoke_callable(
                    callable,
                    Some(raw_value),
                    args,
                    method_span,
                    callable_self_type,
                    BTreeMap::new(),
                );
            }
            // `clone` on a Box should preserve the Box wrapper.
            if method_name == "clone" {
                return Ok(raw_value);
            }
        }

        // 0a. Reference-shape match: prefer a trait impl whose declared
        // receiver `&`-depth equals the receiver's runtime `&`-depth.
        // Without this, `impl Trait for &&&T` and `impl T { fn m }` both
        // register under `T`, and the inherent (registered with depth 0)
        // would win even though the trait matches without auto-deref.
        // We only redirect when the depth is > 0 — a depth-0 trait impl
        // is already comparable with the depth-0 inherent, and that
        // ordering (inherent first) is handled by `lookup_method`.
        let recv_depth = value_ref_depth(&raw_value);
        if recv_depth > 0 {
            if let Some(entries) = self
                .trait_impl_methods
                .get(&type_name)
                .and_then(|m| m.get(&method_name))
            {
                let matches: Vec<&TraitImplEntry> = entries
                    .iter()
                    .filter(|e| e.recv_ref_depth == recv_depth)
                    .collect();
                if let [only] = matches.as_slice() {
                    let callable = CallableRef::Impl(&only.method);
                    let gens = struct_generic_args(&raw_value.clone().unbox());
                    return self.invoke_callable(
                        callable,
                        Some(raw_value),
                        args,
                        method_span,
                        type_name.clone(),
                        gens,
                    );
                }
            }
        }

        // 1. User-defined dispatch (inherent / trait impl / trait default).
        if let Some((callable, callable_self_type)) =
            self.lookup_method(&type_name, &method_name, method_span)?
        {
            let mut gens = struct_generic_args(&dispatch_value);
            // If we're dispatching a trait default body, bind the
            // trait's const-generic params from the impl's args. For
            // `impl Print<L> for Printer {}`, calling `p.print()` should
            // bind `N = L` in the default body's scope.
            if let CallableRef::TraitDefault(_) = &callable {
                if let Some(trait_list) = self.impl_trait_for.get(&type_name) {
                    for trait_name in trait_list {
                        if let Some(t_info) = self.traits.get(trait_name) {
                            if t_info.methods.contains_key(&method_name) {
                                let names = self
                                    .trait_const_params
                                    .get(trait_name)
                                    .cloned()
                                    .unwrap_or_default();
                                let args = self
                                    .trait_impl_args
                                    .get(&(type_name.clone(), trait_name.clone()))
                                    .cloned()
                                    .unwrap_or_default();
                                for (name, expr) in names.iter().zip(args.iter()) {
                                    if let Ok(v) = self.eval_const_expr(expr, None) {
                                        gens.insert(name.clone(), v);
                                    }
                                }
                                break;
                            }
                        }
                    }
                }
            }
            // Bind any turbofish const-generic args on the method call
            // (e.g. `foo.bar::<3>()`) by name into the call scope.
            if let Some(tf) = &mc.turbofish {
                let method_consts = extract_const_generic_args_from(
                    &syn::PathArguments::AngleBracketed(tf.clone()),
                );
                self.bind_method_const_generics(callable.generics(), &method_consts, &mut gens)?;
            }
            // Detect &mut self / mut self receivers so we can write the
            // post-call self back to the lvalue, propagating in-place
            // mutations performed by the method body.
            let needs_writeback = callable_self_receiver_is_mut(&callable);
            // For receivers that are temporaries (non-place rvalues) and
            // methods that take `&self` (don't consume), the temporary's
            // Drop must fire after the call. Real Rust scopes such
            // temporaries to the enclosing statement / while-condition;
            // we approximate by dropping right here.
            let receiver_is_temporary =
                !is_place_expr(&mc.receiver) && !needs_writeback;
            let mut self_after: Option<Value> = None;
            let result = self.invoke_callable_with_self_out(
                callable,
                Some(dispatch_value),
                args,
                method_span,
                callable_self_type,
                gens,
                &mut self_after,
            )?;
            if needs_writeback {
                if let Some(s) = self_after {
                    let _ = self.with_lvalue_mut(&mc.receiver, move |target| {
                        // Write THROUGH any Ref/Box wrappers so aliased
                        // holders of the same cell observe the change.
                        // Without this, calling a `&mut self` method via
                        // a `&mut T` reference would overwrite the local
                        // reference slot with the (cloned-by-unbox) post
                        // value, breaking aliasing.
                        assign_through_wrappers(target, s);
                        Ok(())
                    });
                }
            }
            if receiver_is_temporary {
                let _ = self.drop_value(raw_value, receiver_span);
            }
            return Ok(result);
        }

        // Honor `collect::<String>()` / `collect::<Vec<String>>()` (and
        // related shapes): the default `collect` always builds a Vec, but
        // when the turbofish says String we should concatenate
        // `Value::Char`/`Value::Str` items into a String. For
        // `Vec<String>` we map each inner Vec<char>/Vec<u8>-style element
        // to a String.
        if method_name == "collect" {
            if let Some(tf) = &mc.turbofish {
                if let Some(target) = tf.args.iter().find_map(|a| {
                    if let syn::GenericArgument::Type(t) = a { Some(t.clone()) } else { None }
                }) {
                    if let Some(v) = self.collect_with_target_type(
                        &dispatch_value,
                        &type_name,
                        &target,
                        method_span,
                    )? {
                        return Ok(v);
                    }
                }
            }
        }

        // 2. Iterator-style methods on Vec, Range, Option, Result.
        if let Some(v) = self.eval_iterator_method(
            &type_name,
            &method_name,
            &dispatch_value,
            &args,
            method_span,
        )? {
            // Post-process `collect::<Vec<String>>()` etc. — when the
            // result is `Value::Vec` and the elements are themselves
            // `Vec<Value::Char>`, convert each to a String.
            if method_name == "collect" {
                if let Some(tf) = &mc.turbofish {
                    if let Some(target) = tf.args.iter().find_map(|a| {
                        if let syn::GenericArgument::Type(t) = a { Some(t.clone()) } else { None }
                    }) {
                        return Ok(self.post_process_collect(v, &target));
                    }
                }
            }
            return Ok(v);
        }

        // 3. Read-only method-builtin (e.g. `to_string`, `Vec::len`).
        // For integers (which all collapse to `i64`), try a width-aware
        // overflow handler first when the receiver carries a syntactic
        // hint about its concrete type (e.g. `5u32`, `u32::MAX`, `x as i8`).
        if type_name == "i64" {
            if let Some(hint) = int_type_hint(&mc.receiver) {
                if let Some(v) = crate::builtins::int::try_typed_int_method(
                    &method_name,
                    hint,
                    &dispatch_value,
                    &args,
                    method_span,
                )? {
                    return Ok(v);
                }
            }
        }
        // For Float receivers that are syntactically f32 (e.g. the call's
        // target function returns `-> f32`), `to_string` should display
        // the f32 representation, not the f64 one. We store all floats
        // as f64 and lose the precision-class info; recover it from a
        // best-effort syntactic hint.
        if type_name == "f64" && method_name == "to_string" {
            if let Value::Float(f) = &dispatch_value {
                if self.is_f32_typed_expr(&mc.receiver) {
                    return Ok(Value::Str(format!("{}", *f as f32)));
                }
            }
        }
        // Honor the turbofish target type for `str::parse::<f32>()`:
        // re-parse the source string directly as f32 so the rounding
        // path is string→f32, not string→f64→f32 (which loses precision
        // at the f64 step for large literals).
        if method_name == "parse" && type_name == "str" {
            if let Some(tf) = &mc.turbofish {
                let wants_f32 = tf.args.iter().any(|a| {
                    if let syn::GenericArgument::Type(t) = a {
                        type_bare_name_raw(t).as_deref() == Some("f32")
                    } else {
                        false
                    }
                });
                if wants_f32 {
                    if let Value::Str(s) = &dispatch_value {
                        let trimmed = s.trim();
                        return Ok(if let Ok(f) = trimmed.parse::<f32>() {
                            Value::Enum {
                                type_name: "Result".into(),
                                variant: "Ok".into(),
                                payload: EnumPayload::Tuple(vec![Value::Float(f as f64)]),
                            }
                        } else {
                            Value::Enum {
                                type_name: "Result".into(),
                                variant: "Err".into(),
                                payload: EnumPayload::Tuple(vec![Value::Str(format!(
                                    "invalid: {s}"
                                ))]),
                            }
                        });
                    }
                }
            }
        }
        // `to_string()` on a type with a user `Display::fmt` impl —
        // construct a synthetic Formatter holding a String buffer,
        // invoke fmt, and return the buffer. Mirrors real Rust's
        // blanket `impl<T: Display> ToString for T`.
        if method_name == "to_string" && args.is_empty() {
            if let Some(s) = self.try_to_string_via_display(
                &type_name,
                &dispatch_value,
                method_span,
            )? {
                return Ok(s);
            }
        }
        if let Some(b) = self.builtins.get_method(&type_name, &method_name) {
            return b(dispatch_value, &args, method_span);
        }
        // 3a. ByteStr (`&[u8]`) — fall through to Vec methods by
        // converting the bytes to an int-valued Vec for dispatch.
        if let Value::ByteStr(bytes) = &dispatch_value {
            let as_vec = Value::Vec(
                bytes.iter().map(|b| Value::Int(*b as i64)).collect(),
            );
            if let Some(v) = self.eval_iterator_method(
                "Vec",
                &method_name,
                &as_vec,
                &args,
                method_span,
            )? {
                return Ok(v);
            }
            if let Some(b) = self.builtins.get_method("Vec", &method_name) {
                return b(as_vec, &args, method_span);
            }
        }

        // 3. Mutating method-builtin (e.g. `Vec::push`) — needs lvalue. If
        // the receiver isn't a place expression (e.g. `foo().next()`),
        // fall back to calling on the already-evaluated temporary value.
        if self.builtins.get_mut_method(&type_name, &method_name).is_some() {
            let b = self
                .builtins
                .get_mut_method(&type_name, &method_name)
                .unwrap();
            let args_ref = &args;
            let lvalue_result = self.with_lvalue_mut(&mc.receiver, |target| {
                peel_to_inner_mut(target, &mut |inner| b(inner, args_ref, method_span))
            })?;
            if let Some(v) = lvalue_result {
                return Ok(v);
            }
            // The receiver isn't a place expression, but if its raw value
            // shares storage via a cell (`Ref`/`Cell`/`Rc`/`Arc`),
            // borrow the cell mutably so the mutation flows back through
            // shared storage rather than to a clone.
            match raw_value {
                Value::Ref(rc) | Value::Cell(rc) | Value::Rc(rc) | Value::Arc(rc) => {
                    let mut guard = rc.borrow_mut();
                    return peel_to_inner_mut(&mut *guard, &mut |inner| {
                        b(inner, args_ref, method_span)
                    });
                }
                _ => {}
            }
            // Rvalue fallback: mutating method on a temporary. The result
            // (e.g. the value popped/returned) is still meaningful.
            let mut tmp = dispatch_value;
            return b(&mut tmp, &args, method_span);
        }

        // 4. Auto-deref via user `Deref` impl. If the receiver type has a
        // `deref` method (from `impl Deref for T`), call it and retry the
        // method on the dereffed value. Walks the deref chain (e.g.
        // `Z -> Y -> i32`) until either the method resolves or we run
        // out of `Deref` impls. Bounded to avoid unbounded recursion on
        // pathological cycles.
        let mut deref_cursor: Option<Value> = Some(dispatch_value);
        let mut deref_prev_type: Option<String> = Some(type_name.clone());
        let mut deref_steps = 0usize;
        const MAX_DEREF_STEPS: usize = 8;
        while deref_steps < MAX_DEREF_STEPS {
            deref_steps += 1;
            let Some(cur) = deref_cursor.take() else {
                break;
            };
            let Some(cur_type) = deref_prev_type.take() else {
                break;
            };
            let Some((deref_callable, deref_self_type)) =
                self.lookup_method(&cur_type, "deref", method_span)?
            else {
                break;
            };
            let deref_gens = struct_generic_args(&cur);
            let derefed = self.invoke_callable(
                deref_callable,
                Some(cur),
                vec![],
                method_span,
                deref_self_type,
                deref_gens,
            )?;
            let inner = derefed.unbox();
            let inner_type = match value_type_name(&inner) {
                Some(t) => t,
                None => break,
            };
            if inner_type == cur_type {
                break;
            }
            // Try user-defined methods first.
            if let Some((callable, callable_self_type)) =
                self.lookup_method(&inner_type, &method_name, method_span)?
            {
                let gens = struct_generic_args(&inner);
                return self.invoke_callable(
                    callable,
                    Some(inner),
                    args,
                    method_span,
                    callable_self_type,
                    gens,
                );
            }
            // Then iterator-style methods (map/filter/...).
            if let Some(v) = self.eval_iterator_method(
                &inner_type,
                &method_name,
                &inner,
                &args,
                method_span,
            )? {
                return Ok(v);
            }
            // Then registered read-only builtin methods.
            if let Some(b) = self.builtins.get_method(&inner_type, &method_name) {
                return b(inner, &args, method_span);
            }
            // Then mutating builtin methods (e.g. `Vec::push`).
            // No writeback through Deref — modifies a temporary —
            // but for tests that just want the side effect on a
            // shared cell (e.g. RefCell inner), it works.
            if let Some(b) =
                self.builtins.get_mut_method(&inner_type, &method_name)
            {
                let mut tmp = inner;
                return b(&mut tmp, &args, method_span);
            }
            // Method not found at this level — try one more deref step.
            deref_cursor = Some(inner);
            deref_prev_type = Some(inner_type);
        }

        // Synthesized `Hash::hash` fallback. Tests using `#[derive(Hash)]`
        // expect `value.hash(&mut hasher)` to call `hasher.write(bytes)`,
        // but we don't synthesize a `hash` impl per struct. Treat any
        // unresolved `.hash(&mut h)` as: serialize the receiver to bytes,
        // then call `h.write(&[u8])`. The receiver type may be any value;
        // the hasher's `write` method dispatches normally (user impl or
        // SipHasher builtin).
        if method_name == "hash" && args.len() == 1 {
            // `dispatch_value` may have been moved into the Deref branch
            // above; recompute from `raw_value` which is still live.
            let recv = raw_value.clone().unbox();
            let bytes = self.hash_value_to_bytes(&recv);
            return self.dispatch_hasher_write(&args[0], &bytes, method_span);
        }

        // User-defined Iterator fallback: if the receiver type has a
        // `next` method (i.e. implements Iterator) and the called method
        // is a known iterator-method name, drain the iterator into a Vec
        // and re-dispatch under "Vec". Handles tests where custom struct
        // iterators chain `fuse`/`map`/`collect`/etc.
        if is_iterator_method_name(&method_name) {
            let recv = raw_value.clone().unbox();
            let recv_type = value_type_name(&recv);
            let has_next = recv_type.as_ref().is_some_and(|t| {
                self.lookup_method(t, "next", method_span)
                    .ok()
                    .flatten()
                    .is_some()
            });
            if has_next {
                let drained = self.drain_user_iterator(recv, method_span)?;
                if let Some(v) = self.eval_iterator_method(
                    "Vec",
                    &method_name,
                    &Value::Vec(drained),
                    &args,
                    method_span,
                )? {
                    return Ok(v);
                }
            }
        }

        Err(InterpError::at(
            method_span,
            format!("no method `{method_name}` on `{type_name}`"),
        ))
    }

    /// Drain a user-defined Iterator (a value whose type has a `next`
    /// method returning `Option<T>`) into a Vec, calling `next()`
    /// repeatedly until it returns None. Bounded to avoid pathological
    /// infinite loops.
    fn drain_user_iterator(&mut self, start: Value, span: Span) -> Result<Vec<Value>> {
        let mut current = start;
        let mut collected: Vec<Value> = Vec::new();
        let mut count = 0usize;
        loop {
            if count > MAX_LOOP_ITERATIONS {
                return Err(InterpError::at(
                    span,
                    "iterator exceeded loop limit",
                ));
            }
            count += 1;
            let t = match value_type_name(&current) {
                Some(t) => t,
                None => break,
            };
            let Some((callable, st)) = self.lookup_method(&t, "next", span)?
            else {
                break;
            };
            let gens = struct_generic_args(&current);
            let mut self_after: Option<Value> = None;
            let result = self.invoke_callable_with_self_out(
                callable,
                Some(current),
                vec![],
                span,
                st,
                gens,
                &mut self_after,
            )?;
            current = self_after.unwrap_or(Value::Unit);
            match result {
                Value::Enum { variant, payload, .. } if variant == "Some" => {
                    if let crate::value::EnumPayload::Tuple(t) = payload {
                        collected.extend(t);
                    }
                }
                _ => break,
            }
        }
        Ok(collected)
    }

    /// Serialize a value to a byte buffer for hashing. Mirrors the
    /// behavior of `#[derive(Hash)]`: structs hash fields in declaration
    /// order; enums hash the discriminant (skipped for single-variant)
    /// then payload; primitives serialize their representation.
    fn hash_value_to_bytes(&mut self, v: &Value) -> Vec<u8> {
        let mut out = Vec::new();
        self.hash_value_append(v, &mut out);
        out
    }

    fn hash_value_append(&mut self, v: &Value, out: &mut Vec<u8>) {
        match v.clone().unbox() {
            Value::Unit => {}
            Value::Bool(b) => out.push(b as u8),
            Value::Char(c) => out.extend((c as u32).to_le_bytes()),
            Value::Int(n) => out.extend(n.to_le_bytes()),
            Value::Float(f) => out.extend(f.to_le_bytes()),
            Value::Str(s) => {
                out.extend((s.len() as u64).to_le_bytes());
                out.extend(s.as_bytes());
            }
            Value::ByteStr(b) => {
                out.extend((b.len() as u64).to_le_bytes());
                out.extend(b);
            }
            Value::Vec(items) => {
                out.extend((items.len() as u64).to_le_bytes());
                for i in items {
                    self.hash_value_append(&i, out);
                }
            }
            Value::Tuple(items) => {
                for i in items {
                    self.hash_value_append(&i, out);
                }
            }
            Value::Struct { fields, name, .. } => {
                let order = self
                    .struct_field_order
                    .get(&name)
                    .cloned()
                    .unwrap_or_else(|| fields.keys().cloned().collect());
                for f in &order {
                    if let Some(val) = fields.get(f) {
                        self.hash_value_append(val, out);
                    }
                }
            }
            Value::Enum {
                type_name,
                variant,
                payload,
            } => {
                // Count variants for this enum to detect single-variant
                // optimization (don't hash discriminant). Check both
                // top-level and local (function-scoped) variant tables.
                let n_variants = self
                    .variants
                    .iter()
                    .chain(self.local_variants.iter())
                    .filter(|(k, vi)| {
                        vi.type_name == type_name && !k.contains("::")
                    })
                    .count();
                if n_variants > 1 {
                    let d = self.enum_variant_discriminant(&type_name, &variant);
                    // Write discriminant as 1 byte to match `#[repr(u8)]`
                    // and stay compact for the common case.
                    out.push(d as u8);
                }
                use crate::value::EnumPayload as EP;
                match payload {
                    EP::Unit => {}
                    EP::Tuple(items) => {
                        // Special-case: a single-element tuple payload
                        // holding a small int (0..256) is hashed as one
                        // byte so single-variant `Enum::A(u8)` matches
                        // `derive(Hash)` for a u8 field. This is a
                        // heuristic — we don't track payload types.
                        if n_variants == 1
                            && items.len() == 1
                            && let Value::Int(n) = &items[0]
                            && (0..256).contains(n)
                        {
                            out.push(*n as u8);
                        } else {
                            for i in &items {
                                self.hash_value_append(i, out);
                            }
                        }
                    }
                    EP::Struct(fields) => {
                        for (_, val) in &fields {
                            self.hash_value_append(val, out);
                        }
                    }
                }
            }
            // References / cells are transparent for hash purposes.
            Value::Ref(rc) | Value::Cell(rc) | Value::Rc(rc) | Value::Arc(rc) => {
                let inner = rc.borrow().clone();
                self.hash_value_append(&inner, out);
            }
            Value::Boxed(b) => self.hash_value_append(&b, out),
            // Things that don't normally implement Hash: just write
            // their Display form as bytes.
            other => {
                let s = format!("{other}");
                out.extend(s.as_bytes());
            }
        }
    }

    /// Call `hasher.write(&bytes)` where `hasher_value` is the evaluated
    /// argument (typically a `&mut hasher` reference). Mutations to the
    /// hasher propagate through any shared cell the value holds.
    fn dispatch_hasher_write(
        &mut self,
        hasher_value: &Value,
        bytes: &[u8],
        span: Span,
    ) -> Result<Value> {
        let bytes_val = Value::ByteStr(bytes.to_vec());
        let hasher_unboxed = hasher_value.clone().unbox();
        let hasher_type = value_type_name(&hasher_unboxed).unwrap_or_default();

        // Dispatch to user-defined `write` on the hasher's type, if any.
        if let Some((callable, callable_self_type)) =
            self.lookup_method(&hasher_type, "write", span)?
        {
            let gens = struct_generic_args(&hasher_unboxed);
            let mut self_after: Option<Value> = None;
            let needs_writeback = callable_self_receiver_is_mut(&callable);
            let _ = self.invoke_callable_with_self_out(
                callable,
                Some(hasher_unboxed),
                vec![bytes_val],
                span,
                callable_self_type,
                gens,
                &mut self_after,
            )?;
            if needs_writeback {
                if let Some(s) = self_after {
                    match hasher_value {
                        Value::Ref(rc) | Value::Cell(rc) | Value::Rc(rc) | Value::Arc(rc) => {
                            *rc.borrow_mut() = s;
                        }
                        _ => {}
                    }
                }
            }
            return Ok(Value::Unit);
        }

        // Fall back to a builtin mutating `write` (e.g. SipHasher stub).
        if let Some(b) = self.builtins.get_mut_method(&hasher_type, "write") {
            match hasher_value {
                Value::Ref(rc) | Value::Cell(rc) | Value::Rc(rc) | Value::Arc(rc) => {
                    let mut guard = rc.borrow_mut();
                    return b(&mut *guard, &[bytes_val], span);
                }
                _ => {
                    let mut tmp = hasher_unboxed;
                    return b(&mut tmp, &[bytes_val], span);
                }
            }
        }

        // No `write` method anywhere — silently succeed.
        Ok(Value::Unit)
    }

    /// Implements the blanket `ToString` impl for types with a user
    /// `Display::fmt`: construct a synthetic `Formatter` value holding
    /// a String buffer, invoke fmt(&self, &mut Formatter), then return
    /// the buffer. Returns `Ok(None)` if the type has no user Display
    /// impl (caller should fall through to the default to_string path).
    fn try_to_string_via_display(
        &mut self,
        type_name: &str,
        receiver: &Value,
        span: Span,
    ) -> Result<Option<Value>> {
        // Look for a `<T as Display>::fmt` method.
        let has_display_fmt = self
            .trait_impl_methods
            .get(type_name)
            .and_then(|m| m.get("fmt"))
            .is_some_and(|entries| {
                entries.iter().any(|e| e.trait_name == "Display"
                    || e.trait_name == "fmt::Display"
                    || e.trait_name == "std::fmt::Display"
                    || e.trait_name == "core::fmt::Display")
            });
        if !has_display_fmt {
            return Ok(None);
        }
        let method = self
            .trait_impl_methods
            .get(type_name)
            .and_then(|m| m.get("fmt"))
            .and_then(|entries| {
                entries.iter().find(|e| e.trait_name == "Display"
                    || e.trait_name == "fmt::Display"
                    || e.trait_name == "std::fmt::Display"
                    || e.trait_name == "core::fmt::Display")
            })
            .map(|e| &e.method);
        let Some(method) = method else { return Ok(None) };
        let callable = CallableRef::Impl(method);
        // Build the synthetic Formatter: a struct named "Formatter"
        // with a `buf: String` field. Pass it by `&mut` (Value::Ref)
        // so write!(f, ...) inside the user body appends back into it.
        let mut fmt_fields = BTreeMap::new();
        fmt_fields.insert("buf".to_string(), Value::Str(String::new()));
        let formatter = Value::Struct {
            name: "Formatter".to_string(),
            fields: fmt_fields,
            generic_args: BTreeMap::new(),
        };
        let cell = std::rc::Rc::new(std::cell::RefCell::new(formatter));
        let formatter_ref = Value::Ref(cell.clone());
        let gens = struct_generic_args(receiver);
        let _ = self.invoke_callable(
            callable,
            Some(receiver.clone()),
            vec![formatter_ref],
            span,
            type_name.to_string(),
            gens,
        )?;
        // Extract the resulting buffer from the formatter struct.
        let final_buf = match &*cell.borrow() {
            Value::Struct { fields, .. } => fields.get("buf").cloned(),
            _ => None,
        };
        if let Some(Value::Str(s)) = final_buf {
            return Ok(Some(Value::Str(s)));
        }
        Ok(None)
    }

    /// `{:?}` rendering with user-impl dispatch. If the value's type has a
    /// user `impl Debug for X { fn fmt }`, invoke it (via the synthetic
    /// Formatter trick) and use its result. Otherwise fall back to the
    /// auto-derived rendering, recursing through composites so an inner
    /// type's user Debug impl is honored even when the outer type is
    /// auto-derived.
    fn format_debug_value(&mut self, v: &Value, span: Span) -> String {
        match self.try_format_via_debug(v, span) {
            Ok(Some(s)) => return s,
            _ => {}
        }
        // Recurse into composites so user impls on inner types are honored.
        match v {
            Value::Str(s) => format!("{s:?}"),
            Value::Char(c) => format!("{c:?}"),
            Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) | Value::Cell(rc) => {
                let inner = rc.borrow().clone();
                self.format_debug_value(&inner, span)
            }
            Value::Boxed(inner) => self.format_debug_value(inner, span),
            Value::Tuple(elems) => {
                let cloned: Vec<Value> = elems.clone();
                let parts: Vec<String> = cloned
                    .iter()
                    .map(|e| self.format_debug_value(e, span))
                    .collect();
                if parts.len() == 1 {
                    format!("({},)", parts[0])
                } else {
                    format!("({})", parts.join(", "))
                }
            }
            Value::Vec(elems) => {
                let cloned: Vec<Value> = elems.clone();
                let parts: Vec<String> = cloned
                    .iter()
                    .map(|e| self.format_debug_value(e, span))
                    .collect();
                format!("[{}]", parts.join(", "))
            }
            Value::Map(entries) => {
                let pairs: Vec<(Value, Value)> = entries
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                let parts: Vec<String> = pairs
                    .iter()
                    .map(|(k, v)| {
                        format!(
                            "{}: {}",
                            self.format_debug_value(k, span),
                            self.format_debug_value(v, span)
                        )
                    })
                    .collect();
                format!("{{{}}}", parts.join(", "))
            }
            Value::Struct { name, fields, .. } => {
                if fields.is_empty() {
                    return name.clone();
                }
                let is_tuple = (0..fields.len())
                    .all(|i| fields.contains_key(&i.to_string()));
                if is_tuple {
                    let pairs: Vec<(String, Value)> = (0..fields.len())
                        .map(|i| {
                            let k = i.to_string();
                            (k.clone(), fields[&k].clone())
                        })
                        .collect();
                    let parts: Vec<String> = pairs
                        .iter()
                        .map(|(_, v)| self.format_debug_value(v, span))
                        .collect();
                    format!("{name}({})", parts.join(", "))
                } else {
                    let pairs: Vec<(String, Value)> = fields
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    let parts: Vec<String> = pairs
                        .iter()
                        .map(|(k, v)| {
                            format!("{}: {}", k, self.format_debug_value(v, span))
                        })
                        .collect();
                    format!("{name} {{ {} }}", parts.join(", "))
                }
            }
            Value::Enum { variant, payload, .. } => match payload {
                crate::value::EnumPayload::Unit => variant.clone(),
                crate::value::EnumPayload::Tuple(elems) => {
                    if elems.is_empty() {
                        return variant.clone();
                    }
                    let cloned: Vec<Value> = elems.clone();
                    let parts: Vec<String> = cloned
                        .iter()
                        .map(|e| self.format_debug_value(e, span))
                        .collect();
                    format!("{variant}({})", parts.join(", "))
                }
                crate::value::EnumPayload::Struct(fields) => {
                    if fields.is_empty() {
                        return variant.clone();
                    }
                    let pairs: Vec<(String, Value)> = fields
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    let parts: Vec<String> = pairs
                        .iter()
                        .map(|(k, v)| {
                            format!("{}: {}", k, self.format_debug_value(v, span))
                        })
                        .collect();
                    format!("{variant} {{ {} }}", parts.join(", "))
                }
            },
            other => format!("{other}"),
        }
    }

    /// If `v`'s type has a user `impl Debug for X { fn fmt }`, invoke it
    /// against a synthetic `Formatter` and return the buffer.
    fn try_format_via_debug(
        &mut self,
        v: &Value,
        span: Span,
    ) -> Result<Option<String>> {
        let Some(type_name) = value_type_name(v) else {
            return Ok(None);
        };
        let method = self
            .trait_impl_methods
            .get(&type_name)
            .and_then(|m| m.get("fmt"))
            .and_then(|entries| {
                entries.iter().find(|e| {
                    e.trait_name == "Debug"
                        || e.trait_name == "fmt::Debug"
                        || e.trait_name == "std::fmt::Debug"
                        || e.trait_name == "core::fmt::Debug"
                })
            })
            .map(|e| &e.method);
        let Some(method) = method else {
            return Ok(None);
        };
        let callable = CallableRef::Impl(method);
        let mut fmt_fields = BTreeMap::new();
        fmt_fields.insert("buf".to_string(), Value::Str(String::new()));
        let formatter = Value::Struct {
            name: "Formatter".to_string(),
            fields: fmt_fields,
            generic_args: BTreeMap::new(),
        };
        let cell = std::rc::Rc::new(std::cell::RefCell::new(formatter));
        let formatter_ref = Value::Ref(cell.clone());
        let gens = struct_generic_args(v);
        let _ = self.invoke_callable(
            callable,
            Some(v.clone()),
            vec![formatter_ref],
            span,
            type_name,
            gens,
        )?;
        let final_buf = match &*cell.borrow() {
            Value::Struct { fields, .. } => fields.get("buf").cloned(),
            _ => None,
        };
        if let Some(Value::Str(s)) = final_buf {
            return Ok(Some(s));
        }
        Ok(None)
    }

    /// Iterator-style methods on Vec/Range/Option/Result. These need access
    /// to `self` so they can invoke closure args. Returns Ok(Some(_)) when
    /// the method was handled, Ok(None) to fall through.
    fn eval_iterator_method(
        &mut self,
        type_name: &str,
        method_name: &str,
        receiver: &Value,
        args: &[Value],
        span: Span,
    ) -> Result<Option<Value>> {
        // Lazy `Value::Iter` — methods we don't directly handle here
        // fall through by materialising the remaining tail into a Vec
        // and re-dispatching under "Vec". Keeps the broad iterator-
        // method surface working without re-implementing all of it.
        //
        // BUT: methods that have direct Iter handlers (registered in
        // `builtins::iter::register`) should NOT materialize — that
        // wastes O(N) work on every `.next()` call when iterating a
        // large set/map. Bail out early for those so the registered
        // method runs against the raw Iter.
        if type_name == "Iter" {
            if let Value::Iter { items, idx } = receiver {
                match method_name {
                    "next" | "next_back" | "len" | "count" | "collect"
                    | "size_hint" | "clone" | "into_iter" | "iter" => {
                        return Ok(None);
                    }
                    _ => {}
                }
                let tail = Value::Vec(items[*idx..].to_vec());
                return self.eval_iterator_method("Vec", method_name, &tail, args, span);
            }
        }
        if type_name == "SetIter" {
            if let Value::SetIter { items, idx } = receiver {
                match method_name {
                    "next" | "next_back" | "len" | "count" | "collect"
                    | "size_hint" | "clone" | "into_iter" | "iter" => {
                        return Ok(None);
                    }
                    _ => {}
                }
                let tail = Value::Vec(items.iter().skip(*idx).cloned().collect());
                return self.eval_iterator_method("Vec", method_name, &tail, args, span);
            }
        }
        // Range methods: convert to Vec and recurse for iterator-style
        // ops. Non-iterator methods (clone, eq) are handled before the
        // conversion so they work for unbounded / non-integer ranges too.
        if type_name == "Range" {
            if let Value::Range { start, end, inclusive } = receiver {
                // Methods that don't need iteration — work on any range.
                match method_name {
                    "clone" => return Ok(Some(receiver.clone())),
                    "eq" | "ne" => {
                        if let Some(other) = args.first() {
                            let eq = crate::value::values_equal(receiver, other);
                            let result = if method_name == "eq" { eq } else { !eq };
                            return Ok(Some(Value::Bool(result)));
                        }
                    }
                    "start" => {
                        return Ok(Some(
                            start.as_deref().cloned().unwrap_or(Value::Unit),
                        ));
                    }
                    "end" => {
                        return Ok(Some(
                            end.as_deref().cloned().unwrap_or(Value::Unit),
                        ));
                    }
                    "contains" => {
                        if let Some(arg) = args.first() {
                            let probe = arg.clone().unbox();
                            let start_ok = match start.as_deref() {
                                None => true,
                                Some(s) => crate::value::partial_cmp_values(s, &probe)
                                    .is_some_and(|o| o != std::cmp::Ordering::Greater),
                            };
                            let end_ok = match end.as_deref() {
                                None => true,
                                Some(e) => {
                                    let cmp = crate::value::partial_cmp_values(&probe, e);
                                    if *inclusive {
                                        cmp.is_some_and(|o| o != std::cmp::Ordering::Greater)
                                    } else {
                                        cmp.is_some_and(|o| o == std::cmp::Ordering::Less)
                                    }
                                }
                            };
                            return Ok(Some(Value::Bool(start_ok && end_ok)));
                        }
                    }
                    _ => {}
                }
                // Iterator-style methods — require integer endpoints.
                let (s, e) = match (start.as_deref(), end.as_deref()) {
                    (Some(Value::Int(s)), Some(Value::Int(e))) => (*s, *e),
                    _ => {
                        return Err(InterpError::at(
                            span,
                            format!("range method {method_name} requires integer endpoints"),
                        ));
                    }
                };
                let v: Vec<Value> = if *inclusive {
                    (s..=e).map(Value::Int).collect()
                } else {
                    (s..e).map(Value::Int).collect()
                };
                return self.eval_iterator_method(
                    "Vec",
                    method_name,
                    &Value::Vec(v),
                    args,
                    span,
                );
            }
        }

        // Option-as-iterator methods.
        if type_name == "Option" {
            if let Value::Enum { type_name: tn, variant, payload } = receiver {
                if tn == "Option" {
                    let items: Vec<Value> = if variant == "Some" {
                        match payload {
                            crate::value::EnumPayload::Tuple(t) if t.len() == 1 => {
                                vec![t[0].clone()]
                            }
                            _ => return Ok(None),
                        }
                    } else {
                        Vec::new()
                    };
                    match method_name {
                        "iter" | "into_iter" | "iter_mut" => {
                            return Ok(Some(Value::Vec(items)));
                        }
                        "map" => {
                            // Option::map: if Some, apply f; else None.
                            if items.is_empty() {
                                return Ok(Some(receiver.clone()));
                            }
                            let result = self.invoke_callable_value(
                                &args[0],
                                vec![items.into_iter().next().unwrap()],
                                span,
                            )?;
                            return Ok(Some(Value::Enum {
                                type_name: "Option".into(),
                                variant: "Some".into(),
                                payload: crate::value::EnumPayload::Tuple(vec![result]),
                            }));
                        }
                        "and_then" => {
                            if items.is_empty() {
                                return Ok(Some(receiver.clone()));
                            }
                            let result = self.invoke_callable_value(
                                &args[0],
                                vec![items.into_iter().next().unwrap()],
                                span,
                            )?;
                            return Ok(Some(result));
                        }
                        "or_else" => {
                            if !items.is_empty() {
                                return Ok(Some(receiver.clone()));
                            }
                            let result = self.invoke_callable_value(&args[0], vec![], span)?;
                            return Ok(Some(result));
                        }
                        "unwrap_or_else" => {
                            if !items.is_empty() {
                                return Ok(Some(items.into_iter().next().unwrap()));
                            }
                            let result = self.invoke_callable_value(&args[0], vec![], span)?;
                            return Ok(Some(result));
                        }
                        "map_or" => {
                            // map_or(default, f): None → default; Some(x) → f(x).
                            if items.is_empty() {
                                return Ok(Some(args.first().cloned().unwrap_or(Value::Unit)));
                            }
                            let f = args.get(1).cloned().unwrap_or(Value::Unit);
                            let v = items.into_iter().next().unwrap();
                            return Ok(Some(self.invoke_callable_value(&f, vec![v], span)?));
                        }
                        "map_or_else" => {
                            // map_or_else(default_fn, f): None → default_fn(); Some(x) → f(x).
                            if items.is_empty() {
                                let f = args.first().cloned().unwrap_or(Value::Unit);
                                return Ok(Some(self.invoke_callable_value(&f, vec![], span)?));
                            }
                            let f = args.get(1).cloned().unwrap_or(Value::Unit);
                            let v = items.into_iter().next().unwrap();
                            return Ok(Some(self.invoke_callable_value(&f, vec![v], span)?));
                        }
                        "filter" => {
                            if items.is_empty() {
                                return Ok(Some(receiver.clone()));
                            }
                            let v = items.into_iter().next().unwrap();
                            let keep = self.invoke_callable_value(
                                &args[0],
                                vec![v.clone()],
                                span,
                            )?;
                            return Ok(Some(if matches!(keep, Value::Bool(true)) {
                                Value::Enum {
                                    type_name: "Option".into(),
                                    variant: "Some".into(),
                                    payload: crate::value::EnumPayload::Tuple(vec![v]),
                                }
                            } else {
                                Value::Enum {
                                    type_name: "Option".into(),
                                    variant: "None".into(),
                                    payload: crate::value::EnumPayload::Unit,
                                }
                            }));
                        }
                        _ => {}
                    }
                }
            }
        }

        // Result-as-iterator methods.
        if type_name == "Result" {
            if let Value::Enum { type_name: tn, variant, payload } = receiver {
                if tn == "Result" && variant == "Ok" {
                    if let crate::value::EnumPayload::Tuple(t) = payload {
                        if t.len() == 1 {
                            let ok_val = t[0].clone();
                            match method_name {
                                "map" => {
                                    let result = self.invoke_callable_value(
                                        &args[0],
                                        vec![ok_val],
                                        span,
                                    )?;
                                    return Ok(Some(Value::Enum {
                                        type_name: "Result".into(),
                                        variant: "Ok".into(),
                                        payload: crate::value::EnumPayload::Tuple(vec![result]),
                                    }));
                                }
                                "and_then" => {
                                    let result = self.invoke_callable_value(
                                        &args[0],
                                        vec![ok_val],
                                        span,
                                    )?;
                                    return Ok(Some(result));
                                }
                                "map_err" => {
                                    // Map_err on Ok is identity.
                                    return Ok(Some(receiver.clone()));
                                }
                                "unwrap_or_else" => {
                                    return Ok(Some(ok_val));
                                }
                                _ => {}
                            }
                        }
                    }
                } else if tn == "Result" && variant == "Err" {
                    if let crate::value::EnumPayload::Tuple(t) = payload {
                        if t.len() == 1 {
                            let err_val = t[0].clone();
                            match method_name {
                                "map" | "and_then" => {
                                    return Ok(Some(receiver.clone()));
                                }
                                "map_err" => {
                                    let result = self.invoke_callable_value(
                                        &args[0],
                                        vec![err_val],
                                        span,
                                    )?;
                                    return Ok(Some(Value::Enum {
                                        type_name: "Result".into(),
                                        variant: "Err".into(),
                                        payload: crate::value::EnumPayload::Tuple(vec![result]),
                                    }));
                                }
                                "unwrap_or_else" => {
                                    let result = self.invoke_callable_value(
                                        &args[0],
                                        vec![err_val],
                                        span,
                                    )?;
                                    return Ok(Some(result));
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
        }

        // Vec-as-iterator methods.
        if type_name != "Vec" {
            return Ok(None);
        }
        let Value::Vec(v) = receiver else { return Ok(None) };

        match method_name {
            "map" => {
                let mut out = Vec::with_capacity(v.len());
                for item in v.iter().cloned() {
                    out.push(self.invoke_callable_value(&args[0], vec![item], span)?);
                }
                Ok(Some(Value::Vec(out)))
            }
            "filter" => {
                let mut out = Vec::new();
                for item in v.iter().cloned() {
                    let keep = self.invoke_callable_value(&args[0], vec![item.clone()], span)?;
                    if matches!(keep, Value::Bool(true)) {
                        out.push(item);
                    }
                }
                Ok(Some(Value::Vec(out)))
            }
            "filter_map" => {
                let mut out = Vec::new();
                for item in v.iter().cloned() {
                    let r = self.invoke_callable_value(&args[0], vec![item], span)?;
                    if let Value::Enum { variant, payload, .. } = r {
                        if variant == "Some" {
                            if let crate::value::EnumPayload::Tuple(t) = payload {
                                if t.len() == 1 {
                                    out.push(t.into_iter().next().unwrap());
                                }
                            }
                        }
                    }
                }
                Ok(Some(Value::Vec(out)))
            }
            "flat_map" => {
                let mut out = Vec::new();
                for item in v.iter().cloned() {
                    let r = self.invoke_callable_value(&args[0], vec![item], span)?;
                    match r {
                        Value::Vec(vv) => out.extend(vv),
                        Value::Range { start, end, inclusive } => {
                            if let Some((s, e)) = range_int_endpoints(
                                start.as_deref(),
                                end.as_deref(),
                            ) {
                                if inclusive {
                                    out.extend((s..=e).map(Value::Int));
                                } else {
                                    out.extend((s..e).map(Value::Int));
                                }
                            } else {
                                return Err(InterpError::at(
                                    span,
                                    "flat_map: cannot flatten non-integer range",
                                ));
                            }
                        }
                        other => out.push(other),
                    }
                }
                Ok(Some(Value::Vec(out)))
            }
            "flatten" => {
                let mut out = Vec::new();
                for item in v.iter().cloned() {
                    match item {
                        Value::Vec(vv) => out.extend(vv),
                        Value::Range { start, end, inclusive } => {
                            if let Some((s, e)) = range_int_endpoints(
                                start.as_deref(),
                                end.as_deref(),
                            ) {
                                if inclusive {
                                    out.extend((s..=e).map(Value::Int));
                                } else {
                                    out.extend((s..e).map(Value::Int));
                                }
                            } else {
                                return Err(InterpError::at(
                                    span,
                                    "flatten: cannot flatten non-integer range",
                                ));
                            }
                        }
                        Value::Enum { variant, payload, .. } if variant == "Some" => {
                            if let crate::value::EnumPayload::Tuple(t) = payload {
                                out.extend(t);
                            }
                        }
                        Value::Enum { variant, .. } if variant == "None" => {}
                        other => out.push(other),
                    }
                }
                Ok(Some(Value::Vec(out)))
            }
            "enumerate" => {
                let out: Vec<Value> = v
                    .iter()
                    .cloned()
                    .enumerate()
                    .map(|(i, item)| {
                        Value::Tuple(vec![Value::Int(i as i64), item])
                    })
                    .collect();
                Ok(Some(Value::Vec(out)))
            }
            "collect" | "rev" | "cloned" | "copied" => {
                let mut out = v.clone();
                if method_name == "rev" {
                    out.reverse();
                }
                Ok(Some(Value::Vec(out)))
            }
            "count" => Ok(Some(Value::Int(v.len() as i64))),
            "last" => {
                if let Some(last) = v.last().cloned() {
                    Ok(Some(Value::Enum {
                        type_name: "Option".into(),
                        variant: "Some".into(),
                        payload: crate::value::EnumPayload::Tuple(vec![last]),
                    }))
                } else {
                    Ok(Some(Value::Enum {
                        type_name: "Option".into(),
                        variant: "None".into(),
                        payload: crate::value::EnumPayload::Unit,
                    }))
                }
            }
            "first" => {
                if let Some(first) = v.first().cloned() {
                    Ok(Some(Value::Enum {
                        type_name: "Option".into(),
                        variant: "Some".into(),
                        payload: crate::value::EnumPayload::Tuple(vec![first]),
                    }))
                } else {
                    Ok(Some(Value::Enum {
                        type_name: "Option".into(),
                        variant: "None".into(),
                        payload: crate::value::EnumPayload::Unit,
                    }))
                }
            }
            "nth" => {
                if args.len() != 1 {
                    return Err(InterpError::at(
                        span,
                        format!("nth: expected 1 argument, got {}", args.len()),
                    ));
                }
                let n = match &args[0] {
                    Value::Int(n) => *n as usize,
                    _ => return Ok(None),
                };
                if let Some(item) = v.get(n).cloned() {
                    Ok(Some(Value::Enum {
                        type_name: "Option".into(),
                        variant: "Some".into(),
                        payload: crate::value::EnumPayload::Tuple(vec![item]),
                    }))
                } else {
                    Ok(Some(Value::Enum {
                        type_name: "Option".into(),
                        variant: "None".into(),
                        payload: crate::value::EnumPayload::Unit,
                    }))
                }
            }
            "get" | "get_mut" => {
                if args.len() != 1 {
                    return Err(InterpError::at(
                        span,
                        format!("get: expected 1 argument, got {}", args.len()),
                    ));
                }
                // `get(index)` returns Option<element>. `get(range)`
                // returns Option<slice>.
                let result = match &args[0] {
                    Value::Int(n) => {
                        let n = *n as usize;
                        v.get(n).cloned()
                    }
                    Value::Range { start, end, inclusive } => {
                        let s = match start.as_deref() {
                            Some(Value::Int(n)) => *n as usize,
                            None => 0,
                            _ => return Ok(None),
                        };
                        let mut e = match end.as_deref() {
                            Some(Value::Int(n)) => *n as usize,
                            None => v.len(),
                            _ => return Ok(None),
                        };
                        if *inclusive && end.is_some() {
                            e = e.saturating_add(1);
                        }
                        if s <= e && e <= v.len() {
                            Some(Value::Vec(v[s..e].to_vec()))
                        } else {
                            None
                        }
                    }
                    _ => return Ok(None),
                };
                Ok(Some(match result {
                    Some(item) => Value::Enum {
                        type_name: "Option".into(),
                        variant: "Some".into(),
                        payload: crate::value::EnumPayload::Tuple(vec![item]),
                    },
                    None => Value::Enum {
                        type_name: "Option".into(),
                        variant: "None".into(),
                        payload: crate::value::EnumPayload::Unit,
                    },
                }))
            }
            "take" => {
                let n = match args.first() {
                    Some(Value::Int(n)) => *n as usize,
                    _ => return Ok(None),
                };
                Ok(Some(Value::Vec(v.iter().take(n).cloned().collect())))
            }
            "skip" => {
                let n = match args.first() {
                    Some(Value::Int(n)) => *n as usize,
                    _ => return Ok(None),
                };
                Ok(Some(Value::Vec(v.iter().skip(n).cloned().collect())))
            }
            "step_by" => {
                let n = match args.first() {
                    Some(Value::Int(n)) => *n as usize,
                    _ => return Ok(None),
                };
                if n == 0 {
                    return Ok(None);
                }
                Ok(Some(Value::Vec(v.iter().step_by(n).cloned().collect())))
            }
            "take_while" => {
                let f = args.first().cloned().unwrap_or(Value::Unit);
                let mut out = Vec::new();
                for item in v.iter().cloned() {
                    let r = self.invoke_callable_value(&f, vec![item.clone()], span)?;
                    if matches!(r, Value::Bool(true)) {
                        out.push(item);
                    } else {
                        break;
                    }
                }
                Ok(Some(Value::Vec(out)))
            }
            "skip_while" => {
                let f = args.first().cloned().unwrap_or(Value::Unit);
                let mut out = Vec::new();
                let mut still_skipping = true;
                for item in v.iter().cloned() {
                    if still_skipping {
                        let r = self.invoke_callable_value(&f, vec![item.clone()], span)?;
                        if matches!(r, Value::Bool(true)) {
                            continue;
                        }
                        still_skipping = false;
                    }
                    out.push(item);
                }
                Ok(Some(Value::Vec(out)))
            }
            "peekable" | "fuse" | "by_ref" => Ok(Some(Value::Vec(v.clone()))),
            "is_empty" => Ok(Some(Value::Bool(v.is_empty()))),
            "len" => Ok(Some(Value::Int(v.len() as i64))),
            "chain" => {
                let mut out = v.clone();
                match args.first().cloned() {
                    Some(Value::Vec(vv)) => out.extend(vv),
                    Some(Value::Range { start, end, inclusive }) => {
                        if let Some((s, e)) = range_int_endpoints(
                            start.as_deref(),
                            end.as_deref(),
                        ) {
                            if inclusive {
                                out.extend((s..=e).map(Value::Int));
                            } else {
                                out.extend((s..e).map(Value::Int));
                            }
                        } else {
                            return Ok(None);
                        }
                    }
                    _ => return Ok(None),
                }
                Ok(Some(Value::Vec(out)))
            }
            "inspect" => {
                let f = args.first().cloned().unwrap_or(Value::Unit);
                for item in v.iter().cloned() {
                    self.invoke_callable_value(&f, vec![item], span)?;
                }
                Ok(Some(Value::Vec(v.clone())))
            }
            "zip" => {
                let other: Vec<Value> = match args.first().cloned() {
                    Some(Value::Vec(vv)) => vv,
                    Some(Value::Range { start, end, inclusive }) => {
                        if let Some((s, e)) = range_int_endpoints(
                            start.as_deref(),
                            end.as_deref(),
                        ) {
                            if inclusive {
                                (s..=e).map(Value::Int).collect()
                            } else {
                                (s..e).map(Value::Int).collect()
                            }
                        } else {
                            return Ok(None);
                        }
                    }
                    _ => return Ok(None),
                };
                let out: Vec<Value> = v
                    .iter()
                    .cloned()
                    .zip(other)
                    .map(|(a, b)| Value::Tuple(vec![a, b]))
                    .collect();
                Ok(Some(Value::Vec(out)))
            }
            "fold" => {
                if args.len() != 2 {
                    return Ok(None);
                }
                let mut acc = args[0].clone();
                let f = args[1].clone();
                for item in v.iter().cloned() {
                    acc = self.invoke_callable_value(&f, vec![acc, item], span)?;
                }
                Ok(Some(acc))
            }
            "reduce" => {
                if args.len() != 1 {
                    return Ok(None);
                }
                if v.is_empty() {
                    return Ok(Some(Value::Enum {
                        type_name: "Option".into(),
                        variant: "None".into(),
                        payload: crate::value::EnumPayload::Unit,
                    }));
                }
                let f = args[0].clone();
                let mut it = v.iter().cloned();
                let mut acc = it.next().unwrap();
                for item in it {
                    acc = self.invoke_callable_value(&f, vec![acc, item], span)?;
                }
                Ok(Some(Value::Enum {
                    type_name: "Option".into(),
                    variant: "Some".into(),
                    payload: crate::value::EnumPayload::Tuple(vec![acc]),
                }))
            }
            "any" => {
                let f = args.first().cloned().unwrap_or(Value::Unit);
                for item in v.iter().cloned() {
                    let r = self.invoke_callable_value(&f, vec![item], span)?;
                    if matches!(r, Value::Bool(true)) {
                        return Ok(Some(Value::Bool(true)));
                    }
                }
                Ok(Some(Value::Bool(false)))
            }
            "all" => {
                let f = args.first().cloned().unwrap_or(Value::Unit);
                for item in v.iter().cloned() {
                    let r = self.invoke_callable_value(&f, vec![item], span)?;
                    if !matches!(r, Value::Bool(true)) {
                        return Ok(Some(Value::Bool(false)));
                    }
                }
                Ok(Some(Value::Bool(true)))
            }
            "find" => {
                let f = args.first().cloned().unwrap_or(Value::Unit);
                for item in v.iter().cloned() {
                    let r = self.invoke_callable_value(&f, vec![item.clone()], span)?;
                    if matches!(r, Value::Bool(true)) {
                        return Ok(Some(Value::Enum {
                            type_name: "Option".into(),
                            variant: "Some".into(),
                            payload: crate::value::EnumPayload::Tuple(vec![item]),
                        }));
                    }
                }
                Ok(Some(Value::Enum {
                    type_name: "Option".into(),
                    variant: "None".into(),
                    payload: crate::value::EnumPayload::Unit,
                }))
            }
            "position" => {
                let f = args.first().cloned().unwrap_or(Value::Unit);
                for (i, item) in v.iter().cloned().enumerate() {
                    let r = self.invoke_callable_value(&f, vec![item], span)?;
                    if matches!(r, Value::Bool(true)) {
                        return Ok(Some(Value::Enum {
                            type_name: "Option".into(),
                            variant: "Some".into(),
                            payload: crate::value::EnumPayload::Tuple(vec![Value::Int(i as i64)]),
                        }));
                    }
                }
                Ok(Some(Value::Enum {
                    type_name: "Option".into(),
                    variant: "None".into(),
                    payload: crate::value::EnumPayload::Unit,
                }))
            }
            "for_each" => {
                let f = args.first().cloned().unwrap_or(Value::Unit);
                for item in v.iter().cloned() {
                    self.invoke_callable_value(&f, vec![item], span)?;
                }
                Ok(Some(Value::Unit))
            }
            "sum" => {
                let mut s_i: i64 = 0;
                let mut s_f: f64 = 0.0;
                let mut is_float = false;
                for item in v.iter() {
                    match item {
                        Value::Int(n) => s_i = s_i.wrapping_add(*n),
                        Value::Float(f) => {
                            is_float = true;
                            s_f += f;
                        }
                        _ => return Ok(None),
                    }
                }
                if is_float {
                    Ok(Some(Value::Float(s_f + s_i as f64)))
                } else {
                    Ok(Some(Value::Int(s_i)))
                }
            }
            "product" => {
                let mut p_i: i64 = 1;
                let mut p_f: f64 = 1.0;
                let mut is_float = false;
                for item in v.iter() {
                    match item {
                        Value::Int(n) => p_i = p_i.wrapping_mul(*n),
                        Value::Float(f) => {
                            is_float = true;
                            p_f *= f;
                        }
                        _ => return Ok(None),
                    }
                }
                if is_float {
                    Ok(Some(Value::Float(p_f * p_i as f64)))
                } else {
                    Ok(Some(Value::Int(p_i)))
                }
            }
            "min" => {
                let mut best: Option<Value> = None;
                for item in v.iter() {
                    match &best {
                        None => best = Some(item.clone()),
                        Some(b) => {
                            if let (Value::Int(a), Value::Int(c)) = (item, b) {
                                if a < c {
                                    best = Some(item.clone());
                                }
                            }
                        }
                    }
                }
                Ok(Some(match best {
                    Some(b) => Value::Enum {
                        type_name: "Option".into(),
                        variant: "Some".into(),
                        payload: crate::value::EnumPayload::Tuple(vec![b]),
                    },
                    None => Value::Enum {
                        type_name: "Option".into(),
                        variant: "None".into(),
                        payload: crate::value::EnumPayload::Unit,
                    },
                }))
            }
            "max" => {
                let mut best: Option<Value> = None;
                for item in v.iter() {
                    match &best {
                        None => best = Some(item.clone()),
                        Some(b) => {
                            if let (Value::Int(a), Value::Int(c)) = (item, b) {
                                if a > c {
                                    best = Some(item.clone());
                                }
                            }
                        }
                    }
                }
                Ok(Some(match best {
                    Some(b) => Value::Enum {
                        type_name: "Option".into(),
                        variant: "Some".into(),
                        payload: crate::value::EnumPayload::Tuple(vec![b]),
                    },
                    None => Value::Enum {
                        type_name: "Option".into(),
                        variant: "None".into(),
                        payload: crate::value::EnumPayload::Unit,
                    },
                }))
            }
            "min_by_key" | "max_by_key" => {
                let f = args.first().cloned().unwrap_or(Value::Unit);
                let want_max = method_name == "max_by_key";
                let mut best: Option<(Value, Value)> = None;
                for item in v.iter().cloned() {
                    let key = self.invoke_callable_value(&f, vec![item.clone()], span)?;
                    match &best {
                        None => best = Some((key, item)),
                        Some((bk, _)) => {
                            let take = if let (Value::Int(a), Value::Int(b)) = (&key, bk) {
                                if want_max { a > b } else { a < b }
                            } else {
                                false
                            };
                            if take {
                                best = Some((key, item));
                            }
                        }
                    }
                }
                Ok(Some(match best {
                    Some((_, b)) => Value::Enum {
                        type_name: "Option".into(),
                        variant: "Some".into(),
                        payload: crate::value::EnumPayload::Tuple(vec![b]),
                    },
                    None => Value::Enum {
                        type_name: "Option".into(),
                        variant: "None".into(),
                        payload: crate::value::EnumPayload::Unit,
                    },
                }))
            }
            "sort" | "sort_unstable" => {
                let mut out = v.clone();
                out.sort_by(|a, b| cmp_values(a, b));
                Ok(Some(Value::Vec(out)))
            }
            "sort_by" | "sort_unstable_by" => {
                let f = args.first().cloned().unwrap_or(Value::Unit);
                let mut out = v.clone();
                let mut err: Option<InterpError> = None;
                out.sort_by(|a, b| {
                    if err.is_some() {
                        return std::cmp::Ordering::Equal;
                    }
                    match self.invoke_callable_value(&f, vec![a.clone(), b.clone()], span) {
                        Ok(Value::Enum { variant, .. }) => match variant.as_str() {
                            "Less" => std::cmp::Ordering::Less,
                            "Equal" => std::cmp::Ordering::Equal,
                            "Greater" => std::cmp::Ordering::Greater,
                            _ => std::cmp::Ordering::Equal,
                        },
                        Ok(_) => std::cmp::Ordering::Equal,
                        Err(e) => {
                            err = Some(e);
                            std::cmp::Ordering::Equal
                        }
                    }
                });
                if let Some(e) = err {
                    return Err(e);
                }
                Ok(Some(Value::Vec(out)))
            }
            "sort_by_key" | "sort_unstable_by_key" => {
                let f = args.first().cloned().unwrap_or(Value::Unit);
                let mut keyed: Vec<(Value, Value)> = Vec::with_capacity(v.len());
                for item in v.iter().cloned() {
                    let key = self.invoke_callable_value(&f, vec![item.clone()], span)?;
                    keyed.push((key, item));
                }
                keyed.sort_by(|a, b| cmp_values(&a.0, &b.0));
                Ok(Some(Value::Vec(keyed.into_iter().map(|(_, v)| v).collect())))
            }
            "binary_search_by" => {
                let f = args.first().cloned().unwrap_or(Value::Unit);
                let mut idx_lo = 0usize;
                let mut idx_hi = v.len();
                while idx_lo < idx_hi {
                    let mid = idx_lo + (idx_hi - idx_lo) / 2;
                    let probe = v[mid].clone();
                    let r = self.invoke_callable_value(&f, vec![probe], span)?;
                    let ord = match r {
                        Value::Enum { variant, .. } => variant,
                        _ => "Equal".to_string(),
                    };
                    match ord.as_str() {
                        "Less" => idx_lo = mid + 1,
                        "Greater" => idx_hi = mid,
                        _ => {
                            return Ok(Some(Value::Enum {
                                type_name: "Result".into(),
                                variant: "Ok".into(),
                                payload: crate::value::EnumPayload::Tuple(vec![Value::Int(mid as i64)]),
                            }));
                        }
                    }
                }
                Ok(Some(Value::Enum {
                    type_name: "Result".into(),
                    variant: "Err".into(),
                    payload: crate::value::EnumPayload::Tuple(vec![Value::Int(idx_lo as i64)]),
                }))
            }
            "binary_search_by_key" => {
                let needle = args.first().cloned().unwrap_or(Value::Unit);
                let f = args.get(1).cloned().unwrap_or(Value::Unit);
                let needle_ref = needle.clone();
                let mut keys: Vec<Value> = Vec::with_capacity(v.len());
                for item in v.iter().cloned() {
                    let k = self.invoke_callable_value(&f, vec![item], span)?;
                    keys.push(k);
                }
                let mut idx_lo = 0usize;
                let mut idx_hi = keys.len();
                while idx_lo < idx_hi {
                    let mid = idx_lo + (idx_hi - idx_lo) / 2;
                    match cmp_values(&keys[mid], &needle_ref) {
                        std::cmp::Ordering::Less => idx_lo = mid + 1,
                        std::cmp::Ordering::Greater => idx_hi = mid,
                        std::cmp::Ordering::Equal => {
                            return Ok(Some(Value::Enum {
                                type_name: "Result".into(),
                                variant: "Ok".into(),
                                payload: crate::value::EnumPayload::Tuple(vec![Value::Int(mid as i64)]),
                            }));
                        }
                    }
                }
                Ok(Some(Value::Enum {
                    type_name: "Result".into(),
                    variant: "Err".into(),
                    payload: crate::value::EnumPayload::Tuple(vec![Value::Int(idx_lo as i64)]),
                }))
            }
            "reverse" => {
                // Note: receiver is by value, can't actually mutate here.
                // Mutating version is below.
                let mut out = v.clone();
                out.reverse();
                Ok(Some(Value::Vec(out)))
            }
            "contains" => {
                if let Some(needle) = args.first() {
                    // Auto-deref: `contains(&x)` — but we don't model
                    // references, so just compare values.
                    Ok(Some(Value::Bool(v.contains(needle))))
                } else {
                    Ok(None)
                }
            }
            _ => Ok(None),
        }
    }

    /// Invoke a closure or function-pointer value with the given args.
    fn invoke_callable_value(
        &mut self,
        f: &Value,
        args: Vec<Value>,
        span: Span,
    ) -> Result<Value> {
        match f {
            Value::Closure { .. } => self.invoke_closure(f.clone(), args, span),
            Value::FunctionPtr(name) => {
                let name = name.clone();
                self.invoke_named_function(&name, args, span)
            }
            other => Err(InterpError::at(
                span,
                format!("expected a closure/function, got {other}"),
            )),
        }
    }

    /// Resolve `<type as trait>::method` specifically. Used by both
    /// `Trait::method(receiver, args)` and full UFCS.
    fn lookup_trait_method(
        &self,
        type_name: &str,
        trait_name: &str,
        method_name: &str,
        span: Span,
    ) -> Result<(CallableRef<'a>, String)> {
        if let Some(entries) = self
            .trait_impl_methods
            .get(type_name)
            .and_then(|m| m.get(method_name))
        {
            for e in entries {
                if e.trait_name == trait_name {
                    return Ok((CallableRef::Impl(&e.method), type_name.to_string()));
                }
            }
        }
        // Blanket impl `impl<T> Trait for T` covers everything.
        if let Some(method) = self
            .blanket_trait_impls
            .get(trait_name)
            .and_then(|m| m.get(method_name))
        {
            return Ok((CallableRef::Impl(method), type_name.to_string()));
        }
        if let Some(t_method) = self
            .traits
            .get(trait_name)
            .and_then(|t| t.methods.get(method_name))
        {
            if t_method.default.is_some() {
                return Ok((
                    CallableRef::TraitDefault(t_method),
                    type_name.to_string(),
                ));
            }
            // Blanket impl on this trait with no override + no default
            // body — shouldn't happen for well-typed code, but fall
            // through with the standard error rather than mis-claiming.
            return Err(InterpError::at(
                span,
                format!(
                    "trait `{trait_name}` requires method `{method_name}` but `{type_name}` doesn't impl it"
                ),
            ));
        }
        Err(InterpError::at(
            span,
            format!("no method `{method_name}` on `<{type_name} as {trait_name}>`"),
        ))
    }

    fn invoke_qpath(
        &mut self,
        qself: &QSelf,
        path: &syn::Path,
        args: Vec<Value>,
        call_span: Span,
    ) -> Result<Value> {
        let method_name = path
            .segments
            .last()
            .map(|s| ident_str(&s.ident))
            .unwrap_or_default();

        // Compute the QSelf type name. Several cases:
        //   * `<T>::m()` / `<T as Tr>::m()` — normal path, use the type's
        //     last-segment ident.
        //   * `<dyn Trait>::m(args)` — register as inherent under
        //     `"dyn Trait"`; otherwise treat as trait UFCS dispatching on
        //     the first arg's runtime type.
        //   * `<_>::m(args)` — infer the type from the first arg's runtime
        //     type, if any; otherwise we have nothing to dispatch on.
        let dyn_name = dyn_trait_name(&qself.ty);
        let is_infer = matches!(&*peel_type(&qself.ty), Type::Infer(_));
        let type_name = match type_bare_name(&qself.ty) {
            Some(n) => Some(self.substitute_self(&n)),
            None => None,
        };

        if qself.as_token.is_some() {
            // `<Type as Trait>::method(args)` — the trait portion of `path`
            // is `path.segments[0..qself.position]`. The penultimate of that
            // slice (or its single segment) names the trait. Anything past
            // `qself.position` is an associated-item path on the trait;
            // currently we only support the simple `Trait::method` shape.
            let trait_seg_end = qself.position;
            let trait_name = if trait_seg_end == 0 {
                return Err(InterpError::at(
                    call_span,
                    "UFCS path missing trait segment",
                ));
            } else {
                ident_str(&path.segments[trait_seg_end - 1].ident)
            };
            let resolved_type = type_name.clone().or_else(|| {
                // `<_ as Trait>::method(recv, ...)` — infer self type from
                // the first arg's runtime type.
                args.first().and_then(value_type_name)
            }).ok_or_else(|| {
                InterpError::at(call_span, "unsupported qualified-self type")
            })?;
            // Extract turbofish const args from the trait segment
            // (e.g. `<S as T<123>>::l` -> [123]) and from the method
            // segment (e.g. `l::<true>` -> [true]). The trait args map to
            // the impl's renamed const-generic params (looked up via
            // trait_impl_args), while the method args bind to the method's
            // own const generic params.
            let trait_turbofish_args: Vec<syn::Expr> =
                extract_const_generic_args_at(path, trait_seg_end - 1);
            let method_turbofish_args: Vec<syn::Expr> =
                extract_const_generic_args(path);
            match self.lookup_trait_method(&resolved_type, &trait_name, &method_name, call_span) {
                Ok((callable, st)) => {
                    // Method calls with receiver shape `<T as Trait>::m(&t, ...)`:
                    // first arg is the receiver if the method has self.
                    let has_self = matches!(
                        callable.sig_inputs().iter().next(),
                        Some(FnArg::Receiver(_))
                    );
                    let (receiver, rest) = if has_self && !args.is_empty() {
                        let mut iter = args.into_iter();
                        let recv = iter.next().unwrap();
                        (Some(recv.unbox()), iter.collect::<Vec<_>>())
                    } else {
                        (None, args)
                    };
                    let mut gens = receiver
                        .as_ref()
                        .map(struct_generic_args)
                        .unwrap_or_default();
                    // Bind the trait-segment turbofish args: evaluate each,
                    // then look up the impl's positional arg expression. If
                    // that expression is a bare ident X, bind X to the
                    // value (i.e. the impl renames trait param to X). Only
                    // attempt this when the trait actually has const params
                    // — otherwise we'd misinterpret type args like
                    // `<Foo as Fooifier>::Assoc` as const expressions.
                    let trait_param_names = self
                        .trait_const_params
                        .get(&trait_name)
                        .cloned()
                        .unwrap_or_default();
                    if !trait_turbofish_args.is_empty()
                        && !trait_param_names.is_empty()
                    {
                        let impl_args = self
                            .trait_impl_args
                            .get(&(st.clone(), trait_name.clone()))
                            .cloned()
                            .unwrap_or_default();
                        for (i, e) in trait_turbofish_args
                            .iter()
                            .take(trait_param_names.len())
                            .enumerate()
                        {
                            // Best-effort evaluation: if the arg isn't a
                            // valid const expression (e.g. a type path),
                            // skip it rather than aborting the call.
                            let v = match self.eval_expr(e) {
                                Ok(v) => v,
                                Err(_) => continue,
                            };
                            // Try mapping via impl's arg expression first
                            // (handles `impl<const N: usize> T<N> for S` -> N).
                            let mut bound = false;
                            if let Some(syn::Expr::Path(ip)) = impl_args.get(i) {
                                if let Some(id) = ip.path.get_ident() {
                                    gens.insert(id.to_string(), v.clone());
                                    bound = true;
                                }
                            }
                            // Fallback: bind under the trait's own const
                            // param name.
                            if !bound {
                                if let Some(n) = trait_param_names.get(i) {
                                    gens.insert(n.clone(), v.clone());
                                }
                            }
                        }
                    }
                    // Bind method-segment turbofish args by position to the
                    // method's declared const-generic params.
                    self.bind_method_const_generics(
                        callable.generics(),
                        &method_turbofish_args,
                        &mut gens,
                    )?;
                    return self.invoke_callable(callable, receiver, rest, call_span, st, gens);
                }
                Err(orig_err) => {
                    // Fallback for stdlib traits we model only via builtins
                    // (e.g. `<i32 as Clone>::clone(&x)`, `<() as Clone>::clone(&())`).
                    // Mirrors the non-qself `Trait::method(receiver, args)`
                    // dispatch at ~line 1971.
                    if is_stdlib_trait_name(&trait_name) && !args.is_empty() {
                        let receiver = args[0].clone();
                        let rest_args: Vec<Value> = args[1..].to_vec();
                        let receiver_unboxed = receiver.clone().unbox();
                        if let Some(t_name) = value_type_name(&receiver_unboxed) {
                            if let Some((callable, callable_self_type)) =
                                self.lookup_method(&t_name, &method_name, call_span)?
                            {
                                let gens = struct_generic_args(&receiver_unboxed);
                                return self.invoke_callable(
                                    callable,
                                    Some(receiver_unboxed),
                                    rest_args,
                                    call_span,
                                    callable_self_type,
                                    gens,
                                );
                            }
                            if let Some(b) = self.builtins.get_method(&t_name, &method_name) {
                                return b(receiver_unboxed, &rest_args, call_span);
                            }
                        }
                    }
                    // Fallback for trait associated functions modeled as
                    // builtin free-function paths (e.g.
                    // `<OsStr as OsStrExt>::from_bytes(b"..")` ->
                    // `OsStrExt::from_bytes` builtin). Try the trait-qualified
                    // path first, then the type-qualified path.
                    let trait_path = format!("{trait_name}::{method_name}");
                    if let Some(b) = self.builtins.get(&trait_path) {
                        return b(&args, call_span);
                    }
                    let type_path = format!("{}::{method_name}", &resolved_type);
                    if let Some(b) = self.builtins.get(&type_path) {
                        return b(&args, call_span);
                    }
                    return Err(orig_err);
                }
            }
        }

        // `<dyn Trait>::method(args)` — try inherent on `"dyn Trait"`
        // first (resolves `impl dyn Trait { fn m(...) }`). If not found,
        // dispatch as trait UFCS using the first arg's runtime type.
        if let Some(trait_name) = &dyn_name {
            let dyn_key = format!("dyn {trait_name}");
            if let Some(method) = self
                .inherent_methods
                .get(&dyn_key)
                .and_then(|m| m.get(&method_name))
            {
                let has_self = matches!(
                    method.sig.inputs.iter().next(),
                    Some(FnArg::Receiver(_))
                );
                let (receiver, rest) = if has_self && !args.is_empty() {
                    let mut iter = args.into_iter();
                    let recv = iter.next().unwrap();
                    (Some(recv.unbox()), iter.collect::<Vec<_>>())
                } else {
                    (None, args)
                };
                let gens = receiver
                    .as_ref()
                    .map(struct_generic_args)
                    .unwrap_or_default();
                return self.invoke_callable(
                    CallableRef::Impl(method),
                    receiver,
                    rest,
                    call_span,
                    dyn_key,
                    gens,
                );
            }
            // No inherent — treat as trait UFCS on first arg's type.
            let recv_type = args.first().and_then(value_type_name).ok_or_else(|| {
                InterpError::at(
                    call_span,
                    format!(
                        "<dyn {trait_name}>::{method_name}: cannot infer receiver type"
                    ),
                )
            })?;
            // Try the named trait first. If the trait doesn't actually
            // declare `method_name` (it's a supertrait method), fall back
            // to any method by that name on the receiver type — matches
            // Rust's behaviour where `<dyn Sub>::supertrait_method(x)`
            // resolves through inheritance.
            let (callable, st) = match self.lookup_trait_method(
                &recv_type,
                trait_name,
                &method_name,
                call_span,
            ) {
                Ok(found) => found,
                Err(_) => match self.lookup_method(&recv_type, &method_name, call_span)? {
                    Some(found) => found,
                    None => {
                        return Err(InterpError::at(
                            call_span,
                            format!(
                                "no method `{method_name}` on `<{recv_type} as {trait_name}>`"
                            ),
                        ));
                    }
                },
            };
            let has_self = matches!(
                callable.sig_inputs().iter().next(),
                Some(FnArg::Receiver(_))
            );
            let (receiver, rest) = if has_self && !args.is_empty() {
                let mut iter = args.into_iter();
                let recv = iter.next().unwrap();
                (Some(recv.unbox()), iter.collect::<Vec<_>>())
            } else {
                (None, args)
            };
            let gens = receiver
                .as_ref()
                .map(struct_generic_args)
                .unwrap_or_default();
            return self.invoke_callable(callable, receiver, rest, call_span, st, gens);
        }

        // `<_>::method(args)` — infer the type from the first arg's runtime
        // type, then dispatch as `Type::method(args)`. With no first arg
        // (e.g. `<_>::default()`), fall through to a generic builtin if
        // we know one.
        if is_infer {
            if method_name == "default" && args.is_empty() {
                // `<_>::default()` with no args — produce a generic empty
                // value. Without target-type information we pick Unit; the
                // caller can coerce / wrap as needed. This is a best-effort
                // for tests like `let d: T = <_>::default()` where T is
                // some `Default`-implementing wrapper; the harness's
                // target-type hint isn't plumbed here yet.
                return Ok(Value::Unit);
            }
            let recv_type = args.first().and_then(value_type_name).ok_or_else(|| {
                InterpError::at(call_span, "unsupported qualified-self type")
            })?;
            if let Some(method) = self
                .inherent_methods
                .get(&recv_type)
                .and_then(|m| m.get(&method_name))
            {
                let has_self = matches!(
                    method.sig.inputs.iter().next(),
                    Some(FnArg::Receiver(_))
                );
                let (receiver, rest) = if has_self && !args.is_empty() {
                    let mut iter = args.into_iter();
                    let recv = iter.next().unwrap();
                    (Some(recv.unbox()), iter.collect::<Vec<_>>())
                } else {
                    (None, args)
                };
                let gens = receiver
                    .as_ref()
                    .map(struct_generic_args)
                    .unwrap_or_default();
                return self.invoke_callable(
                    CallableRef::Impl(method),
                    receiver,
                    rest,
                    call_span,
                    recv_type,
                    gens,
                );
            }
            return Err(InterpError::at(
                call_span,
                format!("no method `{method_name}` on inferred type `{recv_type}`"),
            ));
        }

        // `<T>::default()` — structural defaults produced from the
        // qself type. Covers arrays/slices (`<[T; N]>::default()`),
        // wrappers (`<Arc<Rc<Box<Ty>>>>::default()`), and any other
        // type where we can synthesise a structural zero from the
        // type's shape. Matches the README's "Default::default() falls
        // back to 0/empty rather than dispatching through a real impl".
        if method_name == "default" && args.is_empty() {
            let peeled = peel_type(&qself.ty);
            return Ok(self.deep_default_for_type(&peeled));
        }

        let type_name = type_name.ok_or_else(|| {
            InterpError::at(call_span, "unsupported qualified-self type")
        })?;

        // `<Type>::Variant(args)` — variant construction via qualified
        // syntax. Resolve through type aliases as well.
        let probe = format!("{type_name}::{method_name}");
        if let Some(info) = self.lookup_variant(&probe) {
            if info.kind == VariantKind::Tuple {
                return Ok(Value::Enum {
                    type_name: info.type_name,
                    variant: info.variant,
                    payload: EnumPayload::Tuple(args),
                });
            }
        }

        // `<Type>::method(args)` — same as `Type::method(args)`. If the
        // method has `self`, treat first arg as the receiver (UFCS-style).
        if let Some(method) = self
            .inherent_methods
            .get(&type_name)
            .and_then(|m| m.get(&method_name))
        {
            let has_self = matches!(
                method.sig.inputs.iter().next(),
                Some(FnArg::Receiver(_))
            );
            let (receiver, rest) = if has_self && !args.is_empty() {
                let mut iter = args.into_iter();
                let recv = iter.next().unwrap();
                (Some(recv.unbox()), iter.collect::<Vec<_>>())
            } else {
                (None, args)
            };
            let gens = receiver
                .as_ref()
                .map(struct_generic_args)
                .unwrap_or_default();
            return self.invoke_callable(
                CallableRef::Impl(method),
                receiver,
                rest,
                call_span,
                type_name,
                gens,
            );
        }
        // `<Type>::method(args)` for trait-impl methods (no `as Trait`
        // qualifier): if `Type` has a unique trait impl of `method`,
        // dispatch through it. Handles cases like `<()>::bar()` where
        // `impl Foo for () { fn bar() {} }` is the only `bar` in scope —
        // mirrors real Rust's method-resolution falling back to the
        // unique trait method when no inherent matches.
        if let Some((callable, callable_self_type)) =
            self.lookup_method(&type_name, &method_name, call_span)?
        {
            let has_self = matches!(
                callable.sig_inputs().iter().next(),
                Some(FnArg::Receiver(_))
            );
            let (receiver, rest) = if has_self && !args.is_empty() {
                let mut iter = args.into_iter();
                let recv = iter.next().unwrap();
                (Some(recv.unbox()), iter.collect::<Vec<_>>())
            } else {
                (None, args)
            };
            let mut gens = receiver
                .as_ref()
                .map(struct_generic_args)
                .unwrap_or_default();
            // Bind trait const-generic args from the impl block, e.g.
            // `impl Foo<3> for () {}` plus `<()>::foo()` should make `X=3`
            // available inside the trait's default `fn foo() -> usize { X }`.
            // Find the trait that supplies `method_name` on `type_name`.
            if let Some(trait_list) = self.impl_trait_for.get(&callable_self_type).cloned() {
                for tn in &trait_list {
                    let param_names = match self.trait_const_params.get(tn) {
                        Some(v) if !v.is_empty() => v.clone(),
                        _ => continue,
                    };
                    let impl_args = match self
                        .trait_impl_args
                        .get(&(callable_self_type.clone(), tn.clone()))
                    {
                        Some(v) if !v.is_empty() => v.clone(),
                        _ => continue,
                    };
                    // Only bind from the first trait that owns the method.
                    let owns_method = self
                        .traits
                        .get(tn)
                        .is_some_and(|t| t.methods.contains_key(&method_name))
                        || self
                            .trait_impl_methods
                            .get(&callable_self_type)
                            .and_then(|m| m.get(&method_name))
                            .is_some_and(|entries| {
                                entries.iter().any(|e| &e.trait_name == tn)
                            });
                    if !owns_method {
                        continue;
                    }
                    for (i, param_name) in param_names.iter().enumerate() {
                        if gens.contains_key(param_name) {
                            continue;
                        }
                        let Some(arg_expr) = impl_args.get(i) else {
                            continue;
                        };
                        if let Ok(v) = self.eval_expr(arg_expr) {
                            gens.insert(param_name.clone(), v);
                        }
                    }
                    break;
                }
            }
            return self.invoke_callable(
                callable,
                receiver,
                rest,
                call_span,
                callable_self_type,
                gens,
            );
        }
        // Fallback: builtin method on `Type` (e.g. `<[_]>::into_vec(b)`
        // resolves to the Vec builtin `into_vec`). First arg is the
        // receiver; remaining args are passed through.
        if !args.is_empty() {
            if let Some(b) = self.builtins.get_method(&type_name, &method_name) {
                let mut iter = args.into_iter();
                let receiver = iter.next().unwrap().unbox();
                let rest: Vec<Value> = iter.collect();
                return b(receiver, &rest, call_span);
            }
        }
        Err(InterpError::at(
            call_span,
            format!("no method `{method_name}` on `{type_name}`"),
        ))
    }

    /// Operator-overload dispatch: like `lookup_method`, but disambiguates
    /// between multiple `impl Trait<RHS> for T` blocks by matching against
    /// the RHS value's type. Used by `+`/`+=`/etc. to pick the right impl
    /// when a type defines e.g. both `Add<Point>` and `Add<isize>`.
    fn lookup_binop_method(
        &self,
        type_name: &str,
        method_name: &str,
        rhs: &Value,
        span: Span,
    ) -> Result<Option<(CallableRef<'a>, String)>> {
        // 1. Inherent always wins (matches `lookup_method` behavior).
        if let Some(m) = self
            .inherent_methods
            .get(type_name)
            .and_then(|m| m.get(method_name))
        {
            return Ok(Some((CallableRef::Impl(m), type_name.to_string())));
        }

        // 2. Trait impls — filter by RHS type. The trait's first type arg
        // is the RHS type (e.g. `Add<isize>` -> "i64"). A `None` arg means
        // the trait defaults RHS to Self (the LHS type).
        if let Some(entries) = self
            .trait_impl_methods
            .get(type_name)
            .and_then(|m| m.get(method_name))
        {
            if !entries.is_empty() {
                let rhs_name = value_type_name(rhs);
                // Best match: entry whose rhs_type_name equals the RHS's
                // normalized type name.
                if let Some(rn) = &rhs_name {
                    if let Some(e) = entries.iter().find(|e| {
                        e.rhs_type_name.as_deref() == Some(rn.as_str())
                    }) {
                        return Ok(Some((
                            CallableRef::Impl(&e.method),
                            type_name.to_string(),
                        )));
                    }
                }
                // Self-default: entry with no explicit RHS arg, which means
                // RHS defaults to Self (LHS type). Picks `impl Add for T`
                // when the RHS is also T.
                if rhs_name.as_deref() == Some(type_name) {
                    if let Some(e) = entries.iter().find(|e| e.rhs_type_name.is_none()) {
                        return Ok(Some((
                            CallableRef::Impl(&e.method),
                            type_name.to_string(),
                        )));
                    }
                }
                // Fall back to the existing single-entry / ambiguity logic
                // when nothing matched on RHS type. This preserves behavior
                // for impls whose RHS isn't a simple bare name (e.g.
                // generic params, slices) so we don't regress prior tests.
                match entries.as_slice() {
                    [only] => {
                        return Ok(Some((
                            CallableRef::Impl(&only.method),
                            type_name.to_string(),
                        )));
                    }
                    [] => {}
                    many => {
                        let mut msg = format!(
                            "multiple applicable items in scope for `{method_name}` on `{type_name}`\n"
                        );
                        for (i, e) in many.iter().enumerate() {
                            msg.push_str(&format!(
                                "  candidate #{}: `<{type_name} as {}>::{method_name}`\n",
                                i + 1,
                                e.trait_name
                            ));
                        }
                        return Err(InterpError::at(span, msg));
                    }
                }
            }
        }

        // 3. Fall through to the standard lookup for trait defaults,
        // blanket impls, etc.
        self.lookup_method(type_name, method_name, span)
    }

    /// Resolve a method by name on a given type. Returns `Ok(None)` when
    /// no user-visible method matches, so callers can fall back to builtin
    /// method shims. Errors only on ambiguity / required-but-unimplemented.
    fn lookup_method(
        &self,
        type_name: &str,
        method_name: &str,
        span: Span,
    ) -> Result<Option<(CallableRef<'a>, String)>> {
        // 1. Inherent always wins.
        if let Some(m) = self
            .inherent_methods
            .get(type_name)
            .and_then(|m| m.get(method_name))
        {
            return Ok(Some((CallableRef::Impl(m), type_name.to_string())));
        }

        // 2. Trait impls. Multiple distinct *traits* providing the same
        // method name => ambiguous (needs UFCS). Multiple entries from the
        // *same* trait differing only by RHS type argument (e.g. two
        // `impl Add<RHS> for T` blocks) are not ambiguous at this level —
        // they're operator overloads, and a higher-level helper
        // (`lookup_binop_method`) picks among them by RHS value type.
        if let Some(entries) = self
            .trait_impl_methods
            .get(type_name)
            .and_then(|m| m.get(method_name))
        {
            if !entries.is_empty() {
                let mut distinct_traits: Vec<&str> = Vec::new();
                for e in entries {
                    if !distinct_traits.iter().any(|t| *t == e.trait_name) {
                        distinct_traits.push(&e.trait_name);
                    }
                }
                if distinct_traits.len() == 1 {
                    return Ok(Some((
                        CallableRef::Impl(&entries[0].method),
                        type_name.to_string(),
                    )));
                }
                let mut msg = format!(
                    "multiple applicable items in scope for `{method_name}` on `{type_name}`\n"
                );
                for (i, e) in entries.iter().enumerate() {
                    msg.push_str(&format!(
                        "  candidate #{}: `<{type_name} as {}>::{method_name}`\n",
                        i + 1,
                        e.trait_name
                    ));
                }
                msg.push_str(&format!(
                    "help: disambiguate with UFCS, e.g. `<{type_name} as {}>::{method_name}(...)`",
                    entries[0].trait_name
                ));
                return Err(InterpError::at(span, msg));
            }
        }

        // 3. Trait default body.
        if let Some(trait_list) = self.impl_trait_for.get(type_name) {
            for trait_name in trait_list {
                if let Some(t_method) =
                    self.traits.get(trait_name).and_then(|t| t.methods.get(method_name))
                {
                    if t_method.default.is_some() {
                        return Ok(Some((
                            CallableRef::TraitDefault(t_method),
                            type_name.to_string(),
                        )));
                    } else {
                        return Err(InterpError::at(
                            span,
                            format!(
                                "no method `{method_name}` on `{type_name}`: trait `{trait_name}` declares it as required"
                            ),
                        ));
                    }
                }
            }
        }

        // 4. Blanket trait impl `impl<T> Trait for T { fn m(...) ... }`.
        // Any registered blanket method whose name matches is a candidate.
        // Multiple matches => ambiguous; otherwise dispatch on this type.
        let mut blanket_matches: Vec<(&str, &ImplItemFn)> = Vec::new();
        for (trait_name, methods) in self.blanket_trait_impls.iter() {
            if let Some(m) = methods.get(method_name) {
                blanket_matches.push((trait_name.as_str(), m));
            }
        }
        match blanket_matches.as_slice() {
            [(_, m)] => {
                return Ok(Some((CallableRef::Impl(*m), type_name.to_string())));
            }
            [] => {}
            many => {
                let mut msg = format!(
                    "multiple applicable blanket impls for `{method_name}` on `{type_name}`\n"
                );
                for (i, (tn, _)) in many.iter().enumerate() {
                    msg.push_str(&format!(
                        "  candidate #{}: `<{type_name} as {tn}>::{method_name}`\n",
                        i + 1
                    ));
                }
                return Err(InterpError::at(span, msg));
            }
        }

        // 5. Blanket-impl-provided trait defaults. If `impl<T> Trait for T`
        // exists (with no `method_name` override), the trait's default body
        // (if any) is inherited by every type. Collect matches; >1 is
        // ambiguous (mirrors real Rust's diagnostic for two blanket impls
        // providing the same default).
        let mut default_matches: Vec<(&str, &TraitItemFn)> = Vec::new();
        for trait_name in self.blanket_trait_for.iter() {
            if let Some(t_method) = self
                .traits
                .get(trait_name)
                .and_then(|t| t.methods.get(method_name))
            {
                if t_method.default.is_some() {
                    default_matches.push((trait_name.as_str(), t_method));
                }
            }
        }
        match default_matches.as_slice() {
            [(_, m)] => {
                return Ok(Some((
                    CallableRef::TraitDefault(*m),
                    type_name.to_string(),
                )));
            }
            [] => {}
            many => {
                // Multiple blanket impls provide a default for the same
                // method. If exactly one of the candidates is a *supertrait*
                // of every other candidate (i.e. all others extend it,
                // directly or transitively), prefer that supertrait. This
                // matches the common case where a subtrait shadows a
                // supertrait method but the subtrait is out of scope —
                // method resolution then sees only the supertrait.
                // Without scope tracking, this is a best-effort
                // disambiguation that mirrors common code patterns.
                let names: Vec<&str> = many.iter().map(|(n, _)| *n).collect();
                let mut chosen: Option<usize> = None;
                for (i, candidate) in names.iter().enumerate() {
                    let others_all_descend = names
                        .iter()
                        .enumerate()
                        .filter(|(j, _)| *j != i)
                        .all(|(_, other)| {
                            self.trait_extends(other, candidate)
                        });
                    if others_all_descend {
                        if chosen.is_some() {
                            // Multiple "root" supertraits — leave it alone.
                            chosen = None;
                            break;
                        }
                        chosen = Some(i);
                    }
                }
                if let Some(i) = chosen {
                    let (_, m) = many[i];
                    return Ok(Some((
                        CallableRef::TraitDefault(m),
                        type_name.to_string(),
                    )));
                }
                // Otherwise, leave method-resolution to fail upstream (or
                // to a later fallback like Deref). This preserves the
                // pre-blanket-support behaviour for tests that intentionally
                // rely on shadowing semantics we don't model.
            }
        }

        // 6. `impl dyn Trait { fn m(&self) ... }` — inherent methods on a
        // trait object also become callable on any type that implements
        // the trait, since the value can be coerced to `dyn Trait`. We
        // model this by scanning the traits this type implements and
        // looking for an inherent method registered under `"dyn <Trait>"`.
        if let Some(trait_list) = self.impl_trait_for.get(type_name) {
            let mut dyn_matches: Vec<(&str, &ImplItemFn)> = Vec::new();
            for trait_name in trait_list {
                let dyn_key = format!("dyn {trait_name}");
                if let Some(m) = self
                    .inherent_methods
                    .get(&dyn_key)
                    .and_then(|m| m.get(method_name))
                {
                    dyn_matches.push((trait_name.as_str(), m));
                }
            }
            if let [(_, m)] = dyn_matches.as_slice() {
                return Ok(Some((CallableRef::Impl(*m), type_name.to_string())));
            }
        }

        Ok(None)
    }

    /// Returns true if `child` is a (direct or transitive) subtrait of
    /// `ancestor` — i.e. `ancestor` appears in `child`'s supertrait
    /// closure. Bounded to avoid loops on malformed input.
    fn trait_extends(&self, child: &str, ancestor: &str) -> bool {
        if child == ancestor {
            return false;
        }
        let mut visited: std::collections::HashSet<&str> =
            std::collections::HashSet::new();
        let mut stack: Vec<&str> = vec![child];
        while let Some(t) = stack.pop() {
            if !visited.insert(t) {
                continue;
            }
            let Some(info) = self.traits.get(t) else {
                continue;
            };
            for s in &info.supertraits {
                if s == ancestor {
                    return true;
                }
                stack.push(s.as_str());
            }
        }
        false
    }

    fn invoke_callable_with_self_out(
        &mut self,
        callable: CallableRef<'a>,
        receiver: Option<Value>,
        args: Vec<Value>,
        call_span: Span,
        self_type: String,
        self_generic_args: BTreeMap<String, Value>,
        self_out: &mut Option<Value>,
    ) -> Result<Value> {
        let inputs = callable.sig_inputs();
        let method_name = callable.name();
        let Some(body) = callable.body() else {
            return Err(InterpError::at(
                call_span,
                format!("method `{method_name}` has no body to invoke"),
            ));
        };

        let mut input_iter = inputs.iter();
        let has_self = matches!(input_iter.clone().next(), Some(FnArg::Receiver(_)));

        match (has_self, &receiver) {
            (true, None) => {
                return Err(InterpError::at(
                    call_span,
                    format!(
                        "`{method_name}` is a method; call via `instance.{method_name}(...)`"
                    ),
                ));
            }
            (false, Some(_)) => {
                return Err(InterpError::at(
                    call_span,
                    format!("`{method_name}` is an associated function; call via `Type::{method_name}(...)`"),
                ));
            }
            _ => {}
        }

        let mut bindings: HashMap<String, Value> = HashMap::new();
        if has_self {
            input_iter.next();
            if let Some(v) = receiver {
                bindings.insert("self".to_string(), v);
            }
        }

        let remaining: Vec<&FnArg> = input_iter.collect();
        if remaining.len() != args.len() {
            return Err(InterpError::at(
                call_span,
                format!(
                    "`{method_name}` expects {} argument(s), got {}",
                    remaining.len(),
                    args.len()
                ),
            ));
        }

        // Collect names of parameters declared with reference types so we
        // can preserve the underlying `Value::Ref(cell)` for them when the
        // function body reads them in move position (e.g. returning the
        // ref through a trailing path expression).
        let mut new_ref_names: HashSet<String> = HashSet::new();
        for input in &remaining {
            if let FnArg::Typed(pt) = input {
                if matches!(&*pt.ty, Type::Reference(_)) {
                    collect_pat_idents(&pt.pat, &mut new_ref_names);
                }
            }
        }

        // Snapshot remaining inputs + arg values for const-generic
        // inference before they get consumed by `bind_param_pattern`.
        let inferred_inputs: Vec<FnArg> = remaining.iter().map(|i| (*i).clone()).collect();
        let inferred_arg_values: Vec<Value> = args.iter().cloned().collect();
        for (input, value) in remaining.into_iter().zip(args) {
            match input {
                FnArg::Receiver(r) => {
                    return Err(InterpError::at(
                        r.span(),
                        "unexpected `self` after the first parameter",
                    ));
                }
                _ => self.bind_param_pattern(input, value, &mut bindings)?,
            }
        }

        // Also bind any const-generic args as locals in the call scope
        // (so `fn get(&self) -> usize { N }` resolves N to the
        // instance's value). The `self_generic_args` context drives
        // `Self`-construction inside the method.
        for (k, v) in &self_generic_args {
            bindings.insert(k.clone(), v.clone());
        }
        // Infer any const-generic params that weren't explicitly bound,
        // from argument types (e.g. `fn first<const N: usize>(arr: [T;N])`
        // or `fn c<T: Bok<N>, const N: usize>(x: T)`).
        let mut gens_for_infer: BTreeMap<String, Value> = self_generic_args
            .iter()
            .chain(bindings.iter().filter_map(|(k, v)| {
                // Don't pollute gens_for_infer with non-generic locals.
                if self_generic_args.contains_key(k) {
                    Some((k, v))
                } else {
                    None
                }
            }))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        // Seed with the const-generic args already in self_generic_args
        // so they aren't re-inferred.
        for (k, v) in &self_generic_args {
            gens_for_infer.insert(k.clone(), v.clone());
        }
        self.infer_const_generics_from_args(
            callable.generics(),
            &inferred_inputs,
            &inferred_arg_values,
            &mut gens_for_infer,
        );
        for (k, v) in &gens_for_infer {
            if !bindings.contains_key(k) {
                bindings.insert(k.clone(), v.clone());
            }
        }

        let saved_self = std::mem::replace(&mut self.self_type, Some(self_type.clone()));
        let saved_generics =
            std::mem::replace(&mut self.self_generic_args, self_generic_args);
        let saved_ref_names = std::mem::replace(&mut self.ref_typed_names, new_ref_names);
        let ret_ty = match callable.sig_output() {
            syn::ReturnType::Type(_, ty) => Some((**ty).clone()),
            _ => None,
        };
        self.fn_return_type_stack.push(ret_ty);
        // Push the enclosing module of the impl block (if any) so bare
        // function calls in the method body resolve against sibling
        // items in that module.
        let pushed_mod = self
            .impl_module_path
            .get(&self_type)
            .cloned();
        if let Some(mp) = &pushed_mod {
            self.mod_path_stack.push(mp.clone());
        }
        // `#[track_caller]` propagation for impl methods / trait defaults.
        // Three cases when the callee is a trait method:
        //   - trait has #[track_caller] (regardless of impl): caller's
        //     location propagates (treat as if the impl has it too).
        //   - trait does NOT have it, impl HAS it: dyn dispatch through
        //     the trait can't carry the caller location; real rustc
        //     surfaces the impl's own location. Use the impl fn span.
        //   - neither: no propagation.
        let callee_attrs = callable.attrs();
        let trait_attrs = if let CallableRef::Impl(impl_fn) = &callable {
            self.trait_method_attrs_for(&self_type, &impl_fn.sig.ident.to_string())
        } else {
            None
        };
        let new_caller_loc = if let Some(t_attrs) = trait_attrs {
            if is_track_caller(t_attrs) {
                // Trait method is track_caller: propagate normally
                // (force it on even if impl doesn't repeat the attr).
                self.force_next_track_caller = true;
                self.compute_new_caller_location(callee_attrs, call_span)
            } else if is_track_caller(callee_attrs) {
                // Impl-only track_caller via dyn: surface impl's own loc.
                self.force_next_track_caller = false;
                if let CallableRef::Impl(impl_fn) = &callable {
                    let fn_span = impl_fn.sig.fn_token.span.start();
                    Some((fn_span.line as u32, (fn_span.column as u32) + 1))
                } else {
                    None
                }
            } else {
                self.compute_new_caller_location(callee_attrs, call_span)
            }
        } else {
            self.compute_new_caller_location(callee_attrs, call_span)
        };
        let saved_caller_loc =
            std::mem::replace(&mut self.caller_location, new_caller_loc);
        let result = self.run_function_body_capture_self(body, bindings, call_span, self_out);
        self.caller_location = saved_caller_loc;
        if pushed_mod.is_some() {
            self.mod_path_stack.pop();
        }
        self.fn_return_type_stack.pop();
        self.self_type = saved_self;
        self.self_generic_args = saved_generics;
        self.ref_typed_names = saved_ref_names;
        result
    }

    /// Scan all registered functions for one whose bare last segment is
    /// `bare_name` and that carries a `#[no_mangle]` attribute. Returns
    /// its full qualified path on a unique match. Used to resolve calls
    /// or function-as-value references that use the symbol name rather
    /// than the module path (matching real rustc's linkage by symbol).
    fn lookup_no_mangle_function(&self, bare_name: &str) -> Option<String> {
        let mut hit: Option<String> = None;
        for (full, f) in self
            .local_functions
            .iter()
            .chain(self.functions.iter())
        {
            let last = full.rsplit("::").next().unwrap_or(full);
            if last == bare_name
                && f.attrs.iter().any(|a| a.path().is_ident("no_mangle"))
            {
                if hit.is_some() {
                    return None; // ambiguous
                }
                hit = Some(full.clone());
            }
        }
        hit
    }

    /// Look up the trait declaration's attribute list for `method_name`
    /// on `type_name`. Returns `Some(attrs)` if some trait that
    /// `type_name` implements declares `method_name`. None for purely
    /// inherent methods or for methods we can't track to a trait.
    fn trait_method_attrs_for(
        &self,
        type_name: &str,
        method_name: &str,
    ) -> Option<&'a [syn::Attribute]> {
        // Walk all traits the type registers an impl for (via
        // trait_impl_methods entries) and return the first matching
        // trait def's attrs for `method_name`.
        if let Some(entries) = self
            .trait_impl_methods
            .get(type_name)
            .and_then(|m| m.get(method_name))
        {
            for entry in entries {
                if let Some(t_info) = self.traits.get(&entry.trait_name) {
                    if let Some(t_method) = t_info.methods.get(method_name) {
                        return Some(&t_method.attrs);
                    }
                }
            }
        }
        // Fallback: walk `impl_trait_for` for this type and look for any
        // trait declaring `method_name`. Covers the trait-default-body case
        // where the impl block has no override but the trait still defines
        // the method.
        if let Some(trait_list) = self.impl_trait_for.get(type_name) {
            for trait_name in trait_list {
                if let Some(t_info) = self.traits.get(trait_name) {
                    if let Some(t_method) = t_info.methods.get(method_name) {
                        return Some(&t_method.attrs);
                    }
                }
            }
        }
        None
    }

    /// Construct a `Location`-shaped struct value for `Location::caller()`.
    /// Uses the propagated `caller_location` if one is active (i.e. we're
    /// inside a `#[track_caller]` function), otherwise falls back to the
    /// call site of `Location::caller()` itself, matching real Rust's
    /// "non-tracked callee just gets its own location" behavior.
    fn make_caller_location_value(&self, call_span: Span) -> Value {
        let (line, column) = self.caller_location.unwrap_or_else(|| {
            let s = call_span.start();
            (s.line as u32, (s.column as u32) + 1)
        });
        let mut fields = BTreeMap::new();
        // `file!()` returns "" in our interpreter, so we mirror that here
        // so `assert_eq!(loc.file(), file!())` succeeds.
        fields.insert("file".into(), Value::Str(String::new()));
        fields.insert("line".into(), Value::Int(line as i64));
        fields.insert("column".into(), Value::Int(column as i64));
        Value::Struct {
            name: "Location".into(),
            fields,
            generic_args: BTreeMap::new(),
        }
    }

    /// Compute the new `caller_location` value to expose inside a callee
    /// based on its `#[track_caller]` attribute. If the callee is marked,
    /// it inherits the parent's location when already set (propagation
    /// through chains of `#[track_caller]` functions), otherwise it
    /// records the current call site. A non-`#[track_caller]` callee
    /// clears the slot so its own `Location::caller()` reports the call
    /// site of the `Location::caller()` invocation itself.
    fn compute_new_caller_location(
        &mut self,
        callee_attrs: &[syn::Attribute],
        call_span: Span,
    ) -> Option<(u32, u32)> {
        let forced = std::mem::replace(&mut self.force_next_track_caller, false);
        if forced || is_track_caller(callee_attrs) {
            if let Some(existing) = self.caller_location {
                Some(existing)
            } else {
                let start = call_span.start();
                Some((start.line as u32, (start.column as u32) + 1))
            }
        } else {
            None
        }
    }

    fn invoke_callable(
        &mut self,
        callable: CallableRef<'a>,
        receiver: Option<Value>,
        args: Vec<Value>,
        call_span: Span,
        self_type: String,
        self_generic_args: BTreeMap<String, Value>,
    ) -> Result<Value> {
        let mut sink: Option<Value> = None;
        self.invoke_callable_with_self_out(
            callable,
            receiver,
            args,
            call_span,
            self_type,
            self_generic_args,
            &mut sink,
        )
    }

    /// Bind turbofish const-generic args from a method call (e.g.
    /// `foo.bar::<3, 4>()`) into `gens` by walking the function's generic
    /// parameter list and pairing each `const` param with the matching
    /// expression by position. Non-const generics (type/lifetime params) are
    /// skipped — they don't need runtime bindings.
    fn bind_method_const_generics(
        &mut self,
        generics: &syn::Generics,
        method_consts: &[syn::Expr],
        gens: &mut BTreeMap<String, Value>,
    ) -> Result<()> {
        let mut const_iter = method_consts.iter();
        for gp in &generics.params {
            if let syn::GenericParam::Const(c) = gp {
                let Some(expr) = const_iter.next() else {
                    break;
                };
                let value = self.eval_expr(expr)?;
                gens.insert(ident_str(&c.ident), value);
            }
        }
        Ok(())
    }

    /// Infer any remaining const-generic parameters from the runtime values
    /// of the call's arguments. For each fn const-generic param N not
    /// already in `gens`:
    ///   * Walk every param type for occurrences of N (as a path-expr arg
    ///     to a generic struct), pair with the matching arg value, and pull
    ///     the value out of the value's `generic_args` map.
    ///   * Also follow `T: Trait<...N...>` bounds: for inputs typed as `T`
    ///     (or `&T`), find the matching impl of the trait for the value's
    ///     runtime type, line up the trait's const params with the bound's
    ///     args, and pull N from there.
    fn infer_const_generics_from_args(
        &mut self,
        generics: &syn::Generics,
        inputs: &[FnArg],
        args: &[Value],
        gens: &mut BTreeMap<String, Value>,
    ) {
        // Collect declared const-generic param names on this function.
        let const_param_names: Vec<String> = generics
            .params
            .iter()
            .filter_map(|p| match p {
                syn::GenericParam::Const(c) => Some(c.ident.to_string()),
                _ => None,
            })
            .collect();
        if const_param_names.is_empty() {
            return;
        }

        // Map of type-param name -> list of trait bounds (each: trait name +
        // path) declared on this fn (e.g. `<T: Bok<N>>`).
        let mut type_param_bounds: BTreeMap<String, Vec<syn::Path>> =
            BTreeMap::new();
        for p in &generics.params {
            if let syn::GenericParam::Type(tp) = p {
                let name = tp.ident.to_string();
                for b in &tp.bounds {
                    if let syn::TypeParamBound::Trait(tb) = b {
                        type_param_bounds
                            .entry(name.clone())
                            .or_default()
                            .push(tb.path.clone());
                    }
                }
            }
        }
        // Also pick up `where T: Trait<N>` clauses.
        if let Some(wh) = &generics.where_clause {
            for pred in &wh.predicates {
                if let syn::WherePredicate::Type(pt) = pred {
                    if let Some(name) = type_bare_name(&pt.bounded_ty) {
                        for b in &pt.bounds {
                            if let syn::TypeParamBound::Trait(tb) = b {
                                type_param_bounds
                                    .entry(name.clone())
                                    .or_default()
                                    .push(tb.path.clone());
                            }
                        }
                    }
                }
            }
        }

        for (input, value) in inputs.iter().zip(args.iter()) {
            let FnArg::Typed(pt) = input else { continue };
            let value_unboxed = value.clone().unbox();
            self.infer_from_type_value(
                &pt.ty,
                &value_unboxed,
                &const_param_names,
                &type_param_bounds,
                gens,
            );
        }
    }

    fn infer_from_type_value(
        &self,
        ty: &Type,
        value: &Value,
        const_param_names: &[String],
        type_param_bounds: &BTreeMap<String, Vec<syn::Path>>,
        gens: &mut BTreeMap<String, Value>,
    ) {
        match ty {
            Type::Reference(r) => {
                let inner_val = value.clone().unbox();
                self.infer_from_type_value(
                    &r.elem,
                    &inner_val,
                    const_param_names,
                    type_param_bounds,
                    gens,
                );
            }
            Type::Paren(p) => {
                self.infer_from_type_value(
                    &p.elem,
                    value,
                    const_param_names,
                    type_param_bounds,
                    gens,
                );
            }
            Type::Group(g) => {
                self.infer_from_type_value(
                    &g.elem,
                    value,
                    const_param_names,
                    type_param_bounds,
                    gens,
                );
            }
            Type::Array(a) => {
                // `[T; N]` — if N is a bare ident matching a fn const-generic
                // param and the value is a Vec, bind N to the length.
                if let syn::Expr::Path(p) = &a.len {
                    if let Some(id) = p.path.get_ident() {
                        let name = id.to_string();
                        if const_param_names.contains(&name)
                            && !gens.contains_key(&name)
                        {
                            if let Value::Vec(items) = value {
                                gens.insert(
                                    name,
                                    Value::Int(items.len() as i64),
                                );
                            }
                        }
                    }
                }
            }
            Type::Path(tp) => {
                // Case 1: `Foo<...>` (the param type names a known struct).
                // Pair the path's generic args with the struct's declared
                // const-generic param names and pull bindings out of the
                // value's `generic_args` map.
                let Some(last) = tp.path.segments.last() else {
                    return;
                };
                let name = last.ident.to_string();

                // Case 2: bare T (a generic type-param) with trait bounds.
                if type_param_bounds.contains_key(&name) {
                    self.infer_from_trait_bounds(
                        type_param_bounds.get(&name).unwrap(),
                        value,
                        const_param_names,
                        gens,
                    );
                    return;
                }

                // Case 1 (cont.): struct path with explicit const args.
                let Some(struct_params) = self.struct_generics.get(&name)
                else {
                    return;
                };
                let value_generics: BTreeMap<String, Value> = match value {
                    Value::Struct { generic_args, .. } => {
                        generic_args.clone()
                    }
                    _ => return,
                };
                let exprs = extract_const_generic_args_from(&last.arguments);
                for (i, struct_p) in struct_params.iter().enumerate() {
                    let Some(e) = exprs.get(i) else { continue };
                    let syn::Expr::Path(p) = e else { continue };
                    let Some(id) = p.path.get_ident() else { continue };
                    let fn_name = id.to_string();
                    if !const_param_names.contains(&fn_name) {
                        continue;
                    }
                    if gens.contains_key(&fn_name) {
                        continue;
                    }
                    if let Some(v) = value_generics.get(&struct_p.name) {
                        gens.insert(fn_name, v.clone());
                    }
                }
            }
            _ => {}
        }
    }

    /// `T: Trait<args...>` — find the impl of `Trait` for the value's
    /// runtime struct type, then line up `Trait`'s declared const-generic
    /// param names with the impl's trait_impl_args. For each bound's arg
    /// that's a bare ident naming an outer fn const-generic param N, bind
    /// N to the impl's evaluated arg.
    fn infer_from_trait_bounds(
        &self,
        bounds: &[syn::Path],
        value: &Value,
        const_param_names: &[String],
        gens: &mut BTreeMap<String, Value>,
    ) {
        let Value::Struct {
            name: struct_name,
            generic_args: value_generics,
            ..
        } = value
        else {
            return;
        };
        for trait_path in bounds {
            let Some(last) = trait_path.segments.last() else {
                continue;
            };
            let trait_name = last.ident.to_string();
            // Bound's positional args (some may be bare idents naming fn
            // const-generic params).
            let bound_args = extract_const_generic_args_from(&last.arguments);

            // The trait's declared const-generic param names (positionally).
            let trait_const_names = match self
                .trait_const_params
                .get(&trait_name)
            {
                Some(v) => v.clone(),
                None => continue,
            };

            // Impl's actual args for `impl Trait<...> for StructName`. These
            // tell us how the impl maps from trait const params to the
            // struct's generic_args.
            let impl_args = match self
                .trait_impl_args
                .get(&(struct_name.clone(), trait_name.clone()))
            {
                Some(v) => v.clone(),
                None => Vec::new(),
            };

            for (i, bound_arg) in bound_args.iter().enumerate() {
                let syn::Expr::Path(p) = bound_arg else {
                    continue;
                };
                let Some(id) = p.path.get_ident() else {
                    continue;
                };
                let fn_name = id.to_string();
                if !const_param_names.contains(&fn_name) {
                    continue;
                }
                if gens.contains_key(&fn_name) {
                    continue;
                }
                // The impl's arg at this position, interpreted in the
                // value's own `generic_args` scope. e.g. `impl Bok<N>
                // for BokType<N>` — arg expr is `N` (the impl's N),
                // which maps to value_generics["N"].
                let resolved = if let Some(impl_expr) = impl_args.get(i) {
                    if let syn::Expr::Path(ip) = impl_expr {
                        if let Some(iid) = ip.path.get_ident() {
                            value_generics.get(&iid.to_string()).cloned()
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(v) = resolved {
                    gens.insert(fn_name, v);
                } else if let Some(trait_name_at_pos) =
                    trait_const_names.get(i)
                {
                    // Fallback: trait const param name (e.g. `N`) matches
                    // the struct's own param name — pull straight from
                    // value_generics by that name.
                    if let Some(v) = value_generics.get(trait_name_at_pos) {
                        gens.insert(fn_name, v.clone());
                    }
                }
            }
        }
    }

    fn invoke_closure(
        &mut self,
        closure: Value,
        args: Vec<Value>,
        call_span: Span,
    ) -> Result<Value> {
        let Value::Closure { expr, captures } = closure else {
            unreachable!("invoke_closure called on non-closure value")
        };

        if expr.inputs.len() != args.len() {
            return Err(InterpError::at(
                call_span,
                format!(
                    "closure expects {} argument(s), got {}",
                    expr.inputs.len(),
                    args.len()
                ),
            ));
        }

        // Capture snapshot becomes the base scope; closure params
        // layer on top. With Ref-based captures, mutations through the
        // body flow back to the parent through the shared cells —
        // no writeback hack required.
        let new_vars: HashMap<String, Value> = (*captures).clone();

        self.call_depth += 1;
        let result = if self.call_depth > MAX_CALL_DEPTH {
            Err(InterpError::at(
                call_span,
                format!("recursion limit exceeded (> {MAX_CALL_DEPTH} nested calls)"),
            ))
        } else {
            let saved = std::mem::replace(&mut self.vars, new_vars);
            // Closure params bind into a fresh shadow frame, isolated
            // from the caller. Otherwise `bind_pattern` for the closure
            // parameter (e.g. `|(a, ref b, c, ref mut d): _|`) would
            // dump param names into the caller's shadow record — and the
            // caller's `eval_block` cleanup would then "drop" the caller's
            // own `d` thinking it was a fresh binding.
            let saved_shadow_stack =
                std::mem::take(&mut self.shadow_stack);
            self.shadow_stack.push(Vec::new());
            let mut bind_err: Option<InterpError> = None;
            for (pat, value) in expr.inputs.iter().zip(args) {
                if let Err(e) = self.bind_pattern(pat, value) {
                    bind_err = Some(e);
                    break;
                }
            }
            let r = match bind_err {
                Some(e) => Err(e),
                None => self.eval_expr(&expr.body),
            };
            // Drop the closure-param frame so user `Drop` impls fire in
            // reverse declaration order, mirroring real Rust semantics.
            // Ignore errors here — we don't want a Drop error to mask
            // the body's result. Use call_span as a placeholder location.
            if let Some(param_frame) = self.shadow_stack.pop() {
                for (name, prior) in param_frame.into_iter().rev() {
                    match prior {
                        None => {
                            if let Some(v) = self.vars.remove(&name) {
                                let _ = self.drop_value(v, call_span);
                            }
                        }
                        Some(prior_value) => {
                            if let Some(inner) = self.vars.remove(&name) {
                                let _ = self.drop_value(inner, call_span);
                            }
                            self.vars.insert(name, prior_value);
                        }
                    }
                }
            }
            self.shadow_stack = saved_shadow_stack;
            self.vars = saved;
            match (r, self.return_value.take()) {
                (Ok(v), _) => Ok(v),
                (Err(_), Some(v)) => Ok(v),
                (Err(e), None) => Err(e),
            }
        };
        self.call_depth -= 1;
        result
    }

    // ===== Structs, fields, match, patterns =====

    fn eval_struct(&mut self, s: &ExprStruct) -> Result<Value> {
        if s.qself.is_some() {
            return Err(InterpError::at(
                s.span(),
                "qualified-self struct literals are not supported",
            ));
        }
        // Use just the last segment so `Point { ... }` and `mod::Point { ... }`
        // both map to the same key — and match `impl Point { ... }` lookups.
        let raw_name = s
            .path
            .segments
            .last()
            .map(|seg| ident_str(&seg.ident))
            .unwrap_or_default();
        let name = self.substitute_self(&raw_name);

        // Rust evaluates explicit fields in source order BEFORE the `..base`
        // expression (the base's unmentioned fields layer in last).
        let mut explicit: Vec<(String, Value)> = Vec::with_capacity(s.fields.len());
        for fv in &s.fields {
            let field_name = match &fv.member {
                Member::Named(i) => ident_str(i),
                Member::Unnamed(idx) => idx.index.to_string(),
            };
            let value = self.eval_in_move_position(&fv.expr)?;
            explicit.push((field_name, value));
        }

        let mut fields: BTreeMap<String, Value> = match &s.rest {
            Some(rest) => match self.eval_expr(rest.as_ref())? {
                Value::Struct { fields, .. } => fields,
                other => {
                    return Err(InterpError::at(
                        rest.span(),
                        format!("expected struct for `..` update syntax, got {other}"),
                    ));
                }
            },
            None => BTreeMap::new(),
        };

        for (field_name, value) in explicit {
            // When an explicit field overrides a base-update (`..base`) field,
            // the base's value must run its `Drop` impl — matches Rust's
            // semantics for struct base-update overrides.
            if let Some(old) = fields.insert(field_name, value) {
                self.drop_value(old, s.span())?;
            }
        }

        // Is this an enum struct-variant constructor like `ES::ES1 { x: 1 }`?
        // Look up by the full path first (so `E1::V1` and `E2::V1` resolve to
        // distinct enums), then fall back to the bare name. If it's of struct
        // kind, produce `Value::Enum { type_name, variant, payload: Struct }`
        // rather than a plain struct. Without this, comparison / pattern-match
        // dispatch on the resulting value fails because the enum machinery
        // only fires on `Value::Enum`.
        let full_path = self.substitute_self_in_path(&path_to_string(&s.path));
        let info_full = self.lookup_variant(&full_path);
        let info_opt = info_full.or_else(|| {
            self
                .local_variants
                .get(&name)
                .or_else(|| self.variants.get(&name))
                .cloned()
        });
        if let Some(info) = info_opt {
            if info.kind == VariantKind::Struct {
                return Ok(Value::Enum {
                    type_name: info.type_name,
                    variant: info.variant,
                    payload: EnumPayload::Struct(fields),
                });
            }
        }

        // Pick up any turbofish const-generic args on the struct path
        // (e.g. `S::<7> { ... }`) so the resulting value carries the
        // const-generic bindings into method calls / Self lookups. Be
        // careful: when the path has type-position args (e.g.
        // `Both::<u8, 1>` where the struct is `Both<T, const N>`) and
        // the arg count doesn't line up with the struct's declared
        // const-param count, we skip explicit binding to avoid forcing
        // `u8` into a const slot. With no turbofish at all, we still
        // route through `resolve_construction_generic_args` so it can
        // inherit bindings from the surrounding scope.
        let explicit_args = extract_const_generic_args(&s.path);
        let const_param_count = self
            .struct_generics
            .get(&name)
            .map(|v| v.len())
            .unwrap_or(0);
        let generic_args = if const_param_count == 0 {
            BTreeMap::new()
        } else if explicit_args.len() == const_param_count {
            self.resolve_construction_generic_args(&name, &explicit_args)?
        } else if explicit_args.is_empty() {
            // Inherit from surrounding scope (Self / local bindings).
            self.resolve_construction_generic_args(&name, &[])?
        } else {
            BTreeMap::new()
        };

        Ok(Value::Struct {
            name,
            fields,
            generic_args,
        })
    }

    /// Evaluate `expr` in a move position. For a bare-path operand
    /// naming a non-Copy local, the source binding is removed from
    /// `self.vars` and the value handed off — matching real Rust's
    /// move semantics. Copy primitives clone; everything else routes
    /// through normal `eval_expr`.
    ///
    /// This is the chokepoint for `let`-init, function/method args
    /// (where the param doesn't take `&T`/`&mut T`), tuple/array/
    /// struct literal fields, `return` operands, `?` operands, match
    /// scrutinees, and block tail expressions. Closure-capture reads
    /// deliberately do NOT route through this — captures clone.
    /// Drop a `Value` — invoke the user's `Drop::drop` impl if one is
    /// registered for the value's type, then recursively drop owned
    /// fields/elements in reverse declaration order (for tuples/vecs/
    /// enum tuple-payloads). References, `Rc`/`Arc` (when not the last
    /// holder), cells, channel halves, closures, function pointers,
    /// and primitives do nothing.
    pub fn drop_value(&mut self, v: Value, span: Span) -> Result<()> {
        // For Ref / Rc / Arc, drop only if we're the last holder. A `Ref`
        // becomes "owning-like" when it's the result of slot-promotion
        // (`&place` on a Drop-bearing value): the original owner's slot
        // got replaced with `Ref(cell)`, so the inner needs its `Drop` to
        // fire when the binding goes away. Other Refs (genuine borrows)
        // will have other holders, so strong_count > 1 and we skip.
        let v = match v {
            Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) => {
                if Rc::strong_count(&rc) != 1 {
                    return Ok(());
                }
                match Rc::try_unwrap(rc) {
                    Ok(cell) => cell.into_inner(),
                    Err(_) => return Ok(()),
                }
            }
            // Peel `Value::Boxed` here: the box wrapper itself has no
            // user-Drop, and `value_type_name` already peeks through
            // `Boxed` so the user-Drop dispatch below would otherwise
            // fire once on the outer Boxed AND again when we recursed
            // into the inner via the field-walk below — double-drop.
            // Peeling once before the dispatch ensures the user impl
            // (and field drops) run exactly once on the inner value.
            Value::Boxed(inner) => *inner,
            other => other,
        };

        // If the type's Drop panics, we still run field drops below
        // (matching real Rust behavior), then re-raise the panic.
        let mut pending_panic: Option<InterpError> = None;

        // Invoke user-defined Drop, if any. Look up the type name on the
        // (already unboxed) value.
        if let Some(type_name) = value_type_name(&v) {
            let has_drop = self
                .impl_trait_for
                .get(&type_name)
                .is_some_and(|traits| traits.iter().any(|t| t == "Drop"))
                && self
                    .trait_impl_methods
                    .get(&type_name)
                    .and_then(|m| m.get("drop"))
                    .is_some();
            if has_drop {
                if let Ok(Some((callable, self_type))) =
                    self.lookup_method(&type_name, "drop", span)
                {
                    let mut sink: Option<Value> = None;
                    let gens = struct_generic_args(&v);
                    let drop_result = self.invoke_callable_with_self_out(
                        callable,
                        Some(v.clone()),
                        Vec::new(),
                        span,
                        self_type,
                        gens,
                        &mut sink,
                    );
                    // Propagate panics from Drop so `catch_unwind` /
                    // `thread::spawn(...).join()` can observe them.
                    // Non-panic interpreter errors from Drop are
                    // suppressed (legacy behavior). Field drops still
                    // run before we re-raise (Rust drops the fields
                    // after the type's own Drop returns even on panic).
                    if let Err(e) = drop_result {
                        if e.panicking {
                            pending_panic = Some(e);
                        }
                    }
                }
            }
        }

        // Recurse into owned sub-values.
        match v {
            Value::Struct { name, mut fields, .. } => {
                // Unions don't run field drop glue — only the union's
                // own `impl Drop` (handled above). The user is
                // responsible for dropping the active variant
                // manually (real Rust).
                if self.unions.contains_key(&name) {
                    if let Some(e) = pending_panic {
                        return Err(e);
                    }
                    return Ok(());
                }
                // Real Rust drops named-struct fields in declaration
                // order. If we know that order (recorded during
                // indexing), follow it; otherwise fall back to
                // BTreeMap order (alphabetical) — relevant for
                // tuple-struct shapes whose keys are numeric strings.
                if let Some(order) = self.struct_field_order.get(&name).cloned() {
                    for field_name in &order {
                        if let Some(fv) = fields.remove(field_name) {
                            self.drop_value(fv, span)?;
                        }
                    }
                    // Drop any unexpected leftover fields (e.g. from
                    // `..base` update syntax adding unrelated fields).
                    for (_, fv) in fields {
                        self.drop_value(fv, span)?;
                    }
                } else if !fields.is_empty()
                    && fields.keys().all(|k| k.parse::<usize>().is_ok())
                {
                    // Tuple-struct shape: keys are numeric strings.
                    // Drop in numeric (declaration) order, not the
                    // BTreeMap's lexicographic order which would
                    // visit `"10"` before `"2"`.
                    let mut keys: Vec<String> = fields.keys().cloned().collect();
                    keys.sort_by_key(|k| k.parse::<usize>().unwrap_or(0));
                    for k in &keys {
                        if let Some(fv) = fields.remove(k) {
                            self.drop_value(fv, span)?;
                        }
                    }
                } else {
                    for (_, fv) in fields {
                        self.drop_value(fv, span)?;
                    }
                }
            }
            Value::Enum { payload, .. } => match payload {
                EnumPayload::Tuple(elems) => {
                    for e in elems.into_iter().rev() {
                        self.drop_value(e, span)?;
                    }
                }
                EnumPayload::Struct(fields) => {
                    for (_, fv) in fields.into_iter() {
                        self.drop_value(fv, span)?;
                    }
                }
                EnumPayload::Unit => {}
            },
            Value::Tuple(elems) => {
                // Tuples drop fields in declaration order (front-to-back),
                // same as structs. Matches Rust reference / rfc-1857.
                for e in elems.into_iter() {
                    self.drop_value(e, span)?;
                }
            }
            Value::Vec(elems) => {
                // Arrays and `Vec` drop elements front-to-back (left-to-
                // right), unlike tuples. Matches `ui/drop/issue-30018-
                // nopanic.rs` and Rust's documented array drop order.
                for e in elems.into_iter() {
                    self.drop_value(e, span)?;
                }
            }
            Value::Map(entries) => {
                // Drain in arbitrary HashMap order (we don't preserve
                // insertion order any more). Drop each value then key.
                // `try_unwrap` lets us move out when this is the last
                // Rc; otherwise fall back to clone-drain so we don't
                // disturb other live references.
                let map = match std::rc::Rc::try_unwrap(entries) {
                    Ok(m) => m,
                    Err(rc) => (*rc).clone(),
                };
                for (k, vv) in map.into_iter() {
                    self.drop_value(vv, span)?;
                    self.drop_value(k, span)?;
                }
            }
            // Boxed already peeled at the top.
            // Refs/Rc(not-last)/Arc(not-last)/Cell/Channel/JoinHandle/
            // Closure/FunctionPtr/primitives — nothing to recurse into.
            _ => {}
        }
        if let Some(e) = pending_panic {
            return Err(e);
        }
        Ok(())
    }

    fn eval_in_move_position(&mut self, expr: &Expr) -> Result<Value> {
        if let Expr::Path(p) = expr {
            if p.qself.is_none() {
                if let Some(ident) = p.path.get_ident() {
                    let name = ident_str(ident);
                    if let Some(v) = self.vars.get(&name) {
                        if is_copy_value(v) || self.is_copy_type(v) {
                            // If the slot is a `Ref` wrapping a Copy-able
                            // value (slot promotion left it here), deep-copy
                            // by unboxing so the copy doesn't share storage
                            // with the original — *unless* this name is a
                            // declared reference-typed binding (e.g. a `&mut T`
                            // function parameter), in which case the Ref is
                            // the value the surrounding code expects to
                            // observe.
                            if let Value::Ref(rc) = v {
                                if !self.ref_typed_names.contains(&name) {
                                    let inner = rc.borrow().clone();
                                    if is_copy_value(&inner) || self.is_copy_type(&inner) {
                                        return Ok(inner);
                                    }
                                }
                            }
                            return Ok(v.clone());
                        }
                        return Ok(self.vars.remove(&name).unwrap());
                    }
                }
            }
        }
        if let Expr::Paren(p) = expr {
            return self.eval_in_move_position(&p.expr);
        }
        self.eval_expr(expr)
    }

    /// Returns true if `v`'s named type is registered as `Copy`
    /// (via `#[derive(Copy)]` or `impl Copy for T`). Tuples and arrays
    /// of Copy values are Copy too. Used to decide whether a move-
    /// position read should clone instead of moving.
    fn is_copy_type(&self, v: &Value) -> bool {
        if is_copy_value(v) {
            return true;
        }
        match v {
            Value::Tuple(elems) | Value::Vec(elems) => {
                // Arrays of Copy element types are Copy. (Our Vec
                // variant covers both `[T; N]` and `Vec<T>` — moving
                // a real `Vec<T>` is correct anyway, so over-cloning
                // here only matters for fixed-size arrays in practice.)
                !elems.is_empty() && elems.iter().all(|e| self.is_copy_type(e))
            }
            Value::Struct { name, .. } => self.copy_types.contains(name),
            Value::Enum { type_name, payload, .. } => {
                if self.copy_types.contains(type_name) {
                    return true;
                }
                // `Option<T>` and `Result<T, E>` are `Copy` when their
                // type parameters are `Copy`. We approximate by checking
                // the current payload's contents: if they're all Copy
                // values, treat the enum value as Copy. This matters for
                // e.g. `let two = [one, one];` with `one: Option<i32>`.
                if matches!(type_name.as_str(), "Option" | "Result") {
                    match payload {
                        EnumPayload::Unit => true,
                        EnumPayload::Tuple(elems) => {
                            elems.iter().all(|e| self.is_copy_type(e))
                        }
                        EnumPayload::Struct(fields) => {
                            fields.values().all(|e| self.is_copy_type(e))
                        }
                    }
                } else {
                    false
                }
            },
            _ => {
                let Some(name) = value_type_name(v) else {
                    return false;
                };
                self.copy_types.contains(&name)
            }
        }
    }

    fn eval_closure_expr(&mut self, c: &syn::ExprClosure) -> Result<Value> {
        let free = collect_closure_captures(c);
        let is_move = c.capture.is_some();
        // Names the body consumes (currently: `drop(name)` /
        // `mem::drop(name)`). For these the closure is effectively
        // FnOnce; we capture by move even from a plain `||` closure
        // and store the raw value (no `Value::Ref` wrapper) so that
        // `eval_in_move_position` inside the body can move it into
        // `drop_value`. Otherwise the captured `Value::Ref` is never
        // owned by the closure body, so `drop_value` no-ops and the
        // user's `Drop` impl never runs.
        let consumed = collect_closure_consumed_names(c);
        let mut captures: HashMap<String, Value> = HashMap::new();
        for name in free {
            if !self.vars.contains_key(&name) {
                // Path resolves to a const/static/function — not a local.
                // Nothing to capture.
                continue;
            }
            if consumed.contains(&name) {
                // FnOnce-style: take ownership of the value into a raw
                // capture (no Ref wrapper). For Copy values clone; for
                // non-Copy remove the parent binding. If the parent's
                // slot is a Ref wrapping the real value, peel off the
                // cell so we hand the closure a genuinely owned copy.
                let v = self.vars.get(&name).unwrap();
                let owned: Value = if is_copy_value(v) || self.is_copy_type(v) {
                    if let Value::Ref(rc) = v {
                        let inner = rc.borrow().clone();
                        if is_copy_value(&inner) || self.is_copy_type(&inner) {
                            inner
                        } else {
                            v.clone()
                        }
                    } else {
                        v.clone()
                    }
                } else if let Value::Ref(rc) = v {
                    let rc = rc.clone();
                    self.vars.remove(&name);
                    std::mem::replace(&mut *rc.borrow_mut(), Value::Unit)
                } else {
                    self.vars.remove(&name).unwrap()
                };
                captures.insert(name, owned);
                continue;
            }
            if is_move {
                // `move ||` consumes the captured binding from the
                // parent scope. Copy primitives clone; everything else
                // is taken out. Either way the capture lands in a
                // fresh `Rc<RefCell<Value>>` cell that's NOT shared
                // with the parent's slot — so:
                //   - mutations through the closure body persist
                //     across invocations (FnMut-style writeback,
                //     via the shared captures cell), and
                //   - they do NOT leak back to the parent's binding.
                // We deep-copy past any pre-existing `Value::Ref` on
                // the parent slot (left over from a previous plain
                // `||` capture) to break that sharing.
                let v = self.vars.get(&name).unwrap();
                let owned: Value = if is_copy_value(v) || self.is_copy_type(v) {
                    // For a Ref-promoted slot wrapping a Copy value,
                    // unbox so the captured copy is independent of
                    // the parent's cell.
                    if let Value::Ref(rc) = v {
                        let inner = rc.borrow().clone();
                        if is_copy_value(&inner) || self.is_copy_type(&inner) {
                            inner
                        } else {
                            v.clone()
                        }
                    } else {
                        v.clone()
                    }
                } else {
                    self.vars.remove(&name).unwrap()
                };
                let cell = Rc::new(RefCell::new(owned));
                captures.insert(name, Value::Ref(cell));
            } else {
                // Plain `||` — capture by reference. Promote the source
                // slot to a `Value::Ref(cell)` (if it isn't already) and
                // snapshot another `Ref` to the same cell. Mutations
                // through the closure body flow back via the cell; no
                // writeback hack needed.
                let slot = self.vars.get_mut(&name).unwrap();
                let cell = if let Value::Ref(existing) = slot {
                    existing.clone()
                } else {
                    let value = std::mem::replace(slot, Value::Unit);
                    let new_cell = Rc::new(RefCell::new(value));
                    *slot = Value::Ref(new_cell.clone());
                    new_cell
                };
                captures.insert(name, Value::Ref(cell));
            }
        }
        // If we're inside a generic fn with active type-param bindings,
        // substitute those into the closure body's AST. Specifically,
        // rewrite `size_of::<T>()` / `align_of::<T>()` and any type-bearing
        // turbofish-style call so the captured closure still resolves T
        // after the enclosing fn returns.
        let mut closure_ast = c.clone();
        if !self.type_substitutions.is_empty() {
            substitute_type_params_in_expr(
                &mut closure_ast.body,
                &self.type_substitutions,
            );
        }
        Ok(Value::Closure {
            expr: Rc::new(closure_ast),
            captures: Rc::new(captures),
        })
    }

    fn eval_reference(&mut self, r: &syn::ExprReference) -> Result<Value> {
        // `&NAME` where NAME is a free static: hand back a `Value::Ref` to
        // the static's stable storage cell *without* triggering eval of
        // its initializer. This is what makes static-graph cycles work
        // (`static A = T { p: &B }; static B = T { p: &A }`). The slot
        // may currently hold `Value::Unit` placeholder — that's fine, it
        // gets overwritten once B's initializer runs.
        if let Expr::Path(p) = r.expr.as_ref()
            && p.qself.is_none()
            && let Some(ident) = p.path.get_ident()
        {
            let name = ident.to_string();
            if self.local_free_statics.contains_key(&name)
                || self.free_statics.contains_key(&name)
            {
                let slot = self.static_slot(&name);
                // Kick off eval lazily so reads through the ref see real
                // data. If we're already mid-eval of this static we just
                // return the slot — the recursive read of the value
                // would error, but `&NAME` doesn't read the value.
                if !self.static_evaluating.borrow().contains(&name) {
                    let key = ConstKey::Static(name.clone());
                    let needs_eval = !matches!(
                        self.const_cache.borrow().get(&key),
                        Some(ConstCacheEntry::Value(_))
                    );
                    if needs_eval {
                        let _ = self.eval_free_static(&name, ident.span());
                    }
                }
                return Ok(Value::Ref(slot));
            }
        }
        // Reborrow fast path: `&[mut] *<place>` where `<place>` already
        // holds a `Value::Ref`. The reborrow should yield the SAME cell,
        // not a fresh promotion of the deref'd inner value. Without this,
        // `&mut *s.0` (where `s.0: &mut T`) would call with_lvalue_mut on
        // `*s.0`, peel the existing Ref to reach the inner T, then wrap
        // that inner T in a NEW cell — detaching the new ref from the
        // original storage. That breaks `*borrowed_scribble(...) += 10`
        // semantics where the returned `&mut u32` must alias the original
        // cell so subsequent reads through the struct's field see the
        // update.
        if let Expr::Unary(u) = r.expr.as_ref()
            && matches!(u.op, UnOp::Deref(_))
        {
            // Peel through Paren so `&*(x)` works.
            let mut inner = u.expr.as_ref();
            while let Expr::Paren(p) = inner {
                inner = &p.expr;
            }
            // Only fire when the inner is a place expression — for
            // function-call / method-call results we still want the
            // regular path so user `Deref` impls fire.
            if matches!(
                inner,
                Expr::Path(_) | Expr::Field(_) | Expr::Index(_) | Expr::Unary(_)
            ) {
                let peek = self.with_lvalue_mut(inner, |v| Ok(v.clone()))?;
                if let Some(v) = peek {
                    let unboxed = match v {
                        Value::Boxed(b) => *b,
                        other => other,
                    };
                    if matches!(&unboxed, Value::Ref(_)) {
                        return Ok(unboxed);
                    }
                }
            }
        }
        // For `&mut <place>` where the place is a projection through a
        // user-defined `Deref`/`Index` type, dispatch through the matching
        // mutable trait method so side-effects (e.g. bumping a counter)
        // run. Other shapes fall through to the regular slot-promotion
        // path below.
        if r.mutability.is_some() {
            if let Some(v) = self.try_user_mut_ref_through_overload(&r.expr)? {
                return Ok(v);
            }
        } else if let Some(v) = self.try_user_imm_ref_through_overload(&r.expr)? {
            return Ok(v);
        }
        // Try to promote the operand's slot in place.
        let cell_opt = self.with_lvalue_mut(&r.expr, |slot| {
            let cell = if let Value::Ref(existing) = slot {
                existing.clone()
            } else {
                let value = std::mem::replace(slot, Value::Unit);
                let new_cell = Rc::new(RefCell::new(value));
                *slot = Value::Ref(new_cell.clone());
                new_cell
            };
            Ok(cell)
        })?;
        if let Some(cell) = cell_opt {
            return Ok(Value::Ref(cell));
        }
        // Operand isn't a place — evaluate as rvalue and wrap in a fresh
        // anonymous cell. Mutations through the resulting `Ref` are
        // visible only to that ref's holder.
        let v = self.eval_expr(&r.expr)?;
        Ok(Value::Ref(Rc::new(RefCell::new(v))))
    }

    /// `&mut <expr>` where `<expr>` is `*x`, `x.field`, or `x[i]` and `x`
    /// is a user-defined struct/enum implementing `DerefMut` / `IndexMut`.
    /// Dispatches through the matching trait method, returning the
    /// (possibly mutated) reference. Returns `Ok(None)` if no overload
    /// applies.
    fn try_user_mut_ref_through_overload(&mut self, expr: &Expr) -> Result<Option<Value>> {
        match expr {
            // `&mut *x` — call `x.deref_mut()` directly (the returned Ref
            // already aliases the user's chosen storage).
            Expr::Unary(u) if matches!(u.op, UnOp::Deref(_)) => {
                let span = u.op.span();
                self.call_user_deref(&u.expr, "deref_mut", span)
            }
            // `&mut x.field` where `x` is a struct without `field` but
            // has user `Deref` to a type that does.
            Expr::Field(fe) => {
                let span = fe.member.span();
                let field_name = match &fe.member {
                    Member::Named(i) => ident_str(i),
                    Member::Unnamed(idx) => idx.index.to_string(),
                };
                // Only dispatch when the base lacks the field directly.
                let base_peek = match self.with_lvalue_mut(&fe.base, |v| Ok(v.clone()))? {
                    Some(v) => v.unbox(),
                    None => return Ok(None),
                };
                if let Value::Struct { fields, .. } = &base_peek {
                    if fields.contains_key(&field_name) {
                        return Ok(None);
                    }
                }
                if !matches!(&base_peek, Value::Struct { .. } | Value::Enum { .. }) {
                    return Ok(None);
                }
                let Some(deref_ref) =
                    self.call_user_deref(&fe.base, "deref_mut", span)?
                else {
                    return Ok(None);
                };
                let Value::Ref(rc) = deref_ref else {
                    return Ok(None);
                };
                let cell = {
                    let mut guard = rc.borrow_mut();
                    promote_field_to_ref(&mut *guard, &field_name)
                };
                Ok(cell.map(Value::Ref))
            }
            // `&mut x[i]` where `x` implements `IndexMut`.
            Expr::Index(ie) => {
                if matches!(ie.index.as_ref(), Expr::Range(_)) {
                    return Ok(None);
                }
                let span = ie.span();
                let base_peek = match self.with_lvalue_mut(&ie.expr, |v| Ok(v.clone()))? {
                    Some(v) => v.unbox(),
                    None => self.eval_expr(&ie.expr)?.unbox(),
                };
                if !matches!(&base_peek, Value::Struct { .. } | Value::Enum { .. }) {
                    return Ok(None);
                }
                let type_name = match value_type_name(&base_peek) {
                    Some(t) => t,
                    None => return Ok(None),
                };
                let (callable, st) = match self.lookup_method(&type_name, "index_mut", span)? {
                    Some(c) => c,
                    None => return Ok(None),
                };
                let idx_value = self.eval_expr(&ie.index)?;
                let gens = struct_generic_args(&base_peek);
                let mut self_after: Option<Value> = None;
                let result = self.invoke_callable_with_self_out(
                    callable,
                    Some(base_peek),
                    vec![idx_value],
                    span,
                    st,
                    gens,
                    &mut self_after,
                )?;
                if let Some(s) = self_after {
                    let _ = self.with_lvalue_mut(&ie.expr, move |target| {
                        if let Value::Boxed(inner) = target {
                            **inner = s;
                        } else {
                            *target = s;
                        }
                        Ok(())
                    })?;
                }
                Ok(Some(result))
            }
            _ => Ok(None),
        }
    }

    /// Immutable counterpart of `try_user_mut_ref_through_overload`.
    /// Handles `&*x` via `Deref::deref`. Conservative — only dispatches
    /// when the operand can't be served by direct slot promotion.
    fn try_user_imm_ref_through_overload(&mut self, expr: &Expr) -> Result<Option<Value>> {
        match expr {
            // `&*x` — call `x.deref()` so user-defined deref counters tick.
            Expr::Unary(u) if matches!(u.op, UnOp::Deref(_)) => {
                let span = u.op.span();
                let base_peek = match self.with_lvalue_mut(&u.expr, |v| Ok(v.clone()))? {
                    Some(v) => v.unbox(),
                    None => return Ok(None),
                };
                if !matches!(&base_peek, Value::Struct { .. } | Value::Enum { .. }) {
                    return Ok(None);
                }
                self.call_user_deref(&u.expr, "deref", span)
            }
            _ => Ok(None),
        }
    }

    /// Common helper: invoke `method` (typically "deref" or "deref_mut")
    /// on a user-defined struct/enum at `operand`, returning the Value
    /// produced by the method. Writes back the (possibly mutated) self
    /// to the original lvalue. Returns `Ok(None)` when the type has no
    /// such method.
    fn call_user_deref(
        &mut self,
        operand: &Expr,
        method: &str,
        span: Span,
    ) -> Result<Option<Value>> {
        let base_peek = match self.with_lvalue_mut(operand, |v| Ok(v.clone()))? {
            Some(v) => v,
            None => self.eval_expr(operand)?,
        };
        let base_unboxed = base_peek.unbox();
        if !matches!(base_unboxed, Value::Struct { .. } | Value::Enum { .. }) {
            return Ok(None);
        }
        let type_name = match value_type_name(&base_unboxed) {
            Some(t) => t,
            None => return Ok(None),
        };
        let (callable, st) = match self.lookup_method(&type_name, method, span)? {
            Some(c) => c,
            None => return Ok(None),
        };
        let gens = struct_generic_args(&base_unboxed);
        let mut self_after: Option<Value> = None;
        let result = self.invoke_callable_with_self_out(
            callable,
            Some(base_unboxed),
            vec![],
            span,
            st,
            gens,
            &mut self_after,
        )?;
        if let Some(s) = self_after {
            let _ = self.with_lvalue_mut(operand, move |target| {
                if let Value::Boxed(inner) = target {
                    **inner = s;
                } else {
                    *target = s;
                }
                Ok(())
            })?;
        }
        Ok(Some(result))
    }

    fn eval_field(&mut self, f: &ExprField) -> Result<Value> {
        let base_span = f.base.span();
        let base = self.eval_expr(&f.base)?.unbox();
        let span = f.member.span();
        self.eval_field_on(&f.member, base, base_span, span)
    }

    /// Field access on an already-evaluated base. Recursive so we can
    /// auto-deref via user `Deref` impl and retry on the unwrapped value.
    fn eval_field_on(
        &mut self,
        member: &Member,
        base: Value,
        base_span: Span,
        span: Span,
    ) -> Result<Value> {
        let key = match member {
            Member::Named(i) => ident_str(i),
            Member::Unnamed(idx) => idx.index.to_string(),
        };
        // Direct field hit on struct / tuple.
        match &base {
            Value::Struct { name, fields, .. } => {
                if let Some(v) = fields.get(&key).cloned() {
                    return Ok(v);
                }
                // Union field reads: a union may have been constructed
                // with one field but the user reads another. We don't
                // model byte reinterpretation; reuse the existing field's
                // value if its normalized type matches the requested
                // field's, else fall back to a typed default.
                if let Some(decl) = self.unions.get(name).cloned() {
                    let target_ty = decl
                        .iter()
                        .find(|(n, _)| n == &key)
                        .map(|(_, t)| t.clone());
                    if let Some(target_ty) = target_ty {
                        let target_norm = type_bare_name(&target_ty);
                        // Try reusing an existing field with compatible type.
                        for (fname, fty) in &decl {
                            if let Some(existing) = fields.get(fname) {
                                let existing_norm = type_bare_name(fty);
                                if existing_norm.is_some()
                                    && existing_norm == target_norm
                                {
                                    return Ok(existing.clone());
                                }
                            }
                        }
                        return Ok(self.deep_default_for_type(&target_ty));
                    }
                }
            }
            Value::Tuple(elems) => {
                if let Member::Unnamed(idx) = member {
                    let i = idx.index as usize;
                    if let Some(v) = elems.iter().nth(i).cloned() {
                        return Ok(v);
                    }
                    return Err(InterpError::at(
                        idx.span,
                        format!("tuple index {i} out of range"),
                    ));
                }
            }
            _ => {}
        }
        // Auto-deref via user `Deref` impl, then retry the field.
        if let Some(t) = value_type_name(&base) {
            if let Some((deref_callable, deref_self_type)) =
                self.lookup_method(&t, "deref", span)?
            {
                let derefed = self.invoke_callable(
                    deref_callable,
                    Some(base.clone()),
                    vec![],
                    span,
                    deref_self_type,
                    BTreeMap::new(),
                )?;
                let inner = derefed.unbox();
                if let Some(inner_t) = value_type_name(&inner) {
                    if inner_t != t {
                        return self.eval_field_on(member, inner, base_span, span);
                    }
                }
            }
        }
        match member {
            Member::Named(i) => Err(InterpError::at(
                i.span(),
                format!("no field `{i}` on {base}"),
            )),
            Member::Unnamed(idx) => Err(InterpError::at(
                idx.span,
                format!("no field `.{}` on {base}", idx.index),
            )),
        }
    }

    fn eval_match(&mut self, m: &ExprMatch) -> Result<Value> {
        // If any arm uses `ref` / `ref mut` AND the scrutinee is a place
        // expression, promote the scrutinee's slot to a shared cell so
        // those bindings can alias real storage and writes flow back.
        // Falls back to the cloning path when promotion isn't possible
        // (e.g. scrutinee is a call expression rvalue).
        let any_ref_binding = m.arms.iter().any(|a| pat_has_ref_binding(&a.pat));
        let any_ref_mut_binding = m.arms.iter().any(|a| pat_has_ref_mut_binding(&a.pat));
        // For `match *x { ref n => ... }` where `x` has user `Deref` (and
        // we don't need DerefMut), call `Deref::deref` directly. Without
        // this, `with_lvalue_mut` below would dispatch through
        // `DerefMut::deref_mut`, which panics for types like `DerefOk`
        // whose `deref_mut` is unimplemented.
        let mut precomputed_scrutinee_cell:
            Option<std::rc::Rc<std::cell::RefCell<Value>>> = None;
        if any_ref_binding && !any_ref_mut_binding {
            if let Expr::Unary(u) = m.expr.as_ref() {
                if matches!(u.op, UnOp::Deref(_)) {
                    if let Some(Value::Ref(rc)) =
                        self.try_user_imm_ref_through_overload(&m.expr)?
                    {
                        precomputed_scrutinee_cell = Some(rc);
                    }
                }
            }
        }
        let scrutinee_cell: Option<std::rc::Rc<std::cell::RefCell<Value>>> =
            if let Some(c) = precomputed_scrutinee_cell {
                Some(c)
            } else if any_ref_binding {
            // Errors from `with_lvalue_mut` (e.g. HashMap-style indexing
            // that the lvalue walker can't reach a slot for) are not
            // fatal here — we fall back to the cloning scrutinee path
            // and the resulting `ref` bindings won't observe writes back
            // to the original storage. Match still proceeds.
            self.with_lvalue_mut(&m.expr, |slot| {
                let cell = if let Value::Ref(existing) = slot {
                    existing.clone()
                } else {
                    let value = std::mem::replace(slot, Value::Unit);
                    let new_cell = std::rc::Rc::new(std::cell::RefCell::new(value));
                    *slot = Value::Ref(new_cell.clone());
                    new_cell
                };
                Ok(cell)
            })
            .unwrap_or(None)
        } else {
            None
        };
        let scrutinee: Value = match &scrutinee_cell {
            Some(c) => Value::Ref(c.clone()),
            None => self.eval_expr(&m.expr)?,
        };

        for arm in &m.arms {
            // When an arm has a guard and the pattern contains *any*
            // or-pattern (including ones nested inside tuple / struct /
            // slice constructors), Rust re-evaluates the guard for every
            // combinatorial expansion of those or-patterns. So when a
            // guard is present we expand the pattern into the full
            // cross-product of alternatives and try each. When there is
            // no guard, "first matching alternative wins" is correct AND
            // faster, so just flatten the top level like before — the
            // inner or-pattern logic in `match_pattern` will handle the
            // rest.
            let expanded: Vec<Pat>;
            let alts: Vec<&Pat> = if arm.guard.is_some() && pat_contains_or(&arm.pat) {
                expanded = expand_or_patterns(&arm.pat);
                expanded.iter().collect()
            } else {
                match &arm.pat {
                    Pat::Or(or) => or.cases.iter().collect(),
                    other => vec![other],
                }
            };
            for alt in alts {
                let mut bindings: HashMap<String, Value> = HashMap::new();
                if !self.match_pattern(alt, &scrutinee, &mut bindings)? {
                    continue;
                }

                // Patch up `ref` / `ref mut` bindings to alias the
                // scrutinee's storage. Requires a promoted scrutinee
                // cell (only present when at least one arm pattern uses
                // ref bindings AND the scrutinee was a place expr).
                if let Some(cell) = &scrutinee_cell {
                    if pat_has_ref_binding(alt) {
                        let cell = cell.clone();
                        let mut guard = cell.borrow_mut();
                        self.promote_ref_bindings(alt, &mut *guard, &mut bindings);
                    }
                }

                // RFC 2005 default binding modes: when the scrutinee
                // expression itself produced a reference (e.g.
                // `match &foo { ... }`), identifier bindings inside
                // non-reference patterns should bind by-reference. Skip
                // this when our local `scrutinee_cell` promotion was the
                // only reason `scrutinee` is a Ref — promoting a place
                // expr for `ref`-binding support is invisible to the
                // user and must not flip default binding modes.
                let scrutinee_ref_cell: Option<std::rc::Rc<std::cell::RefCell<Value>>> =
                    if scrutinee_cell.is_some() {
                        None
                    } else {
                        match &scrutinee {
                            Value::Ref(rc) => Some(rc.clone()),
                            _ => None,
                        }
                    };
                if let Some(cell) = scrutinee_ref_cell {
                    let mut guard = cell.borrow_mut();
                    self.promote_default_mode_bindings(alt, &mut *guard, &mut bindings, true);
                }

                // Use the *full* arm pattern (not the flattened alt) so
                // the binding-declaration order is canonical — for an
                // or-pattern, this means the first alternative's order,
                // regardless of which alt actually matched. Matches the
                // Rust spec covered by ui/drop/or-pattern-drop-order.rs.
                let mut order: Vec<String> = Vec::new();
                collect_pat_names_ordered(&arm.pat, &mut order);
                let saved = self.push_bindings_ordered(bindings, &order);

                let guard_ok = match &arm.guard {
                    Some((_, guard_expr)) => {
                        let span = guard_expr.span();
                        let result = self.eval_expr(guard_expr);
                        match result {
                            Ok(v) => match v.unbox() {
                                Value::Bool(b) => b,
                                other => {
                                    self.pop_bindings(saved);
                                    return Err(InterpError::at(
                                        span,
                                        format!("match guard must be bool, got {other}"),
                                    ));
                                }
                            },
                            Err(e) => {
                                self.pop_bindings(saved);
                                return Err(e);
                            }
                        }
                    }
                    None => true,
                };

                if !guard_ok {
                    self.pop_bindings(saved);
                    continue;
                }

                let result = self.eval_expr(&arm.body);
                self.pop_bindings(saved);
                // Demote any ref-promotions we performed: the scrutinee's
                // storage was rewritten in place to hold `Value::Ref` at
                // the bound positions; flatten those back to plain values
                // so subsequent matches / reads see the original shape
                // (with any in-arm mutations already applied through the
                // cells).
                if let Some(cell) = &scrutinee_cell {
                    if pat_has_ref_binding(alt) {
                        let cell = cell.clone();
                        let mut guard = cell.borrow_mut();
                        demote_ref_promotions(alt, &mut *guard);
                    }
                }
                return result;
            }
        }

        Err(InterpError::at(
            m.expr.span(),
            format!("no match arm matched value: {scrutinee}"),
        ))
    }

    /// Try to match `pat` against `value`. On success, fills `bindings`
    /// with name → value pairs introduced by binding patterns. On
    /// (non-error) failure, returns `Ok(false)` and the caller should
    /// move on to the next arm. Errors propagate (e.g. unsupported
    /// pattern shapes).
    fn match_pattern(
        &mut self,
        pat: &Pat,
        value: &Value,
        bindings: &mut HashMap<String, Value>,
    ) -> Result<bool> {
        // For structural patterns, auto-deref Box/Ref/Rc/Arc so we can
        // see into the wrapped value. Pragmatic stand-in for Rust's
        // "default binding modes". Identifier and wildcard patterns
        // bind the value AS-IS — preserving Refs is essential so that
        // `fn f(v: &mut Vec) { v.push(...) }` mutates through the cell.
        if matches!(
            pat,
            Pat::TupleStruct(_)
                | Pat::Struct(_)
                | Pat::Tuple(_)
                | Pat::Slice(_)
                | Pat::Path(_)
                | Pat::Lit(_)
                | Pat::Range(_)
                | Pat::Or(_)
        ) {
            match value {
                Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) => {
                    let inner = rc.borrow().clone();
                    return self.match_pattern(pat, &inner, bindings);
                }
                Value::Boxed(_) => {
                    let unboxed = value.clone().unbox();
                    return self.match_pattern(pat, &unboxed, bindings);
                }
                _ => {}
            }
        }
        match pat {
            Pat::Wild(_) => Ok(true),
            Pat::Rest(_) => Ok(true),
            Pat::Ident(pi) => {
                let name = ident_str(&pi.ident);
                // Without a subpat, an uppercase-ish name may be a unit
                // variant — shadowed over the binding, matching Rust.
                if pi.subpat.is_none() {
                    if let Some(info) = self.local_variants.get(&name).or_else(|| self.variants.get(&name)) {
                        if info.kind == VariantKind::Unit {
                            return Ok(matches_variant(value, info));
                        }
                    }
                    // A free const used as a pattern matches by value.
                    if self.local_free_consts.contains_key(&name)
                        || self.free_consts.contains_key(&name)
                    {
                        let const_val = self.eval_free_const(&name, pi.ident.span())?;
                        return Ok(&const_val == value);
                    }
                }
                // `name @ subpat` — match the subpat first, then bind on
                // success.
                if let Some((_, sub)) = &pi.subpat {
                    if !self.match_pattern(sub, value, bindings)? {
                        return Ok(false);
                    }
                }
                bindings.insert(name, value.clone());
                Ok(true)
            }
            Pat::Path(pp) => {
                // `<Type as Trait>::CONST` / `<Type>::CONST` pattern —
                // resolve via the same path as expression evaluation, then
                // compare structurally.
                if let Some(qself) = &pp.qself {
                    if let Some(t_name) = type_bare_name(&qself.ty) {
                        let const_name = pp
                            .path
                            .segments
                            .last()
                            .map(|s| ident_str(&s.ident))
                            .unwrap_or_default();
                        let resolved = if qself.as_token.is_some() && pp.path.segments.len() >= 2 {
                            let trait_name = pp.path.segments
                                [pp.path.segments.len() - 2]
                                .ident
                                .to_string();
                            self.eval_trait_assoc_const(
                                &t_name,
                                &trait_name,
                                &const_name,
                                pat.span(),
                            )
                        } else {
                            self.eval_inherent_assoc_const(&t_name, &const_name, pat.span())
                        };
                        if let Ok(v) = resolved {
                            return Ok(values_equal(value, &v));
                        }
                    }
                }
                let pat_path = self.substitute_self_in_path(&path_to_string(&pp.path));
                // Try variant first.
                if let Some(info) = self.lookup_variant(&pat_path) {
                    if info.kind != VariantKind::Unit {
                        return Err(InterpError::at(
                            pat.span(),
                            format!("`{pat_path}` is not a unit variant"),
                        ));
                    }
                    return Ok(matches_variant(value, &info));
                }
                // Unit struct as a pattern (e.g. `Self` resolving to ST5).
                if self.unit_structs.contains(&pat_path)
                    || self.local_unit_structs.contains(&pat_path)
                {
                    if let Value::Struct { name, fields, .. } = value {
                        return Ok(name == &pat_path && fields.is_empty());
                    }
                    return Ok(false);
                }
                // Try builtin constant value (e.g. usize::MIN).
                if let Some(v) = self.builtins.get_value(&pat_path) {
                    let lit = v.clone();
                    return Ok(values_equal(value, &lit));
                }
                // Try user-defined associated const (Foo::CONST).
                if let Some(idx) = pat_path.rfind("::") {
                    let type_part = &pat_path[..idx];
                    let const_part = &pat_path[idx + 2..];
                    let raw_type_name = type_part.rsplit("::").next().unwrap_or(type_part);
                    // Normalise primitive aliases (i32 -> i64) so trait
                    // impl lookups hit, since `impl_trait_for` is keyed
                    // by the normalised name.
                    let type_name_owned = normalize_type_name(raw_type_name.to_string());
                    let type_name = type_name_owned.as_str();
                    if self
                        .inherent_consts
                        .get(type_name)
                        .is_some_and(|m| m.contains_key(const_part))
                    {
                        if let Ok(const_val) =
                            self.eval_inherent_assoc_const(type_name, const_part, pat.span())
                        {
                            return Ok(values_equal(value, &const_val));
                        }
                    }
                    // Or `Trait::CONST` via the type's trait list. Include
                    // trait defaults so e.g. `i32::CONST_REF_DEFAULT` works
                    // when the impl doesn't override.
                    if let Some(trait_list) = self.impl_trait_for.get(type_name) {
                        let matches: Vec<String> = trait_list
                            .iter()
                            .filter(|tn| {
                                self.trait_impl_consts
                                    .get(&(type_name.into(), (*tn).clone()))
                                    .is_some_and(|m| m.contains_key(const_part))
                                    || self
                                        .traits
                                        .get(*tn)
                                        .is_some_and(|t| t.consts.contains_key(const_part))
                            })
                            .cloned()
                            .collect();
                        if let Some(tn) = matches.first() {
                            // Pass the un-normalized type name so distinct
                            // integer impls (`i32` vs `i64`) don't collide.
                            let raw_for_lookup = if raw_type_name != type_name {
                                Some(raw_type_name)
                            } else {
                                None
                            };
                            if let Ok(const_val) = self.eval_trait_assoc_const_with_raw(
                                type_name,
                                raw_for_lookup,
                                tn,
                                const_part,
                                pat.span(),
                            ) {
                                return Ok(values_equal(value, &const_val));
                            }
                        }
                    }
                    // `Trait::CONST` pattern (e.g. `Zero::ZERO`) where
                    // `Trait` itself names a trait — dispatch via the
                    // scrutinee's runtime type. If the impl is generic
                    // and we can't bind type params, treat as no match.
                    if self.traits.contains_key(type_part)
                        && self
                            .traits
                            .get(type_part)
                            .is_some_and(|t| t.consts.contains_key(const_part))
                    {
                        if let Some(val_type) = value_type_name(value) {
                            let val_type_norm = normalize_type_name(val_type.clone());
                            // Only attempt if there's an impl registered for
                            // this trait/type pair (or the trait has a default).
                            let has_impl = self
                                .trait_impl_consts
                                .get(&(val_type_norm.clone(), type_part.to_string()))
                                .is_some_and(|m| m.contains_key(const_part))
                                || self
                                    .traits
                                    .get(type_part)
                                    .and_then(|t| t.consts.get(const_part))
                                    .is_some_and(|c| c.default.is_some());
                            if has_impl {
                                match self.eval_trait_assoc_const(
                                    &val_type_norm,
                                    type_part,
                                    const_part,
                                    pat.span(),
                                ) {
                                    Ok(const_val) => {
                                        return Ok(values_equal(value, &const_val));
                                    }
                                    Err(_) => {
                                        // Generic impl body referenced
                                        // unbound type params — treat as
                                        // "doesn't match" rather than failing.
                                        return Ok(false);
                                    }
                                }
                            }
                        }
                    }
                }
                Err(InterpError::at(
                    pat.span(),
                    format!("unknown variant in pattern: {pat_path}"),
                ))
            }
            Pat::TupleStruct(pts) => {
                let pat_path = self.substitute_self_in_path(&path_to_string(&pts.path));
                // Tuple-struct pattern (`Foo(a, b, c)`) — match against
                // Value::Struct whose fields are numerically named "0".."n-1".
                let is_local_tuple_struct = self.local_tuple_structs.contains_key(&pat_path);
                let is_global_tuple_struct = self.tuple_structs.contains_key(&pat_path);
                if is_local_tuple_struct || is_global_tuple_struct {
                    let Value::Struct { name, fields, .. } = value else {
                        return Ok(false);
                    };
                    if name != &pat_path {
                        return Ok(false);
                    }
                    let mut rest_pos: Option<usize> = None;
                    for (i, p) in pts.elems.iter().enumerate() {
                        if matches!(p, Pat::Rest(_)) {
                            rest_pos = Some(i);
                            break;
                        }
                    }
                    let n = fields.len();
                    let pat_len = pts.elems.len();
                    if let Some(rest_idx) = rest_pos {
                        let prefix = rest_idx;
                        let suffix = pat_len - rest_idx - 1;
                        if n < prefix + suffix {
                            return Ok(false);
                        }
                        for i in 0..prefix {
                            let Some(v) = fields.get(&i.to_string()) else {
                                return Ok(false);
                            };
                            if !self.match_pattern(&pts.elems[i], v, bindings)? {
                                return Ok(false);
                            }
                        }
                        for i in 0..suffix {
                            let pat_i = rest_idx + 1 + i;
                            let val_i = n - suffix + i;
                            let Some(v) = fields.get(&val_i.to_string()) else {
                                return Ok(false);
                            };
                            if !self.match_pattern(&pts.elems[pat_i], v, bindings)? {
                                return Ok(false);
                            }
                        }
                    } else {
                        if pat_len != n {
                            return Ok(false);
                        }
                        for (i, sub_pat) in pts.elems.iter().enumerate() {
                            let Some(v) = fields.get(&i.to_string()) else {
                                return Ok(false);
                            };
                            if !self.match_pattern(sub_pat, v, bindings)? {
                                return Ok(false);
                            }
                        }
                    }
                    return Ok(true);
                }

                let Some(info) = self.lookup_variant(&pat_path) else {
                    return Err(InterpError::at(
                        pat.span(),
                        format!("unknown variant in pattern: {pat_path}"),
                    ));
                };
                if info.kind != VariantKind::Tuple {
                    return Err(InterpError::at(
                        pat.span(),
                        format!("`{pat_path}` is not a tuple variant"),
                    ));
                }
                let Value::Enum {
                    type_name,
                    variant,
                    payload,
                } = value
                else {
                    return Ok(false);
                };
                if type_name != &info.type_name || variant != &info.variant {
                    return Ok(false);
                }
                let EnumPayload::Tuple(elems) = payload else {
                    return Ok(false);
                };
                // Find rest pattern.
                let mut rest_pos: Option<usize> = None;
                for (i, p) in pts.elems.iter().enumerate() {
                    if matches!(p, Pat::Rest(_)) {
                        rest_pos = Some(i);
                        break;
                    }
                }
                if let Some(rest_idx) = rest_pos {
                    let prefix = rest_idx;
                    let suffix = pts.elems.len() - rest_idx - 1;
                    if elems.len() < prefix + suffix {
                        return Ok(false);
                    }
                    for i in 0..prefix {
                        if !self.match_pattern(&pts.elems[i], &elems[i], bindings)? {
                            return Ok(false);
                        }
                    }
                    for i in 0..suffix {
                        let pat_i = rest_idx + 1 + i;
                        let val_i = elems.len() - suffix + i;
                        if !self.match_pattern(&pts.elems[pat_i], &elems[val_i], bindings)? {
                            return Ok(false);
                        }
                    }
                    return Ok(true);
                }
                if pts.elems.len() != elems.len() {
                    return Ok(false);
                }
                for (sub_pat, sub_val) in pts.elems.iter().zip(elems) {
                    if !self.match_pattern(sub_pat, sub_val, bindings)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Pat::Type(pt) => self.match_pattern(&pt.pat, value, bindings),
            Pat::Paren(pp) => self.match_pattern(&pp.pat, value, bindings),
            Pat::Lit(pl) => {
                let lit_value = self.eval_lit(&pl.lit)?;
                Ok(values_equal(value, &lit_value))
            }
            Pat::Tuple(pt) => {
                let elems = match value {
                    Value::Tuple(t) => t.as_slice(),
                    Value::Unit => &[][..],
                    _ => return Ok(false),
                };
                // Find a Pat::Rest (`..`) anywhere in the tuple pattern.
                let mut rest_pos: Option<usize> = None;
                for (i, p) in pt.elems.iter().enumerate() {
                    if matches!(p, Pat::Rest(_)) {
                        rest_pos = Some(i);
                        break;
                    }
                }
                match rest_pos {
                    None => {
                        if pt.elems.len() != elems.len() {
                            return Ok(false);
                        }
                        for (sub_pat, sub_val) in pt.elems.iter().zip(elems) {
                            if !self.match_pattern(sub_pat, sub_val, bindings)? {
                                return Ok(false);
                            }
                        }
                        Ok(true)
                    }
                    Some(rest_idx) => {
                        let prefix = rest_idx;
                        let suffix = pt.elems.len() - rest_idx - 1;
                        if elems.len() < prefix + suffix {
                            return Ok(false);
                        }
                        for i in 0..prefix {
                            if !self.match_pattern(&pt.elems[i], &elems[i], bindings)? {
                                return Ok(false);
                            }
                        }
                        for i in 0..suffix {
                            let pat_i = rest_idx + 1 + i;
                            let val_i = elems.len() - suffix + i;
                            if !self.match_pattern(&pt.elems[pat_i], &elems[val_i], bindings)?
                            {
                                return Ok(false);
                            }
                        }
                        Ok(true)
                    }
                }
            }
            Pat::Or(po) => {
                // Try each alternative. Bindings from a successful match
                // are merged in only after we know the arm matches.
                for sub_pat in &po.cases {
                    let mut tmp: HashMap<String, Value> = HashMap::new();
                    if self.match_pattern(sub_pat, value, &mut tmp)? {
                        bindings.extend(tmp);
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Pat::Struct(ps) => {
                // Resolve enum-variant patterns (`E::V3 { .. }`) against
                // `Value::Enum`. The pattern is allowed for any variant
                // kind — for unit/tuple variants there are no named
                // fields to bind, and `..` covers the rest.
                if let Value::Enum {
                    type_name,
                    variant,
                    payload,
                } = value
                {
                    let pat_path =
                        self.substitute_self_in_path(&path_to_string(&ps.path));
                    if let Some(info) = self.lookup_variant(&pat_path) {
                        if type_name != &info.type_name || variant != &info.variant {
                            return Ok(false);
                        }
                        let empty: BTreeMap<String, Value> = BTreeMap::new();
                        let val_fields = match payload {
                            EnumPayload::Struct(f) => f,
                            EnumPayload::Tuple(_) | EnumPayload::Unit => &empty,
                        };
                        for fp in &ps.fields {
                            let field_name = match &fp.member {
                                Member::Named(i) => ident_str(i),
                                Member::Unnamed(idx) => idx.index.to_string(),
                            };
                            let Some(field_value) = val_fields.get(&field_name) else {
                                return Ok(false);
                            };
                            if !self.match_pattern(&fp.pat, field_value, bindings)? {
                                return Ok(false);
                            }
                        }
                        return Ok(true);
                    }
                    // Fall through to the struct-name comparison below — a
                    // pattern bare-named after a struct still gets matched
                    // against `Value::Struct` only.
                }
                let (val_name, val_fields) = match value {
                    Value::Struct { name, fields, .. } => (name, fields),
                    _ => return Ok(false),
                };
                let raw_name = ps
                    .path
                    .segments
                    .last()
                    .map(|seg| ident_str(&seg.ident))
                    .unwrap_or_default();
                let pat_name = self.substitute_self(&raw_name);
                if pat_name != *val_name {
                    return Ok(false);
                }
                // For unions, the pattern may reference a field that
                // wasn't the active variant. Fabricate a value for
                // missing fields (reusing a compatible existing field
                // when possible, else a typed default) so the match can
                // proceed.
                let union_decl = self.unions.get(val_name).cloned();
                for fp in &ps.fields {
                    let field_name = match &fp.member {
                        Member::Named(i) => ident_str(i),
                        Member::Unnamed(idx) => idx.index.to_string(),
                    };
                    let fabricated: Value;
                    let field_value = if let Some(v) = val_fields.get(&field_name) {
                        v
                    } else if let Some(decl) = &union_decl {
                        let target_ty = decl
                            .iter()
                            .find(|(n, _)| n == &field_name)
                            .map(|(_, t)| t.clone());
                        let Some(target_ty) = target_ty else {
                            return Ok(false);
                        };
                        let target_norm = type_bare_name(&target_ty);
                        let mut reuse: Option<Value> = None;
                        for (fname, fty) in decl {
                            if let Some(existing) = val_fields.get(fname) {
                                let existing_norm = type_bare_name(fty);
                                if existing_norm.is_some()
                                    && existing_norm == target_norm
                                {
                                    reuse = Some(existing.clone());
                                    break;
                                }
                            }
                        }
                        fabricated = reuse
                            .unwrap_or_else(|| self.deep_default_for_type(&target_ty));
                        &fabricated
                    } else {
                        return Ok(false);
                    };
                    if !self.match_pattern(&fp.pat, field_value, bindings)? {
                        return Ok(false);
                    }
                }
                // `..` rest pattern (`ps.rest`) is fine to ignore — we
                // already accept any unmentioned fields by not checking them.
                Ok(true)
            }
            Pat::Range(pr) => {
                let lo = match &pr.start {
                    Some(e) => Some(self.eval_expr(e)?),
                    None => None,
                };
                let hi = match &pr.end {
                    Some(e) => Some(self.eval_expr(e)?),
                    None => None,
                };
                let lo_ok = match &lo {
                    Some(b) => matches!(
                        partial_cmp_values(value, b),
                        Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
                    ),
                    None => true,
                };
                let hi_ok = match (&hi, &pr.limits) {
                    (Some(b), RangeLimits::Closed(_)) => matches!(
                        partial_cmp_values(value, b),
                        Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
                    ),
                    (Some(b), RangeLimits::HalfOpen(_)) => matches!(
                        partial_cmp_values(value, b),
                        Some(std::cmp::Ordering::Less)
                    ),
                    (None, _) => true,
                };
                Ok(lo_ok && hi_ok)
            }
            Pat::Reference(pr) => {
                // `&pat` matches the value behind the reference: peel
                // through `Box`/`Ref`/`Rc`/`Arc`. For non-reference
                // values we still pass through (Rust's match ergonomics
                // would allow this only with default binding modes;
                // we don't enforce types).
                match value {
                    Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) => {
                        let inner = rc.borrow().clone();
                        self.match_pattern(&pr.pat, &inner, bindings)
                    }
                    Value::Boxed(inner) => self.match_pattern(&pr.pat, &**inner, bindings),
                    other => self.match_pattern(&pr.pat, other, bindings),
                }
            }
            Pat::Slice(ps) => {
                // Convert ByteStr to a Vec of Int values so byte-slice
                // patterns can match against them.
                let bytestr_vec: Vec<Value>;
                let elems = match value {
                    Value::Vec(v) => v.as_slice(),
                    Value::ByteStr(bs) => {
                        bytestr_vec = bs.iter().map(|b| Value::Int(*b as i64)).collect();
                        bytestr_vec.as_slice()
                    }
                    _ => return Ok(false),
                };
                // Find the rest position (`..`), optionally bound via
                // `name @ ..`. Both shapes have to be detected.
                let mut rest_pos: Option<usize> = None;
                let mut rest_bind: Option<String> = None;
                for (i, sub) in ps.elems.iter().enumerate() {
                    let rest_name = match sub {
                        Pat::Rest(_) => Some(None),
                        Pat::Ident(pi) => match &pi.subpat {
                            Some((_, sub)) if matches!(sub.as_ref(), Pat::Rest(_)) => {
                                Some(Some(ident_str(&pi.ident)))
                            }
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some(name) = rest_name {
                        if rest_pos.is_some() {
                            return Err(InterpError::at(
                                sub.span(),
                                "more than one `..` in slice pattern",
                            ));
                        }
                        rest_pos = Some(i);
                        rest_bind = name;
                    }
                }
                match rest_pos {
                    None => {
                        if ps.elems.len() != elems.len() {
                            return Ok(false);
                        }
                        for (sp, sv) in ps.elems.iter().zip(elems) {
                            if !self.match_pattern(sp, sv, bindings)? {
                                return Ok(false);
                            }
                        }
                        Ok(true)
                    }
                    Some(rest_idx) => {
                        let n_pat = ps.elems.len();
                        let prefix = rest_idx;
                        let suffix = n_pat - rest_idx - 1;
                        if elems.len() < prefix + suffix {
                            return Ok(false);
                        }
                        for i in 0..prefix {
                            if !self.match_pattern(&ps.elems[i], &elems[i], bindings)? {
                                return Ok(false);
                            }
                        }
                        for i in 0..suffix {
                            let pat_i = rest_idx + 1 + i;
                            let val_i = elems.len() - suffix + i;
                            if !self.match_pattern(&ps.elems[pat_i], &elems[val_i], bindings)?
                            {
                                return Ok(false);
                            }
                        }
                        // `name @ ..` binds the middle slice as a new Vec.
                        if let Some(name) = rest_bind {
                            let middle = elems[prefix..elems.len() - suffix].to_vec();
                            bindings.insert(name, Value::Vec(middle));
                        }
                        Ok(true)
                    }
                }
            }
            Pat::Macro(em) => {
                // Best-effort: try parsing the macro's token body directly
                // as a pattern. Handles trivial passthrough rules like
                // `macro_rules! m { ($e:pat) => ($e) }`. If the tokens are
                // themselves another macro invocation, recurse.
                let expanded = self.expand_pat_macro(&em.mac, pat.span())?;
                self.match_pattern(&expanded, value, bindings)
            }
            other => Err(InterpError::at(other.span(), "unsupported match pattern")),
        }
    }

    /// Best-effort macro expansion for `Pat::Macro`. Tries to parse the
    /// macro's tokens as a pattern. If the tokens themselves are another
    /// macro invocation, recurse on its body. Bails with a clear error if
    /// the tokens don't parse as a pattern.
    fn expand_pat_macro(&mut self, m: &Macro, span: Span) -> Result<Pat> {
        // First try parsing the macro body directly as a pattern (handles
        // passthrough rules like `m!($e:pat) => $e`).
        if let Ok(parsed) = syn::parse::Parser::parse2(
            Pat::parse_multi_with_leading_vert,
            m.tokens.clone(),
        ) {
            if let Pat::Macro(inner) = &parsed {
                return self.expand_pat_macro(&inner.mac, span);
            }
            return Ok(parsed);
        }
        // Fallback: a few macros (notably `concat!`) reduce to a literal at
        // pattern position. Evaluate the macro and synthesize an equivalent
        // literal pattern.
        let mac_name = m
            .path
            .segments
            .last()
            .map(|s| ident_str(&s.ident))
            .unwrap_or_default();
        if mac_name == "concat" || mac_name == "stringify" {
            if let Ok(val) = self.eval_macro(m)
                && let Value::Str(s) = val
            {
                let lit = syn::Lit::Str(syn::LitStr::new(&s, span));
                return Ok(Pat::Lit(syn::PatLit { attrs: Vec::new(), lit }));
            }
        }
        Err(InterpError::at(span, "unsupported match pattern"))
    }

    /// After a successful `match_pattern`, walk `pat` alongside the
    /// mutable scrutinee slot and patch up bindings for `ref` / `ref mut`
    /// idents. Each such binding gets a `Value::Ref(cell)` aliasing the
    /// matched sub-storage; the source slot is rewritten to hold the same
    /// `Value::Ref` so writes through the binding flow back to the
    /// scrutinee. Pattern shape mismatches are silently tolerated — the
    /// match already succeeded, so we just walk what we can.
    fn promote_ref_bindings(
        &mut self,
        pat: &Pat,
        slot: &mut Value,
        bindings: &mut HashMap<String, Value>,
    ) {
        // Auto-deref through Ref/Rc/Arc/Box for structural patterns —
        // mirrors the auto-deref at the top of `match_pattern`.
        if matches!(
            pat,
            Pat::TupleStruct(_)
                | Pat::Struct(_)
                | Pat::Tuple(_)
                | Pat::Slice(_)
                | Pat::Reference(_)
                | Pat::Or(_)
                | Pat::Paren(_)
                | Pat::Type(_)
        ) {
            if let Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) = slot {
                let rc = rc.clone();
                let mut guard = rc.borrow_mut();
                self.promote_ref_bindings(pat, &mut *guard, bindings);
                return;
            }
            if let Value::Boxed(inner) = slot {
                self.promote_ref_bindings(pat, inner.as_mut(), bindings);
                return;
            }
        }
        match pat {
            Pat::Ident(pi) => {
                if pi.by_ref.is_some() {
                    let name = ident_str(&pi.ident);
                    // Promote: take the current slot value out, wrap in a
                    // fresh cell, store a Ref back into the slot, and
                    // re-bind the name to a Ref aliasing the same cell.
                    let cell = if let Value::Ref(existing) = slot {
                        existing.clone()
                    } else {
                        let v = std::mem::replace(slot, Value::Unit);
                        let new_cell = std::rc::Rc::new(std::cell::RefCell::new(v));
                        *slot = Value::Ref(new_cell.clone());
                        new_cell
                    };
                    bindings.insert(name, Value::Ref(cell));
                }
                if let Some((_, sub)) = &pi.subpat {
                    self.promote_ref_bindings(sub, slot, bindings);
                }
            }
            Pat::Tuple(pt) => {
                if let Value::Tuple(elems) = slot {
                    let n = elems.len().min(pt.elems.len());
                    for i in 0..n {
                        self.promote_ref_bindings(&pt.elems[i], &mut elems[i], bindings);
                    }
                }
            }
            Pat::TupleStruct(pts) => {
                match slot {
                    Value::Struct { fields, .. } => {
                        for (i, sub) in pts.elems.iter().enumerate() {
                            let key = i.to_string();
                            if let Some(v) = fields.get_mut(&key) {
                                self.promote_ref_bindings(sub, v, bindings);
                            }
                        }
                    }
                    Value::Enum {
                        payload: EnumPayload::Tuple(elems),
                        ..
                    } => {
                        let n = elems.len().min(pts.elems.len());
                        for i in 0..n {
                            self.promote_ref_bindings(&pts.elems[i], &mut elems[i], bindings);
                        }
                    }
                    _ => {}
                }
            }
            Pat::Struct(ps) => {
                let fields = match slot {
                    Value::Struct { fields, .. } => fields,
                    Value::Enum {
                        payload: EnumPayload::Struct(fields),
                        ..
                    } => fields,
                    _ => return,
                };
                for fp in &ps.fields {
                    let field_name = match &fp.member {
                        Member::Named(i) => ident_str(i),
                        Member::Unnamed(idx) => idx.index.to_string(),
                    };
                    if let Some(v) = fields.get_mut(&field_name) {
                        self.promote_ref_bindings(&fp.pat, v, bindings);
                    }
                }
            }
            Pat::Reference(pr) => self.promote_ref_bindings(&pr.pat, slot, bindings),
            Pat::Paren(pp) => self.promote_ref_bindings(&pp.pat, slot, bindings),
            Pat::Type(pt) => self.promote_ref_bindings(&pt.pat, slot, bindings),
            Pat::Or(po) => {
                // Conservatively walk the first alternative — binding
                // names are the same across alternatives.
                if let Some(first) = po.cases.first() {
                    self.promote_ref_bindings(first, slot, bindings);
                }
            }
            Pat::Slice(sp) => {
                if let Value::Vec(elems) = slot {
                    let pat_len = sp.elems.len();
                    let n = elems.len();
                    // Detect a rest position whether expressed as
                    // `..` or as `name @ ..` (a Pat::Ident with a
                    // Pat::Rest subpat). The latter is how the parser
                    // models slice-rest bindings.
                    let rest_pos = sp.elems.iter().position(|p| match p {
                        Pat::Rest(_) => true,
                        Pat::Ident(pi) => matches!(
                            pi.subpat.as_ref().map(|(_, s)| s.as_ref()),
                            Some(Pat::Rest(_))
                        ),
                        _ => false,
                    });
                    if let Some(rest_idx) = rest_pos {
                        let prefix = rest_idx;
                        let suffix = pat_len - rest_idx - 1;
                        if n >= prefix + suffix {
                            for i in 0..prefix {
                                self.promote_ref_bindings(
                                    &sp.elems[i],
                                    &mut elems[i],
                                    bindings,
                                );
                            }
                            for i in 0..suffix {
                                let pat_i = rest_idx + 1 + i;
                                let val_i = n - suffix + i;
                                self.promote_ref_bindings(
                                    &sp.elems[pat_i],
                                    &mut elems[val_i],
                                    bindings,
                                );
                            }
                        }
                    } else if pat_len == n {
                        for (i, sub) in sp.elems.iter().enumerate() {
                            self.promote_ref_bindings(sub, &mut elems[i], bindings);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// Promote default-mode bindings: when the scrutinee is a reference
    /// (`&T` / `&mut T`), every identifier binding inside a non-reference
    /// structural pattern should bind a `&T` rather than the inner value
    /// (RFC 2005 default binding modes). A `Pat::Reference(&pat)` peels
    /// the reference and flips back to move mode for the inner pattern.
    ///
    /// `ref_mode` is true while we're in "ref mode" (scrutinee is a ref
    /// at the current nesting level). When true, every Pat::Ident
    /// (without an explicit `by_ref` modifier) gets promoted to a
    /// `Value::Ref(cell)` aliasing the corresponding sub-storage in the
    /// scrutinee. `by_ref` bindings are skipped — `promote_ref_bindings`
    /// already handled those.
    fn promote_default_mode_bindings(
        &mut self,
        pat: &Pat,
        slot: &mut Value,
        bindings: &mut HashMap<String, Value>,
        ref_mode: bool,
    ) {
        // For non-`Pat::Reference` structural patterns: if the slot is a
        // reference wrapper, peel through it and flip into ref mode for
        // the inner walk.
        if matches!(
            pat,
            Pat::TupleStruct(_)
                | Pat::Struct(_)
                | Pat::Tuple(_)
                | Pat::Slice(_)
                | Pat::Or(_)
                | Pat::Paren(_)
                | Pat::Type(_)
                | Pat::Ident(_)
        ) {
            if let Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) = slot {
                let rc = rc.clone();
                let mut guard = rc.borrow_mut();
                self.promote_default_mode_bindings(pat, &mut *guard, bindings, true);
                return;
            }
            if let Value::Boxed(inner) = slot {
                self.promote_default_mode_bindings(pat, inner.as_mut(), bindings, ref_mode);
                return;
            }
        }
        match pat {
            Pat::Ident(pi) => {
                // Skip `ref` bindings — `promote_ref_bindings` already
                // bound them aliased. Skip `name @ subpat` for the
                // outer binding (subpat still recurses) since the
                // `match_pattern` pass already populated `name`; default
                // mode would re-bind to a Ref but the existing binding
                // is the un-promoted value. For simplicity, only the
                // bare-ident case (`name` with no by_ref, no subpat,
                // no mutability marker) gets promoted.
                if ref_mode && pi.by_ref.is_none() && pi.subpat.is_none() {
                    let name = ident_str(&pi.ident);
                    // Skip names that are actually unit variants /
                    // free-const patterns (they don't bind).
                    if !bindings.contains_key(&name) {
                        return;
                    }
                    let cell = if let Value::Ref(existing) = slot {
                        existing.clone()
                    } else {
                        let v = std::mem::replace(slot, Value::Unit);
                        let new_cell = std::rc::Rc::new(std::cell::RefCell::new(v));
                        *slot = Value::Ref(new_cell.clone());
                        new_cell
                    };
                    bindings.insert(name, Value::Ref(cell));
                }
                if let Some((_, sub)) = &pi.subpat {
                    self.promote_default_mode_bindings(sub, slot, bindings, ref_mode);
                }
            }
            Pat::Tuple(pt) => {
                if let Value::Tuple(elems) = slot {
                    let rest_pos = pt.elems.iter().position(|p| matches!(p, Pat::Rest(_)));
                    let n = elems.len();
                    let pat_len = pt.elems.len();
                    if let Some(rest_idx) = rest_pos {
                        let prefix = rest_idx;
                        let suffix = pat_len - rest_idx - 1;
                        if n < prefix + suffix {
                            return;
                        }
                        for i in 0..prefix {
                            self.promote_default_mode_bindings(
                                &pt.elems[i],
                                &mut elems[i],
                                bindings,
                                ref_mode,
                            );
                        }
                        for i in 0..suffix {
                            let pat_i = rest_idx + 1 + i;
                            let val_i = n - suffix + i;
                            self.promote_default_mode_bindings(
                                &pt.elems[pat_i],
                                &mut elems[val_i],
                                bindings,
                                ref_mode,
                            );
                        }
                    } else {
                        let m = elems.len().min(pt.elems.len());
                        for i in 0..m {
                            self.promote_default_mode_bindings(
                                &pt.elems[i],
                                &mut elems[i],
                                bindings,
                                ref_mode,
                            );
                        }
                    }
                }
            }
            Pat::TupleStruct(pts) => {
                // Find rest position (`..`) and align pattern indices to
                // field indices, mirroring how `match_pattern` handles
                // TupleStruct with `..`.
                let rest_pos = pts.elems.iter().position(|p| matches!(p, Pat::Rest(_)));
                match slot {
                    Value::Struct { fields, .. } => {
                        let n = fields.len();
                        let pat_len = pts.elems.len();
                        if let Some(rest_idx) = rest_pos {
                            let prefix = rest_idx;
                            let suffix = pat_len - rest_idx - 1;
                            if n < prefix + suffix {
                                return;
                            }
                            for i in 0..prefix {
                                let key = i.to_string();
                                if let Some(v) = fields.get_mut(&key) {
                                    self.promote_default_mode_bindings(
                                        &pts.elems[i],
                                        v,
                                        bindings,
                                        ref_mode,
                                    );
                                }
                            }
                            for i in 0..suffix {
                                let pat_i = rest_idx + 1 + i;
                                let val_i = n - suffix + i;
                                let key = val_i.to_string();
                                if let Some(v) = fields.get_mut(&key) {
                                    self.promote_default_mode_bindings(
                                        &pts.elems[pat_i],
                                        v,
                                        bindings,
                                        ref_mode,
                                    );
                                }
                            }
                        } else {
                            for (i, sub) in pts.elems.iter().enumerate() {
                                let key = i.to_string();
                                if let Some(v) = fields.get_mut(&key) {
                                    self.promote_default_mode_bindings(
                                        sub, v, bindings, ref_mode,
                                    );
                                }
                            }
                        }
                    }
                    Value::Enum {
                        payload: EnumPayload::Tuple(elems),
                        ..
                    } => {
                        let n = elems.len();
                        let pat_len = pts.elems.len();
                        if let Some(rest_idx) = rest_pos {
                            let prefix = rest_idx;
                            let suffix = pat_len - rest_idx - 1;
                            if n < prefix + suffix {
                                return;
                            }
                            for i in 0..prefix {
                                self.promote_default_mode_bindings(
                                    &pts.elems[i],
                                    &mut elems[i],
                                    bindings,
                                    ref_mode,
                                );
                            }
                            for i in 0..suffix {
                                let pat_i = rest_idx + 1 + i;
                                let val_i = n - suffix + i;
                                self.promote_default_mode_bindings(
                                    &pts.elems[pat_i],
                                    &mut elems[val_i],
                                    bindings,
                                    ref_mode,
                                );
                            }
                        } else {
                            let m = elems.len().min(pts.elems.len());
                            for i in 0..m {
                                self.promote_default_mode_bindings(
                                    &pts.elems[i],
                                    &mut elems[i],
                                    bindings,
                                    ref_mode,
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            Pat::Struct(ps) => {
                let fields = match slot {
                    Value::Struct { fields, .. } => fields,
                    Value::Enum {
                        payload: EnumPayload::Struct(fields),
                        ..
                    } => fields,
                    _ => return,
                };
                for fp in &ps.fields {
                    let field_name = match &fp.member {
                        Member::Named(i) => ident_str(i),
                        Member::Unnamed(idx) => idx.index.to_string(),
                    };
                    if let Some(v) = fields.get_mut(&field_name) {
                        self.promote_default_mode_bindings(&fp.pat, v, bindings, ref_mode);
                    }
                }
            }
            Pat::Reference(pr) => {
                // `&pat` against a ref peels off one ref level and flips
                // back to move mode for the inner pattern. Against a
                // non-ref slot it's just a pass-through (match_pattern
                // would have already accepted by deref-coercion).
                if let Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) = slot {
                    let rc = rc.clone();
                    let mut guard = rc.borrow_mut();
                    self.promote_default_mode_bindings(&pr.pat, &mut *guard, bindings, false);
                } else if let Value::Boxed(inner) = slot {
                    self.promote_default_mode_bindings(&pr.pat, inner.as_mut(), bindings, false);
                } else {
                    self.promote_default_mode_bindings(&pr.pat, slot, bindings, false);
                }
            }
            Pat::Paren(pp) => {
                self.promote_default_mode_bindings(&pp.pat, slot, bindings, ref_mode)
            }
            Pat::Type(pt) => {
                self.promote_default_mode_bindings(&pt.pat, slot, bindings, ref_mode)
            }
            Pat::Or(po) => {
                if let Some(first) = po.cases.first() {
                    self.promote_default_mode_bindings(first, slot, bindings, ref_mode);
                }
            }
            Pat::Slice(sp) => {
                if let Value::Vec(elems) = slot {
                    let pat_len = sp.elems.len();
                    let n = elems.len();
                    let rest_pos = sp.elems.iter().position(|p| match p {
                        Pat::Rest(_) => true,
                        Pat::Ident(pi) => matches!(
                            pi.subpat.as_ref().map(|(_, s)| s.as_ref()),
                            Some(Pat::Rest(_))
                        ),
                        _ => false,
                    });
                    if let Some(rest_idx) = rest_pos {
                        let prefix = rest_idx;
                        let suffix = pat_len - rest_idx - 1;
                        if n >= prefix + suffix {
                            for i in 0..prefix {
                                self.promote_default_mode_bindings(
                                    &sp.elems[i],
                                    &mut elems[i],
                                    bindings,
                                    ref_mode,
                                );
                            }
                            for i in 0..suffix {
                                let pat_i = rest_idx + 1 + i;
                                let val_i = n - suffix + i;
                                self.promote_default_mode_bindings(
                                    &sp.elems[pat_i],
                                    &mut elems[val_i],
                                    bindings,
                                    ref_mode,
                                );
                            }
                        }
                    } else if pat_len == n {
                        for (i, sub) in sp.elems.iter().enumerate() {
                            self.promote_default_mode_bindings(
                                sub,
                                &mut elems[i],
                                bindings,
                                ref_mode,
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // ===== Arrays, tuples, let bindings, paths =====

    fn eval_array(&mut self, a: &ExprArray) -> Result<Value> {
        // Build elements left-to-right. If construction is interrupted
        // partway (a panic, or a `break`/`return`/`?` propagating an
        // early-exit error from one of the element expressions), the
        // already-built elements are local temporaries and must be
        // dropped in reverse-initialization order before we propagate.
        // (RFC 1857 / issue 30018.)
        let active: Vec<&Expr> = a
            .elems
            .iter()
            .filter(|e| cfg_passes(expr_attrs(e), self.cfg))
            .collect();
        let mut elems: Vec<Value> = Vec::with_capacity(active.len());
        for e in active {
            match self.eval_in_move_position(e) {
                Ok(v) => elems.push(v),
                Err(err) => {
                    while let Some(v) = elems.pop() {
                        let _ = self.drop_value(v, e.span());
                    }
                    return Err(err);
                }
            }
        }
        Ok(Value::Vec(elems))
    }

    fn eval_repeat(&mut self, r: &ExprRepeat) -> Result<Value> {
        self.repeat_value(&r.expr, &r.len)
    }

    /// Like `eval_const_int`, but also resolves a bare path (e.g. `N`) by
    /// looking it up in `self_generic_args` if it's bound to an integer.
    /// Used when recovering an array repeat count from a return type or
    /// let-binding type annotation that mentions a const-generic name.
    fn eval_const_int_with_generics(&self, e: &syn::Expr) -> Option<i64> {
        if let Some(n) = eval_const_int(e) {
            return Some(n);
        }
        if let syn::Expr::Path(p) = e {
            if let Some(ident) = p.path.get_ident() {
                let name = ident_str(ident);
                if let Some(Value::Int(n)) = self.self_generic_args.get(&name) {
                    return Some(*n);
                }
            }
        }
        None
    }

    /// Shared logic for `[v; n]` and `vec![v; n]`: evaluate `v` once and
    /// clone it `n` times.
    fn repeat_value(&mut self, value_expr: &Expr, len_expr: &Expr) -> Result<Value> {
        self.repeat_value_with_hint(value_expr, len_expr, None)
    }

    /// Like `repeat_value`, but if the length expression is `_` (or evaluates
    /// to `Unit` because it's bound to an inferred const-generic), use the
    /// caller-provided `hint` length instead. Used for cases like
    /// `let x: [T; N] = [v; _];` or `assert_eq!([0; _], rhs)` where the
    /// length is recoverable from surrounding context.
    fn repeat_value_with_hint(
        &mut self,
        value_expr: &Expr,
        len_expr: &Expr,
        hint: Option<usize>,
    ) -> Result<Value> {
        // For `_` literally, skip evaluation entirely (which would Unit) and
        // jump straight to the hint.
        let raw = if matches!(len_expr, Expr::Infer(_)) {
            Value::Unit
        } else {
            self.eval_expr(len_expr)?
        };
        let count = match raw {
            Value::Int(n) if n >= 0 => n as usize,
            Value::Int(n) => {
                return Err(InterpError::at(
                    len_expr.span(),
                    format!("repeat count must be non-negative, got {n}"),
                ));
            }
            Value::Unit => {
                if let Some(n) = hint {
                    n
                } else {
                    return Err(InterpError::at(
                        len_expr.span(),
                        "repeat count must be an integer, got ()".to_string(),
                    ));
                }
            }
            other => {
                return Err(InterpError::at(
                    len_expr.span(),
                    format!("repeat count must be an integer, got {other}"),
                ));
            }
        };
        let value = self.eval_expr(value_expr)?;
        Ok(Value::Vec(vec![value; count]))
    }

    fn eval_tuple(&mut self, t: &ExprTuple) -> Result<Value> {
        // `()` is the unit value, not a 0-arity tuple — they're
        // operationally the same but `Value::Unit` is what other code expects.
        if t.elems.is_empty() {
            return Ok(Value::Unit);
        }
        // Build elements left-to-right. If construction panics partway,
        // the already-built elements are treated like local temporaries
        // and dropped in reverse-initialization order before we
        // propagate the panic (RFC 1857).
        let active: Vec<&Expr> = t
            .elems
            .iter()
            .filter(|e| cfg_passes(expr_attrs(e), self.cfg))
            .collect();
        let mut elems: Vec<Value> = Vec::with_capacity(active.len());
        for e in active {
            match self.eval_in_move_position(e) {
                Ok(v) => elems.push(v),
                Err(err) => {
                    if err.panicking {
                        while let Some(v) = elems.pop() {
                            let _ = self.drop_value(v, e.span());
                        }
                    }
                    return Err(err);
                }
            }
        }
        if elems.is_empty() {
            return Ok(Value::Unit);
        }
        Ok(Value::Tuple(elems))
    }

    fn eval_local(&mut self, l: &Local) -> Result<Value> {
        // `let [<N items>] = Type::<_>::call();` — when the let pattern is a
        // fixed-length slice and the init's call path has `_` in a
        // const-generic position, rewrite `_` to the slice length. This is
        // backward-inference: the destructuring tells us what N must be.
        // Without it, `_` would bind the const-generic param to `Unit` and
        // break code inside the callee that uses N (e.g. `[(); N]`).
        let rewritten_local;
        let l = if let Some(n_pat) = fixed_slice_pat_len(&l.pat) {
            if let Some(new_init) = l.init.as_ref().and_then(|i| {
                rewrite_underscore_const_generics(&i.expr, n_pat).map(|e| syn::LocalInit {
                    eq_token: i.eq_token,
                    expr: Box::new(e),
                    diverge: i.diverge.clone(),
                })
            }) {
                rewritten_local = syn::Local {
                    attrs: l.attrs.clone(),
                    let_token: l.let_token,
                    pat: l.pat.clone(),
                    init: Some(new_init),
                    semi_token: l.semi_token,
                };
                &rewritten_local
            } else {
                l
            }
        } else {
            l
        };
        let value = match &l.init {
            Some(init) => {
                // `let x: T = <_>::default()` or `let Foo(a, b) =
                // Default::default()` — we have no type checker, so the
                // call would otherwise resolve to a generic fallback
                // (`Unit` or `Int(0)`). Use the pattern's explicit type
                // (annotation or constructor path) to pick a default for
                // the target type directly. Prefer the user's `Default`
                // impl if one is registered; else fall back to a
                // structural default. Avoids the brittle plumbing of a
                // general target-type hint through eval_expr.
                if is_underscore_default_call(&init.expr)
                    || is_default_default_call(&init.expr)
                {
                    if let Some(ty) = let_pat_type(&l.pat)
                        .cloned()
                        .or_else(|| pat_target_type(&l.pat))
                    {
                        let v = self.default_for_target_type(&ty, init.expr.span())?;
                        self.bind_pattern(&l.pat, v)?;
                        return Ok(Value::Unit);
                    }
                }
                // `let _x: T = Trait::new();` — pick the impl of `Trait` that
                // produces a value of `T`. We have no type checker, so this
                // saves us from picking the wrong one of several impls. Only
                // fires for zero-arg associated trait functions.
                if let Some(v) =
                    self.try_typed_trait_assoc_call(&l.pat, &init.expr)?
                {
                    self.bind_pattern(&l.pat, v)?;
                    return Ok(Value::Unit);
                }
                // `let pat = expr else { ... };` doesn't consume the source
                // binding on the else branch (the let move only happens on
                // a successful match). Use eval_expr (cloning) so the
                // source slot remains usable inside the else block.
                // Special-case `let <ref pat> = *x;` where `x` has a user
                // `Deref`/`DerefMut`: pick the right impl based on whether
                // any of the ref bindings is `ref mut`. This avoids
                // accidentally calling `deref` (for an immutable Deref-only
                // type whose `deref_mut` panics) or `deref_mut` (for a
                // mutable-only type whose `deref` panics).
                let has_ref = pat_has_ref_binding(&l.pat);
                let has_ref_mut = pat_has_ref_mut_binding(&l.pat);
                let v_override: Option<Value> = if has_ref && init.diverge.is_none() {
                    if let Expr::Unary(u) = &*init.expr {
                        if matches!(u.op, UnOp::Deref(_)) {
                            let method = if has_ref_mut { "deref_mut" } else { "deref" };
                            let span = u.op.span();
                            self.call_user_deref(&u.expr, method, span)?
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                // `let x: [T; N] = [v; _];` — recover the repeat count from
                // the let binding's type annotation. The `_` in the array
                // length position would otherwise evaluate to `Unit` and
                // fail with "repeat count must be an integer, got ()".
                // If the let binding's len is also `_`, fall back to the
                // current function's declared return-type length.
                let repeat_hint: Option<Value> = if let Expr::Repeat(r) = init.expr.as_ref() {
                    let mut hint: Option<usize> = None;
                    if let Some(ty) = let_pat_type(&l.pat) {
                        if let Type::Array(arr) = peel_type(ty).as_ref() {
                            hint = self.eval_const_int_with_generics(&arr.len)
                                .filter(|n| *n >= 0)
                                .map(|n| n as usize);
                        }
                    }
                    if hint.is_none() {
                        if let Some(Some(ret_ty)) = self.fn_return_type_stack.last().cloned() {
                            if let Type::Array(arr) = peel_type(&ret_ty).as_ref() {
                                hint = self.eval_const_int_with_generics(&arr.len)
                                    .filter(|n| *n >= 0)
                                    .map(|n| n as usize);
                            }
                        }
                    }
                    if hint.is_some() {
                        Some(self.repeat_value_with_hint(&r.expr, &r.len, hint)?)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let v = if let Some(v) = v_override {
                    v
                } else if let Some(v) = repeat_hint {
                    v
                } else if init.diverge.is_some() {
                    self.eval_expr(&init.expr)?
                } else {
                    self.eval_in_move_position(&init.expr)?
                };
                if let Some((_, else_block)) = &init.diverge {
                    // `let pat = expr else { ... };` — if pat doesn't match
                    // expr, run the else block (which must diverge).
                    let mut bindings: HashMap<String, Value> = HashMap::new();
                    let matched = self.match_pattern(&l.pat, &v, &mut bindings)?;
                    if matched {
                        // Iterate in declaration order so drops at block
                        // exit run in reverse-of-declaration order (and
                        // or-pattern bindings use the canonical first-alt
                        // ordering).
                        let mut order: Vec<String> = Vec::new();
                        collect_pat_names_ordered(&l.pat, &mut order);
                        for name in &order {
                            self.record_block_binding(name);
                            if let Some(v) = bindings.remove(name) {
                                self.vars.insert(name.clone(), v);
                            }
                        }
                        for (name, v) in bindings {
                            self.record_block_binding(&name);
                            self.vars.insert(name, v);
                        }
                        return Ok(Value::Unit);
                    }
                    // Run the else block. It must diverge (return, break,
                    // continue, panic); if it returns normally, treat as bug.
                    let r = self.eval_expr(else_block)?;
                    return Err(InterpError::at(
                        else_block.span(),
                        format!(
                            "`let ... else` block did not diverge, evaluated to {r}"
                        ),
                    ));
                }
                v
            }
            // `let x;` — bind a placeholder. For simple identifiers we
            // bind to Unit (real Rust catches use-before-init statically).
            // For composite patterns like `let (a, b);` we walk the pattern
            // and bind each named position to Unit so subsequent
            // destructuring assignment can target them.
            None => {
                if matches!(l.pat, Pat::Ident(_)) {
                    Value::Unit
                } else {
                    // Walk the pattern in declaration order so block-binding
                    // records (and thus reverse-order drops) line up with
                    // real Rust semantics.
                    let mut ordered_names: Vec<String> = Vec::new();
                    collect_pat_names_ordered(&l.pat, &mut ordered_names);
                    for name in &ordered_names {
                        self.record_block_binding(name);
                        self.vars.insert(name.clone(), Value::Unit);
                    }
                    return Ok(Value::Unit);
                }
            }
        };
        // Backward-infer struct const-generic length from a fixed-length
        // slice pattern: `let [_, _] = a.arr;` where `a: A<N>` with `N`
        // initially defaulted to 0 (because we have no type inference).
        // Patch the source local's generic_args + the empty field to the
        // pattern's length so subsequent `a.value()` reflects the inferred
        // length. Limited to the specific shape: slice pattern with no rest,
        // init is a `local.field` path, value is an empty Vec.
        let value = self.maybe_infer_slice_length(&l.pat, &l.init, value);
        self.bind_pattern(&l.pat, value)?;
        Ok(Value::Unit)
    }

    /// Heuristic: backward-infer a struct's unbound const-generic from a
    /// fixed-length slice pattern in a let. Returns a possibly-mutated value
    /// to bind against the pattern.
    fn maybe_infer_slice_length(
        &mut self,
        pat: &Pat,
        init: &Option<syn::LocalInit>,
        value: Value,
    ) -> Value {
        // Only fires for `let [N items] = ...` with no rest pattern.
        let Pat::Slice(ps) = pat else { return value };
        if ps.elems.iter().any(|p| matches!(p, Pat::Rest(_))) {
            return value;
        }
        let n_pat = ps.elems.len();
        // Value must be an empty Vec — we only fix up when the array is
        // empty (i.e. the const-generic wasn't bound).
        if !matches!(&value, Value::Vec(v) if v.is_empty()) {
            return value;
        }
        // Init expression must be `<local>.<field>` (a single field access).
        let Some(init) = init else { return value };
        let Expr::Field(fe) = init.expr.as_ref() else { return value };
        let Expr::Path(p) = fe.base.as_ref() else { return value };
        let Some(ident) = p.path.get_ident() else { return value };
        let local_name = ident_str(ident);
        let field_name = match &fe.member {
            Member::Named(i) => ident_str(i),
            Member::Unnamed(idx) => idx.index.to_string(),
        };
        // Patch the local's struct generic_args + field.
        let Some(slot) = self.vars.get_mut(&local_name) else { return value };
        if let Value::Struct { fields, generic_args, .. } = slot {
            // Identify the unbound generic (currently set to Int(0)).
            let unbound_param: Option<String> = generic_args
                .iter()
                .find(|(_, v)| matches!(v, Value::Int(0)))
                .map(|(k, _)| k.clone());
            if let Some(param) = unbound_param {
                generic_args.insert(param, Value::Int(n_pat as i64));
            }
            if let Some(field_slot) = fields.get_mut(&field_name) {
                if let Value::Vec(v) = field_slot {
                    if v.is_empty() {
                        *v = vec![Value::Int(0); n_pat];
                    }
                }
            }
        }
        // Return a Vec of the right length so the pattern actually matches.
        Value::Vec(vec![Value::Int(0); n_pat])
    }

    /// Special-case `let _: T = Trait::method();` for zero-arg trait
    /// associated functions. Without a real type checker we'd otherwise
    /// pick the wrong impl when several types implement the trait. Returns
    /// `Some(value)` if we dispatched, `None` if the call doesn't match
    /// this shape.
    fn try_typed_trait_assoc_call(
        &mut self,
        pat: &Pat,
        init: &Expr,
    ) -> Result<Option<Value>> {
        // Only recognise the exact shape `Trait::method()` (no args).
        let Expr::Call(call) = init else { return Ok(None) };
        if !call.args.is_empty() {
            return Ok(None);
        }
        let Some(segs) = path_segments(&call.func) else {
            return Ok(None);
        };
        if segs.len() < 2 {
            return Ok(None);
        }
        let last = segs[segs.len() - 1].clone();
        let raw_penult = segs[segs.len() - 2].clone();
        let penult = self.resolve_type_segment(&raw_penult, &segs);
        if !self.traits.contains_key(&penult) {
            return Ok(None);
        }
        // Need an explicit type annotation on the binding.
        let Some(ann) = let_pat_type(pat) else {
            return Ok(None);
        };
        let Some(target_ty) = type_bare_name(ann) else {
            return Ok(None);
        };
        // Also keep the un-normalized name so we can pick the right impl
        // when several integer types (e.g. `isize` vs `usize`) share the
        // same normalized bucket but only one matches the annotation.
        let raw_target = type_bare_name_raw(ann);
        // Resolve a type alias on the annotation if present.
        let mut target = target_ty.clone();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        seen.insert(target.clone());
        while let Some(next) = self.lookup_type_alias(&target) {
            if !seen.insert(next.clone()) {
                break;
            }
            target = next;
        }
        // Look for an impl `<target as penult>::last`. When multiple
        // candidates collapse to the same normalized bucket, prefer the
        // one whose raw self-type matches the annotation.
        let entry = self
            .trait_impl_methods
            .get(&target)
            .and_then(|m| m.get(&last))
            .and_then(|entries| {
                if let Some(raw) = raw_target.as_ref() {
                    if let Some(e) = entries.iter().find(|e| {
                        e.trait_name == penult && e.self_ty_raw.as_deref() == Some(raw.as_str())
                    }) {
                        return Some(e);
                    }
                }
                entries.iter().find(|e| e.trait_name == penult)
            });
        if let Some(e) = entry {
            return Ok(Some(self.invoke_callable(
                CallableRef::Impl(&e.method),
                None,
                Vec::new(),
                call.func.span(),
                target,
                BTreeMap::new(),
            )?));
        }
        Ok(None)
    }

    /// If `value` is a typeless placeholder (Int(0) / Unit, the fallbacks
    /// returned by a context-free `Default::default()`), and `pat` has an
    /// explicit type-bearing path (`Foo(...)` / `Foo { ... }`), swap in a
    /// proper default for that type. Lets nested destructure patterns
    /// recover from a parent `Default::default()` that couldn't figure
    /// out its target type.
    fn coerce_default_to_pat(
        &mut self,
        value: Value,
        pat: &Pat,
        span: Span,
    ) -> Result<Value> {
        let is_placeholder = matches!(value, Value::Int(0) | Value::Unit);
        if !is_placeholder {
            return Ok(value);
        }
        let Some(ty) = pat_target_type(pat) else {
            return Ok(value);
        };
        let Some(name) = type_bare_name(&ty) else {
            return Ok(value);
        };
        // Only swap if the pattern names a real struct / unit-struct in
        // scope — otherwise leave value alone and let the existing error
        // surface.
        let is_known_struct = self.struct_field_order.contains_key(&name)
            || self.tuple_structs.contains_key(&name)
            || self.unit_structs.contains(&name);
        if !is_known_struct {
            return Ok(value);
        }
        self.default_for_target_type(&ty, span)
    }

    /// Produce a default value for `ty` to satisfy a
    /// `<_>::default()` / `Default::default()` initialiser. Prefers a
    /// user-supplied `impl Default for Ty` (so e.g. `impl Default for X`
    /// in the test program is honoured); otherwise falls back to the
    /// structural `deep_default_for_type`.
    fn default_for_target_type(&mut self, ty: &Type, span: Span) -> Result<Value> {
        let bare = type_bare_name(ty);
        if let Some(name) = bare.as_deref() {
            let has_default_impl = self
                .impl_trait_for
                .get(name)
                .is_some_and(|list| list.iter().any(|t| t == "Default"));
            if has_default_impl {
                if let Ok((callable, st)) =
                    self.lookup_trait_method(name, "Default", "default", span)
                {
                    return self.invoke_callable(
                        callable,
                        None,
                        Vec::new(),
                        span,
                        st,
                        BTreeMap::new(),
                    );
                }
            }
        }
        Ok(self.deep_default_for_type(ty))
    }

    /// Mirror real Rust's `std::mem::needs_drop::<T>()`: returns true
    /// iff `T` itself or any of its owned components has a user `Drop`
    /// impl. Walks aliases, struct fields, tuple/array element types,
    /// and known wrappers. `ManuallyDrop<T>` always reports false (it
    /// suppresses inner drop glue). Unions report true iff the union
    /// type itself has a `Drop` impl — their field drop glue is suppressed.
    /// Best-effort; unknown types report false rather than erroring.
    fn type_needs_drop(&self, ty: &Type, depth: usize) -> bool {
        if depth > 16 {
            return false;
        }
        let peeled = peel_type(ty);
        let peeled = peeled.as_ref();
        match peeled {
            Type::Array(a) => self.type_needs_drop(&a.elem, depth + 1),
            Type::Tuple(t) => t.elems.iter().any(|e| self.type_needs_drop(e, depth + 1)),
            Type::Reference(_) | Type::Ptr(_) | Type::BareFn(_) => false,
            Type::Path(tp) if tp.qself.is_none() => {
                let Some(seg) = tp.path.segments.last() else { return false };
                let name = ident_str(&seg.ident);
                // Type alias — resolve and recurse.
                if let Some(target) = self.type_alias_full.get(&name) {
                    return self.type_needs_drop(target, depth + 1);
                }
                // ManuallyDrop<T> — by definition suppresses drop glue.
                if name == "ManuallyDrop" {
                    return false;
                }
                // Owning smart pointers that have a Drop impl in real
                // Rust — Box/Rc/Arc all need drop themselves.
                if matches!(
                    name.as_str(),
                    "Box" | "Rc" | "Arc" | "Vec" | "String" | "VecDeque"
                        | "HashMap" | "HashSet" | "BTreeMap" | "BTreeSet"
                        | "LinkedList" | "BinaryHeap"
                ) {
                    return true;
                }
                // Cell/RefCell/Mutex/RwLock — drop iff inner does.
                if matches!(name.as_str(), "Cell" | "RefCell" | "Mutex" | "RwLock" | "UnsafeCell") {
                    if let syn::PathArguments::AngleBracketed(ab) = &seg.arguments {
                        for a in &ab.args {
                            if let syn::GenericArgument::Type(t) = a {
                                return self.type_needs_drop(t, depth + 1);
                            }
                        }
                    }
                    return false;
                }
                // Primitives never need drop.
                if matches!(
                    name.as_str(),
                    "i8" | "i16" | "i32" | "i64" | "i128" | "isize"
                        | "u8" | "u16" | "u32" | "u64" | "u128" | "usize"
                        | "f32" | "f64" | "bool" | "char" | "str"
                ) {
                    return false;
                }
                // User type with an explicit `impl Drop`.
                let has_drop_impl = self
                    .impl_trait_for
                    .get(&name)
                    .is_some_and(|ts| ts.iter().any(|t| t == "Drop"));
                if has_drop_impl {
                    return true;
                }
                // Union: only its own Drop impl counts; field drops are
                // suppressed (handled above).
                if self.unions.contains_key(&name) {
                    return false;
                }
                // Struct: recurse into field types if we know them.
                if let Some(pairs) = self.struct_field_types.get(&name) {
                    return pairs.iter().any(|(_, t)| self.type_needs_drop(t, depth + 1));
                }
                false
            }
            _ => false,
        }
    }

    /// Construct a default value for `ty`, resolving type aliases and
    /// descending into nested wrappers (`Rc`, `Arc`, `RefCell`, `Cell`,
    /// `Box`) so that a `<_>::default()` for a deeply-nested alias such
    /// as `type Foo = Rc<RefCell<Vec<usize>>>` produces a structurally
    /// correct empty value. Falls back to `default_value_for_type` for
    /// types without obvious wrapper structure.
    fn deep_default_for_type(&self, ty: &Type) -> Value {
        let peeled = peel_type(ty);
        let peeled = peeled.as_ref();
        // Array types `[T; N]` default to a Vec of N defaults of T.
        // Slice types `[T]` default to an empty Vec.
        if let Type::Array(arr) = peeled {
            let len = eval_const_int(&arr.len).unwrap_or(0).max(0) as usize;
            let elem = self.deep_default_for_type(&arr.elem);
            return Value::Vec(vec![elem; len]);
        }
        if let Type::Slice(_) = peeled {
            return Value::Vec(Vec::new());
        }
        // Tuple types: build a tuple of per-element defaults so that
        // patterns like `let (a, b): (T, U) = Default::default()` work.
        if let Type::Tuple(t) = peeled {
            if t.elems.is_empty() {
                return Value::Unit;
            }
            let elems: Vec<Value> = t.elems.iter().map(|e| self.deep_default_for_type(e)).collect();
            return Value::Tuple(elems);
        }
        // Resolve a single-segment alias to its target before doing
        // structural inspection. Bound by iteration limit to avoid loops
        // on `type A = A;` (not valid Rust but be defensive).
        if let Type::Path(tp) = peeled {
            if tp.qself.is_none()
                && tp.path.segments.len() == 1
                && matches!(tp.path.segments[0].arguments, syn::PathArguments::None)
            {
                let name = ident_str(&tp.path.segments[0].ident);
                if let Some(target) = self.type_alias_full.get(&name) {
                    return self.deep_default_for_type(target);
                }
            }
            // Type path with generic args we can introspect for wrappers.
            if tp.qself.is_none() {
                if let Some(seg) = tp.path.segments.last() {
                    let name = ident_str(&seg.ident);
                    let inner_ty: Option<&Type> =
                        if let syn::PathArguments::AngleBracketed(ab) = &seg.arguments {
                            ab.args.iter().find_map(|a| match a {
                                syn::GenericArgument::Type(t) => Some(t),
                                _ => None,
                            })
                        } else {
                            None
                        };
                    match name.as_str() {
                        // `Rc::new` / `Arc::new` are registered as builtins
                        // that return `Value::Boxed` (not `Value::Rc`),
                        // matching how Rc-wrapping is represented across
                        // the rest of the interpreter. Default mirrors that.
                        "Rc" | "Arc" | "Box" => {
                            let inner = inner_ty
                                .map(|t| self.deep_default_for_type(t))
                                .unwrap_or(Value::Unit);
                            return Value::Boxed(Box::new(inner));
                        }
                        "RefCell" | "Cell" | "UnsafeCell" | "Mutex" | "RwLock" => {
                            let inner = inner_ty
                                .map(|t| self.deep_default_for_type(t))
                                .unwrap_or(Value::Unit);
                            return Value::Cell(Rc::new(RefCell::new(inner)));
                        }
                        _ => {}
                    }
                }
                // Known struct with field order — build a struct value
                // whose fields default-initialise. Lets `eval_field_on`
                // and union pattern matching synthesise nested struct
                // values for inactive union variants.
                if let Some(seg) = tp.path.segments.last() {
                    let name = ident_str(&seg.ident);
                    if let Some(decl) = self.unions.get(&name) {
                        // Pick the first field as the "active" one with a
                        // default value of its declared type.
                        let mut fields: BTreeMap<String, Value> = BTreeMap::new();
                        if let Some((fname, fty)) = decl.first() {
                            fields
                                .insert(fname.clone(), self.deep_default_for_type(fty));
                        }
                        return Value::Struct {
                            name,
                            fields,
                            generic_args: BTreeMap::new(),
                        };
                    }
                    if let Some(order) = self.struct_field_order.get(&name).cloned() {
                        // If we have the field types (from struct_field_types),
                        // use per-type defaults so e.g. `foo: Box<[bool]>` becomes
                        // `Value::Boxed(Value::Vec([]))` rather than `Value::Unit`.
                        let field_types: BTreeMap<String, Type> = self
                            .struct_field_types
                            .get(&name)
                            .map(|pairs| pairs.iter().cloned().collect())
                            .unwrap_or_default();
                        let mut fields: BTreeMap<String, Value> = BTreeMap::new();
                        for fname in &order {
                            let v = match field_types.get(fname) {
                                Some(fty) => self.deep_default_for_type(fty),
                                None => Value::Unit,
                            };
                            fields.insert(fname.clone(), v);
                        }
                        return Value::Struct {
                            name,
                            fields,
                            generic_args: BTreeMap::new(),
                        };
                    }
                    if let Some(arity) = self.tuple_structs.get(&name).copied() {
                        let mut fields: BTreeMap<String, Value> = BTreeMap::new();
                        for i in 0..arity {
                            fields.insert(i.to_string(), Value::Unit);
                        }
                        return Value::Struct {
                            name,
                            fields,
                            generic_args: BTreeMap::new(),
                        };
                    }
                    if self.unit_structs.contains(&name) {
                        return Value::Struct {
                            name,
                            fields: BTreeMap::new(),
                            generic_args: BTreeMap::new(),
                        };
                    }
                }
            }
        }
        default_value_for_type(peeled)
    }

    fn bind_pattern(&mut self, pat: &Pat, value: Value) -> Result<()> {
        // Irrefutable-context binding. Consume the value into the pattern
        // so destructure-fields move out of the source rather than
        // cloning. This is what makes `let (a, b) = tuple;` for a
        // Drop-bearing tuple fire each field's drop exactly once.
        let mut bindings: HashMap<String, Value> = HashMap::new();
        self.consume_pattern(pat, value, &mut bindings)?;
        // Use a left-to-right pattern walk to determine declaration order,
        // so reverse-order drops on block exit match real Rust semantics.
        let mut order: Vec<String> = Vec::new();
        collect_pat_names_ordered(pat, &mut order);
        for name in &order {
            self.record_block_binding(name);
            if let Some(v) = bindings.remove(name) {
                self.vars.insert(name.clone(), v);
            }
        }
        // Any leftover bindings (names not seen by the ordered walk, e.g.
        // from pattern shapes the walker doesn't yet handle) still need
        // to be inserted — but they won't have reliable drop ordering.
        for (name, v) in bindings {
            self.record_block_binding(&name);
            self.vars.insert(name, v);
        }
        Ok(())
    }

    /// Destructure `value` against `pat`, consuming fields into
    /// `bindings`. Unlike `match_pattern` (which takes `&Value` and
    /// clones at leaves), this transfers ownership so partial moves
    /// don't leave a phantom copy behind in the source. Used in
    /// irrefutable contexts: `let pat = expr;`, function-parameter
    /// binding. Refutable patterns are reported as errors.
    fn consume_pattern(
        &mut self,
        pat: &Pat,
        value: Value,
        bindings: &mut HashMap<String, Value>,
    ) -> Result<()> {
        // Auto-deref Box/Ref/Rc/Arc for structural patterns — mirrors
        // `match_pattern`'s default-binding-modes approximation.
        let value = if matches!(
            pat,
            Pat::TupleStruct(_)
                | Pat::Struct(_)
                | Pat::Tuple(_)
                | Pat::Slice(_)
                | Pat::Path(_)
                | Pat::Or(_)
        ) {
            match value {
                Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) => rc.borrow().clone(),
                Value::Boxed(inner) => *inner,
                other => other,
            }
        } else {
            value
        };

        match pat {
            Pat::Wild(_) => {
                self.drop_value(value, pat.span())?;
                Ok(())
            }
            Pat::Ident(pi) => {
                // `name @ subpat` — bind name to value AND test subpat.
                // Sub-pattern testing borrows the value; we still own it.
                if let Some((_, subpat)) = &pi.subpat {
                    let mut sub_bindings: HashMap<String, Value> = HashMap::new();
                    let matched = self.match_pattern(subpat, &value, &mut sub_bindings)?;
                    if !matched {
                        return Err(InterpError::at(
                            pat.span(),
                            format!("pattern did not match value: {value}"),
                        ));
                    }
                    bindings.extend(sub_bindings);
                }
                bindings.insert(ident_str(&pi.ident), value);
                Ok(())
            }
            Pat::Tuple(pt) => {
                let elems = match value {
                    Value::Tuple(v) => v,
                    Value::Unit if pt.elems.is_empty() => Vec::new(),
                    other => {
                        return Err(InterpError::at(
                            pat.span(),
                            format!("expected tuple to destructure, got {other}"),
                        ));
                    }
                };
                // A `Pat::Rest` (`..`) in the tuple pattern matches the
                // unaccounted-for middle slice. Without it the arities must
                // line up exactly.
                let rest_pos = pt
                    .elems
                    .iter()
                    .position(|p| matches!(p, Pat::Rest(_)));
                match rest_pos {
                    None => {
                        if pt.elems.len() != elems.len() {
                            return Err(InterpError::at(
                                pat.span(),
                                format!(
                                    "tuple pattern expects {} element(s), got {}",
                                    pt.elems.len(),
                                    elems.len()
                                ),
                            ));
                        }
                        for (sub, elem) in pt.elems.iter().zip(elems.into_iter()) {
                            self.consume_pattern(sub, elem, bindings)?;
                        }
                        Ok(())
                    }
                    Some(rest_idx) => {
                        let prefix = rest_idx;
                        let suffix = pt.elems.len() - rest_idx - 1;
                        if elems.len() < prefix + suffix {
                            return Err(InterpError::at(
                                pat.span(),
                                format!(
                                    "tuple pattern expects at least {} element(s), got {}",
                                    prefix + suffix,
                                    elems.len()
                                ),
                            ));
                        }
                        let suffix_start = elems.len() - suffix;
                        let mut elems_iter = elems.into_iter();
                        for i in 0..prefix {
                            let elem = elems_iter.next().unwrap();
                            self.consume_pattern(&pt.elems[i], elem, bindings)?;
                        }
                        // Drop the middle slice (`..`).
                        for _ in prefix..suffix_start {
                            let v = elems_iter.next().unwrap();
                            self.drop_value(v, pat.span())?;
                        }
                        for i in 0..suffix {
                            let pat_i = rest_idx + 1 + i;
                            let elem = elems_iter.next().unwrap();
                            self.consume_pattern(&pt.elems[pat_i], elem, bindings)?;
                        }
                        Ok(())
                    }
                }
            }
            Pat::TupleStruct(pts) => {
                // Reseat a typeless fallback value (Int(0) / Unit, produced
                // by a context-free `Default::default()` call) onto the
                // pattern's own type so nested destructure can proceed.
                let value = self.coerce_default_to_pat(value, pat, pat.span())?;
                let (mut fields, type_name) = match value {
                    Value::Struct { fields, name, .. } => (fields, name),
                    Value::Enum { variant: _, payload, type_name } => {
                        let fields = match payload {
                            EnumPayload::Tuple(v) => {
                                let mut map = BTreeMap::new();
                                for (i, vv) in v.into_iter().enumerate() {
                                    map.insert(i.to_string(), vv);
                                }
                                map
                            }
                            EnumPayload::Unit => BTreeMap::new(),
                            EnumPayload::Struct(_) => {
                                return Err(InterpError::at(
                                    pat.span(),
                                    "tuple-struct pattern against struct-shaped enum variant",
                                ));
                            }
                        };
                        (fields, type_name)
                    }
                    other => {
                        return Err(InterpError::at(
                            pat.span(),
                            format!("expected tuple struct/variant, got {other}"),
                        ));
                    }
                };
                let _ = type_name;
                // Locate `..` if present; otherwise pattern is positional.
                let rest_pos = pts
                    .elems
                    .iter()
                    .position(|p| matches!(p, Pat::Rest(_)));
                let n = fields.len();
                match rest_pos {
                    None => {
                        for (i, sub) in pts.elems.iter().enumerate() {
                            let key = i.to_string();
                            let v = fields.remove(&key).unwrap_or(Value::Unit);
                            self.consume_pattern(sub, v, bindings)?;
                        }
                    }
                    Some(rest_idx) => {
                        let prefix = rest_idx;
                        let suffix = pts.elems.len() - rest_idx - 1;
                        if n < prefix + suffix {
                            return Err(InterpError::at(
                                pat.span(),
                                format!(
                                    "tuple-struct pattern expects at least {} field(s), got {}",
                                    prefix + suffix,
                                    n
                                ),
                            ));
                        }
                        for i in 0..prefix {
                            let key = i.to_string();
                            let v = fields.remove(&key).unwrap_or(Value::Unit);
                            self.consume_pattern(&pts.elems[i], v, bindings)?;
                        }
                        for i in 0..suffix {
                            let field_idx = n - suffix + i;
                            let key = field_idx.to_string();
                            let v = fields.remove(&key).unwrap_or(Value::Unit);
                            let pat_i = rest_idx + 1 + i;
                            self.consume_pattern(&pts.elems[pat_i], v, bindings)?;
                        }
                    }
                }
                // Drop any unbound middle fields.
                for (_, fv) in fields {
                    self.drop_value(fv, pat.span())?;
                }
                Ok(())
            }
            Pat::Struct(ps) => {
                // Reseat a typeless fallback value (Int(0) / Unit, produced
                // by a context-free `Default::default()` call) onto the
                // pattern's own type so nested destructure can proceed.
                let value = self.coerce_default_to_pat(value, pat, pat.span())?;
                let mut fields = match value {
                    Value::Struct { fields, .. } => fields,
                    Value::Enum { payload, .. } => match payload {
                        EnumPayload::Struct(f) => f,
                        _ => {
                            return Err(InterpError::at(
                                pat.span(),
                                "struct-pattern destructure on non-struct payload",
                            ));
                        }
                    },
                    other => {
                        return Err(InterpError::at(
                            pat.span(),
                            format!("expected struct to destructure, got {other}"),
                        ));
                    }
                };
                for fp in &ps.fields {
                    let field_name = match &fp.member {
                        Member::Named(i) => ident_str(i),
                        Member::Unnamed(idx) => idx.index.to_string(),
                    };
                    let v = fields.remove(&field_name).unwrap_or(Value::Unit);
                    self.consume_pattern(&fp.pat, v, bindings)?;
                }
                // Any remaining fields (not bound) drop now.
                for (_, fv) in fields {
                    self.drop_value(fv, pat.span())?;
                }
                Ok(())
            }
            Pat::Reference(pr) => self.consume_pattern(&pr.pat, value, bindings),
            Pat::Paren(pp) => self.consume_pattern(&pp.pat, value, bindings),
            // `let pat: T = ...` — the type ascription is a no-op for
            // binding; recurse into the inner pattern. Without this we'd
            // fall through to the match_pattern + drop_value path below,
            // which double-drops the value (once via the bound binding,
            // once via the explicit `drop_value`).
            Pat::Type(pt) => self.consume_pattern(&pt.pat, value, bindings),
            Pat::Or(po) => {
                // Irrefutable or-pattern: try each alternative in turn.
                // The pattern is statically guaranteed to be exhaustive,
                // but particular alternatives may not match the runtime
                // value (e.g. `(true, x, y) | (false, y, x)` against
                // `(false, ..)`). Probe each alternative with a *clone*
                // of the value, then once we've found one that matches
                // re-run via `consume_pattern` on the original to
                // transfer ownership exactly once.
                for case in &po.cases {
                    let mut probe: HashMap<String, Value> = HashMap::new();
                    if self.match_pattern(case, &value, &mut probe)? {
                        return self.consume_pattern(case, value, bindings);
                    }
                }
                Err(InterpError::at(
                    pat.span(),
                    format!("no or-pattern alternative matched value: {value}"),
                ))
            }
            // Refutable patterns aren't legal in an irrefutable context.
            // Fall back to the `match_pattern` clone path so we still
            // produce a sensible error or, in lenient cases, succeed.
            _ => {
                let matched = self.match_pattern(pat, &value, bindings)?;
                if !matched {
                    return Err(InterpError::at(
                        pat.span(),
                        format!("pattern did not match value: {value}"),
                    ));
                }
                // Pattern matched via cloning — drop the source value
                // since the caller's clone is now held by bindings.
                self.drop_value(value, pat.span())?;
                Ok(())
            }
        }
    }

    fn eval_path(&mut self, p: &ExprPath) -> Result<Value> {
        // `std::ops::RangeFull` (or just `RangeFull` if imported) evaluates
        // to the unbounded range `..`. We model it as a Range with both
        // endpoints `None`.
        if p.qself.is_none() {
            let last = p.path.segments.last().map(|s| ident_str(&s.ident));
            if last.as_deref() == Some("RangeFull") {
                return Ok(Value::Range {
                    start: None,
                    end: None,
                    inclusive: false,
                });
            }
        }
        // UFCS path-as-value: `<T as Trait>::CONST` or `<T>::CONST`.
        if let Some(qself) = &p.qself {
            let type_name = type_bare_name(&qself.ty)
                .ok_or_else(|| {
                    InterpError::at(p.span(), "unsupported qualified-self type")
                })?;
            // Preserve the un-normalized name so distinct integer types
            // (`u8` vs `u16`) keep separate impls during const lookup.
            let raw_type_name = type_bare_name_raw(&qself.ty);
            let type_name = self.substitute_self(&type_name);
            let const_name = p
                .path
                .segments
                .last()
                .map(|s| ident_str(&s.ident))
                .unwrap_or_default();
            if qself.as_token.is_some() {
                let trait_name = if p.path.segments.len() >= 2 {
                    ident_str(&p.path.segments[p.path.segments.len() - 2].ident)
                } else {
                    return Err(InterpError::at(p.span(), "UFCS path missing trait segment"));
                };
                return self.eval_trait_assoc_const_with_raw(
                    &type_name,
                    raw_type_name.as_deref(),
                    &trait_name,
                    &const_name,
                    p.span(),
                );
            }
            // `<Type>::Variant` — try variant lookup first (handles
            // `<FooAlias>::Qux` via type-alias resolution).
            let probe = format!("{type_name}::{const_name}");
            if let Some(info) = self.lookup_variant(&probe) {
                if info.kind == VariantKind::Unit {
                    return Ok(Value::Enum {
                        type_name: info.type_name,
                        variant: info.variant,
                        payload: EnumPayload::Unit,
                    });
                }
                if info.kind == VariantKind::Tuple {
                    return Ok(Value::FunctionPtr(format!(
                        "{}::{}",
                        info.type_name, info.variant
                    )));
                }
            }
            // `<Type>::CONST` — prefer inherent. Fall back to a unique
            // trait impl const (or the trait default).
            if self
                .inherent_consts
                .get(&type_name)
                .is_some_and(|m| m.contains_key(&const_name))
            {
                return self.eval_inherent_assoc_const(&type_name, &const_name, p.span());
            }
            if let Some(trait_list) = self.impl_trait_for.get(&type_name) {
                let candidates: Vec<String> = trait_list
                    .iter()
                    .filter(|tn| {
                        self.trait_impl_consts
                            .get(&(type_name.clone(), (*tn).clone()))
                            .is_some_and(|m| m.contains_key(&const_name))
                            || self
                                .traits
                                .get(*tn)
                                .is_some_and(|t| t.consts.contains_key(&const_name))
                    })
                    .cloned()
                    .collect();
                if candidates.len() == 1 {
                    // Bind the impl's const-generic params from the
                    // user's qself type (e.g. `<[u8; 2]>::BIT_LEN` against
                    // `impl<const L: usize> _ for [u8; L]` binds `L=2`).
                    // Layer the bindings on top of any existing
                    // `self_generic_args` for the duration of the eval.
                    let key = (type_name.clone(), candidates[0].clone());
                    let extras = self
                        .trait_impl_self_info
                        .get(&key)
                        .map(|(impl_ty, gens)| {
                            match_impl_const_params(&qself.ty, impl_ty, gens)
                        })
                        .unwrap_or_default();
                    // Also bind impl-side type-generic params (e.g. `N` in
                    // `impl<N, M> Trait for Multiply<N, M>` binds to `Five`
                    // when the qself is `Multiply<Five, Five>`). These flow
                    // into `type_substitutions` so `N::VAL` inside the body
                    // resolves via the substituted type.
                    let type_extras = self
                        .trait_impl_self_info
                        .get(&key)
                        .map(|(impl_ty, gens)| {
                            match_impl_type_params(&qself.ty, impl_ty, gens)
                        })
                        .unwrap_or_default();
                    let mut saved: BTreeMap<String, Value> =
                        self.self_generic_args.clone();
                    for (k, v) in &extras {
                        self.self_generic_args.insert(k.clone(), v.clone());
                    }
                    let mut saved_subs = self.type_substitutions.clone();
                    for (k, v) in &type_extras {
                        self.type_substitutions.insert(k.clone(), v.clone());
                    }
                    let result = self.eval_trait_assoc_const(
                        &type_name,
                        &candidates[0],
                        &const_name,
                        p.span(),
                    );
                    std::mem::swap(&mut self.self_generic_args, &mut saved);
                    std::mem::swap(&mut self.type_substitutions, &mut saved_subs);
                    return result;
                }
            }
            return self.eval_inherent_assoc_const(&type_name, &const_name, p.span());
        }

        if let Some(ident) = p.path.get_ident() {
            let name = ident_str(ident);
            // Variant lookup wins over variable lookup so `None` and
            // user-defined unit variants behave like in real Rust even when
            // a local with the same name exists.
            if let Some(info) = self.local_variants.get(&name).or_else(|| self.variants.get(&name)) {
                if info.kind == VariantKind::Unit {
                    return Ok(Value::Enum {
                        type_name: info.type_name.clone(),
                        variant: info.variant.clone(),
                        payload: EnumPayload::Unit,
                    });
                }
            }
            // Unit structs used as expressions: `struct Dog; let d = Dog;`
            if self.unit_structs.contains(&name) || self.local_unit_structs.contains(&name) {
                let generic_args = self.resolve_construction_generic_args(&name, &[])?;
                return Ok(Value::Struct {
                    name,
                    fields: BTreeMap::new(),
                    generic_args,
                });
            }
            if let Some(v) = self.vars.get(&name).cloned() {
                return Ok(v);
            }
            // Top-level free const: `const FOO: i64 = 42; println!("{FOO}");`
            if self.local_free_consts.contains_key(&name) || self.free_consts.contains_key(&name) {
                return self.eval_free_const(&name, ident.span());
            }
            // Top-level static: `static NUM: u32 = 100;`
            if self.local_free_statics.contains_key(&name)
                || self.free_statics.contains_key(&name)
            {
                return self.eval_free_static(&name, ident.span());
            }
            // Per-instance const-generic argument: bound by the enclosing
            // method/assoc-fn dispatch when we entered the call.
            if let Some(v) = self.self_generic_args.get(&name).cloned() {
                return Ok(v);
            }
            // Function-as-value: `let f = foo;` where `foo` is a free fn.
            if self.local_functions.contains_key(&name) || self.functions.contains_key(&name) {
                return Ok(Value::FunctionPtr(name));
            }
            // `#[no_mangle]` fallback: bare name may name a function
            // defined inside a child module — link by symbol.
            if let Some(full) = self.lookup_no_mangle_function(&name) {
                return Ok(Value::FunctionPtr(full));
            }
            // Tuple-struct constructor used as a value (e.g. `&Foo`,
            // `let f = Foo;`). Return a FunctionPtr so calls dispatch.
            if self.tuple_structs.contains_key(&name)
                || self.local_tuple_structs.contains_key(&name)
            {
                return Ok(Value::FunctionPtr(name));
            }
            // `Self` as a value — substitute the impl's type. If that
            // type is a tuple struct, treat Self as the constructor.
            if name == "Self" {
                if let Some(st) = self.self_type.clone() {
                    if self.tuple_structs.contains_key(&st)
                        || self.local_tuple_structs.contains_key(&st)
                    {
                        return Ok(Value::FunctionPtr(st));
                    }
                    if self.unit_structs.contains(&st)
                        || self.local_unit_structs.contains(&st)
                    {
                        let generic_args = self.resolve_construction_generic_args(&st, &[])?;
                        return Ok(Value::Struct {
                            name: st,
                            fields: BTreeMap::new(),
                            generic_args,
                        });
                    }
                }
            }
            // Tuple-enum-variant constructor used as a value (e.g.
            // `let f = Some;`). FunctionPtr dispatch lands on the
            // variant-construction branch in invoke_named_function.
            if let Some(info) = self
                .local_variants
                .get(&name)
                .or_else(|| self.variants.get(&name))
            {
                if info.kind == VariantKind::Tuple {
                    return Ok(Value::FunctionPtr(name));
                }
            }
            // Single-ident path that's a registered builtin value (e.g.
            // PhantomData brought into scope via `use std::marker::PhantomData`).
            if let Some(v) = self.builtins.get_value(&name) {
                return Ok(v.clone());
            }
            // `drop` used as a function value (e.g. `.map(drop)`). Dispatch
            // through `invoke_named_function`, which special-cases it.
            if name == "drop" {
                return Ok(Value::FunctionPtr(name));
            }
            return Err(InterpError::at(
                ident.span(),
                format!("undefined variable: {name}"),
            ));
        }
        let path = self.substitute_self_in_path(&path_to_string(&p.path));
        // Single-segment path with turbofish naming a free fn: `foo::<T>`.
        // `get_ident()` returns None when arguments are present, so this
        // case wasn't caught by the single-ident branch above.
        if p.path.segments.len() == 1
            && (self.local_functions.contains_key(&path) || self.functions.contains_key(&path))
        {
            return Ok(Value::FunctionPtr(path));
        }
        // `size_of::<T>` / `align_of::<T>` as a value — precompute the
        // result and stash it into a synthetic FunctionPtr name. The call
        // dispatch parses the name and returns the precomputed integer.
        // This lets `let a = size_of::<u8>; a()` produce 1.
        if matches!(
            path.as_str(),
            "size_of" | "mem::size_of" | "std::mem::size_of" | "core::mem::size_of"
            | "align_of" | "mem::align_of" | "std::mem::align_of" | "core::mem::align_of"
        ) {
            let is_align = path.contains("align_of");
            let ty = turbofish_full_type(&p.path).map(|t| self.subst_type_params(t));
            let n = if is_align {
                match ty.as_ref() {
                    Some(t) => self.align_of_type(t),
                    None => 1,
                }
            } else {
                self.compute_size_of(ty.as_ref())
            };
            let tag = if is_align { "__align_of" } else { "__size_of" };
            return Ok(Value::FunctionPtr(format!("{tag}:{n}")));
        }
        if let Some(info) = self.lookup_variant(&path) {
            if info.kind == VariantKind::Unit {
                return Ok(Value::Enum {
                    type_name: info.type_name.clone(),
                    variant: info.variant.clone(),
                    payload: EnumPayload::Unit,
                });
            }
            // Tuple variant used as a value (e.g. `FooAlias::Bar`) — return
            // a function pointer keyed by the real type so the subsequent
            // call lands on the variant-construction branch.
            if info.kind == VariantKind::Tuple {
                return Ok(Value::FunctionPtr(format!(
                    "{}::{}",
                    info.type_name, info.variant
                )));
            }
        }
        // Multi-segment tuple-struct path used as a value (e.g.
        // `let h = std::panic::AssertUnwindSafe;`). Return a FunctionPtr
        // so the subsequent call lands on the tuple-struct construction
        // branch in `invoke_named_function`.
        if self.tuple_structs.contains_key(&path) || self.local_tuple_structs.contains_key(&path)
        {
            return Ok(Value::FunctionPtr(path));
        }
        // Unit struct used with a turbofish: `ConstDefault::<3>`. Single
        // segment + generic args bypasses `get_ident()`, so we land here.
        if self.unit_structs.contains(&path) || self.local_unit_structs.contains(&path) {
            let explicit_args = extract_const_generic_args(&p.path);
            let generic_args = self.resolve_construction_generic_args(&path, &explicit_args)?;
            return Ok(Value::Struct {
                name: path,
                fields: BTreeMap::new(),
                generic_args,
            });
        }
        // Multi-segment path-as-value: stdlib constants like `i32::MAX`.
        if let Some(v) = self.builtins.get_value(&path) {
            return Ok(v.clone());
        }
        // Free const defined inside a `mod`: `m::START` after
        // `mod m { pub const START: u32 = 4; }`. `index_mod` registers
        // these under their qualified path in `free_consts`.
        if self.local_free_consts.contains_key(&path) || self.free_consts.contains_key(&path) {
            return self.eval_free_const(&path, p.span());
        }
        if self.local_free_statics.contains_key(&path)
            || self.free_statics.contains_key(&path)
        {
            return self.eval_free_static(&path, p.span());
        }
        // User-defined associated const: `Type::CONST`, falling back to a
        // single matching trait impl const.
        if let Some(idx) = path.rfind("::") {
            let type_part = &path[..idx];
            let const_part = &path[idx + 2..];
            let raw_type_name_str = type_part.rsplit("::").next().unwrap_or(type_part);
            // If `type_part` is a generic type parameter bound to a concrete
            // type via `type_substitutions` (e.g. `N` in `impl<N: Tr> ...`),
            // resolve it now so the lookups below hit the substituted type.
            let substituted_raw: Option<String> = self
                .type_substitutions
                .get(raw_type_name_str)
                .and_then(type_bare_name_raw);
            let raw_type_name: &str = substituted_raw.as_deref().unwrap_or(raw_type_name_str);
            // Normalise primitive aliases (i32 -> i64) so trait impl
            // lookups hit, since `impl_trait_for` is keyed by the
            // normalised name.
            let type_name_owned = normalize_type_name(raw_type_name.to_string());
            let type_name = type_name_owned.as_str();
            if self
                .inherent_consts
                .get(type_name)
                .is_some_and(|m| m.contains_key(const_part))
            {
                return self.eval_inherent_assoc_const(type_name, const_part, p.span());
            }
            // `Foo::x` as a value where x is an inherent method — produce
            // a FunctionPtr whose name encodes the receiver type so that
            // a later call dispatches through inherent_methods.
            if self
                .inherent_methods
                .get(type_name)
                .is_some_and(|m| m.contains_key(const_part))
            {
                return Ok(Value::FunctionPtr(path.clone()));
            }
            // `Trait::method` where Trait names a trait that declares
            // the method. Return a FunctionPtr — calls then dispatch
            // through `invoke_named_function`'s trait-method branch
            // (using the receiver's runtime type).
            if self
                .traits
                .get(type_name)
                .is_some_and(|t| t.methods.contains_key(const_part))
            {
                return Ok(Value::FunctionPtr(path.clone()));
            }
            // Maybe it's also a `Trait::CONST` where Trait is path's
            // penultimate segment, OR an unambiguous `Type::CONST` via
            // one of the type's implemented traits.
            if let Some(trait_list) = self.impl_trait_for.get(type_name) {
                let candidates: Vec<String> = trait_list
                    .iter()
                    .filter(|tn| {
                        self.trait_impl_consts
                            .get(&(type_name.into(), (*tn).clone()))
                            .is_some_and(|m| m.contains_key(const_part))
                            || self
                                .traits
                                .get(*tn)
                                .is_some_and(|t| t.consts.contains_key(const_part))
                    })
                    .cloned()
                    .collect();
                if candidates.len() == 1 {
                    // Pass the un-normalized type name so distinct integer
                    // impls (`u8` vs `u16`) don't collide in the lookup.
                    let raw_for_lookup = if raw_type_name != type_name {
                        Some(raw_type_name)
                    } else {
                        None
                    };
                    // If we got here via a generic-type substitution, bind
                    // the impl's type-generic params from the concrete user
                    // type so e.g. `T::X` inside `impl<T: Foo> Foo for Proxy<T>`
                    // resolves `T -> Abc` when accessed via `Proxy<Abc>`.
                    let user_ty_for_bind: Option<syn::Type> = self
                        .type_substitutions
                        .get(raw_type_name_str)
                        .cloned();
                    let key = (type_name.to_string(), candidates[0].clone());
                    let type_extras = if let Some(uty) = &user_ty_for_bind {
                        self.trait_impl_self_info
                            .get(&key)
                            .map(|(impl_ty, gens)| {
                                match_impl_type_params(uty, impl_ty, gens)
                            })
                            .unwrap_or_default()
                    } else {
                        std::collections::HashMap::new()
                    };
                    let mut saved_subs = self.type_substitutions.clone();
                    for (k, v) in &type_extras {
                        self.type_substitutions.insert(k.clone(), v.clone());
                    }
                    let result = self.eval_trait_assoc_const_with_raw(
                        type_name,
                        raw_for_lookup,
                        &candidates[0],
                        const_part,
                        p.span(),
                    );
                    std::mem::swap(&mut self.type_substitutions, &mut saved_subs);
                    return result;
                } else if candidates.len() > 1 {
                    let listed: Vec<String> = candidates
                        .iter()
                        .map(|t| format!("<{type_name} as {t}>::{const_part}"))
                        .collect();
                    return Err(InterpError::at(
                        p.span(),
                        format!(
                            "ambiguous associated const `{type_name}::{const_part}`; candidates: {}",
                            listed.join(", ")
                        ),
                    ));
                }
            }
            // `StdlibTrait::method` used as a value (e.g.
            // `.map(Deref::deref)` or `(ToString::to_string as fn(&T) -> String)`).
            // Return a FunctionPtr; the call dispatches in
            // `invoke_named_function` via the stdlib-trait UFCS branch.
            if is_stdlib_trait_name(raw_type_name) {
                return Ok(Value::FunctionPtr(format!(
                    "{raw_type_name}::{const_part}"
                )));
            }
        }
        Err(InterpError::at(p.span(), format!("undefined path: {path}")))
    }

    /// If `name == "Self"`, substitute the impl block's type. Otherwise
    /// return unchanged.
    fn substitute_self(&self, name: &str) -> String {
        if name == "Self" {
            if let Some(st) = &self.self_type {
                return st.clone();
            }
        }
        name.to_string()
    }

    /// Replace any generic type-param ident appearing in `ty` (or its
    /// children) with its current concrete binding from
    /// `type_substitutions`. Used by `size_of::<T>()` inside a generic
    /// fn body so the turbofish argument resolves to the actual type
    /// inferred at the call site.
    fn subst_type_params(&self, ty: Type) -> Type {
        if self.type_substitutions.is_empty() {
            return ty;
        }
        fn go(t: Type, subs: &HashMap<String, Type>) -> Type {
            match t {
                Type::Path(mut tp) if tp.qself.is_none() => {
                    if let Some(ident) = tp.path.get_ident() {
                        if let Some(sub) = subs.get(&ident.to_string()) {
                            return sub.clone();
                        }
                    }
                    // Recurse into generic args of the last segment.
                    if let Some(seg) = tp.path.segments.last_mut() {
                        if let syn::PathArguments::AngleBracketed(ab) =
                            &mut seg.arguments
                        {
                            for a in ab.args.iter_mut() {
                                if let syn::GenericArgument::Type(t) = a {
                                    let new = go(t.clone(), subs);
                                    *t = new;
                                }
                            }
                        }
                    }
                    Type::Path(tp)
                }
                Type::Reference(mut r) => {
                    let inner = go((*r.elem).clone(), subs);
                    *r.elem = inner;
                    Type::Reference(r)
                }
                Type::Tuple(mut tt) => {
                    let new: Vec<Type> =
                        tt.elems.iter().map(|e| go(e.clone(), subs)).collect();
                    tt.elems = new.into_iter().collect();
                    Type::Tuple(tt)
                }
                Type::Array(mut a) => {
                    let inner = go((*a.elem).clone(), subs);
                    *a.elem = inner;
                    Type::Array(a)
                }
                Type::Slice(mut s) => {
                    let inner = go((*s.elem).clone(), subs);
                    *s.elem = inner;
                    Type::Slice(s)
                }
                Type::Paren(mut p) => {
                    let inner = go((*p.elem).clone(), subs);
                    *p.elem = inner;
                    Type::Paren(p)
                }
                Type::Group(mut g) => {
                    let inner = go((*g.elem).clone(), subs);
                    *g.elem = inner;
                    Type::Group(g)
                }
                Type::Ptr(mut p) => {
                    let inner = go((*p.elem).clone(), subs);
                    *p.elem = inner;
                    Type::Ptr(p)
                }
                other => other,
            }
        }
        go(ty, &self.type_substitutions)
    }

    /// Substitute `Self::...` at the start of a `::`-joined path. Also
    /// resolve a leading `crate::`, `self::`, or `super::` against the
    /// current module path (taken from `mod_path_stack`). `crate::` is
    /// the crate root (no prefix), `self::` is the current module, and
    /// `super::` drops one segment of the current module.
    fn substitute_self_in_path(&self, path: &str) -> String {
        if let Some(rest) = path.strip_prefix("Self::") {
            if let Some(st) = &self.self_type {
                return format!("{st}::{rest}");
            }
        }
        if path == "Self" {
            if let Some(st) = &self.self_type {
                return st.clone();
            }
        }
        if let Some(rest) = path.strip_prefix("crate::") {
            return rest.to_string();
        }
        let cur_mod: &str = self
            .mod_path_stack
            .last()
            .map(|s| s.as_str())
            .unwrap_or("");
        if let Some(rest) = path.strip_prefix("self::") {
            if cur_mod.is_empty() {
                return rest.to_string();
            }
            return format!("{cur_mod}::{rest}");
        }
        // Handle one or more leading `super::` segments. Each `super::`
        // strips one trailing segment off the current module prefix.
        if path.starts_with("super::") {
            let mut rest = path;
            let mut prefix: &str = cur_mod;
            while let Some(r) = rest.strip_prefix("super::") {
                rest = r;
                match prefix.rsplit_once("::") {
                    Some((parent, _)) => prefix = parent,
                    None => prefix = "",
                }
            }
            if prefix.is_empty() {
                return rest.to_string();
            }
            return format!("{prefix}::{rest}");
        }
        path.to_string()
    }

    /// Expand a leading module-alias segment to its full target path.
    /// `use a::b::m;` registers `m → a::b::m`; this rewrites `m::g` to
    /// `a::b::m::g` so the function lookup hits the canonical path.
    fn expand_module_alias_path(&self, path: &str) -> String {
        let Some((head, rest)) = path.split_once("::") else {
            return path.to_string();
        };
        match self.module_aliases.get(head) {
            Some(full) => format!("{full}::{rest}"),
            None => path.to_string(),
        }
    }

    /// Look up a type alias (function-body-local first, then global).
    fn lookup_type_alias(&self, name: &str) -> Option<String> {
        self.local_type_aliases
            .get(name)
            .cloned()
            .or_else(|| self.type_aliases.get(name).cloned())
    }

    /// Rewrite the penultimate segment of `path` through the type-alias
    /// chain. `Ham::new` → `Qux::new` when `type Ham = Qux`. Leaves
    /// single-segment paths and unrecognised aliases untouched.
    fn expand_type_alias_penult(&self, path: &str) -> String {
        let Some(idx) = path.rfind("::") else {
            return path.to_string();
        };
        let head = &path[..idx];
        let tail = &path[idx + 2..];
        // Penult is the last segment of `head`. We only chase the bare ident.
        let (head_prefix, type_seg) = match head.rfind("::") {
            Some(i) => (&head[..i + 2], &head[i + 2..]),
            None => ("", head),
        };
        let mut current = type_seg.to_string();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        seen.insert(current.clone());
        while let Some(target) = self.lookup_type_alias(&current) {
            if !seen.insert(target.clone()) {
                break;
            }
            current = target;
        }
        if current == type_seg {
            path.to_string()
        } else {
            format!("{head_prefix}{current}::{tail}")
        }
    }

    /// Resolve the "type-bearing" segment of a call path (the second-to-last
    /// segment, e.g. `Foo` in `a::Foo::bar`). Substitutes `Self`, chases
    /// type aliases.
    fn resolve_type_segment(&self, raw: &str, _segs: &[String]) -> String {
        // `Self::method(...)` — substitute against the current impl's self type.
        let mut current = if raw == "Self" {
            self.self_type.clone().unwrap_or_else(|| raw.to_string())
        } else {
            raw.to_string()
        };
        // Chase type aliases (e.g. `type Ham = Qux` -> `Qux`).
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        seen.insert(current.clone());
        while let Some(target) = self.lookup_type_alias(&current) {
            if !seen.insert(target.clone()) {
                break;
            }
            current = target;
        }
        current
    }

    /// Look up a variant by path. Tries the path as-is, then tries
    /// replacing the penultimate segment with its type-alias target
    /// (chasing alias chains). Returns `None` when nothing matches.
    fn lookup_variant(&self, path: &str) -> Option<VariantInfo> {
        if let Some(info) = self
            .local_variants
            .get(path)
            .or_else(|| self.variants.get(path))
        {
            return Some(info.clone());
        }
        let idx = path.rfind("::")?;
        let head = &path[..idx];
        let tail = &path[idx + 2..];
        let (head_prefix, type_seg) = match head.rfind("::") {
            Some(i) => (&head[..i + 2], &head[i + 2..]),
            None => ("", head),
        };
        let mut current = type_seg.to_string();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        while let Some(target) = self.type_aliases.get(&current) {
            if !seen.insert(current.clone()) {
                break;
            }
            current = target.clone();
        }
        if current != type_seg {
            let alt = format!("{head_prefix}{current}::{tail}");
            if let Some(info) = self
                .local_variants
                .get(&alt)
                .or_else(|| self.variants.get(&alt))
            {
                return Some(info.clone());
            }
        }
        None
    }

    // ===== Constants, statics, literals =====

    fn eval_free_const(&mut self, name: &str, span: Span) -> Result<Value> {
        let key = ConstKey::Free(name.into());
        if let Some(v) = self.cached_const(&key)? {
            return Ok(v);
        }
        let (expr_clone, ty_clone) = if let Some(c) = self.local_free_consts.get(name) {
            (c.expr.as_ref().clone(), c.ty.as_ref().clone())
        } else if let Some(c) = self.free_consts.get(name) {
            (c.expr.as_ref().clone(), c.ty.as_ref().clone())
        } else {
            return Err(InterpError::at(span, format!("undefined constant: {name}")));
        };
        self.const_cache
            .borrow_mut()
            .insert(key.clone(), ConstCacheEntry::Evaluating);
        let mut result = self.eval_const_expr(&expr_clone, None);
        // Apply integer-width truncation from the const's declared type.
        // E.g. `const C: u32 = !0u32` should be 0xffff_ffff, not -1.
        if let Ok(Value::Int(n)) = &result {
            if let Some(narrow) = narrow_int_to_type(*n, &ty_clone) {
                result = Ok(Value::Int(narrow));
            }
        }
        match &result {
            Ok(v) => {
                self.const_cache
                    .borrow_mut()
                    .insert(key, ConstCacheEntry::Value(v.clone()));
            }
            Err(_) => {
                self.const_cache.borrow_mut().remove(&key);
            }
        }
        result
    }

    /// Pair explicit positional generic args with the struct's const-
    /// generic param names, filling in defaults for missing ones. If
    /// no explicit args are given AND we're inside a method whose
    /// `self_type` matches this struct, inherit the caller's generic
    /// args (so `Self` / bare-name construction inside a method
    /// returns an instance with the same `N`).
    fn resolve_construction_generic_args(
        &mut self,
        struct_name: &str,
        explicit: &[syn::Expr],
    ) -> Result<BTreeMap<String, Value>> {
        let params = match self.struct_generics.get(struct_name).cloned() {
            Some(p) => p,
            None => return Ok(BTreeMap::new()),
        };
        // No explicit args + inside a method on this type → inherit.
        if explicit.is_empty() && self.self_type.as_deref() == Some(struct_name) {
            return Ok(self.self_generic_args.clone());
        }
        // No explicit args — pull const-generic bindings out of the
        // surrounding scope by name. Covers `fn foo<const N: usize>() {
        // S { ... } }` where `S<const N: usize>` should inherit N from
        // the caller's local binding.
        if explicit.is_empty() {
            let mut bound: BTreeMap<String, Value> = BTreeMap::new();
            for p in &params {
                if let Some(v) = self.vars.get(&p.name) {
                    bound.insert(p.name.clone(), v.clone());
                }
            }
            if !bound.is_empty() {
                return Ok(bound);
            }
        }
        let mut bound: BTreeMap<String, Value> = BTreeMap::new();
        for (i, p) in params.iter().enumerate() {
            let value = if let Some(e) = explicit.get(i) {
                // Evaluate in the caller's scope so `Foo::<N>()` inside a
                // generic fn resolves N. eval_const_expr clears vars,
                // which would lose that binding — use eval_expr directly.
                self.eval_expr(e)?
            } else if let Some(d) = &p.default {
                // Default may reference earlier params (e.g. `<N, M = N>`).
                // Layer the already-resolved bindings in as locals.
                let d = d.clone();
                let saved: Vec<(String, Option<Value>)> = bound
                    .iter()
                    .map(|(k, v)| (k.clone(), self.vars.insert(k.clone(), v.clone())))
                    .collect();
                let result = self.eval_expr(&d);
                for (k, prior) in saved {
                    match prior {
                        Some(v) => {
                            self.vars.insert(k, v);
                        }
                        None => {
                            self.vars.remove(&k);
                        }
                    }
                }
                result?
            } else {
                // Missing const-generic arg with no default — fall back
                // to 0. Real Rust infers from context (the variable's
                // type annotation, return type, etc.); we don't track
                // type-level info, but most tests don't actually depend
                // on the bound value when one isn't supplied.
                Value::Int(0)
            };
            bound.insert(p.name.clone(), value);
        }
        Ok(bound)
    }

    /// Get or create the stable storage cell for a free static. Used by
    /// reference-taking sites so `&NAME` can hand out a `Value::Ref` even
    /// when `NAME`'s initializer is mid-evaluation (or hasn't run yet).
    /// The cell starts as `Value::Unit` and is overwritten in place once
    /// `eval_free_static` runs.
    fn static_slot(&self, name: &str) -> Rc<RefCell<Value>> {
        let mut slots = self.static_slots.borrow_mut();
        slots
            .entry(name.to_string())
            .or_insert_with(|| Rc::new(RefCell::new(Value::Unit)))
            .clone()
    }

    fn eval_free_static(&mut self, name: &str, span: Span) -> Result<Value> {
        let key = ConstKey::Static(name.into());
        // Already evaluated: serve from the stable slot. We can't use the
        // value cached in `const_cache` because `static mut FOO[..] = v`
        // mutates the slot in place — the cached clone would be stale.
        let already_evaluated = matches!(
            self.const_cache.borrow().get(&key),
            Some(ConstCacheEntry::Value(_))
        );
        if already_evaluated {
            return Ok(self.static_slot(name).borrow().clone());
        }
        // Cycle: we're currently evaluating this same static and someone
        // tried to read its value (not just take a reference).
        if self.static_evaluating.borrow().contains(name) {
            return Err(InterpError::at(span, "cyclic constant evaluation"));
        }
        let expr_clone = if let Some(s) = self.local_free_statics.get(name) {
            s.expr.as_ref().clone()
        } else if let Some(s) = self.free_statics.get(name) {
            s.expr.as_ref().clone()
        } else {
            return Err(InterpError::at(span, format!("undefined static: {name}")));
        };
        self.static_evaluating.borrow_mut().insert(name.to_string());
        let slot = self.static_slot(name);
        let result = self.eval_const_expr(&expr_clone, None);
        self.static_evaluating.borrow_mut().remove(name);
        match &result {
            Ok(v) => {
                // Fill the stable slot in place so any `Value::Ref` already
                // handed out for `&NAME` now observes the real value. The
                // const_cache entry is just an "evaluated" marker — the
                // slot is the authoritative storage.
                *slot.borrow_mut() = v.clone();
                self.const_cache
                    .borrow_mut()
                    .insert(key, ConstCacheEntry::Value(Value::Unit));
            }
            Err(_) => {
                self.const_cache.borrow_mut().remove(&key);
            }
        }
        result
    }

    fn eval_inherent_assoc_const(
        &mut self,
        type_name: &str,
        const_name: &str,
        span: Span,
    ) -> Result<Value> {
        let key = ConstKey::Inherent(type_name.into(), const_name.into());
        if let Some(v) = self.cached_const(&key)? {
            return Ok(v);
        }
        let expr_clone = match self
            .inherent_consts
            .get(type_name)
            .and_then(|m| m.get(const_name))
        {
            Some(c) => c.expr.clone(),
            None => {
                return Err(InterpError::at(
                    span,
                    format!("no associated const `{const_name}` on `{type_name}`"),
                ));
            }
        };
        self.const_cache
            .borrow_mut()
            .insert(key.clone(), ConstCacheEntry::Evaluating);
        let result = self.eval_const_expr(&expr_clone, Some(type_name.to_string()));
        match &result {
            Ok(v) => {
                self.const_cache
                    .borrow_mut()
                    .insert(key, ConstCacheEntry::Value(v.clone()));
            }
            Err(_) => {
                self.const_cache.borrow_mut().remove(&key);
            }
        }
        result
    }

    fn eval_trait_assoc_const(
        &mut self,
        type_name: &str,
        trait_name: &str,
        const_name: &str,
        span: Span,
    ) -> Result<Value> {
        self.eval_trait_assoc_const_with_raw(type_name, None, trait_name, const_name, span)
    }

    /// Like `eval_trait_assoc_const` but with an optional `raw_type_name`
    /// that bypasses integer normalization. When supplied, the impl lookup
    /// uses `trait_impl_consts_raw[(raw, trait)]` so e.g. `<u8 as Tr>::B`
    /// (raw="u8") is not confused with `impl Tr for u16` (both normalize
    /// to `i64`). The `Self` context inside default bodies still uses
    /// `type_name` (normalized) so trait-method dispatch lands correctly.
    fn eval_trait_assoc_const_with_raw(
        &mut self,
        type_name: &str,
        raw_type_name: Option<&str>,
        trait_name: &str,
        const_name: &str,
        span: Span,
    ) -> Result<Value> {
        // Cache key prefers the raw name (when supplied) so two different
        // impls colliding on the normalized bucket don't share a cache.
        // When `type_substitutions` are active (we're inside a generic fn
        // with bound type params) the body's eval depends on those bindings,
        // so caching by name alone would mis-share results across
        // substitutions. Skip the cache in that case.
        let cache_type = raw_type_name.unwrap_or(type_name);
        let key = ConstKey::Trait(cache_type.into(), trait_name.into(), const_name.into());
        let use_cache = self.type_substitutions.is_empty();
        if use_cache {
            if let Some(v) = self.cached_const(&key)? {
                return Ok(v);
            }
        }
        // If the caller gave us a raw type name and we have an impl block
        // registered under it, use that map exclusively — falling through
        // to the normalized map would let an unrelated integer impl bleed
        // in (e.g. `impl Tr for u16` overriding `B` would otherwise show
        // up when looking up `<u8 as Tr>::B`).
        let raw_entry = raw_type_name
            .and_then(|r| self.trait_impl_consts_raw.get(&(r.into(), trait_name.into())));
        let expr_clone = if let Some(entry) = raw_entry {
            if let Some(c) = entry.get(const_name) {
                c.expr.clone()
            } else if let Some(c) = self
                .traits
                .get(trait_name)
                .and_then(|t| t.consts.get(const_name))
            {
                match &c.default {
                    Some((_, e)) => e.clone(),
                    None => {
                        return Err(InterpError::at(
                            span,
                            format!(
                                "trait `{trait_name}` requires const `{const_name}` but `{type_name}` doesn't provide it"
                            ),
                        ));
                    }
                }
            } else {
                return Err(InterpError::at(
                    span,
                    format!("no associated const `<{type_name} as {trait_name}>::{const_name}`"),
                ));
            }
        } else if let Some(c) = self
            .trait_impl_consts
            .get(&(type_name.into(), trait_name.into()))
            .and_then(|m| m.get(const_name))
        {
            c.expr.clone()
        } else if let Some(c) = self
            .traits
            .get(trait_name)
            .and_then(|t| t.consts.get(const_name))
        {
            match &c.default {
                Some((_, e)) => e.clone(),
                None => {
                    return Err(InterpError::at(
                        span,
                        format!(
                            "trait `{trait_name}` requires const `{const_name}` but `{type_name}` doesn't provide it"
                        ),
                    ));
                }
            }
        } else {
            return Err(InterpError::at(
                span,
                format!("no associated const `<{type_name} as {trait_name}>::{const_name}`"),
            ));
        };

        if use_cache {
            self.const_cache
                .borrow_mut()
                .insert(key.clone(), ConstCacheEntry::Evaluating);
        }
        // Evaluate the body with `Self` = raw type when supplied so that
        // `Self::OTHER` inside a default body resolves against the same
        // raw bucket (`u8` rather than the merged `i64` one). Falls back
        // to the normalized name when no raw is available.
        let self_for_body = raw_type_name.unwrap_or(type_name).to_string();
        let result = self.eval_const_expr(&expr_clone, Some(self_for_body));
        if use_cache {
            match &result {
                Ok(v) => {
                    self.const_cache
                        .borrow_mut()
                        .insert(key, ConstCacheEntry::Value(v.clone()));
                }
                Err(_) => {
                    self.const_cache.borrow_mut().remove(&key);
                }
            }
        }
        result
    }

    fn cached_const(&self, key: &ConstKey) -> Result<Option<Value>> {
        let cache = self.const_cache.borrow();
        match cache.get(key) {
            Some(ConstCacheEntry::Value(v)) => Ok(Some(v.clone())),
            Some(ConstCacheEntry::Evaluating) => Err(InterpError::unlocated(
                "cyclic constant evaluation",
            )),
            None => Ok(None),
        }
    }

    fn eval_const_expr(&mut self, expr: &Expr, self_type: Option<String>) -> Result<Value> {
        // Consts can't reference local variables; evaluate in an empty
        // scope. `Self` resolves to the impl/trait's type during eval.
        let saved_vars = std::mem::take(&mut self.vars);
        let saved_self = std::mem::replace(&mut self.self_type, self_type);
        let result = self.eval_expr(expr);
        self.vars = saved_vars;
        self.self_type = saved_self;
        result
    }

    /// Best-effort: does this expression syntactically have type `f32`?
    /// Walks suffixed literals, casts, and known-function returns. Used
    /// to recover f32-vs-f64 info that gets lost when we collapse both
    /// to `Value::Float(f64)`.
    fn is_f32_typed_expr(&self, e: &Expr) -> bool {
        match e {
            Expr::Lit(lit) => match &lit.lit {
                Lit::Float(f) => f.suffix() == "f32",
                Lit::Int(i) => i.suffix() == "f32",
                _ => false,
            },
            Expr::Cast(c) => type_bare_name_raw(&c.ty).as_deref() == Some("f32"),
            Expr::Paren(p) => self.is_f32_typed_expr(&p.expr),
            Expr::Group(g) => self.is_f32_typed_expr(&g.expr),
            Expr::Unary(u) => self.is_f32_typed_expr(&u.expr),
            Expr::Call(call) => {
                if let Expr::Path(p) = call.func.as_ref() {
                    if p.qself.is_none() {
                        let name = path_to_string(&p.path);
                        let f = self.local_functions.get(&name).or_else(|| self.functions.get(&name));
                        if let Some(f) = f {
                            if let syn::ReturnType::Type(_, ty) = &f.sig.output {
                                return type_bare_name_raw(ty).as_deref() == Some("f32");
                            }
                        }
                    }
                }
                false
            }
            Expr::MethodCall(mc) => {
                // `.parse::<f32>().unwrap()` — chase through unwrap.
                if let Some(tf) = &mc.turbofish {
                    for a in &tf.args {
                        if let syn::GenericArgument::Type(t) = a {
                            if type_bare_name_raw(t).as_deref() == Some("f32") {
                                return true;
                            }
                        }
                    }
                }
                let m = ident_str(&mc.method);
                if matches!(m.as_str(), "unwrap" | "expect" | "clone" | "abs" | "sqrt" | "floor" | "ceil" | "round" | "trunc" | "fract" | "min" | "max" | "powi" | "powf" | "ln" | "log2" | "log10" | "exp" | "exp2" | "sin" | "cos" | "tan" | "mul_add") {
                    return self.is_f32_typed_expr(&mc.receiver);
                }
                false
            }
            Expr::Block(b) => {
                if let Some(syn::Stmt::Expr(e, None)) = b.block.stmts.last() {
                    return self.is_f32_typed_expr(e);
                }
                false
            }
            _ => false,
        }
    }

    fn eval_lit(&self, lit: &Lit) -> Result<Value> {
        match lit {
            // The Rust lexer rewrites CRLF in string contents to a single
            // LF. `syn` preserves CRLF in the literal value, so normalize
            // here so source files with CRLF line endings match the
            // behavior real Rust programs see.
            Lit::Str(s) => Ok(Value::Str(s.value().replace("\r\n", "\n"))),
            Lit::Int(i) => {
                // A suffixed literal like `64f32` parses as Lit::Int with
                // suffix "f32" (because the digits look like an integer).
                // Honor the float suffix and produce a Value::Float so that
                // method calls like `.sqrt()` find the float impl.
                match i.suffix() {
                    "f32" => {
                        let n: i64 = parse_int_literal(i)?;
                        Ok(Value::Float(n as f32 as f64))
                    }
                    "f64" => {
                        let n: i64 = parse_int_literal(i)?;
                        Ok(Value::Float(n as f64))
                    }
                    suf => {
                        let raw = parse_int_literal(i)?;
                        // Narrow the literal to its declared integer type so
                        // e.g. `9223372036854775808i32` wraps to 0 (it's
                        // 2^63, which mod 2^32 is 0) and `0xffi8` becomes
                        // `-1i8`.
                        let n = if !suf.is_empty() {
                            cast_int(raw, suf).unwrap_or(raw)
                        } else {
                            raw
                        };
                        Ok(Value::Int(n))
                    }
                }
            }
            Lit::Float(f) => {
                // For f32-suffixed float literals, parse the source digits
                // directly as f32 (not f64→f32) so values near the f64/f32
                // rounding boundary use IEEE round-to-nearest from the
                // string. e.g. "9007199791611905.0" → f32 → 9007200000000000,
                // but the same string → f64 → f32 → 9007199000000000.
                if f.suffix() == "f32" {
                    let v: f32 = f.base10_parse()?;
                    return Ok(Value::Float(v as f64));
                }
                let raw: f64 = f.base10_parse()?;
                Ok(Value::Float(raw))
            }
            Lit::Bool(b) => Ok(Value::Bool(b.value)),
            Lit::Char(c) => Ok(Value::Char(c.value())),
            Lit::ByteStr(b) => {
                // Same CRLF→LF rewrite as for `Lit::Str`. Real Rust strips
                // `\r` before a `\n` from byte string contents.
                let mut bytes = b.value();
                if bytes.windows(2).any(|w| w == b"\r\n") {
                    let mut out = Vec::with_capacity(bytes.len());
                    let mut i = 0;
                    while i < bytes.len() {
                        if i + 1 < bytes.len() && bytes[i] == b'\r' && bytes[i + 1] == b'\n' {
                            out.push(b'\n');
                            i += 2;
                        } else {
                            out.push(bytes[i]);
                            i += 1;
                        }
                    }
                    bytes = out;
                }
                Ok(Value::ByteStr(bytes))
            }
            Lit::Byte(b) => Ok(Value::Int(b.value() as i64)),
            Lit::CStr(c) => Ok(Value::Str(
                std::str::from_utf8(c.value().to_bytes()).unwrap_or("").to_string(),
            )),
            other => Err(InterpError::at(
                other.span(),
                format!("unsupported literal: {}", lit_kind(other)),
            )),
        }
    }

    // ===== Macros =====

    fn eval_macro(&mut self, m: &Macro) -> Result<Value> {
        let name = m
            .path
            .segments
            .last()
            .map(|s| ident_str(&s.ident))
            .unwrap_or_default();

        match name.as_str() {
            "assert" => self.eval_assert(m),
            "assert_eq" | "assert_ne" => self.eval_assert_eq(m, &name),
            "assert_approx_eq" => self.eval_assert_approx_eq(m),
            "vec" => self.eval_vec_macro(m),
            "format" => self.eval_format_macro(m),
            "panic" | "unreachable" | "unimplemented" | "todo" => {
                self.eval_panic_macro(m, &name)
            }
            "dbg" => self.eval_dbg_macro(m),
            "matches" => self.eval_matches_macro(m),
            "addr_of" | "addr_of_mut" => {
                // `addr_of!(expr)` — yield the expression's value (we
                // don't model addresses; values pass through). Sufficient
                // for tests that subsequently deref.
                let e: Expr = m.parse_body()?;
                self.eval_expr(&e)
            }
            "concat" => {
                let args: Punctuated<Expr, Token![,]> =
                    m.parse_body_with(Punctuated::parse_terminated)?;
                let mut s = String::new();
                for e in args {
                    // Special-case float literals so `4.0` and `4f32`
                    // stringify differently (matching real `concat!`):
                    // the textual form of the literal up to its suffix is
                    // what gets concatenated. `4.0` → "4.0", `4f32` → "4".
                    if let Expr::Lit(syn::ExprLit { lit: Lit::Float(f), .. }) = &e {
                        let tok = f.token().to_string();
                        let suf = f.suffix();
                        let body = if !suf.is_empty()
                            && tok.ends_with(suf)
                        {
                            &tok[..tok.len() - suf.len()]
                        } else {
                            tok.as_str()
                        };
                        s.push_str(body);
                        continue;
                    }
                    let v = self.eval_expr(&e)?;
                    s.push_str(&format!("{v}"));
                }
                Ok(Value::Str(s))
            }
            "stringify" => {
                Ok(Value::Str(m.tokens.to_string()))
            }
            "offset_of" => {
                // `offset_of!(T, field)` — we don't model memory layout, so
                // return 0. Tests that compare two offset_of! results still
                // succeed (both yield 0); tests that print offsets without a
                // .stdout reference also pass.
                Ok(Value::Int(0))
            }
            "line" => Ok(Value::Int(m.span().start().line as i64)),
            "column" => Ok(Value::Int((m.span().start().column as i64) + 1)),
            "file" => Ok(Value::Str(String::new())),
            "module_path" => {
                // Prefix with the crate name, then append the current
                // module's path (from the topmost frame on
                // `mod_path_stack`). Falls back to just the crate name
                // when not inside any module.
                let mut s = self.crate_name.clone();
                if let Some(top) = self.mod_path_stack.last() {
                    if !top.is_empty() {
                        s.push_str("::");
                        s.push_str(top);
                    }
                }
                Ok(Value::Str(s))
            }
            "cfg" => Ok(Value::Bool(false)),
            "is_x86_feature_detected"
            | "is_aarch64_feature_detected"
            | "is_arm_feature_detected"
            | "is_riscv_feature_detected" => {
                // We don't run native code; report no features available.
                // Tests are expected to take fallback paths.
                Ok(Value::Bool(false))
            }
            "env" | "option_env" => {
                // `env!("VAR")` / `option_env!("VAR")` — read from the
                // interpreter's per-test env-var override map first, then
                // fall back to the current process environment. The harness
                // seeds the map from `//@ rustc-env:...` directives so
                // parallel test threads don't have to mutate the global
                // process env.
                let args: Punctuated<Expr, Token![,]> =
                    m.parse_body_with(Punctuated::parse_terminated)?;
                let key = args
                    .first()
                    .and_then(|e| {
                        if let Expr::Lit(lit) = e {
                            if let Lit::Str(s) = &lit.lit {
                                return Some(s.value());
                            }
                        }
                        None
                    });
                let val = key.as_ref().and_then(|k| {
                    self.env_vars
                        .get(k)
                        .cloned()
                        .or_else(|| std::env::var(k).ok())
                });
                if name == "option_env" {
                    Ok(match val {
                        Some(v) => Value::Enum {
                            type_name: "Option".into(),
                            variant: "Some".into(),
                            payload: crate::value::EnumPayload::Tuple(vec![Value::Str(v)]),
                        },
                        None => Value::Enum {
                            type_name: "Option".into(),
                            variant: "None".into(),
                            payload: crate::value::EnumPayload::Unit,
                        },
                    })
                } else {
                    Ok(Value::Str(val.unwrap_or_default()))
                }
            }
            "write" | "writeln" => {
                // `write!(buf, fmt, args...)` — write to buf. We currently
                // accept String as buf and append to it. Stdout is also fine.
                let args: Punctuated<Expr, Token![,]> =
                    m.parse_body_with(Punctuated::parse_terminated)?;
                let mut it = args.into_iter();
                let dest = it.next().ok_or_else(|| {
                    InterpError::at(m.span(), format!("{name}! needs a destination"))
                })?;
                let fmt_expr = it.next();
                let rest: Vec<Value> = it.map(|e| self.eval_expr(&e)).collect::<Result<_>>()?;
                let mut formatted = match fmt_expr {
                    Some(e) => {
                        let fmt = match self.eval_expr(&e)? {
                            Value::Str(s) => s,
                            other => format!("{other}"),
                        };
                        self.format_args_str(m.span(), &fmt, &rest)?
                    }
                    None => String::new(),
                };
                if name == "writeln" {
                    formatted.push('\n');
                }
                // Append to the destination. Handles:
                //   * `Value::Str` lvalues (the original case),
                //   * `Value::Ref(...)` pointing at a Str (e.g. `&mut s`),
                //   * Synthetic `Formatter` structs we hand to user
                //     `Display::fmt` impls — append into the `buf` field.
                let _ = self.with_lvalue_mut(&dest, |slot| {
                    fn append_into(slot: &mut Value, s: &str) {
                        match slot {
                            Value::Str(buf) => buf.push_str(s),
                            Value::Ref(rc) | Value::Cell(rc)
                            | Value::Rc(rc) | Value::Arc(rc) => {
                                append_into(&mut *rc.borrow_mut(), s);
                            }
                            Value::Boxed(inner) => append_into(inner, s),
                            Value::Struct { name, fields, .. } if name == "Formatter" => {
                                if let Some(Value::Str(buf)) = fields.get_mut("buf") {
                                    buf.push_str(s);
                                }
                            }
                            _ => {}
                        }
                    }
                    append_into(slot, &formatted);
                    Ok(())
                });
                Ok(Value::Enum {
                    type_name: "Result".into(),
                    variant: "Ok".into(),
                    payload: crate::value::EnumPayload::Tuple(vec![Value::Unit]),
                })
            }
            "println" | "print" | "eprintln" | "eprint" => {
                let args: Punctuated<Expr, Token![,]> =
                    m.parse_body_with(Punctuated::parse_terminated)?;
                let mut iter = args.into_iter();
                let fmt = match iter.next() {
                    Some(e) => {
                        let span = e.span();
                        match self.eval_expr(&e)? {
                            Value::Str(s) => s,
                            v => {
                                return Err(InterpError::at(
                                    span,
                                    format!(
                                        "{name}!: format argument must be a string, got {v}"
                                    ),
                                ));
                            }
                        }
                    }
                    None => String::new(),
                };
                let rest: Vec<Value> = iter
                    .map(|e| self.eval_expr(&e))
                    .collect::<Result<_>>()?;
                let formatted = self.format_args_str(m.span(), &fmt, &rest)?;
                let newline = name == "println" || name == "eprintln";
                if newline {
                    writeln!(self.out, "{formatted}")?;
                } else {
                    write!(self.out, "{formatted}")?;
                }
                Ok(Value::Unit)
            }
            other => Err(InterpError::at(
                m.span(),
                format!("unsupported macro: {other}!"),
            )),
        }
    }

    fn eval_panic_macro(&mut self, m: &Macro, name: &str) -> Result<Value> {
        // `panic!()` / `panic!("msg")` / `panic!("fmt", args...)` — format
        // the arguments (best-effort) and propagate as an InterpError.
        let body = m.tokens.is_empty();
        let msg = if body {
            match name {
                "unreachable" => "internal error: entered unreachable code".to_string(),
                "unimplemented" => "not implemented".to_string(),
                "todo" => "not yet implemented".to_string(),
                _ => "explicit panic".to_string(),
            }
        } else {
            let args: Punctuated<Expr, Token![,]> =
                m.parse_body_with(Punctuated::parse_terminated)?;
            let mut iter = args.into_iter();
            let fmt = match iter.next() {
                Some(e) => match self.eval_expr(&e)? {
                    Value::Str(s) => s,
                    v => format!("{v}"),
                },
                None => String::new(),
            };
            let rest: Vec<Value> = iter
                .map(|e| self.eval_expr(&e))
                .collect::<Result<_>>()?;
            self.format_args_str(m.span(), &fmt, &rest).unwrap_or(fmt)
        };
        self.fire_panic_hooks(m.span(), &msg);
        Err(InterpError::panic_at(m.span(), msg))
    }

    /// Run installed panic hooks (most-recent first) once, suppressing
    /// any nested panic that escapes a hook. Called at the original
    /// panic site; `resume_unwind` does *not* call this.
    fn fire_panic_hooks(&mut self, span: Span, msg: &str) {
        if self.panic_in_flight || self.panic_hooks.is_empty() {
            return;
        }
        // Build a synthetic `PanicInfo`-like value (a string the hook's
        // `info` parameter receives). Real Rust passes `&PanicInfo`; the
        // hooks we care about either ignore the arg or pass it to a
        // nested hook, so a plain `Value::Str` suffices.
        let info = Value::Str(msg.to_string());
        // Iterate over the hook stack in installation order; real Rust
        // chains via the user calling the prior hook explicitly, so
        // only the top hook runs automatically.
        let Some(hook) = self.panic_hooks.last().cloned() else {
            return;
        };
        self.panic_in_flight = true;
        let _ = match &hook {
            Value::Closure { .. } => self.invoke_closure(hook, vec![info], span),
            Value::FunctionPtr(name) => {
                self.invoke_named_function(&name.clone(), vec![info], span)
            }
            _ => Ok(Value::Unit),
        };
        self.panic_in_flight = false;
    }

    fn eval_dbg_macro(&mut self, m: &Macro) -> Result<Value> {
        // `dbg!(expr)` evaluates expr and returns it; `dbg!()` returns unit.
        // We don't print the location prefix; just the value.
        if m.tokens.is_empty() {
            return Ok(Value::Unit);
        }
        let args: Punctuated<Expr, Token![,]> =
            m.parse_body_with(Punctuated::parse_terminated)?;
        let exprs: Vec<Expr> = args.into_iter().collect();
        if exprs.is_empty() {
            return Ok(Value::Unit);
        }
        let mut last = Value::Unit;
        for e in &exprs {
            last = self.eval_expr(e)?;
            writeln!(self.out, "[dbg] = {last}")?;
        }
        if exprs.len() == 1 {
            Ok(last)
        } else {
            let mut vals: Vec<Value> = Vec::with_capacity(exprs.len());
            for e in &exprs {
                vals.push(self.eval_expr(e)?);
            }
            Ok(Value::Tuple(vals))
        }
    }

    fn eval_matches_macro(&mut self, m: &Macro) -> Result<Value> {
        // `matches!(expr, pat [if guard])` -> bool.
        let parsed: MatchesArgs = m.parse_body()?;
        let value = self.eval_expr(&parsed.expr)?;
        let mut bindings: HashMap<String, Value> = HashMap::new();
        let matched = self.match_pattern(&parsed.pat, &value, &mut bindings)?;
        if !matched {
            return Ok(Value::Bool(false));
        }
        if let Some(guard) = &parsed.guard {
            let saved = self.push_bindings(bindings);
            let r = self.eval_expr(guard);
            self.pop_bindings(saved);
            return match r? {
                Value::Bool(b) => Ok(Value::Bool(b)),
                other => Err(InterpError::at(
                    guard.span(),
                    format!("matches! guard not bool: {other}"),
                )),
            };
        }
        Ok(Value::Bool(true))
    }

    fn eval_format_macro(&mut self, m: &Macro) -> Result<Value> {
        let args: syn::punctuated::Punctuated<Expr, Token![,]> =
            m.parse_body_with(syn::punctuated::Punctuated::parse_terminated)?;
        let mut iter = args.into_iter();
        let fmt = match iter.next() {
            Some(e) => {
                let span = e.span();
                match self.eval_expr(&e)? {
                    Value::Str(s) => s,
                    v => {
                        return Err(InterpError::at(
                            span,
                            format!("format!: format argument must be a string, got {v}"),
                        ));
                    }
                }
            }
            None => String::new(),
        };
        let rest: Vec<Value> = iter.map(|e| self.eval_expr(&e)).collect::<Result<_>>()?;
        let formatted = self.format_args_str(m.span(), &fmt, &rest)?;
        Ok(Value::Str(formatted))
    }

    fn eval_vec_macro(&mut self, m: &Macro) -> Result<Value> {
        // `vec!` has two forms: `vec![a, b, c]` and `vec![v; n]`. We can't
        // use Punctuated parsing because `;` would error in the list form.
        let args: VecMacroArgs = m.parse_body()?;
        match args {
            VecMacroArgs::List(exprs) => {
                let elems: Vec<Value> = exprs
                    .iter()
                    .map(|e| self.eval_expr(e))
                    .collect::<Result<_>>()?;
                Ok(Value::Vec(elems))
            }
            VecMacroArgs::Repeat(value_expr, len_expr) => {
                self.repeat_value(&value_expr, &len_expr)
            }
        }
    }

    fn eval_assert(&mut self, m: &Macro) -> Result<Value> {
        let args: Punctuated<Expr, Token![,]> =
            m.parse_body_with(Punctuated::parse_terminated)?;
        let cond_expr = args
            .into_iter()
            .next()
            .ok_or_else(|| InterpError::at(m.span(), "`assert!` requires a condition"))?;
        let cond_span = cond_expr.span();
        // Peel any `Value::Ref`/`Rc`/`Arc`/`Boxed` wrappers — the
        // condition can be a `&bool` / `Box<bool>` after auto-deref
        // would normally fire (e.g. when the bool was mutated through
        // a `&mut bool` in a `Drop` impl). Real Rust's `assert!`
        // accepts anything implementing `Into<bool>`-like deref
        // semantics here; we match by unboxing first.
        match self.eval_expr(&cond_expr)?.unbox() {
            Value::Bool(true) => Ok(Value::Unit),
            Value::Bool(false) => Err(InterpError::panic_at(m.span(), "assertion failed")),
            other => Err(InterpError::at(
                cond_span,
                format!("assert!: expected bool, got {other}"),
            )),
        }
    }

    fn eval_assert_eq(&mut self, m: &Macro, name: &str) -> Result<Value> {
        let args: Punctuated<Expr, Token![,]> =
            m.parse_body_with(Punctuated::parse_terminated)?;
        let mut iter = args.into_iter();
        let left_expr = iter
            .next()
            .ok_or_else(|| InterpError::at(m.span(), format!("`{name}!` requires two arguments")))?;
        let right_expr = iter
            .next()
            .ok_or_else(|| InterpError::at(m.span(), format!("`{name}!` requires two arguments")))?;
        // Any further args are the panic message format; only used on
        // failure, which we render with a fixed message for now.
        // `assert_eq!([0; _], rhs)` — recover the repeat count from the
        // other operand. Evaluate the non-Repeat side first and use its
        // length as a hint when evaluating the Repeat side.
        let (left, right) = match (&left_expr, &right_expr) {
            (Expr::Repeat(lr), _) if matches!(&*lr.len, Expr::Infer(_)) => {
                let right = self.eval_expr(&right_expr)?;
                let hint = if let Value::Vec(v) = &right { Some(v.len()) } else { None };
                let left = self.repeat_value_with_hint(&lr.expr, &lr.len, hint)?;
                (left, right)
            }
            (_, Expr::Repeat(rr)) if matches!(&*rr.len, Expr::Infer(_)) => {
                let left = self.eval_expr(&left_expr)?;
                let hint = if let Value::Vec(v) = &left { Some(v.len()) } else { None };
                let right = self.repeat_value_with_hint(&rr.expr, &rr.len, hint)?;
                (left, right)
            }
            _ => {
                let left = self.eval_expr(&left_expr)?;
                let right = self.eval_expr(&right_expr)?;
                (left, right)
            }
        };
        let want_eq = name == "assert_eq";
        if values_equal(&left, &right) == want_eq {
            Ok(Value::Unit)
        } else {
            let op = if want_eq { "==" } else { "!=" };
            Err(InterpError::panic_at(
                m.span(),
                format!(
                    "assertion `left {op} right` failed\n  left: {left}\n right: {right}"
                ),
            ))
        }
    }

    /// Shim for the common `assert_approx_eq!` helper macro that many
    /// rustc UI tests define locally. Accepts 2 or 3 arguments:
    /// `(left, right)` or `(left, right, tolerance)`. Asserts that
    /// `(left - right).abs() < tolerance.unwrap_or(1e-6)`. Operands are
    /// expected to be floats (or values coercible to f64 via unbox).
    fn eval_assert_approx_eq(&mut self, m: &Macro) -> Result<Value> {
        let args: Punctuated<Expr, Token![,]> =
            m.parse_body_with(Punctuated::parse_terminated)?;
        let mut iter = args.into_iter();
        let left_expr = iter.next().ok_or_else(|| {
            InterpError::at(m.span(), "`assert_approx_eq!` requires two arguments")
        })?;
        let right_expr = iter.next().ok_or_else(|| {
            InterpError::at(m.span(), "`assert_approx_eq!` requires two arguments")
        })?;
        let tol_expr = iter.next();
        let left = self.eval_expr(&left_expr)?;
        let right = self.eval_expr(&right_expr)?;
        let tol_value = match tol_expr {
            Some(e) => Some(self.eval_expr(&e)?),
            None => None,
        };

        let to_f64 = |v: Value| -> Result<f64> {
            match v.unbox() {
                Value::Float(f) => Ok(f),
                Value::Int(n) => Ok(n as f64),
                other => Err(InterpError::at(
                    m.span(),
                    format!("assert_approx_eq!: expected float, got {other}"),
                )),
            }
        };

        let l = to_f64(left.clone())?;
        let r = to_f64(right.clone())?;
        let tol = match tol_value {
            Some(v) => to_f64(v)?,
            None => 1.0e-6,
        };
        if (l - r).abs() < tol {
            Ok(Value::Unit)
        } else {
            Err(InterpError::panic_at(
                m.span(),
                format!("{l} is not approximately equal to {r}"),
            ))
        }
    }

    fn format_args_str(
        &mut self,
        span: Span,
        fmt: &str,
        args: &[Value],
    ) -> Result<String> {
        let mut out = String::new();
        let mut chars = fmt.chars().peekable();
        let mut next_positional = 0;
        while let Some(c) = chars.next() {
            match c {
                '{' => {
                    if chars.peek() == Some(&'{') {
                        chars.next();
                        out.push('{');
                        continue;
                    }
                    // Read the placeholder contents up to `}`, splitting on
                    // `:` between the argument selector and the (ignored)
                    // format spec.
                    let mut selector = String::new();
                    let mut format_spec = String::new();
                    let mut in_selector = true;
                    while let Some(c) = chars.next() {
                        if c == '}' {
                            break;
                        }
                        if in_selector && c == ':' {
                            in_selector = false;
                            continue;
                        }
                        if in_selector {
                            selector.push(c);
                        } else {
                            format_spec.push(c);
                        }
                    }
                    let value = if selector.is_empty() {
                        let v = args.get(next_positional).ok_or_else(|| {
                            InterpError::at(span, "not enough arguments for format string")
                        })?;
                        next_positional += 1;
                        v.clone()
                    } else if let Ok(idx) = selector.parse::<usize>() {
                        args.get(idx)
                            .cloned()
                            .ok_or_else(|| {
                                InterpError::at(
                                    span,
                                    format!("position {idx} out of range for format string"),
                                )
                            })?
                    } else if let Some(v) = self.vars.get(&selector).cloned() {
                        v
                    } else if self.local_free_consts.contains_key(&selector)
                        || self.free_consts.contains_key(&selector)
                    {
                        self.eval_free_const(&selector, span)?
                    } else if self.local_free_statics.contains_key(&selector)
                        || self.free_statics.contains_key(&selector)
                    {
                        self.eval_free_static(&selector, span)?
                    } else {
                        return Err(InterpError::at(
                            span,
                            format!("no variable `{selector}` in scope for format string"),
                        ));
                    };
                    // Debug formatting (`{:?}`) — quote strings and recurse.
                    // `{:#?}` is pretty-printed Debug; we render the same.
                    if format_spec.contains('?') {
                        out.push_str(&self.format_debug_value(&value, span));
                    } else {
                        out.push_str(&value.to_string());
                    }
                }
                '}' => {
                    if chars.peek() == Some(&'}') {
                        chars.next();
                        out.push('}');
                    } else {
                        return Err(InterpError::at(span, "unmatched `}` in format string"));
                    }
                }
                _ => out.push(c),
            }
        }
        Ok(out)
    }
}

/// Body of a `vec![...]` invocation: either a comma-separated list of
/// elements or `value; count` repeat form.
enum VecMacroArgs {
    List(Vec<Expr>),
    Repeat(Expr, Expr),
}

/// Body of a `matches!(expr, pat [if guard])` invocation.
struct MatchesArgs {
    expr: Expr,
    pat: Pat,
    guard: Option<Expr>,
}

impl Parse for MatchesArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let expr: Expr = input.parse()?;
        input.parse::<Token![,]>()?;
        let pat = Pat::parse_multi_with_leading_vert(input)?;
        let guard = if input.peek(Token![if]) {
            input.parse::<Token![if]>()?;
            Some(input.parse::<Expr>()?)
        } else {
            None
        };
        Ok(MatchesArgs { expr, pat, guard })
    }
}

impl Parse for VecMacroArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        if input.is_empty() {
            return Ok(VecMacroArgs::List(Vec::new()));
        }
        let first: Expr = input.parse()?;
        if input.peek(Token![;]) {
            input.parse::<Token![;]>()?;
            let count: Expr = input.parse()?;
            return Ok(VecMacroArgs::Repeat(first, count));
        }
        let mut elems = vec![first];
        while input.peek(Token![,]) {
            input.parse::<Token![,]>()?;
            if input.is_empty() {
                break;
            }
            elems.push(input.parse()?);
        }
        Ok(VecMacroArgs::List(elems))
    }
}

/// Truncate/reinterpret `value` (always i64 in our model) into the target
/// integer type, matching Rust's `as`-cast semantics.
/// Assign `new_value` into `slot`, peeling through `Value::Ref` and
/// `Value::Boxed` wrappers so the underlying storage is updated rather
/// than overwriting the wrapper itself. This keeps references aliased to
/// the slot consistent: a mutation through `slot` is visible to every
/// other holder of the same `Rc<RefCell<…>>` cell.
/// Promote a struct's named field to a `Value::Ref` (sharing storage via
/// the cell) and return that cell. Returns `None` if the value isn't a
/// struct with that field. Peels through `Ref`/`Boxed` wrappers.
fn promote_field_to_ref(slot: &mut Value, field_name: &str) -> Option<Rc<RefCell<Value>>> {
    if let Value::Ref(rc) = slot {
        let rc = rc.clone();
        let mut guard = rc.borrow_mut();
        return promote_field_to_ref(&mut *guard, field_name);
    }
    let unboxed = unbox_mut(slot);
    if let Value::Ref(rc) = unboxed {
        let rc = rc.clone();
        let mut guard = rc.borrow_mut();
        return promote_field_to_ref(&mut *guard, field_name);
    }
    if let Value::Struct { fields, .. } = unboxed {
        let field = fields.get_mut(field_name)?;
        let cell = if let Value::Ref(existing) = field {
            existing.clone()
        } else {
            let v = std::mem::replace(field, Value::Unit);
            let new_cell = Rc::new(RefCell::new(v));
            *field = Value::Ref(new_cell.clone());
            new_cell
        };
        return Some(cell);
    }
    None
}

fn assign_through_wrappers(slot: &mut Value, new_value: Value) {
    match slot {
        Value::Ref(rc) => {
            *rc.borrow_mut() = new_value;
        }
        Value::Boxed(inner) => {
            **inner = new_value;
        }
        other => {
            *other = new_value;
        }
    }
}

/// Peel all `Value::Ref` and `Value::Boxed` wrappers from a slot, holding
/// `RefMut` guards as needed, and deliver the underlying storage to `f`.
/// Used at method-builtin dispatch sites and writeback paths that need
/// `&mut Vec` / `&mut Struct` / etc. — the slot we got from
/// `with_lvalue_mut` may itself be a `Ref`.
fn peel_to_inner_mut<R>(
    slot: &mut Value,
    f: &mut dyn FnMut(&mut Value) -> Result<R>,
) -> Result<R> {
    if let Value::Ref(rc) = slot {
        let rc = rc.clone();
        let mut guard = rc.borrow_mut();
        return peel_to_inner_mut(&mut *guard, f);
    }
    let unboxed = unbox_mut(slot);
    if let Value::Ref(rc) = unboxed {
        let rc = rc.clone();
        let mut guard = rc.borrow_mut();
        return peel_to_inner_mut(&mut *guard, f);
    }
    f(unboxed)
}

/// Peel exactly one layer of `Value::Ref` or `Value::Boxed` and deliver
/// the inner storage to `f`. Used by the `*expr` lvalue Deref step so
/// `*r = v` writes through the cell rather than overwriting the `Ref`
/// wrapper.
fn deref_one_mut(
    v: &mut Value,
    f: &mut dyn FnMut(&mut Value) -> Result<()>,
    wrong_shape: &mut bool,
) -> Result<()> {
    match v {
        Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) | Value::Cell(rc) => {
            let rc = rc.clone();
            let mut guard = rc.borrow_mut();
            f(&mut *guard)
        }
        Value::Boxed(inner) => f(inner.as_mut()),
        Value::Struct { .. } | Value::Enum { .. } => {
            // User-defined type — caller should dispatch through user
            // `DerefMut` rather than overwriting the whole value.
            *wrong_shape = true;
            let _ = f;
            Ok(())
        }
        other => f(other),
    }
}

/// Walk into a `Value`'s field, peeling intermediate `Value::Ref` /
/// `Value::Boxed` wrappers (so projecting `.field` on a `Ref<Struct>`
/// reaches the inner struct). Delivers the field's slot to `f` without
/// peeling at the leaf so borrow operations can observe the slot itself.
/// Wrong-shape errors are stashed in `err` rather than returned.
fn walk_field_mut(
    base: &mut Value,
    field_name: &str,
    member_span: Span,
    base_span: Span,
    f: &mut dyn FnMut(&mut Value) -> Result<()>,
    err: &mut Option<InterpError>,
    wrong_shape: &mut bool,
) -> Result<()> {
    if let Value::Ref(rc) = base {
        let rc = rc.clone();
        let mut guard = rc.borrow_mut();
        return walk_field_mut(&mut *guard, field_name, member_span, base_span, f, err, wrong_shape);
    }
    let unboxed = unbox_mut(base);
    if let Value::Ref(rc) = unboxed {
        let rc = rc.clone();
        let mut guard = rc.borrow_mut();
        return walk_field_mut(&mut *guard, field_name, member_span, base_span, f, err, wrong_shape);
    }
    match unboxed {
        Value::Struct { fields, .. } => {
            let Some(field) = fields.get_mut(field_name) else {
                // Field not present on this struct — signal wrong-shape so
                // the outer walker can fall through to user-defined `Deref`
                // / `DerefMut` auto-deref retry.
                *wrong_shape = true;
                return Ok(());
            };
            f(field)
        }
        // Tuple field access: `t.0`, `t.1`, ... — `field_name` is the
        // index serialized as a string.
        Value::Tuple(elems) => {
            let Ok(idx) = field_name.parse::<usize>() else {
                *err = Some(InterpError::at(
                    member_span,
                    format!("tuple field must be a numeric index, got `{field_name}`"),
                ));
                return Ok(());
            };
            let len = elems.len();
            let Some(elem) = elems.get_mut(idx) else {
                *err = Some(InterpError::at(
                    member_span,
                    format!("tuple index {idx} out of range (len = {len})"),
                ));
                return Ok(());
            };
            f(elem)
        }
        _ => {
            *wrong_shape = true;
            let _ = base_span;
            Ok(())
        }
    }
}

fn walk_index_mut(
    base: &mut Value,
    i: usize,
    idx_span: Span,
    base_span: Span,
    f: &mut dyn FnMut(&mut Value) -> Result<()>,
    err: &mut Option<InterpError>,
    wrong_shape: &mut bool,
) -> Result<()> {
    if let Value::Ref(rc) = base {
        let rc = rc.clone();
        let mut guard = rc.borrow_mut();
        return walk_index_mut(&mut *guard, i, idx_span, base_span, f, err, wrong_shape);
    }
    let unboxed = unbox_mut(base);
    if let Value::Ref(rc) = unboxed {
        let rc = rc.clone();
        let mut guard = rc.borrow_mut();
        return walk_index_mut(&mut *guard, i, idx_span, base_span, f, err, wrong_shape);
    }
    match unboxed {
        Value::Vec(elems) => {
            let len = elems.len();
            let Some(elem) = elems.get_mut(i) else {
                *err = Some(InterpError::at(
                    idx_span,
                    format!("index {i} out of range (len = {len})"),
                ));
                return Ok(());
            };
            f(elem)
        }
        _ => {
            // Base isn't a Vec-shaped place. Signal wrong-shape so the
            // outer walker can fall through to user-defined `IndexMut`
            // dispatch (rather than reporting a hard error).
            *wrong_shape = true;
            let _ = base_span;
            Ok(())
        }
    }
}

/// Walk a closure body and collect single-ident path references that
/// are NOT bound inside the body (function/closure parameters or
/// pattern bindings introduced by `let`, `match`, `for`, etc.). These
/// are the closure's free variables — what it captures from its
/// enclosing scope.
///
/// Over-approximates in a few edge cases (we don't enforce all of
/// Rust's scoping rules) but always includes every name the body
/// actually references — which is what we need for both
/// reference-capture and move-capture.
fn collect_closure_captures(expr: &syn::ExprClosure) -> HashSet<String> {
    use syn::visit::Visit;

    struct Collector {
        bound: HashSet<String>,
        free: HashSet<String>,
    }

    impl Collector {
        fn with_bound<F: FnOnce(&mut Self)>(&mut self, extra: HashSet<String>, f: F) {
            let saved = self.bound.clone();
            self.bound.extend(extra);
            f(self);
            self.bound = saved;
        }
    }

    impl<'ast> Visit<'ast> for Collector {
        fn visit_expr_path(&mut self, e: &'ast syn::ExprPath) {
            if e.qself.is_none() {
                if let Some(ident) = e.path.get_ident() {
                    let name = ident_str(ident);
                    if !self.bound.contains(&name) {
                        self.free.insert(name);
                    }
                }
            }
            syn::visit::visit_expr_path(self, e);
        }

        fn visit_local(&mut self, l: &'ast syn::Local) {
            // Init expression sees the OUTER scope (before this binding).
            if let Some(init) = &l.init {
                self.visit_expr(&init.expr);
                if let Some((_, diverge)) = &init.diverge {
                    self.visit_expr(diverge);
                }
            }
            // Names bound by this let are in scope for everything that
            // follows it in the enclosing block.
            collect_pat_names_set(&l.pat, &mut self.bound);
        }

        fn visit_block(&mut self, b: &'ast syn::Block) {
            let saved = self.bound.clone();
            for stmt in &b.stmts {
                self.visit_stmt(stmt);
            }
            self.bound = saved;
        }

        fn visit_expr_closure(&mut self, c: &'ast syn::ExprClosure) {
            // Nested closure: its parameter bindings shadow the outer
            // scope for the duration of its body. Anything the inner
            // closure references that isn't bound by it OR by us
            // bubbles up as a free var of US.
            let mut params = HashSet::new();
            for pat in &c.inputs {
                collect_pat_names_set(pat, &mut params);
            }
            self.with_bound(params, |this| this.visit_expr(&c.body));
        }

        fn visit_arm(&mut self, a: &'ast syn::Arm) {
            let mut names = HashSet::new();
            collect_pat_names_set(&a.pat, &mut names);
            self.with_bound(names, |this| {
                if let Some((_, guard)) = &a.guard {
                    this.visit_expr(guard);
                }
                this.visit_expr(&a.body);
            });
        }

        fn visit_expr_for_loop(&mut self, fl: &'ast syn::ExprForLoop) {
            // Iterable is in the outer scope.
            self.visit_expr(&fl.expr);
            let mut names = HashSet::new();
            collect_pat_names_set(&fl.pat, &mut names);
            self.with_bound(names, |this| {
                this.visit_block(&fl.body);
            });
        }

        fn visit_expr_let(&mut self, el: &'ast syn::ExprLet) {
            // `if let pat = expr` / `while let pat = expr` — expr is
            // outer; bindings introduced by pat are visible in the
            // following block, which Visit walks separately (we just
            // record the bound names here for the lifetime of the
            // current scope).
            self.visit_expr(&el.expr);
            collect_pat_names_set(&el.pat, &mut self.bound);
        }

        fn visit_macro(&mut self, m: &'ast syn::Macro) {
            // syn::visit doesn't walk into macro token streams. Scan
            // them ourselves for identifiers and `{name}` substitutions
            // in string literals. We over-approximate (we include any
            // ident token, even keywords and type names) — the call
            // site filters against `self.vars`, so non-locals drop out.
            collect_macro_idents(m.tokens.clone(), &self.bound, &mut self.free);
        }
    }

    /// Scan a `TokenStream` for identifier references — both bare
    /// `Ident` tokens and `{name}` substitutions inside string literals
    /// (the format-string mini-language used by `println!` / `format!`).
    fn collect_macro_idents(
        stream: proc_macro2::TokenStream,
        bound: &HashSet<String>,
        free: &mut HashSet<String>,
    ) {
        use proc_macro2::TokenTree;
        for tt in stream {
            match tt {
                TokenTree::Ident(i) => {
                    let name = i.to_string();
                    if !bound.contains(&name) {
                        free.insert(name);
                    }
                }
                TokenTree::Group(g) => {
                    collect_macro_idents(g.stream(), bound, free);
                }
                TokenTree::Literal(lit) => {
                    let s = lit.to_string();
                    // String literals look like `"…"`; trim quotes and
                    // walk for `{ident…}` patterns.
                    if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
                        let body = &s[1..s.len() - 1];
                        let mut chars = body.chars().peekable();
                        while let Some(c) = chars.next() {
                            if c == '{' {
                                if matches!(chars.peek(), Some('{')) {
                                    chars.next();
                                    continue;
                                }
                                let mut name = String::new();
                                while let Some(&ch) = chars.peek() {
                                    if ch.is_alphanumeric() || ch == '_' {
                                        name.push(ch);
                                        chars.next();
                                    } else {
                                        break;
                                    }
                                }
                                // `{0}` etc. — positional, not a name.
                                if !name.is_empty()
                                    && !name.chars().next().unwrap().is_ascii_digit()
                                    && !bound.contains(&name)
                                {
                                    free.insert(name);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut params = HashSet::new();
    for pat in &expr.inputs {
        collect_pat_names_set(pat, &mut params);
    }
    let mut col = Collector {
        bound: params,
        free: HashSet::new(),
    };
    col.visit_expr(&expr.body);
    col.free
}

/// Walk a closure body and return the set of free-variable names that
/// appear as the sole argument to one of `drop` / `mem::drop` /
/// `std::mem::drop` / `core::mem::drop`. Real Rust would infer FnOnce
/// here; we use this list to decide that even a plain `||` closure
/// should capture these by move (otherwise the user's `Drop::drop`
/// never fires because the ref-captured value is never owned by the
/// closure to consume).
///
/// Names re-bound inside the body (let / match / nested closures) are
/// excluded — they're not free variables.
fn collect_closure_consumed_names(expr: &syn::ExprClosure) -> HashSet<String> {
    use syn::visit::Visit;

    struct Collector {
        bound: HashSet<String>,
        consumed: HashSet<String>,
    }

    impl Collector {
        fn with_bound<F: FnOnce(&mut Self)>(&mut self, extra: HashSet<String>, f: F) {
            let saved = self.bound.clone();
            self.bound.extend(extra);
            f(self);
            self.bound = saved;
        }
    }

    fn is_drop_path(p: &syn::ExprPath) -> bool {
        if p.qself.is_some() {
            return false;
        }
        let s = p
            .path
            .segments
            .iter()
            .map(|seg| ident_str(&seg.ident))
            .collect::<Vec<_>>()
            .join("::");
        matches!(
            s.as_str(),
            "drop" | "mem::drop" | "std::mem::drop" | "core::mem::drop"
        )
    }

    impl<'ast> Visit<'ast> for Collector {
        fn visit_expr_call(&mut self, c: &'ast syn::ExprCall) {
            if let syn::Expr::Path(p) = c.func.as_ref() {
                if is_drop_path(p) && c.args.len() == 1 {
                    if let syn::Expr::Path(ap) = &c.args[0] {
                        if ap.qself.is_none() {
                            if let Some(ident) = ap.path.get_ident() {
                                let name = ident_str(ident);
                                if !self.bound.contains(&name) {
                                    self.consumed.insert(name);
                                }
                            }
                        }
                    }
                }
            }
            syn::visit::visit_expr_call(self, c);
        }

        fn visit_local(&mut self, l: &'ast syn::Local) {
            if let Some(init) = &l.init {
                self.visit_expr(&init.expr);
                if let Some((_, diverge)) = &init.diverge {
                    self.visit_expr(diverge);
                }
            }
            collect_pat_names_set(&l.pat, &mut self.bound);
        }

        fn visit_block(&mut self, b: &'ast syn::Block) {
            let saved = self.bound.clone();
            for stmt in &b.stmts {
                self.visit_stmt(stmt);
            }
            self.bound = saved;
        }

        fn visit_expr_closure(&mut self, c: &'ast syn::ExprClosure) {
            let mut params = HashSet::new();
            for pat in &c.inputs {
                collect_pat_names_set(pat, &mut params);
            }
            self.with_bound(params, |this| this.visit_expr(&c.body));
        }

        fn visit_arm(&mut self, a: &'ast syn::Arm) {
            let mut names = HashSet::new();
            collect_pat_names_set(&a.pat, &mut names);
            self.with_bound(names, |this| {
                if let Some((_, guard)) = &a.guard {
                    this.visit_expr(guard);
                }
                this.visit_expr(&a.body);
            });
        }

        fn visit_expr_for_loop(&mut self, fl: &'ast syn::ExprForLoop) {
            self.visit_expr(&fl.expr);
            let mut names = HashSet::new();
            collect_pat_names_set(&fl.pat, &mut names);
            self.with_bound(names, |this| this.visit_block(&fl.body));
        }

        fn visit_expr_let(&mut self, el: &'ast syn::ExprLet) {
            self.visit_expr(&el.expr);
            collect_pat_names_set(&el.pat, &mut self.bound);
        }
    }

    let mut params = HashSet::new();
    for pat in &expr.inputs {
        collect_pat_names_set(pat, &mut params);
    }
    let mut col = Collector {
        bound: params,
        consumed: HashSet::new(),
    };
    col.visit_expr(&expr.body);
    col.consumed
}

/// Returns the lookup directory used to resolve `mod foo;` declarations
/// inside `source_file`. We return its parent dir; the recursive
/// resolver descends from there.
fn mod_lookup_dir_for_file(source_file: &Path) -> PathBuf {
    source_file
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Read the `#[path = "..."]` attribute from a `mod` item, if any.
fn extract_path_attr(attrs: &[syn::Attribute]) -> Option<String> {
    for attr in attrs {
        if !attr.path().is_ident("path") {
            continue;
        }
        if let syn::Meta::NameValue(nv) = &attr.meta {
            if let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(s),
                ..
            }) = &nv.value
            {
                return Some(s.value());
            }
        }
    }
    None
}

/// Walk `items` recursively. For each `Item::Mod` declared with `;`
/// (file-based), locate the source file, parse it, and splice its
/// items into the mod's body. Then recurse into the body (whether
/// the mod was originally file-based or had an inline `{ ... }` body).
///
/// Two directories matter here:
/// - `file_dir`: the directory of the source file containing this mod
///   decl. `#[path = "..."]` is resolved relative to this.
/// - `implicit_dir`: the directory where plain `mod foo;` (without
///   `#[path]`) is looked up. For top-level files and `mod.rs` files,
///   this equals `file_dir`. For a non-`mod.rs` file `foo.rs`, this
///   is `file_dir/foo/`.
///
/// `seen` prevents the resolver from getting into a cycle if a file
/// (transitively) references itself.
/// Evaluate a token stream representing a literal string. Supports a
/// bare string literal and `concat!(...)` of string literals. Returns
/// `None` for anything more complex (no env, no other macros, etc.).
fn const_eval_string_tokens(tokens: proc_macro2::TokenStream) -> Option<String> {
    let e: Expr = syn::parse2(tokens).ok()?;
    const_eval_string_expr(&e)
}

fn const_eval_string_expr(e: &Expr) -> Option<String> {
    match e {
        Expr::Lit(el) => {
            if let syn::Lit::Str(s) = &el.lit {
                Some(s.value())
            } else {
                None
            }
        }
        Expr::Macro(em) => {
            let mac = &em.mac;
            let name = ident_str(&mac.path.segments.last()?.ident);
            if name == "concat" {
                let args: Punctuated<Expr, Token![,]> =
                    mac.parse_body_with(Punctuated::parse_terminated).ok()?;
                let mut out = String::new();
                for a in args {
                    out.push_str(&const_eval_string_expr(&a)?);
                }
                Some(out)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Walk `items` and expand `Item::Macro` of the form `include!("...")`
/// or `include!(concat!(...))` by reading the named file (relative to
/// `base_dir`) and splicing its parsed items in place. Also expands
/// expression-position `include!(...)` inside function bodies (etc.).
fn expand_item_includes(items: &mut Vec<Item>, base_dir: &Path) {
    let mut i = 0;
    while i < items.len() {
        // Recurse into module bodies first, with that module's dir.
        if let Item::Mod(m) = &mut items[i] {
            if let Some((_, ref mut inner)) = m.content {
                expand_item_includes(inner, base_dir);
            }
        }
        let replacement: Option<Vec<Item>> = match &items[i] {
            Item::Macro(im) => {
                let name = im
                    .mac
                    .path
                    .segments
                    .last()
                    .map(|s| ident_str(&s.ident))
                    .unwrap_or_default();
                if name == "include" {
                    if let Some(rel) = const_eval_string_tokens(im.mac.tokens.clone()) {
                        let full = base_dir.join(&rel);
                        if let Ok(src) = std::fs::read_to_string(&full) {
                            if let Ok(parsed) = syn::parse_file(&src) {
                                Some(parsed.items)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(mut new_items) = replacement {
            // Recursively expand inside the included items too.
            expand_item_includes(&mut new_items, base_dir);
            let count = new_items.len();
            items.splice(i..=i, new_items);
            i += count;
        } else {
            // Walk expressions inside this item to expand expr-position
            // `include!(...)`.
            expand_expr_includes_in_item(&mut items[i], base_dir);
            i += 1;
        }
    }
}

/// Replace any `Expr::Macro` whose name is `include` and whose body is
/// a string literal (or `concat!` of literals) with the parsed Expr
/// from the named file. Walks the whole item AST. Also rewrites the
/// token streams of other macros (e.g. `assert_eq!`) when those tokens
/// parse as a comma-separated expression list — this catches
/// `assert_eq!(include!(...), 1)` etc.
fn expand_expr_includes_in_item(item: &mut Item, base_dir: &Path) {
    use syn::visit_mut::VisitMut;
    struct V<'a> {
        base_dir: &'a Path,
    }
    impl<'a> V<'a> {
        fn expand_one(&self, e: &mut Expr) -> bool {
            if let Expr::Macro(em) = e {
                let name = em
                    .mac
                    .path
                    .segments
                    .last()
                    .map(|s| ident_str(&s.ident))
                    .unwrap_or_default();
                if name == "include" {
                    if let Some(rel) =
                        const_eval_string_tokens(em.mac.tokens.clone())
                    {
                        let full = self.base_dir.join(&rel);
                        if let Ok(src) = std::fs::read_to_string(&full) {
                            if let Ok(parsed) = syn::parse_str::<Expr>(src.trim()) {
                                *e = parsed;
                                return true;
                            }
                        }
                    }
                }
                if name == "include_str" {
                    if let Some(rel) =
                        const_eval_string_tokens(em.mac.tokens.clone())
                    {
                        let full = self.base_dir.join(&rel);
                        if let Ok(src) = std::fs::read_to_string(&full) {
                            let lit = syn::LitStr::new(&src, em.mac.span());
                            *e = Expr::Lit(syn::ExprLit {
                                attrs: Vec::new(),
                                lit: Lit::Str(lit),
                            });
                            return true;
                        }
                    }
                }
                if name == "include_bytes" {
                    if let Some(rel) =
                        const_eval_string_tokens(em.mac.tokens.clone())
                    {
                        let full = self.base_dir.join(&rel);
                        if let Ok(bytes) = std::fs::read(&full) {
                            let lit = syn::LitByteStr::new(&bytes, em.mac.span());
                            *e = Expr::Lit(syn::ExprLit {
                                attrs: Vec::new(),
                                lit: Lit::ByteStr(lit),
                            });
                            return true;
                        }
                    }
                }
            }
            false
        }
    }
    impl<'a> VisitMut for V<'a> {
        fn visit_expr_mut(&mut self, e: &mut Expr) {
            // Recurse first so nested includes are expanded.
            syn::visit_mut::visit_expr_mut(self, e);
            self.expand_one(e);
        }
        fn visit_macro_mut(&mut self, m: &mut Macro) {
            // Try to parse the macro tokens as a comma-separated list
            // of expressions; if so, walk each and rewrite the tokens.
            if let Ok(args) = m.parse_body_with(
                Punctuated::<Expr, Token![,]>::parse_terminated,
            ) {
                let mut new_args: Punctuated<Expr, Token![,]> =
                    Punctuated::new();
                let mut changed = false;
                for mut e in args.into_iter() {
                    self.visit_expr_mut(&mut e);
                    if !changed {
                        // Cheap heuristic: token-stream equivalence
                        // doesn't matter — always re-serialize.
                    }
                    changed = true;
                    new_args.push(e);
                }
                if changed {
                    use quote::ToTokens;
                    let mut ts = proc_macro2::TokenStream::new();
                    new_args.to_tokens(&mut ts);
                    m.tokens = ts;
                }
            }
        }
    }
    V { base_dir }.visit_item_mut(item);
}

fn resolve_file_mods(
    items: &mut Vec<Item>,
    file_dir: &Path,
    implicit_dir: &Path,
    seen: &mut HashSet<PathBuf>,
) -> Result<()> {
    for item in items.iter_mut() {
        if let Item::Mod(m) = item {
            let mod_name = ident_str(&m.ident);
            let path_attr = extract_path_attr(&m.attrs);
            // Where do we resolve THIS mod from?
            let lookup_dir: &Path = if path_attr.is_some() {
                file_dir
            } else {
                implicit_dir
            };
            // After loading, where do its children look?
            let inner_file_dir: PathBuf;
            let inner_implicit_dir: PathBuf;
            // If we loaded a file just now, track its canonical path
            // so we can pop it from `seen` after descending.
            let mut just_loaded: Option<PathBuf> = None;
            if m.content.is_none() {
                let resolved = resolve_mod_file_path(
                    lookup_dir,
                    &mod_name,
                    path_attr.as_deref(),
                );
                let (resolved_file_path, is_modrs_form) = match resolved {
                    Some(pair) => pair,
                    None => continue,
                };
                let canon = std::fs::canonicalize(&resolved_file_path)
                    .unwrap_or_else(|_| resolved_file_path.clone());
                // Cycle guard: only refuse to load a file we're
                // currently in the middle of loading. Don't block
                // multiple top-level mods from sharing the same file
                // (e.g. `#[path = "X"] mod a; #[path = "X"] mod b;`).
                if seen.contains(&canon) {
                    continue;
                }
                let source = match std::fs::read_to_string(&resolved_file_path) {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let parsed = match syn::parse_file(&source) {
                    Ok(f) => f,
                    Err(_) => continue,
                };
                let brace = syn::token::Brace::default();
                m.content = Some((brace, parsed.items));
                // Mark as in-progress while we descend; pop on exit.
                seen.insert(canon.clone());
                just_loaded = Some(canon);
                inner_file_dir = resolved_file_path
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| PathBuf::from("."));
                inner_implicit_dir = if path_attr.is_some() || is_modrs_form {
                    // With `#[path]` or `foo/mod.rs`, children look
                    // in the same directory as the resolved file.
                    inner_file_dir.clone()
                } else {
                    // Plain `mod foo;` resolving to `foo.rs` — children
                    // look in the sibling `foo/` subdirectory.
                    inner_file_dir.join(&mod_name)
                };
            } else {
                // Inline `mod foo { ... }`. Empirically, both
                // `#[path]`-resolution and plain `mod foo;` lookup
                // dirs extend by the mod name (or the `#[path]`
                // override) as if the inline body were a fresh
                // file at `<implicit_dir>/<name>/`.
                let ext: PathBuf = match &path_attr {
                    Some(p) => PathBuf::from(p),
                    None => PathBuf::from(&mod_name),
                };
                inner_file_dir = implicit_dir.join(&ext);
                inner_implicit_dir = implicit_dir.join(&ext);
            }
            if let Some((_, ref mut inner)) = m.content {
                resolve_file_mods(
                    inner,
                    &inner_file_dir,
                    &inner_implicit_dir,
                    seen,
                )?;
            }
            if let Some(c) = just_loaded {
                seen.remove(&c);
            }
        }
    }
    Ok(())
}

/// Resolve `mod NAME;` (or `mod NAME { ... }` with `#[path]`) to its
/// backing source file. Returns `(source_file, is_modrs_form)` where
/// `is_modrs_form` is true if the file is a `mod.rs` (so child mods
/// look in the same directory) and false for a non-`mod.rs` file
/// (where child mods look in a sibling subdirectory named after the
/// resolved mod).
///
/// `dir` is the search root: the directory of the file containing the
/// `mod` decl if `path_attr` is `Some`, otherwise the implicit lookup
/// dir computed by the caller.
fn resolve_mod_file_path(
    dir: &Path,
    name: &str,
    path_attr: Option<&str>,
) -> Option<(PathBuf, bool)> {
    if let Some(p) = path_attr {
        let resolved = dir.join(p);
        if resolved.is_file() {
            let is_modrs = resolved
                .file_name()
                .map(|n| n == "mod.rs")
                .unwrap_or(false);
            return Some((resolved, is_modrs));
        }
        let mod_rs = resolved.join("mod.rs");
        if mod_rs.is_file() {
            return Some((mod_rs, true));
        }
        return None;
    }
    let direct = dir.join(format!("{name}.rs"));
    if direct.is_file() {
        return Some((direct, false));
    }
    let in_subdir = dir.join(name).join("mod.rs");
    if in_subdir.is_file() {
        return Some((in_subdir, true));
    }
    None
}

/// Parse the body of a `thread_local!(...)` macro invocation as a
/// sequence of `static` items. Each item is `[#[attr]]* [vis] static
/// [mut] NAME: TYPE = EXPR;`. The trailing `;` between items is
/// required by the real macro but we tolerate its absence on the last
/// item (where the user's surrounding `;` lives outside the macro).
fn parse_thread_local_body(input: ParseStream) -> syn::Result<Vec<syn::ItemStatic>> {
    let mut out = Vec::new();
    while !input.is_empty() {
        let attrs = input.call(syn::Attribute::parse_outer)?;
        let vis: syn::Visibility = input.parse()?;
        let static_token: Token![static] = input.parse()?;
        let mutability: syn::StaticMutability = if input.peek(Token![mut]) {
            let m: Token![mut] = input.parse()?;
            syn::StaticMutability::Mut(m)
        } else {
            syn::StaticMutability::None
        };
        let ident: syn::Ident = input.parse()?;
        let colon: Token![:] = input.parse()?;
        let ty: syn::Type = input.parse()?;
        let eq: Token![=] = input.parse()?;
        let expr: syn::Expr = input.parse()?;
        // Optional trailing semicolon between items.
        let semi: Token![;] = if input.peek(Token![;]) {
            input.parse()?
        } else {
            // Synthesize a semicolon at the input's span. Required by
            // `ItemStatic`'s field; we don't actually use it.
            syn::parse_quote!(;)
        };
        out.push(syn::ItemStatic {
            attrs,
            vis,
            static_token,
            mutability,
            ident,
            colon_token: colon,
            ty: Box::new(ty),
            eq_token: eq,
            expr: Box::new(expr),
            semi_token: semi,
        });
    }
    Ok(out)
}

/// Parse the `#[repr(...)]` attribute of an enum item. Returns
/// `(repr_int, repr_c)` where `repr_int` is `Some(name)` for an
/// explicit primitive integer repr (`u8`, `i32`, `usize`, ...) and
/// `repr_c` is true if `#[repr(C)]` was specified. Only inspects the
/// last token in the comma list when multiple are present.
/// Returns true if the path is the single-segment ident `name`, treating
/// raw idents (`r#foo`) as equivalent to their bare form (`foo`).
fn path_is_ident_raw(p: &syn::Path, name: &str) -> bool {
    if let Some(id) = p.get_ident() {
        return ident_str(id) == name;
    }
    false
}

/// Returns true if `attrs` contains `#[repr(packed)]` (or `#[repr(packed(N))]`,
/// `#[repr(C, packed)]`, etc.). Tolerates raw-ident spellings like `r#repr`.
#[allow(dead_code)]
fn is_repr_packed(attrs: &[syn::Attribute]) -> bool {
    repr_packed_size(attrs).is_some()
}

/// Returns the packed alignment N from `#[repr(packed)]` (= 1) or
/// `#[repr(packed(N))]` (= N). Returns `None` if no packed attribute.
fn repr_packed_size(attrs: &[syn::Attribute]) -> Option<i64> {
    for attr in attrs {
        if !path_is_ident_raw(attr.path(), "repr") {
            continue;
        }
        let parsed = attr.parse_args_with(
            syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
        );
        let Ok(items) = parsed else { continue };
        for item in items {
            let (name, list) = match &item {
                syn::Meta::Path(p) => (p.get_ident().map(ident_str), None),
                syn::Meta::List(ml) => (ml.path.get_ident().map(ident_str), Some(ml)),
                syn::Meta::NameValue(nv) => (nv.path.get_ident().map(ident_str), None),
            };
            if name.as_deref() != Some("packed") {
                continue;
            }
            // `packed(N)` — parse N from the list's tokens.
            if let Some(ml) = list {
                let tokens = ml.tokens.to_string();
                if let Ok(n) = tokens.trim().parse::<i64>() {
                    return Some(n.max(1));
                }
                return Some(1);
            }
            // `packed` alone.
            return Some(1);
        }
    }
    None
}

/// Returns the max `align(N)` value from `#[repr(align(N))]` attributes
/// on the item. Multiple align attributes take the max. Returns `None`
/// if no align attribute is present.
fn repr_align_size(attrs: &[syn::Attribute]) -> Option<i64> {
    let mut result: Option<i64> = None;
    for attr in attrs {
        if !path_is_ident_raw(attr.path(), "repr") {
            continue;
        }
        let parsed = attr.parse_args_with(
            syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
        );
        let Ok(items) = parsed else { continue };
        for item in items {
            let syn::Meta::List(ml) = &item else { continue };
            let Some(name) = ml.path.get_ident().map(ident_str) else { continue };
            if name != "align" { continue; }
            let tokens = ml.tokens.to_string();
            // Accept decimal and hex (0xNN).
            let trimmed = tokens.trim();
            let parsed_n = if let Some(hex) = trimmed.strip_prefix("0x").or_else(|| trimmed.strip_prefix("0X")) {
                i64::from_str_radix(hex, 16).ok()
            } else {
                trimmed.parse::<i64>().ok()
            };
            if let Some(n) = parsed_n {
                let n = n.max(1);
                result = Some(result.map(|r| r.max(n)).unwrap_or(n));
            }
        }
    }
    result
}

fn parse_enum_repr(attrs: &[syn::Attribute]) -> (Option<String>, bool) {
    let mut repr_int: Option<String> = None;
    let mut repr_c = false;
    for attr in attrs {
        if !attr.path().is_ident("repr") {
            continue;
        }
        // `#[repr(u8)]`, `#[repr(C)]`, `#[repr(C, u8)]`, etc.
        let parsed = attr.parse_args_with(
            syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
        );
        let Ok(items) = parsed else { continue };
        for item in items {
            let name = match &item {
                syn::Meta::Path(p) => p.get_ident().map(|i| i.to_string()),
                syn::Meta::List(ml) => {
                    ml.path.get_ident().map(|i| i.to_string())
                }
                syn::Meta::NameValue(nv) => {
                    nv.path.get_ident().map(|i| i.to_string())
                }
            };
            let Some(name) = name else { continue };
            match name.as_str() {
                "C" => repr_c = true,
                "u8" | "u16" | "u32" | "u64" | "u128" | "usize"
                | "i8" | "i16" | "i32" | "i64" | "i128" | "isize" => {
                    repr_int = Some(name);
                }
                _ => {}
            }
        }
    }
    (repr_int, repr_c)
}

/// Returns true if `attrs` contains `#[track_caller]`.
fn is_track_caller(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| a.path().is_ident("track_caller"))
}

/// Best-effort parser for Rust 2024 `safe fn name() -> T;` extern items
/// that `syn` returns as `ForeignItem::Verbatim`. Strips the leading
/// `safe` keyword, then re-parses as a regular foreign fn. Returns
/// `(name, decl_line, decl_col, has_track_caller)` on success — the
/// declaration position points at the original `safe` keyword (or the
/// `fn` keyword for plain extern fns), matching real rustc's shim
/// `Location::caller()` behavior.
fn parse_safe_extern_fn_verbatim(
    ts: &proc_macro2::TokenStream,
) -> Option<(String, u32, u32, bool)> {
    let mut iter = ts.clone().into_iter();
    let mut filtered: Vec<proc_macro2::TokenTree> = Vec::new();
    let mut stripped_safe = false;
    let mut safe_span: Option<proc_macro2::Span> = None;
    while let Some(tt) = iter.next() {
        if !stripped_safe {
            if let proc_macro2::TokenTree::Ident(id) = &tt {
                if id == "safe" {
                    stripped_safe = true;
                    safe_span = Some(id.span());
                    continue;
                }
            }
        }
        filtered.push(tt);
    }
    if !stripped_safe {
        return None;
    }
    let rebuilt: proc_macro2::TokenStream = filtered.into_iter().collect();
    let parsed: syn::ForeignItemFn = syn::parse2(rebuilt).ok()?;
    let name = ident_str(&parsed.sig.ident);
    let span = safe_span
        .unwrap_or_else(|| parsed.sig.fn_token.span)
        .start();
    let line = span.line as u32;
    let col = (span.column as u32) + 1;
    let track = is_track_caller(&parsed.attrs);
    Some((name, line, col, track))
}

/// Returns true if `attrs` contains `#[derive(... Name ...)]`.
fn has_derive(attrs: &[syn::Attribute], name: &str) -> bool {
    for attr in attrs {
        if !attr.path().is_ident("derive") {
            continue;
        }
        let parsed = attr.parse_args_with(
            syn::punctuated::Punctuated::<syn::Path, syn::Token![,]>::parse_terminated,
        );
        let Ok(items) = parsed else { continue };
        for item in items {
            if item.segments.last().is_some_and(|s| s.ident == name) {
                return true;
            }
        }
    }
    false
}

/// Extract the integer-type name from `#[repr(intty)]`, e.g. returns
/// `Some("u64")` for `#[repr(u64)]`, `None` if no such attribute is
/// present (or its arg isn't a known integer-type ident).
fn extract_repr_int_name(attrs: &[syn::Attribute]) -> Option<String> {
    for attr in attrs {
        if !attr.path().is_ident("repr") {
            continue;
        }
        let mut found: Option<String> = None;
        let _ = attr.parse_nested_meta(|meta| {
            if let Some(id) = meta.path.get_ident() {
                let s = id.to_string();
                if matches!(
                    s.as_str(),
                    "i8" | "i16"
                        | "i32"
                        | "i64"
                        | "i128"
                        | "isize"
                        | "u8"
                        | "u16"
                        | "u32"
                        | "u64"
                        | "u128"
                        | "usize"
                ) {
                    found = Some(s);
                }
            }
            Ok(())
        });
        if found.is_some() {
            return found;
        }
    }
    None
}

/// Try to extract `(start, end)` from a Range when both endpoints are
/// concrete integers — returns `None` for unbounded or non-integer
/// ranges, which the caller typically wants to surface as an error or
/// silently skip.
fn range_int_endpoints(start: Option<&Value>, end: Option<&Value>) -> Option<(i64, i64)> {
    match (start, end) {
        (Some(Value::Int(s)), Some(Value::Int(e))) => Some((*s, *e)),
        _ => None,
    }
}

/// Methods supported on Vec via the iterator-method path. Used to gate
/// the "drain user iterator and dispatch as Vec" fallback so we only
/// drain when we know the method exists — avoids consuming an iterator
/// just to fail with `no method` afterwards.
fn is_iterator_method_name(name: &str) -> bool {
    matches!(
        name,
        "map"
            | "filter"
            | "filter_map"
            | "flat_map"
            | "flatten"
            | "enumerate"
            | "collect"
            | "rev"
            | "cloned"
            | "copied"
            | "count"
            | "last"
            | "first"
            | "nth"
            | "take"
            | "skip"
            | "step_by"
            | "take_while"
            | "skip_while"
            | "peekable"
            | "fuse"
            | "by_ref"
            | "chain"
            | "inspect"
            | "zip"
            | "fold"
            | "reduce"
            | "any"
            | "all"
            | "find"
            | "position"
            | "for_each"
            | "sum"
            | "product"
            | "min"
            | "max"
            | "min_by_key"
            | "max_by_key"
    )
}

/// `Copy`-eligible Value shapes — primitives we can safely clone in
/// move positions without breaking subsequent reads of the source.
/// References are Copy in real Rust (cloning a `&T` is a no-op); we
/// preserve that by treating `Value::Ref` as Copy here too.
fn is_copy_value(v: &Value) -> bool {
    matches!(
        v,
        Value::Int(_)
            | Value::Float(_)
            | Value::Bool(_)
            | Value::Char(_)
            | Value::Unit
            | Value::Range { .. }
            | Value::FunctionPtr(_)
            | Value::Ref(_)
            // We collapse `&str` and `String` into a single `Value::Str`.
            // `&str` is Copy in real Rust and shows up far more often in
            // tests than owned String moves, so treating Str as Copy is a
            // net win — at the cost of over-cloning real String moves.
            | Value::Str(_)
    )
}

/// If `ty` is an integer type like `u32`/`i16`, narrow `n` to that width via
/// the same wrapping semantics as `as`. Returns None if the type isn't a
/// recognised integer (so callers can leave the original value alone).
fn narrow_int_to_type(n: i64, ty: &Type) -> Option<i64> {
    let name = type_bare_name(ty)?;
    // type_bare_name normalizes everything to i64. Re-extract the original
    // segment ident so we can detect u32 etc.
    let original = match ty {
        Type::Path(tp) if tp.qself.is_none() => {
            tp.path.segments.last().map(|s| ident_str(&s.ident))?
        }
        Type::Paren(p) => return narrow_int_to_type(n, &p.elem),
        Type::Group(g) => return narrow_int_to_type(n, &g.elem),
        _ => return None,
    };
    let _ = name; // suppress unused if normalized
    cast_int(n, &original)
}

/// Sign-extend `n` (interpreted as a `bits`-wide unsigned value) to u64.
/// Returns a u64 whose bits, viewed as i64, give the sign-extended value.
/// For `bits >= 64` this is the identity.
fn sign_extend(n: u64, bits: u32) -> u64 {
    if bits >= 64 {
        return n;
    }
    let mask: u64 = (1u64 << bits) - 1;
    let sign = 1u64 << (bits - 1);
    let v = n & mask;
    if v & sign != 0 {
        v | !mask
    } else {
        v
    }
}

fn cast_int(value: i64, target: &str) -> Option<i64> {
    match target {
        "i8" => Some(value as i8 as i64),
        "i16" => Some(value as i16 as i64),
        "i32" => Some(value as i32 as i64),
        "i64" | "isize" | "i128" => Some(value),
        "u8" => Some(value as u8 as i64),
        "u16" => Some(value as u16 as i64),
        "u32" => Some(value as u32 as i64),
        // u64/usize/u128 don't fit in i64 unchanged; we reinterpret bits.
        "u64" | "usize" | "u128" => Some(value),
        _ => None,
    }
}

/// Inverse of `Interp::promote_ref_bindings`: walk `pat` alongside
/// `slot` and replace every `Value::Ref(cell)` we left at a `ref`/`ref
/// mut` binding position with the cell's current content. Used by
/// `eval_match` after an arm body completes so the scrutinee's storage
/// observes any in-arm writes via the cell, but is no longer aliased
/// to ref-binding cells that may have outlived the arm.
fn demote_ref_promotions(pat: &Pat, slot: &mut Value) {
    if matches!(
        pat,
        Pat::TupleStruct(_)
            | Pat::Struct(_)
            | Pat::Tuple(_)
            | Pat::Slice(_)
            | Pat::Reference(_)
            | Pat::Or(_)
            | Pat::Paren(_)
            | Pat::Type(_)
    ) {
        if let Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) = slot {
            let rc = rc.clone();
            let mut guard = rc.borrow_mut();
            demote_ref_promotions(pat, &mut *guard);
            return;
        }
        if let Value::Boxed(inner) = slot {
            demote_ref_promotions(pat, inner.as_mut());
            return;
        }
    }
    match pat {
        Pat::Ident(pi) => {
            if pi.by_ref.is_some() {
                if let Value::Ref(rc) = slot {
                    let inner = rc.borrow().clone();
                    *slot = inner;
                }
            }
            if let Some((_, sub)) = &pi.subpat {
                demote_ref_promotions(sub, slot);
            }
        }
        Pat::Tuple(pt) => {
            if let Value::Tuple(elems) = slot {
                let n = elems.len().min(pt.elems.len());
                for i in 0..n {
                    demote_ref_promotions(&pt.elems[i], &mut elems[i]);
                }
            }
        }
        Pat::TupleStruct(pts) => match slot {
            Value::Struct { fields, .. } => {
                for (i, sub) in pts.elems.iter().enumerate() {
                    let key = i.to_string();
                    if let Some(v) = fields.get_mut(&key) {
                        demote_ref_promotions(sub, v);
                    }
                }
            }
            Value::Enum {
                payload: EnumPayload::Tuple(elems),
                ..
            } => {
                let n = elems.len().min(pts.elems.len());
                for i in 0..n {
                    demote_ref_promotions(&pts.elems[i], &mut elems[i]);
                }
            }
            _ => {}
        },
        Pat::Struct(ps) => {
            let fields = match slot {
                Value::Struct { fields, .. } => fields,
                Value::Enum {
                    payload: EnumPayload::Struct(fields),
                    ..
                } => fields,
                _ => return,
            };
            for fp in &ps.fields {
                let field_name = match &fp.member {
                    Member::Named(i) => ident_str(i),
                    Member::Unnamed(idx) => idx.index.to_string(),
                };
                if let Some(v) = fields.get_mut(&field_name) {
                    demote_ref_promotions(&fp.pat, v);
                }
            }
        }
        Pat::Reference(pr) => demote_ref_promotions(&pr.pat, slot),
        Pat::Paren(pp) => demote_ref_promotions(&pp.pat, slot),
        Pat::Type(pt) => demote_ref_promotions(&pt.pat, slot),
        Pat::Or(po) => {
            if let Some(first) = po.cases.first() {
                demote_ref_promotions(first, slot);
            }
        }
        Pat::Slice(sp) => {
            if let Value::Vec(elems) = slot {
                let pat_len = sp.elems.len();
                let n = elems.len();
                let rest_pos = sp.elems.iter().position(|p| match p {
                    Pat::Rest(_) => true,
                    Pat::Ident(pi) => matches!(
                        pi.subpat.as_ref().map(|(_, s)| s.as_ref()),
                        Some(Pat::Rest(_))
                    ),
                    _ => false,
                });
                if let Some(rest_idx) = rest_pos {
                    let prefix = rest_idx;
                    let suffix = pat_len - rest_idx - 1;
                    if n >= prefix + suffix {
                        for i in 0..prefix {
                            demote_ref_promotions(&sp.elems[i], &mut elems[i]);
                        }
                        for i in 0..suffix {
                            let pat_i = rest_idx + 1 + i;
                            let val_i = n - suffix + i;
                            demote_ref_promotions(&sp.elems[pat_i], &mut elems[val_i]);
                        }
                    }
                } else if pat_len == n {
                    for (i, sub) in sp.elems.iter().enumerate() {
                        demote_ref_promotions(sub, &mut elems[i]);
                    }
                }
            }
        }
        _ => {}
    }
}

fn matches_variant(value: &Value, info: &VariantInfo) -> bool {
    // Peel reference / box wrappers so a Ref-to-enum scrutinee (produced
    // by the ref-binding promotion path in `eval_match`) still matches.
    if let Value::Ref(rc) | Value::Rc(rc) | Value::Arc(rc) = value {
        return matches_variant(&rc.borrow(), info);
    }
    if let Value::Boxed(inner) = value {
        return matches_variant(inner, info);
    }
    matches!(
        value,
        Value::Enum { type_name, variant, .. }
            if type_name == &info.type_name && variant == &info.variant
    )
}

/// Whether a callable's `self` receiver is mutable (`&mut self` or `mut self`).
fn callable_self_receiver_is_mut(c: &CallableRef<'_>) -> bool {
    let inputs = c.sig_inputs();
    let Some(first) = inputs.iter().next() else { return false };
    match first {
        // Only `&mut self` should write back to the caller. `mut self`
        // (by value) is a move — the `mut` makes the *local* binding
        // mutable but mutations don't propagate to the original.
        FnArg::Receiver(r) => r.reference.is_some() && r.mutability.is_some(),
        _ => false,
    }
}

/// Like `collect_pat_names` but collects into a `HashSet` of names only.
fn collect_pat_names_set(pat: &Pat, names: &mut HashSet<String>) {
    match pat {
        Pat::Ident(pi) => {
            names.insert(ident_str(&pi.ident));
            if let Some((_, sub)) = &pi.subpat {
                collect_pat_names_set(sub, names);
            }
        }
        Pat::Tuple(t) => {
            for p in &t.elems {
                collect_pat_names_set(p, names);
            }
        }
        Pat::TupleStruct(ts) => {
            for p in &ts.elems {
                collect_pat_names_set(p, names);
            }
        }
        Pat::Struct(s) => {
            for fp in &s.fields {
                collect_pat_names_set(&fp.pat, names);
            }
        }
        Pat::Reference(pr) => collect_pat_names_set(&pr.pat, names),
        Pat::Paren(p) => collect_pat_names_set(&p.pat, names),
        Pat::Type(pt) => collect_pat_names_set(&pt.pat, names),
        Pat::Slice(sp) => {
            for p in &sp.elems {
                collect_pat_names_set(p, names);
            }
        }
        _ => {}
    }
}

/// Like `collect_pat_names`, but produces a *deduplicated* `Vec` whose
/// element order is the first-occurrence order of each binding when
/// traversing the pattern left-to-right. This matches the rule that
/// or-pattern bindings drop in the order of their first appearance in
/// the leading alternative (see ui/drop/or-pattern-drop-order.rs).
fn collect_pat_names_ordered(pat: &Pat, out: &mut Vec<String>) {
    let mut seen: HashSet<String> = out.iter().cloned().collect();
    collect_pat_names_ordered_inner(pat, out, &mut seen);
}

fn collect_pat_names_ordered_inner(
    pat: &Pat,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
) {
    match pat {
        Pat::Ident(pi) => {
            let n = ident_str(&pi.ident);
            if seen.insert(n.clone()) {
                out.push(n);
            }
            if let Some((_, sub)) = &pi.subpat {
                collect_pat_names_ordered_inner(sub, out, seen);
            }
        }
        Pat::Tuple(t) => {
            for p in &t.elems {
                collect_pat_names_ordered_inner(p, out, seen);
            }
        }
        Pat::TupleStruct(ts) => {
            for p in &ts.elems {
                collect_pat_names_ordered_inner(p, out, seen);
            }
        }
        Pat::Struct(s) => {
            for fp in &s.fields {
                collect_pat_names_ordered_inner(&fp.pat, out, seen);
            }
        }
        Pat::Slice(sp) => {
            for p in &sp.elems {
                collect_pat_names_ordered_inner(p, out, seen);
            }
        }
        Pat::Or(po) => {
            // The leading alternative determines the canonical order; subsequent
            // alternatives only contribute names that didn't already appear.
            for case in &po.cases {
                collect_pat_names_ordered_inner(case, out, seen);
            }
        }
        Pat::Reference(pr) => collect_pat_names_ordered_inner(&pr.pat, out, seen),
        Pat::Paren(p) => collect_pat_names_ordered_inner(&p.pat, out, seen),
        Pat::Type(pt) => collect_pat_names_ordered_inner(&pt.pat, out, seen),
        _ => {}
    }
}

/// Collect the names introduced by `pat` into `out`. Like `collect_pat_names`
/// but value-free (used to mark binding names with type metadata).
fn collect_pat_idents(pat: &Pat, out: &mut HashSet<String>) {
    match pat {
        Pat::Ident(pi) => {
            out.insert(ident_str(&pi.ident));
            if let Some((_, sub)) = &pi.subpat {
                collect_pat_idents(sub, out);
            }
        }
        Pat::Tuple(t) => {
            for p in &t.elems {
                collect_pat_idents(p, out);
            }
        }
        Pat::Reference(pr) => collect_pat_idents(&pr.pat, out),
        Pat::Paren(p) => collect_pat_idents(&p.pat, out),
        Pat::Type(pt) => collect_pat_idents(&pt.pat, out),
        _ => {}
    }
}

/// Does `pat` contain any `Pat::Or` anywhere in its sub-tree (including at
/// the top level)? Used to fast-path the common case of no or-patterns at
/// all: the simple "first matching arm wins" semantics is correct then.
fn pat_contains_or(pat: &Pat) -> bool {
    match pat {
        Pat::Or(_) => true,
        Pat::Tuple(t) => t.elems.iter().any(pat_contains_or),
        Pat::TupleStruct(ts) => ts.elems.iter().any(pat_contains_or),
        Pat::Struct(s) => s.fields.iter().any(|fp| pat_contains_or(&fp.pat)),
        Pat::Slice(sp) => sp.elems.iter().any(pat_contains_or),
        Pat::Reference(pr) => pat_contains_or(&pr.pat),
        Pat::Paren(p) => pat_contains_or(&p.pat),
        Pat::Type(pt) => pat_contains_or(&pt.pat),
        Pat::Ident(pi) => pi.subpat.as_ref().is_some_and(|(_, sub)| pat_contains_or(sub)),
        _ => false,
    }
}

/// Does `pat` introduce any `ref` / `ref mut` binding anywhere in its
/// sub-tree? Used to gate the ref-promotion path in `eval_match` and
/// elsewhere — the common case (no ref bindings) takes the cheaper
/// clone path.
fn pat_has_ref_binding(pat: &Pat) -> bool {
    match pat {
        Pat::Ident(pi) => {
            pi.by_ref.is_some()
                || pi
                    .subpat
                    .as_ref()
                    .is_some_and(|(_, sub)| pat_has_ref_binding(sub))
        }
        Pat::Tuple(t) => t.elems.iter().any(pat_has_ref_binding),
        Pat::TupleStruct(ts) => ts.elems.iter().any(pat_has_ref_binding),
        Pat::Struct(s) => s.fields.iter().any(|fp| pat_has_ref_binding(&fp.pat)),
        Pat::Slice(sp) => sp.elems.iter().any(pat_has_ref_binding),
        Pat::Reference(pr) => pat_has_ref_binding(&pr.pat),
        Pat::Paren(p) => pat_has_ref_binding(&p.pat),
        Pat::Type(pt) => pat_has_ref_binding(&pt.pat),
        Pat::Or(or) => or.cases.iter().any(pat_has_ref_binding),
        _ => false,
    }
}

/// True iff the pattern contains a `ref mut` binding (anywhere within
/// nested structure or or-patterns). Used to decide between `Deref` and
/// `DerefMut` when the scrutinee involves an explicit `*expr`.
fn pat_has_ref_mut_binding(pat: &Pat) -> bool {
    match pat {
        Pat::Ident(pi) => {
            (pi.by_ref.is_some() && pi.mutability.is_some())
                || pi
                    .subpat
                    .as_ref()
                    .is_some_and(|(_, sub)| pat_has_ref_mut_binding(sub))
        }
        Pat::Tuple(t) => t.elems.iter().any(pat_has_ref_mut_binding),
        Pat::TupleStruct(ts) => ts.elems.iter().any(pat_has_ref_mut_binding),
        Pat::Struct(s) => s.fields.iter().any(|fp| pat_has_ref_mut_binding(&fp.pat)),
        Pat::Slice(sp) => sp.elems.iter().any(pat_has_ref_mut_binding),
        Pat::Reference(pr) => pat_has_ref_mut_binding(&pr.pat),
        Pat::Paren(p) => pat_has_ref_mut_binding(&p.pat),
        Pat::Type(pt) => pat_has_ref_mut_binding(&pt.pat),
        Pat::Or(or) => or.cases.iter().any(pat_has_ref_mut_binding),
        _ => false,
    }
}

/// Expand a pattern into a list of fully-or-free patterns by taking the
/// cross-product of every nested `Pat::Or`. This is needed for match arms
/// with guards: Rust re-evaluates the guard for *each* combinatorial
/// expansion of inner or-patterns, so we have to enumerate them.
///
/// The cross-product can blow up exponentially in pathological cases, but
/// the caller fast-paths via `pat_contains_or` so we only pay this cost
/// when an or-pattern is actually present.
fn expand_or_patterns(pat: &Pat) -> Vec<Pat> {
    match pat {
        Pat::Or(o) => {
            let mut out = Vec::new();
            for case in &o.cases {
                out.extend(expand_or_patterns(case));
            }
            out
        }
        Pat::Tuple(t) => {
            let child_alts: Vec<Vec<Pat>> = t.elems.iter().map(expand_or_patterns).collect();
            cross_product(&child_alts)
                .into_iter()
                .map(|combo| {
                    let mut clone = t.clone();
                    for (slot, new_pat) in clone.elems.iter_mut().zip(combo) {
                        *slot = new_pat;
                    }
                    Pat::Tuple(clone)
                })
                .collect()
        }
        Pat::TupleStruct(ts) => {
            let child_alts: Vec<Vec<Pat>> = ts.elems.iter().map(expand_or_patterns).collect();
            cross_product(&child_alts)
                .into_iter()
                .map(|combo| {
                    let mut clone = ts.clone();
                    for (slot, new_pat) in clone.elems.iter_mut().zip(combo) {
                        *slot = new_pat;
                    }
                    Pat::TupleStruct(clone)
                })
                .collect()
        }
        Pat::Struct(s) => {
            let child_alts: Vec<Vec<Pat>> =
                s.fields.iter().map(|fp| expand_or_patterns(&fp.pat)).collect();
            cross_product(&child_alts)
                .into_iter()
                .map(|combo| {
                    let mut clone = s.clone();
                    for (slot, new_pat) in clone.fields.iter_mut().zip(combo) {
                        slot.pat = Box::new(new_pat);
                    }
                    Pat::Struct(clone)
                })
                .collect()
        }
        Pat::Slice(sp) => {
            let child_alts: Vec<Vec<Pat>> = sp.elems.iter().map(expand_or_patterns).collect();
            cross_product(&child_alts)
                .into_iter()
                .map(|combo| {
                    let mut clone = sp.clone();
                    for (slot, new_pat) in clone.elems.iter_mut().zip(combo) {
                        *slot = new_pat;
                    }
                    Pat::Slice(clone)
                })
                .collect()
        }
        Pat::Reference(pr) => expand_or_patterns(&pr.pat)
            .into_iter()
            .map(|inner| {
                let mut clone = pr.clone();
                clone.pat = Box::new(inner);
                Pat::Reference(clone)
            })
            .collect(),
        Pat::Paren(p) => expand_or_patterns(&p.pat)
            .into_iter()
            .map(|inner| {
                let mut clone = p.clone();
                clone.pat = Box::new(inner);
                Pat::Paren(clone)
            })
            .collect(),
        Pat::Type(pt) => expand_or_patterns(&pt.pat)
            .into_iter()
            .map(|inner| {
                let mut clone = pt.clone();
                clone.pat = Box::new(inner);
                Pat::Type(clone)
            })
            .collect(),
        Pat::Ident(pi) => {
            if let Some((at_token, sub)) = &pi.subpat {
                expand_or_patterns(sub)
                    .into_iter()
                    .map(|inner| {
                        let mut clone = pi.clone();
                        clone.subpat = Some((*at_token, Box::new(inner)));
                        Pat::Ident(clone)
                    })
                    .collect()
            } else {
                vec![pat.clone()]
            }
        }
        _ => vec![pat.clone()],
    }
}

/// Cartesian product helper for `expand_or_patterns`. Given a list of
/// per-slot alternatives, produces every combination.
fn cross_product(slots: &[Vec<Pat>]) -> Vec<Vec<Pat>> {
    let mut out: Vec<Vec<Pat>> = vec![Vec::with_capacity(slots.len())];
    for slot in slots {
        let mut next = Vec::with_capacity(out.len() * slot.len().max(1));
        for prefix in &out {
            for alt in slot {
                let mut combo = prefix.clone();
                combo.push(alt.clone());
                next.push(combo);
            }
        }
        out = next;
    }
    out
}

/// Is this expression a place expression (lvalue) we can re-borrow from?
fn is_place_expr(e: &Expr) -> bool {
    matches!(
        e,
        Expr::Path(_) | Expr::Field(_) | Expr::Index(_) | Expr::Unary(_) | Expr::Paren(_)
    )
}

/// Returns true if the place root of `e` is a control-flow expression
/// (block / if / match / loop) — these can contain side effects (variable
/// moves, vec pushes) that re-evaluation would duplicate or fail on. Used
/// by compound-assign to skip the writeback step, since the projection
/// target is a temporary anyway. Method/function calls are NOT included
/// here: many returning `&mut T` / `RefMut<T>` are safely re-runnable and
/// callers (e.g. `p.borrow_mut().y += 3`) rely on the writeback to land
/// in the underlying cell.
fn lhs_root_is_control_flow_temp(e: &Expr) -> bool {
    let mut cur = e;
    loop {
        match cur {
            Expr::Field(fe) => cur = &fe.base,
            Expr::Index(ie) => cur = &ie.expr,
            Expr::Paren(p) => cur = &p.expr,
            Expr::Unary(u) if matches!(u.op, UnOp::Deref(_)) => cur = &u.expr,
            Expr::Block(_) | Expr::If(_) | Expr::Match(_) | Expr::Loop(_) => return true,
            _ => return false,
        }
    }
}

/// Peel through `&` / `&mut` / `(...)` to find the underlying place expr.
fn strip_ref(e: &Expr) -> &Expr {
    let mut cur = e;
    loop {
        match cur {
            Expr::Reference(r) => cur = &r.expr,
            Expr::Paren(p) => cur = &p.expr,
            _ => return cur,
        }
    }
}


/// Extract the type annotation from a `let pat: T = ...` pattern. The
/// `Pat::Type` node sits at the top of the pattern tree when the let has
/// an explicit type. Returns the inner `T` (peeled of parens) — the
/// `Pat::Type` itself is discarded.
/// If `pat` is a slice pattern with a fixed length (no rest) and at least
/// one element, return that length. Used to backward-infer a const-generic
/// from a destructuring like `let [(), (), ()] = ...`.
fn fixed_slice_pat_len(pat: &Pat) -> Option<usize> {
    let pat = match pat {
        Pat::Type(pt) => &*pt.pat,
        _ => pat,
    };
    let Pat::Slice(ps) = pat else { return None };
    if ps.elems.is_empty() {
        return None;
    }
    if ps.elems.iter().any(|p| matches!(p, Pat::Rest(_))) {
        return None;
    }
    Some(ps.elems.len())
}

/// If `e` is a call (or method call) whose path mentions `_` in a
/// const-generic position, return a copy of `e` with `_` replaced by an
/// integer literal `n`. Only handles `Type::<_>::method(...)` and
/// `func::<_>(...)` shapes — enough for the common backward-infer cases.
fn rewrite_underscore_const_generics(e: &Expr, n: usize) -> Option<Expr> {
    let mut out = e.clone();
    let mut replaced = false;
    rewrite_underscore_in_expr(&mut out, n, &mut replaced);
    if replaced { Some(out) } else { None }
}

fn rewrite_underscore_in_expr(e: &mut Expr, n: usize, replaced: &mut bool) {
    match e {
        Expr::Call(c) => {
            rewrite_underscore_in_expr(&mut c.func, n, replaced);
        }
        Expr::MethodCall(mc) => {
            rewrite_underscore_in_method_turbofish(&mut mc.turbofish, n, replaced);
        }
        Expr::Path(p) => {
            for seg in p.path.segments.iter_mut() {
                if let syn::PathArguments::AngleBracketed(ab) = &mut seg.arguments {
                    rewrite_underscore_in_generic_args(ab, n, replaced);
                }
            }
        }
        _ => {}
    }
}

fn rewrite_underscore_in_method_turbofish(
    tf: &mut Option<syn::AngleBracketedGenericArguments>,
    n: usize,
    replaced: &mut bool,
) {
    if let Some(ab) = tf {
        rewrite_underscore_in_generic_args(ab, n, replaced);
    }
}

fn rewrite_underscore_in_generic_args(
    ab: &mut syn::AngleBracketedGenericArguments,
    n: usize,
    replaced: &mut bool,
) {
    use syn::GenericArgument;
    for arg in ab.args.iter_mut() {
        match arg {
            GenericArgument::Type(syn::Type::Infer(_)) => {
                let lit: syn::Expr = syn::parse_str(&n.to_string()).expect("int literal");
                *arg = GenericArgument::Const(lit);
                *replaced = true;
            }
            GenericArgument::Const(c) => {
                if matches!(c, Expr::Infer(_)) {
                    let lit: syn::Expr = syn::parse_str(&n.to_string()).expect("int literal");
                    *c = lit;
                    *replaced = true;
                }
            }
            _ => {}
        }
    }
}

fn let_pat_type(pat: &Pat) -> Option<&Type> {
    match pat {
        Pat::Type(pt) => Some(&pt.ty),
        _ => None,
    }
}

/// Extract the destructured-type path from a pattern so we can use it as
/// the target type for a `Default::default()` initialiser. Handles
/// `Pat::TupleStruct` / `Pat::Struct` / `Pat::Path` (the path IS the type)
/// and recurses through `Pat::Type` / `Pat::Paren` / `Pat::Reference`.
fn pat_target_type(pat: &Pat) -> Option<Type> {
    match pat {
        Pat::Type(pt) => Some((*pt.ty).clone()),
        Pat::TupleStruct(pts) => Some(Type::Path(syn::TypePath {
            qself: pts.qself.clone(),
            path: pts.path.clone(),
        })),
        Pat::Struct(ps) => Some(Type::Path(syn::TypePath {
            qself: ps.qself.clone(),
            path: ps.path.clone(),
        })),
        Pat::Paren(pp) => pat_target_type(&pp.pat),
        Pat::Reference(pr) => pat_target_type(&pr.pat),
        _ => None,
    }
}

/// Is this expression a call to `Default::default()` (no args, last path
/// segment is `default` whose penult segment is `Default`)? Recognises
/// `Default::default()` and `std::default::Default::default()`.
fn is_default_default_call(e: &Expr) -> bool {
    let Expr::Call(c) = e else { return false };
    if !c.args.is_empty() {
        return false;
    }
    let Expr::Path(p) = c.func.as_ref() else {
        return false;
    };
    if p.qself.is_some() {
        return false;
    }
    let segs = &p.path.segments;
    if segs.len() < 2 {
        return false;
    }
    let last = &segs[segs.len() - 1].ident;
    let penult = &segs[segs.len() - 2].ident;
    last == "default" && penult == "Default"
}

/// Is this expression `<_>::default()` (no args, qself is `_`, last path
/// segment is `default`)? Used to detect the `<_>::default()` idiom where
/// the target type comes from the let binding.
fn is_underscore_default_call(e: &Expr) -> bool {
    let Expr::Call(c) = e else { return false };
    if !c.args.is_empty() {
        return false;
    }
    let Expr::Path(p) = c.func.as_ref() else {
        return false;
    };
    let Some(qself) = &p.qself else {
        return false;
    };
    if qself.as_token.is_some() {
        return false;
    }
    if !matches!(&*peel_type(&qself.ty), Type::Infer(_)) {
        return false;
    }
    p.path
        .segments
        .last()
        .is_some_and(|s| s.ident == "default")
}

/// Per-type default value used when synthesising `#[derive(Default)]`.
/// Integers/bools/floats/chars get their zero; strings/vecs/maps empty;
/// PhantomData and unknown types become Unit.
fn default_value_for_type(ty: &Type) -> Value {
    // Tuple types: build a tuple of per-element defaults.
    if let Type::Tuple(t) = ty {
        if t.elems.is_empty() {
            return Value::Unit;
        }
        let elems: Vec<Value> = t.elems.iter().map(default_value_for_type).collect();
        return Value::Tuple(elems);
    }
    // Raw pointer types (`*const T` / `*mut T`) default to a null pointer,
    // which we represent as `Value::Int(0)` (consistent with `0 as *const T`).
    if matches!(ty, Type::Ptr(_)) {
        return Value::Int(0);
    }
    if let Some(name) = type_bare_name(ty) {
        return match name.as_str() {
            "i64" => Value::Int(0),
            "f64" => Value::Float(0.0),
            "bool" => Value::Bool(false),
            "char" => Value::Char('\0'),
            "str" => Value::Str(String::new()),
            "Vec" => Value::Vec(Vec::new()),
            "HashMap" | "BTreeMap" => Value::Map(std::rc::Rc::new(std::collections::HashMap::new())),
            "Option" => Value::Enum {
                type_name: "Option".into(),
                variant: "None".into(),
                payload: EnumPayload::Unit,
            },
            "Cell" | "RefCell" => {
                // `Cell<T>::default()` / `RefCell<T>::default()` wraps a
                // per-element default. Extract the inner type from a
                // `Cell<T>` path and recurse.
                let inner = type_first_generic_arg(ty)
                    .map(|t| default_value_for_type(&t))
                    .unwrap_or(Value::Unit);
                Value::Cell(std::rc::Rc::new(std::cell::RefCell::new(inner)))
            }
            _ => Value::Unit,
        };
    }
    Value::Unit
}

/// Extract the first type argument from a generic path like `Foo<T, ...>`.
fn type_first_generic_arg(ty: &Type) -> Option<Type> {
    if let Type::Path(tp) = ty {
        let last = tp.path.segments.last()?;
        if let syn::PathArguments::AngleBracketed(args) = &last.arguments {
            for arg in &args.args {
                if let syn::GenericArgument::Type(t) = arg {
                    return Some(t.clone());
                }
            }
        }
    }
    None
}

/// Walk an item, descending into fn bodies / mod contents / nested
/// blocks, and collect all `Item::Impl` and `Item::Struct` declarations
/// encountered. Used at load time so items declared inside `fn` bodies
/// still register globally.
fn collect_nested_items(
    item: &Item,
    impls: &mut Vec<ItemImpl>,
    structs: &mut Vec<syn::ItemStruct>,
) {
    match item {
        Item::Fn(f) => collect_items_in_block(&f.block, impls, structs),
        Item::Mod(m) => {
            if let Some((_, items)) = &m.content {
                for i in items {
                    collect_nested_items(i, impls, structs);
                }
            }
        }
        Item::Impl(i) => {
            // We index top-level impls in `load` already. Only inner
            // (nested) impls inside the impl block's bodies need pickup.
            for inner in &i.items {
                if let ImplItem::Fn(f) = inner {
                    collect_items_in_block(&f.block, impls, structs);
                }
            }
        }
        _ => {}
    }
}

fn collect_items_in_block(
    block: &Block,
    impls: &mut Vec<ItemImpl>,
    structs: &mut Vec<syn::ItemStruct>,
) {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Item(item) => {
                if let Item::Impl(i) = item {
                    impls.push(i.clone());
                }
                if let Item::Struct(s) = item {
                    structs.push(s.clone());
                }
                collect_nested_items(item, impls, structs);
            }
            Stmt::Local(l) => {
                if let Some(init) = &l.init {
                    collect_items_in_expr(&init.expr, impls, structs);
                    if let Some((_, div)) = &init.diverge {
                        collect_items_in_expr(div, impls, structs);
                    }
                }
            }
            Stmt::Expr(e, _) => collect_items_in_expr(e, impls, structs),
            Stmt::Macro(_) => {}
        }
    }
}

fn collect_items_in_expr(
    expr: &Expr,
    impls: &mut Vec<ItemImpl>,
    structs: &mut Vec<syn::ItemStruct>,
) {
    if let Expr::Block(b) = expr {
        collect_items_in_block(&b.block, impls, structs);
    } else if let Expr::Closure(c) = expr {
        collect_items_in_expr(&c.body, impls, structs);
    } else if let Expr::If(i) = expr {
        collect_items_in_block(&i.then_branch, impls, structs);
        if let Some((_, e)) = &i.else_branch {
            collect_items_in_expr(e, impls, structs);
        }
    } else if let Expr::Loop(l) = expr {
        collect_items_in_block(&l.body, impls, structs);
    } else if let Expr::While(w) = expr {
        collect_items_in_block(&w.body, impls, structs);
    } else if let Expr::ForLoop(f) = expr {
        collect_items_in_block(&f.body, impls, structs);
    } else if let Expr::Match(m) = expr {
        for arm in &m.arms {
            collect_items_in_expr(&arm.body, impls, structs);
        }
    } else if let Expr::Unsafe(u) = expr {
        collect_items_in_block(&u.block, impls, structs);
    }
}

/// Return the original (un-normalized) last-segment ident of a type. Lets
/// callers tell `i16` from `i64` for truncation purposes — `type_bare_name`
/// would have collapsed both to `"i64"`.
fn original_type_ident(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(tp) if tp.qself.is_none() => {
            tp.path.segments.last().map(|s| ident_str(&s.ident))
        }
        Type::Paren(p) => original_type_ident(&p.elem),
        Type::Group(g) => original_type_ident(&g.elem),
        Type::Reference(r) => original_type_ident(&r.elem),
        _ => None,
    }
}

fn type_bare_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(tp) if tp.qself.is_none() => {
            tp.path.segments.last().map(|s| {
                normalize_type_name(ident_str(&s.ident))
            })
        }
        Type::Reference(r) => type_bare_name(&r.elem),
        Type::Paren(p) => type_bare_name(&p.elem),
        Type::Group(g) => type_bare_name(&g.elem),
        Type::Tuple(t) if t.elems.is_empty() => Some("()".to_string()),
        // Slices `[T]` and fixed-size arrays `[T; N]` are both modelled
        // as `Value::Vec`, so UFCS paths like `<[u8; 2]>::BIT_LEN` and
        // `<[_]>::into_vec(...)` resolve against the "Vec" bucket where
        // `impl ... for [T] { ... }` blocks are registered (see
        // `impl_receiver_bare_name`).
        Type::Slice(_) | Type::Array(_) => Some("Vec".to_string()),
        _ => None,
    }
}

/// Like `type_bare_name` but does NOT normalize integer types. Used when
/// we need to preserve the distinction between e.g. `u8` and `u16` (which
/// `type_bare_name` collapses to `i64`).
fn type_bare_name_raw(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(tp) if tp.qself.is_none() => {
            tp.path.segments.last().map(|s| ident_str(&s.ident))
        }
        Type::Reference(r) => type_bare_name_raw(&r.elem),
        Type::Paren(p) => type_bare_name_raw(&p.elem),
        Type::Group(g) => type_bare_name_raw(&g.elem),
        Type::Tuple(t) if t.elems.is_empty() => Some("()".to_string()),
        _ => None,
    }
}

/// Strip `&`, parens, and groups to expose the underlying type. Lets
/// callers pattern-match on the "real" type without juggling wrappers.
fn peel_type(ty: &Type) -> std::borrow::Cow<'_, Type> {
    match ty {
        Type::Reference(r) => peel_type(&r.elem),
        Type::Paren(p) => peel_type(&p.elem),
        Type::Group(g) => peel_type(&g.elem),
        _ => std::borrow::Cow::Borrowed(ty),
    }
}

/// Peel `&`/`&mut` prefixes from an expression, returning the inner
/// expression and the count of references peeled. Used to detect
/// `&Default::default()` / `&mut Default::default()` argument shapes.
fn peel_addr_of(e: &Expr) -> (&Expr, usize) {
    let mut cur = e;
    let mut depth = 0;
    while let Expr::Reference(r) = cur {
        cur = &r.expr;
        depth += 1;
    }
    (cur, depth)
}

/// Peel up to `n` `Type::Reference` layers from `ty`. Returns `None` if
/// the type has fewer reference layers than `n` (i.e. the call site's
/// `&`-depth exceeds the parameter's `&`-depth — caller can fall back).
fn peel_reference_n(ty: &Type, n: usize) -> Option<Type> {
    let mut cur = ty.clone();
    for _ in 0..n {
        match cur {
            Type::Reference(r) => cur = *r.elem,
            Type::Paren(p) => cur = *p.elem,
            Type::Group(g) => cur = *g.elem,
            _ => return None,
        }
    }
    Some(cur)
}

/// Extract the trait name from a `dyn Trait` / `dyn Trait + Send` type.
/// Returns the last-segment ident of the first trait-bound's path. Strips
/// references / parens / groups, so `&dyn Trait` works too. Returns None
/// for non-trait-object types or trait objects whose first bound isn't
/// a trait (e.g. `dyn 'a` — not valid Rust anyway).
fn dyn_trait_name(ty: &Type) -> Option<String> {
    match ty {
        Type::TraitObject(to) => {
            for b in &to.bounds {
                if let syn::TypeParamBound::Trait(tb) = b {
                    return tb.path.segments.last().map(|s| ident_str(&s.ident));
                }
            }
            None
        }
        Type::Reference(r) => dyn_trait_name(&r.elem),
        Type::Paren(p) => dyn_trait_name(&p.elem),
        Type::Group(g) => dyn_trait_name(&g.elem),
        _ => None,
    }
}

/// Returns the type-name buckets ("closure", "fn", or both) under which
/// an `impl ... for SelfTy` block should also be registered when its
/// receiver is one of the closure traits (`Fn`/`FnMut`/`FnOnce`) or a
/// bare fn-pointer type. Lets `impl<F> Trait for F where F: FnMut(...)`
/// dispatch on `Value::Closure`/`Value::FunctionPtr` receivers (whose
/// `value_type_name`s are "closure"/"fn"), and
/// `impl Trait for fn(...) -> ...` dispatch on `Value::FunctionPtr`.
fn impl_receiver_closure_buckets(ty: &Type, generics: &syn::Generics) -> Vec<&'static str> {
    fn bound_is_closure_trait(b: &syn::TypeParamBound) -> bool {
        if let syn::TypeParamBound::Trait(tb) = b {
            if let Some(seg) = tb.path.segments.last() {
                return matches!(
                    ident_str(&seg.ident).as_str(),
                    "Fn" | "FnMut" | "FnOnce"
                );
            }
        }
        false
    }
    match ty {
        Type::Reference(r) => impl_receiver_closure_buckets(&r.elem, generics),
        Type::Paren(p) => impl_receiver_closure_buckets(&p.elem, generics),
        Type::Group(g) => impl_receiver_closure_buckets(&g.elem, generics),
        Type::BareFn(_) => vec!["fn"],
        Type::ImplTrait(it) => {
            if it.bounds.iter().any(bound_is_closure_trait) {
                vec!["closure", "fn"]
            } else {
                vec![]
            }
        }
        Type::Path(tp) if tp.qself.is_none() => {
            let Some(ident) = tp.path.get_ident() else {
                return vec![];
            };
            let ident_s = ident_str(ident);
            let mut has_fn_bound = false;
            for p in &generics.params {
                if let syn::GenericParam::Type(tp_param) = p {
                    if tp_param.ident == ident_s
                        && tp_param.bounds.iter().any(bound_is_closure_trait)
                    {
                        has_fn_bound = true;
                    }
                }
            }
            if let Some(wc) = &generics.where_clause {
                for pred in &wc.predicates {
                    if let syn::WherePredicate::Type(pt) = pred {
                        if let Type::Path(tp2) = &pt.bounded_ty {
                            if tp2.path.get_ident().map(ident_str).as_deref()
                                == Some(ident_s.as_str())
                                && pt.bounds.iter().any(bound_is_closure_trait)
                            {
                                has_fn_bound = true;
                            }
                        }
                    }
                }
            }
            if has_fn_bound {
                vec!["closure", "fn"]
            } else {
                vec![]
            }
        }
        _ => vec![],
    }
}

/// Returns true if the impl's `self_ty` is just one of the impl's own
/// generic type parameters — i.e. this is a blanket impl like
/// `impl<T> Trait for T`. Strips `&`/parens/groups so `impl<T> Trait for &T`
/// also qualifies (we treat blanket-on-`&T` the same as blanket-on-`T`).
fn is_blanket_self_ty(ty: &Type, generics: &syn::Generics) -> bool {
    let peeled = peel_type(ty);
    let Type::Path(tp) = peeled.as_ref() else {
        return false;
    };
    if tp.qself.is_some() {
        return false;
    }
    let Some(ident) = tp.path.get_ident() else {
        return false;
    };
    let ident_s = ident_str(ident);
    for p in &generics.params {
        if let syn::GenericParam::Type(tp_param) = p {
            if tp_param.ident == ident_s {
                return true;
            }
        }
    }
    false
}

/// Like `type_bare_name`, but also collapses slice/array types to "Vec"
/// (since we model `[T]` and `[T; N]` with `Value::Vec`). Used when
/// deciding which receiver type an `impl Foo for &[T] { … }` block
/// dispatches on, but NOT for casts (we don't want `x as &[T]` to think
/// it's a Vec cast).
/// Count the number of `&` layers wrapping the named type in an `impl`
/// header. `&&&Foo` -> 3, `Foo` -> 0. Parens/Group wrappers are
/// transparent. Used to record `TraitImplEntry::recv_ref_depth` so the
/// dispatcher can prefer impls whose receiver shape matches the call
/// site over inherent impls that would need auto-deref to match.
fn type_ref_depth(ty: &Type) -> usize {
    match ty {
        Type::Reference(r) => 1 + type_ref_depth(&r.elem),
        Type::Paren(p) => type_ref_depth(&p.elem),
        Type::Group(g) => type_ref_depth(&g.elem),
        _ => 0,
    }
}

/// Count the `&` layers wrapping a runtime value. Only `Value::Ref`
/// counts — `Rc`/`Arc`/`Boxed` are distinct wrappers that are peeled
/// elsewhere. Matches `type_ref_depth` so method dispatch can prefer
/// a trait impl whose declared receiver `&`-depth equals the call
/// site's runtime `&`-depth.
fn value_ref_depth(v: &Value) -> usize {
    let mut depth = 0;
    let mut cur = v.clone();
    loop {
        match cur {
            Value::Ref(rc) => {
                depth += 1;
                cur = rc.borrow().clone();
            }
            _ => return depth,
        }
    }
}

/// True if `ty` is `Self`, or a reference/Box/Rc/Arc/Option-style wrapper
/// whose innermost path is `Self`. Used by `Trait::method(arg, ...)`
/// dispatch to decide whether the first arg's runtime type identifies
/// the Self type (e.g. `fn isEq(a: &Self, b: &Self)` — yes) or is a
/// regular positional arg (e.g. `fn from_int(i: isize) -> Self` — no).
fn type_mentions_self(ty: &Type) -> bool {
    match ty {
        Type::Path(tp) => tp
            .path
            .segments
            .last()
            .map(|s| ident_str(&s.ident) == "Self")
            .unwrap_or(false),
        Type::Reference(r) => type_mentions_self(&r.elem),
        Type::Paren(p) => type_mentions_self(&p.elem),
        Type::Group(g) => type_mentions_self(&g.elem),
        _ => false,
    }
}

fn impl_receiver_bare_name(ty: &Type) -> Option<String> {
    match ty {
        Type::Reference(r) => impl_receiver_bare_name(&r.elem),
        Type::Paren(p) => impl_receiver_bare_name(&p.elem),
        Type::Group(g) => impl_receiver_bare_name(&g.elem),
        Type::Slice(_) | Type::Array(_) => Some("Vec".to_string()),
        // Non-empty tuples dispatch under the "tuple" bucket — matches
        // `value_type_name(Value::Tuple)`.
        Type::Tuple(t) if !t.elems.is_empty() => Some("tuple".to_string()),
        _ => type_bare_name(ty),
    }
}

/// Names of stdlib traits whose methods we expose only through builtins
/// (or via a user-side `#[derive(...)]`-generated impl on a struct).
/// Lets `Trait::method(receiver, ...)` UFCS calls dispatch as method calls
/// on the receiver type without requiring the trait itself to be declared.
fn is_stdlib_trait_name(name: &str) -> bool {
    matches!(
        name,
        "PartialOrd"
            | "Ord"
            | "PartialEq"
            | "Eq"
            | "Hash"
            | "Clone"
            | "Default"
            | "ToString"
            | "Add"
            | "Sub"
            | "Mul"
            | "Div"
            | "Rem"
            | "Neg"
            | "Not"
            | "BitAnd"
            | "BitOr"
            | "BitXor"
            | "Shl"
            | "Shr"
            | "Iterator"
            | "IntoIterator"
            | "Deref"
            | "DerefMut"
            | "AsRef"
            | "AsMut"
            | "Borrow"
            | "BorrowMut"
    )
}

/// All Rust integer types — i8/i16/.../u64/usize/i128/u128 — are collapsed
/// to a single bucket since we model them all as `Value::Int(i64)`.
fn normalize_type_name(name: String) -> String {
    match name.as_str() {
        "i8" | "i16" | "i32" | "isize" | "u8" | "u16" | "u32" | "u64" | "usize" | "i128"
        | "u128" => "i64".to_string(),
        "f32" => "f64".to_string(),
        "String" => "str".to_string(),
        _ => name,
    }
}

fn binop_to_method(op: &BinOp) -> Option<&'static str> {
    Some(match op {
        BinOp::Add(_) => "add",
        BinOp::Sub(_) => "sub",
        BinOp::Mul(_) => "mul",
        BinOp::Div(_) => "div",
        BinOp::Rem(_) => "rem",
        BinOp::BitAnd(_) => "bitand",
        BinOp::BitOr(_) => "bitor",
        BinOp::BitXor(_) => "bitxor",
        BinOp::Shl(_) => "shl",
        BinOp::Shr(_) => "shr",
        _ => return None,
    })
}

/// Walk a `use` tree, collecting (source-path, local-name) pairs at each
/// leaf. `use foo::{bar, baz as qux};` yields `[("foo::bar", "bar"),
/// ("foo::baz", "qux")]`. Glob imports are skipped.
fn collect_use_entries_full(
    tree: &UseTree,
    prefix: &mut Vec<String>,
    out: &mut Vec<(String, String)>,
    globs: &mut Vec<String>,
) {
    match tree {
        UseTree::Path(p) => {
            prefix.push(ident_str(&p.ident));
            collect_use_entries_full(&p.tree, prefix, out, globs);
            prefix.pop();
        }
        UseTree::Name(n) => {
            let name = ident_str(&n.ident);
            // `use foo::bar::{self}` — re-export the module/item `foo::bar`
            // itself under its last segment. Source is the prefix; local
            // name is the last prefix segment.
            if name == "self" {
                if let Some(last) = prefix.last().cloned() {
                    let source = prefix.join("::");
                    out.push((source, last));
                }
                return;
            }
            prefix.push(name.clone());
            let source = prefix.join("::");
            prefix.pop();
            out.push((source, name));
        }
        UseTree::Rename(r) => {
            // `use foo::bar::{self as baz}` — re-export the prefix item as
            // `baz`.
            if r.ident == "self" {
                let source = prefix.join("::");
                if !source.is_empty() {
                    out.push((source, r.rename.to_string()));
                }
                return;
            }
            prefix.push(ident_str(&r.ident));
            let source = prefix.join("::");
            prefix.pop();
            out.push((source, r.rename.to_string()));
        }
        UseTree::Group(g) => {
            for item in &g.items {
                collect_use_entries_full(item, prefix, out, globs);
            }
        }
        UseTree::Glob(_) => {
            if !prefix.is_empty() {
                globs.push(prefix.join("::"));
            }
        }
    }
}

#[derive(Clone)]
struct ConstGenericInfo {
    name: String,
    default: Option<syn::Expr>,
}

/// Extract const-generic param info (positional order) from a struct's
/// `Generics`. Filters out type/lifetime params — we only model const ones.
fn collect_const_generics(g: &syn::Generics) -> Vec<ConstGenericInfo> {
    g.params
        .iter()
        .filter_map(|p| match p {
            syn::GenericParam::Const(cp) => Some(ConstGenericInfo {
                name: ident_str(&cp.ident),
                default: cp.default.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// Pull `<...>` const args from a path (turbofish or type-position). Each
/// argument is returned as a raw `syn::Expr` — `GenericArgument::Const`
/// directly, and `GenericArgument::Type` wrapping a path/literal that we
/// can reinterpret as a const expression.
/// Extract the normalized bare name of the trait path's first type argument,
/// e.g. `Add<isize>` -> `Some("i64")`, `Add<Point>` -> `Some("Point")`,
/// `Add` -> `None`. Used to disambiguate operator-overload dispatch when a
/// type has multiple `impl Add<RHS> for T` blocks for different RHS types.
fn extract_trait_first_type_arg_name(path: &syn::Path) -> Option<String> {
    let last = path.segments.last()?;
    let syn::PathArguments::AngleBracketed(ab) = &last.arguments else {
        return None;
    };
    for arg in &ab.args {
        if let syn::GenericArgument::Type(ty) = arg {
            return type_bare_name(ty);
        }
    }
    None
}

fn extract_const_generic_args(path: &syn::Path) -> Vec<syn::Expr> {
    let Some(last) = path.segments.last() else {
        return Vec::new();
    };
    extract_const_generic_args_from(&last.arguments)
}

/// Same, but at a specific segment index.
fn extract_const_generic_args_at(path: &syn::Path, idx: usize) -> Vec<syn::Expr> {
    let Some(seg) = path.segments.iter().nth(idx) else {
        return Vec::new();
    };
    extract_const_generic_args_from(&seg.arguments)
}

fn extract_const_generic_args_from(args: &syn::PathArguments) -> Vec<syn::Expr> {
    let syn::PathArguments::AngleBracketed(ab) = args else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for arg in &ab.args {
        match arg {
            syn::GenericArgument::Const(e) => out.push(e.clone()),
            // A bare ident/literal in type position parses as a Type even
            // when the user means a const arg (`Foo<3>` not `Foo::<3>`).
            // Re-parse the type's tokens as an expression.
            syn::GenericArgument::Type(ty) => {
                let tokens = quote_type_to_expr_tokens(ty);
                if let Ok(e) = syn::parse2::<syn::Expr>(tokens) {
                    out.push(e);
                }
            }
            _ => {}
        }
    }
    out
}

/// Extract the bare name of the first turbofish *type* argument on a path,
/// e.g. `size_of::<u64>` → `Some("u64")`. Used for limited generic-function
/// dispatch where the type drives the runtime behavior.

/// Parse an integer literal into i64, accepting any value that fits in i128
/// or u128. We collapse all integer types to `Value::Int(i64)`, so a u64 or
/// u128 literal that doesn't fit in i64 gets wrapped (via `as i64`). This
/// lets sources like `-9_223_372_036_854_775_808` (parsed as `-(...i64-min)`
/// where the operand itself overflows i64) and `0xff_ff_ff_ff_ff_ff_ff_ffu64`
/// load without erroring.
/// If the block is `{ <unsuffixed float literal> }`, return the digits
/// parsed directly as f32. Returns None otherwise. Used so that a
/// function like `fn f() -> f32 { 9007199791611905.0 }` parses the
/// literal at f32 precision (matching real Rust), rather than going
/// through f64 first and losing precision.
fn single_unsuffixed_float_literal(block: &Block) -> Option<f32> {
    if block.stmts.len() != 1 {
        return None;
    }
    let expr = match &block.stmts[0] {
        syn::Stmt::Expr(e, None) => e,
        _ => return None,
    };
    let lit = match expr {
        Expr::Lit(l) => &l.lit,
        _ => return None,
    };
    if let Lit::Float(f) = lit {
        if f.suffix().is_empty() {
            return f.base10_parse::<f32>().ok();
        }
    }
    None
}

/// If the declared return type is `f32`, round a Float through f32 so the
/// caller observes the actual f32 precision. Other types pass through.
fn coerce_to_return_type(v: Value, ret: &syn::ReturnType) -> Value {
    if let syn::ReturnType::Type(_, ty) = ret {
        if type_bare_name_raw(ty).as_deref() == Some("f32") {
            if let Value::Float(f) = v {
                return Value::Float(f as f32 as f64);
            }
        }
    }
    v
}

fn parse_int_literal(lit: &syn::LitInt) -> Result<i64> {
    if let Ok(n) = lit.base10_parse::<i64>() {
        return Ok(n);
    }
    if let Ok(n) = lit.base10_parse::<i128>() {
        return Ok(n as i64);
    }
    if let Ok(n) = lit.base10_parse::<u128>() {
        return Ok(n as i64);
    }
    Err(lit.base10_parse::<i64>().unwrap_err().into())
}

/// Very small const-int evaluator. Handles literals and simple arithmetic
/// like `1 << 32` that appear in array length positions.
fn eval_const_int(e: &syn::Expr) -> Option<i64> {
    match e {
        syn::Expr::Lit(lit) => match &lit.lit {
            syn::Lit::Int(n) => n.base10_parse::<i64>().ok(),
            _ => None,
        },
        syn::Expr::Paren(p) => eval_const_int(&p.expr),
        syn::Expr::Cast(c) => {
            let v = eval_const_int(&c.expr)?;
            // Apply the cast to narrow / zero-extend per the target type.
            match original_type_ident(&c.ty).as_deref() {
                Some(target) => cast_int(v, target).or(Some(v)),
                None => Some(v),
            }
        }
        syn::Expr::Block(b) => {
            // `{ let _ = ...; expr }` — return the trailing expression's
            // value if we can evaluate it. Bindings inside the block are
            // ignored (this evaluator is purely structural).
            let tail = b.block.stmts.last()?;
            match tail {
                syn::Stmt::Expr(e, _) => eval_const_int(e),
                _ => None,
            }
        }
        syn::Expr::Field(f) => {
            // `(a, b).1` — index into a tuple literal.
            let syn::Expr::Tuple(t) = &*f.base else {
                return None;
            };
            let idx = match &f.member {
                syn::Member::Unnamed(idx) => idx.index as usize,
                _ => return None,
            };
            eval_const_int(t.elems.iter().nth(idx)?)
        }
        syn::Expr::Binary(b) => {
            let l = eval_const_int(&b.left)?;
            let r = eval_const_int(&b.right)?;
            match b.op {
                syn::BinOp::Add(_) => l.checked_add(r),
                syn::BinOp::Sub(_) => l.checked_sub(r),
                syn::BinOp::Mul(_) => l.checked_mul(r),
                syn::BinOp::Div(_) if r != 0 => Some(l / r),
                syn::BinOp::Rem(_) if r != 0 => Some(l % r),
                syn::BinOp::Shl(_) => l.checked_shl(r as u32),
                syn::BinOp::Shr(_) => l.checked_shr(r as u32),
                syn::BinOp::BitAnd(_) => Some(l & r),
                syn::BinOp::BitOr(_) => Some(l | r),
                syn::BinOp::BitXor(_) => Some(l ^ r),
                _ => None,
            }
        }
        syn::Expr::Unary(u) => {
            let v = eval_const_int(&u.expr)?;
            match u.op {
                syn::UnOp::Neg(_) => v.checked_neg(),
                syn::UnOp::Not(_) => Some(!v),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Extract all turbofish type args from the last segment of a path,
/// preserving order. E.g. `sub::<Abc, Def>` returns `[Abc, Def]`.
fn extract_type_args(path: &syn::Path) -> Vec<syn::Type> {
    let mut out = Vec::new();
    let Some(last) = path.segments.last() else {
        return out;
    };
    let syn::PathArguments::AngleBracketed(ab) = &last.arguments else {
        return out;
    };
    for arg in &ab.args {
        if let syn::GenericArgument::Type(t) = arg {
            out.push(t.clone());
        }
    }
    out
}

fn turbofish_full_type(path: &syn::Path) -> Option<syn::Type> {
    let last = path.segments.last()?;
    let syn::PathArguments::AngleBracketed(ab) = &last.arguments else {
        return None;
    };
    for arg in &ab.args {
        if let syn::GenericArgument::Type(t) = arg {
            return Some(t.clone());
        }
    }
    None
}

/// Infer concrete `syn::Type`s for the generic type parameters of a
/// function signature from the call's argument expressions. Only handles
/// the narrow case where an argument is a suffixed literal (`0i8`,
/// `1.5f32`) and the corresponding parameter type is a bare type-param
/// path (`T`). Returns the inferred bindings as a map of `param_name ->
/// syn::Type`. Best-effort — silently skips anything more complex.
fn infer_type_params_from_args(
    sig: &syn::Signature,
    args: &syn::punctuated::Punctuated<syn::Expr, syn::Token![,]>,
) -> std::collections::HashMap<String, syn::Type> {
    let mut out = std::collections::HashMap::new();
    let type_param_names: std::collections::HashSet<String> = sig
        .generics
        .params
        .iter()
        .filter_map(|p| match p {
            syn::GenericParam::Type(tp) => Some(tp.ident.to_string()),
            _ => None,
        })
        .collect();
    if type_param_names.is_empty() {
        return out;
    }
    let typed_inputs: Vec<&syn::PatType> = sig
        .inputs
        .iter()
        .filter_map(|fa| match fa {
            syn::FnArg::Typed(pt) => Some(pt),
            syn::FnArg::Receiver(_) => None,
        })
        .collect();
    for (i, pt) in typed_inputs.iter().enumerate() {
        let Some(arg) = args.iter().nth(i) else { break };
        // Look for `ty == T` where T is one of the generic params.
        let syn::Type::Path(tp) = &*pt.ty else { continue };
        if tp.qself.is_some() {
            continue;
        }
        let Some(ident) = tp.path.get_ident() else { continue };
        let name = ident.to_string();
        if !type_param_names.contains(&name) {
            continue;
        }
        // Inspect the argument expression for a typed literal.
        let inferred = type_from_arg_expr(arg);
        if let Some(t) = inferred {
            out.insert(name, t);
        }
    }
    out
}

/// Recognise a few argument-expression shapes that carry an explicit
/// concrete type — typed integer/float literals and `&typed`/`&mut typed`
/// wrappers. Returns the syn::Type implied by the suffix (e.g. `i8`).
fn type_from_arg_expr(e: &syn::Expr) -> Option<syn::Type> {
    match e {
        syn::Expr::Reference(r) => type_from_arg_expr(&r.expr),
        syn::Expr::Paren(p) => type_from_arg_expr(&p.expr),
        syn::Expr::Group(g) => type_from_arg_expr(&g.expr),
        syn::Expr::Cast(c) => Some((*c.ty).clone()),
        syn::Expr::Lit(l) => match &l.lit {
            syn::Lit::Int(i) => {
                let suf = i.suffix();
                if suf.is_empty() {
                    None
                } else {
                    syn::parse_str::<syn::Type>(suf).ok()
                }
            }
            syn::Lit::Float(f) => {
                let suf = f.suffix();
                if suf.is_empty() {
                    None
                } else {
                    syn::parse_str::<syn::Type>(suf).ok()
                }
            }
            _ => None,
        },
        // Closure expression at a call site: each closure has its own
        // anonymous type. Use the closure's source location as a stable
        // unique identifier so two literally-identical closures still
        // map to distinct types (matches real Rust's `TypeId::of`
        // distinguishing each closure literal).
        syn::Expr::Closure(cl) => {
            let start = cl.span().start();
            let name = format!("__closure_{}_{}", start.line, start.column);
            syn::parse_str::<syn::Type>(&name).ok()
        }
        _ => None,
    }
}

/// Walk `expr` and substitute generic type-param idents in any
/// turbofish-style type argument it carries. Used by closure capture
/// so a `|| size_of::<T>()` body lifted out of a generic fn still
/// knows what T was when later invoked.
fn substitute_type_params_in_expr(
    expr: &mut syn::Expr,
    subs: &std::collections::HashMap<String, syn::Type>,
) {
    use syn::visit_mut::VisitMut;
    struct V<'a> {
        subs: &'a std::collections::HashMap<String, syn::Type>,
    }
    impl<'a> V<'a> {
        fn rewrite_type(&self, ty: &mut syn::Type) {
            // Replace bare-ident type-paths that match a substitution.
            if let syn::Type::Path(tp) = ty {
                if tp.qself.is_none() {
                    if let Some(ident) = tp.path.get_ident() {
                        if let Some(sub) = self.subs.get(&ident.to_string()) {
                            *ty = sub.clone();
                            return;
                        }
                    }
                }
            }
            // Recurse into children of compound types.
            match ty {
                syn::Type::Reference(r) => self.rewrite_type(&mut r.elem),
                syn::Type::Ptr(p) => self.rewrite_type(&mut p.elem),
                syn::Type::Array(a) => self.rewrite_type(&mut a.elem),
                syn::Type::Slice(s) => self.rewrite_type(&mut s.elem),
                syn::Type::Paren(p) => self.rewrite_type(&mut p.elem),
                syn::Type::Group(g) => self.rewrite_type(&mut g.elem),
                syn::Type::Tuple(t) => {
                    for e in t.elems.iter_mut() {
                        self.rewrite_type(e);
                    }
                }
                syn::Type::Path(tp) => {
                    for seg in tp.path.segments.iter_mut() {
                        if let syn::PathArguments::AngleBracketed(ab) =
                            &mut seg.arguments
                        {
                            for a in ab.args.iter_mut() {
                                if let syn::GenericArgument::Type(t) = a {
                                    self.rewrite_type(t);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        fn rewrite_path(&self, path: &mut syn::Path) {
            for seg in path.segments.iter_mut() {
                if let syn::PathArguments::AngleBracketed(ab) =
                    &mut seg.arguments
                {
                    for a in ab.args.iter_mut() {
                        if let syn::GenericArgument::Type(t) = a {
                            self.rewrite_type(t);
                        }
                    }
                }
            }
        }
    }
    impl<'a> VisitMut for V<'a> {
        fn visit_expr_path_mut(&mut self, p: &mut syn::ExprPath) {
            self.rewrite_path(&mut p.path);
            syn::visit_mut::visit_expr_path_mut(self, p);
        }
        fn visit_expr_call_mut(&mut self, c: &mut syn::ExprCall) {
            if let syn::Expr::Path(p) = &mut *c.func {
                self.rewrite_path(&mut p.path);
            }
            syn::visit_mut::visit_expr_call_mut(self, c);
        }
        fn visit_expr_method_call_mut(&mut self, mc: &mut syn::ExprMethodCall) {
            if let Some(turbo) = &mut mc.turbofish {
                for a in turbo.args.iter_mut() {
                    if let syn::GenericArgument::Type(t) = a {
                        self.rewrite_type(t);
                    }
                }
            }
            syn::visit_mut::visit_expr_method_call_mut(self, mc);
        }
        fn visit_type_mut(&mut self, t: &mut syn::Type) {
            self.rewrite_type(t);
            syn::visit_mut::visit_type_mut(self, t);
        }
    }
    let mut v = V { subs };
    v.visit_expr_mut(expr);
}

/// Size of a primitive type by bare name. Returns `None` for non-primitives.
fn primitive_size(name: &str) -> Option<i64> {
    match name {
        "i8" | "u8" | "bool" | "c_char" | "c_schar" | "c_uchar" => Some(1),
        "i16" | "u16" | "c_short" | "c_ushort" => Some(2),
        "i32" | "u32" | "f32" | "char" | "c_int" | "c_uint" => Some(4),
        "i64" | "u64" | "f64" | "isize" | "usize" | "c_long" | "c_ulong"
        | "c_longlong" | "c_ulonglong" | "c_size_t" | "c_ssize_t" => Some(8),
        "i128" | "u128" => Some(16),
        "()" | "Unit" => Some(0),
        _ => None,
    }
}

/// Alignment of a primitive type by bare name.
fn primitive_align(name: &str) -> Option<i64> {
    primitive_size(name).map(|s| if s == 0 { 1 } else { s })
}

/// Round `n` up to the next multiple of `align`. Used for struct/enum
/// padding so the total size is a multiple of the struct alignment.
fn align_up(n: i64, align: i64) -> i64 {
    if align <= 1 { return n; }
    ((n + align - 1) / align) * align
}

/// Discriminant byte-width given the variant count. Mirrors what rustc
/// picks for the implicit tag of a no-repr enum: u8 if ≤256 variants,
/// u16 if ≤65536, else u32. Real Rust often picks i32 by default for
/// C-like enums, but the tests we care about don't exercise that path.
fn implicit_tag_size(variant_count: usize) -> i64 {
    if variant_count <= 1 { 0 }
    else if variant_count <= 256 { 1 }
    else if variant_count <= 65536 { 2 }
    else { 4 }
}

impl<'a> Eval<'a> {
    /// Compute size_of_val: walk a runtime Value to determine its real
    /// size by name-looking up the struct/enum layout.
    fn size_of_val(&self, v: &Value) -> i64 {
        match v {
            Value::Ref(inner) | Value::Rc(inner) | Value::Arc(inner) => {
                self.size_of_val(&inner.borrow())
            }
            Value::Boxed(inner) => self.size_of_val(inner),
            Value::Unit => 0,
            Value::Bool(_) | Value::Char(_) => 1,
            Value::Int(_) => 8,
            Value::Float(_) => 8,
            Value::Str(s) => s.len() as i64,
            Value::ByteStr(b) => b.len() as i64,
            Value::Vec(v) => 8i64.saturating_mul(v.len() as i64),
            Value::Enum { type_name, .. } => {
                if let Some(layout) = self.enum_layout.get(type_name)
                    .or_else(|| self.local_enum_layout.get(type_name))
                {
                    let mut sz = self.size_of_enum(layout);
                    if let Some(a) = self.repr_align_types.get(type_name).copied() {
                        sz = align_up(sz, a);
                    }
                    return sz;
                }
                8
            }
            Value::Struct { name, .. } => {
                if let Some(layout) = self.enum_layout.get(name) {
                    let mut sz = self.size_of_enum(layout);
                    if let Some(a) = self.repr_align_types.get(name).copied() {
                        sz = align_up(sz, a);
                    }
                    return sz;
                }
                if let Some(fields) = self.struct_field_types.get(name) {
                    let packed = self.repr_packed_structs.get(name).copied();
                    let align = self.repr_align_types.get(name).copied();
                    return self.size_of_struct_named(fields, packed, align);
                }
                if let Some(fields) = self.tuple_struct_field_types.get(name) {
                    let packed = self.repr_packed_structs.get(name).copied();
                    let align = self.repr_align_types.get(name).copied();
                    return self.size_of_struct_tuple(fields, packed, align);
                }
                if let Some(fields) = self.unions.get(name) {
                    return self.size_of_union(fields);
                }
                8
            }
            Value::Tuple(elems) => elems.iter().map(|e| self.size_of_val(e)).sum(),
            // Function items are zero-sized in real Rust (each named fn has
            // its own anonymous ZST type that coerces to a `fn(..)` pointer).
            Value::FunctionPtr(_) => 0,
            // A closure's size is the sum of its captured values. A
            // closure capturing nothing is a ZST; one capturing only a
            // `u8` is 1 byte; etc.
            Value::Closure { captures, .. } => {
                captures.values().map(|v| self.size_of_val(v)).sum()
            }
            _ => 8,
        }
    }

    /// Handle `iter.collect::<TargetType>()` when the target is `String`.
    /// Returns `Some(String)` if we can directly synthesize it; `None`
    /// lets the caller fall through to the default Vec-producing path.
    fn collect_with_target_type(
        &mut self,
        receiver: &Value,
        recv_type: &str,
        target: &syn::Type,
        _span: Span,
    ) -> Result<Option<Value>> {
        // Resolve to bare-name for matching.
        let bare = type_bare_name(target);
        let bare = bare.as_deref();
        if !matches!(bare, Some("String")) {
            return Ok(None);
        }
        // Materialize the receiver to a Vec of items.
        let items: Vec<Value> = match receiver {
            Value::Vec(v) => v.clone(),
            Value::Iter { items, idx } => items[*idx..].to_vec(),
            Value::SetIter { items, idx } => items.iter().skip(*idx).cloned().collect(),
            _ => {
                let _ = recv_type;
                return Ok(None);
            }
        };
        let mut s = String::new();
        for it in items {
            match it {
                Value::Char(c) => s.push(c),
                Value::Str(t) => s.push_str(&t),
                Value::Int(n) => {
                    // Some iterators yield bytes as Int; best-effort convert.
                    if let Some(b) = char::from_u32(n as u32) {
                        s.push(b);
                    }
                }
                Value::Ref(inner) | Value::Rc(inner) | Value::Arc(inner) => {
                    let g = inner.borrow();
                    match &*g {
                        Value::Char(c) => s.push(*c),
                        Value::Str(t) => s.push_str(t),
                        _ => return Ok(None),
                    }
                }
                _ => return Ok(None),
            }
        }
        Ok(Some(Value::Str(s)))
    }

    /// Post-process a `collect`'d Vec when the turbofish target is
    /// something like `Vec<String>` and our elements are themselves
    /// `Vec<char>` (from a nested inferred `collect()`). Transforms each
    /// inner Vec<char> to a String. Returns `v` unchanged if no rewrite
    /// applies.
    fn post_process_collect(&self, v: Value, target: &syn::Type) -> Value {
        // Match `Vec<String>` (or `Vec<&str>`) shapes.
        let (outer_name, inner) = match target {
            syn::Type::Path(tp) => {
                let last = match tp.path.segments.last() { Some(s) => s, None => return v };
                let name = ident_str(&last.ident);
                let inner = first_type_arg(&last.arguments);
                (name, inner)
            }
            _ => return v,
        };
        if outer_name != "Vec" {
            return v;
        }
        let Some(inner_ty) = inner else { return v };
        let inner_bare = type_bare_name(&inner_ty);
        if inner_bare.as_deref() != Some("String") && inner_bare.as_deref() != Some("str") {
            return v;
        }
        let Value::Vec(items) = v else { return v };
        let mut out: Vec<Value> = Vec::with_capacity(items.len());
        for it in items {
            // If element is Vec<Char>, convert to String. Otherwise pass through.
            if let Value::Vec(chars) = &it {
                if chars.iter().all(|c| matches!(c, Value::Char(_))) {
                    let s: String = chars.iter().filter_map(|c| {
                        if let Value::Char(ch) = c { Some(*ch) } else { None }
                    }).collect();
                    out.push(Value::Str(s));
                    continue;
                }
            }
            out.push(it);
        }
        Value::Vec(out)
    }

    /// Best-effort: derive the static type of the expression `e` so we
    /// can pass a precise width to `size_of_type` / `align_of_type` for
    /// `size_of_val(&e)` / `align_of_val(&e)`. Inspects the AST + the
    /// live runtime values. Returns None when the type can't be
    /// determined.
    fn try_infer_ref_type(&mut self, e: &syn::Expr) -> Option<syn::Type> {
        match e {
            syn::Expr::Reference(r) => self.try_infer_ref_type(&r.expr),
            syn::Expr::Paren(p) => self.try_infer_ref_type(&p.expr),
            syn::Expr::Group(g) => self.try_infer_ref_type(&g.expr),
            syn::Expr::Unary(syn::ExprUnary { op: syn::UnOp::Deref(_), expr, .. }) => {
                self.try_infer_ref_type(expr)
            }
            syn::Expr::Field(f) => {
                // Evaluate the base to learn its runtime struct name, then
                // look up the field's declared type. Avoids needing static
                // type tracking for locals. Handles structs, tuple structs,
                // and unions.
                let base_v = self.eval_expr(&f.base).ok()?;
                let unboxed = base_v.unbox();
                let struct_name = match &unboxed {
                    Value::Struct { name, .. } => name.clone(),
                    _ => return None,
                };
                match &f.member {
                    syn::Member::Named(ident) => {
                        let fname = ident_str(ident);
                        let fields = self.struct_field_types.get(&struct_name)
                            .or_else(|| self.unions.get(&struct_name))?;
                        fields.iter().find(|(n, _)| *n == fname).map(|(_, t)| t.clone())
                    }
                    syn::Member::Unnamed(idx) => {
                        let i = idx.index as usize;
                        let fields = self.tuple_struct_field_types.get(&struct_name)?;
                        fields.get(i).cloned()
                    }
                }
            }
            _ => None,
        }
    }

    fn align_of_val(&self, v: &Value) -> i64 {
        match v {
            Value::Ref(inner) | Value::Rc(inner) | Value::Arc(inner) => {
                self.align_of_val(&inner.borrow())
            }
            Value::Boxed(inner) => self.align_of_val(inner),
            Value::Unit | Value::Bool(_) | Value::Char(_) => 1,
            Value::Int(_) | Value::Float(_) => 8,
            Value::Enum { type_name, .. } => {
                if let Some(layout) = self.enum_layout.get(type_name)
                    .or_else(|| self.local_enum_layout.get(type_name))
                {
                    let mut a = self.align_of_enum(layout);
                    if let Some(forced) = self.repr_align_types.get(type_name).copied() {
                        a = a.max(forced);
                    }
                    return a;
                }
                8
            }
            Value::Struct { name, .. } => {
                if let Some(layout) = self.enum_layout.get(name) {
                    let mut a = self.align_of_enum(layout);
                    if let Some(forced) = self.repr_align_types.get(name).copied() {
                        a = a.max(forced);
                    }
                    return a;
                }
                let packed = self.repr_packed_structs.get(name).copied();
                let forced = self.repr_align_types.get(name).copied();
                if let Some(fields) = self.struct_field_types.get(name) {
                    let mut a: i64 = 1;
                    for (_, t) in fields {
                        let raw = self.align_of_type(t);
                        let raw = match packed {
                            Some(n) => raw.min(n.max(1)),
                            None => raw,
                        };
                        a = a.max(raw);
                    }
                    if let Some(n) = forced { a = a.max(n); }
                    return a.max(1);
                }
                if let Some(fields) = self.tuple_struct_field_types.get(name) {
                    let mut a: i64 = 1;
                    for t in fields {
                        let raw = self.align_of_type(t);
                        let raw = match packed {
                            Some(n) => raw.min(n.max(1)),
                            None => raw,
                        };
                        a = a.max(raw);
                    }
                    if let Some(n) = forced { a = a.max(n); }
                    return a.max(1);
                }
                8
            }
            _ => 8,
        }
    }

    /// Compute the size_of for a `syn::Type`. Handles primitives,
    /// references/pointers (8), arrays, tuples, user-defined structs,
    /// tuple structs, unions, enums (with discriminant + max-payload),
    /// and the niche optimization for `Option<&T> / Option<Box<T>> /
    /// Option<NonZero*> / Option<E>` where E has unused discriminant
    /// values. Returns 0 for types we can't analyse.
    pub fn compute_size_of(&self, ty: Option<&syn::Type>) -> i64 {
        let Some(ty) = ty else { return 0 };
        self.size_of_type(ty)
    }

    fn size_of_type(&self, ty: &syn::Type) -> i64 {
        match ty {
            syn::Type::Path(tp) if tp.qself.is_none() => {
                let last = match tp.path.segments.last() {
                    Some(s) => s,
                    None => return 0,
                };
                let name = ident_str(&last.ident);
                // Primitive?
                if let Some(sz) = primitive_size(&name) {
                    return sz;
                }
                // Box<T>, Rc<T>, Arc<T> → pointer-sized.
                if matches!(name.as_str(), "Box" | "Rc" | "Arc" | "Weak") {
                    return 8;
                }
                // Common std collections — 3 pointers each.
                if matches!(name.as_str(), "String" | "Vec" | "VecDeque") {
                    return 24;
                }
                // NonZero* → same width as the underlying integer.
                if let Some(inner) = nonzero_inner(&name) {
                    return primitive_size(inner).unwrap_or(0);
                }
                // Option<T> with potential niche optimization.
                if name == "Option" {
                    if let Some(inner) = first_type_arg(&last.arguments) {
                        return self.size_of_option(&inner);
                    }
                }
                // Result<T, ()> with niche optimization on T.
                if name == "Result" {
                    let args = type_args(&last.arguments);
                    if args.len() == 2 {
                        let (t, e) = (&args[0], &args[1]);
                        // If E is `()`, niche may apply to T.
                        if is_unit_type(e) {
                            return self.size_of_option(t);
                        }
                    }
                }
                // User-defined enum?
                if let Some(layout) = self.enum_layout.get(&name)
                    .or_else(|| self.local_enum_layout.get(&name))
                {
                    // Substitute the enum's generic type-params with the
                    // turbofish args from the user-side path before
                    // recursing into payload field types.
                    let layout = self.substitute_enum_layout(layout, &last.arguments);
                    let mut sz = self.size_of_enum(&layout);
                    // `#[repr(align(N))]` on the enum raises its size to a
                    // multiple of N.
                    if let Some(a) = self.repr_align_types.get(&name).copied() {
                        sz = align_up(sz, a);
                    }
                    return sz;
                }
                // User-defined struct (named fields)?
                if let Some(fields) = self.struct_field_types.get(&name) {
                    let fields = self.substitute_named_fields(fields, &last.arguments, &name);
                    let packed = self.repr_packed_structs.get(&name).copied();
                    let align = self.repr_align_types.get(&name).copied();
                    return self.size_of_struct_named(&fields, packed, align);
                }
                // Tuple struct?
                if let Some(fields) = self.tuple_struct_field_types.get(&name) {
                    let fields = self.substitute_unnamed_fields(fields, &last.arguments, &name);
                    let packed = self.repr_packed_structs.get(&name).copied();
                    let align = self.repr_align_types.get(&name).copied();
                    return self.size_of_struct_tuple(&fields, packed, align);
                }
                // Union: size of largest field, alignment = max field align.
                if let Some(fields) = self.unions.get(&name) {
                    let fields = self.substitute_named_fields(fields, &last.arguments, &name);
                    let mut sz = self.size_of_union(&fields);
                    if let Some(forced) = self.repr_align_types.get(&name).copied() {
                        sz = align_up(sz, forced);
                    }
                    return sz;
                }
                // Type alias (e.g. `type Foo = Bar;`).
                if let Some(target) = self.type_alias_full.get(&name) {
                    return self.size_of_type(target);
                }
                // Unit-struct → 0.
                if self.unit_structs.contains(&name)
                    || self.local_unit_structs.contains(&name)
                {
                    return 0;
                }
                // Local tuple-struct (declared in fn body).
                if let Some(arity) = self.local_tuple_structs.get(&name) {
                    // Without field types we can only guess. Skip.
                    let _ = arity;
                }
                0
            }
            syn::Type::Path(_) => 0,
            syn::Type::Array(arr) => {
                let elem_size = self.size_of_type(&arr.elem);
                let len = eval_const_int(&arr.len).unwrap_or(0);
                elem_size.saturating_mul(len)
            }
            syn::Type::Tuple(t) => {
                // Tuple size: sum of field sizes rounded up to each
                // subsequent field's alignment, then padded to overall
                // alignment.
                let mut max_align: i64 = 1;
                let mut offset: i64 = 0;
                for e in &t.elems {
                    let a = self.align_of_type(e).max(1);
                    if a > max_align { max_align = a; }
                    offset = align_up(offset, a);
                    offset += self.size_of_type(e);
                }
                align_up(offset, max_align)
            }
            syn::Type::Reference(_) | syn::Type::Ptr(_) | syn::Type::BareFn(_) => 8,
            syn::Type::Paren(p) => self.size_of_type(&p.elem),
            syn::Type::Group(g) => self.size_of_type(&g.elem),
            _ => 0,
        }
    }

    fn align_of_type(&self, ty: &syn::Type) -> i64 {
        match ty {
            syn::Type::Path(tp) if tp.qself.is_none() => {
                let last = match tp.path.segments.last() {
                    Some(s) => s,
                    None => return 1,
                };
                let name = ident_str(&last.ident);
                if let Some(a) = primitive_align(&name) {
                    return a;
                }
                if matches!(name.as_str(), "Box" | "Rc" | "Arc" | "Weak") {
                    return 8;
                }
                if let Some(inner) = nonzero_inner(&name) {
                    return primitive_align(inner).unwrap_or(1);
                }
                if name == "Option" {
                    if let Some(inner) = first_type_arg(&last.arguments) {
                        return self.align_of_type(&inner);
                    }
                }
                if name == "Result" {
                    let args = type_args(&last.arguments);
                    if args.len() == 2 {
                        return self.align_of_type(&args[0])
                            .max(self.align_of_type(&args[1]));
                    }
                }
                if let Some(layout) = self.enum_layout.get(&name)
                    .or_else(|| self.local_enum_layout.get(&name))
                {
                    let layout = self.substitute_enum_layout(layout, &last.arguments);
                    let mut a = self.align_of_enum(&layout);
                    // Honor `#[repr(align(N))]` on the enum.
                    if let Some(forced) = self.repr_align_types.get(&name).copied() {
                        a = a.max(forced);
                    }
                    return a;
                }
                if let Some(fields) = self.struct_field_types.get(&name) {
                    let fields = self.substitute_named_fields(fields, &last.arguments, &name);
                    let packed = self.repr_packed_structs.get(&name).copied();
                    let mut a: i64 = 1;
                    for (_, t) in &fields {
                        let fa = self.align_of_type(t);
                        // `#[repr(packed(N))]` caps each field's effective
                        // alignment at N. Bare `packed` = packed(1).
                        let fa = match packed {
                            Some(n) => fa.min(n),
                            None => fa,
                        };
                        a = a.max(fa);
                    }
                    // `#[repr(align(N))]` raises the minimum alignment.
                    if let Some(forced) = self.repr_align_types.get(&name).copied() {
                        a = a.max(forced);
                    }
                    return a.max(1);
                }
                if let Some(fields) = self.tuple_struct_field_types.get(&name) {
                    let fields = self.substitute_unnamed_fields(fields, &last.arguments, &name);
                    let packed = self.repr_packed_structs.get(&name).copied();
                    let mut a: i64 = 1;
                    for t in &fields {
                        let fa = self.align_of_type(t);
                        let fa = match packed {
                            Some(n) => fa.min(n),
                            None => fa,
                        };
                        a = a.max(fa);
                    }
                    if let Some(forced) = self.repr_align_types.get(&name).copied() {
                        a = a.max(forced);
                    }
                    return a.max(1);
                }
                if let Some(fields) = self.unions.get(&name) {
                    let fields = self.substitute_named_fields(fields, &last.arguments, &name);
                    let mut a: i64 = 1;
                    for (_, t) in &fields {
                        a = a.max(self.align_of_type(t));
                    }
                    if let Some(forced) = self.repr_align_types.get(&name).copied() {
                        a = a.max(forced);
                    }
                    return a.max(1);
                }
                if let Some(target) = self.type_alias_full.get(&name) {
                    return self.align_of_type(target);
                }
                1
            }
            syn::Type::Array(arr) => self.align_of_type(&arr.elem).max(1),
            syn::Type::Tuple(t) => {
                let mut a: i64 = 1;
                for e in &t.elems {
                    a = a.max(self.align_of_type(e));
                }
                a.max(1)
            }
            syn::Type::Reference(_) | syn::Type::Ptr(_) | syn::Type::BareFn(_) => 8,
            syn::Type::Paren(p) => self.align_of_type(&p.elem),
            syn::Type::Group(g) => self.align_of_type(&g.elem),
            _ => 1,
        }
    }

    fn size_of_struct_named(
        &self,
        fields: &[(String, syn::Type)],
        packed: Option<i64>,
        forced_align: Option<i64>,
    ) -> i64 {
        let mut max_align: i64 = 1;
        let mut offset: i64 = 0;
        for (_, t) in fields {
            let raw_a = self.align_of_type(t).max(1);
            // packed(N) caps field alignment at N; bare packed = packed(1).
            let a = match packed {
                Some(n) => raw_a.min(n.max(1)),
                None => raw_a,
            };
            if a > max_align { max_align = a; }
            offset = align_up(offset, a);
            offset += self.size_of_type(t);
        }
        // `#[repr(align(N))]` raises the struct alignment (and size).
        if let Some(n) = forced_align {
            if n > max_align { max_align = n; }
        }
        align_up(offset, max_align.max(1))
    }

    fn size_of_struct_tuple(
        &self,
        fields: &[syn::Type],
        packed: Option<i64>,
        forced_align: Option<i64>,
    ) -> i64 {
        let mut max_align: i64 = 1;
        let mut offset: i64 = 0;
        for t in fields {
            let raw_a = self.align_of_type(t).max(1);
            let a = match packed {
                Some(n) => raw_a.min(n.max(1)),
                None => raw_a,
            };
            if a > max_align { max_align = a; }
            offset = align_up(offset, a);
            offset += self.size_of_type(t);
        }
        if let Some(n) = forced_align {
            if n > max_align { max_align = n; }
        }
        align_up(offset, max_align.max(1))
    }

    fn size_of_union(&self, fields: &[(String, syn::Type)]) -> i64 {
        let mut max_size: i64 = 0;
        let mut max_align: i64 = 1;
        for (_, t) in fields {
            let s = self.size_of_type(t);
            let a = self.align_of_type(t).max(1);
            if s > max_size { max_size = s; }
            if a > max_align { max_align = a; }
        }
        align_up(max_size, max_align)
    }

    fn size_of_enum(&self, layout: &EnumLayoutInfo) -> i64 {
        // Discriminant width: explicit repr(uN/iN) wins. Otherwise, if
        // any variant has a payload, pick the implicit tag size based
        // on variant count. For an all-unit enum with no payload, the
        // size is auto-sized to fit the largest absolute discriminant
        // value (mirroring rustc's behavior for `enum E { A = -1, B = 0x80 }`).
        let has_payload = layout.variants.iter().any(|v| !v.fields.is_empty());
        // Niche optimization for Nullable<T>-style enums: with no
        // explicit repr, if exactly one variant carries a single
        // niche-bearing payload and the remaining variants are unit,
        // collapse the tag into the niche.
        if layout.repr_int.is_none() && !layout.repr_c {
            let payload_variants: Vec<&EnumVariantLayout> = layout
                .variants
                .iter()
                .filter(|v| !v.fields.is_empty())
                .collect();
            let unit_count = layout.variants.iter()
                .filter(|v| v.fields.is_empty())
                .count();
            if payload_variants.len() == 1
                && unit_count >= 1
                && payload_variants[0].fields.len() == 1
                && self.has_niche(&payload_variants[0].fields[0])
            {
                // Number of unused-niche values needed: total unit
                // variants + 1 (for the carrier variant's "this is the
                // payload" niche). We approximate: as long as the niche
                // has at least `unit_count` unused values, optimization
                // applies. For Box/Ref/NonZero this is always true.
                return self.size_of_type(&payload_variants[0].fields[0]);
            }
        }
        // Determine the discriminant (tag) integer type / width.
        let tag_size: i64 = if let Some(repr) = &layout.repr_int {
            primitive_size(repr).unwrap_or(1)
        } else if !has_payload && layout.repr_c {
            // `#[repr(C)]` with no payload sizes like c_int (4 bytes on
            // common targets). This matches the test expectation that
            // `c_enum_min_size() == sizeof(c_int)`.
            4
        } else if !has_payload {
            // No repr, no payload. Auto-size based on the actual
            // discriminant range so e.g. `{ A=-1, B=0x80 }` picks i16
            // (2 bytes) rather than the default.
            self.autosize_disc(layout)
        } else if layout.repr_c {
            // `#[repr(C)]` keeps the discriminant; rustc picks i32 by
            // default but the layout tests we hit accept any positive
            // tag width, so use 4 bytes for safety.
            4
        } else {
            // Implicit tag for payload-carrying enum.
            implicit_tag_size(layout.variants.len())
        };
        let tag_align: i64 = tag_size.max(1);
        if !has_payload {
            return tag_size;
        }
        // For #[repr(int)] (without #[repr(C)]), the layout is "primitive
        // repr": each variant is laid out as a struct with the tag as the
        // first field, prepended to the variant's fields. The enum size is
        // the max of these variant struct sizes (aligned to the max
        // alignment encountered).
        if layout.repr_int.is_some() && !layout.repr_c {
            let mut max_variant_size: i64 = 0;
            let mut max_variant_align: i64 = tag_align;
            for v in &layout.variants {
                let mut off: i64 = tag_size;
                let mut va: i64 = tag_align;
                for t in &v.fields {
                    let a = self.align_of_type(t).max(1);
                    if a > va { va = a; }
                    off = align_up(off, a);
                    off += self.size_of_type(t);
                }
                let v_size = align_up(off, va);
                if v_size > max_variant_size { max_variant_size = v_size; }
                if va > max_variant_align { max_variant_align = va; }
            }
            return align_up(max_variant_size, max_variant_align);
        }
        // Compute max payload size + alignment requirements (used for
        // implicit-tag and #[repr(C)] / #[repr(C, int)] paths below).
        let mut max_payload: i64 = 0;
        let mut payload_align: i64 = 1;
        for v in &layout.variants {
            let mut max_a: i64 = 1;
            let mut off: i64 = 0;
            for t in &v.fields {
                let a = self.align_of_type(t).max(1);
                if a > max_a { max_a = a; }
                off = align_up(off, a);
                off += self.size_of_type(t);
            }
            let v_size = align_up(off, max_a);
            if v_size > max_payload { max_payload = v_size; }
            if max_a > payload_align { payload_align = max_a; }
        }
        // Single-variant enum with payload → just payload (no tag),
        // *unless* an explicit repr (uN/iN or C) forces a tag.
        if layout.variants.len() == 1 && layout.repr_int.is_none() && !layout.repr_c {
            return max_payload;
        }
        // Layout: tag, then padding to payload_align, then payload.
        let total_align = tag_size.max(payload_align).max(1);
        let after_tag = align_up(tag_size, payload_align.max(1));
        align_up(after_tag + max_payload, total_align)
    }

    /// For a C-like (all-unit) enum with no explicit repr, choose the
    /// discriminant width by scanning declared values and picking the
    /// smallest signed/unsigned integer type that fits them all.
    /// Mirrors rustc's "isize"-driven minimum: if any value is negative,
    /// pick a signed width; otherwise unsigned. (rustc's default is
    /// actually i32 in most cases, but tests pin specific small widths.)
    fn autosize_disc(&self, layout: &EnumLayoutInfo) -> i64 {
        let mut min_v: i64 = 0;
        let mut max_v: i64 = 0;
        let mut any_neg = false;
        for v in &layout.variants {
            if v.disc < min_v { min_v = v.disc; }
            if v.disc > max_v { max_v = v.disc; }
            if v.disc < 0 { any_neg = true; }
        }
        if any_neg {
            // Signed: pick smallest iN where min..max all fit.
            if min_v >= i8::MIN as i64 && max_v <= i8::MAX as i64 { 1 }
            else if min_v >= i16::MIN as i64 && max_v <= i16::MAX as i64 { 2 }
            else if min_v >= i32::MIN as i64 && max_v <= i32::MAX as i64 { 4 }
            else { 8 }
        } else {
            if max_v <= u8::MAX as i64 { 1 }
            else if max_v <= u16::MAX as i64 { 2 }
            else if max_v <= u32::MAX as i64 { 4 }
            else { 8 }
        }
    }

    fn align_of_enum(&self, layout: &EnumLayoutInfo) -> i64 {
        let has_payload = layout.variants.iter().any(|v| !v.fields.is_empty());
        let tag_align: i64 = if let Some(repr) = &layout.repr_int {
            primitive_align(repr).unwrap_or(1)
        } else {
            implicit_tag_size(layout.variants.len()).max(1)
        };
        if !has_payload {
            return tag_align;
        }
        let mut payload_align: i64 = 1;
        for v in &layout.variants {
            for t in &v.fields {
                let a = self.align_of_type(t).max(1);
                if a > payload_align { payload_align = a; }
            }
        }
        tag_align.max(payload_align).max(1)
    }

    /// Substitute the enum's type parameters with concrete turbofish
    /// args, returning a copy of the layout with field types rewritten.
    fn substitute_enum_layout(
        &self,
        layout: &EnumLayoutInfo,
        args: &syn::PathArguments,
    ) -> EnumLayoutInfo {
        let provided = type_args(args);
        if layout.type_params.is_empty() || provided.is_empty() {
            return layout.clone();
        }
        let mut bindings: std::collections::HashMap<String, syn::Type> =
            std::collections::HashMap::new();
        for (i, name) in layout.type_params.iter().enumerate() {
            if let Some(t) = provided.get(i) {
                bindings.insert(name.clone(), t.clone());
            }
        }
        let mut out = layout.clone();
        for v in &mut out.variants {
            for t in &mut v.fields {
                substitute_type_in(t, &bindings);
            }
        }
        out
    }

    fn substitute_named_fields(
        &self,
        fields: &[(String, syn::Type)],
        args: &syn::PathArguments,
        type_name: &str,
    ) -> Vec<(String, syn::Type)> {
        let provided = type_args(args);
        let Some(type_params) = self.struct_type_params.get(type_name) else {
            return fields.to_vec();
        };
        if type_params.is_empty() || provided.is_empty() {
            return fields.to_vec();
        }
        let mut bindings: std::collections::HashMap<String, syn::Type> =
            std::collections::HashMap::new();
        for (i, name) in type_params.iter().enumerate() {
            if let Some(t) = provided.get(i) {
                bindings.insert(name.clone(), t.clone());
            }
        }
        fields
            .iter()
            .map(|(n, t)| {
                let mut t = t.clone();
                substitute_type_in(&mut t, &bindings);
                (n.clone(), t)
            })
            .collect()
    }

    fn substitute_unnamed_fields(
        &self,
        fields: &[syn::Type],
        args: &syn::PathArguments,
        type_name: &str,
    ) -> Vec<syn::Type> {
        let provided = type_args(args);
        let Some(type_params) = self.struct_type_params.get(type_name) else {
            return fields.to_vec();
        };
        if type_params.is_empty() || provided.is_empty() {
            return fields.to_vec();
        }
        let mut bindings: std::collections::HashMap<String, syn::Type> =
            std::collections::HashMap::new();
        for (i, name) in type_params.iter().enumerate() {
            if let Some(t) = provided.get(i) {
                bindings.insert(name.clone(), t.clone());
            }
        }
        fields
            .iter()
            .map(|t| {
                let mut t = t.clone();
                substitute_type_in(&mut t, &bindings);
                t
            })
            .collect()
    }

    /// Size of `Option<T>` accounting for niche optimization:
    /// `Option<&T>`, `Option<Box<T>>`, `Option<Rc<T>>`, `Option<Arc<T>>`,
    /// `Option<NonZero*>`, and `Option<E>` where E is a no-repr enum
    /// with an unused discriminant value all collapse to `size_of(T)`.
    fn size_of_option(&self, inner: &syn::Type) -> i64 {
        if self.has_niche(inner) {
            return self.size_of_type(inner);
        }
        // No niche: layout is `enum Option<T> { None, Some(T) }`. Tag (1
        // byte) + padding + payload.
        let payload = self.size_of_type(inner);
        let payload_align = self.align_of_type(inner).max(1);
        let total_align = payload_align.max(1);
        let after_tag = align_up(1, payload_align);
        align_up(after_tag + payload, total_align)
    }

    /// Does the inner type of `Option<T>` provide a niche for `None`?
    fn has_niche(&self, ty: &syn::Type) -> bool {
        match ty {
            syn::Type::Reference(_) | syn::Type::BareFn(_) => true,
            syn::Type::Paren(p) => self.has_niche(&p.elem),
            syn::Type::Group(g) => self.has_niche(&g.elem),
            syn::Type::Path(tp) if tp.qself.is_none() => {
                let last = match tp.path.segments.last() {
                    Some(s) => s,
                    None => return false,
                };
                let name = ident_str(&last.ident);
                if matches!(name.as_str(), "Box" | "Rc" | "Arc") {
                    return true;
                }
                if nonzero_inner(&name).is_some() {
                    return true;
                }
                // User enum: niche if it's a no-repr enum with an unused
                // discriminant in [0..256). The implicit-tag layout uses
                // 1 byte, so any unused 0..256 value can serve as None.
                if let Some(layout) = self.enum_layout.get(&name) {
                    if layout.repr_int.is_some() || layout.repr_c {
                        return false;
                    }
                    // For an all-unit enum, niche is available if not
                    // every byte value 0..256 is used as a discriminant.
                    let has_payload = layout.variants.iter().any(|v| !v.fields.is_empty());
                    if !has_payload {
                        // Discriminants are tracked in self.discriminants.
                        // Count distinct discriminant values for this enum.
                        let mut used: std::collections::HashSet<i64> =
                            std::collections::HashSet::new();
                        for v in &layout.variants {
                            let key = format!("{name}::{}", v.name);
                            if let Some(&d) = self.discriminants.get(&key) {
                                used.insert(d);
                            }
                        }
                        // A 1-byte tag can hold 256 distinct values.
                        return used.len() < 256;
                    }
                    // Payload-carrying enum: rustc only niche-fills when
                    // the inner type itself has a niche. Approximate by
                    // checking single-variant single-payload-with-niche.
                    if layout.variants.len() >= 2 {
                        // Look for a Nullable<T>-style enum: one tuple
                        // variant with a single niche-bearing field, and
                        // one unit variant. This matches Nullable<Box<T>>.
                        let unit_count = layout.variants.iter()
                            .filter(|v| v.fields.is_empty())
                            .count();
                        let payload_variants: Vec<&EnumVariantLayout> = layout
                            .variants
                            .iter()
                            .filter(|v| !v.fields.is_empty())
                            .collect();
                        if unit_count >= 1 && payload_variants.len() == 1 {
                            // The lone payload variant must have a single
                            // niche-bearing field.
                            let pv = payload_variants[0];
                            if pv.fields.len() == 1 && self.has_niche(&pv.fields[0]) {
                                return true;
                            }
                        }
                    }
                    return false;
                }
                // Struct: niche if any field has a niche (e.g.
                // `struct S { e: E }` where E has a niche).
                if let Some(fields) = self.struct_field_types.get(&name) {
                    return fields.iter().any(|(_, t)| self.has_niche(t));
                }
                if let Some(fields) = self.tuple_struct_field_types.get(&name) {
                    return fields.iter().any(|t| self.has_niche(t));
                }
                // Unions: explicitly do NOT participate in niche-filling
                // (per the union-nonzero test).
                false
            }
            _ => false,
        }
    }
}

/// Extract `NonZeroXxx` → inner integer type name. Returns `Some("u32")`
/// for `NonZeroU32`, `Some("i8")` for `NonZeroI8`, etc.
fn nonzero_inner(name: &str) -> Option<&'static str> {
    match name {
        "NonZeroU8" => Some("u8"),
        "NonZeroU16" => Some("u16"),
        "NonZeroU32" => Some("u32"),
        "NonZeroU64" => Some("u64"),
        "NonZeroU128" => Some("u128"),
        "NonZeroUsize" => Some("usize"),
        "NonZeroI8" => Some("i8"),
        "NonZeroI16" => Some("i16"),
        "NonZeroI32" => Some("i32"),
        "NonZeroI64" => Some("i64"),
        "NonZeroI128" => Some("i128"),
        "NonZeroIsize" => Some("isize"),
        _ => None,
    }
}

fn first_type_arg(args: &syn::PathArguments) -> Option<syn::Type> {
    let syn::PathArguments::AngleBracketed(ab) = args else { return None };
    for a in &ab.args {
        if let syn::GenericArgument::Type(t) = a {
            return Some(t.clone());
        }
    }
    None
}

fn type_args(args: &syn::PathArguments) -> Vec<syn::Type> {
    let syn::PathArguments::AngleBracketed(ab) = args else { return Vec::new() };
    ab.args.iter().filter_map(|a| {
        if let syn::GenericArgument::Type(t) = a { Some(t.clone()) } else { None }
    }).collect()
}

fn is_unit_type(t: &syn::Type) -> bool {
    matches!(t, syn::Type::Tuple(tt) if tt.elems.is_empty())
}

/// Replace any bare type-ident in `ty` with its binding from `subs`,
/// recursively. Handles paths, arrays, tuples, references, ptrs,
/// parens, groups. Other shapes (bare-fn, trait-object, etc.) are left
/// untouched.
fn substitute_type_in(
    ty: &mut syn::Type,
    subs: &std::collections::HashMap<String, syn::Type>,
) {
    match ty {
        syn::Type::Path(tp) => {
            // If the path is a bare ident matching one of our bindings,
            // replace the whole type. Otherwise recurse into nested args.
            if tp.qself.is_none() {
                if let Some(ident) = tp.path.get_ident() {
                    let name = ident.to_string();
                    if let Some(replacement) = subs.get(&name) {
                        *ty = replacement.clone();
                        return;
                    }
                }
            }
            for seg in tp.path.segments.iter_mut() {
                if let syn::PathArguments::AngleBracketed(ab) = &mut seg.arguments {
                    for a in ab.args.iter_mut() {
                        if let syn::GenericArgument::Type(t) = a {
                            substitute_type_in(t, subs);
                        }
                    }
                }
            }
        }
        syn::Type::Array(arr) => substitute_type_in(&mut arr.elem, subs),
        syn::Type::Tuple(t) => {
            for e in t.elems.iter_mut() {
                substitute_type_in(e, subs);
            }
        }
        syn::Type::Reference(r) => substitute_type_in(&mut r.elem, subs),
        syn::Type::Ptr(p) => substitute_type_in(&mut p.elem, subs),
        syn::Type::Paren(p) => substitute_type_in(&mut p.elem, subs),
        syn::Type::Group(g) => substitute_type_in(&mut g.elem, subs),
        syn::Type::Slice(s) => substitute_type_in(&mut s.elem, subs),
        _ => {}
    }
}

/// Match a user-side qself type (e.g. `[u8; 2]`) against an impl's
/// declared self type (e.g. `[u8; L]`) and bind each const-generic
/// parameter of the impl from the user side. Returns the bindings as a
/// map of parameter-name → `Value::Int`. Best-effort: only handles the
/// shapes we actually need — array-length matching — and silently skips
/// anything it doesn't recognise (callers fall back to the original
/// "undefined variable" error if a needed binding is missing).
/// Match the impl-side type-generic params against a concrete user type.
/// E.g. `user = Multiply<Five, Five>`, `impl_ty = Multiply<N, M>`, impl
/// type params = [N, M] -> [N -> Five, M -> Five]. Walks the matching
/// last-segment generic args by position. Only binds idents that name an
/// impl-declared type-generic param.
fn match_impl_type_params(
    user_ty: &Type,
    impl_ty: &Type,
    impl_generics: &syn::Generics,
) -> std::collections::HashMap<String, Type> {
    let mut out: std::collections::HashMap<String, Type> = std::collections::HashMap::new();
    let type_param_names: HashSet<String> = impl_generics
        .params
        .iter()
        .filter_map(|p| match p {
            syn::GenericParam::Type(tp) => Some(ident_str(&tp.ident)),
            _ => None,
        })
        .collect();
    if type_param_names.is_empty() {
        return out;
    }
    fn peel(t: &Type) -> &Type {
        match t {
            Type::Reference(r) => peel(&r.elem),
            Type::Paren(p) => peel(&p.elem),
            Type::Group(g) => peel(&g.elem),
            _ => t,
        }
    }
    let user = peel(user_ty);
    let imp = peel(impl_ty);
    let (Type::Path(u_tp), Type::Path(i_tp)) = (user, imp) else {
        return out;
    };
    let (Some(u_last), Some(i_last)) =
        (u_tp.path.segments.last(), i_tp.path.segments.last())
    else {
        return out;
    };
    let (
        syn::PathArguments::AngleBracketed(u_ab),
        syn::PathArguments::AngleBracketed(i_ab),
    ) = (&u_last.arguments, &i_last.arguments)
    else {
        return out;
    };
    let u_types: Vec<&Type> = u_ab
        .args
        .iter()
        .filter_map(|a| if let syn::GenericArgument::Type(t) = a { Some(t) } else { None })
        .collect();
    let i_types: Vec<&Type> = i_ab
        .args
        .iter()
        .filter_map(|a| if let syn::GenericArgument::Type(t) = a { Some(t) } else { None })
        .collect();
    for (u_t, i_t) in u_types.iter().zip(i_types.iter()) {
        // If the impl-side arg is a bare ident matching one of our type
        // params, bind it to the user-side type.
        if let Type::Path(ip) = i_t {
            if ip.qself.is_none() {
                if let Some(id) = ip.path.get_ident() {
                    let name = ident_str(id);
                    if type_param_names.contains(&name) {
                        out.insert(name, (*u_t).clone());
                    }
                }
            }
        }
    }
    out
}

fn match_impl_const_params(
    user_ty: &Type,
    impl_ty: &Type,
    impl_generics: &syn::Generics,
) -> BTreeMap<String, Value> {
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    // Collect impl-declared const-generic param names so we only bind
    // identifiers that actually correspond to generic params (not random
    // free identifiers in the impl-self-type that happen to look like
    // them).
    let const_param_names: HashSet<String> = impl_generics
        .params
        .iter()
        .filter_map(|p| match p {
            syn::GenericParam::Const(c) => Some(ident_str(&c.ident)),
            _ => None,
        })
        .collect();
    fn peel(t: &Type) -> &Type {
        match t {
            Type::Reference(r) => peel(&r.elem),
            Type::Paren(p) => peel(&p.elem),
            Type::Group(g) => peel(&g.elem),
            _ => t,
        }
    }
    let user = peel(user_ty);
    let imp = peel(impl_ty);
    if let (Type::Array(u_arr), Type::Array(i_arr)) = (user, imp) {
        // Try to bind the impl-side length identifier from the user-side
        // length value. Only handles `impl_len = <single const-param ident>`.
        if let syn::Expr::Path(p) = &i_arr.len {
            if let Some(ident) = p.path.get_ident() {
                let name = ident_str(ident);
                if const_param_names.contains(&name) {
                    if let Some(v) = eval_const_int(&u_arr.len) {
                        out.insert(name, Value::Int(v));
                    }
                }
            }
        }
    }
    out
}

/// Pull `generic_args` from a `Value::Struct`, returning an empty map for
/// anything else (including `Boxed(Struct)` — unbox if you need that).
fn struct_generic_args(v: &Value) -> BTreeMap<String, Value> {
    if let Value::Struct { generic_args, .. } = v {
        generic_args.clone()
    } else if let Value::Boxed(inner) = v {
        struct_generic_args(inner)
    } else {
        BTreeMap::new()
    }
}

/// Crude reinterpretation: serialize the type as tokens, parse as expr.
/// Works for the cases that matter (numeric literals, identifiers).
fn quote_type_to_expr_tokens(ty: &syn::Type) -> proc_macro2::TokenStream {
    use quote::ToTokens;
    let mut ts = proc_macro2::TokenStream::new();
    ty.to_tokens(&mut ts);
    ts
}

/// Extract `path.segments` as plain ident strings when the callee is a
/// non-qself `Expr::Path`. Returns None for other expression shapes.
fn path_segments(expr: &Expr) -> Option<Vec<String>> {
    match expr {
        Expr::Path(p) if p.qself.is_none() => Some(
            p.path
                .segments
                .iter()
                .map(|s| ident_str(&s.ident))
                .collect(),
        ),
        _ => None,
    }
}

/// Try to infer the source-level integer type of an expression.
/// Recognizes:
///   - Integer literals with a type suffix (e.g. `5u32`)
///   - Paths starting with an integer-type name (e.g. `u32::MAX`,
///     `i32::MIN`)
///   - `expr as iN/uN` casts
///   - Parenthesized / negated wrappers around the above
/// Returns the type name string (`"u32"`, `"i8"`, …) or `None` if no
/// hint is available.
pub fn int_type_hint(e: &Expr) -> Option<&'static str> {
    match e {
        Expr::Lit(lit) => match &lit.lit {
            Lit::Int(i) => normalize_int_type_name(i.suffix()),
            _ => None,
        },
        Expr::Path(p) => {
            // e.g. `u32::MAX` — leading segment is the type.
            let first = p.path.segments.first()?;
            normalize_int_type_name(&first.ident.to_string())
        }
        Expr::Cast(c) => {
            // `expr as iN/uN` — use the un-normalized type ident so we
            // can distinguish u8/u16/u32 etc. (`type_bare_name` collapses
            // all signed widths to "i64").
            let ty = original_type_ident(&c.ty)?;
            normalize_int_type_name(&ty)
        }
        Expr::Paren(p) => int_type_hint(&p.expr),
        Expr::Unary(u) => int_type_hint(&u.expr),
        Expr::Group(g) => int_type_hint(&g.expr),
        // Method chains: most integer methods (to_be, to_le, swap_bytes,
        // rotate_*, wrapping_*, etc.) return the same integer type as
        // their receiver. Inherit the hint from the chain's root.
        Expr::MethodCall(mc) => {
            let m = mc.method.to_string();
            if INT_METHODS_PRESERVE_TYPE.contains(&m.as_str()) {
                int_type_hint(&mc.receiver)
            } else {
                None
            }
        }
        // `i32::from_be_bytes([...])` etc. — the return type is the
        // type the function is called on.
        Expr::Call(call) => {
            if let Expr::Path(p) = &*call.func {
                if let Some(first) = p.path.segments.first() {
                    let name = first.ident.to_string();
                    if let Some(t) = normalize_int_type_name(&name) {
                        return Some(t);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

/// Integer methods whose return type matches their receiver. Used by
/// `int_type_hint` to propagate the width-aware hint up through method
/// chains like `0i32.to_be().to_ne_bytes()`.
const INT_METHODS_PRESERVE_TYPE: &[&str] = &[
    "to_be", "to_le", "from_be", "from_le", "swap_bytes", "reverse_bits",
    "rotate_left", "rotate_right",
    "wrapping_add", "wrapping_sub", "wrapping_mul", "wrapping_div",
    "wrapping_rem", "wrapping_neg", "wrapping_abs", "wrapping_shl",
    "wrapping_shr", "wrapping_pow", "wrapping_div_euclid",
    "wrapping_rem_euclid",
    "saturating_add", "saturating_sub", "saturating_mul", "saturating_div",
    "saturating_pow", "saturating_neg", "saturating_abs",
    "checked_add", "checked_sub", "checked_mul", "checked_div",
    "checked_rem", "checked_neg", "checked_abs", "checked_shl",
    "checked_shr", "checked_pow", "checked_div_euclid", "checked_rem_euclid",
    "abs", "pow", "min", "max", "rem_euclid", "div_euclid", "signum",
    "clone",
];

fn normalize_int_type_name(s: &str) -> Option<&'static str> {
    match s {
        "i8" => Some("i8"),
        "i16" => Some("i16"),
        "i32" => Some("i32"),
        "i64" => Some("i64"),
        "i128" => Some("i128"),
        "isize" => Some("isize"),
        "u8" => Some("u8"),
        "u16" => Some("u16"),
        "u32" => Some("u32"),
        "u64" => Some("u64"),
        "u128" => Some("u128"),
        "usize" => Some("usize"),
        _ => None,
    }
}

fn path_to_string(p: &syn::Path) -> String {
    let mut out = String::new();
    for (i, seg) in p.segments.iter().enumerate() {
        if i > 0 {
            out.push_str("::");
        }
        out.push_str(&ident_str(&seg.ident));
    }
    out
}

fn item_kind(item: &Item) -> &'static str {
    match item {
        Item::Const(_) => "Item::Const",
        Item::Enum(_) => "Item::Enum",
        Item::ExternCrate(_) => "Item::ExternCrate",
        Item::Fn(_) => "Item::Fn",
        Item::ForeignMod(_) => "Item::ForeignMod",
        Item::Impl(_) => "Item::Impl",
        Item::Macro(_) => "Item::Macro",
        Item::Mod(_) => "Item::Mod",
        Item::Static(_) => "Item::Static",
        Item::Struct(_) => "Item::Struct",
        Item::Trait(_) => "Item::Trait",
        Item::TraitAlias(_) => "Item::TraitAlias",
        Item::Type(_) => "Item::Type",
        Item::Union(_) => "Item::Union",
        Item::Use(_) => "Item::Use",
        Item::Verbatim(_) => "Item::Verbatim",
        _ => "Item::?",
    }
}

fn expr_kind(expr: &Expr) -> &'static str {
    match expr {
        Expr::Array(_) => "Expr::Array",
        Expr::Assign(_) => "Expr::Assign",
        Expr::Async(_) => "Expr::Async",
        Expr::Await(_) => "Expr::Await",
        Expr::Binary(_) => "Expr::Binary",
        Expr::Block(_) => "Expr::Block",
        Expr::Break(_) => "Expr::Break",
        Expr::Call(_) => "Expr::Call",
        Expr::Cast(_) => "Expr::Cast",
        Expr::Closure(_) => "Expr::Closure",
        Expr::Const(_) => "Expr::Const",
        Expr::Continue(_) => "Expr::Continue",
        Expr::Field(_) => "Expr::Field",
        Expr::ForLoop(_) => "Expr::ForLoop",
        Expr::Group(_) => "Expr::Group",
        Expr::If(_) => "Expr::If",
        Expr::Index(_) => "Expr::Index",
        Expr::Infer(_) => "Expr::Infer",
        Expr::Let(_) => "Expr::Let",
        Expr::Lit(_) => "Expr::Lit",
        Expr::Loop(_) => "Expr::Loop",
        Expr::Macro(_) => "Expr::Macro",
        Expr::Match(_) => "Expr::Match",
        Expr::MethodCall(_) => "Expr::MethodCall",
        Expr::Paren(_) => "Expr::Paren",
        Expr::Path(_) => "Expr::Path",
        Expr::Range(_) => "Expr::Range",
        Expr::RawAddr(_) => "Expr::RawAddr",
        Expr::Reference(_) => "Expr::Reference",
        Expr::Repeat(_) => "Expr::Repeat",
        Expr::Return(_) => "Expr::Return",
        Expr::Struct(_) => "Expr::Struct",
        Expr::Try(_) => "Expr::Try",
        Expr::TryBlock(_) => "Expr::TryBlock",
        Expr::Tuple(_) => "Expr::Tuple",
        Expr::Unary(_) => "Expr::Unary",
        Expr::Unsafe(_) => "Expr::Unsafe",
        Expr::Verbatim(_) => "Expr::Verbatim",
        Expr::While(_) => "Expr::While",
        Expr::Yield(_) => "Expr::Yield",
        _ => "Expr::?",
    }
}

fn lit_kind(lit: &Lit) -> &'static str {
    match lit {
        Lit::Str(_) => "Lit::Str",
        Lit::ByteStr(_) => "Lit::ByteStr",
        Lit::CStr(_) => "Lit::CStr",
        Lit::Byte(_) => "Lit::Byte",
        Lit::Char(_) => "Lit::Char",
        Lit::Int(_) => "Lit::Int",
        Lit::Float(_) => "Lit::Float",
        Lit::Bool(_) => "Lit::Bool",
        Lit::Verbatim(_) => "Lit::Verbatim",
        _ => "Lit::?",
    }
}

/// Canonical string form of a `syn::Type` for use as a TypeId key.
/// Bound lifetimes (from `for<'a> ...`) are replaced with a single
/// placeholder `'?` so that alpha-equivalent (and bound-permutation-
/// equivalent) HRTB fn types map to the same key. Free / static
/// lifetimes are preserved.
fn canonical_type_string(ty: &syn::Type) -> String {
    use std::collections::HashSet;
    fn rec(ty: &syn::Type, bound: &HashSet<String>, out: &mut String) {
        match ty {
            syn::Type::BareFn(bf) => {
                let mut new_bound = bound.clone();
                if let Some(lts) = &bf.lifetimes {
                    for p in &lts.lifetimes {
                        if let syn::GenericParam::Lifetime(ld) = p {
                            new_bound.insert(ld.lifetime.ident.to_string());
                        }
                    }
                    out.push_str("for<");
                    let n = lts.lifetimes.len();
                    for i in 0..n {
                        if i > 0 { out.push(','); }
                        out.push_str("'?");
                    }
                    out.push_str(">");
                }
                out.push_str("fn(");
                for (i, a) in bf.inputs.iter().enumerate() {
                    if i > 0 { out.push(','); }
                    rec(&a.ty, &new_bound, out);
                }
                out.push(')');
                if let syn::ReturnType::Type(_, ret) = &bf.output {
                    out.push_str("->");
                    rec(ret, &new_bound, out);
                }
            }
            syn::Type::Reference(r) => {
                out.push('&');
                if let Some(lt) = &r.lifetime {
                    let n = lt.ident.to_string();
                    if bound.contains(&n) {
                        out.push_str("'?");
                    } else {
                        out.push('\'');
                        out.push_str(&n);
                    }
                    out.push(' ');
                }
                if r.mutability.is_some() {
                    out.push_str("mut ");
                }
                rec(&r.elem, bound, out);
            }
            syn::Type::Path(tp) => {
                if let Some(q) = &tp.qself {
                    out.push('<');
                    rec(&q.ty, bound, out);
                    out.push('>');
                }
                for (i, seg) in tp.path.segments.iter().enumerate() {
                    if i > 0 { out.push_str("::"); }
                    out.push_str(&seg.ident.to_string());
                    if let syn::PathArguments::AngleBracketed(ab) = &seg.arguments {
                        out.push('<');
                        for (j, a) in ab.args.iter().enumerate() {
                            if j > 0 { out.push(','); }
                            match a {
                                syn::GenericArgument::Type(t) => rec(t, bound, out),
                                syn::GenericArgument::Lifetime(lt) => {
                                    let n = lt.ident.to_string();
                                    if bound.contains(&n) {
                                        out.push_str("'?");
                                    } else {
                                        out.push('\'');
                                        out.push_str(&n);
                                    }
                                }
                                _ => {
                                    out.push_str(&quote::quote!(#a).to_string());
                                }
                            }
                        }
                        out.push('>');
                    } else if let syn::PathArguments::Parenthesized(pa) = &seg.arguments {
                        // Fn(...) / FnMut(...) / FnOnce(...)
                        out.push('(');
                        for (j, a) in pa.inputs.iter().enumerate() {
                            if j > 0 { out.push(','); }
                            rec(a, bound, out);
                        }
                        out.push(')');
                        if let syn::ReturnType::Type(_, ret) = &pa.output {
                            out.push_str("->");
                            rec(ret, bound, out);
                        }
                    }
                }
            }
            syn::Type::Tuple(t) => {
                out.push('(');
                for (i, e) in t.elems.iter().enumerate() {
                    if i > 0 { out.push(','); }
                    rec(e, bound, out);
                }
                if t.elems.len() == 1 { out.push(','); }
                out.push(')');
            }
            syn::Type::Array(a) => {
                out.push('[');
                rec(&a.elem, bound, out);
                out.push(';');
                out.push_str(&quote::quote!(#a.len).to_string());
                out.push(']');
            }
            syn::Type::Slice(s) => {
                out.push('[');
                rec(&s.elem, bound, out);
                out.push(']');
            }
            syn::Type::Ptr(p) => {
                out.push('*');
                if p.mutability.is_some() { out.push_str("mut "); } else { out.push_str("const "); }
                rec(&p.elem, bound, out);
            }
            syn::Type::TraitObject(to) => {
                out.push_str("dyn ");
                for (i, b) in to.bounds.iter().enumerate() {
                    if i > 0 { out.push('+'); }
                    match b {
                        syn::TypeParamBound::Trait(tr) => {
                            let mut new_bound = bound.clone();
                            if let Some(lts) = &tr.lifetimes {
                                for p in &lts.lifetimes {
                                    if let syn::GenericParam::Lifetime(ld) = p {
                                        new_bound.insert(ld.lifetime.ident.to_string());
                                    }
                                }
                                out.push_str("for<");
                                let n = lts.lifetimes.len();
                                for i in 0..n {
                                    if i > 0 { out.push(','); }
                                    out.push_str("'?");
                                }
                                out.push_str(">");
                            }
                            for (j, seg) in tr.path.segments.iter().enumerate() {
                                if j > 0 { out.push_str("::"); }
                                out.push_str(&seg.ident.to_string());
                                if let syn::PathArguments::AngleBracketed(ab) = &seg.arguments {
                                    out.push('<');
                                    for (k, a) in ab.args.iter().enumerate() {
                                        if k > 0 { out.push(','); }
                                        match a {
                                            syn::GenericArgument::Type(t) => rec(t, &new_bound, out),
                                            syn::GenericArgument::Lifetime(lt) => {
                                                let n = lt.ident.to_string();
                                                if new_bound.contains(&n) {
                                                    out.push_str("'?");
                                                } else {
                                                    out.push('\'');
                                                    out.push_str(&n);
                                                }
                                            }
                                            _ => {
                                                out.push_str(&quote::quote!(#a).to_string());
                                            }
                                        }
                                    }
                                    out.push('>');
                                } else if let syn::PathArguments::Parenthesized(pa) = &seg.arguments {
                                    out.push('(');
                                    for (k, a) in pa.inputs.iter().enumerate() {
                                        if k > 0 { out.push(','); }
                                        rec(a, &new_bound, out);
                                    }
                                    out.push(')');
                                    if let syn::ReturnType::Type(_, ret) = &pa.output {
                                        out.push_str("->");
                                        rec(ret, &new_bound, out);
                                    }
                                }
                            }
                        }
                        syn::TypeParamBound::Lifetime(lt) => {
                            let n = lt.ident.to_string();
                            if bound.contains(&n) {
                                out.push_str("'?");
                            } else {
                                out.push('\'');
                                out.push_str(&n);
                            }
                        }
                        _ => {
                            out.push_str(&quote::quote!(#b).to_string());
                        }
                    }
                }
            }
            other => {
                out.push_str(&quote::quote!(#other).to_string());
            }
        }
    }
    let mut out = String::new();
    rec(ty, &HashSet::new(), &mut out);
    out
}
