fn main() {
    let x = 5;
    let r = &x;
    println!("r = {r}");

    let y = &42;
    println!("y = {y}");

    say(&100);

    let mut m = 7;
    let rm = &mut m;
    println!("rm = {rm}");
}

fn say(n: &i64) {
    println!("n = {n}");
}
