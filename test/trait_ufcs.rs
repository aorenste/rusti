// Two traits with the same method name on the same type.
// Bare `t.name()` should be ambiguous; UFCS picks one.

trait Greet {
    fn name(&self) -> &'static str;
}

trait Farewell {
    fn name(&self) -> &'static str;
}

struct Thing;

impl Greet for Thing {
    fn name(&self) -> &'static str {
        "hello-name"
    }
}

impl Farewell for Thing {
    fn name(&self) -> &'static str {
        "bye-name"
    }
}

fn main() {
    let t = Thing;
    println!("greet: {}", <Thing as Greet>::name(&t));
    println!("farewell: {}", <Thing as Farewell>::name(&t));

    // Same via the `Trait::method(receiver)` shape.
    println!("greet via Trait::method: {}", Greet::name(&t));
}
