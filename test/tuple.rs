fn main() {
    let t = (1, 2, 3);
    println!("t = {t}");
    println!("t.0 = {}, t.1 = {}, t.2 = {}", t.0, t.1, t.2);

    // Destructuring let.
    let (a, b, c) = t;
    println!("a = {a}, b = {b}, c = {c}");

    // Singleton tuple.
    let s = (42,);
    println!("s = {s}");
    println!("s.0 = {}", s.0);

    // Mixed types.
    let pair = (10, "hello");
    let (n, str_) = pair;
    println!("n = {n}, str = {str_}");

    // Nested destructuring.
    let nested = ((1, 2), 3);
    let ((x, y), z) = nested;
    println!("x = {x}, y = {y}, z = {z}");

    // Wildcards in destructuring.
    let (_, only) = (99, 100);
    println!("only = {only}");
}
