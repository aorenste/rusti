fn main() {
    // `loop` with `break` returning a value.
    let r = loop {
        break 42;
    };
    println!("loop r = {r}");

    // `for` with `break`.
    for i in 0..10 {
        if i == 3 {
            break;
        }
        println!("for i = {i}");
    }

    // `for` with `continue`.
    for i in 0..5 {
        if i == 2 {
            continue;
        }
        println!("skip-2 i = {i}");
    }

    // `while` whose condition starts false.
    let x = 5;
    while x > 10 {
        println!("never");
    }
    println!("after while");

    // `return` from inside a `for` unwinds through the loop.
    println!("first even = {}", find_first_even());
}

fn find_first_even() -> i64 {
    for i in 1..100 {
        if i % 2 == 0 {
            return i;
        }
    }
    -1
}
