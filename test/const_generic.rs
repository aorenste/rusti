struct Foo<const N: usize = 3>;

impl<const N: usize> Foo<N> {
    fn get(&self) -> usize {
        N
    }
}

impl Foo {
    fn default_one() -> Self {
        Foo
    }
}

fn main() {
    let a = Foo::<5>;
    let b = Foo::<7>;
    let c = Foo::default_one();

    println!("a.get() = {}", a.get());
    println!("b.get() = {}", b.get());
    println!("c.get() = {}", c.get());

    assert_eq!(a.get(), 5);
    assert_eq!(b.get(), 7);
    assert_eq!(c.get(), 3);
    println!("ok");
}
