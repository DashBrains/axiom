//! Native process roles for the mixed workload.

use super::probe::memory::PAGE;
use super::probe::mixed::{
    self, ALIAS, BLOCKS, CONTROL, Client, Control, Report, TARGET, TOTAL_RPCS,
};
use super::*;
use user_runtime::abi::Rights;
use user_runtime::abi::memory::{MapRequest, Permissions};
use user_runtime::abi::wait_set::{SetEntry, SetEvent};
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

fn case_name(pairs: usize, mode: u8) -> &'static str {
    match (pairs, mode) {
        (_, b'm') => mixed::name(pairs),
        (1, b'g') => "wait-set-global-1p",
        (4, b'g') => "wait-set-global-4p",
        (1, b'w') => "wait-set-local-1p",
        (4, b'w') => "wait-set-local-4p",
        _ => panic!("invalid mixed wait mode"),
    }
}

fn serve_through_set(end: u64, clock: &Clock) {
    let watched = Conditions::READABLE | Conditions::CLOSED;
    let (status, set) = native(syscall::WAIT_SET_CREATE, [1, 0, 0, 0, 0, 0]);
    assert_eq!(status, 0);
    let request = SetEntry {
        handle: end,
        key: 1,
        conditions: watched.bits(),
        ..SetEntry::default()
    };
    let pointer = core::ptr::from_ref(&request).expose_provenance() as u64;
    let (status, entry) = native(syscall::WAIT_SET_ADD, [set, pointer, 0, 0, 0, 0]);
    assert_eq!(status, 0);

    let mut event = SetEvent::default();
    let pointer = core::ptr::from_mut(&mut event).expose_provenance() as u64;
    serve(
        end,
        clock,
        (TOTAL_RPCS, || {
            let result = native(syscall::WAIT_SET_WAIT, [set, pointer, 1, FOREVER, 0, 0]);
            assert_eq!(result, (0, 1));
            let event = black_box(&event);
            assert_eq!(
                (event.key, event.entry, event.flags, event.value),
                (1, entry, 0, 0)
            );
            (0, u64::from(event.conditions))
        }),
    );
    assert_eq!(native(syscall::CLOSE, [set, 0, 0, 0, 0, 0]), OK);
}

pub(super) fn run(start: &Start, end: u64, (pairs, cpu, role, mode): (usize, u32, u8, u8)) {
    let clock = Clock::on_cpu(cpu);
    if role == b's' {
        if mode == b'm' {
            serve(
                end,
                &clock,
                (TOTAL_RPCS, || {
                    wait(end, Conditions::READABLE | Conditions::CLOSED)
                }),
            );
        } else {
            serve_through_set(end, &clock);
        }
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
    let name = case_name(pairs, mode);
    if cpu == 0 {
        output.case_start(name).expect("mixed case marker");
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
    let profile = match mode {
        b'm' => 2,
        b'g' => 4,
        b'w' => 6,
        _ => panic!("invalid profiling mode"),
    } + if pairs == 1 { 1 } else { 2 };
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
                    name,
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
