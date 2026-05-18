fn main() {
    assert_eq!(1, 1);
    assert_eq!("foo", "foo");
    let x = 42;
    assert_eq!(x, 42);
    assert_ne!(1, 2);
    assert!(true);
    println!("all asserts passed");
}
