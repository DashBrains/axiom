//! Stream messages have no request id and carry no handles. Each sender
//! keeps data when the peer's queue is full or no memory is left for
//! messages. Closing the client's channel aborts the TCP connection, even
//! after SHUTDOWN. So does the end of the control channel that opened it.

use crate::{Error, MAX_HANDLES, MAX_MESSAGE, Status};

pub const MAX_DATA: usize = MAX_MESSAGE - 1;

wire::tagged! {
    /// A message on an OPEN connection's stream.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum Message<'a>;
    envelope MAX_MESSAGE, header 1, handles MAX_HANDLES;

    /// Both sides send data until their terminal message.
    DATA = 1, 0 => Data { ; bytes: 1, MAX_DATA };
    /// Only the client may announce it has sent all its data.
    SHUTDOWN = 2, 0 => Shutdown;
    /// Only the service may report why the stream ended.
    CLOSE = 3, 0 => Close { status: Status };
}

/// Whether the sender already sent its terminal message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputState {
    Open,
    Finished,
}

impl<'a> Message<'a> {
    /// # Errors
    ///
    /// Returns a wire error for an invalid message or a short output buffer.
    pub fn encode(self, out: &mut [u8]) -> Result<usize, Error> {
        let mut writer = wire::Writer::new(out);
        writer.bytes(&[self.tag()])?;
        self.write_body(&mut writer)?;

        Ok(writer.written())
    }

    /// # Errors
    ///
    /// Returns a wire error if the message is malformed.
    pub fn decode(bytes: &'a [u8], count: usize) -> Result<Self, Error> {
        let (&tag, body) = bytes.split_first().ok_or(Error::Short)?;
        Self::read_body(tag, body, count)
    }

    /// # Errors
    ///
    /// Returns a wire error for malformed input, a message from the wrong
    /// sender, or input after a terminal message.
    pub fn from_client(bytes: &'a [u8], count: usize, state: InputState) -> Result<Self, Error> {
        let message = Self::decode(bytes, count)?;
        if state == InputState::Finished || matches!(message, Self::Close { .. }) {
            return Err(Error::WrongDirection);
        }
        Ok(message)
    }

    /// # Errors
    ///
    /// Returns a wire error for malformed input, a message from the wrong
    /// sender, or input after a terminal message.
    pub fn from_service(bytes: &'a [u8], count: usize, state: InputState) -> Result<Self, Error> {
        let message = Self::decode(bytes, count)?;
        if state == InputState::Finished || matches!(message, Self::Shutdown) {
            return Err(Error::WrongDirection);
        }
        Ok(message)
    }
}

pub const fn close(status: Status) -> [u8; 2] {
    [CLOSE, status as u8]
}

pub const fn shutdown() -> [u8; 1] {
    [SHUTDOWN]
}
