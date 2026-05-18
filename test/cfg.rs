#[cfg(target_arch = "x86_64")]
fn main() {
    println!("x86_64 branch");
}

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    println!("other branch");
}

#[cfg(all(unix, target_pointer_width = "64"))]
fn unused_helper() {}

#[cfg(any(windows, target_os = "darwin"))]
fn main() {
    println!("should not be picked");
}
