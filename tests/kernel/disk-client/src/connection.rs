//! The client's side of `disk-protocol`.

use alloc::format;
use alloc::string::String;
use core::ptr;

use disk_protocol::{
    Disk, FLAG_FLUSH, Hello, HelloReply, MESSAGE_BYTES as REPLY_BYTES, Reply, Request,
    SHARED_BYTES, SharedMemory, Status, VERSION,
};
use user_runtime::abi::channel::{MESSAGE_BYTES, MESSAGE_HANDLES};
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::memory::{MapRequest, Permissions};
use user_runtime::abi::{AxiomError, ObjectKind, Rights};
use user_runtime::memory::AddressSpace;
use user_runtime::{
    ChannelCall, Deadline, MessageTransfer, OwnedHandle, Received, channel_call, channel_create,
    channel_receive, channel_send, object_wait, yield_now,
};

use crate::{Outcome, step};

const RW: Rights = Rights::READ.union(Rights::WRITE);

/// The channel to the driver, and the memory that both have.
pub(crate) struct Connection {
    driver: OwnedHandle,
    shared: Option<SharedMemory>,
}

impl Connection {
    /// Connects with a channel whose messages can be as large as any, which the driver has to
    /// bear.
    pub(crate) fn new(entry: &OwnedHandle) -> Outcome<Self> {
        let limits = [MESSAGE_BYTES, MESSAGE_HANDLES].map(|limit| u32::try_from(limit).ok());
        let [Some(bytes), Some(handles)] = limits else {
            return Err(String::from("the limits"));
        };
        let (driver, mut theirs) = step("channel_create", channel_create(bytes, handles))?;
        let hello = Hello::new(VERSION);
        let transfers = &mut [MessageTransfer::Move(&mut theirs, RW)];
        step("hello", send_hello(entry, &hello.encode(), transfers))?;

        let connection = Self {
            driver,
            shared: None,
        };
        connection.wait()?;
        let mut reply = [0; HelloReply::SIZE];
        let received = channel_receive(&connection.driver, &mut reply, &mut []);
        let received = step("the reply to the hello", received)?;
        let reply = reply.get(..received.bytes).unwrap_or_default();
        HelloReply::decode(hello, reply, received.handles)
            .ok()
            .filter(|reply| reply.accepted())
            .map(|_| connection)
            .ok_or_else(|| String::from("the driver refuses the hello"))
    }

    /// Waits for a message, or for the end of the driver.
    fn wait(&self) -> Outcome {
        let driver = step("the channel", self.driver.as_handle())?;
        let wait = object_wait(driver, Conditions::READABLE, Deadline::NEVER);
        step("object_wait", wait).map(|_| ())
    }

    pub(crate) fn shared(&self) -> Outcome<&SharedMemory> {
        self.shared
            .as_ref()
            .ok_or_else(|| String::from("the disk is not open"))
    }

    /// Opens the disk, which must take writes and flushes, and maps the shared memory.
    pub(crate) fn open(&mut self) -> Outcome {
        let mut received = [None];
        let reply = self.call(&Request::Open.encode(), (&mut [], &mut received))?;
        let [memory] = received;
        let memory = memory.ok_or_else(|| String::from("no memory came with the reply"))?;
        if reply.status != Status::Done
            || reply.disk.flags != FLAG_FLUSH
            || memory.kind() != Some(ObjectKind::MemoryRegion)
            || memory.rights() != Some(RW)
        {
            return Err(format!("the reply to open: {reply:?}, {memory:?}"));
        }

        let object = step("the handle", memory.handle.as_handle())?;
        let request = MapRequest {
            object: object.to_raw().into(),
            length: SHARED_BYTES as u64,
            permissions: Permissions::READ_WRITE.bits(),
            maximum: Permissions::READ_WRITE.bits(),
            ..MapRequest::default()
        };
        let space = step("address_space_self", AddressSpace::own())?;
        let start = step("address_space_map", space.map(&request))?;
        let start = usize::try_from(start).map_err(|_| String::from("the address"))?;
        // SAFETY: the mapping has this size and stays until the program ends. Only this value
        // uses it.
        let shared = unsafe { SharedMemory::new(ptr::with_exposed_provenance_mut(start)) };
        self.shared = Some(shared);
        Ok(())
    }

    /// Makes a request that the disk must do.
    pub(crate) fn done(&self, request: Request) -> Outcome {
        let reply = self.call(&request.encode(), (&mut [], &mut []))?;
        expect_done(reply)
    }

    /// Sends any bytes and handles, and waits for the reply as long as the driver lives.
    pub(crate) fn call(
        &self,
        request: &[u8],
        (transfers, received): (&mut [MessageTransfer<'_>], &mut [Option<Received>]),
    ) -> Outcome<Reply> {
        let mut reply = [0; REPLY_BYTES];
        let call = ChannelCall {
            request,
            transfers,
            reply: &mut reply,
            received,
            deadline: Deadline::NEVER,
        };
        let message = step("channel_call", channel_call(&self.driver, call))?;
        decode(reply.get(..message.bytes))
    }

    /// Sends a request and does not wait.
    pub(crate) fn begin(&self, request: Request) -> Result<(), AxiomError> {
        channel_send(&self.driver, &request.encode(), &mut [])
    }

    /// The reply to such a request, if it is there. `None` before that.
    pub(crate) fn try_end(&self) -> Outcome<Option<Reply>> {
        let mut reply = [0; REPLY_BYTES];
        match channel_receive(&self.driver, &mut reply, &mut []) {
            Ok(message) => decode(reply.get(..message.bytes)).map(Some),
            Err(AxiomError::Busy) => Ok(None),
            Err(error) => Err(format!("channel_receive: {error:?}")),
        }
    }

    /// Waits for the reply to such a request, which the disk must have done.
    pub(crate) fn end(&self) -> Outcome {
        loop {
            if let Some(reply) = self.try_end()? {
                return expect_done(reply);
            }
            self.wait()?;
        }
    }

    /// Sends bytes to which no reply comes.
    pub(crate) fn send(&self, bytes: &[u8]) -> Outcome {
        step("channel_send", channel_send(&self.driver, bytes, &mut []))
    }
}

/// Sends to the channel on which the driver takes its client, and waits for room there. The
/// driver takes one message at a time, so earlier hellos can still fill it.
pub(crate) fn send_hello(
    entry: &OwnedHandle,
    bytes: &[u8],
    transfers: &mut [MessageTransfer<'_>],
) -> Result<(), AxiomError> {
    loop {
        match channel_send(entry, bytes, transfers) {
            Err(AxiomError::Busy) => yield_now(),
            result => return result,
        }
    }
}

fn decode(bytes: Option<&[u8]>) -> Outcome<Reply> {
    bytes
        .and_then(|bytes| Reply::decode(bytes).ok())
        .ok_or_else(|| String::from("the reply makes no sense"))
}

fn expect_done(reply: Reply) -> Outcome {
    if reply.status != Status::Done || reply.disk != Disk::default() {
        return Err(format!("{:?}", reply.status));
    }
    Ok(())
}
