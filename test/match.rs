fn classify(n: i64) -> &'static str {
    match n {
        0 => "zero",
        1 => "one",
        2 | 3 | 4 => "small",
        _ => "other",
    }
}

fn pair_kind(p: (i64, i64)) -> &'static str {
    match p {
        (0, 0) => "origin",
        (_, 0) => "on x-axis",
        (0, _) => "on y-axis",
        _ => "elsewhere",
    }
}

fn classify_with_guard(n: i64) -> &'static str {
    match n {
        x if x < 0 => "negative",
        0 => "zero",
        x if x > 100 => "large",
        _ => "regular",
    }
}

struct Point {
    x: i64,
    y: i64,
}

fn point_kind(p: Point) -> &'static str {
    match p {
        Point { x: 0, y: 0 } => "origin",
        Point { y: 0, x } => {
            let _ = x;
            "x-axis"
        }
        Point { x: 0, y } => {
            let _ = y;
            "y-axis"
        }
        _ => "elsewhere",
    }
}

fn main() {
    println!("{}", classify(0));
    println!("{}", classify(1));
    println!("{}", classify(3));
    println!("{}", classify(99));

    println!("{}", pair_kind((0, 0)));
    println!("{}", pair_kind((5, 0)));
    println!("{}", pair_kind((0, 5)));
    println!("{}", pair_kind((3, 4)));

    println!("{}", classify_with_guard(-3));
    println!("{}", classify_with_guard(50));
    println!("{}", classify_with_guard(200));

    println!("{}", point_kind(Point { x: 0, y: 0 }));
    println!("{}", point_kind(Point { x: 5, y: 0 }));
    println!("{}", point_kind(Point { x: 0, y: 7 }));
    println!("{}", point_kind(Point { x: 3, y: 4 }));
}
