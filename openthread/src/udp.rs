use core::cell::RefCell;
use core::ffi::c_void;
use core::future::poll_fn;
use core::mem::MaybeUninit;
use core::net::{Ipv6Addr, SocketAddrV6};
use core::task::{Context, Poll};

use crate::message::Message;
use crate::rx_queue::{read_sock_addr, write_sock_addr, RxMessage, RxQueue, SOCK_ADDR_LEN};
use crate::signal::Signal;
use crate::sys::{
    otError_OT_ERROR_DROP, otError_OT_ERROR_NO_BUFS, otIp6Address, otIp6Address__bindgen_ty_1,
    otMessage, otMessageGetLength, otMessageInfo, otNetifIdentifier_OT_NETIF_THREAD_INTERNAL,
    otSockAddr, otUdpBind, otUdpClose, otUdpConnect, otUdpNewMessage, otUdpOpen, otUdpSend,
    otUdpSocket,
};
use crate::{ot, to_ot_addr, Bytes, OpenThread, OtContext, OtError};

// The metadata of each queued packet: the local address, then the peer address. The
// offsets below are of its fields.

const RX_LOCAL_ADDR_OFFSET: usize = 0;
const RX_PEER_ADDR_OFFSET: usize = RX_LOCAL_ADDR_OFFSET + SOCK_ADDR_LEN;

/// The length of the metadata of each queued packet.
const RX_META_LEN: usize = RX_PEER_ADDR_OFFSET + SOCK_ADDR_LEN;

/// An OpenThread native UDP socket
pub struct UdpSocket<'a> {
    /// The OpenThread stack that the socket is associated with.
    ot: OpenThread<'a>,
    /// The slot in the OpenThread stack's UDP socket array that this socket occupies.
    slot: usize,
}

impl<'a> UdpSocket<'a> {
    /// Create a new UDP socket and bind it to the specified local address.
    pub fn bind(ot: OpenThread<'a>, local: &SocketAddrV6) -> Result<Self, OtError> {
        let this = Self::new(ot)?;

        {
            let mut ot = this.ot.activate();
            let state = ot.state();
            let _ = state.udp()?;

            unsafe {
                otUdpBind(
                    state.ot.instance,
                    &mut unwrap!(state.udp.as_mut()).sockets[this.slot].ot_socket,
                    &to_ot_addr(local),
                    otNetifIdentifier_OT_NETIF_THREAD_INTERNAL,
                );
            }
        }

        Ok(this)
    }

    /// Create a new UDP socket and connect it to the specified remote address.
    pub fn connect(ot: OpenThread<'a>, remote: &SocketAddrV6) -> Result<Self, OtError> {
        let this = Self::new(ot)?;

        {
            let mut ot = this.ot.activate();
            let state = ot.state();
            let _ = state.udp()?;

            unsafe {
                otUdpConnect(
                    state.ot.instance,
                    &mut state.udp()?.sockets[this.slot].ot_socket,
                    &to_ot_addr(remote),
                );
            }
        }

        Ok(this)
    }

    /// Create a new unbound and unconnected UDP socket.
    fn new(ot: OpenThread<'a>) -> Result<Self, OtError> {
        let slot = {
            let mut active_ot = ot.activate();
            let state = active_ot.state();
            let instance = state.ot.instance;
            let udp = state.udp()?;

            let slot = udp
                .sockets
                .iter()
                .position(|socket| !socket.taken)
                .ok_or(otError_OT_ERROR_NO_BUFS)?;

            let socket = &mut udp.sockets[slot];
            socket.ot_socket = Default::default();
            socket.rx.reset();
            socket.taken = true;

            unsafe {
                otUdpOpen(
                    instance,
                    &mut socket.ot_socket,
                    Some(Self::plat_c_udp_receive),
                    slot as *mut c_void,
                );
            }

            slot
        };

        Ok(Self { ot, slot })
    }

    /// Wait until the socket is ready to receive data.
    ///
    /// NOTE:
    /// It is not advised to call this method concurrently from multiple async tasks
    /// because it uses a single waker registration. Thus, while the method will not panic,
    /// the tasks will fight with each other by each re-registering its own waker, thus keeping the CPU constantly busy.
    pub async fn wait_recv_available(&self) -> Result<(), OtError> {
        poll_fn(move |cx| {
            self.ot
                .activate()
                .state()
                .udp()?
                .poll_rx(self.slot, cx)
                .map(|_| Ok(()))
        })
        .await
    }

    /// Receive data from the socket.
    /// If there is no UDP packet available, this function will async-wait until a packet is available.
    ///
    /// Arguments:
    /// - `buf`: The buffer to store the received data.
    ///
    /// Returns:
    /// - The number of bytes received.
    /// - The local address to which the packet was received.
    /// - The peer address from where the packet was received.
    ///
    /// Fails with `OT_ERROR_NO_BUFS` if the packet is longer than `buf`: `buf` then holds
    /// the first `buf.len()` bytes of it, and the rest of the packet is dropped.
    ///
    /// NOTE:
    /// It is not advised to call this method concurrently from multiple async tasks
    /// because it uses a single waker registration. Thus, while the method will not panic,
    /// the tasks will fight with each other by each re-registering its own waker, thus keeping the CPU constantly busy.
    pub async fn recv(
        &self,
        buf: &mut [u8],
    ) -> Result<(usize, SocketAddrV6, SocketAddrV6), OtError> {
        if buf.is_empty() {
            return Ok((
                0,
                SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
                SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
            ));
        }

        poll_fn(move |cx| {
            let mut ot = self.ot.activate();
            let udp = ot.state().udp()?;

            let Poll::Ready(packet) = udp.poll_rx(self.slot, cx) else {
                return Poll::Pending;
            };

            let len = udp.rx_queue.read(&packet, buf);
            let meta = udp.rx_queue.meta(&packet);
            let local_addr = read_sock_addr(meta, RX_LOCAL_ADDR_OFFSET);
            let remote_addr = read_sock_addr(meta, RX_PEER_ADDR_OFFSET);

            udp.rx_queue.remove(&packet);

            if len < packet.payload_len {
                debug!(
                    "Truncated RX UDP message of {} bytes to the {} bytes of the buffer",
                    packet.payload_len, len
                );

                return Poll::Ready(Err(OtError::new(otError_OT_ERROR_NO_BUFS)));
            }

            trace!("Received UDP packet: {}", Bytes(&buf[..len]));

            Poll::Ready(Ok((len, local_addr, remote_addr)))
        })
        .await
    }

    /// Send data to the specified destination.
    ///
    /// Arguments:
    /// - `data`: The data to send.
    /// - `src`: The source address.
    ///   If not provided, the source address from the socket will be used.
    /// - `dst`: The destination address.
    pub async fn send(
        &self,
        data: &[u8],
        src: Option<&SocketAddrV6>,
        dst: &SocketAddrV6,
    ) -> Result<(), OtError> {
        let mut ot = self.ot.activate();
        let state = ot.state();
        let instance = state.ot.instance;
        let udp = state.udp()?;

        let msg = Message::new(unsafe { otUdpNewMessage(instance, core::ptr::null()) })?;
        msg.append(data)?;

        let socket = &mut udp.sockets[self.slot];
        assert!(socket.taken);

        let mut message_info = otMessageInfo {
            mSockAddr: socket.ot_socket.mSockName.mAddress,
            mSockPort: socket.ot_socket.mSockName.mPort,
            mPeerPort: dst.port(),
            mHopLimit: 0,
            ..Default::default()
        };

        if let Some(src) = src {
            message_info.mSockAddr.mFields.m8 = src.ip().octets();
            message_info.mSockPort = src.port();
        }

        message_info.mPeerAddr.mFields.m8 = dst.ip().octets();

        match msg
            .send(|msg| unsafe { otUdpSend(instance, &mut socket.ot_socket, msg, &message_info) })
        {
            // OpenThread will intentionally drop some multicast and ICMPv6 packets
            // which are not required for the Thread network.
            Err(err) if err.into_inner() == otError_OT_ERROR_DROP => trace!("UDP message dropped"),
            res => res?,
        }

        trace!("Transmitted UDP packet: {}", Bytes(data));

        Ok(())
    }

    extern "C" fn plat_c_udp_receive(
        slot: *mut c_void,
        msg: *mut otMessage,
        msg_info: *const otMessageInfo,
    ) {
        let slot: usize = slot as usize;

        let mut ot = OtContext::callback(core::ptr::null_mut());
        let Ok(udp) = ot.state().udp() else {
            // We cannot receive if there is not at least one active UDP socket
            unreachable!();
        };

        let len = unsafe { otMessageGetLength(msg) } as usize;
        let packet_len = udp.rx_queue.message_len(len);

        if packet_len > udp.rx_queue.capacity() {
            warn!(
                "Dropping RX UDP message of {} bytes, larger than the RX buffer",
                len
            );
            return;
        }

        if !udp.make_room(slot, packet_len) {
            warn!("Dropping RX UDP message of {} bytes, RX buffer full", len);
            return;
        }

        let msg_info = unsafe { &*msg_info };

        udp.rx_queue.push(slot, msg, 0, |meta| {
            write_sock_addr(
                meta,
                RX_LOCAL_ADDR_OFFSET,
                &msg_info.mSockAddr,
                msg_info.mSockPort,
            );
            write_sock_addr(
                meta,
                RX_PEER_ADDR_OFFSET,
                &msg_info.mPeerAddr,
                msg_info.mPeerPort,
            );
        });
        udp.sockets[slot].rx.signal(());
    }
}

impl Drop for UdpSocket<'_> {
    fn drop(&mut self) {
        let mut ot = self.ot.activate();
        let instance = ot.state().ot.instance;
        let udp = unwrap!(ot.state().udp());

        unwrap!(ot!(unsafe {
            otUdpClose(instance, &mut udp.sockets[self.slot].ot_socket)
        }));

        udp.rx_queue.remove_all(self.slot);

        udp.sockets[self.slot].taken = false;
    }
}

/// The resources (data) that is necessary for the OpenThread stack to operate with UDP sockets.
///
/// A separate type so that it can be allocated outside of the OpenThread futures,
/// thus avoiding expensive mem-moves.
///
/// Can also be statically-allocated.
///
/// - `UDP_SOCKETS`: How many [`UdpSocket`]s can exist at the same time.
/// - `UDP_RX_SZ`: The size of the buffer that holds the received packets waiting to be read,
///   in bytes, shared by all sockets. A packet takes its length plus 40 bytes. When a new
///   packet does not fit, the oldest packets of the socket that holds the most are dropped
///   first.
pub struct OtUdpResources<const UDP_SOCKETS: usize = 2, const UDP_RX_SZ: usize = 3000> {
    /// The UDP sockets that are available for use.
    sockets: MaybeUninit<[UdpSocketCtx; UDP_SOCKETS]>,
    /// The buffer of the received packets of all sockets.
    rx_buf: MaybeUninit<[u8; UDP_RX_SZ]>,
    /// The state of the OpenThread stack, from Rust POV.
    state: MaybeUninit<RefCell<OtUdpState<'static>>>,
}

impl<const UDP_SOCKETS: usize, const UDP_RX_SZ: usize> OtUdpResources<UDP_SOCKETS, UDP_RX_SZ> {
    #[allow(clippy::declare_interior_mutable_const)]
    const INIT_SOCKET: UdpSocketCtx = UdpSocketCtx::new();

    /// Create a new `OtResources` instance.
    pub const fn new() -> Self {
        Self {
            sockets: MaybeUninit::uninit(),
            rx_buf: MaybeUninit::uninit(),
            state: MaybeUninit::uninit(),
        }
    }

    /// Initialize the resources, as they start their life as `MaybeUninit` so as to avoid mem-moves.
    ///
    /// Returns:
    /// - A reference to a `RefCell<OtUdpState>` value that represents the initialized OpenThread UDP state.
    pub(crate) fn init(&mut self) -> &RefCell<OtUdpState<'static>> {
        self.sockets.write([Self::INIT_SOCKET; UDP_SOCKETS]);
        self.rx_buf.write([0; UDP_RX_SZ]);

        let sockets = unsafe { self.sockets.assume_init_mut() };
        let sockets = unsafe {
            core::mem::transmute::<
                &mut [UdpSocketCtx; UDP_SOCKETS],
                &'static mut [UdpSocketCtx; UDP_SOCKETS],
            >(sockets)
        };

        let rx_buf = unsafe { self.rx_buf.assume_init_mut() };
        let rx_buf = unsafe {
            core::mem::transmute::<&mut [u8; UDP_RX_SZ], &'static mut [u8; UDP_RX_SZ]>(rx_buf)
        };

        self.state.write(RefCell::new(OtUdpState {
            sockets,
            rx_queue: RxQueue::new(rx_buf, RX_META_LEN),
        }));

        info!("OpenThread UDP resources initialized");

        unsafe { self.state.assume_init_mut() }
    }
}

impl<const UDP_SOCKETS: usize, const UDP_RX_SZ: usize> Default
    for OtUdpResources<UDP_SOCKETS, UDP_RX_SZ>
{
    fn default() -> Self {
        Self::new()
    }
}

/// The UDP state of the OpenThread stack, from Rust POV.
///
/// This data lives behind a `RefCell` and is mutably borrowed each time
/// the OpenThread stack is activated, by creating an `OtContext` instance.
pub(crate) struct OtUdpState<'a> {
    /// The UDP sockets that are available for use.
    sockets: &'a mut [UdpSocketCtx],
    /// The received packets of all sockets.
    rx_queue: RxQueue<'a>,
}

impl OtUdpState<'_> {
    /// Poll for the oldest packet of socket `slot`, registering the waker if there is none.
    fn poll_rx(&mut self, slot: usize, cx: &mut Context<'_>) -> Poll<RxMessage> {
        loop {
            if let Some(packet) = self.rx_queue.oldest(slot) {
                break Poll::Ready(packet);
            }

            // A signal left from a packet that is read already: poll again, to register the waker
            if self.sockets[slot].rx.poll_wait(cx).is_pending() {
                break Poll::Pending;
            }
        }
    }

    /// Remove queued packets until a new packet of `len` bytes for socket `slot` fits: each
    /// time the oldest packet of the socket that holds the most, with the new packet counted
    /// for `slot` already.
    ///
    /// Returns `false` if the new packet is to be dropped instead: `slot` holds the most,
    /// and has nothing queued.
    fn make_room(&mut self, slot: usize, len: usize) -> bool {
        while self.rx_queue.free() < len {
            let largest = unwrap!((0..self.sockets.len()).max_by_key(|&index| {
                self.rx_queue.used(index) + if index == slot { len } else { 0 }
            }));

            let Some(packet) = self.rx_queue.oldest(largest) else {
                return false;
            };

            self.rx_queue.remove(&packet);

            warn!(
                "Dropped the oldest RX UDP message of socket {}, RX buffer full",
                largest
            );
        }

        true
    }
}

/// The internal data associated with each `UdpSocket` instance.
pub(crate) struct UdpSocketCtx {
    /// Whether the data (slot) is taken by a `UdpSocket` instance or not.
    taken: bool,
    /// The OpenThread native UDP socket.
    ot_socket: otUdpSocket,
    /// The signal that is triggered when a UDP packet is queued.
    rx: Signal<()>,
}

impl UdpSocketCtx {
    /// Create a new `UdpSocketCtx` instance.
    pub(crate) const fn new() -> Self {
        Self {
            taken: false,
            ot_socket: otUdpSocket {
                mSockName: otSockAddr {
                    mAddress: otIp6Address {
                        mFields: otIp6Address__bindgen_ty_1 { m8: [0; 16] },
                    },
                    mPort: 0,
                },
                mPeerName: otSockAddr {
                    mAddress: otIp6Address {
                        mFields: otIp6Address__bindgen_ty_1 { m8: [0; 16] },
                    },
                    mPort: 0,
                },
                mNetifId: otNetifIdentifier_OT_NETIF_THREAD_INTERNAL,
                mHandler: None,
                mContext: core::ptr::null_mut(),
                mHandle: core::ptr::null_mut(),
                mNext: core::ptr::null_mut(),
            },
            rx: Signal::new(),
        }
    }
}
