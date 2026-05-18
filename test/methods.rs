struct Point {
    x: i64,
    y: i64,
}

impl Point {
    fn new(x: i64, y: i64) -> Point {
        Point { x, y }
    }

    fn show(&self) {
        println!("x = {}, y = {}", self.x, self.y);
    }

    fn smaller(&self) -> i64 {
        std::cmp::min(self.x, self.y)
    }
}

fn main() {
    let p = Point::new(3, 7);
    p.show();
    let s = p.smaller();
    println!("smaller = {s}");

    // Method dispatch through Box's auto-deref.
    let bp = Box::new(Point::new(10, 20));
    bp.show();
}
