//! Prints a file's annotation identity, to compare with the Python app's clip_key.
fn main() {
    for path in std::env::args().skip(1) {
        println!("{}", clipnest::library::clip_key(std::path::Path::new(&path)).unwrap_or_else(|e| e.to_string()));
    }
}
