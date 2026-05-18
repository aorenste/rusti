fn main() {
    let x = 5;
    if x > 3 {
        println!("big");
    }

    if x < 3 {
        println!("small");
    } else {
        println!("not small");
    }

    // Else-if chain.
    let y = 10;
    if y < 5 {
        println!("low");
    } else if y < 15 {
        println!("mid");
    } else {
        println!("high");
    }

    // `if` as an expression returning a value.
    let label = if x > 0 { "positive" } else { "non-positive" };
    println!("label = {label}");
}
