fn main() {
    // Float arithmetic & comparison
    let pi = 3.14;
    let two = 2.0;
    let area = pi * two * two;
    println!("pi = {pi}, area = {area}");

    if pi > 3.0 {
        println!("pi > 3.0");
    }

    let neg = -pi;
    println!("neg = {neg}");

    // Casts between int and float
    let x = 42;
    let f = x as f64;
    let g = 3.9_f64 as i64;
    println!("f = {f}, g = {g}");

    // Char
    let c = 'A';
    println!("c = {c}");
    let code = c as i64;
    println!("code = {code}");

    if c == 'A' {
        println!("is A");
    }
    if 'a' < 'b' {
        println!("ordered chars work");
    }

    // ByteStr — print via assert (no Display in real Rust either)
    let b: &[u8] = b"hi";
    let b2: &[u8] = b"hi";
    if b == b2 {
        println!("bytes match");
    }
}
