fn main() {
    let small = std::cmp::min(3, 7);
    let big = std::cmp::max(3, 7);
    println!("min={small} max={big}");

    // Single-segment user fn still works alongside builtins.
    show(small, big);
}

fn show(a: i64, b: i64) {
    println!("show: a={a} b={b}");
}
