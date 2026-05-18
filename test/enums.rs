// Stdlib enums (Option / Result) and a user-defined one.

fn first_even(v: Vec<i64>) -> Option<i64> {
    for x in v {
        if x % 2 == 0 {
            return Some(x);
        }
    }
    None
}

fn divide(a: i64, b: i64) -> Result<i64, &'static str> {
    if b == 0 {
        return Err("divide by zero");
    }
    Ok(a / b)
}

enum Shape {
    Circle(i64),
    Rectangle(i64, i64),
    Empty,
}

fn area(s: Shape) -> i64 {
    match s {
        Shape::Circle(r) => 3 * r * r,
        Shape::Rectangle(w, h) => w * h,
        Shape::Empty => 0,
    }
}

fn describe(o: Option<i64>) -> &'static str {
    match o {
        Some(_) => "some",
        None => "none",
    }
}

fn main() {
    println!("{:?}", first_even(vec![1, 3, 4, 5]));
    println!("{:?}", first_even(vec![1, 3, 5]));

    match divide(10, 2) {
        Ok(n) => println!("10/2 = {n}"),
        Err(e) => println!("err: {e}"),
    }
    match divide(10, 0) {
        Ok(n) => println!("10/0 = {n}"),
        Err(e) => println!("err: {e}"),
    }

    println!("circle area = {}", area(Shape::Circle(5)));
    println!("rect area = {}", area(Shape::Rectangle(3, 4)));
    println!("empty area = {}", area(Shape::Empty));

    println!("describe Some(7) = {}", describe(Some(7)));
    println!("describe None    = {}", describe(None));
}
