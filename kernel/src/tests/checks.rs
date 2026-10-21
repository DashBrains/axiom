//! The pass counter every QEMU case uses. `tools/test-serial.sh` matches its
//! `CASE: NAME ok` lines and the case's closing `test CASE: N checks passed`.

use core::fmt::Debug;

use crate::console::println;

/// Counts a case's passed checks and prints one line for each.
pub(super) struct Checks {
    case: &'static str,
    passed: u32,
}

impl Checks {
    pub(super) fn new(case: &'static str) -> Self {
        Self { case, passed: 0 }
    }

    /// Counts a check the caller already asserted.
    pub(super) fn pass(&mut self, name: &str) {
        self.passed += 1;
        println!("{}: {name} ok", self.case);
    }

    /// Starts the check `name`; [`Check::equals`] decides it.
    pub(super) fn check<'a>(&'a mut self, name: &'a str) -> Check<'a> {
        Check { checks: self, name }
    }

    pub(super) fn passed(&self) -> u32 {
        self.passed
    }

    /// Prints the closing line the harness waits for.
    pub(super) fn finish(self) {
        println!("test {}: {} checks passed", self.case, self.passed);
    }
}

/// A named check waiting for its observed and wanted values.
pub(super) struct Check<'a> {
    checks: &'a mut Checks,
    name: &'a str,
}

impl Check<'_> {
    /// Panics unless `got` equals `want`; otherwise counts the check.
    pub(super) fn equals<T: Debug + PartialEq>(self, got: T, want: T) {
        assert_eq!(got, want, "{}", self.name);
        self.checks.pass(self.name);
    }
}
