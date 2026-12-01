//! PC side of USB Mirror.
//!
//! - [`usbmux`]: talks to Apple's USB multiplexing service to open a TCP
//!   tunnel to a port on the iPad.
//! - [`proto`]: the message format the iPad's broadcast extension speaks
//!   (see `docs/PROTOCOL.md`).

pub mod audio;
pub mod client;
pub mod proto;
pub mod usbmux;
