fn main() {
    // Identity-ish: i64 to other widths.
    let x: i64 = 300;
    let y = x as i32;
    println!("y = {y}");

    // Truncation: 300 mod 256 = 44.
    let z = x as i8;
    println!("z = {z}");
    let u = x as u8;
    println!("u = {u}");

    // Sign reinterpretation: -1 as u32 = 0xFFFFFFFF.
    let n: i64 = -1;
    let nu = n as u32;
    println!("nu = {nu}");

    // Bool to int.
    let bi = true as i32;
    let f = false as i64;
    println!("bi = {bi} f = {f}");

    // usize / isize on 64-bit are identity.
    let a = 12345_i64;
    println!("as usize = {} as isize = {}", a as usize, a as isize);
}
