use crate::sys::{
    otError, otError_OT_ERROR_INVALID_ARGS, otError_OT_ERROR_NO_BUFS, otMessage, otMessageAppend,
    otMessageFree,
};
use crate::{ot, OtError};

/// An OpenThread message that we own: freed on drop, unless OpenThread took it over by
/// sending it.
pub(crate) struct Message(*mut otMessage);

impl Message {
    /// Take over `msg`, as one of the `ot*NewMessage` functions returned it.
    ///
    /// Fails with `OT_ERROR_NO_BUFS` if `msg` is null, as these functions return it when
    /// there is no free message buffer.
    pub(crate) fn new(msg: *mut otMessage) -> Result<Self, OtError> {
        if msg.is_null() {
            Err(OtError::new(otError_OT_ERROR_NO_BUFS))
        } else {
            Ok(Self(msg))
        }
    }

    /// The raw message.
    pub(crate) fn as_ptr(&self) -> *mut otMessage {
        self.0
    }

    /// Append `data` to the message.
    pub(crate) fn append(&self, data: &[u8]) -> Result<(), OtError> {
        let len =
            u16::try_from(data.len()).map_err(|_| OtError::new(otError_OT_ERROR_INVALID_ARGS))?;

        ot!(unsafe { otMessageAppend(self.as_ptr(), data.as_ptr() as *const _, len) })
    }

    /// Send the message with `send`, which takes it over if it succeeds.
    pub(crate) fn send(self, send: impl FnOnce(*mut otMessage) -> otError) -> Result<(), OtError> {
        ot!(send(self.0))?;

        core::mem::forget(self);

        Ok(())
    }
}

impl Drop for Message {
    fn drop(&mut self) {
        unsafe { otMessageFree(self.0) };
    }
}
