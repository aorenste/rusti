# rusti

`rusti` is a Rust interpreter for **exploring and prototyping** your
codebase without first having to satisfy the compiler.

The intended workflow:

1. Iterate on your code with `rusti`. Try ideas, mutate things freely,
   skip the lifetime annotations, let inference be sloppy, leave half
   the trait bounds unwritten. The interpreter runs what you have.
2. Once the shape of the change is right, tighten everything up so
   `rustc` accepts it — add the missing types, fix the borrows,
   handle the cases the interpreter let you skip — and ship.

The same workflow is useful for code exploration: drop a `println!` or
`dbg!` somewhere deep in an unfamiliar codebase, run the entrypoint
through `rusti`, and watch the values flow. You don't have to convince
the borrow checker that your instrumentation is sound first.

Internally it parses with [`syn`](https://docs.rs/syn) and walks the
AST directly — no MIR, no codegen, no borrow checker, no type checker.

## Usage

Run a single file:

```sh
cargo run --release <path/to/file.rs>
```

Anything the program writes to `stdout` shows up in the terminal.

## Test harness

To track progress and catch regressions, `rusti` runs against the
`rust-lang/rust` UI test corpus — these are small, focused Rust
programs that exercise specific language features. The harness walks
`third_party/rust/tests/ui` and runs every `//@ run-pass` test it can.
Each test counts as one of:

| outcome                          | meaning                                                          |
| -------------------------------- | ---------------------------------------------------------------- |
| `pass`                           | ran to completion; `stdout` matches `*.stdout` if one exists.    |
| `fail_run`                       | the interpreter errored, panicked, or produced wrong output.     |
| `fail_load` / `fail_parse`       | the source couldn't be loaded into the interpreter.              |
| `skip_out_of_scope`              | the test is not `//@ run-pass` (we don't try to interpret it).   |
| `skip_unsupported_directive`     | the test uses an `//@` directive we don't model (aux-build, …). |
| `skip_unsupported_feature`       | the source uses something we deliberately decline (extern "C", `mem::transmute`). |
| `skip_nightly`                   | the source uses nightly grammar `syn` can't parse.               |

Common invocations:

```sh
# Just run everything; print a summary by outcome.
cargo run --release --bin harness

# Print the failure reason for each failing test.
cargo run --release --bin harness -- --show-failures

# Histogram of failure messages.
cargo run --release --bin harness -- --histogram

# Only run paths containing a substring.
cargo run --release --bin harness -- --filter binding/

# Print each test path before running (useful to localize a crash).
cargo run --release --bin harness -- --trace
```

Current status (against the bundled `rust-lang/rust` test corpus):

```
Attempted: 1984
  pass                         1984
```

All other tests are either out of scope (`//@ run-pass` directive missing),
explicitly unsupported (`extern "C"`, `mem::transmute`, `macro_rules!` user
macros, real threading, subprocess, etc. — see `skip_unsupported_feature`),
or known-untractable in an AST-walking interpreter and listed in
`ignore.txt` with per-test reasons.

## Ownership model

- **References.** `&x` / `&mut x` produce a `Value::Ref(Rc<RefCell<…>>)`
  sharing storage with the source slot; mutations through the
  reference flow back automatically.
- **Moves.** `let b = a;` moves non-`Copy` values out of the source
  binding. Primitive types, `Value::Ref`, and types declared
  `#[derive(Copy)]` or `impl Copy for T` clone instead.
- **Drop.** When a value goes out of scope (block exit, shadowing,
  explicit `drop(x)`, or last `Rc<T>` release), the user's
  `impl Drop for T` is invoked and owned sub-values are recursively
  dropped.

Limitations:
- Tuple-struct field drop order is by stringified-numeric-key in
  `BTreeMap` order (`"0"`, `"1"`, `"10"`, `"11"`, `"2"`, …) — not
  numeric order. Named-struct fields drop in declaration order.
- Destructors fire as `InterpError` propagates up through scopes
  (block exits drop their locals in both Ok and Err arms). However
  `panic::catch_unwind` isn't supported — a panic always terminates
  the program; there's no way to catch it and resume.
- `RefCell` / `Cell` / `Mutex` contents don't fire their inner Drop
  when the wrapper is released.
- `move ||` closures move captured variables out of the enclosing
  scope (matching real Rust). Plain `||` closures capture by
  `Value::Ref` so mutations through the body flow back through the
  shared cell.
- `let (a, b) = tuple;` (and other irrefutable destructure
  patterns) consume the source value and move fields into bindings.
  Field reads like `let x = t.0;` still clone — partial moves
  through field/index reads aren't supported.

## What rusti supports

- Functions, methods, free constants, statics (including `static mut`)
- Structs, tuple structs, unit structs, enums (with discriminants), unions
- Traits and `impl Trait for T`, including default methods/consts and
  some single-impl trait dispatch
- Closures (`FnMut`-ish — captures are snapshotted at creation and
  written back to the caller after the call so simple `+=` accumulation
  works across calls)
- `if`, `if let`, `match`, `while`, `while let`, `for`, `loop`, labeled
  `break` / `continue`, `let ... else`, `return`, `?`
- Patterns: literals, tuple/struct/tuple-struct, `..` rest, `_`, `@`,
  ranges, ref/ref-mut bindings (treated as plain bindings), or-patterns,
  guards, slice patterns
- References, mutability: modeled as pass-through, but with
  best-effort writeback for `&mut` function parameters, `&mut self`
  methods, `for x in &mut arr`, and modified closure captures
- Operators: full integer/float/bool/char arithmetic and comparisons,
  short-circuit `&&`/`||`, structural `==`/`<`/`<=`/`>`/`>=` on
  Vec/Tuple/Struct/Enum (with NaN-aware partial_cmp), user-defined
  `Add`/`Sub`/`Mul`/… dispatch on the LHS type
- A pile of built-in stdlib shims:
  - `Vec`, `HashMap`, `BTreeMap`, `String`, `Box`, `Rc`, `Arc`,
    `Cell`/`RefCell`, `Mutex`/`RwLock`, `Atomic*`
  - mpsc `channel` (single-threaded model — sends and recvs run in
    sequence; `thread::spawn` invokes the closure synchronously)
  - Iterator methods on `Vec` and `Range`: `map`, `filter`,
    `filter_map`, `flat_map`, `flatten`, `enumerate`, `collect`,
    `fold`, `reduce`, `sum`, `product`, `count`, `min`, `max`,
    `min_by_key`, `max_by_key`, `find`, `position`, `any`, `all`,
    `for_each`, `nth`, `take`, `skip`, `step_by`, `chain`, `zip`,
    `rev`, `cloned`, `copied`, `sort`, `sort_by`, `sort_by_key`, …
  - `Option`/`Result` methods: `unwrap`, `expect`, `map`, `and_then`,
    `or_else`, `unwrap_or`, `unwrap_or_else`, `ok`, `err`, `is_some`,
    `is_none`, `is_ok`, `is_err`, `filter`, `take`, `replace`, …
  - String methods: `push_str`, `as_bytes`, `chars`, `trim`,
    `contains`, `starts_with`, `ends_with`, `split`, `replace`,
    `lines`, `parse`, …
  - Integer methods: `abs`, `pow`, `cmp`, `wrapping_*`, `checked_*`,
    `count_ones`, `leading_zeros`, `rotate_left/right`, `isqrt`,
    `ilog2`/`ilog10`, `signum`, …
  - Float methods: `is_nan`, `is_infinite`, `abs`, `floor`, `ceil`,
    `round`, `sqrt`, `min`/`max`, `pow{i,f}`, `ln`, `log2`, `log10`,
    `exp`, `sin`/`cos`/`tan`, `to_bits`, …
  - Char methods: `is_alphabetic`, `is_ascii_digit`, `to_uppercase`,
    `to_digit`, …
- Macros: `assert`, `assert_eq`, `assert_ne`, `println`, `print`,
  `eprintln`, `eprint`, `format`, `vec`, `panic`, `unreachable`,
  `unimplemented`, `todo`, `dbg`, `matches`, `concat`, `stringify`,
  `line`, `column`, `file`, `module_path`, `cfg`, `env`, `option_env`,
  `write`, `writeln`
- `use` resolution (function aliases, builtin-value aliases, variant
  aliases, glob `use mod::*`) with two-pass loading so order doesn't
  matter
- Modules: items inside `mod { ... }` are indexed under their
  qualified path (functions, impls, enums, traits, consts, statics)
- `#[cfg(...)]` honored on items, statements, function arguments, and
  tuple/array elements

## Non-goals

These are the things `rusti` will not do — they're the friction the
tool exists to remove:

- **Lifetimes and the borrow checker.** Lifetime annotations parse
  but are ignored; nothing checks aliasing. Move semantics are
  modeled best-effort (see "Ownership model" above), but the
  interpreter doesn't reject use-after-move at static-analysis
  time — runtime errors are reported only when a moved-out
  binding is read.
- **Type checking.** We don't track types at all. Programs that only
  compile because of type inference / coercion may behave differently
  here, and programs that `rustc` rejects may run anyway.

Anything else is fair game.

## Not implemented yet

Features we intend to support but haven't gotten to. Tests that need
them fail today:

- Raw pointers, `mem::transmute`, `extern "C"` blocks
- Real threads — `thread::spawn` currently runs the closure
  synchronously on the current thread
- `async fn`, `.await`, futures
- `Default` dispatch — `Default::default()` falls back to `0`/empty
  rather than dispatching through a real trait impl.
- Subprocess (`std::process::Command`), most of `std::io`/`std::fs`.
- User-defined macros. `macro_rules!` definitions parse but don't
  expand; only the built-in macros listed above work.

## Source layout

```
src/
  interp.rs    main interpreter — the AST walker, scope state,
               pattern matching, method dispatch
  value.rs     the runtime Value enum and structural helpers
               (equality, ordering, type-name, default value)
  cfg.rs       `#[cfg(...)]` predicate evaluation and per-AST-node
               attribute lookup
  builtins.rs  BuiltinTable type and the master dispatch that calls
               each per-domain `register` below
  builtins/    stdlib shims registered in the BuiltinTable, split
               by receiver type: option, result, vec, map, string,
               int, float, char, cell (RefCell/Mutex/atomics),
               mpsc, and misc (drop/identity/env/panic/ptr/path stubs)
  main.rs      the `rusti <file>` entrypoint
  bin/harness.rs  the test-corpus runner
ignore.txt     test paths the harness should silently skip,
               one per line as `<path-fragment> # <reason>`
third_party/rust/tests/ui/  the rust-lang/rust UI test corpus
```

## Authored with Claude.
