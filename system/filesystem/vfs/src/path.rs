//! Path validation and lexical normalization.
//!
//! A path names a node beneath a base directory, which acts as its root:
//! - leading, repeated, and trailing `/` are ignored, as are `.` components;
//! - `..` removes the previous component, and fails if there is none (it
//!   would escape the base).
//!
//! Normalization is purely lexical, which is exact because there are no
//! symbolic links. The whole path must be valid UTF-8, at most
//! [`MAX_PATH`] bytes, and free of NUL and control characters. Each name is
//! at most [`MAX_NAME`] bytes, and the result has at most [`MAX_DEPTH`]
//! components.

use abi::AxiomError;
pub use abi::fs::{MAX_DEPTH, MAX_NAME, MAX_PATH};

/// A validated, normalized path: its components in order, with no `.`,
/// `..`, or empty names. Borrows from the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NormalPath<'a> {
    parts: [&'a str; MAX_DEPTH],
    len: usize,
}

impl<'a> NormalPath<'a> {
    /// The components; empty for the base directory itself.
    pub fn components(&self) -> &[&'a str] {
        self.parts.get(..self.len).unwrap_or(&[])
    }

    /// The parent's components and the last name, or `None` for the base
    /// directory itself.
    pub fn split_last(&self) -> Option<(&[&'a str], &'a str)> {
        let (last, parent) = self.components().split_last()?;
        Some((parent, last))
    }
}

/// Validates and normalizes `bytes` as a path.
///
/// # Errors
///
/// `InvalidPath` if the path is too long, not UTF-8, contains a control
/// character, has a name or depth over the limits, or `..` would leave the
/// base.
pub fn normalize(bytes: &[u8]) -> Result<NormalPath<'_>, AxiomError> {
    if bytes.len() > MAX_PATH {
        return Err(AxiomError::InvalidPath);
    }
    let text = core::str::from_utf8(bytes).map_err(|_| AxiomError::InvalidPath)?;
    if text.chars().any(char::is_control) {
        // Includes NUL, and every other C0 or C1 control character.
        return Err(AxiomError::InvalidPath);
    }
    let mut path = NormalPath {
        parts: [""; MAX_DEPTH],
        len: 0,
    };
    for part in text.split('/') {
        match part {
            "" | "." => {}
            ".." => path.len = path.len.checked_sub(1).ok_or(AxiomError::InvalidPath)?,
            name => {
                if name.len() > MAX_NAME {
                    return Err(AxiomError::InvalidPath);
                }
                let slot = path
                    .parts
                    .get_mut(path.len)
                    .ok_or(AxiomError::InvalidPath)?;
                *slot = name;
                path.len += 1;
            }
        }
    }
    Ok(path)
}

/// Whether `name` is usable as one directory entry: 1 to [`MAX_NAME`]
/// bytes, no `/`, not `.` or `..`, and no control characters.
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(path: &str) -> Result<Vec<&str>, AxiomError> {
        normalize(path.as_bytes()).map(|path| path.components().to_vec())
    }

    #[test]
    fn slashes_and_dots_are_normalized_away() {
        assert_eq!(parts("a/b/c"), Ok(vec!["a", "b", "c"]));
        assert_eq!(parts("/a//b/./c/"), Ok(vec!["a", "b", "c"]));
        assert_eq!(parts("a/b/../c"), Ok(vec!["a", "c"]));
        assert_eq!(parts("a/.."), Ok(vec![]));
        assert_eq!(parts(""), Ok(vec![]));
        assert_eq!(parts("/"), Ok(vec![]));
        assert_eq!(parts("."), Ok(vec![]));
        assert_eq!(parts("...").map(|p| p.len()), Ok(1));
        assert_eq!(parts("héllo/wörld"), Ok(vec!["héllo", "wörld"]));
    }

    #[test]
    fn dot_dot_cannot_escape_the_base() {
        assert_eq!(parts(".."), Err(AxiomError::InvalidPath));
        assert_eq!(parts("/.."), Err(AxiomError::InvalidPath));
        assert_eq!(parts("a/../.."), Err(AxiomError::InvalidPath));
        assert_eq!(parts("a/b/../../../c"), Err(AxiomError::InvalidPath));
    }

    #[test]
    fn nul_control_and_invalid_utf8_are_rejected() {
        assert_eq!(normalize(b"a\0b").err(), Some(AxiomError::InvalidPath));
        assert_eq!(normalize(b"a\nb").err(), Some(AxiomError::InvalidPath));
        assert_eq!(normalize(b"a\x7fb").err(), Some(AxiomError::InvalidPath));
        assert_eq!(
            normalize("a\u{85}b".as_bytes()).err(),
            Some(AxiomError::InvalidPath)
        );
        assert_eq!(normalize(b"a\xffb").err(), Some(AxiomError::InvalidPath));
        assert_eq!(normalize(b"\xc3").err(), Some(AxiomError::InvalidPath));
    }

    #[test]
    fn length_name_and_depth_limits() {
        // Exactly MAX_PATH bytes (four 63-byte names, each with a slash) is
        // fine; one byte more is not.
        let longest = format!("{}/", "a".repeat(63)).repeat(4);
        assert_eq!(longest.len(), MAX_PATH);
        assert_eq!(parts(&longest).map(|p| p.len()), Ok(4));
        assert_eq!(parts(&format!("{longest}b")), Err(AxiomError::InvalidPath));
        let name = "n".repeat(MAX_NAME);
        assert_eq!(parts(&name).map(|p| p.len()), Ok(1));
        assert_eq!(
            parts(&"n".repeat(MAX_NAME + 1)),
            Err(AxiomError::InvalidPath)
        );
        assert_eq!(
            parts(&"d/".repeat(MAX_DEPTH)).map(|p| p.len()),
            Ok(MAX_DEPTH)
        );
        assert_eq!(
            parts(&"d/".repeat(MAX_DEPTH + 1)),
            Err(AxiomError::InvalidPath)
        );
        // Depth is measured after normalization; `..` gives room back.
        let wandering = "d/".repeat(MAX_DEPTH) + "../e";
        assert_eq!(parts(&wandering).map(|p| p.len()), Ok(MAX_DEPTH));
        assert_eq!(
            parts(&"x".repeat(MAX_PATH + 1)),
            Err(AxiomError::InvalidPath)
        );
    }

    #[test]
    fn split_last_names_the_parent() {
        let path = normalize(b"a/b/c").unwrap();
        assert_eq!(path.split_last(), Some((&["a", "b"][..], "c")));
        let base = normalize(b"/").unwrap();
        assert_eq!(base.split_last(), None);
    }

    #[test]
    fn valid_names() {
        assert!(is_valid_name("notes.txt"));
        assert!(!is_valid_name(""));
        assert!(!is_valid_name("."));
        assert!(!is_valid_name(".."));
        assert!(!is_valid_name("a/b"));
        assert!(!is_valid_name("a\tb"));
        assert!(!is_valid_name(&"n".repeat(MAX_NAME + 1)));
    }
}
