//! The creator loads its child from an anonymous object containing an ELF
//! from the boot archive. A child can run this same image or the start reporter.

#![no_std]
#![no_main]
#![expect(
    unsafe_code,
    reason = "the fixture reads its private mapping of the archive bytes"
)]

use process_builder::{Builder, Error, Grant, Image, Options};
use user_runtime::abi::memory::{MapRequest, Permissions};
use user_runtime::abi::process::{ExitStatus, Name};
use user_runtime::abi::start::{Role, USER_ROLE_BASE};
use user_runtime::abi::{AxiomError, Handle, Rights};
use user_runtime::abi::{conditions::Conditions, fs};
use user_runtime::memory::{AddressSpace, Afterward, info};
use user_runtime::{
    MessageTransfer, OwnedHandle, Start, channel_receive, channel_send, open, wait,
};

user_runtime::main!(run);

const READ: Rights = Rights::READ;
const WRITE: Rights = Rights::WRITE;
const RW: Rights = READ.union(WRITE);
// These arguments fill a 64 KiB record with ten handle entries.
const BIG_ARGS: &[&[u8]] = &[b"child", &[b'z'; 65_313]];

fn run(start: &Start) -> u64 {
    let result = match start.arg_bytes() {
        b"child" => child(start),
        b"report" => report(start),
        mode => creator(start, mode),
    };
    if matches!(start.arg_bytes(), b"drop" | b"bad-batch") {
        user_runtime::yield_now();
    }
    match result {
        Ok(code) => code,
        Err(error) => 200 + u64::from(error.code()),
    }
}

fn owner(start: &Start, place: usize) -> Result<OwnedHandle, AxiomError> {
    start
        .handle(place)
        .map(OwnedHandle::adopt)
        .ok_or(AxiomError::InvalidHandle)
}

fn receive_byte(channel: &OwnedHandle) -> Result<(), AxiomError> {
    let mut byte = [0];
    user_runtime::object_wait(
        channel.as_handle()?,
        Conditions::READABLE,
        user_runtime::Deadline::NEVER,
    )?;
    let message = channel_receive(channel, &mut byte, &mut [])?;
    if (message.bytes, message.handles, byte) != (1, 0, *b"?") {
        return Err(AxiomError::InvalidArgument);
    }
    Ok(())
}

fn child(start: &Start) -> Result<u64, AxiomError> {
    let channel = owner(start, 0)?;
    let read = owner(start, 1)?;
    let write = owner(start, 2)?;
    let mut report = [0u8; 24];
    for (fields, handle) in report
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip([&channel, &read, &write])
    {
        let info = handle.info()?;
        let (kind, rights) = fields.split_at_mut(4);
        kind.copy_from_slice(&info.raw_kind.to_le_bytes());
        rights.copy_from_slice(&info.raw_rights.to_le_bytes());
    }

    // A third program can use this channel after the creator's handles close.
    receive_byte(&channel)?;
    channel_send(&channel, &report, &mut [])?;
    Ok(42)
}

fn report(start: &Start) -> Result<u64, AxiomError> {
    let root = owner(start, 1)?;
    let file = OwnedHandle::adopt(open(
        root.as_handle()?,
        "delegate-report",
        u64::from((WRITE | Rights::DUPLICATE | Rights::TRANSFER).bits()) | fs::TRUNCATE,
    )?);
    let child = from_archive(start, Options::default())?
        .start(
            &mut [grant(MessageTransfer::Copy(&file, WRITE), 0)],
            &[b"x\0y"],
        )
        .map_err(builder_error)?;
    wait_code(&child)
}

fn creator(start: &Start, mode: &[u8]) -> Result<u64, AxiomError> {
    let options = Options {
        name: Name::new("delegate-child")?,
        outlive_handles: matches!(mode, b"outlive" | b"drop"),
    };
    let builder = from_archive(start, options)?;
    if mode == b"drop" {
        drop(builder);
        return Ok(43);
    }

    let mut channel = owner(start, 1)?;
    let memory = owner(start, 2)?;
    let process = if matches!(mode, b"batch" | b"bad-batch") {
        let share = READ | WRITE | Rights::DUPLICATE | Rights::TRANSFER;
        let write = memory.duplicate(share)?;
        let copies = [
            memory.duplicate(share)?,
            memory.duplicate(share)?,
            memory.duplicate(share)?,
            memory.duplicate(share)?,
            memory.duplicate(share)?,
            memory.duplicate(share)?,
            memory.duplicate(share)?,
        ];
        let [a, b, c, d, e, f, g] = &copies;
        let stale = OwnedHandle::adopt(Handle::from_raw(0));
        let extra = if mode == b"bad-batch" { &stale } else { f };
        let extra_grant = |source| Grant {
            transfer: MessageTransfer::Copy(source, READ),
            role: Role::from_raw(USER_ROLE_BASE),
            argument: 7,
        };
        let result = builder.start(
            &mut [
                grant(MessageTransfer::Move(&mut channel, RW), 0),
                grant(MessageTransfer::Copy(&memory, READ), 1),
                grant(MessageTransfer::Copy(&write, WRITE), 2),
                extra_grant(a),
                extra_grant(b),
                extra_grant(c),
                extra_grant(d),
                extra_grant(e),
                extra_grant(extra),
                extra_grant(g),
            ],
            BIG_ARGS,
        );
        if mode == b"bad-batch" {
            if !matches!(result, Err(Error::Kernel(AxiomError::InvalidHandle)))
                || channel.as_handle().is_ok()
            {
                return Err(AxiomError::InvalidArgument);
            }
            return Ok(44);
        }
        result
    } else {
        builder.start(
            &mut [
                grant(MessageTransfer::Move(&mut channel, RW), 0),
                grant(MessageTransfer::Copy(&memory, READ), 1),
                grant(MessageTransfer::Copy(&memory, WRITE), 2),
            ],
            &[b"child"],
        )
    }
    .map_err(builder_error)?;

    wait_code(&process)
}

fn grant(transfer: MessageTransfer<'_>, place: u32) -> Grant<'_> {
    Grant {
        transfer,
        role: Role::GRANT,
        argument: place,
    }
}

fn from_archive(start: &Start, options: Options) -> Result<Builder, AxiomError> {
    let image = owner(start, 0)?;
    let space = AddressSpace::own()?;
    let handle = image.as_handle()?;
    let size = info(handle)?.committed;
    let address = space.map(&MapRequest {
        object: u64::from(handle.to_raw()),
        length: size,
        permissions: Permissions::READ.bits(),
        maximum: Permissions::READ.bits(),
        ..MapRequest::default()
    })?;
    let length = usize::try_from(size).map_err(|_| AxiomError::InvalidArgument)?;
    // SAFETY: The object contains the kernel's archive copy. The creator
    // has a read-only mapping and no program holds a writable mapping.
    let bytes = unsafe { core::slice::from_raw_parts(address as *const u8, length) };
    let builder = prepare(bytes, options);
    // SAFETY: prepare does not retain any reference to the source image.
    unsafe { space.unmap(address, size, Afterward::Free) }?;
    builder
}

fn prepare(bytes: &[u8], options: Options) -> Result<Builder, AxiomError> {
    let (length, bytes) = bytes
        .split_first_chunk()
        .ok_or(AxiomError::InvalidArgument)?;
    let length =
        usize::try_from(u64::from_le_bytes(*length)).map_err(|_| AxiomError::InvalidArgument)?;
    let bytes = bytes.get(..length).ok_or(AxiomError::InvalidArgument)?;
    Image::new(bytes)
        .and_then(|image| image.prepare(options))
        .map_err(builder_error)
}

fn wait_code(process: &OwnedHandle) -> Result<u64, AxiomError> {
    match wait(process.as_handle()?)? {
        ExitStatus::Exited(code) => Ok(code),
        ExitStatus::Faulted(_) => Err(AxiomError::NotFound),
    }
}

fn builder_error(error: Error) -> AxiomError {
    match error {
        Error::Image(_) | Error::LegacyImage | Error::Record(_) => AxiomError::InvalidImage,
        Error::Kernel(error) => error,
    }
}
