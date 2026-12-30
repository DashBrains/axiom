//! Records whose content belongs to one processor architecture (ADR 0044).
//! Generic code treats them as opaque. Every target can build them, so that
//! host tools and host tests can read them.

pub mod x86_64;
