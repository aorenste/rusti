fn main() {
    // Vec::iter / into_iter — just iterate the elements.
    let v = vec![1, 2, 3];
    for x in v.iter() {
        println!("iter: {x}");
    }
    let w = vec![10, 20];
    for x in w.into_iter() {
        println!("into_iter: {x}");
    }

    // HashMap::iter — yields (k, v) tuples.
    let mut m = HashMap::new();
    m.insert("a", 1);
    m.insert("b", 2);

    for (k, v) in m.iter() {
        println!("entry: {k} -> {v}");
    }

    // HashMap::keys / values
    for k in m.keys() {
        println!("key: {k}");
    }
    for v in m.values() {
        println!("val: {v}");
    }
}
