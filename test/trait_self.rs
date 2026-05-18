struct Point {
    x: i64,
    y: i64,
}

impl Point {
    fn origin() -> Self {
        Self { x: 0, y: 0 }
    }

    fn moved(&self, dx: i64, dy: i64) -> Self {
        Self {
            x: self.x + dx,
            y: self.y + dy,
        }
    }
}

trait Build {
    fn build() -> Self;
}

impl Build for Point {
    fn build() -> Self {
        Self { x: 1, y: 2 }
    }
}

fn main() {
    let p = Point::origin();
    println!("origin = ({}, {})", p.x, p.y);

    let m = p.moved(3, 4);
    println!("moved = ({}, {})", m.x, m.y);

    let b = <Point as Build>::build();
    println!("build = ({}, {})", b.x, b.y);
}
