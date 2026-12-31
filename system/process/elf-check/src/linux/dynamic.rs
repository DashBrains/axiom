//! Validate relocation metadata using the ELF gABI, chapter 8.

use super::{LinuxError, LoadPlan, SegmentHeader};
use crate::{Permissions, read_u64};

const DT_NULL: u64 = 0;
const DT_FLAGS: u64 = 30;
const DT_FLAGS_1: u64 = 0x6fff_fffb;
const DF_BIND_NOW: u64 = 8;
const DF_1_NOW: u64 = 1;
const DF_1_PIE: u64 = 0x0800_0000;
const R_X86_64_RELATIVE: u64 = 8;
const WORD: u64 = 8;

#[derive(Default)]
struct Table {
    address: Option<u64>,
    size: Option<u64>,
    width: Option<u64>,
    count: Option<u64>,
}

struct Image<'a> {
    bytes: &'a [u8],
    plan: &'a LoadPlan,
    bias: u64,
}

impl Table {
    fn entries<'a, const WIDTH: usize>(
        &self,
        image: &Image<'a>,
    ) -> Result<&'a [[u8; WIDTH]], LinuxError> {
        let (address, size, width) = match (self.address, self.size, self.width) {
            (None, None, None) if self.count.is_none() => return Ok(&[]),
            (Some(address), Some(size), Some(width)) => (address, size, width),
            _ => return Err(LinuxError::BadRelocation),
        };
        if width != WIDTH as u64
            || !size.is_multiple_of(width)
            || self.count.is_some_and(|count| count > size / width)
        {
            return Err(LinuxError::BadRelocation);
        }
        // Linkers may put a zero address in a complete, empty descriptor.
        if size == 0 {
            return Ok(&[]);
        }
        let address = biased(address, image.bias)?;
        if !address.is_multiple_of(WORD) {
            return Err(LinuxError::BadRelocation);
        }

        let bytes = image
            .plan
            .segments()
            .find_map(|segment| segment.file_at_address(image.bytes, (address, size)))
            .ok_or(LinuxError::BadRelocation)?;
        Ok(bytes.as_chunks::<WIDTH>().0)
    }
}

pub(super) fn check(
    (plan, bytes): (&LoadPlan, &[u8]),
    header: &SegmentHeader,
    bias: u64,
) -> Result<(), LinuxError> {
    if header.filesz == 0 || header.filesz > header.memsz || !header.vaddr.is_multiple_of(WORD) {
        return Err(LinuxError::BadDynamicTable);
    }
    let dynamic = plan
        .segments()
        .find_map(|segment| {
            let offset = header.vaddr.checked_sub(segment.vaddr)?;
            if offset.checked_add(header.memsz)? > segment.memsz
                || segment.address_for_file(header.file_offset, header.filesz) != Some(header.vaddr)
            {
                return None;
            }
            segment.file_at_address(bytes, (header.vaddr, header.filesz))
        })
        .ok_or(LinuxError::BadDynamicTable)?;
    let (entries, rest) = dynamic.as_chunks::<16>();
    if !rest.is_empty() {
        return Err(LinuxError::BadDynamicTable);
    }

    let image = Image { bytes, plan, bias };
    let mut rela = Table::default();
    let mut rel = Table::default();
    let mut relr = Table::default();
    for entry in entries {
        let tag = read_u64(entry, 0).ok_or(LinuxError::BadDynamicTable)?;
        let value = read_u64(entry, 8).ok_or(LinuxError::BadDynamicTable)?;
        let field = match tag {
            DT_NULL => {
                check_relative(plan, rela.entries::<24>(&image)?, bias)?;
                check_relative(plan, rel.entries::<16>(&image)?, bias)?;
                return check_relr(plan, relr.entries::<8>(&image)?, bias);
            }
            7 => &mut rela.address, // DT_RELA
            8 => &mut rela.size,
            9 => &mut rela.width,
            0x6fff_fff9 => &mut rela.count,
            17 => &mut rel.address, // DT_REL
            18 => &mut rel.size,
            19 => &mut rel.width,
            0x6fff_fffa => &mut rel.count,
            36 => &mut relr.address, // DT_RELR
            35 => &mut relr.size,
            37 => &mut relr.width,
            DT_FLAGS if value & !DF_BIND_NOW == 0 => continue,
            DT_FLAGS_1 if value & !(DF_1_NOW | DF_1_PIE) == 0 => continue,
            // GOT, hash tables, symbol and string tables, initialization and
            // finalization routines, debug, and bind-now metadata. This
            // loader neither reads these tables nor resolves symbols.
            3..=6 | 10..=13 | 21 | 24..=28 | 32 | 33 | 0x6fff_fef5 => continue,
            _ => return Err(LinuxError::UnsupportedDynamicTag(tag)),
        };
        if field.replace(value).is_some() {
            return Err(LinuxError::BadDynamicTable);
        }
    }

    Err(LinuxError::BadDynamicTable)
}

fn check_relative<const WIDTH: usize>(
    plan: &LoadPlan,
    entries: &[[u8; WIDTH]],
    bias: u64,
) -> Result<(), LinuxError> {
    for entry in entries {
        let info = read_u64(entry, 8).ok_or(LinuxError::BadRelocation)?;
        if info != R_X86_64_RELATIVE {
            return Err(LinuxError::UnsupportedRelocation(info));
        }
        let address = read_u64(entry, 0).ok_or(LinuxError::BadRelocation)?;
        check_target(plan, biased(address, bias)?)?;
    }

    Ok(())
}

fn check_relr(plan: &LoadPlan, entries: &[[u8; 8]], bias: u64) -> Result<(), LinuxError> {
    let mut next = None;
    for &entry in entries {
        let word = u64::from_le_bytes(entry);
        if word & 1 == 0 {
            let address = biased(word, bias)?;
            if !address.is_multiple_of(WORD) {
                return Err(LinuxError::BadRelocation);
            }
            check_target(plan, address)?;
            next = Some(biased(address, WORD)?);
            continue;
        }

        // A bitmap covers 63 words after the last address or bitmap.
        let base = next.ok_or(LinuxError::BadRelocation)?;
        let mut bitmap = word >> 1;
        while bitmap != 0 {
            let offset = u64::from(bitmap.trailing_zeros()) * WORD;
            check_target(plan, biased(base, offset)?)?;
            bitmap &= bitmap - 1;
        }
        next = Some(biased(base, 63 * WORD)?);
    }

    Ok(())
}

fn biased(address: u64, bias: u64) -> Result<u64, LinuxError> {
    address.checked_add(bias).ok_or(LinuxError::BadRelocation)
}

fn check_target(plan: &LoadPlan, address: u64) -> Result<(), LinuxError> {
    let end = biased(address, WORD)?;
    if !plan.segments().any(|segment| {
        segment.permissions == Permissions::ReadWrite
            && address >= segment.vaddr
            && end - segment.vaddr <= segment.memsz
    }) {
        return Err(LinuxError::BadRelocation);
    }

    Ok(())
}
