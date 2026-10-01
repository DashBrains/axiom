//! `test-user-negative`: every rejected syscall argument, handle misuse, and
//! contained ring-3 fault from M7's acceptance list. Each check runs a fresh
//! user context; the kernel must survive all of them.

use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, user};

use crate::arch::ring3::programs::Program;
use crate::arch::ring3::{self, FaultKind, UserReturn};
use crate::console::println;
use crate::memory;
use crate::memory::heap::HEAP_START;
use crate::objects;
use crate::process::usermode::{self, CODE_BASE, STACK_PAGES, STACK_TOP, UserContext};
use crate::scheduler::clock;

/// The hello message sits at the start of the program image.
const MESSAGE_LEN: u64 = 18;
const UNMAPPED_USER: u64 = user::WINDOW_START + 0x10_0000;
/// A kernel data address for the supervisor-only check.
static KERNEL_DATA: u64 = 0;

pub fn run() {
    let mut checks = 0;
    let mut pass = |name: &str| {
        checks += 1;
        println!("user-negative: {name} ok");
    };

    // The probe program itself works: a valid write succeeds.
    assert_eq!(
        write_with(Rights::WRITE, CODE_BASE, MESSAGE_LEN),
        status_ok()
    );
    pass("valid write");

    // Buffers.
    let invalid = status(AxiomError::InvalidArgument);
    assert_eq!(write_with(Rights::WRITE, HEAP_START, 8), invalid);
    pass("kernel buffer");
    assert_eq!(write_with(Rights::WRITE, UNMAPPED_USER, 8), invalid);
    pass("unmapped buffer");
    assert_eq!(write_with(Rights::WRITE, u64::MAX - 7, 16), invalid);
    pass("overflowing buffer");
    assert_eq!(write_with(Rights::WRITE, user::WINDOW_END - 4, 8), invalid);
    pass("buffer leaving the window");
    assert_eq!(
        write_with(Rights::WRITE, CODE_BASE, syscall::MAX_WRITE_LEN + 1),
        invalid
    );
    pass("oversized buffer");

    // Handles.
    let mut context = UserContext::new().expect("context");
    let stale = context.delegate_console(Rights::WRITE).expect("delegate");
    context.close(stale).expect("close");
    assert_eq!(
        probe(
            context,
            syscall::WRITE,
            stale.to_raw().into(),
            CODE_BASE,
            MESSAGE_LEN
        ),
        status(AxiomError::InvalidHandle)
    );
    pass("stale handle");

    let mut context = UserContext::new().expect("context");
    let task = context
        .grant(
            ObjectKind::Task,
            Rights::READ | Rights::WRITE,
            objects::boot_handles().expect("boot handles").shell,
        )
        .expect("grant");
    assert_eq!(
        probe(
            context,
            syscall::WRITE,
            task.to_raw().into(),
            CODE_BASE,
            MESSAGE_LEN
        ),
        status(AxiomError::WrongKind)
    );
    pass("wrong-kind handle");

    assert_eq!(
        write_with(Rights::READ, CODE_BASE, MESSAGE_LEN),
        status(AxiomError::AccessDenied)
    );
    pass("read-only handle");

    // Kernel handle values mean nothing in the user table. The delegated
    // console collides numerically with the kernel's console handle (values
    // are per-table identifiers), so use kernel handles with no counterpart.
    let boot = objects::boot_handles().expect("boot handles");
    let collides = {
        let mut context = UserContext::new().expect("context");
        let delegated = context.delegate_console(Rights::WRITE).expect("delegate");
        delegated == boot.console
    };
    for kernel_handle in [boot.shell, boot.heap] {
        let mut context = UserContext::new().expect("context");
        context.delegate_console(Rights::WRITE).expect("delegate");
        assert_eq!(
            probe(
                context,
                syscall::WRITE,
                kernel_handle.to_raw().into(),
                CODE_BASE,
                8
            ),
            status(AxiomError::InvalidHandle)
        );
    }
    pass("kernel handle values not delegated");
    println!(
        "user-negative: delegated console value equals the kernel's console value: {collides}"
    );

    let mut context = UserContext::new().expect("context");
    context.delegate_console(Rights::WRITE).expect("delegate");
    assert_eq!(
        probe(context, syscall::WRITE, 1 << 40, CODE_BASE, MESSAGE_LEN),
        status(AxiomError::InvalidHandle)
    );
    pass("handle value wider than 32 bits");

    assert_eq!(
        probe(UserContext::new().expect("context"), 99, 0, 0, 0),
        status(AxiomError::InvalidArgument)
    );
    pass("unknown syscall");

    // Contained faults.
    expect_fault(
        run_program(Program::InvalidOpcode, 0),
        FaultKind::InvalidOpcode,
        None,
    );
    pass("#UD contained");
    expect_fault(
        run_program(Program::Privileged, 0),
        FaultKind::GeneralProtection,
        None,
    );
    pass("#GP (privileged instruction) contained");
    expect_fault(
        run_program(Program::DivideByZero, 0),
        FaultKind::DivideError,
        None,
    );
    pass("#DE contained");
    let selector = ring3::not_present_user_data().expect("test segment");
    expect_fault(
        run_program(Program::LoadSs, u64::from(selector)),
        FaultKind::StackSegment,
        None,
    );
    pass("#SS (not-present stack segment) contained");
    // A non-canonical stack access raises #SS on hardware, #GP under QEMU
    // 11.1 TCG, and a page fault under QEMU 8.2 TCG. The property under test
    // is containment, so any fault kind passes; the report says which one.
    match run_program(Program::BadStack, 0) {
        Ok(UserReturn::Faulted { kind, .. }) => {
            println!("user-negative: non-canonical stack reported as {kind:?}");
        }
        other => panic!("non-canonical stack not contained: {other:?}"),
    }
    pass("non-canonical stack contained");
    expect_fault(
        run_program(Program::Load, UNMAPPED_USER),
        FaultKind::PageFault,
        Some(UNMAPPED_USER),
    );
    pass("#PF on an unmapped user page contained");
    expect_fault(
        run_program(Program::Load, HEAP_START),
        FaultKind::PageFault,
        Some(HEAP_START),
    );
    pass("#PF on a kernel page contained");
    expect_fault(
        run_program(Program::Store, CODE_BASE),
        FaultKind::PageFault,
        Some(CODE_BASE),
    );
    pass("#PF on a write to user code (W^X) contained");
    let stack_page = STACK_TOP - user::PAGE_SIZE;
    expect_fault(
        run_program(Program::Jump, stack_page),
        FaultKind::PageFault,
        Some(stack_page),
    );
    pass("#PF on executing the user stack (NX) contained");
    let guard = STACK_TOP - (STACK_PAGES + 1) * user::PAGE_SIZE;
    expect_fault(
        run_program(Program::Load, guard),
        FaultKind::PageFault,
        Some(guard),
    );
    pass("#PF on the stack guard page contained");

    // Permissions as the hardware sees them.
    let before = memory::stats().expect("memory stats").user_pages;
    let context = UserContext::new().expect("context");
    let code = context
        .user_access(CODE_BASE)
        .expect("code mapped for user");
    let stack = context
        .user_access(stack_page)
        .expect("stack mapped for user");
    assert!(code.executable && !code.writable, "code must be R+X");
    assert!(stack.writable && !stack.executable, "stack must be R+W+NX");
    let kernel_code = run as fn() as usize as u64;
    for kernel_address in [kernel_code, HEAP_START, &raw const KERNEL_DATA as u64] {
        assert!(
            context.user_access(kernel_address).is_none(),
            "kernel address {kernel_address:#x} is user-accessible"
        );
    }
    let kernel_root = memory::kernel_root().expect("kernel root");
    assert!(
        memory::user_access(kernel_root, CODE_BASE).is_none(),
        "user pages must not appear in the kernel's own table"
    );
    drop(context);
    assert_eq!(
        memory::stats().expect("memory stats").user_pages,
        before,
        "teardown unmaps"
    );
    pass("user pages W^X and kernel pages supervisor-only");

    // The kernel is still responsive.
    assert_eq!(usermode::run_hello(), Ok(UserReturn::Exited(7)));
    let now = clock::ticks();
    while clock::ticks() == now {
        core::hint::spin_loop();
    }
    pass("kernel responsive afterwards");

    println!("test user-negative: {checks} checks passed");
}

fn status(error: AxiomError) -> Result<UserReturn, AxiomError> {
    Ok(UserReturn::Exited(u64::from(error.code())))
}

fn status_ok() -> Result<UserReturn, AxiomError> {
    Ok(UserReturn::Exited(syscall::STATUS_OK))
}

/// `write` through a console handle delegated with `rights`.
fn write_with(rights: Rights, pointer: u64, length: u64) -> Result<UserReturn, AxiomError> {
    let mut context = UserContext::new()?;
    let console: Handle = context.delegate_console(rights)?;
    probe(
        context,
        syscall::WRITE,
        console.to_raw().into(),
        pointer,
        length,
    )
}

fn probe(
    context: UserContext,
    number: u64,
    a0: u64,
    a1: u64,
    a2: u64,
) -> Result<UserReturn, AxiomError> {
    context.run(Program::Probe, [number, a0, a1, a2])
}

fn run_program(program: Program, argument: u64) -> Result<UserReturn, AxiomError> {
    UserContext::new()?.run(program, [argument, 0, 0, 0])
}

fn expect_fault(result: Result<UserReturn, AxiomError>, expected: FaultKind, address: Option<u64>) {
    match result {
        Ok(UserReturn::Faulted {
            kind,
            address: fault_address,
            ..
        }) => {
            assert_eq!(kind, expected);
            if let Some(address) = address {
                assert_eq!(fault_address, address, "fault address");
            }
        }
        other => panic!("expected {expected:?}, got {other:?}"),
    }
}
