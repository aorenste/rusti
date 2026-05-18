fn classify(n: i64) -> &'static str {
    match n {
        0 => "zero",
        1..=9 => "small",
        10..=99 => "medium",
        100..=999 => "big",
        _ => "huge",
    }
}

fn shape(v: Vec<i64>) -> &'static str {
    match v {
        [] => "empty",
        [_] => "one",
        [_, _] => "two",
        [_, _, ..] => "many",
    }
}

fn first_last(v: Vec<i64>) -> (i64, i64) {
    match v {
        [a, .., z] => (a, z),
        [only] => (only, only),
        _ => (0, 0),
    }
}

fn main() {
    println!("{}", classify(0));
    println!("{}", classify(5));
    println!("{}", classify(50));
    println!("{}", classify(500));
    println!("{}", classify(5000));

    // Reference patterns: `&n` peels off our pass-through ref.
    let x = 5;
    let r = &x;
    match r {
        &n => println!("ref pat n = {n}"),
    }

    // Destructuring `let &y = ...`.
    let &y = &42;
    println!("let &y = {y}");

    println!("{}", shape(vec![]));
    println!("{}", shape(vec![10]));
    println!("{}", shape(vec![10, 20]));
    println!("{}", shape(vec![10, 20, 30, 40]));

    let (f, l) = first_last(vec![100, 200, 300, 400]);
    println!("first/last = ({f}, {l})");
}
