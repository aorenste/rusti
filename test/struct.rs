struct Point {
    x: i64,
    y: i64,
}

fn main() {
    let p = Point { x: 1, y: 2 };
    println!("p.x = {}, p.y = {}", p.x, p.y);

    // Field shorthand.
    let x = 10;
    let y = 20;
    let q = Point { x, y };
    println!("q.x = {}, q.y = {}", q.x, q.y);

    // Functional update syntax.
    let r = Point { x: 100, ..p };
    println!("r.x = {}, r.y = {}", r.x, r.y);
}
