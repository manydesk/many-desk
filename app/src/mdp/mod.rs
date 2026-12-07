// MDP — ManyDesk's own protocol (QUIC over hole-punched UDP). See session.rs.
#[cfg(feature = "test-hooks")]
pub mod lab;
pub mod net;
pub mod session;
mod sim;
pub(crate) mod tls;
pub mod turn;

pub use session::{Media, Peer, Session};
