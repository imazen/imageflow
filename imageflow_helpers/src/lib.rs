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

// Only override the global allocator when `mimalloc` is explicitly enabled;
// otherwise leave Rust's default `System` allocator uninstalled so downstream
// binaries and leak-screening test harnesses can install their own allocator.
#[cfg(all(feature = "mimalloc", not(feature = "forbid-unsafe")))]
use mimalloc::MiMalloc;

#[cfg(all(feature = "mimalloc", not(feature = "forbid-unsafe")))]
#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

pub mod colors;
pub mod debug;
pub mod identifier_styles;
pub mod preludes;
#[cfg(feature = "process-testing")]
pub mod process_capture;
#[cfg(feature = "process-testing")]
pub mod process_testing;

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
    #[cfg(feature = "process-testing")]
    pub use chrono::prelude::Utc;
}

#[test]
fn test_file_macro_for_this_build() {
    assert!(file!().starts_with(env!("CARGO_PKG_NAME")))
}
