fn main() {
    println!("first: {}", first(3));
    println!("second: {}", second(0));
    println!("third: {}", third(-5));
    println!("bare: {}", bare());
}

fn first(x: i64) -> i64 {
    if x > 0 {
        return x * 2;
    }
    return 0;
}

fn second(x: i64) -> i64 {
    return x + 100;
}

fn third(x: i64) -> i64 {
    if x < 0 {
        return -x;
    }
    x
}

fn bare() -> i64 {
    // Verify `return` aborts the rest of the function body.
    if true {
        return 42;
    }
    panic!("should not reach here")
}
