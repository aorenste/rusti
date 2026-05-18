fn main() {
    let x: Option<i64> = Some(5);
    if let Some(n) = x {
        println!("got {n}");
    } else {
        println!("nothing");
    }

    let y: Option<i64> = None;
    if let Some(n) = y {
        println!("got {n}");
    } else {
        println!("nothing");
    }

    // Nested with chained else-if-let.
    let z: Option<i64> = Some(42);
    if let Some(1) = z {
        println!("one");
    } else if let Some(n) = z {
        println!("got n = {n}");
    } else {
        println!("none");
    }

    // while let pops a stack until empty.
    let mut stack = vec![1, 2, 3, 4];
    while let Some(top) = stack.pop() {
        println!("popped {top}");
    }
    println!("done");
}
