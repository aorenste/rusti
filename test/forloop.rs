fn main() {
    // Half-open range.
    for i in 0..5 {
        println!("i={i}");
    }

    // Inclusive range.
    for i in 1..=3 {
        println!("inc={i}");
    }

    // Iterate over a vec.
    let v = vec![10, 20, 30];
    for x in v {
        println!("x={x}");
    }

    // Destructuring pattern in for-binding.
    let pairs = vec![(1, "a"), (2, "b"), (3, "c")];
    for (n, s) in pairs {
        println!("{n}: {s}");
    }

    // Range as a value passed in.
    let r = 0..3;
    for i in r {
        println!("r={i}");
    }

    // Body affects outer state via let in the iteration scope.
    let mut total = 0;
    for i in 1..=4 {
        let added = total + i;
        let _ = added;
    }
    let _ = total;
}
