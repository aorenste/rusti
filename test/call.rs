fn main() {
    say(1);
    say(2);
    greet();
}

fn say(n: i64) {
    println!("n = {n}");
}

fn greet() {
    println!("hello from greet");
}
