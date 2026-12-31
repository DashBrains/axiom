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
use abi::process::{ExitInfo, Name, ProcessRequest};
use abi::version::Version;
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, user};

use crate::arch::paging::{MAX_USER_TABLES, USER_LIMITS};
use crate::arch::testing::{
    FOREIGN_JUMP_TARGET, FOREIGN_SYSCALL_LOOP, NestedTask, TrapKind, TrapMode, build_trap_page,
    check_syscall_answered_state, check_syscall_trap_registers, foreign_registers,
    instruction_pointer, invalid_bases, syscall_answer_clear_tf, syscall_result, trap_registers,
    with_instruction_pointer, with_jump_target,
};
use crate::arch::user::Registers;
use crate::memory::Pages;
use crate::objects::{self, address_space};
use crate::process;
use crate::tests::checks::Checks;
use crate::tests::delegated::{
    REQUEST, behind, create, end, exit_info, install_args, thread_create,
};
use crate::tests::hooks::{
    MappingPause, hold_mapping_at, mapping_is_held, registrations, resources, turns_until, warm_up,
};
use crate::tests::msg::{copying, current, handle, holds, moving, wait_args};
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, raw};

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
    ] {
        test();
        checks
            .check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    checks.finish();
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
    // Void ticket with foreign-range rip -> NotFound (row 7 before row 9).
    let foreign_regs = foreign_registers(0x2000_0000_0000, 0);
    assert_eq!(
        answer(
            &mut server,
            (port, start.ticket + 1),
            (RESUME, Some(foreign_regs))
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

    // Valid answer (END_THREAD) works, and answering the same ticket twice -> NotFound.
    assert_eq!(
        answer(&mut server, (port, start.ticket), (END_THREAD, None)),
        Ok(0)
    );
    assert_eq!(
        answer(&mut server, (port, start.ticket), (END_THREAD, None)),
        Err(AxiomError::NotFound)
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
    let child_id = behind(&server, child.process);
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

    // Fill the foreign space to 514 private tables so one more 2-table operation
    // needs table 516 (MAX_USER_TABLES = 515) and returns OutOfMemory cleanly.
    // Reserve a 3-page range and back its middle page with no-access mapping first.
    let probe_base = 127u64 << 39;
    assert_eq!(
        server.call(
            syscall::ADDRESS_SPACE_RESERVE,
            [raw(space), probe_base, 3 * PAGE, 0, 0],
        ),
        Ok(probe_base)
    );
    let no_access_map = MapRequest {
        object: raw(mem),
        offset: 0,
        length: PAGE,
        address: probe_base + PAGE,
        permissions: Permissions::NONE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        flags: abi::memory::MAP_IN_RESERVED,
        reserved: 0,
    };
    server.write(PATH_A, &no_access_map.encode());
    assert_eq!(
        server.call(syscall::ADDRESS_SPACE_MAP, [raw(space), PATH_A, 0, 0, 0]),
        Ok(probe_base + PAGE)
    );

    // Prepare 513 tables across PML4 entries 1..=126 (each fresh PML4 entry adds 3
    // tables: PDPT + PD + PT; 1 + 126*3 = 379, then add 135 more L1/L2 tables).
    let root = objects::with_objects(|arena, _| {
        arena
            .get(space_id)
            .expect("space")
            .as_address_space()
            .expect("live")
            .root()
    });
    let mut tables_added = 1u64; // root already counts as 1
    let mut slot_l4 = 1u64;
    while tables_added + 3 < MAX_USER_TABLES && slot_l4 < 126 {
        let addr = slot_l4 << 39;
        let span = mapping_table::Span::new(addr, PAGE).expect("span");
        crate::memory::prepare_user_range(crate::arch::paging::UserRange { root, span }, || {
            Ok::<(), AxiomError>(())
        })
        .expect("prepare l4");
        tables_added += 3;
        slot_l4 += 1;
    }
    let mut l2 = 1u64;
    while tables_added + 2 < MAX_USER_TABLES {
        let addr = (1u64 << 39) + (l2 << 30);
        let span = mapping_table::Span::new(addr, PAGE).expect("span");
        crate::memory::prepare_user_range(crate::arch::paging::UserRange { root, span }, || {
            Ok::<(), AxiomError>(())
        })
        .expect("prepare l2");
        tables_added += 2;
        l2 += 1;
    }
    let mut l1 = 1u64;
    while tables_added < MAX_USER_TABLES - 1 {
        let addr = (1u64 << 39) + (l1 << 21);
        let span = mapping_table::Span::new(addr, PAGE).expect("span");
        crate::memory::prepare_user_range(crate::arch::paging::UserRange { root, span }, || {
            Ok::<(), AxiomError>(())
        })
        .expect("prepare l1");
        tables_added += 1;
        l1 += 1;
    }
    assert_eq!(tables_added, MAX_USER_TABLES - 1);

    let before_over = resources();
    // Map at fresh PML4 entry 126 needs 3 tables (would reach 517 > 515) -> OutOfMemory.
    let over_map = MapRequest {
        object: raw(mem),
        offset: 0,
        length: PAGE,
        address: 126u64 << 39,
        permissions: Permissions::READ_WRITE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        flags: 0,
        reserved: 0,
    };
    server.write(PATH_A, &over_map.encode());
    assert_eq!(
        server.call(syscall::ADDRESS_SPACE_MAP, [raw(space), PATH_A, 0, 0, 0]),
        Err(AxiomError::OutOfMemory)
    );
    // Protect of reserved no-access mapping at PML4 entry 127 needs 3 tables -> OutOfMemory.
    assert_eq!(
        server.call(
            syscall::ADDRESS_SPACE_PROTECT,
            [
                raw(space),
                probe_base + PAGE,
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
        "refused table allocations leaked nothing"
    );
    assert_eq!(end(&mut server, child.process), Ok(0));
    server.close(child.process).expect("close child");
    server.close(space).expect("close space");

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
    // at `trap_addr` before executing the trap instruction. Accept and continue.
    // Resuming from that fault clears kernel-owned `NT` before `syscall` runs.
    let mut saw_mov_ss_step = false;
    if mode == TrapMode::MovSs
        && report.event == EVENT_FAULT
        && report.class == 6
        && report.instruction == trap_addr
        && kind != TrapKind::Int1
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
                    (step.event, step.class, step.instruction),
                    (EVENT_FAULT, 6, next_addr + 1)
                );
                // Clearing TF and answering with custom rcx/r11 runs
                // `pushfq; pop rbx; ud2`, verifying AC/DF/IF stay set, NT/TF
                // are clear, and the thread sees the answered rcx and r11.
                let updated = syscall_answer_clear_tf(step_regs);
                assert_eq!(
                    answer(&mut server, (port, step.ticket), (RESUME, Some(updated))),
                    Ok(0)
                );
                let (ud, ud_regs) = receive_ready(&mut server, port);
                assert_eq!(
                    (ud.event, ud.class, ud.instruction),
                    (EVENT_FAULT, 3, next_addr + 3)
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
                (report.event, report.class, report.instruction),
                (EVENT_FAULT, 6, next_addr),
                "foreign int3 ({mode:?})"
            );
        }
        TrapKind::Int1 => {
            assert_eq!(
                (report.event, report.class),
                (EVENT_FAULT, 6),
                "foreign int1 ({mode:?})"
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
    assert_eq!((bp.event, bp.class), (EVENT_FAULT, 6));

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
        && report.instruction == trap_addr
        && kind != TrapKind::Int1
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
                (report.event, report.class, report.instruction),
                (EVENT_FAULT, 6, next_addr)
            );
        }
        TrapKind::Int1 => {
            assert_eq!(objects::stats().live(ObjectKind::FaultPort), ports_before);
            assert_eq!((report.event, report.class), (EVENT_FAULT, 6));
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
