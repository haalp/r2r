use core::arch::x86_64::_mm_pause;
use std::io::*;
use std::process::Command;

static mut COUNTER: u32 = 0;

union Bits {
    int: u32,
    float: f32,
}

#[repr(packed)]
struct Header {
    tag: u8,
    len: u32,
}

#[repr(C)]
enum Kind {
    A,
    B,
}

#[derive(Debug, serde::Serialize, Deserialize)]
struct Config {
    name: String,
}

#[tokio::main]
async fn start() {}

#[cfg(target_os = "windows")]
fn only_windows() {}

#[cfg(all(target_arch = "x86_64", target_feature = "avx2"))]
fn fast() {}

extern "system" {
    fn GetTickCount() -> u32;
}

extern "C" {
    static errno: i32;
}

struct Buffer(Vec<u8>);

impl Clone for Buffer {
    fn clone(&self) -> Self {
        Buffer(self.0.clone())
    }
    fn clone_from(&mut self, source: &Self) {
        self.0.clone_from(&source.0);
    }
}

const LOGO: &[u8] = include_bytes!("logo.bin");

pub fn run(gen: u32) -> u32 {
    unsafe {
        core::arch::asm!("nop");
        COUNTER += gen;
        COUNTER
    }
}

pub fn spawn() {
    let _ = Command::new("ls").status();
}
