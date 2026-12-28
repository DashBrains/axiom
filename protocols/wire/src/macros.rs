/// Defines a record and derives its field codec in declaration order.
#[macro_export]
macro_rules! record {
    (
        $(#[$record_attr:meta])* $vis:vis struct $name:ident {
            $($(#[$field_attr:meta])* $field_vis:vis $field:ident : $ty:ty),* $(,)?
        }
        $(validate $check:ident)?
    ) => {
        $(#[$record_attr])*
        $vis struct $name {
            $($(#[$field_attr])* $field_vis $field : $ty,)*
        }

        impl $crate::Field for $name {
            const MIN: usize = 0usize$(.saturating_add(<$ty as $crate::Field>::MIN))*;
            const MAX: usize = 0usize$(.saturating_add(<$ty as $crate::Field>::MAX))*;

            #[inline]
            fn read(reader: &mut $crate::Reader<'_>) -> Result<Self, $crate::Error> {
                if reader.rest().len() < Self::MIN {
                    return Err($crate::Error::Short);
                }
                let value = Self {
                    $($field: <$ty as $crate::Field>::read(reader)?,)*
                };
                $(if !value.$check() {
                    return Err($crate::Error::InvalidValue);
                })?
                Ok(value)
            }

            #[inline]
            fn write(&self, writer: &mut $crate::Writer<'_>) -> Result<(), $crate::Error> {
                $(if !self.$check() {
                    return Err($crate::Error::InvalidValue);
                })?
                $(<$ty as $crate::Field>::write(&self.$field, writer)?;)*
                Ok(())
            }
        }
    };
}

/// Defines a closed one-byte code and its assigned-number inventory.
#[macro_export]
macro_rules! codes {
    (
        $(#[$enum_attr:meta])* $vis:vis enum $name:ident {
            $($(#[$variant_attr:meta])* $variant:ident = $code:expr),+ $(,)?
        }
    ) => {
        $(#[$enum_attr])*
        #[repr(u8)]
        $vis enum $name {
            $($(#[$variant_attr])* $variant = $code,)+
        }

        impl $name {
            pub const CODES: &'static [u8] = &[$($code),+];

            pub const fn from_code(code: u8) -> Option<Self> {
                match code {
                    $($code => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }

        impl $crate::Field for $name {
            const MIN: usize = 1;

            #[inline]
            fn read(reader: &mut $crate::Reader<'_>) -> Result<Self, $crate::Error> {
                let code = <u8 as $crate::Field>::read(reader)?;
                Self::from_code(code).ok_or($crate::Error::InvalidValue)
            }

            #[inline]
            fn write(&self, writer: &mut $crate::Writer<'_>) -> Result<(), $crate::Error> {
                <u8 as $crate::Field>::write(&(*self as u8), writer)
            }
        }
    };
}

/// Defines tagged messages, their handle counts, and their payload codecs.
///
/// The optional raw tail follows all fixed fields. The envelope includes
/// the tag and any other header bytes written by the caller.
#[macro_export]
macro_rules! tagged {
    (
        $(#[$enum_attr:meta])* $vis:vis enum $name:ident<$lifetime:lifetime>;
        envelope $limit:expr, header $header:expr, handles $max_handles:expr;
        $(
            $(#[$variant_attr:meta])*
            $tag:ident = $code:literal, $handles:literal => $variant:ident
            $({
                $(
                    $(#[$field_attr:meta])* $field:ident : $ty:ty
                    $(=> $valid:expr)?
                ),* $(,)?
                $(; $(#[$tail_attr:meta])* $tail:ident : $min:expr, $max:expr)?
            })?;
        )+
    ) => {
        $($(#[$variant_attr])* $vis const $tag: u8 = $code;)+

        $(#[$enum_attr])*
        $vis enum $name<$lifetime> {
            $(
                $(#[$variant_attr])*
                $variant $({
                    $($(#[$field_attr])* $field: $ty,)*
                    $($(#[$tail_attr])* $tail: &$lifetime [u8],)?
                })?,
            )+
        }

        impl<$lifetime> $name<$lifetime> {
            pub const TAGS: &'static [u8] = &[$($tag),+];

            pub const fn tag(&self) -> u8 {
                match self {
                    $(Self::$variant $({ $($field: _,)* $($tail: _,)? })? => $tag,)+
                }
            }

            pub const fn handle_count(&self) -> usize {
                match self {
                    $(Self::$variant $({ $($field: _,)* $($tail: _,)? })? => $handles,)+
                }
            }

            /// Encodes the payload for this tag.
            ///
            /// # Errors
            ///
            /// Returns a wire error for an invalid value or a full buffer.
            pub fn write_body(&self, _writer: &mut $crate::Writer<'_>) -> Result<(), $crate::Error> {
                match self {
                    $(
                        Self::$variant $({ $($field,)* $($tail,)? })? => {
                            $($(
                                $(if !($valid)(*$field) {
                                    return Err($crate::Error::InvalidValue);
                                })?
                                <$ty as $crate::Field>::write($field, _writer)?;
                            )*
                            $(
                                let bytes = $crate::tail::<{ $min }, { $max }>($tail)?;
                                _writer.bytes(bytes)?;
                            )?)?
                            Ok(())
                        }
                    )+
                }
            }

            /// Decodes the complete payload associated with the tag.
            ///
            /// # Errors
            ///
            /// Returns a wire error for an unknown tag, invalid handle count
            /// or a payload that does not match the definition.
            pub fn read_body(
                tag: u8,
                body: &$lifetime [u8],
                handles: usize,
            ) -> Result<Self, $crate::Error> {
                if body.len().saturating_add($header) > $limit {
                    return Err($crate::Error::TooLong);
                }
                let mut reader = $crate::Reader::new(body);
                match tag {
                    $(
                        $tag => {
                            $crate::handles(handles, $handles)?;
                            let value = Self::$variant $({
                                $(
                                    $field: {
                                        let field = <$ty as $crate::Field>::read(&mut reader)?;
                                        $(if !($valid)(field) {
                                            return Err($crate::Error::InvalidValue);
                                        })?
                                        field
                                    },
                                )*
                                $(
                                    $tail: {
                                        let remainder = reader.take(reader.rest().len())?;
                                        $crate::tail::<{ $min }, { $max }>(remainder)?
                                    },
                                )?
                            })?;
                            reader.finish()?;

                            Ok(value)
                        }
                    )+
                    _ => Err($crate::Error::UnknownTag),
                }
            }
        }

        const _: () = {
            $(
                assert!(
                    (0usize.saturating_add($header))$( $(.saturating_add(<$ty as $crate::Field>::MAX))*
                        $(.saturating_add($max))?)? <= $limit,
                    concat!(stringify!($variant), " exceeds the transport's byte limit"),
                );
                assert!($handles <= $max_handles, "too many handles for the transport");
            )+
            $crate::assert_unique($name::TAGS);
        };
    };
}
