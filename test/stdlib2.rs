fn main() {
    // Cell
    let c = Cell::new(5);
    let a = c.get();
    c.set(10);
    let b = c.get();
    println!("cell: a={a} b={b}");

    // RefCell
    let r = RefCell::new(7);
    println!("refcell borrow: {}", r.borrow());
    r.set(70);
    println!("refcell after: {}", r.get());

    // channel
    let pair = channel();
    let tx = pair.0;
    let rx = pair.1;
    tx.send(1);
    tx.send(2);
    match rx.recv() {
        Ok(v) => println!("recv: {v}"),
        Err(_) => println!("none"),
    }
    match rx.recv() {
        Ok(v) => println!("recv: {v}"),
        Err(_) => println!("none"),
    }
    match rx.try_recv() {
        Ok(v) => println!("recv: {v}"),
        Err(_) => println!("empty (as expected)"),
    }

    // thread::spawn — runs sync, join returns Ok(value)
    let handle = thread::spawn(|| 42);
    match handle.join() {
        Ok(v) => println!("thread: {v}"),
        Err(_) => println!("err"),
    }

    // env::args
    for a in env::args() {
        println!("arg: {a}");
    }
}
