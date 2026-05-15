use std::collections::HashMap;
use std::fmt;
use std::io::{self, Write};

use proc_macro2::Span;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{Block, Expr, File, Item, ItemFn, Lit, Macro, Stmt, Token};

use crate::value::Value;

#[derive(Debug)]
pub struct InterpError {
    pub line: usize,
    pub column: usize,
    pub message: String,
}

impl InterpError {
    fn at(span: Span, message: impl Into<String>) -> Self {
        let start = span.start();
        Self {
            line: start.line,
            column: start.column + 1,
            message: message.into(),
        }
    }

    fn unlocated(message: impl Into<String>) -> Self {
        Self {
            line: 0,
            column: 0,
            message: message.into(),
        }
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

#[derive(Default)]
pub struct Interpreter {
    functions: HashMap<String, ItemFn>,
    /// Top-level items we recognize but don't yet interpret. Kept so that
    /// future features (struct construction, const lookup, etc.) can index
    /// into them without needing to re-parse the file.
    #[allow(dead_code)]
    other_items: Vec<Item>,
}

impl Interpreter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn load(&mut self, file: File) -> Result<()> {
        for item in file.items {
            match item {
                Item::Fn(f) => {
                    let name = f.sig.ident.to_string();
                    let span = f.sig.ident.span();
                    if self.functions.insert(name.clone(), f).is_some() {
                        return Err(InterpError::at(
                            span,
                            format!("duplicate function definition: {name}"),
                        ));
                    }
                }
                other => self.other_items.push(other),
            }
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
        };
        eval.eval_block(&main.block)?;
        Ok(())
    }
}

struct Eval<'a> {
    #[allow(dead_code)]
    functions: &'a HashMap<String, ItemFn>,
    out: &'a mut dyn Write,
}

impl<'a> Eval<'a> {
    fn eval_block(&mut self, block: &Block) -> Result<Value> {
        let mut last = Value::Unit;
        for stmt in &block.stmts {
            last = self.eval_stmt(stmt)?;
        }
        Ok(last)
    }

    fn eval_stmt(&mut self, stmt: &Stmt) -> Result<Value> {
        match stmt {
            Stmt::Expr(expr, semi) => {
                let v = self.eval_expr(expr)?;
                Ok(if semi.is_some() { Value::Unit } else { v })
            }
            Stmt::Macro(m) => {
                self.eval_macro(&m.mac)?;
                Ok(Value::Unit)
            }
            Stmt::Local(l) => Err(InterpError::at(
                l.span(),
                "`let` bindings are not yet supported",
            )),
            Stmt::Item(i) => Err(InterpError::at(
                i.span(),
                format!("nested item not yet supported: {}", item_kind(i)),
            )),
        }
    }

    fn eval_expr(&mut self, expr: &Expr) -> Result<Value> {
        match expr {
            Expr::Lit(lit) => self.eval_lit(&lit.lit),
            Expr::Macro(m) => self.eval_macro(&m.mac),
            Expr::Block(b) => self.eval_block(&b.block),
            Expr::Paren(p) => self.eval_expr(&p.expr),
            other => Err(InterpError::at(
                other.span(),
                format!("unsupported expression: {}", expr_kind(other)),
            )),
        }
    }

    fn eval_lit(&self, lit: &Lit) -> Result<Value> {
        match lit {
            Lit::Str(s) => Ok(Value::Str(s.value())),
            Lit::Int(i) => Ok(Value::Int(i.base10_parse()?)),
            Lit::Bool(b) => Ok(Value::Bool(b.value)),
            other => Err(InterpError::at(
                other.span(),
                format!("unsupported literal: {}", lit_kind(other)),
            )),
        }
    }

    fn eval_macro(&mut self, m: &Macro) -> Result<Value> {
        let name = m
            .path
            .segments
            .last()
            .map(|s| s.ident.to_string())
            .unwrap_or_default();

        match name.as_str() {
            "println" | "print" => {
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
                let formatted = format_args_str(m.span(), &fmt, &rest)?;
                if name == "println" {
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
}

fn format_args_str(span: Span, fmt: &str, args: &[Value]) -> Result<String> {
    let mut out = String::new();
    let mut chars = fmt.chars().peekable();
    let mut arg_idx = 0;
    while let Some(c) = chars.next() {
        match c {
            '{' => {
                if chars.peek() == Some(&'{') {
                    chars.next();
                    out.push('{');
                    continue;
                }
                while let Some(c) = chars.next() {
                    if c == '}' {
                        break;
                    }
                }
                let v = args.get(arg_idx).ok_or_else(|| {
                    InterpError::at(span, "not enough arguments for format string")
                })?;
                out.push_str(&v.to_string());
                arg_idx += 1;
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
