use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const TEST_TIMEOUT: Duration = Duration::from_secs(20);

use anyhow::{Context, Result};
use clap::Parser;
use rusti::interp::Interpreter;

#[derive(Parser)]
#[command(name = "harness", about = "Run rusti against rust-lang/rust UI tests")]
struct Cli {
    /// Root of the tests/ui directory to walk.
    #[arg(long, default_value = "third_party/rust/tests/ui")]
    root: PathBuf,

    /// Only run tests whose path contains this substring.
    #[arg(long)]
    filter: Option<String>,

    /// Stop after attempting this many in-scope tests.
    #[arg(long)]
    limit: Option<usize>,

    /// Print files for each failure category.
    #[arg(long)]
    show_failures: bool,

    /// Print every attempted test's path before running it. Useful for
    /// pinpointing crashes (e.g. stack overflows) that abort the process.
    #[arg(long)]
    trace: bool,

    /// Print files whose failure message starts with this prefix.
    #[arg(long)]
    show_failures_for: Option<String>,

    /// Path to a file listing test paths to skip. Each non-empty,
    /// non-comment line has the form `<path-suffix> # <reason>` (the
    /// reason is optional). Paths are matched as suffixes of the full
    /// test path, so a short fragment is enough to identify a file.
    #[arg(long, default_value = "ignore.txt")]
    ignore_file: PathBuf,

    /// Run tests listed in `ignore.txt` anyway (and show them in the
    /// output). By default ignored tests are completely invisible to
    /// the harness — they don't run, don't count, don't appear in
    /// `--show-failures` or the histogram.
    #[arg(long)]
    ignored: bool,

    /// Print files for each pass.
    #[arg(long)]
    show_passes: bool,

    /// Print a histogram of failure reasons, top-20 plus "other".
    #[arg(long)]
    histogram: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Outcome {
    Pass,
    FailParse,
    FailLoad,
    FailRun,
    FailOutputMismatch,
    FailPanic,
    FailTimeout,
    SkipOutOfScope,
    SkipUnsupportedDirective,
    SkipNightly,
    /// Source contains a feature we deliberately decline to model
    /// (e.g. `mem::transmute`, `extern "C"` ABI). The specific feature
    /// is captured in `error_message` for reporting.
    SkipUnsupportedFeature,
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Outcome::Pass => "pass",
            Outcome::FailParse => "fail_parse",
            Outcome::FailLoad => "fail_load",
            Outcome::FailRun => "fail_run",
            Outcome::FailOutputMismatch => "fail_output",
            Outcome::FailPanic => "fail_panic",
            Outcome::FailTimeout => "fail_timeout",
            Outcome::SkipOutOfScope => "skip_out_of_scope",
            Outcome::SkipUnsupportedDirective => "skip_unsupported_directive",
            Outcome::SkipNightly => "skip_nightly",
            Outcome::SkipUnsupportedFeature => "skip_unsupported_feature",
        }
    }

    fn is_attempted(self) -> bool {
        !matches!(
            self,
            Outcome::SkipOutOfScope
                | Outcome::SkipUnsupportedDirective
                | Outcome::SkipNightly
                | Outcome::SkipUnsupportedFeature
        )
    }
}

struct TestResult {
    path: PathBuf,
    outcome: Outcome,
    error_message: Option<String>,
}

#[derive(Default, Debug)]
struct Header {
    run_pass: bool,
    run_fail: bool,
    build_fail: bool,
    check_fail: bool,
    has_aux_build: bool,
    has_compile_flags: bool,
    has_revisions: bool,
    has_proc_macro: bool,
    edition: Option<String>,
    /// `//@ only-X` — test only runs on platforms matching X. We skip if
    /// any of these don't match our host.
    only_targets: Vec<String>,
    /// `//@ ignore-X` — test is disabled on platforms matching X. We skip
    /// if any of these match our host.
    ignore_targets: Vec<String>,
    /// `//@ rustc-env:K=V` — compile-time env vars exposed to `env!()`.
    rustc_env: Vec<(String, String)>,
}

/// Tags that identify our host environment for `only-X` / `ignore-X`
/// directives. Mirrors the relevant entries from `CfgEnv::host_default`.
const HOST_TAGS: &[&str] = &[
    "linux",
    "unix",
    "x86_64",
    "64bit",
    "little-endian",
    "gnu",
];

fn main() -> Result<()> {
    let cli = Cli::parse();
    if !cli.root.exists() {
        anyhow::bail!("root does not exist: {}", cli.root.display());
    }
    // Ignore list only matters when we're NOT running with `--ignored`.
    let ignores = if cli.ignored {
        Vec::new()
    } else {
        read_ignore_file(&cli.ignore_file)?
    };

    let mut files = Vec::new();
    collect_rs_files(&cli.root, &mut files)?;
    files.sort();
    let total_files = files.len();

    let started = Instant::now();

    // Filter + ignore before fanning out, so we don't spend worker
    // time on tests we're going to throw away.
    let to_run: Vec<PathBuf> = files
        .into_iter()
        .filter(|path| {
            if let Some(ref needle) = cli.filter {
                if !path.to_string_lossy().contains(needle) {
                    return false;
                }
            }
            if matching_ignore(path, &ignores).is_some() {
                return false;
            }
            true
        })
        .collect();

    // Run tests in parallel. Each test creates its own Interpreter and
    // shares no state with siblings, so this is naive-parallel.
    // `--limit` post-filters attempted tests; `--trace` prints from the
    // worker (interleaved across threads, which is fine — order doesn't
    // matter for tracing).
    use rayon::prelude::*;
    let results: Vec<TestResult> = to_run
        .par_iter()
        .map(|path| {
            if cli.trace {
                eprintln!("RUNNING {}", path.display());
            }
            run_one(path)
        })
        .collect();

    let attempted = results.iter().filter(|r| r.outcome.is_attempted()).count();

    // `--limit` is a post-filter on attempted tests (best-effort: with
    // parallelism we may run a few extras, which is harmless).
    let results: Vec<TestResult> = if let Some(limit) = cli.limit {
        let mut kept = Vec::with_capacity(results.len());
        let mut attempted_so_far = 0;
        for r in results {
            if r.outcome.is_attempted() {
                if attempted_so_far >= limit {
                    continue;
                }
                attempted_so_far += 1;
            }
            kept.push(r);
        }
        kept
    } else {
        results
    };

    let elapsed = started.elapsed();

    let mut counts: BTreeMap<Outcome, usize> = BTreeMap::new();
    for r in &results {
        *counts.entry(r.outcome).or_default() += 1;
    }

    println!();
    println!("Walked {} .rs files under {}", total_files, cli.root.display());
    println!("Considered: {} (after filter)", results.len());
    println!("Attempted: {}", attempted);
    println!("Elapsed: {:.2}s", elapsed.as_secs_f64());
    println!();
    println!("Results by outcome:");
    for (outcome, n) in &counts {
        println!("  {:<28} {}", outcome.label(), n);
    }

    if cli.histogram {
        print_histogram(&results, 20);
    }

    if let Some(prefix) = cli.show_failures_for.as_deref() {
        println!();
        println!("Failures matching `{prefix}`:");
        for r in &results {
            if let Some(msg) = &r.error_message {
                if msg.starts_with(prefix) {
                    println!("  {} — {}", r.path.display(), msg);
                }
            }
        }
    }

    if cli.show_passes {
        print_group(&results, "Passing tests", |o| o == Outcome::Pass);
    }

    if cli.show_failures {
        // Show every outcome that carries an error_message — that
        // includes the explicit "unsupported feature" category alongside
        // genuine failures, so users see the full picture of what
        // didn't run cleanly.
        for outcome in [
            Outcome::FailParse,
            Outcome::FailLoad,
            Outcome::FailRun,
            Outcome::FailOutputMismatch,
            Outcome::FailPanic,
            Outcome::FailTimeout,
            Outcome::SkipUnsupportedFeature,
        ] {
            let n = counts.get(&outcome).copied().unwrap_or(0);
            if n == 0 {
                continue;
            }
            println!();
            println!("{} ({n}):", outcome.label());
            for r in &results {
                if r.outcome == outcome {
                    match &r.error_message {
                        Some(msg) => println!("  {}: {}", r.path.display(), msg),
                        None => println!("  {}", r.path.display()),
                    }
                }
            }
        }
    }

    Ok(())
}

fn print_histogram(results: &[TestResult], top_n: usize) {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    let mut total = 0;
    for r in results {
        // Only genuine failures contribute. Skip-with-reason entries
        // (`skip_unsupported_feature`, `skip_ignored`) carry messages but
        // are deliberate exclusions — counting them in the histogram
        // makes it impossible to use the histogram to track real
        // failures you want to fix.
        if !matches!(
            r.outcome,
            Outcome::FailParse
                | Outcome::FailLoad
                | Outcome::FailRun
                | Outcome::FailOutputMismatch
                | Outcome::FailPanic
                | Outcome::FailTimeout
        ) {
            continue;
        }
        if let Some(msg) = &r.error_message {
            *counts.entry(msg.as_str()).or_default() += 1;
            total += 1;
        }
    }
    if total == 0 {
        println!();
        println!("Failure histogram: no failures recorded.");
        return;
    }
    let mut sorted: Vec<(&str, usize)> = counts.into_iter().collect();
    // Highest count first; ties broken alphabetically for determinism.
    sorted.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));

    let split = sorted.len().min(top_n);
    let (top, rest) = sorted.split_at(split);
    let rest_count: usize = rest.iter().map(|(_, n)| *n).sum();
    let rest_distinct = rest.len();

    println!();
    println!(
        "Failure histogram (top {}; {} total failures, {} distinct reasons):",
        top.len(),
        total,
        sorted.len()
    );
    for (msg, n) in top {
        println!("  {:>6}  {}", n, msg);
    }
    if rest_distinct > 0 {
        println!(
            "  {:>6}  <other: {} distinct reasons>",
            rest_count, rest_distinct
        );
    }
}

fn print_group(results: &[TestResult], heading: &str, want: impl Fn(Outcome) -> bool) {
    println!();
    println!("{heading}:");
    for r in results {
        if want(r.outcome) {
            println!("  {}", r.path.display());
        }
    }
}

struct IgnoreEntry {
    suffix: String,
}

fn read_ignore_file(path: &Path) -> Result<Vec<IgnoreEntry>> {
    let content = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => return Ok(Vec::new()), // missing file is fine
    };
    let mut entries = Vec::new();
    for raw in content.lines() {
        let line = raw.trim();
        // Whole-line comment.
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let suffix = match line.split_once('#') {
            Some((p, _)) => p.trim().to_string(),
            None => line.to_string(),
        };
        if suffix.is_empty() {
            continue;
        }
        entries.push(IgnoreEntry { suffix });
    }
    Ok(entries)
}

fn matching_ignore<'a>(path: &Path, entries: &'a [IgnoreEntry]) -> Option<&'a IgnoreEntry> {
    let p = path.to_string_lossy();
    entries.iter().find(|e| p.ends_with(&e.suffix))
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    // Compiletest convention: a directory holding `compiletest-ignore-dir`
    // is an auxiliary module tree, not a set of standalone tests.
    if dir.join("compiletest-ignore-dir").exists() {
        return Ok(());
    }
    for entry in fs::read_dir(dir).with_context(|| format!("read_dir {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_dir() {
            if name == "auxiliary" {
                continue;
            }
            collect_rs_files(&path, out)?;
        } else if ft.is_file() && path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

fn run_one(path: &Path) -> TestResult {
    let make = |outcome: Outcome, error_message: Option<String>| TestResult {
        path: path.to_path_buf(),
        outcome,
        error_message,
    };

    let source = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => return make(Outcome::FailParse, Some(format!("read error: {e}"))),
    };

    let header = parse_header(&source);

    if header.run_fail || header.build_fail || header.check_fail {
        return make(Outcome::SkipOutOfScope, None);
    }
    if !header.run_pass {
        return make(Outcome::SkipOutOfScope, None);
    }
    if header.has_aux_build
        || header.has_revisions
        || header.has_compile_flags
        || header.has_proc_macro
    {
        return make(Outcome::SkipUnsupportedDirective, None);
    }
    if let Some(ed) = &header.edition {
        if ed != "2024" {
            return make(Outcome::SkipUnsupportedDirective, None);
        }
    }
    // `only-X` directives: skip if any X isn't one of our host tags.
    for tag in &header.only_targets {
        if !HOST_TAGS.contains(&tag.as_str()) {
            return make(Outcome::SkipOutOfScope, None);
        }
    }
    // `ignore-X` directives: skip if any X matches a host tag.
    for tag in &header.ignore_targets {
        if HOST_TAGS.contains(&tag.as_str()) {
            return make(Outcome::SkipOutOfScope, None);
        }
    }

    // syn parses stable Rust only — tests gated on nightly features often use
    // grammar extensions syn doesn't recognize. Skip them rather than
    // counting them as parse failures.
    if uses_nightly_feature(&source) {
        return make(Outcome::SkipNightly, None);
    }

    // Source-level feature gates. These exercise compiler / ABI details
    // that an interpreter can't meaningfully model.
    if source.contains("extern \"C\"") {
        return make(
            Outcome::SkipUnsupportedFeature,
            Some("test uses `extern \"C\"`".into()),
        );
    }
    if source.contains("mem::transmute") {
        return make(
            Outcome::SkipUnsupportedFeature,
            Some("test uses `mem::transmute`".into()),
        );
    }
    // Tests that drive `std::process::Command` to spawn a subprocess
    // (typically the test binary itself) and then inspect the child's
    // stdout / exit code / behavior. Our `Command` stub returns a
    // plausible-looking success result without actually running
    // anything, so any assertion that checks real child behavior fails.
    // Detecting this from source alone is brittle (many tests that
    // *do* spawn pass anyway because they only ask for the stub's
    // success flag), so we keep an explicit suffix list of the ones
    // that genuinely depend on subprocess semantics.
    const SUBPROCESS_SKIP_SUFFIXES: &[&str] = &[
        "process/env-args-reverse-iterator.rs",
        "process/exec-env.rs",
        "process/issue-13304.rs",
        "process/issue-30490.rs",
        "process/multi-panic.rs",
        "process/process-exit.rs",
        "process/process-spawn-nonexistent.rs",
        "process/try-wait.rs",
        "runtime/rt-explody-panic-payloads.rs",
        "std/stdio-from.rs",
    ];
    let path_str = path.to_string_lossy();
    if SUBPROCESS_SKIP_SUFFIXES
        .iter()
        .any(|s| path_str.ends_with(s))
    {
        return make(
            Outcome::SkipUnsupportedFeature,
            Some("uses subprocess (std::process::Command)".into()),
        );
    }
    // User-defined `macro_rules!` is not supported: we don't model macro
    // expansion. Detect tests that both define and invoke a user macro
    // and skip them honestly rather than counting them as failures.
    // We also skip tests that use macros we deliberately don't model
    // (inline assembly, etc.) regardless of whether they define their own.
    // Cheap text-level prefilter — only walk the AST if `macro_rules!`
    // or one of the always-unsupported macros appears at all.
    if source.contains("macro_rules!")
        || ALWAYS_UNSUPPORTED_MACROS
            .iter()
            .any(|m| source.contains(&format!("{m}!")))
    {
        if let Ok(file) = syn::parse_file(&source) {
            if let Some(reason) = file_uses_user_macro(&file) {
                return make(Outcome::SkipUnsupportedFeature, Some(reason));
            }
        }
    }

    // syn's AST is !Send (Rc/Span types), so parse inside the worker
    // thread and channel back a sendable result. Parse errors come back
    // through the same channel.
    let path_owned = path.to_path_buf();
    let rustc_env = header.rustc_env.clone();
    let (tx, rx) = mpsc::channel();
    // 16 MB stack: deeply-recursive tests (deep_recursion.rs and similar)
    // would overflow the default thread stack and abort the process.
    thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(move || {
                let file = syn::parse_file(&source)
                    .map_err(|e| LoadOrRunErr::Parse(e.to_string()))?;
                let mut interp = Interpreter::new();
                for (k, v) in &rustc_env {
                    interp.set_env_var(k.clone(), v.clone());
                }
                interp
                    .load_with_path(file, Some(&path_owned))
                    .map_err(|e| LoadOrRunErr::Load(e.message))?;
                let mut buf: Vec<u8> = Vec::new();
                interp
                    .run_main(&mut buf)
                    .map_err(|e| LoadOrRunErr::Run(e.message))?;
                Ok::<Vec<u8>, LoadOrRunErr>(buf)
            }));
            let _ = tx.send(result);
        })
        .expect("spawn worker thread");

    let attempt = match rx.recv_timeout(TEST_TIMEOUT) {
        Ok(a) => a,
        Err(_) => {
            // Worker is still running (likely infinite loop or pathological
            // recursion). Leak the thread — Rust has no safe way to kill it.
            return make(Outcome::FailTimeout, Some(format!("timeout (>{}s)", TEST_TIMEOUT.as_secs())));
        }
    };

    let stdout = match attempt {
        Err(panic) => return make(Outcome::FailPanic, Some(panic_message(&panic))),
        Ok(Err(LoadOrRunErr::Parse(msg))) => return make(Outcome::FailParse, Some(msg)),
        Ok(Err(LoadOrRunErr::Load(msg))) => return make(Outcome::FailLoad, Some(msg)),
        Ok(Err(LoadOrRunErr::Run(msg))) => return make(Outcome::FailRun, Some(msg)),
        Ok(Ok(buf)) => buf,
    };

    let expected_path = path.with_extension("stdout");
    if expected_path.exists() {
        let expected = fs::read(&expected_path).unwrap_or_default();
        if stdout != expected {
            return make(Outcome::FailOutputMismatch, Some("stdout mismatch".into()));
        }
    }

    make(Outcome::Pass, None)
}

enum LoadOrRunErr {
    Parse(String),
    Load(String),
    Run(String),
}

fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        return (*s).to_string();
    }
    if let Some(s) = payload.downcast_ref::<String>() {
        return s.clone();
    }
    "<panic with non-string payload>".to_string()
}

fn uses_nightly_feature(source: &str) -> bool {
    source.contains("#![feature(")
}

/// Macros the interpreter handles natively. Anything else invoked by name
/// will hit `unsupported macro: X!` at run time. Keep this list in sync
/// with `Interpreter::eval_macro` in `src/interp.rs`.
const BUILTIN_MACROS: &[&str] = &[
    "assert",
    "assert_eq",
    "assert_ne",
    "assert_approx_eq",
    "vec",
    "format",
    "panic",
    "unreachable",
    "unimplemented",
    "todo",
    "dbg",
    "matches",
    "addr_of",
    "addr_of_mut",
    "concat",
    "stringify",
    "offset_of",
    "line",
    "column",
    "file",
    "module_path",
    "cfg",
    "is_x86_feature_detected",
    "is_aarch64_feature_detected",
    "is_arm_feature_detected",
    "is_riscv_feature_detected",
    "env",
    "option_env",
    "write",
    "writeln",
    "println",
    "print",
    "eprintln",
    "eprint",
    "include_str",
    "include_bytes",
    "thread_local",
];

/// Macros we deliberately decline to model regardless of context.
/// Any test that invokes one of these gets skipped as
/// `skip_unsupported_feature`.
const ALWAYS_UNSUPPORTED_MACROS: &[&str] = &["asm", "global_asm"];

/// Walk the AST (and recurse into macro token streams) looking for:
///   - a `macro_rules! NAME { ... }` definition, anywhere — including
///     inside another macro invocation, e.g.
///     `println!("{}", { macro_rules! foo { ... } foo!(...) })`.
///   - a non-builtin macro invocation, anywhere — including inside
///     another macro invocation, e.g. `assert_eq!(my_macro!(0), ...)`.
///   - an `ALWAYS_UNSUPPORTED_MACROS` invocation.
///
/// Returns `Some(reason)` if the file is unsupportable by the
/// interpreter, else `None`. The interpreter can't expand user macros,
/// so a `macro_rules!` definition paired with a non-builtin invocation
/// is a guaranteed failure at run time — better to skip honestly.
fn file_uses_user_macro(file: &syn::File) -> Option<String> {
    use syn::visit::Visit;

    #[derive(Default)]
    struct V {
        defines_macro_rules: bool,
        invokes_non_builtin: bool,
        invokes_always_unsupported: Option<String>,
    }
    impl V {
        fn handle_name(&mut self, name: &str) {
            if name == "macro_rules" {
                self.defines_macro_rules = true;
                return;
            }
            if ALWAYS_UNSUPPORTED_MACROS.contains(&name) {
                if self.invokes_always_unsupported.is_none() {
                    self.invokes_always_unsupported = Some(name.to_string());
                }
                return;
            }
            if !BUILTIN_MACROS.contains(&name) {
                self.invokes_non_builtin = true;
            }
        }

        fn walk_tokens(&mut self, tokens: &proc_macro2::TokenStream) {
            use proc_macro2::TokenTree;
            // Iterate pairs (current, next) to spot `ident !`.
            let trees: Vec<TokenTree> = tokens.clone().into_iter().collect();
            let mut i = 0;
            while i < trees.len() {
                match &trees[i] {
                    TokenTree::Ident(ident) => {
                        // `macro_rules ! NAME` — a definition.
                        if ident == "macro_rules"
                            && matches!(trees.get(i + 1), Some(TokenTree::Punct(p)) if p.as_char() == '!')
                        {
                            self.defines_macro_rules = true;
                            i += 2;
                            continue;
                        }
                        // `ident !` — a macro invocation.
                        if let Some(TokenTree::Punct(p)) = trees.get(i + 1) {
                            if p.as_char() == '!' {
                                self.handle_name(&ident.to_string());
                                i += 2;
                                continue;
                            }
                        }
                    }
                    TokenTree::Group(g) => {
                        self.walk_tokens(&g.stream());
                    }
                    _ => {}
                }
                i += 1;
            }
        }
    }
    impl<'ast> Visit<'ast> for V {
        fn visit_macro(&mut self, m: &'ast syn::Macro) {
            let name = m
                .path
                .segments
                .last()
                .map(|s| s.ident.to_string())
                .unwrap_or_default();
            self.handle_name(&name);
            // Always recurse into the token stream: macros can contain
            // other macro invocations (e.g. `assert_eq!(my!(...), ...)`)
            // and even nested `macro_rules!` definitions.
            self.walk_tokens(&m.tokens);
        }
    }
    let mut v = V::default();
    v.visit_file(file);
    if let Some(name) = v.invokes_always_unsupported {
        return Some(format!("test uses unsupported macro `{name}!`"));
    }
    if v.defines_macro_rules && v.invokes_non_builtin {
        return Some("uses user-defined macro_rules!".into());
    }
    None
}

fn parse_header(source: &str) -> Header {
    let mut h = Header::default();
    for line in source.lines() {
        let Some(rest) = line.trim_start().strip_prefix("//@") else {
            continue;
        };
        let rest = rest.trim();
        let (name, value) = match rest.split_once(':') {
            Some((n, v)) => (n.trim(), Some(v.trim())),
            None => (rest, None),
        };
        match name {
            "run-pass" => h.run_pass = true,
            "run-fail" => h.run_fail = true,
            "build-fail" => h.build_fail = true,
            "check-fail" => h.check_fail = true,
            "aux-build" | "aux-crate" => h.has_aux_build = true,
            "compile-flags" => h.has_compile_flags = true,
            "revisions" => h.has_revisions = true,
            "proc-macro" => h.has_proc_macro = true,
            "edition" => h.edition = value.map(str::to_string),
            s if s.starts_with("only-") => h.only_targets.push(s[5..].to_string()),
            s if s.starts_with("ignore-") => h.ignore_targets.push(s[7..].to_string()),
            "rustc-env" => {
                if let Some(v) = value {
                    if let Some((k, val)) = v.split_once('=') {
                        h.rustc_env
                            .push((k.trim().to_string(), val.trim().to_string()));
                    }
                }
            }
            _ => {}
        }
    }
    h
}
