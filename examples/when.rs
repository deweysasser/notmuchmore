//! Prints the range of each date expression on standard input. Used by
//! tests/diff/datefuzz.py.
fn main() {
    let now = jiff::ZonedDateTime::now();
    for line in std::io::stdin().lines().map_while(Result::ok) {
        match notmuchmore::when::range(&line, &now) {
            Ok((a, b)) => println!("{a} {b}"),
            Err(_) => println!("bad"),
        }
    }
}
