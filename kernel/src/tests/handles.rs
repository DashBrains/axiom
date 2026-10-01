//! `test-handles`: the M9 handle syscalls from ring 3. `duplicate` grants a
//! subset and never escalates, `close` invalidates, a double close fails,
//! `yield` returns, and references return to their baseline afterwards.

use abi::{AxiomError, Rights, syscall};

use crate::arch::ring3::UserReturn;
use crate::arch::ring3::programs::Program;
use crate::console::println;
use crate::objects;
use crate::process::usermode::UserContext;

fn exited(code: u64) -> Result<UserReturn, AxiomError> {
    Ok(UserReturn::Exited(code))
}

/// Runs `program` with a console handle delegated with `rights` in `rdi`
/// and `second` in `rsi`.
fn run(program: Program, rights: Rights, second: u64) -> Result<UserReturn, AxiomError> {
    let mut context = UserContext::new()?;
    let console = context.delegate_console(rights)?;
    context.run(program, [u64::from(console.to_raw()), second, 0, 0])
}

pub fn run_all() {
    let console = objects::boot_handles().expect("boot handles").console;
    let references = objects::references(console).expect("references");
    let mut checks = 0;
    let mut pass = |name: &str| {
        checks += 1;
        println!("handles: {name} ok");
    };
    let duplicate_failed = |error: AxiomError| exited(100 + u64::from(error.code()));

    let write_only = Rights::WRITE.bits().into();
    assert_eq!(
        run(
            Program::DupWrite,
            Rights::WRITE | Rights::DUPLICATE,
            write_only
        ),
        exited(syscall::STATUS_OK)
    );
    pass("duplicate with a subset of rights, then write through the copy");

    let escalate = (Rights::WRITE | Rights::READ).bits().into();
    assert_eq!(
        run(
            Program::DupWrite,
            Rights::WRITE | Rights::DUPLICATE,
            escalate
        ),
        duplicate_failed(AxiomError::AccessDenied)
    );
    pass("duplicate cannot add rights");

    assert_eq!(
        run(Program::DupWrite, Rights::WRITE, write_only),
        duplicate_failed(AxiomError::AccessDenied)
    );
    pass("duplicate needs the DUPLICATE right");

    assert_eq!(
        run(Program::DupWrite, Rights::WRITE | Rights::DUPLICATE, 1 << 8),
        duplicate_failed(AxiomError::InvalidArgument)
    );
    pass("duplicate rejects unknown rights bits");

    let invalid = u64::from(AxiomError::InvalidHandle.code());
    assert_eq!(
        run(Program::CloseTwice, Rights::WRITE, 0),
        exited(syscall::STATUS_OK | invalid << 8 | invalid << 16)
    );
    pass("close invalidates; a second close and a later write fail");

    let context = UserContext::new().expect("context");
    assert_eq!(
        context.run(Program::Probe, [syscall::YIELD, 0, 0, 0]),
        exited(syscall::STATUS_OK)
    );
    pass("yield returns");

    assert_eq!(
        objects::references(console),
        Ok(references),
        "every child reference to the console was released"
    );
    pass("console references back to baseline");

    println!("test handles: {checks} checks passed");
}
