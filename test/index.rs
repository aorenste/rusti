fn main() {
    // Indexing a vec.
    let v = vec![10, 20, 30, 40];
    println!("v[0] = {}", v[0]);
    println!("v[2] = {}", v[2]);

    // Indexing an array.
    let arr = [100, 200, 300];
    println!("arr[1] = {}", arr[1]);

    // Index with a computed integer.
    let i = 1;
    println!("v[i] = {}", v[i]);

    // Vec::new builtin.
    let empty: Vec<i64> = Vec::new();
    println!("empty = {empty}");
}
