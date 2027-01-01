//! Axiom mapping calls and checks for the shared memory workloads.

use user_runtime::abi::Rights;
use user_runtime::abi::memory::{MapRequest, Permissions};
use user_runtime::memory::{self, AddressSpace};

use super::probe::memory::{Memory, PAGE, Range};
use super::{Clock, OK, check_closed, native, stamped, syscall, words::fixture};

pub(super) struct Native {
    space: AddressSpace,
    object: u64,
    mapped: u64,
}

impl Memory for Native {
    fn create(bytes: usize) -> Self {
        let space = AddressSpace::own().expect("own address space");
        let info = space.info().expect("address space info");
        assert_eq!(info.page_size as usize, PAGE);
        let object = memory::create(bytes as u64, Rights::READ | Rights::WRITE)
            .expect("create benchmark memory");
        Self {
            space,
            object: u64::from(object.to_raw()),
            mapped: info.mapped,
        }
    }

    fn close(self) {
        assert_eq!(
            self.space.info().expect("address space info").mapped,
            self.mapped
        );
        assert_eq!(native(syscall::CLOSE, [self.object, 0, 0, 0, 0, 0]), OK);
        check_closed(self.object);
        let space = u64::from(self.space.as_handle().to_raw());
        self.space
            .into_owned()
            .close()
            .expect("close address space");
        check_closed(space);
    }

    fn map(&self, clock: &Clock, range: Range) -> u64 {
        let permissions = Permissions::READ_WRITE.bits();
        let request = MapRequest {
            object: self.object,
            offset: 0,
            length: range.bytes as u64,
            address: range.start as u64,
            permissions,
            maximum: permissions,
            flags: 0,
            reserved: 0,
        }
        .encode();
        let (status, address): (u64, u64);
        // SAFETY: Clock checked RDTSCP and the encoded request is readable for the call.
        let (before, after) = unsafe {
            stamped!(clock, [
                "mov eax, {number}", "xor edx, edx", "int 0x80",
                "mov {status}, rax", "mov {address}, rdx",
            ],
                number = const syscall::ADDRESS_SPACE_MAP,
                status = lateout(reg) status, address = lateout(reg) address,
                in("rdi") u64::from(self.space.as_handle().to_raw()),
                in("rsi") request.as_ptr(), in("r10") 0_u64, in("r8") 0_u64, in("r9") 0_u64,
            )
        };
        assert_eq!((status, address), (OK.0, range.start as u64), "map");
        before.elapsed(after, clock.cpu)
    }

    fn unmap(&self, clock: &Clock, range: Range) -> u64 {
        let (status, value): (u64, u64);
        // SAFETY: Clock checked RDTSCP. No live references name the fixed range
        // and both shared-memory threads have joined before it is removed.
        let (before, after) = unsafe {
            stamped!(clock, [
                "mov eax, {number}", "mov rdx, {length}", "int 0x80",
                "mov {status}, rax", "mov {value}, rdx",
            ],
                number = const syscall::ADDRESS_SPACE_UNMAP, length = in(reg) range.bytes,
                status = lateout(reg) status, value = lateout(reg) value,
                in("rdi") u64::from(self.space.as_handle().to_raw()),
                in("rsi") range.start, in("r10") 0_u64, in("r8") 0_u64, in("r9") 0_u64,
            )
        };
        assert_eq!((status, value), OK, "unmap");
        before.elapsed(after, clock.cpu)
    }

    fn check_page(&self, address: usize, alias: Option<usize>) {
        assert_eq!(
            fixture(5, address as u64, alias.unwrap_or(0) as u64),
            1,
            "unexpected page at {address:#x} (alias {alias:?})"
        );
    }
}
