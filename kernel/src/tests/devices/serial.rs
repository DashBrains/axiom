//! The test runner sends a burst through QEMU's real UART backend. Loopback
//! supplies the bytes whose exact place in an ownership change matters.

use abi::conditions::Conditions;
use abi::device::{
    SERIAL_BREAK, SERIAL_FRAMING, SERIAL_INTERRUPT, SERIAL_OVERRUN, SERIAL_PARITY, SERIAL_PRESENT,
    SERIAL_READ, SERIAL_RIGHTS,
};
use abi::wait_set::{SetEntry, SetEvent};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, version};
use handle_table::Access;

use super::negative::{REFUSED_HANDLES, refused_handles};
use super::{handle, share};
use crate::arch::testing::{serial_error, serial_loopback, serial_ready};
use crate::console;
use crate::objects::{self, Object, with_objects};
use crate::process;
use crate::tests::checks::Checks;
use crate::tests::hooks::{Fillers, resources, turns_until};
use crate::tests::proxy::{DATA, Proxy, raw};

const FOREVER: u64 = abi::channel::FOREVER;

pub(super) fn run(c: &mut Checks) {
    let baseline = resources();
    let grant = with_objects(|arena, kernel| {
        let id = arena.insert(Object::MediatedPorts).expect("an object");
        let access = Access::new(ObjectKind::MediatedPorts, SERIAL_RIGHTS);
        kernel.insert(access, id).expect("a handle")
    });

    let (mut first, first_grants) = Proxy::for_version(version::CURRENT, &[(grant, SERIAL_RIGHTS)]);
    let boot = objects::boot_handles().expect("boot handles");
    let (mut second, second_grants) =
        Proxy::for_version(version::CURRENT, &[(boot.console, Rights::READ)]);
    let ports = *first_grants.first().expect("serial input grant");
    let console = *second_grants.first().expect("the old console");
    let (tx, rx) = first.channel().expect("a channel");
    let peer = share(&first, (rx, Rights::READ), &second);
    first
        .send(tx, b"", &[(ports, Rights::READ)])
        .expect("send the serial input grant");
    let (_, received) = second.receive(peer, 0, 1).expect("receive the input grant");
    let copy = *received.first().expect("a transferred handle");
    drop((first_grants, second_grants, received));

    refused(c, &mut first, ports);
    serial_loopback(b'k');
    assert!(
        turns_until(console::input_available),
        "old console input arrives"
    );
    serial_error();
    let interrupt = take(&mut first, ports, SERIAL_INTERRUPT.into()).expect("takes input");
    c.check("the old console keeps bytes already read by the kernel")
        .equals(second.read_file(console, DATA, 1).as_deref(), Ok(&b"k"[..]));
    c.check("the new owner gets an empty receiver")
        .equals(read(&mut first, ports, 0), Ok(0));

    let before = resources();
    c.check("another owner cannot take the serial input")
        .equals(take(&mut second, copy, 0), Err(AxiomError::AlreadyExists));
    c.check("a non-owner cannot read even an unknown row")
        .equals(read(&mut second, copy, 1), Err(AxiomError::AccessDenied));
    c.check("the owner cannot read an unknown row")
        .equals(read(&mut first, ports, 1), Err(AxiomError::NotFound));
    c.check("serial ownership refusals leave no resource")
        .equals(resources(), before);

    check_wait_set(c, &mut first, (ports, interrupt));
    receive_burst(c, &mut first, (ports, interrupt));

    // Close returns one unread byte to the console even before an IRQ can run.
    serial_loopback(b'x');
    assert!(serial_ready(), "the handler leaves the byte to its owner");
    crate::arch::testing::check_serial_return();
    first.close(interrupt).expect("close the serial interrupt");
    c.check("closing the interrupt gives the unread byte to old console calls")
        .equals(second.read_file(console, DATA, 1).as_deref(), Ok(&b"x"[..]));

    let second_interrupt = take(&mut second, copy, 0).expect("the second owner");
    c.check("a new owner starts with no previous delivery")
        .equals(
            wait(&mut second, second_interrupt, (0, 0)),
            Err(AxiomError::TimedOut),
        );
    serial_loopback(b'y');
    serial_error();
    let errors = SERIAL_OVERRUN | SERIAL_PARITY | SERIAL_FRAMING | SERIAL_BREAK;
    c.check("the owner reads the saved line error flags with the byte")
        .equals(
            read(&mut second, copy, 0),
            Ok(u64::from(SERIAL_PRESENT | errors | u32::from(b'y'))),
        );

    serial_loopback(b'z');
    crate::arch::testing::check_serial_return();
    drop(second);
    c.check("ending the owner returns its unread byte to the kernel")
        .equals(console::try_read_byte(), Some(b'z'));
    let again = take(&mut first, ports, 0).expect("the first owner can restart");
    c.check("no old byte follows the handoff")
        .equals(read(&mut first, ports, 0), Ok(0));
    first.close(again).expect("give back input");
    serial_loopback(b'w');
    assert!(turns_until(console::input_available));
    c.check("new input keeps reaching the kernel after the return")
        .equals(console::try_read_byte(), Some(b'w'));

    drop(first);
    process::close(grant).expect("close the kernel's serial grant");
    c.check("closing both processes returns the serial resources")
        .equals(resources(), baseline);
}

fn refused(c: &mut Checks, p: &mut Proxy, ports: Handle) {
    let rejected = refused_handles(p, (ports, Rights::DUPLICATE));
    let before = resources();

    c.check("port_read checks handles before the wide row")
        .equals(rejected.map(|h| read(p, h, 1 << 32)), REFUSED_HANDLES);
    c.check("interrupt_create checks handles before the wide index")
        .equals(
            rejected.map(|h| take(p, h, 1 << 32).map(raw)),
            REFUSED_HANDLES,
        );
    c.check("port_read rejects a wide row before looking for an owner")
        .equals(read(p, ports, 1 << 32), Err(AxiomError::InvalidArgument));
    c.check("interrupt_create rejects a wide index")
        .equals(take(p, ports, 1 << 32), Err(AxiomError::InvalidArgument));
    c.check("serial input has only one interrupt index")
        .equals(take(p, ports, 1), Err(AxiomError::NotFound));
    c.check("port_read needs ownership of the interrupt")
        .equals(
            read(p, ports, u64::from(SERIAL_READ)),
            Err(AxiomError::AccessDenied),
        );
    c.check("none of those refusals takes a resource")
        .equals(resources(), before);

    let filled = Fillers::new();
    let before = resources();
    c.check("a full arena refuses the interrupt before taking ownership")
        .equals(take(p, ports, 0), Err(AxiomError::OutOfMemory));
    c.check("the failed claim leaves the console in charge and no object")
        .equals(
            (read(p, ports, 0), resources()),
            (Err(AxiomError::AccessDenied), before),
        );
    drop(filled);
}

fn check_wait_set(c: &mut Checks, p: &mut Proxy, (ports, interrupt): (Handle, Handle)) {
    let set = handle(
        p.call(syscall::WAIT_SET_CREATE, [1, 0, 0, 0, 0])
            .expect("make a set"),
    );
    let readable = Conditions::READABLE.bits();
    let request = SetEntry {
        handle: raw(interrupt),
        conditions: readable,
        ..SetEntry::default()
    };
    p.write(DATA, &request.encode());
    let entry = p
        .call(syscall::WAIT_SET_ADD, [raw(set), DATA, 0, 0, 0])
        .expect("watch serial");
    let args = [raw(set), DATA, 1, FOREVER, 0];

    p.post(syscall::WAIT_SET_WAIT, args);
    let slot = p.slot();
    assert!(
        turns_until(|| matches!(
            crate::scheduler::state(slot),
            crate::scheduler::ThreadState::Blocked(crate::scheduler::Block::Set { .. })
        )),
        "the wait set parks"
    );
    serial_loopback(b'a');
    assert_eq!(p.finish(), Ok(1));
    let mut record = [0; SetEvent::SIZE];
    p.read(DATA, &mut record);
    let event = SetEvent::decode(&record);
    c.check("a serial edge wakes a wait set and reports a delivery")
        .equals(
            (event.entry, event.conditions, event.value > 0),
            (entry, readable, true),
        );
    c.check("old kept error bits are cleared at the takeover")
        .equals(
            read(p, ports, 0),
            Ok(u64::from(SERIAL_PRESENT | u32::from(b'a'))),
        );
    let seen = wait(p, interrupt, (event.value, 0));
    assert!(matches!(seen, Err(AxiomError::TimedOut) | Ok(_)));
    p.close(set).expect("close the set");
}

fn receive_burst(c: &mut Checks, p: &mut Proxy, (ports, interrupt): (Handle, Handle)) {
    console::println!("udev-negative: send serial burst");
    let mut seen = 0;
    let mut received = 0;
    while received < 300 {
        let value = read(p, ports, 0).expect("read the receiver");
        if value == 0 {
            seen = wait(p, interrupt, (seen, FOREVER)).expect("wait for more input");
            continue;
        }

        let expected = b'0' + u8::try_from(received % 10).expect("a digit");
        assert_eq!(
            value,
            u64::from(SERIAL_PRESENT | u32::from(expected)),
            "byte {received}"
        );
        received += 1;
    }
    c.check("the owner gets all 300 bytes of a burst")
        .equals(received, 300);
}

fn read(p: &mut Proxy, ports: Handle, row: u64) -> Result<u64, AxiomError> {
    p.call(syscall::PORT_READ, [raw(ports), row, 0, 0, 0])
}

fn take(p: &mut Proxy, ports: Handle, index: u64) -> Result<Handle, AxiomError> {
    p.call(syscall::INTERRUPT_CREATE, [raw(ports), index, 0, 0, 0])
        .map(handle)
}

fn wait(p: &mut Proxy, interrupt: Handle, (seen, deadline): (u64, u64)) -> Result<u64, AxiomError> {
    p.call(
        syscall::INTERRUPT_WAIT,
        [raw(interrupt), seen, deadline, 0, 0],
    )
}
