//! A proxy that makes the memory calls, for the `mem-*` cases.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::memory::{AddressSpaceInfo, MapRequest, MemoryInfo, Permissions, RegionInfo};
use abi::{AxiomError, Handle, Rights, syscall, user, version};

use crate::scheduler;
use crate::tests::hooks::Space;
use crate::tests::proxy::{DATA, PATH_A, Proxy};

pub(super) const PAGE: u64 = user::PAGE_SIZE;
/// Every right a memory object can have.
pub(super) const ALL: Rights = abi::memory::OBJECT_RIGHTS;
/// An object a program can read and write.
pub(super) const RW: Rights = Rights::READ.union(Rights::WRITE);
/// The maximum of a mapping that can get any mappable permissions.
#[cfg(feature = "thread-hooks")]
pub(super) const ANY: Permissions = match Permissions::from_bits(7) {
    Some(any) => any,
    None => panic!("three known permissions"),
};
/// A part of the window that nothing uses at the start.
pub(super) const FREE: u64 = user::WINDOW_START + 0x1000_0000;
/// Where requests and records go.
const RECORD: u64 = PATH_A;

/// A program built for this ABI version, and a handle to its address space.
pub(super) struct Client {
    pub(super) proxy: Proxy,
    pub(super) space: Handle,
}

impl Client {
    pub(super) fn new(grants: &[(Handle, Rights)]) -> (Self, alloc::vec::Vec<Handle>) {
        let (mut proxy, handles) = Proxy::for_version(version::CURRENT, grants);
        let space = proxy
            .call(syscall::ADDRESS_SPACE_SELF, [0; 5])
            .map(handle)
            .expect("address space handle");
        (Self { proxy, space }, handles)
    }

    /// The address space as the kernel sees it.
    pub(super) fn hooks(&self) -> Space {
        self.proxy.space()
    }

    pub(super) fn create(&mut self, size: u64, rights: Rights) -> Result<Handle, AxiomError> {
        self.proxy
            .call(
                syscall::MEMORY_CREATE,
                [size, u64::from(rights.bits()), 0, 0, 0],
            )
            .map(handle)
    }

    pub(super) fn info(&mut self, object: Handle) -> Result<MemoryInfo, AxiomError> {
        self.proxy
            .call(syscall::MEMORY_INFO, [raw(object), RECORD, 0, 0, 0])?;
        Ok(MemoryInfo::decode(&self.record()))
    }

    pub(super) fn space_info(&mut self) -> Result<AddressSpaceInfo, AxiomError> {
        let (number, args) = self.space_info_args(RECORD);
        self.proxy.call(number, args)?;
        Ok(AddressSpaceInfo::decode(&self.record()))
    }

    /// The arguments of a call that writes a record at `address`.
    pub(super) fn space_info_args(&self, address: u64) -> (u64, [u64; 5]) {
        (
            syscall::ADDRESS_SPACE_INFO,
            [raw(self.space), address, 0, 0, 0],
        )
    }

    /// The arguments of a map call for `request`, which is now in memory.
    pub(super) fn map_args(&mut self, request: MapRequest) -> (u64, [u64; 5]) {
        self.proxy.write(RECORD, &request.encode());
        (
            syscall::ADDRESS_SPACE_MAP,
            [raw(self.space), RECORD, 0, 0, 0],
        )
    }

    pub(super) fn map(&mut self, request: MapRequest) -> Result<u64, AxiomError> {
        let (number, args) = self.map_args(request);
        self.proxy.call(number, args)
    }

    /// Creates an object of `length` bytes that only its mapping at `address`
    /// keeps alive, readable and writable. Address 0 lets the kernel choose.
    pub(super) fn map_new(&mut self, address: u64, length: u64) -> Result<u64, AxiomError> {
        let object = self.create(length, RW)?;
        let mapped = self.map(MapRequest {
            address,
            ..read_write(object, length)
        });
        self.proxy.close(object).expect("close");
        mapped
    }

    pub(super) fn reserve_args(&self, address: u64, length: u64) -> (u64, [u64; 5]) {
        (
            syscall::ADDRESS_SPACE_RESERVE,
            [raw(self.space), address, length, 0, 0],
        )
    }

    pub(super) fn reserve(&mut self, address: u64, length: u64) -> Result<u64, AxiomError> {
        let (number, args) = self.reserve_args(address, length);
        self.proxy.call(number, args)
    }

    pub(super) fn unmap_args(&self, address: u64, length: u64) -> (u64, [u64; 5]) {
        (
            syscall::ADDRESS_SPACE_UNMAP,
            [raw(self.space), address, length, 0, 0],
        )
    }

    pub(super) fn unmap(&mut self, address: u64, length: u64) -> Result<u64, AxiomError> {
        let (number, args) = self.unmap_args(address, length);
        self.proxy.call(number, args)
    }

    pub(super) fn protect_args(
        &self,
        (address, length): (u64, u64),
        permissions: Permissions,
    ) -> (u64, [u64; 5]) {
        (
            syscall::ADDRESS_SPACE_PROTECT,
            [
                raw(self.space),
                address,
                length,
                u64::from(permissions.bits()),
                0,
            ],
        )
    }

    pub(super) fn protect(
        &mut self,
        range: (u64, u64),
        permissions: Permissions,
    ) -> Result<u64, AxiomError> {
        let (number, args) = self.protect_args(range, permissions);
        self.proxy.call(number, args)
    }

    pub(super) fn query_args(&self, address: u64) -> (u64, [u64; 5]) {
        (
            syscall::ADDRESS_SPACE_QUERY,
            [raw(self.space), address, RECORD, 0, 0],
        )
    }

    pub(super) fn query(&mut self, address: u64) -> Result<RegionInfo, AxiomError> {
        let (number, args) = self.query_args(address);
        self.proxy.call(number, args)?;
        Ok(self.region())
    }

    /// What the last query stored.
    pub(super) fn region(&self) -> RegionInfo {
        RegionInfo::decode(&self.record())
    }

    fn record<const N: usize>(&self) -> [u8; N] {
        let mut bytes = [0; N];
        self.proxy.read(RECORD, &mut bytes);
        bytes
    }

    pub(super) fn bytes(&self, at: u64, length: usize) -> alloc::vec::Vec<u8> {
        let mut bytes = alloc::vec![0; length];
        self.proxy.read(at, &mut bytes);
        bytes
    }

    /// Lets the posted call run `turns` times, and checks that it is not done.
    pub(super) fn give_turns(&self, turns: u64) {
        let slot = self.proxy.slot();
        let start = scheduler::switch_ins(slot);
        while scheduler::switch_ins(slot) < start + turns {
            scheduler::kernel_yield();
        }
        assert!(!self.proxy.is_done(), "the call is still running");
    }

    /// The 8 bytes at `address`, read from ring 3.
    pub(super) fn load(&mut self, address: u64) -> u64 {
        self.proxy.read_around(0, address);
        self.proxy.call(syscall::TICKS, [0; 5]).expect("ticks");
        self.proxy.read_around(0, 0);
        self.proxy.found()
    }
}

/// A request for the first `length` bytes of `object`, readable and writable,
/// where the kernel chooses.
pub(super) fn read_write(object: Handle, length: u64) -> MapRequest {
    MapRequest {
        object: raw(object),
        length,
        permissions: Permissions::READ_WRITE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        ..MapRequest::default()
    }
}

/// A `random` call that fills `length` bytes at `address`.
pub(super) fn fill(address: u64, length: u64) -> (u64, [u64; 5]) {
    (syscall::RANDOM, [address, length, 0, 0, 0])
}

/// The proxy's data page, as a buffer for anything.
pub(super) const BUFFER: u64 = DATA;

pub(super) fn raw(handle: Handle) -> u64 {
    u64::from(handle.to_raw())
}

pub(super) fn handle(value: u64) -> Handle {
    Handle::from_raw(u32::try_from(value).expect("a 32-bit handle"))
}
