fn main() {
    let imax = i32::MAX;
    let imin = i32::MIN;
    println!("i32::MAX = {imax}");
    println!("i32::MIN = {imin}");

    let lmax = i64::MAX;
    let lmin = i64::MIN;
    println!("i64::MAX = {lmax}");
    println!("i64::MIN = {lmin}");

    let umax = u32::MAX;
    let bmin = i8::MIN;
    let bmax = u8::MAX;
    println!("u32::MAX = {umax}");
    println!("i8::MIN = {bmin}, u8::MAX = {bmax}");

    // Using constants in expressions.
    let near = i32::MAX - 10;
    println!("near = {near}");
}
