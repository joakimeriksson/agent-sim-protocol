//! cosim-kernel as a library: the kernel binary (src/main.rs) and Rust nodes (src/bin) share
//! the JSON model, the layout-1 records and the ring.

pub mod codec;
pub mod fast;
pub mod json;
pub mod kernel;
pub mod transport;
pub mod util;
pub mod value;
pub mod yaml;
