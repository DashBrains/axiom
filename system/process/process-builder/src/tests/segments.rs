extern crate std;

use std::cell::RefCell;
use std::rc::Rc;
use std::vec;
use std::vec::Vec;

use super::{CODE, DATA, ZERO, fixture};
use crate::Error;
use crate::segments::{Space, materialize};
use abi::AxiomError;
use abi::memory::{MapRequest, Permissions};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Call {
    Local,
    Allocate,
    Alias,
    Write,
    Unmap,
    Target,
}

type Backing = Rc<RefCell<Vec<u8>>>;

#[derive(Default)]
struct State {
    fail_at: Option<usize>,
    calls: Vec<Call>,
    handles: usize,
    alias: Option<Backing>,
    mappings: Vec<(u64, u32, Backing)>,
}

impl State {
    fn step(&mut self, call: Call) -> Result<(), AxiomError> {
        let index = self.calls.len();
        self.calls.push(call);
        if self.fail_at == Some(index) {
            return Err(AxiomError::OutOfMemory);
        }

        Ok(())
    }
}

struct TestSpace {
    state: Rc<RefCell<State>>,
    local: bool,
}

impl Drop for TestSpace {
    fn drop(&mut self) {
        let mut state = self.state.borrow_mut();
        if self.local {
            state.handles -= 1;
        } else {
            // The caller disposes of the unpublished child on any error.
            state.mappings.clear();
        }
    }
}

struct Object {
    backing: Backing,
    state: Rc<RefCell<State>>,
}

impl Drop for Object {
    fn drop(&mut self) {
        self.state.borrow_mut().handles -= 1;
    }
}

impl Space for TestSpace {
    type Object = Object;

    fn local(&self) -> Result<Self, AxiomError> {
        let mut state = self.state.borrow_mut();
        state.step(Call::Local)?;
        state.handles += 1;
        Ok(Self {
            state: self.state.clone(),
            local: true,
        })
    }

    fn allocate(&self, size: u64, _: Permissions) -> Result<Object, AxiomError> {
        let mut state = self.state.borrow_mut();
        state.step(Call::Allocate)?;
        state.handles += 1;
        let backing = Rc::new(RefCell::new(vec![0; usize::try_from(size).unwrap()]));
        Ok(Object {
            backing,
            state: self.state.clone(),
        })
    }

    fn map_object(&self, object: &Object, request: MapRequest) -> Result<u64, AxiomError> {
        let mut state = self.state.borrow_mut();
        assert!(state.alias.is_none());
        let MapRequest {
            length,
            address,
            permissions,
            maximum,
            ..
        } = request;
        assert_eq!(length, object.backing.borrow().len() as u64);
        assert_eq!(permissions, maximum);
        if self.local {
            state.step(Call::Alias)?;
            assert_eq!(address, 0);
            assert_eq!(permissions, Permissions::READ_WRITE.bits());
            state.alias = Some(object.backing.clone());
            return Ok(0x80_0000);
        }

        state.step(Call::Target)?;
        state
            .mappings
            .push((address, permissions, object.backing.clone()));
        Ok(address)
    }

    fn write_alias(
        &self,
        (address, length): (u64, usize),
        write: impl FnOnce(&mut [u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let mut state = self.state.borrow_mut();
        state.step(Call::Write)?;
        assert_eq!(address, 0x80_0000);
        let mut alias = state.alias.as_ref().unwrap().borrow_mut();
        assert_eq!(alias.len(), length);
        write(&mut alias)
    }

    fn remove_alias(&self, address: u64, size: u64) -> Result<(), AxiomError> {
        let mut state = self.state.borrow_mut();
        assert_eq!(address, 0x80_0000);
        // An exact alias needs no split or allocation in the kernel. Model
        // cancellation as teardown removing it even when unmap cannot return.
        assert_eq!(state.alias.take().unwrap().borrow().len() as u64, size);
        state.step(Call::Unmap)
    }
}

#[test]
fn mapper_copies_partial_pages_and_drops_aliases_and_handles_at_every_step() {
    let bytes = fixture();
    let image = crate::Image::new(&bytes).unwrap();
    let success = [
        Call::Local,
        Call::Allocate,
        Call::Alias,
        Call::Write,
        Call::Unmap,
        Call::Target,
        Call::Allocate,
        Call::Alias,
        Call::Write,
        Call::Unmap,
        Call::Target,
        Call::Allocate,
        Call::Target,
    ];

    for fail_at in (0..success.len()).map(Some).chain([None]) {
        let state = Rc::new(RefCell::new(State {
            fail_at,
            ..State::default()
        }));
        let target = TestSpace {
            state: state.clone(),
            local: false,
        };
        let result = materialize(&target, &bytes, image.load_plan().segments());
        {
            let state = state.borrow();
            assert_eq!(state.handles, 0, "{fail_at:?}");
            assert!(state.alias.is_none(), "{fail_at:?}");
            if let Some(step) = fail_at {
                assert_eq!(result, Err(AxiomError::OutOfMemory.into()));
                let mut expected = success[..=step].to_vec();
                if success[step] == Call::Write {
                    expected.push(Call::Unmap);
                }
                assert_eq!(state.calls, expected);
            } else {
                assert_eq!(result, Ok(()));
                assert_eq!(state.calls, success);
                for ((address, perms, data), (expected, expected_perms, offset, length)) in
                    state.mappings.iter().zip([
                        (CODE, Permissions::READ_EXECUTE, 3, 4096),
                        (DATA, Permissions::READ_WRITE, 0, 4096),
                        (ZERO, Permissions::READ, 0, 8192),
                    ])
                {
                    assert_eq!((*address, *perms), (expected, expected_perms.bits()));
                    let mut expected = vec![0; length];
                    if *address != ZERO {
                        expected[offset..offset + 3].copy_from_slice(&[0xab, 0xcd, 0xef]);
                    }
                    assert_eq!(*data.borrow(), expected);
                }
                assert_eq!(state.mappings.len(), 3);
            }
        }
        drop(target);
        assert!(state.borrow().mappings.is_empty());
    }
}
