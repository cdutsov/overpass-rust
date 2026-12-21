//! Rust reimplementation of the Overpass API.

/// A progress line on stderr. Unlike `eprintln!` it survives a closed stderr,
/// which must not stop an import half way.
#[macro_export]
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

pub mod bulk;
pub mod bulk_history;
pub mod exec;
pub mod geo;
pub mod import;
pub mod migrate;
pub mod model;
pub mod output;
pub mod ql;
pub mod replicate;
pub mod server;
pub mod sorter;
pub mod spool;
pub mod store;
pub mod update;
