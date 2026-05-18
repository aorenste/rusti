fn main() {
    let mut m = HashMap::new();
    m.insert("a", 1);
    m.insert("b", 2);
    m.insert("c", 3);

    println!("len = {}", m.len());

    if m.contains_key("b") {
        println!("has b");
    }
    if !m.contains_key("z") {
        println!("no z");
    }

    match m.get("a") {
        Some(v) => println!("a = {v}"),
        None => println!("missing"),
    }

    // Replace.
    m.insert("a", 100);
    match m.get("a") {
        Some(v) => println!("a after replace = {v}"),
        None => println!("missing"),
    }

    // remove
    match m.remove("b") {
        Some(v) => println!("removed b = {v}"),
        None => println!("no b to remove"),
    }
    println!("len after = {}", m.len());
}
