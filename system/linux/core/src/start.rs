//! Initial stack for the Linux x86-64 process entry point.

use alloc::vec::Vec;
use core::ops::Range;

use abi::memory::Permissions;
use abi::user::PAGE_SIZE;
use elf_check::LinuxImage;

use crate::Errno;

const ALIGNMENT: usize = 16;
const RED_ZONE: u64 = 128;
const START_SPAN: u64 = 1 << 30;
const WORD_SIZE: usize = 8;
const AUX_PAIRS: usize = 15;

/// Limit on the complete initial stack payload, including pointers, strings,
/// auxv and padding. A smaller mapping can reduce the limit further.
pub const MAX_STACK_PAYLOAD: usize = 128 * 1024;

/// Data supplied by the launcher. Strings exclude their terminating NUL.
pub struct StackInput<'a> {
    pub argv: &'a [&'a [u8]],
    pub envp: &'a [&'a [u8]],
    pub execfn: &'a [u8],
    /// Exactly 16 bytes from the native entropy call.
    pub random: [u8; 16],
}

/// Data to initialize before entry and ranges to record in the memory ledger.
#[derive(Debug)]
pub struct StartPlan<'image, 'file> {
    image: &'image LinuxImage<'file>,
    stack: Range<u64>,
    rsp: u64,
    bytes: Vec<u8>,
}

impl<'image, 'file> StartPlan<'image, 'file> {
    /// The checked image, including load mappings, entry and their permissions.
    pub const fn image(&self) -> &'image LinuxImage<'file> {
        self.image
    }

    /// Initial stack pointer and destination address of the payload.
    pub const fn rsp(&self) -> u64 {
        self.rsp
    }

    /// Copy these bytes at rsp into zeroed stack backing.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The whole stack mapping, including the zeroed space below the payload.
    pub fn stack(&self) -> (Range<u64>, Permissions) {
        (self.stack.clone(), Permissions::READ_WRITE)
    }

    /// The inaccessible page directly below the stack.
    pub fn guard(&self) -> Range<u64> {
        self.stack.start - PAGE_SIZE..self.stack.start
    }
}

/// Plan process entry without creating mappings or making syscalls.
///
/// The stack and its guard must be inside the image's allowed window, avoid
/// its load pages, and fit with the image in one 1 GiB span. Entry uses the
/// image's address, the planned rsp, zero segment bases and rdx zero.
///
/// # Errors
///
/// E2BIG if the payload or its vectors exceed the profile or the stack.
/// EINVAL for an invalid placement or embedded NUL in a string.
/// ENOMEM if the payload buffer cannot be allocated.
pub fn plan_start<'image, 'file>(
    image: &'image LinuxImage<'file>,
    stack: Range<u64>,
    input: &StackInput<'_>,
) -> Result<StartPlan<'image, 'file>, Errno> {
    let guard = stack.start.checked_sub(PAGE_SIZE).ok_or(Errno::Einval)?;
    let window = image.window();
    if stack.is_empty()
        || !stack.start.is_multiple_of(PAGE_SIZE)
        || !stack.end.is_multiple_of(PAGE_SIZE)
        || guard < window.start
        || stack.end > window.end
    {
        return Err(Errno::Einval);
    }

    let mut low = guard;
    let mut high = stack.end;
    for segment in image.segments() {
        let (start, end) = segment.pages();
        if guard < end && start < stack.end {
            return Err(Errno::Einval);
        }
        low = low.min(start);
        high = high.max(end);
    }
    if high - low > START_SPAN {
        return Err(Errno::Einval);
    }

    // psABI section 3.4.1: argc, argv, envp and auxv start at a 16-byte
    // aligned rsp. The strings and random bytes can follow in any order.
    let strings = input.argv.iter().chain(input.envp).copied();
    let vector_size = input
        .argv
        .len()
        .checked_add(input.envp.len())
        .and_then(|count| count.checked_add(3 + 2 * AUX_PAIRS))
        .and_then(|words| words.checked_mul(WORD_SIZE))
        .filter(|&size| size <= MAX_STACK_PAYLOAD)
        .ok_or(Errno::E2big)?;
    let total = strings
        .clone()
        .chain(core::iter::once(input.execfn))
        .try_fold(vector_size + input.random.len(), |total, string| {
            let total = total
                .checked_add(string.len())
                .and_then(|size| size.checked_add(1))
                .filter(|&size| size <= MAX_STACK_PAYLOAD)
                .ok_or(Errno::E2big)?;
            if string.contains(&0) {
                return Err(Errno::Einval);
            }
            Ok(total)
        })?;
    let length = total.next_multiple_of(ALIGNMENT);
    let rsp = stack
        .end
        .checked_sub(length as u64)
        .filter(|&rsp| rsp >= stack.start + RED_ZONE)
        .ok_or(Errno::E2big)?;

    let mut bytes = Vec::new();
    bytes.try_reserve_exact(length).map_err(|_| Errno::Enomem)?;
    bytes.resize(length, 0);

    let strings_offset = vector_size + length - total;
    let (vector, padding_and_data) = bytes.split_at_mut(vector_size);
    let (words, _) = vector.as_chunks_mut::<WORD_SIZE>();
    let mut words = words.iter_mut();
    let mut word = |value: u64| -> Result<(), Errno> {
        *words.next().ok_or(Errno::E2big)? = value.to_le_bytes();
        Ok(())
    };

    let mut address = rsp + strings_offset as u64;
    let mut data = padding_and_data
        .get_mut(length - total..)
        .ok_or(Errno::E2big)?;
    word(input.argv.len() as u64)?;
    for group in [input.argv, input.envp] {
        for string in group {
            word(put_string(&mut data, &mut address, string)?)?;
        }
        word(0)?;
    }

    let execfn = put_string(&mut data, &mut address, input.execfn)?;
    let random = address;
    data.get_mut(..input.random.len())
        .ok_or(Errno::E2big)?
        .copy_from_slice(&input.random);

    let (phdr, phent, phnum) = image.program_headers();
    let auxv: [(u64, u64); AUX_PAIRS] = [
        (3, phdr),          // AT_PHDR
        (4, phent),         // AT_PHENT
        (5, phnum),         // AT_PHNUM
        (6, PAGE_SIZE),     // AT_PAGESZ
        (7, 0),             // AT_BASE
        (8, 0),             // AT_FLAGS
        (9, image.entry()), // AT_ENTRY
        (11, 0),            // AT_UID
        (12, 0),            // AT_EUID
        (13, 0),            // AT_GID
        (14, 0),            // AT_EGID
        (23, 0),            // AT_SECURE
        (25, random),       // AT_RANDOM
        (31, execfn),       // AT_EXECFN
        (0, 0),             // AT_NULL
    ];
    for (kind, value) in auxv {
        word(kind)?;
        word(value)?;
    }

    Ok(StartPlan {
        image,
        stack,
        rsp,
        bytes,
    })
}

fn put_string(data: &mut &mut [u8], address: &mut u64, string: &[u8]) -> Result<u64, Errno> {
    let (with_nul, rest) = core::mem::take(data)
        .split_at_mut_checked(string.len() + 1)
        .ok_or(Errno::E2big)?;
    let (_, destination) = with_nul.split_last_mut().ok_or(Errno::E2big)?;
    destination.copy_from_slice(string);
    *data = rest;

    let start = *address;
    *address += with_nul.len() as u64;
    Ok(start)
}

#[cfg(test)]
mod tests;
