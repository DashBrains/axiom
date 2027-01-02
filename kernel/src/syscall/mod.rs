//! System calls: the dispatcher and the helpers every syscall
//! shares (U6, U7).
//!
//! The scheduler knows the process that runs on this CPU. Syscalls run on
//! the thread's own kernel stack and are never preempted (S1). `read`,
//! `sleep`, `wait`, `receive`, `wait_any`, `object_wait`, `channel_call`,
//! `thread_wait`, `device_wait`, `interrupt_wait`, `atomic_wait`, and `wait_set_wait` can
//! block. File calls, including a final file close and releases of file handles, can wait
//! for file or disk turns. A call with a buffer can also wait for an absent page. A thread
//! releases its locks before it waits or gives up the CPU (S2).

use abi::{AxiomError, Handle, Rights, syscall};
use object_arena::ObjectId;

use crate::arch::user::THREAD_SET_POINTER;
use crate::devices::{self, entropy};
use crate::objects::wait::{self, CallError, Pause};
use crate::objects::{self, HandleState, ObjectArena, ProcessHandles};
use crate::scheduler::{self, Block, CallerIdentity, clock::ticks};
use user_memory::{MAX_COPY, UserBuffer, Write, complete};

mod atomic;
mod clock;
mod console;
mod device;
mod fault;
mod fs;
mod handles;
mod ipc;
mod memory;
mod message_call;
mod messages;
#[cfg(feature = "test-smp-ipc")]
pub(crate) use messages::{
    LocalFallback, local_call_commits, local_call_starts, local_commits, local_fallbacks,
};
mod net;
mod object_wait;
mod process;
mod threads;
mod user_memory;
mod wait_set;

/// Closes a handle as another thread of `process` would (the copy tests).
#[cfg(any(
    feature = "test-user-copy",
    feature = "test-stop",
    feature = "test-smp-ipc",
    feature = "test-msg-call",
    feature = "test-waitset"
))]
pub(crate) use handles::close as close_handle;

/// Sends as a second thread of the specified caller in a guest fixture.
#[cfg(any(feature = "test-msg-call", feature = "test-stop"))]
pub(crate) fn send_as(process: ObjectId, args: [u64; 5]) -> Result<u64, CallError> {
    let [end, bytes, len, grants, count] = args;
    messages::send(process, end, bytes, len, grants, count)
}

/// Wakes as a thread of `process` would, while no program runs.
#[cfg(feature = "test-futex")]
pub(crate) fn wake_as(process: ObjectId, args: [u64; 3]) -> Result<u64, CallError> {
    let [address, count, flags] = args;
    atomic::wake(process, address, count, flags)
}

/// Dispatches a decoded user call on the running thread's kernel stack.
/// IRQs may run during a call. The timer leaves the call running (S1),
/// and the call releases every lock before yielding (S2).
pub(crate) fn handle(number: u64, args: [u64; 6]) -> (u64, u64) {
    #[cfg(feature = "linux-cost-hooks")]
    crate::tests::linux_cost::native(number);
    #[cfg(feature = "test-udev-driver")]
    crate::tests::hooks::note_user_call(number);
    let result = dispatch(number, args);
    #[cfg(feature = "test-delegate-spawn")]
    if result.is_ok() {
        crate::tests::delegate_spawn::after_call(number, args);
    }
    #[cfg(feature = "test-delegate-smp")]
    crate::tests::delegate_smp::after_syscall(number);
    match result {
        Ok(value) => (syscall::STATUS_OK, value),
        Err(CallError::Failed(error)) => (u64::from(error.code()), 0),
        // The thread stops before it returns to its program.
        Err(CallError::Ended) => (syscall::STATUS_OK, 0),
    }
}

fn dispatch(number: u64, args: [u64; 6]) -> Result<u64, CallError> {
    let [arg0, arg1, arg2, arg3, arg4, _] = args;
    let caller = scheduler::running_caller().ok_or(AxiomError::Busy)?;
    #[cfg(feature = "test-smp")]
    let ended_during_entry =
        number == syscall::ADDRESS_SPACE_SELF && crate::tests::smp::caller_entered();
    let process = caller.process;
    if number >= syscall::PROVISIONAL {
        let result = if caller.version.has_provisional_calls() {
            provisional(process, number, args)
        } else {
            Err(AxiomError::InvalidArgument.into())
        };
        #[cfg(feature = "test-smp")]
        if ended_during_entry {
            assert!(matches!(
                result,
                Err(CallError::Failed(AxiomError::NotFound))
            ));
        }
        return result;
    }

    match number {
        syscall::WRITE => console::write(process, arg0, arg1, arg2),
        syscall::EXIT => {
            crate::process::exit(process, arg0);
            Err(CallError::Ended)
        }
        syscall::CLOSE => {
            handles::close(process, arg0)?;
            Ok(0)
        }
        syscall::DUPLICATE => Ok(handles::duplicate(process, arg0, arg1)?),
        syscall::YIELD => {
            scheduler::yield_now();
            Ok(0)
        }
        syscall::READ => console::read(process, arg0, arg1, arg2),
        syscall::SLEEP => sleep(arg0),
        syscall::OPEN => fs::open(process, arg0, arg1, arg2, arg3),
        syscall::SEEK => fs::seek(process, arg0, arg1, arg2),
        syscall::TRUNCATE => fs::truncate(process, arg0, arg1),
        syscall::STAT => fs::stat(process, arg0, arg1),
        syscall::READDIR => fs::readdir(process, arg0, arg1, arg2, arg3),
        syscall::MKDIR => fs::mkdir(process, arg0, arg1, arg2),
        syscall::UNLINK => fs::unlink(process, arg0, arg1, arg2),
        syscall::RMDIR => fs::rmdir(process, arg0, arg1, arg2),
        syscall::RENAME => fs::rename(process, arg0, arg1, arg2, arg3, arg4),
        syscall::SPAWN => process::spawn(process, arg0, arg1, arg2, arg3, arg4),
        syscall::WAIT => process::wait(process, arg0, arg1),
        syscall::SYNC => Ok(fs::sync(process, arg0)?),
        syscall::CHANNEL => Ok(ipc::channel(process)?),
        syscall::SEND => ipc::send(process, arg0, arg1, arg2, arg3, arg4),
        syscall::RECEIVE => ipc::receive(process, arg0, arg1, arg2, arg3, arg4),
        syscall::WAIT_ANY => ipc::wait_any(process, arg0, arg1, arg2),
        syscall::NET_SEND => net::send(process, arg0, arg1, arg2),
        syscall::NET_RECEIVE => net::receive(process, arg0, arg1, arg2),
        syscall::NET_INFO => net::info(process, arg0, arg1),
        syscall::TICKS => Ok(ticks()),
        syscall::TIME => {
            let now = objects::with_objects(|_, _| devices::wall_clock::now());
            Ok(now.ok_or(AxiomError::Unavailable)?)
        }
        syscall::RANDOM => random(process, arg0, arg1),
        _ => Err(AxiomError::InvalidArgument.into()),
    }
}

/// The calls that only a program built for this ABI version reaches (ADR 0044).
/// For every other program they do not exist.
fn provisional(process: ObjectId, number: u64, args: [u64; 6]) -> Result<u64, CallError> {
    let [arg0, arg1, arg2, arg3, arg4, _] = args;
    match number {
        syscall::MEMORY_CREATE => memory::create(process, arg0, arg1, arg2),
        syscall::MEMORY_INFO => memory::info(process, arg0, arg1),
        syscall::ADDRESS_SPACE_SELF => Ok(memory::own_space(process)?),
        syscall::ADDRESS_SPACE_INFO => memory::space_info(process, arg0, arg1),
        syscall::ADDRESS_SPACE_MAP => memory::map(process, arg0, arg1),
        syscall::ADDRESS_SPACE_RESERVE => memory::reserve(process, arg0, arg1, arg2),
        syscall::ADDRESS_SPACE_UNMAP => memory::unmap(process, arg0, arg1, arg2, arg3),
        syscall::ADDRESS_SPACE_QUERY => memory::query(process, arg0, arg1, arg2),
        syscall::ADDRESS_SPACE_PROTECT => memory::protect(process, arg0, arg1, arg2, arg3),
        syscall::CHANNEL_CREATE => messages::create(process, arg0, arg1, arg2),
        syscall::CHANNEL_SEND => messages::send(process, arg0, arg1, arg2, arg3, arg4),
        syscall::CHANNEL_RECEIVE => messages::receive(process, args),
        syscall::HANDLE_INFO => messages::handle_info(process, arg0, arg1),
        syscall::CHANNEL_CALL => message_call::call(process, [arg0, arg1, arg2]),
        syscall::THREAD_SELF => Ok(threads::own(process)?),
        syscall::THREAD_CREATE => threads::create(process, [arg0, arg1, arg2]),
        syscall::THREAD_START => threads::start(process, arg0, arg1),
        syscall::THREAD_EXIT => {
            crate::process::exit_thread(arg0);
            Err(CallError::Ended)
        }
        syscall::THREAD_WAIT => threads::wait(process, arg0, arg1, arg2),
        THREAD_SET_POINTER => {
            scheduler::set_thread_pointer(arg0)?;
            Ok(0)
        }
        syscall::DEVICE_INFO => device::info(process, arg0, arg1, arg2),
        syscall::DEVICE_ASSIGN => Ok(device::assign(process, arg0, arg1)?),
        syscall::DEVICE_START => Ok(device::start(process, arg0)?),
        syscall::DEVICE_STOP => Ok(device::stop(process, arg0)?),
        syscall::DEVICE_CONFIG_READ => Ok(device::config_read(process, [arg0, arg1, arg2, arg3])?),
        syscall::DEVICE_MEMORY => Ok(device::memory(process, [arg0, arg1, arg2, arg3, arg4])?),
        syscall::DEVICE_PORTS => Ok(device::ports(process, arg0, arg1)?),
        syscall::DEVICE_PIN => device::pin(process, arg0, arg1),
        syscall::DEVICE_WAIT => device::wait(process, arg0, arg1),
        syscall::PORT_READ => Ok(device::read_port(process, arg0, arg1)?),
        syscall::INTERRUPT_CREATE => Ok(device::create_interrupt(process, arg0, arg1)?),
        syscall::INTERRUPT_WAIT => device::wait_for_interrupt(process, [arg0, arg1, arg2]),
        syscall::CLOCK_READ => Ok(clock::read(arg0)?),
        syscall::CLOCK_INFO => clock::info(process, arg0, arg1),
        syscall::ATOMIC_WAIT => atomic::wait(process, arg0, arg1, arg2, arg3),
        syscall::ATOMIC_WAKE => atomic::wake(process, arg0, arg1, arg2),
        syscall::OBJECT_WAIT => object_wait::wait(process, [arg0, arg1, arg2]),
        syscall::WAIT_SET_CREATE => Ok(wait_set::create(process, arg0, arg1)?),
        syscall::WAIT_SET_ADD => wait_set::add(process, arg0, arg1),
        syscall::WAIT_SET_CHANGE => wait_set::change(process, (arg0, arg1), arg2),
        syscall::WAIT_SET_REMOVE => Ok(wait_set::remove(process, arg0, arg1)?),
        syscall::WAIT_SET_WAIT => wait_set::wait(process, [arg0, arg1, arg2, arg3]),
        syscall::PROCESS_CREATE => process::create_empty(process, arg0, arg1),
        syscall::PROCESS_INSTALL => process::install(process, [arg0, arg1, arg2, arg3]),
        syscall::PROCESS_END => process::end(process, arg0),
        syscall::PROCESS_EXIT_INFO => process::exit_info(process, arg0, arg1),
        syscall::FAULT_PORT_CREATE => Ok(fault::create(process)?),
        syscall::FAULT_BIND => Ok(fault::bind(process, arg0, arg1)?),
        syscall::FAULT_RECEIVE => fault::receive(process, [arg0, arg1, arg2, arg3]),
        syscall::FAULT_ANSWER => fault::answer(process, arg0, arg1),
        syscall::FAULT_MEMORY_READ => fault::read_memory(process, [arg0, arg1, arg2, arg3, arg4]),
        syscall::FAULT_MEMORY_WRITE => fault::write_memory(process, [arg0, arg1, arg2, arg3, arg4]),
        syscall::FAULT_STOP => Ok(fault::stop(process, arg0, arg1)?),
        _ => {
            #[cfg(feature = "test-performance")]
            if number == crate::tests::performance::FIXTURE_CALL {
                return Ok(crate::tests::performance::fixture(process, args)?);
            }
            Err(AxiomError::InvalidArgument.into())
        }
    }
}

/// Checks that the program of `caller` can name `rights`: a 1.0 program knows
/// only the rights of its version (ADR 0045).
///
/// # Errors
///
/// `InvalidArgument` for a right that is unknown to the program.
fn check_rights(rights: Rights) -> Result<abi::version::Version, AxiomError> {
    let version = scheduler::running_caller().ok_or(AxiomError::Busy)?.version;
    if version.has_provisional_calls() || Rights::VERSION_1.contains(rights) {
        Ok(version)
    } else {
        Err(AxiomError::InvalidArgument)
    }
}

/// [`check_rights`] for the rights in an array of grants.
fn check_granted_rights(rights: impl Iterator<Item = Rights>) -> Result<(), AxiomError> {
    check_rights(rights.fold(Rights::NONE, Rights::union)).map(|_| ())
}

/// The live links for this round under OBJECTS. Only test fixtures can act
/// for a process other than the one whose thread is running.
#[inline]
fn caller_identity(_arena: &ObjectArena, caller: ObjectId) -> Result<CallerIdentity, AxiomError> {
    if let Some(identity) =
        scheduler::running_caller().filter(|identity| identity.process == caller)
    {
        return Ok(identity);
    }

    #[cfg(any(
        feature = "test-futex",
        feature = "test-msg-call",
        feature = "test-stop"
    ))]
    return crate::process::caller_identity(
        _arena,
        (caller, objects::MemberIndex::FIRST, ObjectId::from_raw(0)),
    );

    #[cfg(not(any(
        feature = "test-futex",
        feature = "test-msg-call",
        feature = "test-stop"
    )))]
    Err(AxiomError::Busy)
}

/// A handle from a register value; one wider than 32 bits names no handle.
fn user_handle(raw: u64) -> Result<Handle, AxiomError> {
    u32::try_from(raw)
        .map(Handle::from_raw)
        .map_err(|_| AxiomError::InvalidHandle)
}

/// Runs `f` on the calling process's handle table, under the `OBJECTS` lock. A thread
/// that is marked, or whose process has ended, gets nothing into the table any more,
/// and takes nothing out.
///
/// # Errors
///
/// The error of `f`, and `NotFound` if the thread is marked or its process has ended. Its
/// program never sees that one, because the thread stops before it returns. The call still
/// undoes what it has done, as for every error.
fn with_own_handles<R>(
    process: ObjectId,
    f: impl FnOnce(&mut ObjectArena, &mut ProcessHandles) -> Result<R, AxiomError>,
) -> Result<R, AxiomError> {
    with_handle_objects(|arena| {
        let claim = scheduler::RunningClaim::current();
        if let Some(running) = claim.matching(process) {
            let mut state = running.process.lock();
            state.admit()?;
            f(arena, &mut state.handles)
        } else {
            drop(claim);
            crate::process::with_admitted_handles(arena, process, f)
        }
    })
}

/// Keeps OBJECTS through an effect that may take the caller's process lock again.
fn with_handle_effect<T, R>(
    process: ObjectId,
    resolve: impl FnOnce(&mut ObjectArena, &mut HandleState) -> Result<T, AxiomError>,
    effect: impl FnOnce(&mut ObjectArena, T) -> Result<R, AxiomError>,
) -> Result<R, AxiomError> {
    with_handle_objects(|arena| {
        let resolved = crate::process::with_handle_state(arena, process, |arena, state| {
            state.admit()?;
            resolve(arena, state)
        })?;
        effect(arena, resolved)
    })
}

fn with_handle_objects<R>(f: impl FnOnce(&mut ObjectArena) -> R) -> R {
    #[cfg(feature = "test-smp-holds")]
    crate::tests::smp_holds::at(crate::tests::smp_holds::Point::Hold);

    objects::with_objects(|arena, _| f(arena))
}

/// `sleep(duration)`: blocks for at least that many timer ticks; 0 yields. A wake
/// that is not its deadline does not end it.
fn sleep(duration: u64) -> Result<u64, CallError> {
    if duration == 0 {
        scheduler::yield_now();
        return Ok(0);
    }

    let deadline = ticks().saturating_add(duration);
    wait::until(|_, _| {
        if ticks() < deadline {
            return Err(Pause::Park(Block::Until(deadline)));
        }
        Ok(0)
    })
}

/// `random(pointer, length)`: checks the length, then that a source exists,
/// then the user memory; fills a buffer on the kernel stack and copies it
/// out only if it filled completely.
fn random(process: ObjectId, pointer: u64, length: u64) -> Result<u64, CallError> {
    if length > syscall::MAX_RANDOM {
        return Err(AxiomError::InvalidArgument.into());
    }
    if !entropy::present() {
        return Err(AxiomError::Unavailable.into());
    }
    if length == 0 {
        return Ok(0);
    }
    let destination = UserBuffer::<Write>::new(pointer, length)?;

    complete(process, |round| {
        let destination = round.memory.check(round.arena, &destination)?;
        let present = round.memory.ready()?;

        let mut buffer = [0u8; MAX_COPY];
        let bytes = buffer
            .get_mut(..destination.len())
            .ok_or(AxiomError::InvalidArgument)?;
        entropy::fill(bytes).map_err(|error| match error {
            entropy::EntropyError::Unavailable => AxiomError::Unavailable,
            entropy::EntropyError::Failed => AxiomError::Busy,
        })?;
        destination.write_from(&present, bytes)?;
        Ok(length)
    })
}
