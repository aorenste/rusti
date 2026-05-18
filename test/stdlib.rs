fn main() {
    // Universal to_string via Display.
    let n = 42;
    let s = n.to_string();
    println!("s = {s}");

    let pi = "hello";
    let ps = pi.to_string();
    println!("ps = {ps}");

    // format! macro
    let f = format!("x = {}, y = {}", 10, 20);
    println!("f = {f}");
    let g = format!("named: {n}");
    println!("g = {g}");

    // Vec::push / .len / .is_empty
    let mut v = vec![1, 2, 3];
    v.push(4);
    v.push(5);
    println!("v = {v}");
    println!("len = {}", v.len());
    println!("empty = {}", v.is_empty());

    let e: Vec<i64> = Vec::new();
    println!("e.empty = {}", e.is_empty());
}
