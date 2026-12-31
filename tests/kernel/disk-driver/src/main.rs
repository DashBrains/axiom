//! `disk-driver`: drives one VirtIO disk and serves one client (`disk-protocol`).
//!
//! **What it is started with.** Slot 0 is the device, with `READ` and `WRITE`, and slot 1 the
//! end of a channel, with `WRITE`. The first argument is the request time limit in seconds.
//! The test can give a second argument, the number of requests allowed to notify the disk.
//! It gets neither the devices root nor a console, so it cannot take another device, stop or
//! pass on this one, or read a file. Its exit status says why it ended ([`Exit`]).
//!
//! **How it gets its client.** Once the disk works, the driver sends the connect end of a new
//! channel through slot 1. That says that it is ready, and whoever has started it gives the
//! end to a client. It serves the first one that connects, and closes everything but the
//! device, its interrupt, and the channel of that client.
//!
//! **What it trusts.** Only the kernel. A request is checked before use, and so is each number
//! that the device reports. The device writes to the driver's own pages and never to those
//! that the client can change. So the data is copied twice, between those pages and a private
//! buffer, and between the buffer and the shared memory. The driver code of the kernel owns
//! its pages alone, and they stay pinned until the device is reset, longer than a client
//! lives.
//!
//! **How it ends.** With the client, or with the disk: after a request that the disk did not
//! finish in time or finished in a wrong way, the driver tells its client that the outcome is
//! unknown, and ends. The kernel then resets the disk, and a new driver can have it.

#![no_std]
#![no_main]
#![expect(unsafe_code, reason = "device register access and raw shared mappings")]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

mod device;
mod interrupt;
mod mapping;

use core::time::Duration;

use disk_protocol::{
    ClientRoom, Disk, Exit, FLAG_FLUSH, FLAG_READ_ONLY, Hello, Incoming, MESSAGE_BYTES, Range,
    Reply, Request, SHARED_BYTES, SharedMemory, Status, VERSION,
};
use user_runtime::abi::channel::{MESSAGE_BYTES as MAX_BYTES, MESSAGE_HANDLES};
use user_runtime::abi::conditions::Conditions;
use user_runtime::abi::process::Grant;
use user_runtime::abi::{AxiomError, Rights};
use user_runtime::{
    Deadline, MessageTransfer, OwnedHandle, ServiceReplyCapacity, Start, Static,
    accept_service_with_capacity, channel_create, channel_receive, channel_send, memory,
    object_wait,
};
use virtio_blk::{Error, VirtioBlk};

use device::Region;
use interrupt::InterruptWait;

user_runtime::main!(run);

const DEVICE_SLOT: usize = 0;
const STARTER_SLOT: usize = 1;
/// The longest time limit of a request, in seconds.
const MAX_LIMIT: u64 = 60;

/// What does not fit the stack well.
struct Buffers {
    /// Room for every message that a channel can have, so none can block the queue.
    message: [u8; MAX_BYTES],
    /// Data on its way between the pages of the disk and those of the client.
    data: [u8; SHARED_BYTES],
}

static BUFFERS: Static<Buffers> = Static::new(Buffers {
    message: [0; MAX_BYTES],
    data: [0; SHARED_BYTES],
});

fn run(start: &Start) -> u64 {
    let exit = match serve(start) {
        Ok(never) => match never {},
        Err(exit) => exit,
    };
    exit.code()
}

/// There is no end without a reason.
enum Never {}

fn serve(start: &Start) -> Result<Never, Exit> {
    let handle = |slot| start.handle(slot).map(OwnedHandle::adopt);
    let device = handle(DEVICE_SLOT).ok_or(Exit::BadStart)?;
    let starter = handle(STARTER_SLOT).ok_or(Exit::BadStart)?;
    let (limit, notifications) = options(start).ok_or(Exit::BadStart)?;
    let Buffers { message, data } = BUFFERS.take().ok_or(Exit::BadStart)?;

    let disk = device::set_up(&device, (limit, notifications))?;
    let mut service = Service {
        disk,
        client: first_client(starter)?,
        shared: None,
        data,
    };
    loop {
        let incoming = service.next_message(message)?;
        // Nobody can wait for the reply to a message without an identifier.
        if let Some(incoming) = incoming {
            service.answer(incoming)?;
        }
    }
}

fn options(start: &Start) -> Option<(Duration, Option<u16>)> {
    let mut args = start.args()?.split_ascii_whitespace();
    let seconds: u64 = args.next()?.parse().ok()?;
    let notifications = match args.next() {
        Some(count) => Some(count.parse().ok()?),
        None => None,
    };
    if !(1..=MAX_LIMIT).contains(&seconds) || args.next().is_some() {
        return None;
    }

    Some((Duration::from_secs(seconds), notifications))
}

/// Sends the connect end to the starter, and waits until a client has connected. The end of
/// all who could do that is the end of the driver.
fn first_client(starter: OwnedHandle) -> Result<OwnedHandle, Exit> {
    let limit = u32::try_from(Hello::SIZE).map_err(|_| Exit::Refused)?;
    let (entry, connect) = channel_create(limit, 1).map_err(|_| Exit::Refused)?;
    let to = starter.as_handle().map_err(|_| Exit::Refused)?;
    let grant = Grant {
        handle: connect.as_handle().map_err(|_| Exit::Refused)?,
        rights: Rights::WRITE | Rights::DUPLICATE | Rights::TRANSFER,
    };
    let sent = user_runtime::send(to, &[], &[grant]);
    sent.map_err(|error| ended_or_refused(error, Exit::Served))?;
    drop((starter, connect));

    let capacity = ServiceReplyCapacity {
        bytes: MESSAGE_BYTES,
        handles: 1,
    };
    loop {
        wait_for_message(&entry)?;
        match accept_service_with_capacity(&entry, VERSION, (capacity, ClientRoom::Available)) {
            Ok(Some((client, _))) => return Ok(client),
            // A hello that is none.
            Ok(None) | Err(AxiomError::Busy) => {}
            Err(error) => return Err(ended_or_refused(error, Exit::Served)),
        }
    }
}

/// Waits until a message is there, or can never come.
fn wait_for_message(channel: &OwnedHandle) -> Result<(), Exit> {
    let channel = channel.as_handle().map_err(|_| Exit::Refused)?;
    object_wait(channel, Conditions::READABLE, Deadline::NEVER)
        .map(|_| ())
        .map_err(|_| Exit::Refused)
}

/// Why the driver ends after a call on a channel has failed: `ended` if the other side has
/// gone.
fn ended_or_refused(error: AxiomError, ended: Exit) -> Exit {
    if error == AxiomError::PeerClosed {
        ended
    } else {
        Exit::Refused
    }
}

/// The disk and its client.
struct Service {
    disk: VirtioBlk<Region, InterruptWait>,
    client: OwnedHandle,
    /// The memory that the client has too, once it has opened the disk.
    shared: Option<SharedMemory>,
    data: &'static mut [u8; SHARED_BYTES],
}

impl Service {
    /// Waits for a message. Handles in it are closed at once, because no request has any.
    fn next_message(&self, buffer: &mut [u8]) -> Result<Option<Incoming>, Exit> {
        loop {
            wait_for_message(&self.client)?;

            let mut handles = [const { None }; MESSAGE_HANDLES];
            let message = match channel_receive(&self.client, buffer, &mut handles) {
                Ok(message) => message,
                // The wait was for something that is gone.
                Err(AxiomError::Busy) => continue,
                Err(AxiomError::PeerClosed) => return Err(Exit::Served),
                Err(_) => return Err(Exit::Refused),
            };
            let bytes = buffer.get(..message.bytes).ok_or(Exit::Refused)?;
            return Ok(Incoming::decode(bytes, message.handles));
        }
    }

    /// Does the request and replies. An error is the end of the driver.
    fn answer(&mut self, Incoming { id, request }: Incoming) -> Result<(), Exit> {
        let outcome = match request {
            Some(Request::Open) => return self.open(id),
            Some(Request::Read(range)) => self.read(range),
            Some(Request::Write(range)) => self.write(range),
            Some(Request::Flush) => self.flush(),
            None => Ok(Status::Refused),
        };

        // The client learns that the disk is lost before the driver ends.
        let status = outcome.unwrap_or(Status::Lost);
        self.reply(Reply {
            id,
            status,
            disk: Disk::default(),
        })?;
        outcome.map(|_| ())
    }

    fn open(&mut self, id: u16) -> Result<(), Exit> {
        if self.shared.is_some() {
            return self.reply(Reply {
                id,
                status: Status::Refused,
                disk: Disk::default(),
            });
        }

        const RW: Rights = Rights::READ.union(Rights::WRITE);
        let object = memory::create(SHARED_BYTES as u64, RW | Rights::TRANSFER);
        let mut object = object.map(OwnedHandle::adopt).map_err(|_| Exit::Refused)?;
        let start = mapping::map(&object, SHARED_BYTES as u64).map_err(|_| Exit::Refused)?;
        // SAFETY: the mapping has this size, stays until the program ends, and only this
        // value uses it here.
        self.shared = Some(unsafe { SharedMemory::new(start.cast()) });

        let mut flags = 0;
        if self.disk.read_only() {
            flags |= FLAG_READ_ONLY;
        }
        if self.disk.supports_flush() {
            flags |= FLAG_FLUSH;
        }
        let reply = Reply {
            id,
            status: Status::Done,
            disk: Disk {
                flags,
                sectors: self.disk.capacity(),
            },
        };
        self.send(
            &reply.encode(),
            &mut [MessageTransfer::Move(&mut object, RW)],
        )
    }

    fn read(&mut self, range: Range) -> Result<Status, Exit> {
        let (Some(shared), Some(data)) = (&self.shared, self.data.get_mut(..range.bytes())) else {
            return Ok(Status::Refused);
        };
        let result = self.disk.read(range.first(), data);

        if result.is_ok() {
            shared.write(data);
        }
        status(result)
    }

    fn write(&mut self, range: Range) -> Result<Status, Exit> {
        let (Some(shared), Some(data)) = (&self.shared, self.data.get_mut(..range.bytes())) else {
            return Ok(Status::Refused);
        };

        // The client can change the memory meanwhile, so the disk gets this one copy.
        shared.read(data);
        status(self.disk.write(range.first(), data))
    }

    fn flush(&mut self) -> Result<Status, Exit> {
        if self.shared.is_none() {
            return Ok(Status::Refused);
        }
        status(self.disk.flush())
    }

    fn reply(&self, reply: Reply) -> Result<(), Exit> {
        self.send(&reply.encode(), &mut [])
    }

    /// Sends without a wait. A client that calls has room for its reply, because it reads
    /// each one before the next request.
    fn send(
        &self,
        reply: &[u8; MESSAGE_BYTES],
        transfers: &mut [MessageTransfer<'_>],
    ) -> Result<(), Exit> {
        match channel_send(&self.client, reply, transfers) {
            Ok(()) => Ok(()),
            Err(AxiomError::PeerClosed) => Err(Exit::Served),
            Err(AxiomError::Busy) => Err(Exit::ClientStuck),
            Err(_) => Err(Exit::Refused),
        }
    }
}

/// What the client learns, or why the driver has to end.
fn status(result: Result<(), Error>) -> Result<Status, Exit> {
    match result {
        Ok(()) => Ok(Status::Done),
        Err(Error::OutOfRange) => Ok(Status::OutOfRange),
        Err(Error::ReadOnly) => Ok(Status::ReadOnly),
        Err(Error::Unsupported | Error::DeviceUnsupported) => Ok(Status::Unsupported),
        Err(Error::IoError) => Ok(Status::Failed),
        // `Range` has only good lengths, so this is no answer to a request.
        Err(Error::BadLength) => Ok(Status::Refused),
        Err(Error::Timeout) => Err(Exit::TimedOut),
        Err(Error::Malformed(_)) => Err(Exit::Malformed),
        Err(Error::Gone) => Err(Exit::DeviceGone),
        // The setup reports these, and a disk that has failed gets no further request.
        Err(
            Error::BadRegion
            | Error::ResetTimeout
            | Error::NotModern
            | Error::FeaturesRejected
            | Error::BadQueue
            | Error::UnstableConfig
            | Error::DeviceFailed
            | Error::VectorRefused
            | Error::Failed,
        ) => Err(Exit::Setup),
    }
}
