struct Point {
    x: i64,
    y: i64,
}

fn main() {
    // Plain variable assignment.
    let mut x = 5;
    x = 10;
    println!("x = {x}");

    // Compound on variable.
    let mut a = 10;
    a += 5;
    a -= 2;
    a *= 3;
    a /= 4;
    a %= 7;
    println!("a = {a}");

    // Assign to struct fields.
    let mut p = Point { x: 1, y: 2 };
    p.x = 100;
    p.y += 10;
    println!("p = ({}, {})", p.x, p.y);

    // Assign to vec elements.
    let mut v = vec![10, 20, 30];
    v[1] = 200;
    v[2] += 5;
    println!("v = {v}");

    // While loop with counter (now that += works).
    let mut sum = 0;
    let mut i = 0;
    while i < 5 {
        sum += i;
        i += 1;
    }
    println!("sum = {sum}");

    // Deref assignment through Box.
    let mut b = Box::new(7);
    *b = 42;
    println!("b = {b}");
}
