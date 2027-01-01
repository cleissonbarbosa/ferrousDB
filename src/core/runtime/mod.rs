//! Platform & runtime primitives: error types, statement clock and stop, OS file locks,
//! file permissions, log rotation, and statement audit log.

pub(crate) mod clock;
pub(crate) mod diagnostic;
pub(crate) mod error_handling;
pub(crate) mod lock;
pub(crate) mod log_rotation;
pub(crate) mod permissions;
pub(crate) mod stop;
pub(crate) mod write_ahead_log;
