//! Load a real archive image in ring 3 and end the creator at every call.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::memory::{MapRequest, Permissions};
use abi::process::{ExitStatus, Name, STACK_BOTTOM, STACK_REGION, STACK_TOP};
use abi::start::{self, Kind, Role, StartRecord, USER_ROLE_BASE};
use abi::{AxiomError, Handle, ObjectKind, Rights, fs, syscall, user, version};
use alloc::vec;
use alloc::vec::Vec;
use handle_table::Access;
use mapping_table::Usage;
use object_arena::ObjectId;

use crate::arch::paging::UserAddress;
use crate::arch::user::ThreadStart;
use crate::memory::{self, Pages};
use crate::objects::jobs::{PrivateBacking, assert_recount};
use crate::objects::{self, ObjectArena, ProcessState, address_space::CHANGE_GROUP};
use crate::process::{
    self, GrantSource, NewProcess, ProgramImage, UserReturn, loader, usermode::UserContext,
};
use crate::scheduler;
use crate::synchronization::{Lock, LockName};
use crate::tests::checks::Checks;
use crate::tests::hooks::{resources, settles, turns_until, warm_up};
use crate::tests::msg;
use crate::tests::proxy::{DATA, Proxy};

const PAGE: u64 = user::PAGE_SIZE;
const RW: Rights = Rights::READ.union(Rights::WRITE);
const SHARE: Rights = Rights::DUPLICATE.union(Rights::TRANSFER);
const GUEST: &str = "delegate-spawn";
const REPORT: &str = "delegate-report";
const CALL_LIMIT: usize = 128;

#[derive(Clone, Copy)]
enum Observe {
    Child(usize),
    Dropped { handles: usize, baseline: usize },
    EndAfter(usize),
    EndInMap,
}

struct Watch {
    creator: ObjectId,
    observe: Observe,
    calls: [u64; CALL_LIMIT],
    count: usize,
    mapped_bytes: u64,
    refuse_target_growth: bool,
    returned: bool,
    stopped: bool,
}

static WATCH: Lock<Option<Watch>> = Lock::new(LockName::Test, None);

pub(crate) fn after_call(number: u64, args: [u64; 6]) {
    let Some(caller) = scheduler::running_caller().map(|caller| caller.process) else {
        return;
    };
    let (stop, observe, mapped_bytes, refuse_target_growth) = {
        let mut watch = WATCH.lock();
        let Some(watch) = watch.as_mut().filter(|watch| watch.creator == caller) else {
            return;
        };
        let calls = watch.calls.get(..watch.count).expect("recorded calls");
        if calls.contains(&syscall::THREAD_START) {
            if number != syscall::YIELD || !matches!(watch.observe, Observe::Child(_)) {
                return;
            }
            watch.returned = true;
        } else if !matches!(watch.observe, Observe::Dropped { .. })
            || number == syscall::PROCESS_INSTALL
        {
            *watch
                .calls
                .get_mut(watch.count)
                .expect("room for the creator's calls") = number;
            watch.count += 1;
        }
        let stop = matches!(watch.observe, Observe::EndAfter(index) if index + 1 == watch.count);
        watch.stopped |= stop;
        (
            stop,
            watch.observe,
            watch.mapped_bytes,
            watch.refuse_target_growth,
        )
    };

    if stop {
        end_creator(caller);
        return;
    }
    if number == syscall::PROCESS_INSTALL && refuse_target_growth {
        let [target, ..] = args;
        let target = Handle::from_raw(u32::try_from(target).expect("child handle"));
        objects::with_objects(|arena, _| {
            let parent = process::process_ref(arena, caller).expect("creator");
            let (_, _, target) = parent
                .lock_handles()
                .handles
                .resolve(target)
                .expect("child");
            let child = process::process_mut(arena, target).expect("child record");
            child.lock_handles().handles.refuse_growth(true);
        });
    }
    match (number, observe) {
        (syscall::ADDRESS_SPACE_MAP, Observe::Child(_)) => check_stack_first(caller, args),
        (syscall::THREAD_CREATE, Observe::Child(_)) => check_space_closed(caller, args),
        (syscall::THREAD_START, Observe::Child(handles)) => inspect_child(caller, args, handles),
        (syscall::YIELD, Observe::Child(_)) => {
            check_creator(caller, mapped_bytes, CallerHandles::Started)
        }
        (syscall::YIELD, Observe::Dropped { handles, baseline }) => {
            check_creator(caller, mapped_bytes, CallerHandles::AfterFailure(handles));
            assert_eq!(
                super::counts().processes,
                baseline,
                "failed child is gone before return"
            );
        }
        _ => {}
    }
}

enum CallerHandles {
    Started,
    AfterFailure(usize),
}

fn check_creator(caller: ObjectId, mapped_bytes: u64, expected: CallerHandles) {
    objects::with_objects(|arena, _| {
        let creator = arena
            .get(caller)
            .expect("creator")
            .as_process()
            .expect("process");
        let owner = creator.control.lock();
        let handles = owner.handles.iter().map(|(access, _)| access.kind);
        match expected {
            CallerHandles::Started => {
                let mut processes = 0;
                let mut sources = 0;
                for kind in handles {
                    assert!(
                        matches!(kind, ObjectKind::Process | ObjectKind::MemoryRegion),
                        "caller handle on return: {kind:?}"
                    );
                    processes += usize::from(kind == ObjectKind::Process);
                    sources += usize::from(kind == ObjectKind::MemoryRegion);
                }
                assert_eq!((processes, sources), (1, 1), "caller handles on return");
            }
            CallerHandles::AfterFailure(count) => {
                assert_eq!(handles.count(), count, "caller handles on return")
            }
        }
        let space = process::address_space(arena, caller).expect("creator space");
        assert_eq!(
            space.mappings().mapped_bytes(),
            mapped_bytes,
            "creator mappings on return"
        );
    });
}

fn check_stack_first(caller: ObjectId, args: [u64; 6]) {
    let [target, request, ..] = args;
    let handle = Handle::from_raw(u32::try_from(target).expect("address space handle"));
    let target = objects::with_objects(|arena, _| {
        let creator = arena
            .get(caller)
            .expect("creator")
            .as_process()
            .expect("process");
        let (_, _, space) = creator
            .lock_handles()
            .handles
            .resolve(handle)
            .expect("space handle");
        if Some(space) == creator.address_space {
            return None;
        }

        let root = process::address_space(arena, caller)
            .expect("creator space")
            .root();
        let target = arena
            .get(space)
            .expect("target space")
            .as_address_space()
            .expect("address space");
        let stack = target
            .mappings()
            .region(STACK_BOTTOM)
            .expect("stack region")
            .usage;
        Some((root, stack))
    });
    let Some((root, stack)) = target else {
        return;
    };
    let mut bytes = [0; MapRequest::SIZE];
    memory::read_user(
        UserAddress {
            root,
            virt: request,
        },
        &mut bytes,
    )
    .expect("map request");
    if MapRequest::decode(&bytes).address == 0 {
        assert!(
            matches!(stack, Usage::Mapped(_)),
            "the stack is mapped before placing the separate record"
        );
    }
}

fn check_space_closed(caller: ObjectId, args: [u64; 6]) {
    let [target, ..] = args;
    let handle = Handle::from_raw(u32::try_from(target).expect("process handle"));
    objects::with_objects(|arena, _| {
        let creator = arena
            .get(caller)
            .expect("creator")
            .as_process()
            .expect("process");
        let (_, _, target) = creator
            .lock_handles()
            .handles
            .resolve(handle)
            .expect("child handle");
        let space = process::address_space_id(arena, target).expect("child space id");
        assert!(
            creator
                .lock_handles()
                .handles
                .iter()
                .all(|(_, object)| object != space),
            "child space handle at thread creation"
        );
    });
}

/// The fixture's source image is in a large object for this row. A validated
/// program segment is smaller than a group, so its ordinary maps cannot pause here.
pub(crate) fn between_map_groups() {
    let Some(caller) = scheduler::running_caller().map(|caller| caller.process) else {
        return;
    };
    let stop = {
        let mut watch = WATCH.lock();
        if let Some(watch) = watch.as_mut().filter(|watch| {
            watch.creator == caller && matches!(watch.observe, Observe::EndInMap) && !watch.stopped
        }) {
            watch.stopped = true;
            true
        } else {
            false
        }
    };
    if stop {
        let before = assert_recount(PrivateBacking::default());
        end_creator(caller);
        assert_eq!(assert_recount(PrivateBacking::default()), before);
    }
}

fn end_creator(creator: ObjectId) {
    objects::with_objects(|arena, _| process::end(arena, creator, ProcessState::Killed));
}

pub(super) fn run() {
    warm_up();
    let mut c = Checks::new(GUEST);
    let baseline = resources();
    // Spare stacks count for the kernel and would differ with the threads before.
    process::usermode::drain_spare_stacks();
    let ledger = assert_recount(PrivateBacking::default());

    let image = archive_object(GUEST, 1);
    let initial = resources();
    let mut probe = Probe::new(image, b"load", Observe::Child(3));
    probe.expect_reply();
    let trace = probe.finish(UserReturn::Exited(42));
    check_install_order(&trace);
    c.pass("a creator with three handles and no files starts a child with exactly its grants");
    c.check("the first run returns all resources")
        .equals(resources(), initial.clone());

    parity();
    let source = loader::program_image("start-report").expect("read a program file");
    assert_recount(PrivateBacking {
        source_bytes: source.len(),
        ..PrivateBacking::default()
    });
    drop(source);
    assert_recount(PrivateBacking::default());
    c.pass(
        "the same image reports identical registers, stack, and start record through both paths",
    );

    let mut probe = Probe::new(image, b"batch", Observe::Child(10));
    probe.expect_reply();
    let batch = probe.finish(UserReturn::Exited(42));
    check_install_order(&batch);
    let installs = batch
        .calls
        .iter()
        .take(batch.count)
        .filter(|&&number| number == syscall::PROCESS_INSTALL);
    assert_eq!(installs.count(), 2);
    c.pass("two install batches and a full size record reach the child in order");

    let mut probe = Probe::new(
        image,
        b"capacity",
        Observe::Child(handle_table::SLAB_SLOTS + 1),
    );
    probe.expect_reply();
    check_install_order(&probe.finish(UserReturn::Exited(42)));
    c.pass("the kernel grows a child table across the first slab");

    for (mode, code, handles, commits) in [
        (b"drop".as_slice(), 43, 2, 0),
        (b"zero-owner", 44, 0, 0),
        (b"lent-batch", 44, 0, 0),
        (b"thread-pressure", 44, 0, 0),
        (b"denied-batch", 44, 0, 1),
        (b"over-capacity", 44, 0, 32),
    ] {
        let inspect = Observe::Dropped {
            handles,
            baseline: initial.0.processes + 2,
        };
        let watch = Probe::new(image, mode, inspect).finish(UserReturn::Exited(code));
        assert_eq!(watch.count, commits, "committed batches in {mode:?}");
        c.check(core::str::from_utf8(mode).expect("case name"))
            .equals(resources(), initial.clone());
    }

    let calls = trace.calls.get(..trace.count).expect("observed calls");
    assert_eq!(calls.last(), Some(&syscall::THREAD_START));
    for required in [
        syscall::PROCESS_CREATE,
        syscall::MEMORY_CREATE,
        syscall::ADDRESS_SPACE_MAP,
        syscall::ADDRESS_SPACE_UNMAP,
        syscall::ADDRESS_SPACE_RESERVE,
        syscall::PROCESS_INSTALL,
        syscall::THREAD_CREATE,
        syscall::THREAD_START,
    ] {
        assert!(
            calls.contains(&required),
            "the fixture did not make call {required}"
        );
    }
    for (index, &number) in calls.iter().enumerate() {
        let mut probe = Probe::new(image, b"load", Observe::EndAfter(index));
        probe.wait_ended();
        probe.expect_closed();
        let stopped = probe.finish(UserReturn::Ended);
        assert_eq!(
            (stopped.stopped, stopped.count, stopped.calls.get(index)),
            (true, index + 1, Some(&number))
        );
        assert_eq!(
            resources(),
            initial,
            "resources after call {index} ({number})"
        );
    }
    c.pass("ending the creator after each call, through thread start, returns every resource");

    let large = archive_object(GUEST, CHANGE_GROUP + 1);
    let mut probe = Probe::new(large, b"outlive", Observe::EndInMap);
    probe.wait_ended();
    probe.expect_closed();
    let stopped = probe.finish(UserReturn::Ended);
    assert!(stopped.stopped);
    objects::close_kernel_handle(large).expect("close the large source");
    c.check("ending the creator between source map groups returns all resources")
        .equals(resources(), initial.clone());

    let mut probe = Probe::new(image, b"outlive", Observe::EndAfter(trace.count - 1));
    probe.wait_ended();
    let stop = WATCH.lock().as_ref().map(|watch| {
        let last_call = watch.calls.iter().take(watch.count).next_back().copied();
        (watch.stopped, watch.count, last_call)
    });
    c.check("the outliving creator stopped at first start")
        .equals(stop, Some((true, trace.count, Some(syscall::THREAD_START))));
    probe.expect_reply();
    probe.finish(UserReturn::Ended);
    c.pass("a child with the outlive flag answers a third process after the creator ends");

    objects::close_kernel_handle(image).expect("close the source");
    assert!(
        settles(|| resources() == baseline),
        "resources after outliving child"
    );
    c.check("all resources are back at baseline")
        .equals(resources(), baseline);
    process::usermode::drain_spare_stacks();
    assert_eq!(assert_recount(PrivateBacking::default()), ledger);
    c.finish();
}

fn check_install_order(watch: &Watch) {
    assert!(
        watch.returned,
        "creator observed after the builder returned"
    );
    let calls = watch.calls.get(..watch.count).expect("calls");
    let (before, after) = calls.split_at(
        calls
            .iter()
            .position(|&call| call == syscall::PROCESS_INSTALL)
            .expect("first install"),
    );
    assert!(before.contains(&syscall::THREAD_CREATE));
    for call in [
        syscall::THREAD_CREATE,
        syscall::MEMORY_CREATE,
        syscall::ADDRESS_SPACE_MAP,
        syscall::ADDRESS_SPACE_RESERVE,
        syscall::ADDRESS_SPACE_SELF,
    ] {
        assert!(
            !after.contains(&call),
            "setup call {call} followed the first install"
        );
    }
}

fn archive_object(name: &str, pages: u64) -> Handle {
    let bytes = loader::boot_program(name).expect("the image in the archive");
    let length = (bytes.len() as u64 + 8).div_ceil(PAGE).max(pages);
    let mut pages = Pages::new(length).expect("source pages");
    pages
        .write(0, &(bytes.len() as u64).to_le_bytes())
        .expect("image length");
    pages.write(8, bytes).expect("archive copy");
    memory_handle(pages)
}

fn memory_handle(pages: Pages) -> Handle {
    let mut pages = Some(pages);
    objects::with_objects(|arena, kernel| {
        let object = objects::insert_memory(arena, &mut pages).expect("source object");
        kernel
            .insert(Access::new(ObjectKind::MemoryRegion, RW | SHARE), object)
            .expect("source handle")
    })
}

struct Probe {
    creator: UserContext,
    peer: Proxy,
    channel: Handle,
}

impl Probe {
    fn new(image: Handle, mode: &[u8], observe: Observe) -> Self {
        let data = memory_handle(Pages::new(1).expect("grant pages"));
        let (mut peer, _) = Proxy::for_version(version::CURRENT, &[]);
        let (channel, far) = msg::pair(&mut peer, 32, 0);
        let reader = take_reader(&peer, far);
        let image_bytes = loader::boot_program(GUEST).expect("creator in the archive");
        let creator = process::spawn_kernel(NewProcess {
            image: ProgramImage::Elf(image_bytes),
            name: Name::EMPTY,
            args: mode,
            source: GrantSource::BootService { reader },
            grants: &[
                (image, Rights::READ),
                (reader, abi::channel::ENDPOINT_RIGHTS),
                (data, RW | SHARE),
            ],
        })
        .expect("create fixture");
        let creator = UserContext::from_process(creator);
        if mode == b"thread-pressure" {
            process::refuse_handle_growth(creator.handle(), true);
        }
        objects::close_kernel_handle(data).expect("close setup handle");
        let caller = process::object_id(creator.handle()).expect("creator id");
        let mapped_bytes = objects::with_objects(|arena, _| {
            process::address_space(arena, caller)
                .expect("creator space")
                .mappings()
                .mapped_bytes()
        });
        *WATCH.lock() = Some(Watch {
            creator: caller,
            observe,
            calls: [0; CALL_LIMIT],
            count: 0,
            mapped_bytes,
            refuse_target_growth: mode == b"over-capacity",
            returned: false,
            stopped: false,
        });
        process::start(creator.handle()).expect("start creator");

        Self {
            creator,
            peer,
            channel,
        }
    }

    fn expect_reply(&mut self) {
        msg::send(&mut self.peer, self.channel, b"?", &[]).expect("send to the child");
        let mut received = Err(AxiomError::Busy);
        assert!(
            turns_until(|| {
                received = msg::receive(&mut self.peer, self.channel, 24, 0);
                !matches!(received, Err(AxiomError::Busy))
            }),
            "child reply"
        );
        let (bytes, handles, _) = received.unwrap_or_else(|error| {
            let result = self.creator.wait();
            let watch = WATCH
                .lock()
                .as_ref()
                .map(|watch| (watch.calls, watch.count));
            let trace = watch
                .as_ref()
                .and_then(|(calls, count)| calls.get(..*count));
            panic!("child reply: {error:?}, creator: {result:?}, trace: {trace:?}")
        });
        assert!(handles.is_empty());
        let expected: Vec<_> = [
            (ObjectKind::Channel, RW),
            (ObjectKind::MemoryRegion, Rights::READ),
            (ObjectKind::MemoryRegion, Rights::WRITE),
        ]
        .into_iter()
        .flat_map(|(kind, rights)| {
            (kind as u32)
                .to_le_bytes()
                .into_iter()
                .chain(u32::from(rights.bits()).to_le_bytes())
        })
        .collect();
        assert_eq!(bytes, expected);
    }

    fn wait_ended(&self) {
        assert_eq!(self.creator.wait(), Ok(UserReturn::Ended));
    }

    fn expect_closed(&mut self) {
        let mut received = Err(AxiomError::Busy);
        assert!(
            settles(|| {
                received = msg::receive(&mut self.peer, self.channel, 24, 0);
                !matches!(received, Err(AxiomError::Busy))
            }),
            "the peer remains open after the creator ends"
        );
        assert_eq!(received, Err(AxiomError::PeerClosed));
    }

    fn finish(self, expected: UserReturn) -> Watch {
        assert_eq!(self.creator.wait(), Ok(expected));
        WATCH.lock().take().expect("the syscall trace")
    }
}

/// Move a native reader from the fixture peer to the kernel for the same
/// initial grant path as a boot service. This does not add or remove rights.
fn take_reader(peer: &Proxy, reader: Handle) -> Handle {
    let peer = process::object_id(peer.process()).expect("peer id");
    objects::with_objects(|arena, kernel| {
        process::with_handles(arena, peer, |arena, handles| {
            let (kind, rights, id) = handles.resolve(reader)?;
            handles.close(arena, reader)?;
            kernel.insert(Access::new(kind, rights), id)
        })
        .expect("move the reader")
    })
}

fn create(grants: &[(Handle, Rights)], mode: &[u8]) -> UserContext {
    let image = loader::boot_program(GUEST).expect("creator in the archive");
    let handle =
        process::spawn_with_args(ProgramImage::Elf(image), grants, mode).expect("create fixture");
    UserContext::from_process(handle)
}

fn parity() {
    let boot = objects::boot_handles().expect("boot handles");
    let (mut proxy, handles) = Proxy::for_version(version::CURRENT, &[(boot.root, RW | SHARE)]);
    let root = *handles.first().expect("root");
    let file = proxy
        .open(root, REPORT, u64::from((RW | SHARE).bits()) | fs::CREATE)
        .expect("report file");
    let program = proxy
        .open(root, "bin/start-report", Rights::READ.bits().into())
        .expect("reporter file");
    let spawned = proxy
        .spawn(program, &[(file, Rights::WRITE)], b"x\0y")
        .expect("spawn reporter");
    assert_eq!(proxy.wait(spawned), Ok(ExitStatus::Exited(42)));
    let legacy = read_report(&mut proxy, file);

    let image = archive_object("start-report", 1);
    let creator = create(&[(image, Rights::READ), (boot.root, RW | SHARE)], b"report");
    assert_eq!(creator.wait(), Ok(UserReturn::Exited(42)));
    assert_eq!(
        read_report(&mut proxy, file),
        legacy,
        "registers, flags, FS, and start record"
    );
    objects::close_kernel_handle(image).expect("reporter image closed");
    proxy.unlink(root, REPORT).expect("remove report");
}

fn read_report(proxy: &mut Proxy, file: Handle) -> Vec<u8> {
    proxy.seek(file, 0, fs::SEEK_SET).expect("seek");
    let report = proxy.read_file(file, DATA, 1024).expect("read");
    assert!(report.len() > 144, "registers followed by the record");
    report
}

fn inspect_child(creator: ObjectId, args: [u64; 6], expected_handles: usize) {
    let [handle, source, ..] = args;
    let thread = Handle::from_raw(u32::try_from(handle).expect("thread handle"));
    let (child, parent_root, child_root) = objects::with_objects(|arena, _| {
        let caller = arena
            .get(creator)
            .expect("creator")
            .as_process()
            .expect("process");
        let thread = caller
            .lock_handles()
            .handles
            .get(thread, Access::new(ObjectKind::Thread, Rights::ADMIN))
            .expect("thread id");
        let thread = arena
            .get(thread)
            .expect("thread")
            .as_thread()
            .expect("thread");
        let child = thread.process;
        let name = Name::new("delegate-child").expect("name");
        let process = arena
            .get(child)
            .expect("child")
            .as_process()
            .expect("process");
        assert_eq!(process.name, name, "child name");
        assert_eq!(thread.name, name, "first thread name");
        let space = process::address_space(arena, child).expect("child space");
        assert_eq!(
            space
                .mappings()
                .region(STACK_REGION.0)
                .expect("guard range")
                .usage,
            Usage::Reserved,
        );
        let child_root = space.root();
        drop(space);
        let parent_root = process::address_space(arena, creator)
            .expect("creator space")
            .root();
        (child, parent_root, child_root)
    });
    let mut entry = [0; ThreadStart::SIZE];
    memory::read_user(
        UserAddress {
            root: parent_root,
            virt: source,
        },
        &mut entry,
    )
    .expect("entry settings");
    let entry = ThreadStart::decode(&entry);
    let [library, record] = entry.args;
    assert_eq!((entry.thread_pointer, library, entry.stack % 16), (0, 0, 0));
    let length = inspect_record(
        child,
        UserAddress {
            root: child_root,
            virt: record,
        },
        expected_handles,
    );
    check_layout(child, child_root, (entry, length));
}

fn inspect_record(child: ObjectId, address: UserAddress, count: usize) -> usize {
    let mut header = [0; start::HEADER_SIZE];
    memory::read_user(address, &mut header).expect("record header");
    let length = start::block_length(&header).expect("record length");
    let mut bytes = vec![0; length];
    memory::read_user(address, &mut bytes).expect("record");
    let record = StartRecord::parse(&bytes).expect("valid start record");
    assert!(record.kinds().eq([Kind::HANDLES, Kind::ARGUMENTS]));
    if count == 10 {
        assert_eq!(length, start::MAX_LENGTH);
        let mut args = record.arguments();
        assert_eq!(args.next(), Some(b"child".as_slice()));
        assert!(
            args.next()
                .is_some_and(|arg| arg.len() == 65_313 && arg.iter().all(|&byte| byte == b'z'))
        );
        assert_eq!(args.next(), None);
    } else {
        assert!(record.arguments().eq([b"child".as_slice()]));
    }
    objects::with_objects(|arena, _| {
        let process = arena
            .get(child)
            .expect("child")
            .as_process()
            .expect("process");
        assert_eq!(process.lock_handles().handles.iter().count(), count);
        assert_eq!(record.handles().len(), count);
        for (index, handle) in (0..).zip(record.handles()) {
            let (role, argument, kind, rights) = match index {
                0 => (Role::GRANT, 0, ObjectKind::Channel, RW),
                1 => (Role::GRANT, 1, ObjectKind::MemoryRegion, Rights::READ),
                2 => (Role::GRANT, 2, ObjectKind::MemoryRegion, Rights::WRITE),
                _ => (
                    Role::from_raw(USER_ROLE_BASE),
                    7,
                    ObjectKind::MemoryRegion,
                    Rights::READ,
                ),
            };
            assert_eq!((handle.role, handle.argument), (role, argument));
            let (actual_kind, actual_rights, _) = process
                .lock_handles()
                .handles
                .resolve(handle.as_handle().expect("child handle"))
                .expect("in the child table");
            assert_eq!((actual_kind, actual_rights), (kind, rights));
        }
    });
    length
}

fn check_layout(child: ObjectId, root: u64, (entry, length): (ThreadStart, usize)) {
    let image = loader::boot_program(GUEST).expect("image");
    let plan = elf_check::validate(image, &loader::policy()).expect("kernel load plan");
    assert_eq!(entry.entry, plan.entry);
    assert!(memory::user_access(root, STACK_REGION.0).is_none());
    let [_, record] = entry.args;
    objects::with_objects(|arena, _| {
        let space = process::address_space(arena, child).expect("child space");
        let table = space.mappings();
        check_mapping(
            arena,
            table,
            (STACK_BOTTOM..STACK_TOP, Permissions::READ_WRITE),
        );
        if entry.stack == STACK_TOP {
            let size = (length as u64).next_multiple_of(PAGE);
            check_mapping(arena, table, (record..record + size, Permissions::READ));
        }
        for segment in plan.segments() {
            let (first, end) = segment.pages();
            check_mapping(arena, table, (first..end, segment.permissions.mapping()));
        }
    });

    check_pages(root, STACK_BOTTOM..STACK_TOP, Permissions::READ_WRITE);
    if entry.stack == STACK_TOP {
        let size = (length as u64).next_multiple_of(PAGE);
        check_pages(root, record..record + size, Permissions::READ);
    }
    for segment in plan.segments() {
        let (first, end) = segment.pages();
        check_pages(root, first..end, segment.permissions.mapping());
        let mut bytes = vec![0xff; usize::try_from(end - first).expect("segment size")];
        memory::read_user(UserAddress { root, virt: first }, &mut bytes).expect("segment contents");
        let left = usize::try_from(segment.vaddr - first).expect("segment start");
        let (prefix, contents) = bytes.split_at(left);
        let file = segment.file_bytes(image).expect("file bytes");
        let (contents, tail) = contents.split_at(file.len());
        assert_eq!(contents, file);
        assert!(prefix.iter().chain(tail).all(|&byte| byte == 0));
    }
}

fn check_mapping(
    arena: &ObjectArena,
    table: &mapping_table::MappingTable<ObjectId>,
    (range, expected): (core::ops::Range<u64>, Permissions),
) {
    let region = table.region(range.start).expect("mapped region");
    assert_eq!(
        region.span,
        mapping_table::Span::new(range.start, range.end - range.start).expect("range"),
        "whole mapped range at {:#x}",
        range.start
    );
    let Usage::Mapped(mapping) = region.usage else {
        panic!("missing child mapping at {:#x}", range.start);
    };
    assert_eq!(mapping.offset, 0);
    assert_eq!(mapping.permissions, expected);
    assert_eq!(
        mapping.maximum, expected,
        "maximum mapping permissions at {:#x}",
        range.start
    );
    assert_eq!(
        arena.references(mapping.object),
        Ok(1),
        "private child mapping at {:#x}",
        range.start
    );
}

fn check_pages(root: u64, range: core::ops::Range<u64>, expected: Permissions) {
    let page_size = usize::try_from(PAGE).expect("page size");
    for address in range.step_by(page_size) {
        let access = memory::user_access(root, address).expect("mapped page");
        assert_eq!(
            (access.writable, access.executable),
            (
                expected.contains(Permissions::WRITE),
                expected.contains(Permissions::EXECUTE)
            ),
            "hardware access at {address:#x}",
        );
    }
}
