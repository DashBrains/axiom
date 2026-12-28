use crate::Error;

/// Reads fields in order from a single message.
#[doc(hidden)]
pub struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    pub const fn new(bytes: &'a [u8]) -> Self {
        Self(bytes)
    }

    /// Takes exactly the given number of bytes from the front.
    ///
    /// # Errors
    ///
    /// Returns `Short` when the field does not fit.
    #[inline]
    pub fn take(&mut self, length: usize) -> Result<&'a [u8], Error> {
        let (field, rest) = self.0.split_at_checked(length).ok_or(Error::Short)?;
        self.0 = rest;
        Ok(field)
    }

    /// Takes exactly one fixed-size array from the front.
    ///
    /// # Errors
    ///
    /// Returns `Short` when the field does not fit.
    #[inline]
    pub fn array<const N: usize>(&mut self) -> Result<&'a [u8; N], Error> {
        let (field, rest) = self.0.split_first_chunk::<N>().ok_or(Error::Short)?;
        self.0 = rest;
        Ok(field)
    }

    #[must_use]
    pub const fn rest(&self) -> &'a [u8] {
        self.0
    }

    /// # Errors
    ///
    /// Returns `Trailing` when any bytes remain.
    pub fn finish(self) -> Result<(), Error> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(Error::Trailing)
        }
    }
}

/// Writes fields in order into caller-owned storage.
#[doc(hidden)]
pub struct Writer<'a> {
    rest: &'a mut [u8],
    written: usize,
}

impl<'a> Writer<'a> {
    pub const fn new(bytes: &'a mut [u8]) -> Self {
        Self {
            rest: bytes,
            written: 0,
        }
    }

    /// # Errors
    ///
    /// Returns `Short` when the output buffer lacks room.
    #[inline]
    pub fn bytes(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let (field, rest) = core::mem::take(&mut self.rest)
            .split_at_mut_checked(bytes.len())
            .ok_or(Error::Short)?;

        field.copy_from_slice(bytes);
        self.rest = rest;
        self.written = self.written.saturating_add(bytes.len());
        Ok(())
    }

    #[must_use]
    pub const fn written(&self) -> usize {
        self.written
    }
}

/// Encodings used by fields in derived records.
#[doc(hidden)]
pub trait Field: Sized {
    const MIN: usize;
    const MAX: usize = Self::MIN;

    /// # Errors
    ///
    /// Returns a wire error if the input cannot represent the field.
    fn read(reader: &mut Reader<'_>) -> Result<Self, Error>;

    /// # Errors
    ///
    /// Returns a wire error if the field exceeds its bound or does not fit.
    fn write(&self, writer: &mut Writer<'_>) -> Result<(), Error>;
}

macro_rules! integers {
    ($($integer:ty),+ $(,)?) => {$(
        impl Field for $integer {
            const MIN: usize = size_of::<Self>();

            #[inline]
            fn read(reader: &mut Reader<'_>) -> Result<Self, Error> {
                Ok(Self::from_le_bytes(*reader.array()?))
            }

            #[inline]
            fn write(&self, writer: &mut Writer<'_>) -> Result<(), Error> {
                writer.bytes(&self.to_le_bytes())
            }
        }
    )+};
}

integers!(u8, u16, u32, u64);

impl Field for bool {
    const MIN: usize = 1;

    fn read(reader: &mut Reader<'_>) -> Result<Self, Error> {
        match u8::read(reader)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Error::InvalidValue),
        }
    }

    fn write(&self, writer: &mut Writer<'_>) -> Result<(), Error> {
        u8::from(*self).write(writer)
    }
}

impl<const N: usize> Field for [u8; N] {
    const MIN: usize = N;

    fn read(reader: &mut Reader<'_>) -> Result<Self, Error> {
        Ok(*reader.array()?)
    }

    fn write(&self, writer: &mut Writer<'_>) -> Result<(), Error> {
        writer.bytes(self)
    }
}

impl<const N: usize> Field for [u32; N] {
    const MIN: usize = N.saturating_mul(size_of::<u32>());

    fn read(reader: &mut Reader<'_>) -> Result<Self, Error> {
        let (words, _) = reader.take(Self::MIN)?.as_chunks::<4>();
        let mut decoded = [0; N];
        for (slot, word) in decoded.iter_mut().zip(words) {
            *slot = u32::from_le_bytes(*word);
        }
        Ok(decoded)
    }

    fn write(&self, writer: &mut Writer<'_>) -> Result<(), Error> {
        for word in self {
            word.write(writer)?;
        }
        Ok(())
    }
}

/// A counted list supported by channel protocols with at most 255 entries.
/// Values occupy consecutive slots beginning at the first slot.
impl<T: Field + Copy, const N: usize> Field for [Option<T>; N] {
    const MIN: usize = 1;
    const MAX: usize = 1usize.saturating_add(N.saturating_mul(T::MAX));

    fn read(reader: &mut Reader<'_>) -> Result<Self, Error> {
        const { assert!(N <= 255, "a channel list allows at most 255 entries") };

        let count = usize::from(u8::read(reader)?);
        let mut values = [None; N];
        let prefix = values.get_mut(..count).ok_or(Error::TooLong)?;
        for value in prefix {
            *value = Some(T::read(reader)?);
        }

        Ok(values)
    }

    fn write(&self, writer: &mut Writer<'_>) -> Result<(), Error> {
        let count = self.iter().take_while(|value| value.is_some()).count();
        let (prefix, rest) = self.split_at_checked(count).ok_or(Error::TooLong)?;
        if rest.iter().any(Option::is_some) {
            return Err(Error::InvalidValue);
        }

        u8::try_from(count)
            .map_err(|_| Error::TooLong)?
            .write(writer)?;
        for value in prefix.iter().flatten() {
            value.write(writer)?;
        }

        Ok(())
    }
}

/// Validates the length of a raw tail before decoding or encoding it.
///
/// # Errors
///
/// Returns `InvalidValue` below the minimum or `TooLong` above the maximum.
#[doc(hidden)]
pub fn tail<const MIN: usize, const MAX: usize>(bytes: &[u8]) -> Result<&[u8], Error> {
    const { assert!(MIN <= MAX, "invalid raw tail limits") };

    if bytes.len() < MIN {
        return Err(Error::InvalidValue);
    }
    if bytes.len() > MAX {
        return Err(Error::TooLong);
    }

    Ok(bytes)
}

/// Validates the number of handles a definition accepts.
///
/// # Errors
///
/// Returns `WrongHandles` for a count different from the definition.
#[doc(hidden)]
pub fn handles(actual: usize, expected: usize) -> Result<(), Error> {
    if actual == expected {
        Ok(())
    } else {
        Err(Error::WrongHandles)
    }
}

/// Assert that a declarative message registry has no duplicate number.
#[doc(hidden)]
pub const fn assert_unique(codes: &[u8]) {
    let mut seen = [false; 256];
    let mut remaining = codes;
    while let Some((code, rest)) = remaining.split_first() {
        #[expect(
            clippy::indexing_slicing,
            reason = "a u8 always indexes this 256-element array"
        )]
        let slot = &mut seen[*code as usize];
        assert!(!*slot, "duplicate wire code");
        *slot = true;
        remaining = rest;
    }
}
