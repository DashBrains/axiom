//! Native service channels driven through the syscall proxy.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::channel::{CallRequest, HandleTransfer, MAX_BYTES, MAX_HANDLES, MessageInfo};
use abi::{AxiomError, Handle, syscall};
use alloc::vec::Vec;

use super::deadlines::deadline_in;
use super::msg::{INFO, create_pair, handle, receive};
use super::proxy::{DATA, PATH_A, PATH_B, Proxy, raw};

impl Proxy {
    pub(super) fn service_channel(&mut self) -> Result<(Handle, Handle), AxiomError> {
        create_pair(
            self,
            u32::try_from(MAX_BYTES).expect("ABI byte limit"),
            u32::try_from(MAX_HANDLES).expect("ABI handle limit"),
        )
    }

    #[expect(clippy::too_many_arguments, reason = "mirrors the channel send fields")]
    pub(super) fn send_native(
        &mut self,
        endpoint: Handle,
        bytes: &[u8],
        transfers: &[HandleTransfer],
    ) -> Result<(), AxiomError> {
        let input = self.native_send_args(endpoint, (bytes, transfers));
        self.call(syscall::CHANNEL_SEND, input).map(|_| ())
    }

    pub(super) fn native_send_args(
        &mut self,
        endpoint: Handle,
        (bytes, transfers): (&[u8], &[HandleTransfer]),
    ) -> [u64; 5] {
        self.write_message(bytes, transfers);
        [
            raw(endpoint),
            DATA,
            bytes.len() as u64,
            PATH_A,
            transfers.len() as u64,
        ]
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors the channel receive fields"
    )]
    pub(super) fn receive_native(
        &mut self,
        endpoint: Handle,
        length: usize,
        handles: usize,
    ) -> Result<(Vec<u8>, Vec<Handle>), AxiomError> {
        let (bytes, handles, _) = receive(
            self,
            endpoint,
            u32::try_from(length).expect("receive byte limit"),
            u32::try_from(handles).expect("receive handle limit"),
        )?;
        Ok((
            bytes,
            handles
                .iter()
                .map(|received| handle(received.handle))
                .collect(),
        ))
    }

    pub(super) fn wait_native(
        &mut self,
        endpoint: Handle,
        timeout: u64,
    ) -> Result<Vec<u8>, AxiomError> {
        self.wait_any(&[endpoint], timeout)?;
        self.receive_native(endpoint, MAX_BYTES, 0)
            .map(|(bytes, _)| bytes)
    }

    pub(super) fn start_service_call(
        &mut self,
        endpoint: Handle,
        (bytes, transfers, timeout): (&[u8], &[HandleTransfer], u64),
    ) {
        self.write_message(bytes, transfers);
        let record = CallRequest {
            request_bytes: DATA,
            request_handles: PATH_A,
            reply_bytes: DATA,
            reply_handles: PATH_B,
            info: INFO,
            request_length: u32::try_from(bytes.len()).expect("request byte count"),
            request_count: u32::try_from(transfers.len()).expect("request handle count"),
            reply_capacity: u32::try_from(MAX_BYTES).expect("ABI byte limit"),
            ..CallRequest::default()
        };
        let address = PATH_A + 256;
        self.write(address, &record.encode());
        self.post(
            syscall::CHANNEL_CALL,
            [raw(endpoint), address, deadline_in(timeout), 0, 0],
        );
    }

    pub(super) fn finish_service_call(&mut self) -> Result<Vec<u8>, AxiomError> {
        self.finish()?;
        let mut info = [0; MessageInfo::SIZE];
        self.read(INFO, &mut info);
        let (size, _) = info.split_first_chunk::<4>().expect("reply length");
        let mut bytes = alloc::vec![0; u32::from_le_bytes(*size) as usize];
        self.read(DATA, &mut bytes);
        Ok(bytes)
    }

    fn write_message(&mut self, bytes: &[u8], transfers: &[HandleTransfer]) {
        self.write(DATA, bytes);
        let records: Vec<_> = transfers
            .iter()
            .flat_map(|transfer| transfer.encode())
            .collect();
        self.write(PATH_A, &records);
    }
}

pub(super) fn handle_count(process: Handle) -> usize {
    let id = crate::process::object_id(process).expect("service process");
    crate::objects::with_objects(|arena, _| {
        arena
            .get(id)
            .expect("process")
            .as_process()
            .expect("process")
            .lock_handles()
            .handles
            .stats()
            .in_use
    })
}

pub(super) fn await_handle_count(process: Handle, expected: usize) {
    let deadline = crate::scheduler::clock::ticks() + 500;
    while handle_count(process) != expected {
        assert!(
            crate::scheduler::clock::ticks() < deadline,
            "service kept handles"
        );
        crate::scheduler::kernel_yield();
    }
}

#[cfg(any(feature = "test-ipc", feature = "test-netd", feature = "test-services"))]
pub(crate) mod stop {
    use abi::Rights;
    use abi::channel::FOREVER;
    use object_arena::ObjectId;

    use super::{AxiomError, Handle, Proxy, Vec};
    use crate::ipc;
    use crate::objects::{ObjectArena, ProcessState};
    use crate::process::{
        self, UserReturn,
        services::{self, Service},
    };
    use crate::synchronization::{Lock, LockName};

    struct PendingEnd {
        caller: ObjectId,
        service: ObjectId,
    }

    static PENDING: Lock<Option<PendingEnd>> = Lock::new(LockName::Test, None);

    pub(crate) fn call_commit_needs_arena(caller: ObjectId) -> bool {
        PENDING
            .lock()
            .as_ref()
            .is_some_and(|pending| pending.caller == caller)
    }

    /// Ends the receiving service after this call queues its request.
    pub(in crate::tests) fn call(
        proxy: &mut Proxy,
        service: Service,
        (endpoint, request): (Handle, &[u8]),
    ) -> Result<Vec<u8>, AxiomError> {
        let caller = process::object_id(proxy.process()).expect("caller process");
        let running = services::process(service).expect("running service");
        let receiver = process::object_id(running).expect("service process");
        let pending = PendingEnd {
            caller,
            service: receiver,
        };
        assert!(
            PENDING.lock().replace(pending).is_none(),
            "the earlier call did not commit"
        );

        proxy.start_service_call(endpoint, (request, &[], FOREVER));
        let reply = proxy.finish_service_call();
        assert!(PENDING.lock().is_none(), "the service call did not commit");
        services::stop(service).expect("release the service");
        reply
    }

    /// Marks the service before it can take the request, in the commit's object hold.
    pub(crate) fn after_call_commit(
        arena: &mut ObjectArena,
        caller: ObjectId,
        (peer_id, id): (ObjectId, u16),
    ) {
        let Some(pending) = PENDING.lock().take_if(|pending| pending.caller == caller) else {
            return;
        };

        let peer = ipc::endpoint(arena, peer_id).expect("live service endpoint");
        let queued = peer.with_queue(|queue| {
            queue
                .front()
                .is_some_and(|request| request.payload.as_slice().starts_with(&id.to_le_bytes()))
        });
        assert_eq!(
            queued,
            Ok(true),
            "the service has not read the call's request"
        );
        let service = arena
            .get(pending.service)
            .expect("service object")
            .as_process()
            .expect("service process");
        assert!(
            service
                .lock_handles()
                .handles
                .iter()
                .any(|(access, id)| id == peer_id && access.rights.contains(Rights::READ)),
            "the service holds the queued request's reader"
        );

        process::end(
            arena,
            pending.service,
            ProcessState::Finished(UserReturn::Exited(0)),
        );
    }
}

pub(super) fn connect_reader_refs(service: crate::process::services::Service) -> u32 {
    let connect = crate::process::services::connect(service).expect("kernel connect handle");
    crate::objects::with_objects(|arena, kernel| {
        let (_, _, end) = kernel.resolve(connect).expect("connect grant");
        let peer = crate::ipc::endpoint(arena, end)
            .expect("connect endpoint")
            .peer();
        arena.references(peer).expect("service reader reference")
    })
}

#[cfg(any(
    feature = "test-netd",
    feature = "test-services",
    feature = "test-shm",
    feature = "test-tcp"
))]
pub(super) fn thread_slot(service: crate::process::services::Service) -> usize {
    let process = crate::process::services::process(service).expect("a running service");
    crate::process::thread_slot(process).expect("the thread of the service")
}

/// Waits until the service has nothing to do and sleeps in its wait set. A service
/// that comes back for an event that it does not handle never does.
#[cfg(any(feature = "test-netd", feature = "test-shm", feature = "test-tcp"))]
pub(super) fn await_asleep(service: crate::process::services::Service) {
    use crate::scheduler::{Block, ThreadState};

    let slot = thread_slot(service);
    let is_asleep = || {
        matches!(
            crate::scheduler::state(slot),
            ThreadState::Blocked(Block::Set { .. })
        )
    };
    // A woken thread still counts as blocked until its next turn. A yield of the
    // kernel thread gives each thread that is ready one.
    crate::scheduler::kernel_yield();

    let deadline = crate::scheduler::clock::ticks() + 500;
    loop {
        // A yield can return at each tick, when a service with a timer is at work on
        // another CPU. So look through a whole tick.
        let tick = crate::scheduler::clock::ticks();
        while crate::scheduler::clock::ticks() == tick {
            if is_asleep() {
                return;
            }
            core::hint::spin_loop();
        }
        assert!(tick < deadline, "the service never sleeps");
        crate::scheduler::kernel_yield();
    }
}

/// The messages in the queues of a channel.
#[cfg(any(feature = "test-netd", feature = "test-services", feature = "test-tcp"))]
pub(super) struct Queued {
    /// Those for the program itself.
    pub(super) here: usize,
    /// Those that the other side has not taken.
    pub(super) there: usize,
}

#[cfg(any(feature = "test-netd", feature = "test-services", feature = "test-tcp"))]
pub(super) fn queued(proxy: &Proxy, handle: Handle) -> Queued {
    let id = crate::process::object_id(proxy.process()).expect("client process");
    crate::objects::with_objects(|arena, _| {
        let process = arena
            .get(id)
            .expect("client")
            .as_process()
            .expect("process");
        let (_, _, end) = process
            .lock_handles()
            .handles
            .resolve(handle)
            .expect("client handle");
        let length = |end| {
            let end = crate::ipc::endpoint(arena, end).expect("an endpoint");
            end.with_queue(crate::ipc::NativeQueue::len)
                .expect("native queue")
        };
        Queued {
            here: length(end),
            there: length(crate::ipc::endpoint(arena, end).expect("client end").peer()),
        }
    })
}

#[cfg(any(feature = "test-netd", feature = "test-services", feature = "test-tcp"))]
pub(super) fn await_full_queue(proxy: &Proxy, handle: Handle) {
    let deadline = crate::scheduler::clock::ticks() + 500;
    while queued(proxy, handle).here != abi::channel::QUEUE_MESSAGES {
        assert!(
            crate::scheduler::clock::ticks() < deadline,
            "client queue did not fill"
        );
        crate::scheduler::kernel_yield();
    }
}
