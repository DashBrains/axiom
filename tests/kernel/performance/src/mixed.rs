//! Native process roles for the mixed workload.

use super::probe::memory::PAGE;
use super::probe::mixed::{
    self, ALIAS, BLOCKS, CONTROL, Client, Control, Report, TARGET, TOTAL_RPCS,
};
use super::*;
use user_runtime::abi::Rights;
use user_runtime::abi::memory::{MapRequest, Permissions};
use user_runtime::memory::{self, AddressSpace, Afterward};

const RIGHTS: Rights = Rights::READ.union(Rights::WRITE).union(Rights::DUPLICATE);

fn map(space: &AddressSpace, object: u64, address: usize) {
    let permissions = Permissions::READ_WRITE.bits();
    assert_eq!(
        space.map(&MapRequest {
            object,
            address: address as u64,
            length: PAGE as u64,
            permissions,
            maximum: permissions,
            ..MapRequest::default()
        }),
        Ok(address as u64)
    );
}

fn unmap(space: &AddressSpace, address: usize) {
    // SAFETY: the caller has finished using the fixed range.
    let result = unsafe { space.unmap(address as u64, PAGE as u64, Afterward::Free) };
    assert_eq!(result, Ok(()));
}

pub(super) fn run(start: &Start, end: u64, (pairs, cpu, role): (usize, u32, u8)) {
    let clock = Clock::on_cpu(cpu);
    if role == b's' {
        serve(end, &clock, TOTAL_RPCS);
        assert_eq!(
            wait(end, Conditions::CLOSED),
            (0, Conditions::CLOSED.bits().into())
        );
        assert_eq!(native(syscall::CLOSE, [end, 0, 0, 0, 0, 0]), OK);
        check_closed(end);
        return;
    }

    let space = AddressSpace::own().expect("own address space");
    let mapped = space.info().expect("address space info").mapped;
    let control_handle = start.handle(2).expect("control page grant");
    map(&space, u64::from(control_handle.to_raw()), CONTROL);
    user_runtime::close(control_handle).expect("close control grant");
    // SAFETY: CONTROL is the shared, initially zeroed memory region and stays mapped here.
    let control = unsafe { Control::mapped() };
    let object = memory::create(PAGE as u64, RIGHTS).expect("private retained page");
    let raw_object = u64::from(object.to_raw());
    map(&space, raw_object, ALIAS);
    // SAFETY: ALIAS names the client's writable page and no other process maps it.
    unsafe { core::ptr::with_exposed_provenance_mut::<u8>(ALIAS).write_volatile(1) };
    map(&space, raw_object, TARGET);
    unmap(&space, TARGET);
    let handles = words::fixture(7, 0, 0);

    let mut samples = [0; BLOCKS];
    let console = start.console().expect("benchmark console");
    let mut read = || read_byte(console);
    let mut output = serial(console, &mut read);
    if cpu == 0 {
        output
            .case_start(mixed::name(pairs))
            .expect("mixed case marker");
    }

    let mut reply = [0; BYTES];
    let mut request = [0; BYTES];
    let mut info = MessageInfo::default();
    black_box((&mut request, &mut reply, &mut info));
    let call = CallRequest {
        request_bytes: request.as_ptr().expose_provenance() as u64,
        reply_bytes: reply.as_mut_ptr().expose_provenance() as u64,
        info: core::ptr::from_mut(&mut info).expose_provenance() as u64,
        request_length: MESSAGE_BYTES,
        reply_capacity: MESSAGE_BYTES,
        ..CallRequest::default()
    };
    let args = [
        end,
        core::ptr::from_ref(&call).expose_provenance() as u64,
        FOREVER,
        0,
        0,
        0,
    ];
    #[cfg(feature = "lock-study-counters")]
    let profile = if pairs == 1 { 3 } else { 4 };
    #[cfg(feature = "lock-study-counters")]
    if cpu == 0 {
        words::fixture(8, profile, 0);
    }
    let (counts, overlap) = control.run(
        Client {
            clock: &clock,
            pairs,
            samples: &mut samples,
        },
        (
            |sequence| {
                request = payload(sequence);
                check_echo(
                    native(syscall::CHANNEL_CALL, args),
                    &info,
                    (&reply, &request),
                );
            },
            || {
                let duplicate =
                    user_runtime::duplicate(object, RIGHTS).expect("duplicate retained page");
                user_runtime::close(duplicate).expect("close duplicate");
                map(&space, raw_object, TARGET);
                unmap(&space, TARGET);
            },
        ),
    );
    #[cfg(feature = "lock-study-counters")]
    if cpu == 0 {
        words::fixture(9, profile, 0);
    }

    assert_eq!(
        words::fixture(7, 0, 0),
        handles,
        "leaked mixed workload handle"
    );
    unmap(&space, ALIAS);
    assert_eq!(
        space.info().expect("address space info").mapped,
        mapped + PAGE as u64
    );
    user_runtime::close(object).expect("close retained page");
    check_closed(raw_object);
    assert_eq!(native(syscall::CLOSE, [end, 0, 0, 0, 0, 0]), OK);
    check_closed(end);
    control.settled(cpu, counts);
    if cpu == 0 {
        control
            .report(
                &mut output,
                Report {
                    pairs,
                    samples: &samples,
                    overlap,
                    nudges: Some(words::nudges()),
                },
            )
            .expect("mixed case results");
    }
    unmap(&space, CONTROL);
    assert_eq!(space.info().expect("address space info").mapped, mapped);
    space.into_owned().close().expect("close address space");
}

pub(super) fn yield_cpu() {
    <words::Native as probe::words::Words>::yield_cpu();
}

pub(super) fn check_clients() {}
