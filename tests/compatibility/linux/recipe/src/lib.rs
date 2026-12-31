//! Parser and validator for fixture recipe version 1 (`linux-fixture-v1`).

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

#[cfg(test)]
mod tests;

pub const RECIPE_HEADER: &str = "linux-fixture-v1";
pub const MAX_RECIPE_BYTES: usize = 8_192;
pub const MAX_TREE_ENTRIES: usize = 32;
pub const MAX_ENV_ENTRIES: usize = 16;
pub const MAX_CASES: usize = 16;
pub const MAX_CASE_ARGS: usize = 8;
pub const MAX_PATH_LEN: usize = 128;
pub const MAX_ENV_KEY_LEN: usize = 32;
pub const MAX_ENV_VALUE_LEN: usize = 128;
pub const MAX_CASE_ID_LEN: usize = 32;
pub const MAX_CASE_ARG_LEN: usize = 128;
pub const MAX_FILE_BYTES: usize = 1_024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RecipeEntryKind {
    Dir,
    File,
    Exe,
    Null,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RecipeEntry {
    pub kind: RecipeEntryKind,
    pub path: String,
    pub mode: u16,
    pub contents: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RecipeEnv {
    pub key: String,
    pub value: String,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RecipeCase {
    pub id: String,
    pub args: Vec<String>,
}

/// Validated version-1 fixture recipe.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FixtureRecipe {
    pub cwd: String,
    pub umask: u16,
    pub env: Vec<RecipeEnv>,
    pub entries: Vec<RecipeEntry>,
    pub cases: Vec<RecipeCase>,
    pub executable: String,
    pub null_device: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RecipeError {
    TooLarge,
    InvalidEncoding,
    InvalidHeader,
    InvalidRecord,
    InvalidPath,
    InvalidMode,
    InvalidContents,
    DuplicateEntry,
    MissingParent,
    LimitExceeded,
    MissingRequired,
    OutOfMemory,
}

impl fmt::Display for RecipeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "recipe exceeds 8,192 bytes",
            Self::InvalidEncoding => "recipe must be ASCII with LF terminators",
            Self::InvalidHeader => "recipe header must be linux-fixture-v1",
            Self::InvalidRecord => "invalid recipe record",
            Self::InvalidPath => "invalid fixture path",
            Self::InvalidMode => "invalid octal mode or umask",
            Self::InvalidContents => "invalid hex file contents",
            Self::DuplicateEntry => "duplicate recipe entry or field",
            Self::MissingParent => "parent directory not declared before child",
            Self::LimitExceeded => "recipe exceeds entry, env, or case limits",
            Self::MissingRequired => "recipe missing cwd directory, umask, exe, null, or cases",
            Self::OutOfMemory => "out of memory while parsing recipe",
        })
    }
}

impl core::error::Error for RecipeError {}

impl FixtureRecipe {
    /// Parses and validates a version-1 fixture recipe from raw bytes.
    ///
    /// # Errors
    ///
    /// Returns [`RecipeError`] on any version-1 format or bound violation.
    pub fn parse(bytes: &[u8]) -> Result<Self, RecipeError> {
        if bytes.len() > MAX_RECIPE_BYTES {
            return Err(RecipeError::TooLarge);
        }
        let body = bytes
            .strip_suffix(b"\n")
            .ok_or(RecipeError::InvalidEncoding)?;
        let ascii_ok = bytes
            .iter()
            .all(|&b| matches!(b, b'\t' | b'\n' | 0x20..=0x7e));
        if !ascii_ok {
            return Err(RecipeError::InvalidEncoding);
        }
        let text = core::str::from_utf8(body).map_err(|_| RecipeError::InvalidEncoding)?;
        let mut lines = text.split('\n');
        if lines.next() != Some(RECIPE_HEADER) {
            return Err(RecipeError::InvalidHeader);
        }

        let (mut cwd, mut umask, mut executable, mut null_device) = (None, None, None, None);
        let (mut env, mut entries, mut dirs, mut cases) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        push(&mut dirs, copy_str("/")?)?;

        for line in lines {
            let mut fields = line.split('\t');
            match fields.next().ok_or(RecipeError::InvalidRecord)? {
                "cwd" => {
                    let path = one_field(fields)?;
                    if cwd.is_some() {
                        return Err(RecipeError::DuplicateEntry);
                    }
                    validate_path(path)?;
                    cwd = Some(copy_str(path)?);
                }
                "umask" => {
                    let raw = one_field(fields)?;
                    if umask.is_some() {
                        return Err(RecipeError::DuplicateEntry);
                    }
                    umask = Some(parse_octal_3(raw.as_bytes()).ok_or(RecipeError::InvalidMode)?);
                }
                "env" => parse_env(&mut env, one_field(fields)?)?,
                "case" => parse_case(&mut cases, fields)?,
                kind @ ("dir" | "file" | "exe" | "null") => {
                    let entry = parse_entry(kind, fields, (&dirs, &entries))?;
                    match entry.kind {
                        RecipeEntryKind::Dir => push(&mut dirs, copy_str(&entry.path)?)?,
                        RecipeEntryKind::Exe => {
                            if executable.replace(copy_str(&entry.path)?).is_some() {
                                return Err(RecipeError::DuplicateEntry);
                            }
                        }
                        RecipeEntryKind::Null => {
                            if null_device.replace(copy_str(&entry.path)?).is_some() {
                                return Err(RecipeError::DuplicateEntry);
                            }
                        }
                        RecipeEntryKind::File => {}
                    }
                    push(&mut entries, entry)?;
                }
                _ => return Err(RecipeError::InvalidRecord),
            }
        }

        let (Some(cwd), Some(umask), Some(executable), Some(null_device)) =
            (cwd, umask, executable, null_device)
        else {
            return Err(RecipeError::MissingRequired);
        };
        if cases.is_empty() || !dirs.iter().any(|d| d == &cwd) {
            return Err(RecipeError::MissingRequired);
        }
        Ok(Self {
            cwd,
            umask,
            env,
            entries,
            cases,
            executable,
            null_device,
        })
    }
}

fn parse_env(env: &mut Vec<RecipeEnv>, raw: &str) -> Result<(), RecipeError> {
    let (key, val) = raw.split_once('=').ok_or(RecipeError::InvalidRecord)?;
    let kb = key.as_bytes();
    let Some((&first, rest)) = kb.split_first() else {
        return Err(RecipeError::InvalidRecord);
    };
    let key_ok = kb.len() <= MAX_ENV_KEY_LEN
        && (first.is_ascii_uppercase() || first == b'_')
        && rest
            .iter()
            .all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    if !key_ok || val.len() > MAX_ENV_VALUE_LEN {
        return Err(RecipeError::InvalidRecord);
    }
    if env.iter().any(|e| e.key == key) {
        return Err(RecipeError::DuplicateEntry);
    }
    if env.len() >= MAX_ENV_ENTRIES {
        return Err(RecipeError::LimitExceeded);
    }
    push(
        env,
        RecipeEnv {
            key: copy_str(key)?,
            value: copy_str(val)?,
        },
    )
}

fn parse_case<'a>(
    cases: &mut Vec<RecipeCase>,
    mut fields: impl Iterator<Item = &'a str>,
) -> Result<(), RecipeError> {
    let id = fields.next().ok_or(RecipeError::InvalidRecord)?;
    let ib = id.as_bytes();
    let Some((&first, rest)) = ib.split_first() else {
        return Err(RecipeError::InvalidRecord);
    };
    let id_ok = ib.len() <= MAX_CASE_ID_LEN
        && first.is_ascii_lowercase()
        && rest
            .iter()
            .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !id_ok {
        return Err(RecipeError::InvalidRecord);
    }
    if cases.iter().any(|c| c.id == id) {
        return Err(RecipeError::DuplicateEntry);
    }
    if cases.len() >= MAX_CASES {
        return Err(RecipeError::LimitExceeded);
    }
    let mut args = Vec::new();
    for arg in fields {
        if args.len() >= MAX_CASE_ARGS || arg.len() > MAX_CASE_ARG_LEN {
            return Err(RecipeError::LimitExceeded);
        }
        push(&mut args, copy_str(arg)?)?;
    }
    push(
        cases,
        RecipeCase {
            id: copy_str(id)?,
            args,
        },
    )
}

fn parse_entry<'a>(
    kind_str: &str,
    mut fields: impl Iterator<Item = &'a str>,
    (dirs, entries): (&[String], &[RecipeEntry]),
) -> Result<RecipeEntry, RecipeError> {
    let kind = match kind_str {
        "dir" => RecipeEntryKind::Dir,
        "file" => RecipeEntryKind::File,
        "exe" => RecipeEntryKind::Exe,
        _ => RecipeEntryKind::Null,
    };
    let mode_raw = fields.next().ok_or(RecipeError::InvalidRecord)?;
    let path = fields.next().ok_or(RecipeError::InvalidRecord)?;
    let [b'0', a, b, c] = *mode_raw.as_bytes() else {
        return Err(RecipeError::InvalidMode);
    };
    let mode = parse_octal_3(&[a, b, c]).ok_or(RecipeError::InvalidMode)?;
    validate_path(path)?;
    let parent = parent_path(path).ok_or(RecipeError::DuplicateEntry)?;
    if dirs.iter().any(|d| d == path) || entries.iter().any(|e| e.path == path) {
        return Err(RecipeError::DuplicateEntry);
    }
    if !dirs.iter().any(|d| d == parent) {
        return Err(RecipeError::MissingParent);
    }
    if entries.len() >= MAX_TREE_ENTRIES {
        return Err(RecipeError::LimitExceeded);
    }
    let contents = if kind == RecipeEntryKind::File {
        decode_hex(one_field(fields)?.as_bytes())?
    } else if fields.next().is_some() {
        return Err(RecipeError::InvalidRecord);
    } else {
        Vec::new()
    };
    Ok(RecipeEntry {
        kind,
        path: copy_str(path)?,
        mode,
        contents,
    })
}

fn push<T>(vec: &mut Vec<T>, item: T) -> Result<(), RecipeError> {
    vec.try_reserve(1).map_err(|_| RecipeError::OutOfMemory)?;
    vec.push(item);
    Ok(())
}

fn one_field<'a>(mut fields: impl Iterator<Item = &'a str>) -> Result<&'a str, RecipeError> {
    let first = fields.next().ok_or(RecipeError::InvalidRecord)?;
    if fields.next().is_some() {
        return Err(RecipeError::InvalidRecord);
    }
    Ok(first)
}

fn copy_str(src: &str) -> Result<String, RecipeError> {
    let mut out = String::new();
    out.try_reserve(src.len())
        .map_err(|_| RecipeError::OutOfMemory)?;
    out.push_str(src);
    Ok(out)
}

fn validate_path(path: &str) -> Result<(), RecipeError> {
    let rest = path.strip_prefix('/').ok_or(RecipeError::InvalidPath)?;
    if path.len() > MAX_PATH_LEN || rest.ends_with('/') {
        return Err(RecipeError::InvalidPath);
    }
    if rest.is_empty() {
        return Ok(());
    }
    for part in rest.split('/') {
        let valid = !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .as_bytes()
                .iter()
                .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
        if !valid {
            return Err(RecipeError::InvalidPath);
        }
    }
    Ok(())
}

fn parent_path(path: &str) -> Option<&str> {
    let (prefix, _) = path.rsplit_once('/')?;
    if path == "/" {
        None
    } else if prefix.is_empty() {
        Some("/")
    } else {
        Some(prefix)
    }
}

fn parse_octal_3(bytes: &[u8]) -> Option<u16> {
    let [a, b, c] = *bytes else { return None };
    let oct = |d: u8| (b'0'..=b'7').contains(&d).then(|| u16::from(d - b'0'));
    Some((oct(a)? << 6) | (oct(b)? << 3) | oct(c)?)
}

fn decode_hex(hex: &[u8]) -> Result<Vec<u8>, RecipeError> {
    if !hex.len().is_multiple_of(2) || hex.len() > MAX_FILE_BYTES * 2 {
        return Err(RecipeError::InvalidContents);
    }
    let mut out = Vec::new();
    out.try_reserve_exact(hex.len() / 2)
        .map_err(|_| RecipeError::OutOfMemory)?;
    let (pairs, rem) = hex.as_chunks::<2>();
    if !rem.is_empty() {
        return Err(RecipeError::InvalidContents);
    }
    let nib = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    };
    for &[hi, lo] in pairs {
        out.push(
            (nib(hi).ok_or(RecipeError::InvalidContents)? << 4)
                | nib(lo).ok_or(RecipeError::InvalidContents)?,
        );
    }
    Ok(out)
}
