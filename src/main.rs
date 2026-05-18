use std::io;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};
use clap::Parser;
use rusti::interp::Interpreter;

#[derive(Parser)]
#[command(name = "rusti", about = "A toy Rust interpreter")]
struct Cli {
    /// Rust source files to interpret. `main` from one of them will be run.
    #[arg(required = true)]
    files: Vec<PathBuf>,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let mut interp = Interpreter::new();
    for path in &cli.files {
        let source = std::fs::read_to_string(path)
            .with_context(|| format!("reading {}", path.display()))?;
        let file = syn::parse_file(&source).map_err(|e| {
            let start = e.span().start();
            anyhow!(
                "{}:{}:{}: {}",
                path.display(),
                start.line,
                start.column + 1,
                e
            )
        })?;
        interp
            .load_with_path(file, Some(path))
            .map_err(|e| with_path(path, e))?;
    }
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    interp
        .run_main(&mut handle)
        .map_err(|e| with_path(cli.files.last().unwrap(), e))?;
    Ok(())
}

fn with_path(path: &PathBuf, e: rusti::interp::InterpError) -> anyhow::Error {
    if e.line > 0 {
        anyhow!("{}:{}:{}: {}", path.display(), e.line, e.column, e.message)
    } else {
        anyhow!("{}: {}", path.display(), e.message)
    }
}
