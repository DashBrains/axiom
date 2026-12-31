//! Processes on all four CPUs, a migrating thread, and a remote stop.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::{syscall, user};
use cpu_state::CpuIndex;

use super::checks::Checks;
use super::hooks::{resources, turns_until, warm_up};
use super::smp_fixture::{Placement, cpu, mask_timer};
use crate::arch::FaultClass;
use crate::arch::paging::UserAddress;
use crate::arch::testing::{
    self,
    programs::{self, Program},
};
use crate::arch::user::UserEntry;
use crate::memory::{self, Pages};
use crate::objects::{self, ProcessState};
use crate::process::usermode::{CODE_BASE, UserContext};
use crate::process::{self, UserReturn};
use crate::scheduler::{self, Block, ThreadState, clock};

const PAGE: u64 = user::WINDOW_START + 0x60_0000;
const END: u64 = 0;
const SELECTOR: u64 = 8;
const ROUNDS: u64 = 16;
const MXCSR: u64 = 24;

struct Held {
    context: UserContext,
    root: u64,
    slot: usize,
    placement: Placement,
}

enum Run {
    Spin,
    Exit,
    Sleep,
}

impl Held {
    fn start(cpu: CpuIndex, cookie: u64, run: Run) -> Self {
        let mut context = UserContext::new().expect("a process");
        let slot = context.slot().expect("its thread slot");
        let root = context.root().expect("its root");
        let mut page = Pages::new(1).expect("a page");
        let (end, sleep) = match run {
            Run::Spin => (0_u64, 0),
            Run::Exit => (1, 0),
            Run::Sleep => (0, 100_000),
        };
        page.write(END, &end.to_le_bytes()).expect("end");
        let mxcsr = 0x1f80_u32 | (1 + u32::try_from(cookie % 3).expect("rounding mode")) << 13;
        page.write(MXCSR, &mxcsr.to_le_bytes()).expect("MXCSR");
        context.map(PAGE, page).expect("map controls");
        let placement = Placement::new(slot, cpu);
        context
            .set_version(abi::version::CURRENT)
            .expect("current ABI");
        context
            .start(Program::SmpHold, [PAGE, sleep, cookie, 0])
            .expect("start");
        Self {
            context,
            root,
            slot,
            placement,
        }
    }

    fn word(&self, offset: u64) -> u64 {
        let mut bytes = [0; 8];
        memory::read_user(
            UserAddress {
                root: self.root,
                virt: PAGE + offset,
            },
            &mut bytes,
        )
        .expect("read the live program's page");
        u64::from_le_bytes(bytes)
    }

    fn finish(&self) {
        memory::write_user(
            UserAddress {
                root: self.root,
                virt: PAGE + END,
            },
            &1_u64.to_le_bytes(),
        )
        .expect("release the program");
        assert_eq!(self.context.wait(), Ok(UserReturn::Exited(0)));
    }

    fn start_sibling(&self, program: Program, args: [u64; 6]) -> Placement {
        let id = process::object_id(self.context.handle()).expect("process ID");
        let entry = UserEntry {
            instruction_pointer: CODE_BASE + programs::offset(program),
            stack_pointer: PAGE + user::PAGE_SIZE,
            args,
            thread_pointer: 0,
        };
        objects::with_objects(|arena, _| {
            let thread = process::create_thread(arena, (id, id), abi::process::Name::EMPTY)
                .expect("create sibling");
            let slot = process::thread_ref(arena, thread).expect("sibling").slot;
            let placement = Placement::new(slot, CpuIndex::BOOT);
            process::start_thread(arena, (id, thread), &entry).expect("start sibling");
            placement
        })
    }
}

fn all_cpus(checks: &mut Checks) {
    let [one, two, three] = [1, 2, 3].map(|index| Held::start(cpu(index), index as u64, Run::Spin));
    let peers = [&one, &two, &three];
    assert!(turns_until(|| peers
        .iter()
        .all(|peer| peer.word(SELECTOR) != 0)));
    let boot = Held::start(CpuIndex::BOOT, 4, Run::Exit);
    assert!(turns_until(|| matches!(
        scheduler::state(boot.slot),
        ThreadState::Stopped(_)
    )));
    let records = [&boot, &one, &two, &three].map(|program| program.word(SELECTOR));
    let base = *records.first().expect("boot selector");
    for (index, record) in records.into_iter().enumerate() {
        assert_eq!(record, base + 16 * index as u64);
        let id = testing::apic_id(cpu(index)).expect("active CPU");
        for other in 0..index {
            assert_ne!(Some(id), testing::apic_id(cpu(other)));
        }
    }
    assert_eq!(boot.context.wait(), Ok(UserReturn::Exited(0)));
    for (index, peer) in (1..).zip(peers) {
        assert_eq!(scheduler::claimed_on(peer.slot), Some(cpu(index)));
        peer.finish();
    }
    assert_eq!(memory::cpu_start_reserved(), 0);
    checks.pass("four CPUs run programs on their own task registers and return the startup frames");
}

fn lone_thread(checks: &mut Checks) {
    let program = Held::start(cpu(1), 5, Run::Spin);
    assert!(turns_until(|| program.word(ROUNDS) != 0));
    let (round, switches, tick) = (
        program.word(ROUNDS),
        scheduler::switch_ins(program.slot),
        scheduler::ticks_charged(program.slot),
    );
    while scheduler::ticks_charged(program.slot) < tick + 100 {
        scheduler::kernel_yield();
    }
    assert!(program.word(ROUNDS) > round);
    assert_eq!(scheduler::claimed_on(program.slot), Some(cpu(1)));
    assert_eq!(scheduler::switch_ins(program.slot), switches);
    program.finish();
    checks.pass("one running thread keeps its CPU and switch count through 100 local ticks");
}

fn parked(program: &Held, after: u64) -> u64 {
    let mut deadline = None;
    assert!(turns_until(|| {
        if let ThreadState::Blocked(Block::Until(tick)) = scheduler::state(program.slot)
            && tick > after
            && scheduler::claimed_on(program.slot).is_none()
        {
            deadline = Some(tick);
        }
        deadline.is_some()
    }));
    deadline.expect("sleep deadline")
}

fn migrate(checks: &mut Checks) {
    let program = Held::start(cpu(1), 6, Run::Sleep);
    let mut deadline = parked(&program, 0);
    for round in 1..=32 {
        let next = if round % 2 == 1 { cpu(2) } else { cpu(1) };
        let before = program.word(SELECTOR);
        program.placement.set(next);
        if round == 32 {
            memory::write_user(
                UserAddress {
                    root: program.root,
                    virt: PAGE + END,
                },
                &1_u64.to_le_bytes(),
            )
            .expect("release");
        }
        clock::advance_to(deadline);
        scheduler::wake(scheduler::ThreadSet::only(program.slot));
        crate::arch::nudge(next);
        if round < 32 {
            deadline = parked(&program, deadline);
            assert_ne!(program.word(SELECTOR), before);
            assert_eq!(program.word(ROUNDS), round + 1);
        }
    }
    assert_eq!(program.context.wait(), Ok(UserReturn::Exited(0)));
    assert_eq!(scheduler::switch_ins(program.slot), 33);
    checks.pass("32 migrations preserve XMM, x87, MXCSR, and the thread pointer");
}

fn remote_end(checks: &mut Checks) {
    let target = cpu(1);
    mask_timer(target);

    let running = || {
        let program = Held::start(target, 7, Run::Spin);
        assert!(turns_until(|| program.word(ROUNDS) != 0));
        assert_eq!(scheduler::ticks_charged(program.slot), 0);
        program
    };
    {
        let program = running();
        let _sibling = program.start_sibling(Program::Probe, [syscall::EXIT, 42, 0, 0, 0, 0]);
        assert_eq!(program.context.wait(), Ok(UserReturn::Exited(42)));
        assert_eq!(scheduler::ticks_charged(program.slot), 0);
    }
    {
        let program = running();
        let _sibling = program.start_sibling(Program::InvalidInstruction, [0; 6]);
        let result = program.context.wait();
        let Ok(UserReturn::Fault(fault)) = result else {
            panic!("the sibling did not fault: {result:?}");
        };
        assert_eq!(fault.class, FaultClass::InvalidInstruction);
        assert_eq!(scheduler::ticks_charged(program.slot), 0);
    }
    {
        let program = running();
        let id = process::object_id(program.context.handle()).expect("process ID");
        objects::with_objects(|arena, _| process::end(arena, id, ProcessState::Killed));
        assert_eq!(program.context.wait(), Ok(UserReturn::Ended));
        assert_eq!(scheduler::ticks_charged(program.slot), 0);
    }
    checks.pass("a sibling exit, a fault and a kill each nudge a remote spinner off the CPU");
}

pub(super) fn run() {
    warm_up();
    let baseline = resources();
    let mut checks = Checks::new("smp");
    all_cpus(&mut checks);
    lone_thread(&mut checks);
    clock::with_ticks_paused(|| migrate(&mut checks));
    remote_end(&mut checks);
    checks
        .check("process resources return")
        .equals(resources(), baseline);
    checks.finish();
}
