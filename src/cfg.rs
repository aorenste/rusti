use std::collections::HashSet;

use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{Attribute, Expr, Item, Meta, Stmt, Token};

pub struct CfgEnv {
    /// Bare-flag cfg names that are active (e.g. `unix`, `debug_assertions`).
    flags: HashSet<String>,
    /// Key/value cfgs that are active (e.g. `target_arch = "x86_64"`). A
    /// single name may have multiple values (e.g. `target_feature`).
    kv: Vec<(String, String)>,
}

impl CfgEnv {
    /// Approximation of rustc's default cfg for a host x86_64 Linux build.
    pub fn host_default() -> Self {
        let mut flags = HashSet::new();
        flags.insert("unix".into());
        flags.insert("debug_assertions".into());

        let kv = vec![
            ("target_arch".into(), "x86_64".into()),
            ("target_os".into(), "linux".into()),
            ("target_family".into(), "unix".into()),
            ("target_pointer_width".into(), "64".into()),
            ("target_endian".into(), "little".into()),
            ("target_env".into(), "gnu".into()),
            ("target_vendor".into(), "unknown".into()),
            ("panic".into(), "unwind".into()),
        ];

        Self { flags, kv }
    }

    fn has_flag(&self, name: &str) -> bool {
        self.flags.contains(name)
    }

    fn has_kv(&self, name: &str, value: &str) -> bool {
        self.kv.iter().any(|(n, v)| n == name && v == value)
    }
}

pub fn stmt_attrs(stmt: &Stmt) -> &[Attribute] {
    match stmt {
        Stmt::Local(l) => &l.attrs,
        Stmt::Item(i) => item_attrs(i),
        Stmt::Expr(e, _) => expr_attrs(e),
        Stmt::Macro(m) => &m.attrs,
    }
}

pub fn expr_attrs(e: &Expr) -> &[Attribute] {
    match e {
        Expr::Array(x) => &x.attrs,
        Expr::Assign(x) => &x.attrs,
        Expr::Async(x) => &x.attrs,
        Expr::Await(x) => &x.attrs,
        Expr::Binary(x) => &x.attrs,
        Expr::Block(x) => &x.attrs,
        Expr::Break(x) => &x.attrs,
        Expr::Call(x) => &x.attrs,
        Expr::Cast(x) => &x.attrs,
        Expr::Closure(x) => &x.attrs,
        Expr::Const(x) => &x.attrs,
        Expr::Continue(x) => &x.attrs,
        Expr::Field(x) => &x.attrs,
        Expr::ForLoop(x) => &x.attrs,
        Expr::Group(x) => &x.attrs,
        Expr::If(x) => &x.attrs,
        Expr::Index(x) => &x.attrs,
        Expr::Infer(x) => &x.attrs,
        Expr::Let(x) => &x.attrs,
        Expr::Lit(x) => &x.attrs,
        Expr::Loop(x) => &x.attrs,
        Expr::Macro(x) => &x.attrs,
        Expr::Match(x) => &x.attrs,
        Expr::MethodCall(x) => &x.attrs,
        Expr::Paren(x) => &x.attrs,
        Expr::Path(x) => &x.attrs,
        Expr::Range(x) => &x.attrs,
        Expr::RawAddr(x) => &x.attrs,
        Expr::Reference(x) => &x.attrs,
        Expr::Repeat(x) => &x.attrs,
        Expr::Return(x) => &x.attrs,
        Expr::Struct(x) => &x.attrs,
        Expr::Try(x) => &x.attrs,
        Expr::TryBlock(x) => &x.attrs,
        Expr::Tuple(x) => &x.attrs,
        Expr::Unary(x) => &x.attrs,
        Expr::Unsafe(x) => &x.attrs,
        Expr::While(x) => &x.attrs,
        Expr::Yield(x) => &x.attrs,
        _ => &[],
    }
}

pub fn item_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::TraitAlias(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

pub fn cfg_passes(attrs: &[Attribute], env: &CfgEnv) -> bool {
    attrs
        .iter()
        .filter(|a| a.path().is_ident("cfg"))
        .all(|a| eval_cfg_attr(a, env))
}

fn eval_cfg_attr(attr: &Attribute, env: &CfgEnv) -> bool {
    let Meta::List(list) = &attr.meta else {
        return true;
    };
    match list.parse_args::<CfgPredicate>() {
        Ok(predicate) => predicate.eval(env),
        Err(_) => true,
    }
}

/// The cfg predicate grammar:
///   predicate := bool_lit | ident | ident '=' str_lit | combinator '(' predicates ')'
///   combinator := 'all' | 'any' | 'not'
///
/// We can't reuse `syn::Meta` because it has no variant for `true`/`false`,
/// which `cfg(true)` / `cfg(false)` require.
enum CfgPredicate {
    Literal(bool),
    Flag(String),
    KeyValue(String, String),
    All(Vec<CfgPredicate>),
    Any(Vec<CfgPredicate>),
    Not(Box<CfgPredicate>),
}

impl CfgPredicate {
    fn eval(&self, env: &CfgEnv) -> bool {
        match self {
            CfgPredicate::Literal(b) => *b,
            CfgPredicate::Flag(name) => env.has_flag(name),
            CfgPredicate::KeyValue(k, v) => env.has_kv(k, v),
            CfgPredicate::All(ps) => ps.iter().all(|p| p.eval(env)),
            CfgPredicate::Any(ps) => ps.iter().any(|p| p.eval(env)),
            CfgPredicate::Not(p) => !p.eval(env),
        }
    }
}

impl Parse for CfgPredicate {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        if input.peek(syn::LitBool) {
            let lit: syn::LitBool = input.parse()?;
            return Ok(CfgPredicate::Literal(lit.value));
        }
        let ident: syn::Ident = input.parse()?;
        let name = ident.to_string();
        if input.peek(syn::token::Paren) {
            let content;
            syn::parenthesized!(content in input);
            let inner: Punctuated<CfgPredicate, Token![,]> =
                Punctuated::parse_terminated(&content)?;
            let mut children: Vec<CfgPredicate> = inner.into_iter().collect();
            match name.as_str() {
                "all" => Ok(CfgPredicate::All(children)),
                "any" => Ok(CfgPredicate::Any(children)),
                "not" => {
                    let first = children.drain(..).next().ok_or_else(|| {
                        syn::Error::new(ident.span(), "`not(...)` requires an argument")
                    })?;
                    Ok(CfgPredicate::Not(Box::new(first)))
                }
                other => Err(syn::Error::new(
                    ident.span(),
                    format!("unknown cfg combinator: {other}"),
                )),
            }
        } else if input.peek(Token![=]) {
            input.parse::<Token![=]>()?;
            let lit: syn::LitStr = input.parse()?;
            Ok(CfgPredicate::KeyValue(name, lit.value()))
        } else {
            Ok(CfgPredicate::Flag(name))
        }
    }
}
