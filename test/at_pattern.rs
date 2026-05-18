fn classify(x: i64) -> &'static str {
    match x {
        n @ 1..=10 => {
            let _ = n;
            "small"
        }
        n @ 11..=100 => {
            let _ = n;
            "medium"
        }
        _ => "other",
    }
}

fn main() {
    println!("{}", classify(5));
    println!("{}", classify(50));
    println!("{}", classify(500));

    // `name @ ..` in a slice pattern binds the middle as a sub-Vec.
    let v = vec![10, 20, 30, 40, 50];
    match v {
        [first, middle @ .., last] => {
            println!("first = {first}, last = {last}, middle = {middle}");
        }
        _ => println!("nope"),
    }

    // `@` in let
    let n @ 7 = 7;
    println!("let n@7 = {n}");
}
