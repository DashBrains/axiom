//! The interface of `checked.rs` for release builds, where nothing is checked.
//! No type here has a size, and no function has code.

use core::marker::PhantomData;

use super::order::LockName;

pub(super) struct Place;

impl Place {
    pub(super) const fn of(_name: LockName) -> Self {
        Self
    }

    #[inline(always)]
    pub(super) const fn check(&self) {}

    #[inline(always)]
    pub(super) const fn hold(&self) -> Held<'_> {
        Held(PhantomData)
    }

    #[inline(always)]
    pub(super) const fn release(&self) {}
}

pub(super) struct Held<'a>(PhantomData<&'a Place>);

#[inline(always)]
pub(crate) const fn assert_no_lock(_point: &str) {}

#[must_use = "the handler ends for the checker when this is dropped"]
pub(crate) struct Handler;

#[inline(always)]
pub(crate) const fn enter_handler() -> Handler {
    Handler
}
