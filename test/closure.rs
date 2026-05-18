fn main() {
    // No args, no captures.
    let greet = || println!("hello from closure");
    greet();

    // One arg.
    let inc = |x: i64| x + 1;
    println!("inc(5) = {}", inc(5));

    // Two args, expression body.
    let add = |a, b| a + b;
    println!("add(3, 4) = {}", add(3, 4));

    // Capturing.
    let n = 10;
    let add_n = |x| x + n;
    println!("add_n(5) = {}", add_n(5));

    // Block body with `let` and tail expression.
    let f = |x: i64| -> i64 {
        let y = x * 2;
        y + 1
    };
    println!("f(7) = {}", f(7));

    // Capture in format string.
    let prefix = "hello";
    let say = |name| {
        println!("{prefix}, {name}");
    };
    say("world");
    say("rust");
}
