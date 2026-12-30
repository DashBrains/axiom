//! Which function shows the boot screen.

use core::ops::Range;

use crate::Survey;

const CLASS_DISPLAY: u8 = 0x03;

/// The boot screen, and what the surveys say about the function behind it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Screen {
    range: Range<u64>,
    is_found: bool,
}

impl Screen {
    /// Looks among all functions for a BAR that holds the picture in `range`.
    pub fn find<'a>(range: Range<u64>, functions: impl IntoIterator<Item = &'a Survey>) -> Self {
        let is_found = functions
            .into_iter()
            .any(|survey| survey.bars.contain(&range));
        Self { range, is_found }
    }

    /// Whether the function can be the one behind the screen. If no BAR is
    /// known to hold the picture, that is every display function.
    pub fn can_be_shown_by(&self, survey: &Survey) -> bool {
        if self.is_found {
            survey.bars.contain(&self.range)
        } else {
            survey.function.class == CLASS_DISPLAY
        }
    }
}
