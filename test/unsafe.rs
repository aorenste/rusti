fn main() {
    // Unsafe as an expression block.
    let x = unsafe { 5 };
    println!("x = {x}");

    // Unsafe block with side effects.
    unsafe {
        println!("inside unsafe");
    }

    // Unsafe with internal lets.
    let y = unsafe {
        let a = 1;
        let b = 2;
        a + b
    };
    println!("y = {y}");
}
