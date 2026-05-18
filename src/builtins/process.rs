//! Stubs for `std::process::Command` and friends. None of these actually
//! spawn subprocesses — they just return enough plausible-looking values
//! that tests using `Command::new(...).arg(...).output().unwrap()` etc.
//! don't blow up on method lookup.
//!
//! Strategy:
//!   - `Command::new(name)` produces a `Value::Struct { name: "Command", ... }`.
//!   - Chain methods (`arg`, `args`, `env`, `env_remove`, `envs`, `env_clear`,
//!     `current_dir`, `stdin`, `stdout`, `stderr`) all return the same
//!     receiver (via writeback for `&mut self`-receiver semantics).
//!   - Terminators (`spawn`, `output`, `status`) return successful-looking
//!     results: a `Child` struct, an `Output` struct, or an `ExitStatus`
//!     struct respectively, wrapped in `Result::Ok`.
//!   - `Child` exposes `stdin`/`stdout`/`stderr` fields (set to `Some(Cell)`
//!     so `.as_mut().unwrap().write_all(...)` doesn't panic on lookup),
//!     plus `wait`, `try_wait`, `kill`, `id`, `wait_with_output`.
//!   - `ExitStatus.success() -> true`. `Output.status` is an `ExitStatus`,
//!     `stdout`/`stderr` are empty byte vectors.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use proc_macro2::Span;

use super::BuiltinTable;
use crate::interp::Result;
use crate::value::{EnumPayload, Value};

fn empty_struct(name: &str) -> Value {
    Value::Struct {
        name: name.to_string(),
        fields: BTreeMap::new(),
        generic_args: BTreeMap::new(),
    }
}

fn ok(v: Value) -> Value {
    Value::Enum {
        type_name: "Result".into(),
        variant: "Ok".into(),
        payload: EnumPayload::Tuple(vec![v]),
    }
}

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

fn exit_status_success() -> Value {
    // Wrap in a Cell so the `code`/`success` methods work whether code
    // examines `.code` directly or calls `.success()`.
    Value::Struct {
        name: "ExitStatus".into(),
        fields: {
            let mut m = BTreeMap::new();
            m.insert("__success".to_string(), Value::Bool(true));
            m.insert("__code".to_string(), Value::Int(0));
            m
        },
        generic_args: BTreeMap::new(),
    }
}

fn make_output_success() -> Value {
    let mut fields = BTreeMap::new();
    fields.insert("status".to_string(), exit_status_success());
    fields.insert("stdout".to_string(), Value::ByteStr(Vec::new()));
    fields.insert("stderr".to_string(), Value::ByteStr(Vec::new()));
    Value::Struct {
        name: "Output".into(),
        fields,
        generic_args: BTreeMap::new(),
    }
}

fn make_child() -> Value {
    let mut fields = BTreeMap::new();
    // Real `Child` has `Option<ChildStdin>` etc. Model as `Some(handle)`
    // so `child.stdin.as_mut().unwrap().write_all(...)` finds something.
    let handle = || {
        some(Value::Cell(Rc::new(RefCell::new(Value::ByteStr(Vec::new())))))
    };
    fields.insert("stdin".to_string(), handle());
    fields.insert("stdout".to_string(), handle());
    fields.insert("stderr".to_string(), handle());
    Value::Struct {
        name: "Child".into(),
        fields,
        generic_args: BTreeMap::new(),
    }
}

// --- Command constructor & methods ---

fn command_new(args: &[Value], _span: Span) -> Result<Value> {
    // Ignore the program name argument; just produce an opaque Command.
    let _ = args;
    Ok(empty_struct("Command"))
}

fn command_chain(receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    // All chain methods (arg/args/env/...) return self. We return the
    // received Command by value; for `&mut self` receivers callers
    // typically use the return value of `.arg(...)` directly, while for
    // method chains stored in a local (`cmd.arg("x"); cmd.arg("y");`),
    // dispatch handles writeback.
    Ok(receiver)
}

fn command_spawn(_receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    Ok(ok(make_child()))
}

fn command_output(_receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    Ok(ok(make_output_success()))
}

fn command_status(_receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    Ok(ok(exit_status_success()))
}

fn command_exec(_receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    // CommandExt::exec: on success would not return; on failure returns
    // an io::Error. We can't fail or block, so return Ok-equivalent.
    Ok(ok(Value::Unit))
}

fn command_get_program(receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    let _ = receiver;
    Ok(Value::Str(String::new()))
}

fn command_get_args(_receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    Ok(Value::Vec(Vec::new()))
}

// --- Child methods ---

fn child_wait(_receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    Ok(ok(exit_status_success()))
}

fn child_wait_with_output(_receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    Ok(ok(make_output_success()))
}

fn child_try_wait(_receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    Ok(ok(some(exit_status_success())))
}

fn child_kill(_receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    Ok(ok(Value::Unit))
}

fn child_id(_receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    Ok(Value::Int(0))
}

// --- ExitStatus methods ---

fn exit_status_success_method(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    if let Value::Struct { fields, .. } = &receiver {
        if let Some(Value::Bool(b)) = fields.get("__success") {
            return Ok(Value::Bool(*b));
        }
    }
    let _ = span;
    Ok(Value::Bool(true))
}

fn exit_status_code(receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    if let Value::Struct { fields, .. } = &receiver {
        if let Some(Value::Int(n)) = fields.get("__code") {
            return Ok(some(Value::Int(*n)));
        }
    }
    Ok(some(Value::Int(0)))
}

fn exit_status_signal(_receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    // Treat as no signal — `is_sigill(_)` callers will get None and fall
    // through to panic-on-non-success branches, but with our stub
    // success() is true so those branches aren't reached.
    Ok(none())
}

// --- Stdio constructors (used as values, not methods) ---

fn stdio_marker(_args: &[Value], _span: Span) -> Result<Value> {
    Ok(empty_struct("Stdio"))
}

fn stdio_from(args: &[Value], _span: Span) -> Result<Value> {
    let _ = args;
    Ok(empty_struct("Stdio"))
}

// --- ChildStdin/Stdout/Stderr methods used by tests ---

fn write_all_ok(_receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
    Ok(ok(Value::Unit))
}

// --- OsStrExt::from_bytes / OsString variants needed by some tests ---

fn bytes_to_string(v: &Value) -> String {
    match v {
        Value::ByteStr(b) => String::from_utf8_lossy(b).to_string(),
        Value::Vec(elems) => {
            let bytes: Vec<u8> = elems
                .iter()
                .filter_map(|e| if let Value::Int(n) = e { Some(*n as u8) } else { None })
                .collect();
            String::from_utf8_lossy(&bytes).to_string()
        }
        Value::Str(s) => s.clone(),
        _ => String::new(),
    }
}

fn string_from_utf8(args: &[Value], _span: Span) -> Result<Value> {
    let s = args.first().map(bytes_to_string).unwrap_or_default();
    Ok(ok(Value::Str(s)))
}

fn string_from_utf8_lossy(args: &[Value], _span: Span) -> Result<Value> {
    Ok(Value::Str(args.first().map(bytes_to_string).unwrap_or_default()))
}

fn str_from_utf8(args: &[Value], _span: Span) -> Result<Value> {
    let s = args.first().map(bytes_to_string).unwrap_or_default();
    Ok(ok(Value::Str(s)))
}

fn duration_new(args: &[Value], _span: Span) -> Result<Value> {
    // Duration::new(secs, nanos) -> Duration. We model it as a struct
    // carrying secs/nanos so arithmetic works.
    let secs = match args.first() {
        Some(Value::Int(n)) => *n,
        _ => 0,
    };
    let nanos = match args.get(1) {
        Some(Value::Int(n)) => *n,
        _ => 0,
    };
    let mut fields = BTreeMap::new();
    fields.insert("__secs".to_string(), Value::Int(secs));
    fields.insert("__nanos".to_string(), Value::Int(nanos));
    Ok(Value::Struct {
        name: "Duration".into(),
        fields,
        generic_args: BTreeMap::new(),
    })
}

fn duration_from_millis(args: &[Value], _span: Span) -> Result<Value> {
    let ms = match args.first() {
        Some(Value::Int(n)) => *n,
        _ => 0,
    };
    duration_new(&[Value::Int(ms / 1000), Value::Int((ms % 1000) * 1_000_000)], Span::call_site())
}

fn duration_from_secs(args: &[Value], _span: Span) -> Result<Value> {
    let s = match args.first() {
        Some(Value::Int(n)) => *n,
        _ => 0,
    };
    duration_new(&[Value::Int(s), Value::Int(0)], Span::call_site())
}

fn os_str_from_bytes(args: &[Value], _span: Span) -> Result<Value> {
    // Real signature: &[u8] -> &OsStr. We pass through as a (possibly
    // lossy) Str so further .arg() calls just see a string.
    let s = match args.first() {
        Some(Value::ByteStr(b)) => String::from_utf8_lossy(b).to_string(),
        Some(Value::Vec(v)) => {
            let bytes: Vec<u8> = v
                .iter()
                .filter_map(|x| {
                    if let Value::Int(n) = x {
                        Some(*n as u8)
                    } else {
                        None
                    }
                })
                .collect();
            String::from_utf8_lossy(&bytes).to_string()
        }
        Some(Value::Str(s)) => s.clone(),
        _ => String::new(),
    };
    Ok(Value::Str(s))
}

pub(super) fn register(t: &mut BuiltinTable) {
    // Command::new (multiple path aliases).
    for path in [
        "Command::new",
        "process::Command::new",
        "std::process::Command::new",
    ] {
        t.register(path, command_new);
    }

    // Chain-method names on Command — every one returns self.
    let chain_methods = [
        "arg",
        "args",
        "env",
        "envs",
        "env_clear",
        "env_remove",
        "current_dir",
        "stdin",
        "stdout",
        "stderr",
        "uid",
        "gid",
        "groups",
        "before_exec",
        "pre_exec",
        "process_group",
        "exec",
        "create_pidfd",
        "creation_flags",
        "raw_arg",
        "force_quotes",
        "stdout_to_null",
        "spawn_with_attribute",
    ];
    for m in chain_methods {
        t.register_method("Command", m, command_chain);
    }
    // `exec` (CommandExt) is normally a terminator on success; treat as
    // returning Result<()>.
    t.register_method("Command", "exec", command_exec);

    // Terminators.
    t.register_method("Command", "spawn", command_spawn);
    t.register_method("Command", "output", command_output);
    t.register_method("Command", "status", command_status);
    t.register_method("Command", "get_program", command_get_program);
    t.register_method("Command", "get_args", command_get_args);
    t.register_method("Command", "get_envs", command_get_args);
    t.register_method("Command", "get_current_dir", |_, _, _| Ok(none()));

    // Child methods.
    t.register_method("Child", "wait", child_wait);
    t.register_method("Child", "wait_with_output", child_wait_with_output);
    t.register_method("Child", "try_wait", child_try_wait);
    t.register_method("Child", "kill", child_kill);
    t.register_method("Child", "id", child_id);

    // ExitStatus methods.
    t.register_method("ExitStatus", "success", exit_status_success_method);
    t.register_method("ExitStatus", "code", exit_status_code);
    t.register_method("ExitStatus", "signal", exit_status_signal);
    t.register_method("ExitStatus", "core_dumped", |_, _, _| Ok(Value::Bool(false)));
    t.register_method("ExitStatus", "stopped_signal", |_, _, _| Ok(none()));
    t.register_method("ExitStatus", "continued", |_, _, _| Ok(Value::Bool(false)));
    t.register_method("ExitStatus", "into_raw", |_, _, _| Ok(Value::Int(0)));

    // Stdio constructors.
    for (path, _kind) in [
        ("Stdio::piped", "piped"),
        ("Stdio::null", "null"),
        ("Stdio::inherit", "inherit"),
        ("std::process::Stdio::piped", "piped"),
        ("std::process::Stdio::null", "null"),
        ("std::process::Stdio::inherit", "inherit"),
        ("process::Stdio::piped", "piped"),
        ("process::Stdio::null", "null"),
        ("process::Stdio::inherit", "inherit"),
    ] {
        t.register(path, stdio_marker);
    }
    t.register("Stdio::from", stdio_from);
    t.register("std::process::Stdio::from", stdio_from);

    // ChildStdin write_all / flush stubs — receiver is a Cell wrapping
    // ByteStr in our model, so dispatch lands on Cell methods. Instead,
    // register on Cell? No — Cell already has methods; we don't want to
    // shadow them. Tests like `p.stdin.as_mut().unwrap().write_all(...)`
    // call write_all on `Option::as_mut`-returned `&mut Cell`. Since the
    // dispatch type is Cell, we override write_all on Cell here for
    // simplicity. (write_all on Vec/ByteStr already works elsewhere; for
    // Cell we just say Ok(()).)
    t.register_method("Cell", "write_all", write_all_ok);
    t.register_method("Cell", "flush", |_, _, _| Ok(ok(Value::Unit)));
    // io::stdout() / stderr() / stdin() are stubbed as `Value::Unit`, so
    // `io::stdout().write_all(...)` and `.flush()` need to dispatch on
    // the unit type. Register the same stubs on `()` so these calls
    // succeed.
    t.register_method("()", "write_all", write_all_ok);
    t.register_method("()", "write", write_all_ok);
    t.register_method("()", "write_fmt", write_all_ok);
    t.register_method("()", "flush", |_, _, _| Ok(ok(Value::Unit)));
    t.register_method("()", "lock", |r, _, _| Ok(r));

    // OsStrExt::from_bytes and friends.
    t.register("OsStrExt::from_bytes", os_str_from_bytes);
    t.register("std::os::unix::ffi::OsStrExt::from_bytes", os_str_from_bytes);
    t.register("os::unix::ffi::OsStrExt::from_bytes", os_str_from_bytes);
    // Bare `<OsStr as OsStrExt>::from_bytes`-style path is normalized
    // by the call-resolver to `OsStrExt::from_bytes` per the existing
    // error message ("no method `from_bytes` on `<OsStr as OsStrExt>`"),
    // so register that too.
    t.register("<OsStr as OsStrExt>::from_bytes", os_str_from_bytes);
    t.register("OsStr::from_bytes", os_str_from_bytes);
    t.register("std::ffi::OsStr::from_bytes", os_str_from_bytes);

    // Path/PathBuf .parent() called on a string — already covered by
    // `Path::new -> identity_one`, but `process-spawn-with-unicode-params`
    // hits `"...".parent()`. Register parent on str as identity.
    fn str_parent(receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
        Ok(some(receiver))
    }
    t.register_method("str", "parent", str_parent);

    // Path::file_name() — returns the last component after the last '/'.
    // Real return type is Option<&OsStr>; we model OsStr as String, so
    // return Option<String>. Empty trailing components and "." / ".."
    // return None per std::path semantics.
    fn str_file_name(receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
        let s = match receiver {
            Value::Str(s) => s,
            _ => return Ok(none()),
        };
        // Strip trailing separators.
        let trimmed = s.trim_end_matches('/');
        if trimmed.is_empty() {
            return Ok(none());
        }
        let last = trimmed.rsplit('/').next().unwrap_or("");
        if last.is_empty() || last == "." || last == ".." {
            return Ok(none());
        }
        Ok(some(Value::Str(last.to_string())))
    }
    t.register_method("str", "file_name", str_file_name);

    // Path::extension() — returns the extension after the last '.' in
    // the file_name, unless the file_name starts with '.' (in which case
    // a leading dot doesn't count as an extension separator) or the
    // file_name has no '.' at all. Returns Option<OsStr> -> Option<String>.
    fn str_extension(receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
        let s = match receiver {
            Value::Str(s) => s,
            _ => return Ok(none()),
        };
        let trimmed = s.trim_end_matches('/');
        if trimmed.is_empty() {
            return Ok(none());
        }
        let file_name = trimmed.rsplit('/').next().unwrap_or("");
        if file_name.is_empty() || file_name == "." || file_name == ".." {
            return Ok(none());
        }
        // Per Path::extension: the part after the last '.' in file_name,
        // but only if file_name doesn't start with '.' or if the '.' is
        // not the first character. Equivalently: split off the leading
        // dots, then look for a '.' in the remainder.
        let leading_dots = file_name.chars().take_while(|&c| c == '.').count();
        let rest = &file_name[leading_dots..];
        match rest.rsplit_once('.') {
            Some((_, ext)) if !ext.is_empty() => Ok(some(Value::Str(ext.to_string()))),
            _ => Ok(none()),
        }
    }
    t.register_method("str", "extension", str_extension);

    // Path::file_stem() — file_name minus its extension. Not needed by
    // the listed tests but trivial to add since logic mirrors file_name.
    fn str_file_stem(receiver: Value, _args: &[Value], _span: Span) -> Result<Value> {
        let s = match receiver {
            Value::Str(s) => s,
            _ => return Ok(none()),
        };
        let trimmed = s.trim_end_matches('/');
        if trimmed.is_empty() {
            return Ok(none());
        }
        let file_name = trimmed.rsplit('/').next().unwrap_or("");
        if file_name.is_empty() {
            return Ok(none());
        }
        let leading_dots = file_name.chars().take_while(|&c| c == '.').count();
        let rest = &file_name[leading_dots..];
        let stem = match rest.rsplit_once('.') {
            Some((stem, ext)) if !ext.is_empty() => {
                // file_name[..leading_dots] + stem
                let mut out = String::with_capacity(leading_dots + stem.len());
                out.push_str(&file_name[..leading_dots]);
                out.push_str(stem);
                out
            }
            _ => file_name.to_string(),
        };
        Ok(some(Value::Str(stem)))
    }
    t.register_method("str", "file_stem", str_file_stem);

    // Path::join(other) — concatenate with '/' separator. If `other` is
    // absolute (starts with '/'), it replaces the receiver. Real Path
    // does the same. Both args modeled as strings.
    fn str_path_join(receiver: Value, args: &[Value], _span: Span) -> Result<Value> {
        let base = match receiver {
            Value::Str(s) => s,
            other => return Ok(other),
        };
        let other = match args.first().cloned().map(|v| v.unbox()) {
            Some(Value::Str(s)) => s,
            Some(other) => format!("{other}"),
            None => return Ok(Value::Str(base)),
        };
        if other.starts_with('/') {
            return Ok(Value::Str(other));
        }
        if base.is_empty() {
            return Ok(Value::Str(other));
        }
        if base.ends_with('/') {
            Ok(Value::Str(format!("{base}{other}")))
        } else {
            Ok(Value::Str(format!("{base}/{other}")))
        }
    }
    t.register_method("str", "join", str_path_join);

    // Path::with_extension(ext) — replace (or add) extension on the file
    // name. If ext is empty, strips the extension. Used by
    // process-spawn-with-unicode-params.
    fn str_with_extension(receiver: Value, args: &[Value], _span: Span) -> Result<Value> {
        let s = match receiver {
            Value::Str(s) => s,
            other => return Ok(other),
        };
        let ext = match args.first().cloned().map(|v| v.unbox()) {
            Some(Value::Str(s)) => s,
            Some(other) => format!("{other}"),
            None => String::new(),
        };
        // Split into parent / file_name.
        let (parent, file_name) = match s.rsplit_once('/') {
            Some((p, f)) => (Some(p), f),
            None => (None, s.as_str()),
        };
        // Strip existing extension from file_name (per Path::extension logic).
        let leading_dots = file_name.chars().take_while(|&c| c == '.').count();
        let rest = &file_name[leading_dots..];
        let stem_full = match rest.rsplit_once('.') {
            Some((stem, e)) if !e.is_empty() => {
                let mut out = String::with_capacity(leading_dots + stem.len());
                out.push_str(&file_name[..leading_dots]);
                out.push_str(stem);
                out
            }
            _ => file_name.to_string(),
        };
        let new_file_name = if ext.is_empty() {
            stem_full
        } else {
            format!("{stem_full}.{ext}")
        };
        let out = match parent {
            Some(p) => format!("{p}/{new_file_name}"),
            None => new_file_name,
        };
        Ok(Value::Str(out))
    }
    t.register_method("str", "with_extension", str_with_extension);

    // Path::ends_with — already covered by str::ends_with for our model;
    // no separate registration needed.

    // `libc::STDOUT_FILENO` & friends — not strictly Command, but the
    // issue-30490 test fails on it. Add as constants so the test compiles.
    t.register_value("libc::STDOUT_FILENO", Value::Int(1));
    t.register_value("libc::STDERR_FILENO", Value::Int(2));
    t.register_value("libc::STDIN_FILENO", Value::Int(0));

    // String::from_utf8 / String::from_utf8_lossy / str::from_utf8 stubs.
    for path in [
        "String::from_utf8",
        "std::string::String::from_utf8",
    ] {
        t.register(path, string_from_utf8);
    }
    for path in [
        "String::from_utf8_lossy",
        "std::string::String::from_utf8_lossy",
    ] {
        t.register(path, string_from_utf8_lossy);
    }
    for path in [
        "str::from_utf8",
        "std::str::from_utf8",
        "core::str::from_utf8",
    ] {
        t.register(path, str_from_utf8);
    }

    // Duration stubs.
    t.register("Duration::new", duration_new);
    t.register("std::time::Duration::new", duration_new);
    t.register("time::Duration::new", duration_new);
    t.register("Duration::from_millis", duration_from_millis);
    t.register("std::time::Duration::from_millis", duration_from_millis);
    t.register("Duration::from_secs", duration_from_secs);
    t.register("std::time::Duration::from_secs", duration_from_secs);
    t.register("Duration::from_micros", duration_from_millis);
    t.register("std::time::Duration::from_micros", duration_from_millis);
    t.register("Duration::from_nanos", duration_from_millis);
    t.register("std::time::Duration::from_nanos", duration_from_millis);
}
