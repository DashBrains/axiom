//! Native service channels driven through the syscall proxy.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::channel::{CallRequest, HandleTransfer, MAX_BYTES, MAX_HANDLES, MessageInfo};
use abi::{AxiomError, Handle, syscall};
use alloc::vec::Vec;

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
            [raw(endpoint), address, timeout, 0, 0],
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

pub(super) fn park_call(proxy: &Proxy) {
    use crate::scheduler::{self, Block, ThreadState, clock};

    let until = clock::ticks() + 500;
    loop {
        if matches!(
            scheduler::state(proxy.slot()),
            ThreadState::Blocked(Block::Message { .. })
        ) {
            return;
        }
        assert!(
            !proxy.is_done() && clock::ticks() < until,
            "the call did not park"
        );
        scheduler::kernel_yield();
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

#[cfg(any(feature = "test-netd", feature = "test-services"))]
pub(super) fn await_full_queue(proxy: &Proxy, handle: Handle) {
    let id = crate::process::object_id(proxy.process()).expect("client process");
    let deadline = crate::scheduler::clock::ticks() + 500;
    loop {
        let ready = crate::objects::with_objects(|arena, _| {
            let process = arena
                .get(id)
                .expect("client")
                .as_process()
                .expect("process");
            let (_, _, end) = process.handles.resolve(handle).expect("client handle");
            let queue = crate::ipc::endpoint(arena, end)
                .expect("client endpoint")
                .native_queue()
                .expect("native queue");
            queue.len() == abi::channel::QUEUE_MESSAGES
        });
        if ready {
            return;
        }
        assert!(
            crate::scheduler::clock::ticks() < deadline,
            "client queue did not fill"
        );
        crate::scheduler::kernel_yield();
    }
}
