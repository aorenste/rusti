fn main() {
    let x = 5;
    let neg = -x;
    let nx = !x; // bitwise not: !5 == -6
    println!("neg={neg} nx={nx}");

    let t = true;
    let nt = !t;
    println!("nt={nt}");

    // Deref through a "reference" (we model refs as pass-through).
    let r = &42;
    let d = *r;
    println!("d={d}");

    // Deref through a Box.
    let b = Box::new(7);
    let db = *b;
    println!("db={db}");
}
