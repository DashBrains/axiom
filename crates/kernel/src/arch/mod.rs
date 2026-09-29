//! Architecture boundary. Everything architecture-specific lives below here;
//! only x86_64 is supported.

mod x86_64;

pub use self::x86_64::halt_forever;
#[cfg(feature = "qemu-test")]
pub use self::x86_64::qemu;
pub use self::x86_64::serial;
