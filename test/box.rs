struct Point {
    x: i64,
    y: i64,
}

fn main() {
    let b = Box::new(5);
    println!("b = {b}");

    let bs = Box::new("hello");
    println!("bs = {bs}");

    // Auto-deref on field access of Box<Struct>.
    let p = Box::new(Point { x: 10, y: 20 });
    println!("p.x = {}, p.y = {}", p.x, p.y);
}
