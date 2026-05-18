use proc_macro2::Span;

use super::BuiltinTable;
use super::misc::{identity_one, identity_self, universal_to_string};
use crate::interp::{InterpError, Result};
use crate::value::Value;

fn unwrap_float(v: &Value, span: Span, name: &str) -> Result<f64> {
    match v {
        Value::Float(f) => Ok(*f),
        Value::Int(n) => Ok(*n as f64),
        other => Err(InterpError::at(span, format!("{name}: not a float, got {other}"))),
    }
}

fn float_is_nan(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Bool(unwrap_float(&receiver, span, "is_nan")?.is_nan()))
}

fn float_is_infinite(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Bool(unwrap_float(&receiver, span, "is_infinite")?.is_infinite()))
}

fn float_is_finite(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Bool(unwrap_float(&receiver, span, "is_finite")?.is_finite()))
}

fn float_is_normal(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Bool(unwrap_float(&receiver, span, "is_normal")?.is_normal()))
}

fn float_is_sign_positive(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Bool(unwrap_float(&receiver, span, "is_sign_positive")?.is_sign_positive()))
}

fn float_is_sign_negative(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Bool(unwrap_float(&receiver, span, "is_sign_negative")?.is_sign_negative()))
}

fn float_abs(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Float(unwrap_float(&receiver, span, "abs")?.abs()))
}

fn float_floor(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Float(unwrap_float(&receiver, span, "floor")?.floor()))
}

fn float_ceil(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Float(unwrap_float(&receiver, span, "ceil")?.ceil()))
}

fn float_round(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Float(unwrap_float(&receiver, span, "round")?.round()))
}

fn float_trunc(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Float(unwrap_float(&receiver, span, "trunc")?.trunc()))
}

fn float_fract(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Float(unwrap_float(&receiver, span, "fract")?.fract()))
}

fn float_sqrt(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Float(unwrap_float(&receiver, span, "sqrt")?.sqrt()))
}

fn float_min(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let a = unwrap_float(&receiver, span, "min")?;
    let b = unwrap_float(args.first().unwrap_or(&Value::Float(0.0)), span, "min")?;
    Ok(Value::Float(a.min(b)))
}

fn float_max(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let a = unwrap_float(&receiver, span, "max")?;
    let b = unwrap_float(args.first().unwrap_or(&Value::Float(0.0)), span, "max")?;
    Ok(Value::Float(a.max(b)))
}

fn float_powi(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let a = unwrap_float(&receiver, span, "powi")?;
    let b = match args.first() {
        Some(Value::Int(n)) => *n as i32,
        _ => 0,
    };
    Ok(Value::Float(a.powi(b)))
}

fn float_powf(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let a = unwrap_float(&receiver, span, "powf")?;
    let b = unwrap_float(args.first().unwrap_or(&Value::Float(0.0)), span, "powf")?;
    Ok(Value::Float(a.powf(b)))
}

fn float_ln(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Float(unwrap_float(&receiver, span, "ln")?.ln()))
}

fn float_log2(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Float(unwrap_float(&receiver, span, "log2")?.log2()))
}

fn float_log10(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Float(unwrap_float(&receiver, span, "log10")?.log10()))
}

fn float_exp(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Float(unwrap_float(&receiver, span, "exp")?.exp()))
}

fn float_exp2(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Float(unwrap_float(&receiver, span, "exp2")?.exp2()))
}

fn float_mul_add(receiver: Value, args: &[Value], span: Span) -> Result<Value> {
    let a = unwrap_float(&receiver, span, "mul_add")?;
    let b = args
        .first()
        .ok_or_else(|| InterpError::at(span, "mul_add: expected 2 arguments".to_string()))?;
    let c = args
        .get(1)
        .ok_or_else(|| InterpError::at(span, "mul_add: expected 2 arguments".to_string()))?;
    let b = unwrap_float(b, span, "mul_add")?;
    let c = unwrap_float(c, span, "mul_add")?;
    Ok(Value::Float(a.mul_add(b, c)))
}

fn float_sin(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Float(unwrap_float(&receiver, span, "sin")?.sin()))
}

fn float_cos(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Float(unwrap_float(&receiver, span, "cos")?.cos()))
}

fn float_tan(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Float(unwrap_float(&receiver, span, "tan")?.tan()))
}

fn float_to_bits(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    let f = unwrap_float(&receiver, span, "to_bits")?;
    Ok(Value::Int(f.to_bits() as i64))
}

fn f64_from_bits(args: &[Value], span: Span) -> Result<Value> {
    let n = match args.first() {
        Some(Value::Int(n)) => *n,
        _ => return Err(InterpError::at(span, "f64::from_bits: expected u64 arg".to_string())),
    };
    Ok(Value::Float(f64::from_bits(n as u64)))
}

fn f32_from_bits(args: &[Value], span: Span) -> Result<Value> {
    let n = match args.first() {
        Some(Value::Int(n)) => *n,
        _ => return Err(InterpError::at(span, "f32::from_bits: expected u32 arg".to_string())),
    };
    // We store all floats as f64; widen from f32::from_bits.
    Ok(Value::Float(f32::from_bits(n as u32) as f64))
}

fn float_signum(receiver: Value, _args: &[Value], span: Span) -> Result<Value> {
    Ok(Value::Float(unwrap_float(&receiver, span, "signum")?.signum()))
}

fn register_float_constants(t: &mut BuiltinTable) {
    let float_consts: &[(&str, f64)] = &[
        ("f64::NAN", f64::NAN),
        ("f64::INFINITY", f64::INFINITY),
        ("f64::NEG_INFINITY", f64::NEG_INFINITY),
        ("f64::EPSILON", f64::EPSILON),
        ("f64::MIN", f64::MIN),
        ("f64::MAX", f64::MAX),
        ("f64::MIN_POSITIVE", f64::MIN_POSITIVE),
        ("f64::MANTISSA_DIGITS", f64::MANTISSA_DIGITS as f64),
        ("f64::DIGITS", f64::DIGITS as f64),
        ("f64::RADIX", f64::RADIX as f64),
        ("f64::MIN_EXP", f64::MIN_EXP as f64),
        ("f64::MAX_EXP", f64::MAX_EXP as f64),
        ("f64::consts::PI", std::f64::consts::PI),
        ("f64::consts::E", std::f64::consts::E),
        ("f64::consts::TAU", std::f64::consts::TAU),
        ("f64::consts::SQRT_2", std::f64::consts::SQRT_2),
        ("f64::consts::LN_2", std::f64::consts::LN_2),
        ("f64::consts::LN_10", std::f64::consts::LN_10),
        ("f64::consts::LOG2_E", std::f64::consts::LOG2_E),
        ("f64::consts::LOG10_E", std::f64::consts::LOG10_E),
        ("f64::consts::LOG2_10", std::f64::consts::LOG2_10),
        ("f64::consts::LOG10_2", std::f64::consts::LOG10_2),
        ("f64::consts::FRAC_PI_2", std::f64::consts::FRAC_PI_2),
        ("f64::consts::FRAC_PI_3", std::f64::consts::FRAC_PI_3),
        ("f64::consts::FRAC_PI_4", std::f64::consts::FRAC_PI_4),
        ("f64::consts::FRAC_PI_6", std::f64::consts::FRAC_PI_6),
        ("f64::consts::FRAC_PI_8", std::f64::consts::FRAC_PI_8),
        ("f64::consts::FRAC_1_PI", std::f64::consts::FRAC_1_PI),
        ("f64::consts::FRAC_2_PI", std::f64::consts::FRAC_2_PI),
        ("f64::consts::FRAC_2_SQRT_PI", std::f64::consts::FRAC_2_SQRT_PI),
        ("f64::consts::FRAC_1_SQRT_2", std::f64::consts::FRAC_1_SQRT_2),
        ("std::f64::consts::PI", std::f64::consts::PI),
        ("std::f64::consts::E", std::f64::consts::E),
        ("std::f64::consts::TAU", std::f64::consts::TAU),
        ("std::f64::consts::LOG2_E", std::f64::consts::LOG2_E),
        ("std::f64::consts::LOG10_E", std::f64::consts::LOG10_E),
        ("std::f64::MANTISSA_DIGITS", f64::MANTISSA_DIGITS as f64),
        ("std::f64::DIGITS", f64::DIGITS as f64),
        ("f32::NAN", f64::NAN),
        ("f32::INFINITY", f64::INFINITY),
        ("f32::NEG_INFINITY", f64::NEG_INFINITY),
        ("f32::EPSILON", f32::EPSILON as f64),
        ("f32::MIN", f32::MIN as f64),
        ("f32::MAX", f32::MAX as f64),
        ("f32::MANTISSA_DIGITS", f32::MANTISSA_DIGITS as f64),
        ("f32::DIGITS", f32::DIGITS as f64),
        ("f32::consts::PI", std::f32::consts::PI as f64),
        ("f32::consts::E", std::f32::consts::E as f64),
        ("f32::consts::LOG2_E", std::f32::consts::LOG2_E as f64),
        ("f32::consts::LOG10_E", std::f32::consts::LOG10_E as f64),
        ("f32::consts::LN_2", std::f32::consts::LN_2 as f64),
        ("f32::consts::LN_10", std::f32::consts::LN_10 as f64),
        ("std::f32::consts::PI", std::f32::consts::PI as f64),
        ("std::f32::consts::E", std::f32::consts::E as f64),
    ];
    for (path, v) in float_consts {
        t.register_value(*path, Value::Float(*v));
    }
}

pub(super) fn register(t: &mut BuiltinTable) {
    register_float_constants(t);

    // f64::from / f32::from -> identity (we don't track type).
    t.register("f64::from", identity_one);
    t.register("f32::from", identity_one);
    t.register("f64::from_bits", f64_from_bits);
    t.register("std::f64::from_bits", f64_from_bits);
    t.register("core::f64::from_bits", f64_from_bits);
    t.register("f32::from_bits", f32_from_bits);
    t.register("std::f32::from_bits", f32_from_bits);
    t.register("core::f32::from_bits", f32_from_bits);

    t.register_method("f64", "is_nan", float_is_nan);
    t.register_method("f64", "is_infinite", float_is_infinite);
    t.register_method("f64", "is_finite", float_is_finite);
    t.register_method("f64", "is_normal", float_is_normal);
    t.register_method("f64", "is_sign_positive", float_is_sign_positive);
    t.register_method("f64", "is_sign_negative", float_is_sign_negative);
    t.register_method("f64", "abs", float_abs);
    t.register_method("f64", "floor", float_floor);
    t.register_method("f64", "ceil", float_ceil);
    t.register_method("f64", "round", float_round);
    t.register_method("f64", "trunc", float_trunc);
    t.register_method("f64", "fract", float_fract);
    t.register_method("f64", "sqrt", float_sqrt);
    t.register_method("f64", "min", float_min);
    t.register_method("f64", "max", float_max);
    t.register_method("f64", "powi", float_powi);
    t.register_method("f64", "powf", float_powf);
    t.register_method("f64", "ln", float_ln);
    t.register_method("f64", "log2", float_log2);
    t.register_method("f64", "log10", float_log10);
    t.register_method("f64", "exp", float_exp);
    t.register_method("f64", "exp2", float_exp2);
    t.register_method("f64", "mul_add", float_mul_add);
    t.register_method("f64", "sin", float_sin);
    t.register_method("f64", "cos", float_cos);
    t.register_method("f64", "tan", float_tan);
    t.register_method("f64", "to_bits", float_to_bits);
    t.register_method("f64", "signum", float_signum);
    t.register_method("f64", "clone", identity_self);
    t.register_method("f64", "to_string", universal_to_string);
}
