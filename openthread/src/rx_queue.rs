use core::net::{Ipv6Addr, SocketAddrV6};
use core::ops::Range;

use crate::sys::{otIp6Address, otMessage, otMessageGetLength, otMessageRead, OT_IP6_ADDRESS_SIZE};

// Each queued message is a header, then the payload. The header is the length of the
// payload, the slot of the message, then the metadata the owner of the queue keeps with
// each message. The offsets below are of the fields of the header.

const PAYLOAD_LEN_OFFSET: usize = 0;
const SLOT_OFFSET: usize = PAYLOAD_LEN_OFFSET + size_of::<u16>();
const META_OFFSET: usize = SLOT_OFFSET + size_of::<u16>();

/// A socket address in the metadata: the IPv6 address, then the port.
pub(crate) const SOCK_ADDR_LEN: usize = OT_IP6_ADDRESS_SIZE as usize + size_of::<u16>();

/// The received messages of all slots (UDP sockets, CoAP resources, ...) that wait to be
/// read, back to back in one buffer, oldest first. A removed message leaves no gap: the
/// messages after it move down.
pub(crate) struct RxQueue<'a> {
    /// The buffer.
    buf: &'a mut [u8],
    /// How much of the buffer the messages take.
    len: usize,
    /// The length of the metadata of each message.
    meta_len: usize,
}

impl<'a> RxQueue<'a> {
    /// Create an empty queue in `buf`, keeping `meta_len` bytes of metadata with each message.
    pub(crate) fn new(buf: &'a mut [u8], meta_len: usize) -> Self {
        Self {
            buf,
            len: 0,
            meta_len,
        }
    }

    /// How many bytes a message with `payload_len` bytes of payload takes.
    pub(crate) fn message_len(&self, payload_len: usize) -> usize {
        META_OFFSET + self.meta_len + payload_len
    }

    /// How many bytes the buffer has.
    pub(crate) fn capacity(&self) -> usize {
        self.buf.len()
    }

    /// How many bytes of the buffer are free.
    pub(crate) fn free(&self) -> usize {
        self.buf.len() - self.len
    }

    /// How many bytes the messages of `slot` take.
    pub(crate) fn used(&self, slot: usize) -> usize {
        self.messages()
            .filter(|message| message.slot == slot)
            .map(|message| self.range(&message).len())
            .sum()
    }

    /// The oldest message of `slot`, if any.
    pub(crate) fn oldest(&self, slot: usize) -> Option<RxMessage> {
        self.messages().find(|message| message.slot == slot)
    }

    /// Append the payload of `msg`, from `offset` to its end, as a message of `slot`, with
    /// the metadata that `meta` writes. The buffer must have room for it.
    pub(crate) fn push(
        &mut self,
        slot: usize,
        msg: *const otMessage,
        offset: usize,
        meta: impl FnOnce(&mut [u8]),
    ) {
        let payload_len = unsafe { otMessageGetLength(msg) } as usize - offset;
        let message_len = self.message_len(payload_len);
        let message = &mut self.buf[self.len..][..message_len];

        write_u16(message, PAYLOAD_LEN_OFFSET, payload_len as u16);
        write_u16(message, SLOT_OFFSET, slot as u16);
        meta(&mut message[META_OFFSET..][..self.meta_len]);

        let payload = &mut message[META_OFFSET + self.meta_len..];
        unsafe {
            otMessageRead(
                msg,
                offset as _,
                payload.as_mut_ptr() as *mut _,
                payload_len as _,
            )
        };

        self.len += message_len;
    }

    /// The metadata of `message`.
    pub(crate) fn meta(&self, message: &RxMessage) -> &[u8] {
        &self.buf[message.offset + META_OFFSET..][..self.meta_len]
    }

    /// Copy the payload of `message` into `buf`, as much as fits.
    ///
    /// Returns how many bytes were copied.
    pub(crate) fn read(&self, message: &RxMessage, buf: &mut [u8]) -> usize {
        let payload =
            &self.buf[message.offset + META_OFFSET + self.meta_len..][..message.payload_len];

        let len = payload.len().min(buf.len());
        buf[..len].copy_from_slice(&payload[..len]);

        len
    }

    /// Remove `message`.
    pub(crate) fn remove(&mut self, message: &RxMessage) {
        let range = self.range(message);

        self.buf.copy_within(range.end..self.len, range.start);
        self.len -= range.len();
    }

    /// Remove all messages of `slot`.
    pub(crate) fn remove_all(&mut self, slot: usize) {
        while let Some(message) = self.oldest(slot) {
            self.remove(&message);
        }
    }

    /// Where the whole of `message` is in the buffer.
    fn range(&self, message: &RxMessage) -> Range<usize> {
        message.offset..message.offset + self.message_len(message.payload_len)
    }

    /// The messages, oldest first.
    fn messages(&self) -> impl Iterator<Item = RxMessage> + '_ {
        let mut offset = 0;

        core::iter::from_fn(move || {
            (offset < self.len).then(|| {
                let message = RxMessage {
                    offset,
                    slot: read_u16(self.buf, offset + SLOT_OFFSET) as usize,
                    payload_len: read_u16(self.buf, offset + PAYLOAD_LEN_OFFSET) as usize,
                };

                offset = self.range(&message).end;

                message
            })
        })
    }
}

/// Where a message is in the [`RxQueue`], and what its header says.
pub(crate) struct RxMessage {
    /// Where the message starts in the buffer.
    offset: usize,
    /// The slot of the message.
    slot: usize,
    /// The length of the payload.
    pub(crate) payload_len: usize,
}

/// Write the socket address of `addr` and `port` at `offset` of `buf`.
pub(crate) fn write_sock_addr(buf: &mut [u8], offset: usize, addr: &otIp6Address, port: u16) {
    buf[offset..][..OT_IP6_ADDRESS_SIZE as usize].copy_from_slice(unsafe { &addr.mFields.m8 });
    write_u16(buf, offset + OT_IP6_ADDRESS_SIZE as usize, port);
}

/// Read the socket address at `offset` of `buf`.
pub(crate) fn read_sock_addr(buf: &[u8], offset: usize) -> SocketAddrV6 {
    let mut ip = [0; OT_IP6_ADDRESS_SIZE as usize];
    ip.copy_from_slice(&buf[offset..][..OT_IP6_ADDRESS_SIZE as usize]);

    let port = read_u16(buf, offset + OT_IP6_ADDRESS_SIZE as usize);

    SocketAddrV6::new(Ipv6Addr::from(ip), port, 0, 0)
}

/// Write `value` at `offset` of `buf`.
pub(crate) fn write_u16(buf: &mut [u8], offset: usize, value: u16) {
    buf[offset..][..size_of::<u16>()].copy_from_slice(&value.to_ne_bytes());
}

/// Read the value at `offset` of `buf`.
pub(crate) fn read_u16(buf: &[u8], offset: usize) -> u16 {
    let mut value = [0; size_of::<u16>()];
    value.copy_from_slice(&buf[offset..][..size_of::<u16>()]);

    u16::from_ne_bytes(value)
}
