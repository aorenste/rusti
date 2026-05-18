fn main() {
    // Plain naked let, assigned later.
    let x;
    x = 5;
    println!("x = {x}");

    // With type annotation.
    let y: i64;
    y = 7;
    println!("y = {y}");

    // Assigned across branches.
    let z;
    if true {
        z = 100;
    } else {
        z = 200;
    }
    println!("z = {z}");
}
