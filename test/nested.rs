const GLOBAL: i64 = 100;

fn main() {
    // Top-level const accessible from any function.
    println!("GLOBAL = {GLOBAL}");

    // Nested fn.
    fn helper(x: i64) -> i64 {
        x * 2
    }
    println!("helper(5) = {}", helper(5));

    // Nested const.
    const LOCAL: i64 = 42;
    println!("LOCAL = {LOCAL}");

    // Nested struct (unit).
    struct Inner;
    let _i = Inner;
    println!("nested struct ok");

    // Nested struct (named-field).
    struct Point {
        x: i64,
        y: i64,
    }
    let p = Point { x: 1, y: 2 };
    println!("Point = ({}, {})", p.x, p.y);
}
