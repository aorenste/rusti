struct Point {
    x: i64,
    y: i64,
}

impl Point {
    const ORIGIN_X: i64 = 0;
}

trait HasZero {
    const ZERO: i64;
    const TWICE_ZERO: i64 = Self::ZERO + Self::ZERO;
}

impl HasZero for Point {
    const ZERO: i64 = 0;
}

trait NamedDefault {
    const TAG: &'static str = "default";
}

impl NamedDefault for Point {}

fn main() {
    println!("inherent: {}", Point::ORIGIN_X);
    println!("trait impl: {}", <Point as HasZero>::ZERO);
    println!("trait default uses Self: {}", <Point as HasZero>::TWICE_ZERO);
    println!("trait default const: {}", <Point as NamedDefault>::TAG);
}
