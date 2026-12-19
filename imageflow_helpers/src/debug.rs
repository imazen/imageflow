use crate::preludes::from_std::*;
use std::backtrace::Backtrace;
use std::panic;
use std::sync::Once;
use std::thread;

static CONDITIONAL_SET: Once = Once::new();
static SET_HOOK: Once = Once::new();

/// Returns true if `RUST_BACKTRACE=1`
pub fn backtraces_wanted() -> bool {
    if let Ok(val) = std::env::var("RUST_BACKTRACE") {
        val == "1"
    } else {
        false
    }
}

pub fn upgrade_panic_hook_once_if_backtraces_wanted() {
    CONDITIONAL_SET.call_once(|| {
        if backtraces_wanted() {
            set_panic_hook_once();
        }
    });
}

/// Only executes the first time it is called
pub fn set_panic_hook_once() {
    SET_HOOK.call_once(|| {
        set_panic_hook();
    });
}

fn set_panic_hook() {
    panic::set_hook(Box::new(|info| {
        let thread = thread::current();
        let thread = thread.name().unwrap_or("unnamed");

        let msg = match info.payload().downcast_ref::<&'static str>() {
            Some(s) => *s,
            None => match info.payload().downcast_ref::<String>() {
                Some(s) => &**s,
                None => "Box<Any>",
            },
        };

        match info.location() {
            Some(location) => {
                let _ = writeln!(
                    &mut std::io::stderr(),
                    "thread '{}' panicked at '{}': \n{}:{}:",
                    thread,
                    msg,
                    location.file(),
                    location.line()
                );
            }
            None => {
                let _ =
                    writeln!(&mut std::io::stderr(), "thread '{}' panicked at '{}'", thread, msg);
            }
        }

        let _ = writeln!(&mut std::io::stderr(), "{}", Backtrace::force_capture());
    }));
}
