#![forbid(unsafe_code)]
// `error_chain!` can recurse deeply
#![recursion_limit = "1024"]

//hexadecimal colors aren't numbers
//#![cfg_attr(feature = "cargo-clippy", allow(unreadable_literal))]

//
//use std::heap::{Alloc, System, Layout, AllocErr};
//
//struct MyAllocator;
//
//unsafe impl<'a> Alloc for &'a MyAllocator {
//    unsafe fn alloc(&mut self, layout: Layout) -> Result<*mut u8, AllocErr> {
//        System.alloc(layout)
//    }
//
//    unsafe fn dealloc(&mut self, ptr: *mut u8, layout: Layout) {
//        System.dealloc(ptr, layout)
//    }
//}

#[cfg(any(not(feature = "mimalloc"), feature = "forbid-unsafe"))]
use std::alloc::System;
#[cfg(any(not(feature = "mimalloc"), feature = "forbid-unsafe"))]
#[global_allocator]
static GLOBAL: System = System;

#[cfg(all(feature = "mimalloc", not(feature = "forbid-unsafe")))]
use mimalloc::MiMalloc;

#[cfg(all(feature = "mimalloc", not(feature = "forbid-unsafe")))]
#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

pub mod colors;
pub mod debug;
pub mod filesystem;
pub mod hashing;
pub mod identifier_styles;
pub mod preludes;
pub mod process_capture;
pub mod process_testing;
pub mod util;

pub mod timeywimey {
    pub fn time_bucket(seconds_per_bucket: u64, bucket_count: u64) -> u64 {
        ::std::time::SystemTime::now().duration_since(::std::time::UNIX_EPOCH).unwrap().as_secs()
            / seconds_per_bucket
            % bucket_count
    }

    pub fn precise_time_ns() -> u64 {
        use std::time::{SystemTime, UNIX_EPOCH};
        //TODO: consider if u64 is too small
        SystemTime::now().duration_since(UNIX_EPOCH).expect("Time went backwards").as_nanos() as u64
    }
    pub use chrono::prelude::Utc;
}

#[test]
fn test_file_macro_for_this_build() {
    assert!(file!().starts_with(env!("CARGO_PKG_NAME")))
}
