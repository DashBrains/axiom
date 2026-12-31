//! Disk inputs and placement for Linux fixture cases.

use alloc::vec::Vec;
use linux_recipe::{FixtureRecipe, MAX_RECIPE_BYTES};
use user_runtime::OwnedHandle;
use user_runtime::abi::AxiomError;

use crate::{MAX_FILE, read_from};

/// The disk files and process placement for one test run.
#[derive(Clone, Copy)]
pub struct Fixture {
    program: &'static str,
    recipe: &'static str,
    pub case: &'static str,
    pub bias: u64,
}

impl Fixture {
    /// Select an applet or owned probe case from the kernel test's start argument.
    pub fn for_mode(mode: &'static [u8]) -> Option<Self> {
        let case = core::str::from_utf8(mode).ok()?;
        match case {
            "echo" | "ls" | "cat" | "missing" => Some(Self {
                program: "disk/busybox",
                recipe: "disk/applets.recipe",
                case,
                bias: 0,
            }),
            "startup-low" | "startup-high" => Some(Self {
                program: "disk/startup",
                recipe: "disk/startup.recipe",
                case,
                bias: if case == "startup-low" {
                    0x40_0000
                } else {
                    0x80_0000
                },
            }),
            "io-files" | "io-partial" | "io-memory" | "io-fault" => Some(Self {
                program: "disk/io-probe",
                recipe: "disk/io.recipe",
                case,
                bias: 0,
            }),
            _ => None,
        }
    }

    /// Read and parse the bounded fixture recipe from the disk.
    ///
    /// # Errors
    ///
    /// Returns a native read or allocation error, or `InvalidImage` for
    /// invalid recipe bytes or a missing selected case.
    pub fn recipe(self, root: &OwnedHandle) -> Result<FixtureRecipe, AxiomError> {
        let bytes = read_from(root, self.recipe, MAX_RECIPE_BYTES as u64)?;
        let recipe = FixtureRecipe::parse(&bytes).map_err(|_| AxiomError::InvalidImage)?;
        if !recipe.cases.iter().any(|case| case.id == self.case) {
            return Err(AxiomError::InvalidImage);
        }

        Ok(recipe)
    }

    /// Read the selected executable from the disk.
    ///
    /// # Errors
    ///
    /// Returns a native read or allocation error, or `InvalidImage` for an
    /// empty or oversized executable or if it changes size while being read.
    pub fn read_program(self, root: &OwnedHandle) -> Result<Vec<u8>, AxiomError> {
        read_from(root, self.program, MAX_FILE)
    }
}
