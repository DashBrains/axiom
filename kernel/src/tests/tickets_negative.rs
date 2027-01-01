//! `test-tickets-negative`: permission inheritance, no-handle refusals,
//! foreign space limits, register bounds, failure precedence, and trap
//! instructions with flags, `mov ss`, and at the last mapped bytes (ADR 0050).

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::conditions::Conditions;
use abi::fault::{
    ADDRESS_VALID, END_THREAD, EVENT_FAULT, EVENT_START, EVENT_SYSCALL, FaultAnswer, FaultReport,
    PASS, PROCESS_FOREIGN, RESUME, SYSCALL_INSTRUCTION, SYSCALL_INT80,
};
use abi::memory::{MapRequest, Permissions};
use abi::process::{ExitInfo, Name, ProcessCreated, ProcessRequest};
use abi::version::Version;
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, user};

use crate::arch::paging::{KERNEL_MANAGED_START, PageChange, USER_LIMITS};
use crate::arch::testing::{
    EXPECTED_TRAP_RFLAGS, FOREIGN_JUMP_TARGET, FOREIGN_SYSCALL_LOOP, NestedTask, TrapKind,
    TrapMode, build_direct_syscall_flags_page, build_prefixed_syscall_page, build_trap_page,
    check_syscall_answered_state, check_syscall_direct_answer_flags, check_syscall_trap_registers,
    foreign_registers, instruction_pointer, invalid_bases, saved_flags, syscall_answer_clear_tf,
    syscall_direct_answer_flags, syscall_result, trap_registers, with_instruction_pointer,
    with_jump_target,
};
use crate::arch::user::Registers;
use crate::memory::Pages;
use crate::objects::{self, ProcessState, ThreadLife, address_space};
use crate::process;
use crate::scheduler::{self, ThreadEnd};
use crate::tests::checks::Checks;
use crate::tests::delegated::{
    REQUEST, behind, create, end, exit_info, install_args, thread_create,
};
use crate::tests::hooks::{
    MappingPause, Space, hold_fault_exit, hold_mapping_at, is_waiting, mapping_is_held,
    registrations, resources, rounds, turns_until, waits_in, warm_up,
};
use crate::tests::msg::{copying, current, handle, holds, moving, wait_args};
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, pattern, raw};

const READ: Rights = Rights::READ;
const WRITE: Rights = Rights::WRITE;
const PAGE: u64 = user::PAGE_SIZE;
const REPORT: u64 = DATA;
const REGISTERS: u64 = DATA + PAGE;
const REGISTER_SIZE: u64 = Registers::SIZE as u64;
const FOREIGN_CODE: u64 = 0x1000_0000_0000;
const FOREIGN_STACK: u64 = 0x1000_0000_2000;
const ABOVE_FOREIGN_END: u64 = (1 << 46) + PAGE;

pub(super) fn run() {
    warm_up();
    let baseline = resources();
    let mut checks = Checks::new("tickets-negative");

    for (name, test) in [
        (
            "permission is not inherited or forged, and port checks stay ordered",
            permission_checks as fn(),
        ),
        (
            "foreign processes refuse handles, bindings, bad starts, and bad answers in order",
            no_handles_and_refusal_order,
        ),
        (
            "foreign address space limits, 515-table cap, and register bounds hold",
            space_limits_and_register_bounds,
        ),
        (
            "all trap instructions obey mode-before-number with flags, mov ss, and last bytes",
            trap_matrix_foreign_and_native,
        ),
        (
            "copies check bounds and both sides before writing",
            copy_bounds_and_refusals,
        ),
        (
            "copies allow overlapping physical aliases",
            copy_overlapping_aliases,
        ),
        (
            "copies wake for the other mapping",
            copy_waits_for_both_spaces,
        ),
        (
            "mapping changes settle before a page refusal",
            copy_settles_before_page_refusal,
        ),
        (
            "page refusals are scoped to the awaited space",
            copy_refuses_only_awaited_space,
        ),
        (
            "siblings can wait for copies in opposite directions",
            sibling_copies,
        ),
        ("copies wake when their ticket is lost", copy_loses_ticket),
        (
            "an old ticket is refused after its thread place is reused",
            ticket_after_place_reuse,
        ),
        ("a native ticket cannot copy memory", copy_native_refusal),
    ] {
        test();
        checks
            .check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    checks.finish();
}

const COPY_REMOTE: u64 = FOREIGN_STACK + 4 * PAGE;
const COPY_LOCAL: u64 = DATA + 2 * PAGE;

struct CopyFixture {
    server: Proxy,
    port: Handle,
    child: ProcessCreated,
    thread: Handle,
    ticket: u64,
    remote: Space,
}

impl CopyFixture {
    fn new() -> Self {
        let mut server = permitted_proxy();
        let port = make_port(&mut server);
        let child = create(&mut server, foreign_request(port)).expect("copy child");
        let id = behind(&server, child.address_space);
        let root = objects::with_objects(|arena, _| {
            arena
                .get(id)
                .expect("space")
                .as_address_space()
                .expect("address space")
                .root()
        });
        let thread = thread_create(&mut server, child.process, 0).expect("copy target thread");
        thread_start_foreign(&mut server, thread).expect("start copy target");
        let (report, _) = receive_ready(&mut server, port);
        Self {
            server,
            port,
            child,
            thread,
            ticket: report.ticket,
            remote: Space { id, root },
        }
    }

    fn args(&self, (remote, local, length): (u64, u64, u64)) -> [u64; 5] {
        [raw(self.port), self.ticket, remote, local, length]
    }

    fn call(&mut self, number: u64, buffer: (u64, u64, u64)) -> Result<u64, AxiomError> {
        self.server.call(number, self.args(buffer))
    }

    fn wait_for_copy(&mut self, number: u64, (remote, local): (u64, u64)) {
        self.server.post(number, self.args((remote, local, 8)));
        assert!(waits_in(self.server.slot(), |block| matches!(
            block,
            scheduler::Block::Page
        )));
        assert!(!self.server.is_done());
    }
}

fn expect_copy_error(server: &mut Proxy, (number, args): (u64, [u64; 5]), error: AxiomError) {
    server.post(number, args);
    let slot = server.slot();
    assert!(turns_until(|| server.is_done() || is_waiting(slot)));
    assert!(
        server.is_done(),
        "the copy waited instead of returning {error:?}"
    );
    assert_eq!(server.finish(), Err(error));
}

fn copy_bounds_and_refusals() {
    use syscall::{FAULT_MEMORY_READ as READ_COPY, FAULT_MEMORY_WRITE as WRITE_COPY};

    let mut fixture = CopyFixture::new();
    let other_port = make_port(&mut fixture.server);
    let local = DATA + 1;
    let remote = COPY_REMOTE + 3;
    let maximum = 8192;
    let bytes = pattern(maximum, 31);
    fixture.server.write(local, &bytes);
    for (offset, byte) in [(0, 0x73), (PAGE, 0x74), (2 * PAGE, 0x75)] {
        fixture.remote.map(COPY_REMOTE + offset, &[byte]);
    }
    assert_eq!(
        fixture.call(WRITE_COPY, (remote, local, maximum as u64)),
        Ok(0)
    );
    let empty = alloc::vec![0; maximum];
    fixture.server.write(local, &empty);
    assert_eq!(
        fixture.call(READ_COPY, (remote, local, maximum as u64)),
        Ok(0)
    );
    let mut result = empty;
    fixture.server.read(local, &mut result);
    assert_eq!(result, bytes);
    copy_receiver_refusals(&mut fixture);
    copy_local_refusals(&mut fixture);

    // A third page can fail after the first two have passed their checks.
    let third_page = COPY_REMOTE + 2 * PAGE;
    fixture.remote.unmap(third_page);
    fixture.server.write(local, &alloc::vec![0x9b; maximum]);
    assert_eq!(
        fixture.call(WRITE_COPY, (remote, local, maximum as u64)),
        Err(AxiomError::AccessDenied)
    );
    let prefix = usize::try_from(third_page - remote).expect("length of first two pages");
    assert_eq!(
        fixture.call(READ_COPY, (remote, local, prefix as u64)),
        Ok(0)
    );
    fixture.server.read(local, &mut result);
    assert_eq!(result.get(..prefix), bytes.get(..prefix));

    let end = USER_LIMITS.end();
    fixture.remote.map(end - PAGE, &[]);
    assert_eq!(fixture.call(WRITE_COPY, (end - 1, local, 1)), Ok(0));
    assert_eq!(fixture.call(READ_COPY, (end - 1, local, 1)), Ok(0));
    for args in [
        (remote, local, 0),
        (remote, local, 8193),
        (remote, local, 1 << 32),
        (u64::MAX - 1, local, 2),
        (remote, u64::MAX, 1),
    ] {
        assert_eq!(
            fixture.call(WRITE_COPY, args),
            Err(AxiomError::InvalidArgument)
        );
    }
    assert_eq!(
        fixture.call(READ_COPY, (remote, 0, 1)),
        Err(AxiomError::InvalidArgument)
    );
    for bad in [0, end, KERNEL_MANAGED_START] {
        assert_eq!(
            fixture.call(WRITE_COPY, (bad, local, 1)),
            Err(AxiomError::AccessDenied)
        );
    }

    let first = COPY_REMOTE + PAGE - 4;
    let guard = [0x41; 4];
    fixture.server.write(PATH_A, &guard);
    assert_eq!(fixture.call(WRITE_COPY, (first, PATH_A, 4)), Ok(0));
    fixture.server.write(PATH_A, &[0x92; 8]);
    fixture
        .remote
        .begin_protect((COPY_REMOTE + PAGE, PAGE), Permissions::READ)
        .complete(|| ())
        .expect("read-only page");
    assert_eq!(
        fixture.call(WRITE_COPY, (first, PATH_A, 8)),
        Err(AxiomError::AccessDenied)
    );
    fixture.remote.unmap(COPY_REMOTE + PAGE);
    assert_eq!(
        fixture.call(WRITE_COPY, (first, PATH_A, 8)),
        Err(AxiomError::AccessDenied)
    );
    assert_eq!(
        fixture.call(READ_COPY, (first, PATH_A, 8)),
        Err(AxiomError::AccessDenied)
    );
    let mut untouched = [0; 8];
    fixture.server.read(PATH_A, &mut untouched);
    assert_eq!(untouched, [0x92; 8]);
    assert_eq!(fixture.call(READ_COPY, (first, PATH_A, 4)), Ok(0));
    let mut actual = [0; 4];
    fixture.server.read(PATH_A, &mut actual);
    assert_eq!(actual, guard);
    assert_eq!(
        fixture.call(WRITE_COPY, (end - 1, PATH_A, 2)),
        Err(AxiomError::AccessDenied)
    );
    assert_eq!(fixture.call(READ_COPY, (end - 1, PATH_A, 1)), Ok(0));
    fixture.server.read(PATH_A, &mut actual);
    assert_eq!(actual.first(), bytes.first());

    let mut args = fixture.args((remote, local, 1));
    args[0] = raw(other_port);
    assert_eq!(
        fixture.server.call(READ_COPY, args),
        Err(AxiomError::NotFound)
    );
    let change = fixture
        .server
        .space()
        .begin_protect((COPY_LOCAL, PAGE), Permissions::READ);
    args[0] = raw(fixture.port);
    args[1] = 0;
    args[3] = COPY_LOCAL;
    expect_copy_error(
        &mut fixture.server,
        (WRITE_COPY, args),
        AxiomError::NotFound,
    );
    let denied = fixture.args((0, COPY_LOCAL, 1));
    expect_copy_error(
        &mut fixture.server,
        (WRITE_COPY, denied),
        AxiomError::AccessDenied,
    );
    change.complete(|| ()).expect("finish local change");
}

fn copy_receiver_refusals(fixture: &mut CopyFixture) {
    let stale = make_port(&mut fixture.server);
    fixture.server.close(stale).expect("close copy receiver");
    let write_only = handle(
        fixture
            .server
            .call(
                syscall::DUPLICATE,
                [raw(fixture.port), WRITE.bits().into(), 0, 0, 0],
            )
            .expect("write-only port"),
    );
    for (handle, error) in [
        (stale, AxiomError::InvalidHandle),
        (fixture.child.process, AxiomError::WrongKind),
        (write_only, AxiomError::AccessDenied),
    ] {
        for length in [0, 1] {
            let mut args = fixture.args((COPY_REMOTE, DATA, length));
            args[0] = raw(handle);
            expect_copy_error(
                &mut fixture.server,
                (syscall::FAULT_MEMORY_READ, args),
                error,
            );
        }
    }
}

fn copy_local_refusals(fixture: &mut CopyFixture) {
    let local = fixture.server.space();
    let end = user::WINDOW_END;
    local.map(end - PAGE, &[]);
    assert_eq!(
        fixture.call(syscall::FAULT_MEMORY_READ, (COPY_REMOTE, end - 1, 1)),
        Ok(0)
    );
    for (address, length) in [(end - 1, 2), (end, 1), (KERNEL_MANAGED_START, 1)] {
        assert_eq!(
            fixture.call(syscall::FAULT_MEMORY_READ, (COPY_REMOTE, address, length)),
            Err(AxiomError::InvalidArgument)
        );
    }

    let guard = pattern(8192, 57);
    fixture.server.write(DATA, &guard);
    local
        .begin_protect((COPY_LOCAL, PAGE), Permissions::READ)
        .complete(|| ())
        .expect("read-only output");
    assert_eq!(
        fixture.call(syscall::FAULT_MEMORY_READ, (COPY_REMOTE, COPY_LOCAL, 1)),
        Err(AxiomError::InvalidArgument)
    );
    let mut actual = alloc::vec![0; guard.len()];
    for third_is_mapped in [true, false] {
        if !third_is_mapped {
            local.unmap(COPY_LOCAL);
        }
        assert_eq!(
            fixture.call(syscall::FAULT_MEMORY_READ, (COPY_REMOTE, DATA + 1, 8192)),
            Err(AxiomError::InvalidArgument)
        );
        fixture.server.read(DATA, &mut actual);
        assert_eq!(actual, guard);
    }
    local.map(COPY_LOCAL, &[]);

    let mut args = fixture.args((COPY_REMOTE, 0, 1));
    args[1] = 0;
    expect_copy_error(
        &mut fixture.server,
        (syscall::FAULT_MEMORY_READ, args),
        AxiomError::InvalidArgument,
    );
    assert_eq!(
        fixture.call(syscall::FAULT_MEMORY_READ, (0, 0, 1)),
        Err(AxiomError::InvalidArgument)
    );
}

fn copy_overlapping_aliases() {
    let mut fixture = CopyFixture::new();
    let own = handle(
        fixture
            .server
            .call(syscall::ADDRESS_SPACE_SELF, [0; 5])
            .expect("local space"),
    );
    let object = handle(
        fixture
            .server
            .call(
                syscall::MEMORY_CREATE,
                [2 * PAGE, (READ | WRITE).bits().into(), 0, 0, 0],
            )
            .expect("shared memory"),
    );
    let alias = user::WINDOW_START + 0x70_0000;
    for (space, base) in [(own, alias), (fixture.child.address_space, COPY_REMOTE)] {
        let map = MapRequest {
            object: raw(object),
            offset: 0,
            length: 2 * PAGE,
            address: base,
            permissions: Permissions::READ_WRITE.bits(),
            maximum: Permissions::READ_WRITE.bits(),
            flags: 0,
            reserved: 0,
        };
        fixture.server.write(PATH_A, &map.encode());
        assert_eq!(
            fixture
                .server
                .call(syscall::ADDRESS_SPACE_MAP, [raw(space), PATH_A, 0, 0, 0]),
            Ok(base)
        );
    }

    let page = usize::try_from(PAGE).expect("page size");
    let initial = (0..2 * page)
        .map(|index| u8::try_from(index / 512).expect("small block index"))
        .collect::<alloc::vec::Vec<_>>();
    let mut actual = alloc::vec![0; initial.len()];
    for (number, source, destination, buffer) in [
        (
            syscall::FAULT_MEMORY_WRITE,
            0,
            page / 2,
            (COPY_REMOTE + PAGE / 2, alias, PAGE),
        ),
        (
            syscall::FAULT_MEMORY_READ,
            page / 2,
            0,
            (COPY_REMOTE + PAGE / 2, alias, PAGE),
        ),
    ] {
        fixture.server.write(alias, &initial);
        let mut expected = initial.clone();
        expected.copy_within(source..source + page, destination);
        assert_eq!(fixture.call(number, buffer), Ok(0));
        fixture.server.read(alias, &mut actual);
        assert!(
            actual == expected,
            "copy through an alias changed its own input"
        );
    }
}

fn copy_waits_for_both_spaces() {
    for wait_in_local_space in [true, false] {
        let mut fixture = CopyFixture::new();
        fixture.remote.map(COPY_REMOTE, &[0x52; 8]);
        fixture.server.write(COPY_LOCAL, &[0x13; 8]);
        let local = fixture.server.space();
        let (changing, removed) = if wait_in_local_space {
            ((local, COPY_LOCAL), (fixture.remote, COPY_REMOTE))
        } else {
            ((fixture.remote, COPY_REMOTE), (local, COPY_LOCAL))
        };
        let change = changing
            .0
            .begin_protect((changing.1, PAGE), Permissions::READ);
        fixture.wait_for_copy(syscall::FAULT_MEMORY_WRITE, (COPY_REMOTE, COPY_LOCAL));
        removed.0.unmap(removed.1);
        assert!(
            turns_until(|| fixture.server.is_done()),
            "the other space must wake the copy"
        );
        let error = if wait_in_local_space {
            AxiomError::AccessDenied
        } else {
            AxiomError::InvalidArgument
        };
        assert_eq!(fixture.server.finish(), Err(error));
        change.complete(|| ()).expect("finish first change");
    }

    let mut fixture = CopyFixture::new();
    fixture.remote.map(COPY_REMOTE, &[0x52; 8]);
    let change = fixture
        .remote
        .begin_protect((COPY_REMOTE, PAGE), Permissions::READ);
    fixture.wait_for_copy(syscall::FAULT_MEMORY_READ, (COPY_REMOTE, COPY_LOCAL));
    change.complete(|| ()).expect("settle readable source");
    assert_eq!(fixture.server.finish(), Ok(0));
    let mut actual = [0; 8];
    fixture.server.read(COPY_LOCAL, &mut actual);
    assert_eq!(actual, [0x52; 8]);

    fixture
        .remote
        .begin_protect((COPY_REMOTE, PAGE), Permissions::READ_WRITE)
        .complete(|| ())
        .expect("restore target write permission");
    for (space, page, number) in [
        (fixture.remote, COPY_REMOTE, syscall::FAULT_MEMORY_READ),
        (
            fixture.server.space(),
            COPY_LOCAL,
            syscall::FAULT_MEMORY_WRITE,
        ),
    ] {
        space.change(page, PageChange::Leave);
        fixture.wait_for_copy(number, (COPY_REMOTE, COPY_LOCAL));
        space.refuse();
        assert_eq!(fixture.server.finish(), Err(AxiomError::PageUnavailable));
        space.change(page, PageChange::Arrive);
    }
    fixture.server.read(COPY_LOCAL, &mut actual);
    assert_eq!(actual, [0x52; 8]);

    let local = fixture.server.space();
    local.change(COPY_LOCAL, PageChange::Leave);
    fixture.remote.change(COPY_REMOTE, PageChange::Leave);
    fixture.wait_for_copy(syscall::FAULT_MEMORY_READ, (COPY_REMOTE, COPY_LOCAL));
    let before = rounds();
    fixture.remote.change(COPY_REMOTE, PageChange::Arrive);
    expect_copy_repark(&fixture.server, before);
    local.change(COPY_LOCAL, PageChange::Arrive);
    assert_eq!(fixture.server.finish(), Ok(0));
}

fn expect_copy_repark(server: &Proxy, before: usize) {
    let slot = server.slot();
    assert!(turns_until(
        || server.is_done() || (rounds() != before && is_waiting(slot))
    ));
    assert!(
        !server.is_done(),
        "the copy returned before its mapping or page was ready"
    );
}

fn copy_settles_before_page_refusal() {
    for local_is_absent in [true, false] {
        let mut fixture = CopyFixture::new();
        let local = fixture.server.space();
        fixture.remote.map(COPY_REMOTE, &[0x52; 8]);
        let (absent, unmapping, error) = if local_is_absent {
            (
                (local, COPY_LOCAL),
                (fixture.remote, COPY_REMOTE),
                AxiomError::AccessDenied,
            )
        } else {
            (
                (fixture.remote, COPY_REMOTE),
                (local, COPY_LOCAL),
                AxiomError::InvalidArgument,
            )
        };
        absent.0.change(absent.1, PageChange::Leave);
        fixture.wait_for_copy(syscall::FAULT_MEMORY_READ, (COPY_REMOTE, COPY_LOCAL));
        let change = unmapping.0.begin_unmap(unmapping.1, PAGE);
        let before = rounds();
        absent.0.refuse();
        expect_copy_repark(&fixture.server, before);
        change.complete(|| ()).expect("unmap after page refusal");
        assert_eq!(fixture.server.finish(), Err(error));
        absent.0.change(absent.1, PageChange::Arrive);
    }

    let mut fixture = CopyFixture::new();
    fixture.remote.map(COPY_REMOTE, &[0x52; 8]);
    let local = fixture.server.space();
    let first = COPY_LOCAL - PAGE;
    fixture.server.write(COPY_LOCAL - 4, &[0x61; 8]);
    local.change(first, PageChange::Leave);
    let args = fixture.args((COPY_REMOTE, COPY_LOCAL - 4, 8));
    fixture.wait_for_copy(syscall::FAULT_MEMORY_READ, (COPY_REMOTE, COPY_LOCAL - 4));
    let change = local.begin_protect((COPY_LOCAL, PAGE), Permissions::READ);
    let before = rounds();
    local.refuse();
    expect_copy_repark(&fixture.server, before);
    change.complete(|| ()).expect("protect after page refusal");
    assert_eq!(fixture.server.finish(), Err(AxiomError::InvalidArgument));
    local.change(first, PageChange::Arrive);
    let mut actual = [0; 8];
    fixture.server.read(COPY_LOCAL - 4, &mut actual);
    assert_eq!(actual, [0x61; 8]);

    let restore = local.begin_protect((COPY_LOCAL, PAGE), Permissions::READ_WRITE);
    local.change(first, PageChange::Leave);
    fixture.wait_for_copy(syscall::FAULT_MEMORY_READ, (COPY_REMOTE, COPY_LOCAL - 4));
    let before = rounds();
    local.refuse();
    expect_copy_repark(&fixture.server, before);
    let before = rounds();
    restore
        .complete(|| ())
        .expect("finish change before waiting for the page");
    expect_copy_repark(&fixture.server, before);
    local.change(first, PageChange::Arrive);
    assert_eq!(fixture.server.finish(), Ok(0));

    local.change(first, PageChange::Leave);
    fixture.wait_for_copy(syscall::FAULT_MEMORY_READ, (COPY_REMOTE, COPY_LOCAL - 4));
    let change = fixture
        .remote
        .begin_protect((COPY_REMOTE, PAGE), Permissions::READ);
    let before = rounds();
    local.refuse();
    expect_copy_repark(&fixture.server, before);
    local.change(first, PageChange::Arrive);
    change
        .complete(|| ())
        .expect("settle readable source after refusal");
    assert_eq!(fixture.server.finish(), Err(AxiomError::PageUnavailable));
    assert_eq!(fixture.server.call(syscall::FAULT_MEMORY_READ, args), Ok(0));
}

fn copy_refuses_only_awaited_space() {
    let mut fixture = CopyFixture::new();
    fixture.remote.map(COPY_REMOTE, &[0x52; 8]);
    let local = fixture.server.space();
    let remote = fixture.remote;
    for (absent, other, address) in [(local, remote, COPY_LOCAL), (remote, local, COPY_REMOTE)] {
        absent.change(address, PageChange::Leave);
        fixture.wait_for_copy(syscall::FAULT_MEMORY_READ, (COPY_REMOTE, COPY_LOCAL));
        let before = rounds();
        other.refuse();
        expect_copy_repark(&fixture.server, before);
        absent.change(address, PageChange::Arrive);
        assert_eq!(fixture.server.finish(), Ok(0));
    }
}

fn sibling_copies() {
    let mut fixture = CopyFixture::new();
    let mut reader = fixture.server.sibling();
    let mut writer = fixture.server.sibling();
    let local = fixture.server.space();
    let remote = fixture.remote;
    remote.map(COPY_REMOTE, &[0x52; 8]);
    remote.map(COPY_REMOTE + PAGE, &[]);
    fixture.server.write(DATA, &[0x81; 8]);
    local.change(COPY_LOCAL, PageChange::Leave);
    remote.change(COPY_REMOTE + PAGE, PageChange::Leave);

    reader.post(
        syscall::FAULT_MEMORY_READ,
        fixture.args((COPY_REMOTE, COPY_LOCAL, 8)),
    );
    writer.post(
        syscall::FAULT_MEMORY_WRITE,
        fixture.args((COPY_REMOTE + PAGE, DATA, 8)),
    );
    assert!(turns_until(
        || is_waiting(reader.slot) && is_waiting(writer.slot)
    ));
    remote.change(COPY_REMOTE + PAGE, PageChange::Arrive);
    assert_eq!(writer.finish(), Ok(0));
    assert!(!reader.is_done());
    local.change(COPY_LOCAL, PageChange::Arrive);
    assert_eq!(reader.finish(), Ok(0));

    let mut actual = [0; 8];
    fixture.server.read(COPY_LOCAL, &mut actual);
    assert_eq!(actual, [0x52; 8]);
    assert_eq!(
        fixture.call(syscall::FAULT_MEMORY_READ, (COPY_REMOTE + PAGE, PATH_A, 8)),
        Ok(0)
    );
    fixture.server.read(PATH_A, &mut actual);
    assert_eq!(actual, [0x81; 8]);
}

#[derive(Clone, Copy)]
enum TicketLoss {
    Resume,
    EndThread,
    EndProcess,
    CloseReceiver,
    EndServer,
}

fn copy_loses_ticket() {
    for event in [
        TicketLoss::Resume,
        TicketLoss::EndThread,
        TicketLoss::EndProcess,
        TicketLoss::CloseReceiver,
        TicketLoss::EndServer,
    ] {
        copy_waits_on_void_ticket(event);
    }
    end_only_copy_caller();
}

fn end_only_copy_caller() {
    let mut fixture = CopyFixture::new();
    let mut caller = fixture.server.sibling();
    fixture.remote.map(COPY_REMOTE, &[0x52; 8]);
    fixture.remote.change(COPY_REMOTE, PageChange::Leave);
    caller.post(
        syscall::FAULT_MEMORY_READ,
        fixture.args((COPY_REMOTE, COPY_LOCAL, 8)),
    );
    assert!(turns_until(|| is_waiting(caller.slot)));
    objects::with_objects(|_, _| scheduler::mark(caller.slot, ThreadEnd::Exited(19)));
    assert_eq!(
        fixture.server.call(
            syscall::THREAD_WAIT,
            [raw(caller.thread), u64::MAX, PATH_A, 0, 0]
        ),
        Ok(0)
    );
    assert!(!caller.is_done());

    fixture.remote.change(COPY_REMOTE, PageChange::Arrive);
    assert_eq!(
        fixture.call(syscall::FAULT_MEMORY_READ, (COPY_REMOTE, PATH_A, 8)),
        Ok(0)
    );
}

fn copy_waits_on_void_ticket(event: TicketLoss) {
    let mut fixture = CopyFixture::new();
    let mut sibling = fixture.server.sibling();
    fixture.remote.map(COPY_REMOTE, &[0x35; 8]);
    fixture.server.write(COPY_LOCAL, &[0x67; 8]);
    let (space, page) = if matches!(event, TicketLoss::Resume) {
        (fixture.remote, COPY_REMOTE)
    } else {
        (fixture.server.space(), COPY_LOCAL)
    };
    let change = space.begin_protect((page, PAGE), Permissions::READ);
    if matches!(event, TicketLoss::EndThread) {
        let other = thread_create(&mut fixture.server, fixture.child.process, 0)
            .expect("other live thread");
        thread_start_foreign(&mut fixture.server, other).expect("start other thread");
        // The process stays live when the ticket's thread alone ends.
        assert_ne!(fixture.thread, other);
    }
    let number = if matches!(event, TicketLoss::Resume) {
        syscall::FAULT_MEMORY_WRITE
    } else {
        syscall::FAULT_MEMORY_READ
    };
    fixture.wait_for_copy(number, (COPY_REMOTE, COPY_LOCAL));

    let error = match event {
        TicketLoss::Resume | TicketLoss::EndThread => {
            let action = if matches!(event, TicketLoss::Resume) {
                RESUME
            } else {
                END_THREAD
            };
            let answer = FaultAnswer {
                ticket: fixture.ticket,
                action,
                ..FaultAnswer::default()
            };
            fixture.server.write(PATH_A, &answer.encode());
            assert_eq!(
                sibling.call(syscall::FAULT_ANSWER, [raw(fixture.port), PATH_A, 0, 0, 0]),
                Ok(0)
            );
            AxiomError::NotFound
        }
        TicketLoss::EndProcess => {
            assert_eq!(
                sibling.call(
                    syscall::PROCESS_END,
                    [raw(fixture.child.process), 0, 0, 0, 0]
                ),
                Ok(0)
            );
            AxiomError::NotFound
        }
        TicketLoss::CloseReceiver => {
            assert_eq!(
                sibling.call(syscall::CLOSE, [raw(fixture.port), 0, 0, 0, 0]),
                Ok(0)
            );
            AxiomError::InvalidHandle
        }
        TicketLoss::EndServer => {
            let id = process::object_id(fixture.server.process()).expect("server");
            crate::tests::hooks::exit_beside(id, 19);
            assert_eq!(change.complete(|| ()), Err(AxiomError::NotFound));
            assert_eq!(fixture.server.end(), process::UserReturn::Exited(19));
            return;
        }
    };
    assert!(
        turns_until(|| fixture.server.is_done()),
        "a void ticket must end the copy before the change finishes"
    );
    assert_eq!(fixture.server.finish(), Err(error));
    change.complete(|| ()).expect("finish local change");
    let mut actual = [0; 8];
    fixture.server.read(COPY_LOCAL, &mut actual);
    assert_eq!(actual, [0x67; 8]);

    if matches!(event, TicketLoss::Resume) {
        let (next, _) = receive_ready(&mut fixture.server, fixture.port);
        assert_ne!(next.ticket, fixture.ticket);
        assert_eq!(
            fixture.call(syscall::FAULT_MEMORY_READ, (COPY_REMOTE, PATH_A, 8)),
            Err(AxiomError::NotFound)
        );
        fixture.ticket = next.ticket;
        assert_eq!(
            fixture.call(syscall::FAULT_MEMORY_READ, (COPY_REMOTE, PATH_A, 8)),
            Ok(0)
        );
        fixture.server.read(PATH_A, &mut actual);
        assert_eq!(actual, [0x35; 8]);
    }
}

fn copy_native_refusal() {
    let (mut server, _) = current(&[]);
    let port = make_port(&mut server);
    let child = create(&mut server, REQUEST).expect("native child");
    assert_eq!(
        server.call(
            syscall::FAULT_BIND,
            [raw(child.process), raw(port), 0, 0, 0]
        ),
        Ok(0)
    );
    let space = behind(&server, child.address_space);
    let code_address = user::WINDOW_END - PAGE;
    let mut code = Pages::new(1).expect("native code page");
    code.write(0, &[0xcc]).expect("native breakpoint");
    address_space::map_new_object(space, code_address, Permissions::READ_EXECUTE, code)
        .expect("map code");
    let stack = code_address - PAGE;
    address_space::map_new_object(
        space,
        stack,
        Permissions::READ_WRITE,
        Pages::new(1).expect("stack"),
    )
    .expect("map stack");
    let thread = thread_create(&mut server, child.process, 0).expect("native thread");
    let start = crate::arch::user::ThreadStart {
        entry: code_address,
        stack: stack + PAGE,
        thread_pointer: 0,
        args: [0; 2],
        flags: 0,
        reserved: 0,
    };
    server.write(PATH_A, &start.encode());
    assert_eq!(
        server.call(syscall::THREAD_START, [raw(thread), PATH_A, 0, 0, 0]),
        Ok(0)
    );
    let (report, _) = receive_ready(&mut server, port);
    expect_copy_error(
        &mut server,
        (
            syscall::FAULT_MEMORY_READ,
            [raw(port), report.ticket, stack, 0, 1],
        ),
        AxiomError::InvalidArgument,
    );
    let change = server
        .space()
        .begin_protect((COPY_LOCAL, PAGE), Permissions::READ);
    expect_copy_error(
        &mut server,
        (
            syscall::FAULT_MEMORY_WRITE,
            [raw(port), report.ticket, stack, COPY_LOCAL, 1],
        ),
        AxiomError::Unsupported,
    );
    change.complete(|| ()).expect("settle local change");
    assert_eq!(
        server.call(
            syscall::FAULT_MEMORY_READ,
            [raw(port), report.ticket, stack, PATH_A, 1]
        ),
        Err(AxiomError::Unsupported)
    );
}

fn permitted_proxy() -> Proxy {
    Proxy::named_current(Name::new("foreign-service").expect("service name"))
}

fn make_port(proxy: &mut Proxy) -> Handle {
    handle(
        proxy
            .call(syscall::FAULT_PORT_CREATE, [0; 5])
            .expect("create fault port"),
    )
}

fn foreign_request(port: Handle) -> ProcessRequest {
    ProcessRequest {
        job: 0,
        fault_port: raw(port),
        version: Version::new(0, 0),
        flags: 0,
        name: Name::new("foreign-neg").expect("name"),
    }
}

fn thread_start_foreign(proxy: &mut Proxy, thread: Handle) -> Result<u64, AxiomError> {
    proxy.call(syscall::THREAD_START, [raw(thread), 0, 0, 0, 0])
}

fn receive(proxy: &mut Proxy, port: Handle) -> Result<(FaultReport, Registers), AxiomError> {
    proxy.call(
        syscall::FAULT_RECEIVE,
        [raw(port), REPORT, REGISTERS, REGISTER_SIZE, 0],
    )?;
    let mut report_bytes = [0; FaultReport::SIZE];
    proxy.read(REPORT, &mut report_bytes);
    let mut reg_bytes = [0; Registers::SIZE];
    proxy.read(REGISTERS, &mut reg_bytes);
    Ok((
        FaultReport::decode(&report_bytes),
        Registers::decode(&reg_bytes),
    ))
}

fn receive_ready(proxy: &mut Proxy, port: Handle) -> (FaultReport, Registers) {
    assert_eq!(
        proxy.call(
            syscall::OBJECT_WAIT,
            wait_args(port, Conditions::READABLE, u64::MAX),
        ),
        holds(Conditions::READABLE),
    );
    receive(proxy, port).expect("readable report")
}

fn answer(
    proxy: &mut Proxy,
    (port, ticket): (Handle, u64),
    (action, registers): (u32, Option<Registers>),
) -> Result<u64, AxiomError> {
    let mut record = FaultAnswer {
        ticket,
        action,
        ..FaultAnswer::default()
    };
    if let Some(registers) = registers {
        proxy.write(REGISTERS, &registers.encode());
        record.registers = REGISTERS;
        record.size = Registers::WIRE_SIZE;
    }
    proxy.write(PATH_A, &record.encode());
    proxy.call(syscall::FAULT_ANSWER, [raw(port), PATH_A, 0, 0, 0])
}

fn permission_checks() {
    // 1. Ordinary program without permission gets AccessDenied.
    let (mut plain, _) = current(&[]);
    let plain_port = make_port(&mut plain);
    assert_eq!(
        create(&mut plain, foreign_request(plain_port)),
        Err(AxiomError::AccessDenied)
    );
    drop(plain);

    // 2. Permitted program checks wrong kind, lacking WRITE, closed port, nonzero version.
    let mut perm = permitted_proxy();
    let port = make_port(&mut perm);
    let (chan, _) = perm.channel().expect("channel");
    let no_write = handle(
        perm.call(syscall::DUPLICATE, [raw(port), 0, 0, 0, 0])
            .expect("empty rights copy"),
    );
    assert_eq!(
        create(
            &mut perm,
            ProcessRequest {
                version: abi::version::CURRENT,
                ..foreign_request(port)
            }
        ),
        Err(AxiomError::InvalidArgument)
    );
    assert_eq!(
        create(&mut perm, foreign_request(chan)),
        Err(AxiomError::WrongKind)
    );
    assert_eq!(
        create(&mut perm, foreign_request(no_write)),
        Err(AxiomError::AccessDenied)
    );
    let port_write = handle(
        perm.call(
            syscall::DUPLICATE,
            [raw(port), WRITE.bits().into(), 0, 0, 0],
        )
        .expect("write copy"),
    );
    perm.close(port).expect("close receiver");
    assert_eq!(
        create(&mut perm, foreign_request(port_write)),
        Err(AxiomError::PeerClosed)
    );

    // 3. A native child created by a permitted program (even with the same name)
    // does NOT inherit permission.
    let native_child = create(
        &mut perm,
        ProcessRequest {
            name: Name::new("foreign-service").expect("same name"),
            ..REQUEST
        },
    )
    .expect("native child");
    let native_id = behind(&perm, native_child.process);
    assert!(!objects::with_objects(|arena, _| {
        process::can_create_foreign(arena, native_id).expect("child")
    }));
    assert_eq!(end(&mut perm, native_child.process), Ok(0));

    // 4. A child spawned via user `spawn` by a permitted program does NOT inherit permission.
    let boot = objects::boot_handles().expect("boot");
    let root_in_perm = process::delegate_into(perm.process(), boot.root, READ).expect("root");
    let file = perm
        .open(root_in_perm, "bin/hello", READ.bits().into())
        .expect("open hello");
    let spawned = perm.spawn(file, &[], b"").expect("spawn child");
    let spawned_id = behind(&perm, spawned);
    assert!(!objects::with_objects(|arena, _| {
        process::can_create_foreign(arena, spawned_id).expect("spawned")
    }));
    // `hello` exits 100 when spawned without a console grant.
    assert_eq!(
        perm.wait(spawned),
        Ok(abi::process::ExitStatus::Exited(100))
    );
}

fn ticket_after_place_reuse() {
    let mut server = Proxy::named_current(Name::new("foreign-service").expect("service name"));
    let port = make_port(&mut server);
    let child = create(
        &mut server,
        ProcessRequest {
            fault_port: raw(port),
            version: Version::new(0, 0),
            ..REQUEST
        },
    )
    .expect("foreign process");
    let anchor = thread_create(&mut server, child.process, 0).expect("anchor thread");
    thread_start_foreign(&mut server, anchor).expect("start anchor");
    let (anchor_report, _) = receive_ready(&mut server, port);

    let old = thread_create(&mut server, child.process, 0).expect("original thread");
    let place = behind(&server, old);
    thread_start_foreign(&mut server, old).expect("start original");
    let (old_report, _) = receive_ready(&mut server, port);
    assert_eq!(
        answer(&mut server, (port, old_report.ticket), (END_THREAD, None)),
        Ok(0)
    );
    assert_eq!(
        server.call(syscall::THREAD_WAIT, [raw(old), u64::MAX, PATH_A, 0, 0]),
        Ok(0)
    );
    server.close(old).expect("free original object place");

    let next = thread_create(&mut server, child.process, 0).expect("new thread");
    let successor = behind(&server, next);
    assert_eq!(
        successor.index(),
        place.index(),
        "the thread place was reused"
    );
    assert_ne!(successor.generation(), place.generation());
    thread_start_foreign(&mut server, next).expect("start replacement");
    let (report, _) = receive_ready(&mut server, port);
    assert_ne!(report.ticket, old_report.ticket);
    let bad = foreign_registers(ABOVE_FOREIGN_END, 0);
    assert_eq!(
        answer(&mut server, (port, old_report.ticket), (RESUME, Some(bad))),
        Err(AxiomError::NotFound),
        "the old ticket loses before the bad register check"
    );
    assert_eq!(
        answer(&mut server, (port, report.ticket), (END_THREAD, None)),
        Ok(0)
    );
    assert_eq!(
        answer(
            &mut server,
            (port, anchor_report.ticket),
            (END_THREAD, None)
        ),
        Ok(0)
    );
}

fn no_handles_and_refusal_order() {
    let mut server = permitted_proxy();
    let port = make_port(&mut server);
    let other_port = make_port(&mut server);
    let closed_port = make_port(&mut server);
    let closed_write = handle(
        server
            .call(
                syscall::DUPLICATE,
                [raw(closed_port), WRITE.bits().into(), 0, 0, 0],
            )
            .expect("write copy"),
    );
    server.close(closed_port).expect("close receiver");

    let child = create(&mut server, foreign_request(port)).expect("foreign child");
    let child_id = behind(&server, child.process);
    let table_capacity = objects::with_objects(|arena, _| {
        process::process_ref(arena, child_id)
            .expect("foreign process")
            .handles
            .stats()
            .capacity
    });
    assert_eq!(
        table_capacity, 0,
        "foreign process must allocate zero handle slots"
    );
    let port_copy = handle(
        server
            .call(
                syscall::DUPLICATE,
                [
                    raw(port),
                    (WRITE | Rights::DUPLICATE | Rights::TRANSFER).bits().into(),
                    0,
                    0,
                    0,
                ],
            )
            .expect("copy"),
    );

    // process_install into foreign target: source errors precede Unsupported;
    // Unsupported precedes target state (Ready, Running, Ended).
    let stale_handle = Handle::from_raw(0x1_00ff);
    let args = install_args(&mut server, child.process, &[copying(stale_handle, WRITE)]);
    assert_eq!(
        server.call(syscall::PROCESS_INSTALL, args),
        Err(AxiomError::InvalidHandle)
    );
    let args = install_args(&mut server, child.process, &[moving(port, WRITE)]);
    assert_eq!(
        server.call(syscall::PROCESS_INSTALL, args),
        Err(AxiomError::AccessDenied)
    );
    let args = install_args(&mut server, child.process, &[copying(port_copy, WRITE)]);
    assert_eq!(
        server.call(syscall::PROCESS_INSTALL, args),
        Err(AxiomError::Unsupported)
    );

    // fault_bind on live foreign process and its thread: Unsupported (row 8) comes
    // before closed port (row 10 PeerClosed), and after bad handle checks (row 1).
    let thread = thread_create(&mut server, child.process, 0).expect("thread");
    assert_eq!(
        server.call(
            syscall::FAULT_BIND,
            [raw(child.process), raw(stale_handle), 0, 0, 0]
        ),
        Err(AxiomError::InvalidHandle)
    );
    for target in [child.process, thread] {
        for bound in [raw(other_port), raw(closed_write), 0] {
            assert_eq!(
                server.call(syscall::FAULT_BIND, [raw(target), bound, 0, 0, 0]),
                Err(AxiomError::Unsupported)
            );
        }
    }

    // thread_start with nonzero pointer on foreign thread -> InvalidArgument.
    assert_eq!(
        server.call(syscall::THREAD_START, [raw(thread), PATH_A, 0, 0, 0]),
        Err(AxiomError::InvalidArgument)
    );

    // Start foreign thread, check running install refusal, AlreadyExists on second start,
    // and fault_answer action/order rules.
    assert_eq!(thread_start_foreign(&mut server, thread), Ok(0));
    assert_eq!(
        thread_start_foreign(&mut server, thread),
        Err(AxiomError::AlreadyExists)
    );
    let args = install_args(&mut server, child.process, &[copying(port_copy, WRITE)]);
    assert_eq!(
        server.call(syscall::PROCESS_INSTALL, args),
        Err(AxiomError::Unsupported)
    );

    let (start, _) = receive_ready(&mut server, port);
    assert_eq!((start.event, start.flags), (EVENT_START, PROCESS_FOREIGN));

    // Action 2 (PASS) on foreign thread -> Unsupported, ticket stays valid.
    assert_eq!(
        answer(&mut server, (port, start.ticket), (PASS, None)),
        Err(AxiomError::Unsupported)
    );
    // Same ticket at another port -> NotFound.
    assert_eq!(
        answer(&mut server, (other_port, start.ticket), (RESUME, None)),
        Err(AxiomError::NotFound)
    );
    // Void ticket with out-of-range rip -> NotFound (row 7 before row 9).
    let out_of_range_regs = foreign_registers(ABOVE_FOREIGN_END, 0);
    assert_eq!(
        answer(
            &mut server,
            (port, start.ticket + 1),
            (RESUME, Some(out_of_range_regs))
        ),
        Err(AxiomError::NotFound)
    );

    // Action 2 (PASS) or Action 3 (END_THREAD) with registers on a CHANGING page
    // returns InvalidArgument immediately without waiting (row 4 before row 5).
    {
        let own_space = handle(
            server
                .call(syscall::ADDRESS_SPACE_SELF, [0; 5])
                .expect("own space"),
        );
        let mem = handle(
            server
                .call(
                    syscall::MEMORY_CREATE,
                    [2 * PAGE, (READ | WRITE).bits().into(), 0, 0, 0],
                )
                .expect("mem"),
        );
        let changing = user::WINDOW_START + 0x92_0000;
        let map = MapRequest {
            object: raw(mem),
            offset: 0,
            length: 2 * PAGE,
            address: changing,
            permissions: Permissions::READ_WRITE.bits(),
            maximum: Permissions::READ_WRITE.bits(),
            flags: 0,
            reserved: 0,
        };
        server.write(PATH_B, &map.encode());
        assert_eq!(
            server.call(
                syscall::ADDRESS_SPACE_MAP,
                [raw(own_space), PATH_B, 0, 0, 0]
            ),
            Ok(changing)
        );

        let mut changer = server.sibling();
        hold_mapping_at(Some((changer.slot, MappingPause::BeforeFinish)));
        changer.post(
            syscall::ADDRESS_SPACE_PROTECT,
            [
                raw(own_space),
                changing,
                2 * PAGE,
                Permissions::READ.bits().into(),
                0,
            ],
        );
        assert!(turns_until(mapping_is_held), "mapping change is held");

        for bad_action in [PASS, END_THREAD] {
            let bad = FaultAnswer {
                ticket: start.ticket,
                registers: changing,
                size: Registers::WIRE_SIZE,
                action: bad_action,
                reserved: 0,
            };
            server.write(PATH_A, &bad.encode());
            assert_eq!(
                server.call(syscall::FAULT_ANSWER, [raw(port), PATH_A, 0, 0, 0]),
                Err(AxiomError::InvalidArgument),
            );
        }

        hold_mapping_at(None);
        assert!(turns_until(|| changer.is_done()));
        assert_eq!(changer.finish(), Ok(0));
        assert_eq!(
            server.call(
                syscall::ADDRESS_SPACE_UNMAP,
                [raw(own_space), changing, 2 * PAGE, 0, 0],
            ),
            Ok(0)
        );
    }

    // Action 3 on one of two live foreign threads: while the answered thread is
    // held before it stops and the second thread keeps the process live,
    // thread_start(t, 0) and fault_bind(t, ..) return NotFound, nonzero pointer
    // still returns InvalidArgument first, and thread_wait/object_wait still wait.
    let sibling = thread_create(&mut server, child.process, 0).expect("sibling");
    assert_eq!(thread_start_foreign(&mut server, sibling), Ok(0));
    let (sibling_start, _) = receive_ready(&mut server, port);
    assert_eq!(sibling_start.event, EVENT_START);

    let thread_id = behind(&server, thread);
    let thread_slot = objects::with_objects(|arena, _| {
        process::thread_ref(arena, thread_id).expect("thread").slot
    });
    hold_fault_exit(Some(thread_slot));
    assert_eq!(
        answer(&mut server, (port, start.ticket), (END_THREAD, None)),
        Ok(0)
    );
    assert_eq!(
        answer(&mut server, (port, start.ticket), (END_THREAD, None)),
        Err(AxiomError::NotFound)
    );
    objects::with_objects(|arena, _| {
        assert_eq!(
            process::thread_ref(arena, thread_id).expect("thread").state,
            ThreadLife::Live
        );
        assert_eq!(
            process::process_ref(arena, child_id)
                .expect("process")
                .state,
            ProcessState::Running
        );
    });
    assert_eq!(
        server.call(syscall::THREAD_START, [raw(thread), PATH_A, 0, 0, 0]),
        Err(AxiomError::InvalidArgument)
    );
    assert_eq!(
        thread_start_foreign(&mut server, thread),
        Err(AxiomError::NotFound)
    );
    for bound in [raw(other_port), 0] {
        assert_eq!(
            server.call(syscall::FAULT_BIND, [raw(thread), bound, 0, 0, 0]),
            Err(AxiomError::NotFound)
        );
    }
    assert_eq!(
        server.call(syscall::THREAD_WAIT, [raw(thread), 0, PATH_A, 0, 0]),
        Err(AxiomError::TimedOut)
    );
    assert_eq!(
        server.call(
            syscall::OBJECT_WAIT,
            wait_args(thread, Conditions::SETTLED, 0),
        ),
        Err(AxiomError::TimedOut)
    );

    hold_fault_exit(None);
    assert_eq!(
        server.call(syscall::THREAD_WAIT, [raw(thread), u64::MAX, PATH_A, 0, 0]),
        Ok(0)
    );

    // End the remaining sibling thread so the foreign process settles with Exited(0).
    assert_eq!(
        answer(
            &mut server,
            (port, sibling_start.ticket),
            (END_THREAD, None)
        ),
        Ok(0)
    );

    // Wait for child to settle, then check post-end refusals:
    // - process_install -> Unsupported (still row 10 before row 11 NotFound!)
    // - fault_bind -> NotFound (row 7 before row 8 Unsupported!)
    assert_eq!(
        server.call(
            syscall::OBJECT_WAIT,
            wait_args(child.process, Conditions::SETTLED, u64::MAX),
        ),
        holds(Conditions::SETTLED),
    );
    assert_eq!(
        exit_info(&mut server, child.process),
        Ok(ExitInfo::Exited(0))
    );

    let args = install_args(&mut server, child.process, &[copying(port_copy, WRITE)]);
    assert_eq!(
        server.call(syscall::PROCESS_INSTALL, args),
        Err(AxiomError::Unsupported)
    );
    for target in [child.process, thread] {
        assert_eq!(
            server.call(syscall::FAULT_BIND, [raw(target), raw(other_port), 0, 0, 0]),
            Err(AxiomError::NotFound)
        );
    }

    // Close the process handle so the foreign process object is GONE while `thread`
    // handle still exists. `thread_start` with nonzero pointer must STILL return
    // InvalidArgument (the foreign mark lives on the thread), while pointer 0
    // returns NotFound.
    server.close(child.process).expect("close child");
    assert!(!process::is_live(child_id), "foreign process is gone");
    assert_eq!(
        server.call(syscall::THREAD_START, [raw(thread), PATH_A, 0, 0, 0]),
        Err(AxiomError::InvalidArgument)
    );
    assert_eq!(
        thread_start_foreign(&mut server, thread),
        Err(AxiomError::NotFound)
    );

    // Native thread with pointer 0 returns InvalidArgument.
    let native_thread = server.create_thread().expect("native thread");
    assert_eq!(
        server.call(syscall::THREAD_START, [raw(native_thread), 0, 0, 0, 0]),
        Err(AxiomError::InvalidArgument)
    );
}

fn space_limits_and_register_bounds() {
    let mut server = permitted_proxy();
    let port = make_port(&mut server);
    let child = create(&mut server, foreign_request(port)).expect("child");
    let space = child.address_space;
    let space_id = behind(&server, space);
    let mem = handle(
        server
            .call(
                syscall::MEMORY_CREATE,
                [4 * PAGE, (READ | WRITE).bits().into(), 0, 0, 0],
            )
            .expect("mem"),
    );

    // Map below 0x10000 (nonzero fixed addresses) and at the last page (2^46 - 4096) -> InvalidArgument.
    for bad_addr in [PAGE, 0xf000, USER_LIMITS.end()] {
        let map = MapRequest {
            object: raw(mem),
            offset: 0,
            length: PAGE,
            address: bad_addr,
            permissions: Permissions::READ_WRITE.bits(),
            maximum: Permissions::READ_WRITE.bits(),
            flags: 0,
            reserved: 0,
        };
        server.write(PATH_A, &map.encode());
        assert_eq!(
            server.call(syscall::ADDRESS_SPACE_MAP, [raw(space), PATH_A, 0, 0, 0]),
            Err(AxiomError::InvalidArgument)
        );
    }

    // Independently check the documented 515-table limit: an operation taking
    // table 515 succeeds, and one needing table 516 returns OutOfMemory cleanly.
    const EXPECTED_MAX_TABLES: u64 = 515;
    let fill_to_514 = |space_obj| {
        let root = objects::with_objects(|arena, _| {
            arena
                .get(space_obj)
                .expect("space")
                .as_address_space()
                .expect("live")
                .root()
        });
        // Root (1) + PD[0][0] (L3 + L2 + L1 = 3 -> 4) + PD[1][0] (L2 + L1 = 2 -> 6)
        // + 508 more single L1 tables in PD[0][1..=508] = 514 tables.
        // PD[0][509], PD[0][510], and PD[0][511] each need exactly one L1 table.
        for addr in [1u64 << 39, (1u64 << 39) + (1u64 << 30)] {
            let span = mapping_table::Span::new(addr, PAGE).expect("span");
            crate::memory::prepare_user_range(
                crate::arch::paging::UserRange { root, span },
                || Ok::<(), AxiomError>(()),
            )
            .expect("prepare base");
        }
        let mut tables = 6u64;
        let mut l1 = 1u64;
        while tables < EXPECTED_MAX_TABLES - 1 {
            let addr = (1u64 << 39) + (l1 << 21);
            let span = mapping_table::Span::new(addr, PAGE).expect("span");
            crate::memory::prepare_user_range(
                crate::arch::paging::UserRange { root, span },
                || Ok::<(), AxiomError>(()),
            )
            .expect("prepare l1");
            tables += 1;
            l1 += 1;
        }
        assert_eq!(tables, EXPECTED_MAX_TABLES - 1);
    };

    // Case 1: map takes table 515 and succeeds; next 1-table map and 1-table
    // protect each need table 516 and fail with unchanged resources.
    let slot_515 = (1u64 << 39) + (509u64 << 21);
    let slot_516_map = (1u64 << 39) + (510u64 << 21);
    let slot_516_protect = (1u64 << 39) + (511u64 << 21);
    assert_eq!(
        server.call(
            syscall::ADDRESS_SPACE_RESERVE,
            [raw(space), slot_516_protect, 3 * PAGE, 0, 0],
        ),
        Ok(slot_516_protect)
    );
    let no_access_map = MapRequest {
        object: raw(mem),
        offset: 0,
        length: PAGE,
        address: slot_516_protect + PAGE,
        permissions: Permissions::NONE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        flags: abi::memory::MAP_IN_RESERVED,
        reserved: 0,
    };
    server.write(PATH_A, &no_access_map.encode());
    assert_eq!(
        server.call(syscall::ADDRESS_SPACE_MAP, [raw(space), PATH_A, 0, 0, 0]),
        Ok(slot_516_protect + PAGE)
    );
    fill_to_514(space_id);

    let map_515 = MapRequest {
        object: raw(mem),
        offset: 0,
        length: PAGE,
        address: slot_515,
        permissions: Permissions::READ_WRITE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        flags: 0,
        reserved: 0,
    };
    server.write(PATH_A, &map_515.encode());
    assert_eq!(
        server.call(syscall::ADDRESS_SPACE_MAP, [raw(space), PATH_A, 0, 0, 0]),
        Ok(slot_515)
    );

    let before_over = resources();
    let over_map = MapRequest {
        address: slot_516_map,
        ..map_515
    };
    server.write(PATH_A, &over_map.encode());
    assert_eq!(
        server.call(syscall::ADDRESS_SPACE_MAP, [raw(space), PATH_A, 0, 0, 0]),
        Err(AxiomError::OutOfMemory)
    );
    assert_eq!(
        server.call(
            syscall::ADDRESS_SPACE_PROTECT,
            [
                raw(space),
                slot_516_protect + PAGE,
                PAGE,
                Permissions::READ.bits().into(),
                0,
            ],
        ),
        Err(AxiomError::OutOfMemory)
    );
    assert_eq!(
        resources(),
        before_over,
        "refused 516th table allocations leaked nothing"
    );
    assert_eq!(end(&mut server, child.process), Ok(0));
    server.close(child.process).expect("close child");
    server.close(space).expect("close space");

    // Case 2: protect of a reserved no-access mapping takes table 515 and
    // succeeds; a subsequent 1-table map needs table 516 and returns OutOfMemory.
    let child_p = create(&mut server, foreign_request(port)).expect("child_p");
    let space_p = child_p.address_space;
    let space_p_id = behind(&server, space_p);
    assert_eq!(
        server.call(
            syscall::ADDRESS_SPACE_RESERVE,
            [raw(space_p), slot_515, 3 * PAGE, 0, 0],
        ),
        Ok(slot_515)
    );
    let no_access_515 = MapRequest {
        address: slot_515 + PAGE,
        ..no_access_map
    };
    server.write(PATH_A, &no_access_515.encode());
    assert_eq!(
        server.call(syscall::ADDRESS_SPACE_MAP, [raw(space_p), PATH_A, 0, 0, 0]),
        Ok(slot_515 + PAGE)
    );
    fill_to_514(space_p_id);
    assert_eq!(
        server.call(
            syscall::ADDRESS_SPACE_PROTECT,
            [
                raw(space_p),
                slot_515 + PAGE,
                PAGE,
                Permissions::READ.bits().into(),
                0,
            ],
        ),
        Ok(0)
    );
    let before_over_p = resources();
    server.write(PATH_A, &over_map.encode());
    assert_eq!(
        server.call(syscall::ADDRESS_SPACE_MAP, [raw(space_p), PATH_A, 0, 0, 0]),
        Err(AxiomError::OutOfMemory)
    );
    assert_eq!(
        resources(),
        before_over_p,
        "refused 516th table after protect leaked nothing"
    );
    assert_eq!(end(&mut server, child_p.process), Ok(0));
    server.close(child_p.process).expect("close child_p");
    server.close(space_p).expect("close space_p");

    // Register bounds: jump to 2^46 + 0x1000.
    let child2 = create(&mut server, foreign_request(port)).expect("child2");
    let space2 = behind(&server, child2.address_space);
    let mut code = Pages::new(1).expect("code");
    code.write(0, FOREIGN_JUMP_TARGET).expect("write");
    code.write(16, FOREIGN_SYSCALL_LOOP).expect("write loop");
    address_space::map_new_object(space2, FOREIGN_CODE, Permissions::READ_EXECUTE, code)
        .expect("map code");
    let stack = Pages::new(1).expect("stack");
    address_space::map_new_object(space2, FOREIGN_STACK, Permissions::READ_WRITE, stack)
        .expect("map stack");

    let t = thread_create(&mut server, child2.process, 0).expect("t");
    thread_start_foreign(&mut server, t).expect("start");
    let (start, _) = receive_ready(&mut server, port);
    let regs = with_jump_target(
        foreign_registers(FOREIGN_CODE, FOREIGN_STACK + PAGE),
        FOREIGN_CODE,
        ABOVE_FOREIGN_END,
    );
    assert_eq!(
        answer(&mut server, (port, start.ticket), (RESUME, Some(regs))),
        Ok(0)
    );

    // Jumps to 2^46 + 0x1000 and faults there.
    let (fault, fault_regs) = receive_ready(&mut server, port);
    assert_eq!(
        (
            fault.event,
            fault.class,
            fault.cause,
            fault.access,
            fault.flags
        ),
        (EVENT_FAULT, 1, 1, 4, ADDRESS_VALID | PROCESS_FOREIGN)
    );
    assert_eq!(fault.address, ABOVE_FOREIGN_END);
    assert_eq!(fault.instruction, ABOVE_FOREIGN_END);
    assert_eq!(instruction_pointer(&fault_regs), ABOVE_FOREIGN_END);

    // Answering with the report's own registers (rip = 2^46 + 0x1000) is refused,
    // and the ticket stays valid.
    assert_eq!(
        answer(
            &mut server,
            (port, fault.ticket),
            (RESUME, Some(fault_regs))
        ),
        Err(AxiomError::InvalidArgument)
    );
    for bad_base in invalid_bases(regs, USER_LIMITS.end()) {
        assert_eq!(
            answer(&mut server, (port, fault.ticket), (RESUME, Some(bad_base))),
            Err(AxiomError::InvalidArgument)
        );
    }

    // Resuming WITHOUT registers works, and the thread faults at 2^46 + 0x1000 again.
    assert_eq!(
        answer(&mut server, (port, fault.ticket), (RESUME, None)),
        Ok(0)
    );
    let (fault2, _) = receive_ready(&mut server, port);
    assert_eq!(fault2.instruction, ABOVE_FOREIGN_END);

    // Resuming with rip == USER_LIMITS.end() IS accepted, and faults there.
    let at_end = with_instruction_pointer(regs, USER_LIMITS.end());
    assert_eq!(
        answer(&mut server, (port, fault2.ticket), (RESUME, Some(at_end))),
        Ok(0)
    );
    let (fault3, _) = receive_ready(&mut server, port);
    assert_eq!(fault3.instruction, USER_LIMITS.end());

    // Resuming with a valid code address goes on and reaches int 0x80.
    let at_loop = with_instruction_pointer(regs, FOREIGN_CODE + 16);
    assert_eq!(
        answer(&mut server, (port, fault3.ticket), (RESUME, Some(at_loop))),
        Ok(0)
    );
    let (call, _) = receive_ready(&mut server, port);
    assert_eq!((call.event, call.detail), (EVENT_SYSCALL, SYSCALL_INT80));
    assert_eq!(
        answer(&mut server, (port, call.ticket), (END_THREAD, None)),
        Ok(0)
    );
    assert_eq!(
        server.call(
            syscall::OBJECT_WAIT,
            wait_args(child2.process, Conditions::SETTLED, u64::MAX),
        ),
        holds(Conditions::SETTLED),
    );
}

fn trap_matrix_foreign_and_native() {
    for mode in [TrapMode::Flags, TrapMode::MovSs, TrapMode::LastBytes] {
        for kind in TrapKind::ALL {
            check_foreign_trap(kind, mode);
            check_native_trap(kind, mode);
        }
    }
    check_native_prefixed_syscall();
    check_foreign_syscall_direct_answer_flags();
}

/// `int1` raises a debug trap (vector 1) behind it. QEMU 8.2.2 takes it for an
/// invalid instruction (vector 6), at its own address.
fn is_int1(report: &FaultReport, trap: u64, next: u64) -> bool {
    let seen = (
        report.event,
        report.class,
        report.detail,
        report.instruction,
    );

    seen == (EVENT_FAULT, 6, 1, next) || seen == (EVENT_FAULT, 3, 6, trap)
}

fn check_foreign_trap(kind: TrapKind, mode: TrapMode) {
    let mut server = permitted_proxy();
    let port = make_port(&mut server);
    let child = create(&mut server, foreign_request(port)).expect("foreign child");
    let space = behind(&server, child.address_space);

    let page_end = USER_LIMITS.end();
    let code_page_start = page_end - PAGE;
    let stack_start = code_page_start - 2 * PAGE;
    let (page_bytes, entry, trap_addr, next_addr) = build_trap_page(kind, mode, page_end);

    let mut code = Pages::new(1).expect("code");
    code.write(0, &page_bytes).expect("write");
    address_space::map_new_object(space, code_page_start, Permissions::READ_EXECUTE, code)
        .expect("map code");
    let stack = Pages::new(1).expect("stack");
    address_space::map_new_object(space, stack_start, Permissions::READ_WRITE, stack)
        .expect("map stack");

    let t = thread_create(&mut server, child.process, 0).expect("t");
    thread_start_foreign(&mut server, t).expect("start");
    let (start, _) = receive_ready(&mut server, port);

    // Put a visible-effect native call (EXIT or FAULT_PORT_CREATE) in rax.
    // A foreign thread must never reach native syscall dispatch.
    let call_number = if matches!(kind, TrapKind::Int80 | TrapKind::Syscall) {
        syscall::EXIT
    } else {
        syscall::FAULT_PORT_CREATE
    };
    let ports_before = objects::stats().live(ObjectKind::FaultPort);
    let regs = trap_registers((entry, stack_start + PAGE - 16), (call_number, 42), mode);
    assert_eq!(
        answer(&mut server, (port, start.ticket), (RESUME, Some(regs))),
        Ok(0)
    );

    let (mut report, mut saved) = receive_ready(&mut server, port);
    // Per tests.md, QEMU 8.2.2 may deliver a single-step #DB right after `mov ss`
    // at `trap_addr` before executing the trap instruction (including `int1`,
    // whose own trap reports `next_addr`). Accept and continue. Resuming from
    // that fault clears kernel-owned `NT` before `syscall` runs.
    let mut saw_mov_ss_step = false;
    if mode == TrapMode::MovSs
        && report.event == EVENT_FAULT
        && report.class == 6
        && report.detail == 1
        && report.instruction == trap_addr
    {
        saw_mov_ss_step = true;
        assert_eq!(
            answer(&mut server, (port, report.ticket), (RESUME, None)),
            Ok(0)
        );
        (report, saved) = receive_ready(&mut server, port);
    }

    assert_eq!(
        objects::stats().live(ObjectKind::FaultPort),
        ports_before,
        "foreign {} ({:?}) must not execute native call",
        kind.name(),
        mode
    );
    assert_eq!(report.flags & PROCESS_FOREIGN, PROCESS_FOREIGN);
    assert_eq!(
        saved_flags(&saved),
        EXPECTED_TRAP_RFLAGS,
        "foreign {} ({:?}) preserved every user flag and fixed kernel flags",
        kind.name(),
        mode
    );
    match kind {
        TrapKind::Int80 => {
            assert_eq!(
                (report.event, report.detail, report.instruction),
                (EVENT_SYSCALL, SYSCALL_INT80, next_addr),
                "foreign int 0x80 ({mode:?})"
            );
            assert_eq!(instruction_pointer(&saved), next_addr);
        }
        TrapKind::Syscall => {
            assert_eq!(
                (
                    report.event,
                    report.class,
                    report.cause,
                    report.access,
                    report.address,
                    report.detail,
                    report.instruction,
                ),
                (EVENT_SYSCALL, 0, 0, 0, 0, SYSCALL_INSTRUCTION, next_addr),
                "foreign syscall ({mode:?})"
            );
            let nested_task = if saw_mov_ss_step {
                NestedTask::Cleared
            } else {
                NestedTask::Expected
            };
            check_syscall_trap_registers(&saved, (next_addr, next_addr), nested_task);

            if mode == TrapMode::LastBytes {
                assert_eq!(next_addr, USER_LIMITS.end());
                // Resuming with the reported registers (rip == end) is accepted
                // and immediately faults on the unmapped guard page (E6).
                assert_eq!(
                    answer(&mut server, (port, report.ticket), (RESUME, Some(saved))),
                    Ok(0)
                );
                let (pf, _) = receive_ready(&mut server, port);
                assert_eq!(
                    (
                        pf.event,
                        pf.class,
                        pf.cause,
                        pf.access,
                        pf.address,
                        pf.instruction,
                        pf.flags,
                    ),
                    (
                        EVENT_FAULT,
                        1,
                        1,
                        4,
                        USER_LIMITS.end(),
                        USER_LIMITS.end(),
                        ADDRESS_VALID | PROCESS_FOREIGN
                    )
                );
                report = pf;
            } else if mode == TrapMode::Flags {
                // Resuming without registers preserves TF=1, so the `nop` at
                // `next_addr` raises a single-step `#DB` at `next_addr + 1`.
                assert_eq!(
                    answer(&mut server, (port, report.ticket), (RESUME, None)),
                    Ok(0)
                );
                let (step, step_regs) = receive_ready(&mut server, port);
                assert_eq!(
                    (step.event, step.class, step.detail, step.instruction),
                    (EVENT_FAULT, 6, 1, next_addr + 1)
                );
                // Clearing TF and answering with custom rcx/r11 runs
                // `pushfq; pop rbx; ud2`, verifying all nine remaining user
                // flags stay set, NT/TF/IOPL are clear, and the thread sees
                // the answered rcx and r11.
                let updated = syscall_answer_clear_tf(step_regs);
                assert_eq!(
                    answer(&mut server, (port, step.ticket), (RESUME, Some(updated))),
                    Ok(0)
                );
                let (ud, ud_regs) = receive_ready(&mut server, port);
                assert_eq!(
                    (ud.event, ud.class, ud.detail, ud.instruction),
                    (EVENT_FAULT, 3, 6, next_addr + 3)
                );
                check_syscall_answered_state(&ud_regs);
                report = ud;
            }
        }
        TrapKind::Sysenter => {
            // Intel raises #GP (class 2) with IA32_SYSENTER_CS=0; AMD/qemu64 raises #UD (class 3).
            assert_eq!((report.event, report.instruction), (EVENT_FAULT, trap_addr));
            assert!(
                matches!(report.class, 2 | 3),
                "foreign sysenter ({mode:?}) class {}",
                report.class
            );
        }
        TrapKind::OtherInt | TrapKind::FarCall => {
            assert_eq!(
                (report.event, report.class, report.instruction),
                (EVENT_FAULT, 2, trap_addr),
                "foreign {} ({:?})",
                kind.name(),
                mode
            );
        }
        TrapKind::Int3 => {
            assert_eq!(
                (
                    report.event,
                    report.class,
                    report.detail,
                    report.instruction
                ),
                (EVENT_FAULT, 6, 3, next_addr),
                "foreign int3 ({mode:?})"
            );
        }
        TrapKind::Int1 => {
            assert!(
                is_int1(&report, trap_addr, next_addr),
                "foreign int1 ({mode:?}): {report:?}"
            );
        }
    }

    assert_eq!(
        answer(&mut server, (port, report.ticket), (END_THREAD, None)),
        Ok(0)
    );
    assert_eq!(
        server.call(
            syscall::OBJECT_WAIT,
            wait_args(child.process, Conditions::SETTLED, u64::MAX),
        ),
        holds(Conditions::SETTLED),
    );
}

fn check_native_trap(kind: TrapKind, mode: TrapMode) {
    let (mut monitor, _) = current(&[]);
    let port = make_port(&mut monitor);
    let child = create(&mut monitor, REQUEST).expect("native child");
    let space = behind(&monitor, child.address_space);
    assert_eq!(
        monitor.call(
            syscall::FAULT_BIND,
            [raw(child.process), raw(port), 0, 0, 0]
        ),
        Ok(0)
    );

    let page_end = user::WINDOW_END;
    let code_page_start = page_end - PAGE;
    let stack_start = code_page_start - 2 * PAGE;
    let (page_bytes, entry, trap_addr, next_addr) = build_trap_page(kind, mode, page_end);

    let mut code = Pages::new(1).expect("code");
    code.write(0, &page_bytes).expect("write");
    address_space::map_new_object(space, code_page_start, Permissions::READ_EXECUTE, code)
        .expect("map code");
    let stack = Pages::new(1).expect("stack");
    address_space::map_new_object(space, stack_start, Permissions::READ_WRITE, stack)
        .expect("map stack");

    // Start the native thread at `ud2` (well, start it at a breakpoint or directly at `entry`?
    // For Flags mode we need TF|NT|AC|DF set BEFORE the instruction, so start at a 1-byte `int3`
    // in the stack page? No, code is W^X! Put `int3` at offset 0 of a second code page, receive
    // the breakpoint, and resume with `trap_registers`!)
    let boot_code = code_page_start - 4 * PAGE;
    let mut boot = Pages::new(1).expect("boot");
    boot.write(0, &[0xcc, 0x0f, 0x0b]).expect("write int3");
    address_space::map_new_object(space, boot_code, Permissions::READ_EXECUTE, boot)
        .expect("map boot");

    let t = thread_create(&mut monitor, child.process, 0).expect("t");
    let start = crate::arch::user::ThreadStart {
        entry: boot_code,
        stack: stack_start + PAGE,
        thread_pointer: 0,
        args: [0, 0],
        flags: 0,
        reserved: 0,
    };
    monitor.write(PATH_A, &start.encode());
    assert_eq!(
        monitor.call(syscall::THREAD_START, [raw(t), PATH_A, 0, 0, 0]),
        Ok(0)
    );
    let (bp, _) = receive_ready(&mut monitor, port);
    assert_eq!((bp.event, bp.class, bp.detail), (EVENT_FAULT, 6, 3));

    let ports_before = objects::stats().live(ObjectKind::FaultPort);
    let regs = trap_registers(
        (entry, stack_start + PAGE - 16),
        (syscall::FAULT_PORT_CREATE, 0),
        mode,
    );
    assert_eq!(
        answer(&mut monitor, (port, bp.ticket), (RESUME, Some(regs))),
        Ok(0)
    );

    let (mut report, mut saved) = receive_ready(&mut monitor, port);
    let mut saw_mov_ss_step = false;
    if mode == TrapMode::MovSs
        && report.event == EVENT_FAULT
        && report.class == 6
        && report.detail == 1
        && report.instruction == trap_addr
    {
        saw_mov_ss_step = true;
        assert_eq!(
            answer(&mut monitor, (port, report.ticket), (RESUME, None)),
            Ok(0)
        );
        (report, saved) = receive_ready(&mut monitor, port);
    }

    assert_eq!(
        report.flags & PROCESS_FOREIGN,
        0,
        "native fault lacks foreign flag"
    );
    assert_eq!(
        saved_flags(&saved),
        EXPECTED_TRAP_RFLAGS,
        "native {} ({:?}) preserved every user flag and fixed kernel flags",
        kind.name(),
        mode
    );
    match kind {
        TrapKind::Int80 => {
            // Native int 0x80 executed FAULT_PORT_CREATE and returned into the next
            // instruction (`ud2` or `#DB` or `#PF` at WINDOW_END).
            assert_eq!(
                objects::stats().live(ObjectKind::FaultPort),
                ports_before + 1,
                "native int 0x80 ({mode:?}) executed FAULT_PORT_CREATE"
            );
            let (status, handle_val) = syscall_result(&saved);
            assert_eq!(status, 0);
            assert_ne!(handle_val, 0);
            assert_eq!(report.event, EVENT_FAULT);
            assert_eq!(report.instruction, next_addr);
        }
        TrapKind::Syscall => {
            assert_eq!(objects::stats().live(ObjectKind::FaultPort), ports_before);
            assert_eq!(
                (
                    report.event,
                    report.class,
                    report.cause,
                    report.access,
                    report.detail,
                    report.instruction,
                ),
                (EVENT_FAULT, 3, 0, 0, 6, trap_addr)
            );
            let nested_task = if saw_mov_ss_step {
                NestedTask::Cleared
            } else {
                NestedTask::Expected
            };
            check_syscall_trap_registers(&saved, (trap_addr, next_addr), nested_task);

            if mode == TrapMode::Flags {
                // Resuming without registers re-executes `syscall` at `trap_addr`
                // and faults again rather than skipping past it. The kernel
                // supplied fixed kernel-owned bits (NT=0) on return.
                assert_eq!(
                    answer(&mut monitor, (port, report.ticket), (RESUME, None)),
                    Ok(0)
                );
                let (again, again_regs) = receive_ready(&mut monitor, port);
                assert_eq!(objects::stats().live(ObjectKind::FaultPort), ports_before);
                assert_eq!(
                    (again.event, again.class, again.detail, again.instruction),
                    (EVENT_FAULT, 3, 6, trap_addr)
                );
                check_syscall_trap_registers(
                    &again_regs,
                    (trap_addr, next_addr),
                    NestedTask::Cleared,
                );
            }
        }
        TrapKind::Sysenter => {
            assert_eq!(objects::stats().live(ObjectKind::FaultPort), ports_before);
            assert_eq!((report.event, report.instruction), (EVENT_FAULT, trap_addr));
            assert!(
                matches!(report.class, 2 | 3),
                "native sysenter ({mode:?}) class {}",
                report.class
            );
        }
        TrapKind::OtherInt | TrapKind::FarCall => {
            assert_eq!(objects::stats().live(ObjectKind::FaultPort), ports_before);
            assert_eq!(
                (report.event, report.class, report.instruction),
                (EVENT_FAULT, 2, trap_addr)
            );
        }
        TrapKind::Int3 => {
            assert_eq!(objects::stats().live(ObjectKind::FaultPort), ports_before);
            assert_eq!(
                (
                    report.event,
                    report.class,
                    report.detail,
                    report.instruction
                ),
                (EVENT_FAULT, 6, 3, next_addr),
                "native int3 ({mode:?})"
            );
        }
        TrapKind::Int1 => {
            assert_eq!(objects::stats().live(ObjectKind::FaultPort), ports_before);
            assert!(
                is_int1(&report, trap_addr, next_addr),
                "native int1 ({mode:?}): {report:?}"
            );
        }
    }

    assert_eq!(end(&mut monitor, child.process), Ok(0));
    assert_eq!(
        monitor.call(
            syscall::OBJECT_WAIT,
            wait_args(child.process, Conditions::SETTLED, u64::MAX),
        ),
        holds(Conditions::SETTLED),
    );
}

fn check_native_prefixed_syscall() {
    let (mut monitor, _) = current(&[]);
    let port = make_port(&mut monitor);
    let child = create(&mut monitor, REQUEST).expect("native child");
    let space = behind(&monitor, child.address_space);
    assert_eq!(
        monitor.call(
            syscall::FAULT_BIND,
            [raw(child.process), raw(port), 0, 0, 0]
        ),
        Ok(0)
    );

    let page_end = user::WINDOW_END;
    let code_page_start = page_end - PAGE;
    let stack_start = code_page_start - 2 * PAGE;
    let (page_bytes, entry, opcode_addr, next_addr) = build_prefixed_syscall_page(page_end);

    let mut code = Pages::new(1).expect("code");
    code.write(0, &page_bytes).expect("write");
    address_space::map_new_object(space, code_page_start, Permissions::READ_EXECUTE, code)
        .expect("map code");
    let stack = Pages::new(1).expect("stack");
    address_space::map_new_object(space, stack_start, Permissions::READ_WRITE, stack)
        .expect("map stack");

    let boot_code = code_page_start - 4 * PAGE;
    let mut boot = Pages::new(1).expect("boot");
    boot.write(0, &[0xcc, 0x0f, 0x0b]).expect("write int3");
    address_space::map_new_object(space, boot_code, Permissions::READ_EXECUTE, boot)
        .expect("map boot");

    let t = thread_create(&mut monitor, child.process, 0).expect("t");
    let start = crate::arch::user::ThreadStart {
        entry: boot_code,
        stack: stack_start + PAGE,
        thread_pointer: 0,
        args: [0, 0],
        flags: 0,
        reserved: 0,
    };
    monitor.write(PATH_A, &start.encode());
    assert_eq!(
        monitor.call(syscall::THREAD_START, [raw(t), PATH_A, 0, 0, 0]),
        Ok(0)
    );
    let (bp, _) = receive_ready(&mut monitor, port);
    assert_eq!((bp.event, bp.class, bp.detail), (EVENT_FAULT, 6, 3));

    let ports_before = objects::stats().live(ObjectKind::FaultPort);
    let regs = trap_registers(
        (entry, stack_start + PAGE - 16),
        (syscall::FAULT_PORT_CREATE, 0),
        TrapMode::Flags,
    );
    assert_eq!(
        answer(&mut monitor, (port, bp.ticket), (RESUME, Some(regs))),
        Ok(0)
    );

    // `48 0f 05` (`rex.w syscall`) reports the two-byte `0f 05` opcode (`rcx - 2`),
    // one byte past the REX prefix, with `rcx == next_addr`.
    let (report, saved) = receive_ready(&mut monitor, port);
    assert_eq!(objects::stats().live(ObjectKind::FaultPort), ports_before);
    assert_eq!(report.flags & PROCESS_FOREIGN, 0);
    assert_eq!(
        (
            report.event,
            report.class,
            report.cause,
            report.access,
            report.detail,
            report.instruction,
        ),
        (EVENT_FAULT, 3, 0, 0, 6, opcode_addr)
    );
    check_syscall_trap_registers(&saved, (opcode_addr, next_addr), NestedTask::Expected);

    // Resuming without registers retries at `opcode_addr` (the unprefixed `0f 05`)
    // and reports the same fault address with kernel-owned `NT` cleared.
    assert_eq!(
        answer(&mut monitor, (port, report.ticket), (RESUME, None)),
        Ok(0)
    );
    let (again, again_regs) = receive_ready(&mut monitor, port);
    assert_eq!(objects::stats().live(ObjectKind::FaultPort), ports_before);
    assert_eq!(
        (again.event, again.class, again.detail, again.instruction),
        (EVENT_FAULT, 3, 6, opcode_addr)
    );
    check_syscall_trap_registers(&again_regs, (opcode_addr, next_addr), NestedTask::Cleared);

    assert_eq!(end(&mut monitor, child.process), Ok(0));
    assert_eq!(
        monitor.call(
            syscall::OBJECT_WAIT,
            wait_args(child.process, Conditions::SETTLED, u64::MAX),
        ),
        holds(Conditions::SETTLED),
    );
}

fn check_foreign_syscall_direct_answer_flags() {
    let mut server = permitted_proxy();
    let port = make_port(&mut server);
    let child = create(&mut server, foreign_request(port)).expect("foreign child");
    let space = behind(&server, child.address_space);

    let page_end = USER_LIMITS.end();
    let code_page_start = page_end - PAGE;
    let stack_start = code_page_start - 2 * PAGE;
    let (page_bytes, entry, next_addr) = build_direct_syscall_flags_page(page_end);

    let mut code = Pages::new(1).expect("code");
    code.write(0, &page_bytes).expect("write");
    address_space::map_new_object(space, code_page_start, Permissions::READ_EXECUTE, code)
        .expect("map code");
    let stack = Pages::new(1).expect("stack");
    address_space::map_new_object(space, stack_start, Permissions::READ_WRITE, stack)
        .expect("map stack");

    let t = thread_create(&mut server, child.process, 0).expect("t");
    thread_start_foreign(&mut server, t).expect("start");
    let (start, _) = receive_ready(&mut server, port);

    let regs = trap_registers(
        (entry, stack_start + PAGE - 16),
        (syscall::EXIT, 42),
        TrapMode::Flags,
    );
    assert_eq!(
        answer(&mut server, (port, start.ticket), (RESUME, Some(regs))),
        Ok(0)
    );

    let (report, saved) = receive_ready(&mut server, port);
    assert_eq!(
        (report.event, report.detail, report.instruction),
        (EVENT_SYSCALL, SYSCALL_INSTRUCTION, next_addr)
    );
    check_syscall_trap_registers(&saved, (next_addr, next_addr), NestedTask::Expected);

    // Answer the `syscall` ticket directly with changed user flags (clearing
    // TF, DF, and CF) and forbidden kernel bits (IOPL=3, NT=1, VM=1, IF=0).
    // No single-step `#DB` occurs; the first user instruction (`pushfq`) reads
    // the answered flags into `rbx`, then `ud2` faults at `next_addr + 2`.
    let updated = syscall_direct_answer_flags(saved);
    assert_eq!(
        answer(&mut server, (port, report.ticket), (RESUME, Some(updated))),
        Ok(0)
    );
    let (ud, ud_regs) = receive_ready(&mut server, port);
    assert_eq!(
        (ud.event, ud.class, ud.detail, ud.instruction),
        (EVENT_FAULT, 3, 6, next_addr + 2)
    );
    check_syscall_direct_answer_flags(&ud_regs);

    assert_eq!(
        answer(&mut server, (port, ud.ticket), (END_THREAD, None)),
        Ok(0)
    );
    assert_eq!(
        server.call(
            syscall::OBJECT_WAIT,
            wait_args(child.process, Conditions::SETTLED, u64::MAX),
        ),
        holds(Conditions::SETTLED),
    );
}
