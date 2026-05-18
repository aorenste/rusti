// Trait with one required method and one default method.

trait Greet {
    fn name(&self) -> &'static str;

    fn hello(&self) {
        println!("hello, {}!", self.name());
    }
}

struct Dog;
struct Cat;
struct Goose;

impl Greet for Dog {
    fn name(&self) -> &'static str {
        "Rex"
    }
}

impl Greet for Cat {
    fn name(&self) -> &'static str {
        "Whiskers"
    }

    // Overrides the default `hello`.
    fn hello(&self) {
        println!("hiss, says {}", self.name());
    }
}

impl Greet for Goose {
    fn name(&self) -> &'static str {
        "Honk"
    }
}

fn main() {
    Dog.hello();
    Cat.hello();
    Goose.hello();
}
