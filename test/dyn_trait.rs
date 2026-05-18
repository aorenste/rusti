trait Speak {
    fn speak(&self);

    fn introduce(&self) {
        // Default method calling the required method via dispatch.
        self.speak();
    }
}

struct Dog;
struct Cat;

impl Speak for Dog {
    fn speak(&self) {
        println!("woof");
    }
}

impl Speak for Cat {
    fn speak(&self) {
        println!("meow");
    }
}

fn main() {
    // Heterogeneous Vec<Box<dyn Speak>>.
    let things: Vec<Box<dyn Speak>> = vec![Box::new(Dog), Box::new(Cat), Box::new(Dog)];
    for t in things {
        t.speak();
    }

    // &dyn Trait dispatch.
    let d = Dog;
    let r: &dyn Speak = &d;
    r.introduce();
}
