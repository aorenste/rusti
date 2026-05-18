fn main() {
    // Array literal.
    let a = [1, 2, 3];
    println!("a = {a}");

    // Repeat expression.
    let b = [0; 5];
    println!("b = {b}");

    // `vec![]` list form.
    let v = vec![10, 20, 30];
    println!("v = {v}");

    // `vec![v; n]` repeat form.
    let w = vec![7; 4];
    println!("w = {w}");

    // Empty.
    let e: Vec<i64> = vec![];
    println!("e = {e}");

    // Mixed element types via tuples — Vec<(i64, &str)>.
    let pairs = vec![(1, "one"), (2, "two")];
    println!("pairs = {pairs}");
}
