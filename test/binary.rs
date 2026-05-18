fn main() {
    // Arithmetic.
    let a = 3;
    let b = 4;
    let sum = a + b;
    let diff = a - b;
    let prod = a * b;
    let quot = b / a;
    let rem = b % a;
    println!("sum={sum} diff={diff} prod={prod} quot={quot} rem={rem}");

    // Comparison.
    let eq = a == b;
    let lt = a < b;
    let ge = b >= a;
    println!("eq={eq} lt={lt} ge={ge}");

    // Logical with short-circuit.
    let t = true;
    let f = false;
    let and = t && f;
    let or = t || f;
    let not_eq = t != f;
    println!("and={and} or={or} not_eq={not_eq}");

    // Bitwise.
    let x = 12;
    let y = 10;
    let band = x & y;
    let bor = x | y;
    let bxor = x ^ y;
    let shl = x << 2;
    let shr = x >> 1;
    println!("band={band} bor={bor} bxor={bxor} shl={shl} shr={shr}");
}
