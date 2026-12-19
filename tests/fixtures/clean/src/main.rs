//! Counts the words on standard input.

mod count;

use std::cell::Cell;
use std::io::Read;

thread_local! {
    static CALLS: Cell<u32> = const { Cell::new(0) };
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
#[repr(C)]
struct Entry {
    word: String,
    count: usize,
}

#[repr(u8)]
enum Mode {
    Plain = 0,
    Loud = 1,
}

fn main() {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text).unwrap();
    CALLS.with(|calls| calls.set(calls.get() + 1));
    let mode = if cfg!(feature = "loud") { Mode::Loud } else { Mode::Plain };
    for (word, count) in count::count(&text) {
        let entry = Entry { word, count };
        match mode {
            Mode::Loud => println!("{}: {}!", entry.word, entry.count),
            Mode::Plain => println!("{}: {}", entry.word, entry.count),
        }
    }
}
