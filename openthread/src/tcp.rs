//! Native OpenThread TCP sockets.

use core::cell::RefCell;
use core::ffi::c_void;
use core::future::{poll_fn, Future};
use core::mem::MaybeUninit;
use core::net::SocketAddrV6;
use core::task::{Context, Poll};

use crate::signal::Signal;
use crate::sys::{
    otError, otError_OT_ERROR_ABORT, otError_OT_ERROR_INVALID_STATE, otError_OT_ERROR_NO_BUFS,
    otError_OT_ERROR_REJECTED, otError_OT_ERROR_RESPONSE_TIMEOUT, otLinkedBuffer, otSockAddr,
    otTcpAbort, otTcpCircularSendBuffer, otTcpCircularSendBufferDeinitialize,
    otTcpCircularSendBufferForceDiscardAll, otTcpCircularSendBufferGetFreeSpace,
    otTcpCircularSendBufferHandleForwardProgress, otTcpCircularSendBufferInitialize,
    otTcpCircularSendBufferWrite, otTcpCommitReceive, otTcpConnect, otTcpDisconnectedReason,
    otTcpDisconnectedReason_OT_TCP_DISCONNECTED_REASON_NORMAL,
    otTcpDisconnectedReason_OT_TCP_DISCONNECTED_REASON_REFUSED,
    otTcpDisconnectedReason_OT_TCP_DISCONNECTED_REASON_TIMED_OUT,
    otTcpDisconnectedReason_OT_TCP_DISCONNECTED_REASON_TIME_WAIT, otTcpEndpoint,
    otTcpEndpointDeinitialize, otTcpEndpointGetContext, otTcpEndpointInitialize,
    otTcpEndpointInitializeArgs, otTcpGetLocalAddress, otTcpGetPeerAddress,
    otTcpIncomingConnectionAction,
    otTcpIncomingConnectionAction_OT_TCP_INCOMING_CONNECTION_ACTION_ACCEPT,
    otTcpIncomingConnectionAction_OT_TCP_INCOMING_CONNECTION_ACTION_DEFER, otTcpListen,
    otTcpListener, otTcpListenerDeinitialize, otTcpListenerGetContext, otTcpListenerInitialize,
    otTcpListenerInitializeArgs, otTcpReceiveByReference, otTcpSendEndOfStream,
    OT_TCP_CONNECT_NO_FAST_OPEN,
};
use crate::{ot, to_ot_addr, to_sock_addr, Bytes, OpenThread, OtContext, OtError};

/// The largest segment OpenThread's TCP sends or accepts, in bytes (`MSS_6LOWPAN` in TCPlp).
const TCP_MSS: usize = 474;

/// The default send buffer size: two segments, so that a delayed ACK does not stall the peer.
const DEFAULT_TCP_TX_SZ: usize = 2 * TCP_MSS;

/// The default receive buffer size: two segments, plus the bitmap (one bit per byte)
/// OpenThread keeps in the buffer for out-of-order data.
const DEFAULT_TCP_RX_SZ: usize = DEFAULT_TCP_TX_SZ + DEFAULT_TCP_TX_SZ.div_ceil(8);

/// A native OpenThread TCP socket: a connection made with [`TcpSocket::connect`]
/// or accepted with [`TcpListener::accept`].
///
/// Dropping the socket resets the connection, unless it is closed already: call
/// [`TcpSocket::close`] first to close it gracefully.
///
/// Both `TcpSocket` and `&TcpSocket` implement `embedded-io-async`'s `Read` and `Write`,
/// so one task can read while another task writes, each with its own `&TcpSocket`.
/// Reading and writing are cancel-safe: a dropped `read` or `write` future has moved no data.
///
/// NOTE:
/// Reading ([`TcpSocket::read`], [`TcpSocket::wait_read_available`] and [`TcpSocket::close`])
/// and writing ([`TcpSocket::write`] and [`TcpSocket::flush`]) each have their own waker
/// registration, so a reading task and a writing task do not disturb each other. Two tasks
/// on the same side will not panic, but will keep re-registering their wakers, thus keeping
/// the CPU constantly busy.
pub struct TcpSocket<'a> {
    /// The OpenThread stack that the socket is associated with.
    ot: OpenThread<'a>,
    /// The slot in the OpenThread stack's TCP socket array that this socket occupies.
    slot: usize,
}

impl<'a> TcpSocket<'a> {
    /// Connect to `remote` and wait until the connection is established.
    pub async fn connect(ot: OpenThread<'a>, remote: &SocketAddrV6) -> Result<Self, OtError> {
        let this = Self::new(ot)?;

        {
            let mut ot = this.ot.activate();
            let ctx = &mut ot.state().tcp()?.endpoints[this.slot];

            ctx.state = TcpState::Connecting;

            ot!(unsafe {
                otTcpConnect(
                    &raw mut ctx.ot_endpoint,
                    &to_ot_addr(remote),
                    OT_TCP_CONNECT_NO_FAST_OPEN as _,
                )
            })?;
        }

        this.wait_connected().await?;

        Ok(this)
    }

    /// Return the local address of the connection.
    pub fn local_addr(&self) -> Result<SocketAddrV6, OtError> {
        let mut ot = self.ot.activate();
        let ctx = &ot.state().tcp()?.endpoints[self.slot];

        let addr = unsafe { &*otTcpGetLocalAddress(&ctx.ot_endpoint) };

        Ok(to_sock_addr(&addr.mAddress, addr.mPort, 0))
    }

    /// Return the address of the peer of the connection.
    pub fn peer_addr(&self) -> Result<SocketAddrV6, OtError> {
        let mut ot = self.ot.activate();
        let ctx = &ot.state().tcp()?.endpoints[self.slot];

        let addr = unsafe { &*otTcpGetPeerAddress(&ctx.ot_endpoint) };

        Ok(to_sock_addr(&addr.mAddress, addr.mPort, 0))
    }

    /// Wait until [`Self::read`] would not wait: data arrived, the peer ended its
    /// stream, or the connection is closed.
    pub async fn wait_read_available(&self) -> Result<(), OtError> {
        poll_fn(|cx| {
            self.poll_until(cx, TcpEndpointCtx::rx, |ctx| {
                let ready = ctx.available()? > 0
                    || ctx.eof
                    || matches!(ctx.state, TcpState::Closed | TcpState::Failed(_));

                Ok(ready.then_some(()))
            })
        })
        .await
    }

    /// Read data from the connection, waiting until some is available.
    ///
    /// Returns the number of bytes read; 0 once the peer ended its stream and all
    /// of its data is read.
    pub async fn read(&self, buf: &mut [u8]) -> Result<usize, OtError> {
        if buf.is_empty() {
            return Ok(0);
        }

        let len = poll_fn(|cx| {
            self.poll_until(cx, TcpEndpointCtx::rx, |ctx| {
                let len = ctx.receive(buf)?;

                if len > 0 || ctx.eof {
                    return Ok(Some(len));
                }

                match ctx.state {
                    TcpState::Closed => Ok(Some(0)),
                    TcpState::Failed(err) => Err(OtError::new(err)),
                    _ => Ok(None),
                }
            })
        })
        .await?;

        trace!("Received TCP data: {}", Bytes(&buf[..len]));

        Ok(len)
    }

    /// Write data to the connection, waiting until there is room in the send buffer.
    ///
    /// Returns the number of bytes written to the send buffer.
    pub async fn write(&self, data: &[u8]) -> Result<usize, OtError> {
        if data.is_empty() {
            return Ok(0);
        }

        let len = poll_fn(|cx| {
            self.poll_until(cx, TcpEndpointCtx::tx, |ctx| {
                match ctx.state {
                    TcpState::Connected => (),
                    TcpState::Failed(err) => Err(OtError::new(err))?,
                    _ => Err(OtError::new(otError_OT_ERROR_INVALID_STATE))?,
                }

                let mut written = 0;

                ot!(unsafe {
                    otTcpCircularSendBufferWrite(
                        &raw mut ctx.ot_endpoint,
                        &raw mut ctx.ot_send_buffer,
                        data.as_ptr() as *const _,
                        data.len(),
                        &mut written,
                        0,
                    )
                })?;

                Ok((written > 0).then_some(written))
            })
        })
        .await?;

        trace!("Transmitted TCP data: {}", Bytes(&data[..len]));

        Ok(len)
    }

    /// Wait until the peer has acknowledged all data written so far.
    pub async fn flush(&self) -> Result<(), OtError> {
        let capacity = self.ot.activate().state().tcp()?.tx_buf_len;

        poll_fn(|cx| {
            self.poll_until(cx, TcpEndpointCtx::tx, |ctx| {
                if let TcpState::Failed(err) = ctx.state {
                    Err(OtError::new(err))?;
                }

                let free = unsafe { otTcpCircularSendBufferGetFreeSpace(&ctx.ot_send_buffer) };

                Ok((free == capacity).then_some(()))
            })
        })
        .await
    }

    /// Close the sending direction: the peer reads the end of the stream after the data
    /// written so far.
    ///
    /// Reading continues to work until the peer ends its stream too.
    pub fn send_end_of_stream(&self) -> Result<(), OtError> {
        let mut ot = self.ot.activate();
        let endpoint = &raw mut ot.state().tcp()?.endpoints[self.slot].ot_endpoint;

        // May call `plat_c_tcp_disconnected`
        ot!(unsafe { otTcpSendEndOfStream(endpoint) })
    }

    /// Close the connection gracefully: end the stream, then wait until the peer has
    /// acknowledged all data and ended its stream too. Data that arrives meanwhile is dropped.
    ///
    /// Waits for as long as the peer keeps its stream open.
    pub async fn close(&self) -> Result<(), OtError> {
        let state = self.ot.activate().state().tcp()?.endpoints[self.slot].state;

        match state {
            TcpState::Closed => return Ok(()),
            TcpState::Failed(err) => return Err(OtError::new(err)),
            _ => self.send_end_of_stream()?,
        }

        poll_fn(|cx| {
            self.poll_until(cx, TcpEndpointCtx::rx, |ctx| {
                let len = ctx.available()?;
                if len > 0 {
                    ot!(unsafe { otTcpCommitReceive(&raw mut ctx.ot_endpoint, len, 0) })?;
                }

                match ctx.state {
                    TcpState::Closed => Ok(Some(())),
                    TcpState::Failed(err) => Err(OtError::new(err)),
                    _ => Ok(None),
                }
            })
        })
        .await
    }

    /// Reset the connection. The data not yet sent or read is lost.
    pub fn abort(&self) -> Result<(), OtError> {
        let mut ot = self.ot.activate();
        let endpoint = &raw mut ot.state().tcp()?.endpoints[self.slot].ot_endpoint;

        // May call `plat_c_tcp_disconnected`
        ot!(unsafe { otTcpAbort(endpoint) })
    }

    /// Take a free socket slot and initialize its endpoint.
    fn new(ot: OpenThread<'a>) -> Result<Self, OtError> {
        let slot = {
            let mut active_ot = ot.activate();
            let state = active_ot.state();
            let instance = state.ot.instance;
            let tcp = state.tcp()?;

            let slot = tcp
                .endpoints
                .iter()
                .position(|ctx| !ctx.taken)
                .ok_or(OtError::new(otError_OT_ERROR_NO_BUFS))?;

            let rx_buf_len = tcp.rx_buf_len;
            let rx_buf = unsafe { tcp.rx_buffers.add(slot * rx_buf_len) };
            let tx_buf_len = tcp.tx_buf_len;
            let tx_buf = unsafe { tcp.tx_buffers.add(slot * tx_buf_len) };

            let ctx = &mut tcp.endpoints[slot];

            ctx.state = TcpState::Idle;
            ctx.eof = false;
            ctx.rx.reset();
            ctx.tx.reset();

            unsafe {
                otTcpCircularSendBufferInitialize(
                    &raw mut ctx.ot_send_buffer,
                    tx_buf as *mut c_void,
                    tx_buf_len,
                );
            }

            let args = otTcpEndpointInitializeArgs {
                mContext: slot as *mut c_void,
                mEstablishedCallback: Some(Self::plat_c_tcp_established),
                mSendDoneCallback: None,
                mForwardProgressCallback: Some(Self::plat_c_tcp_forward_progress),
                mReceiveAvailableCallback: Some(Self::plat_c_tcp_receive_available),
                mDisconnectedCallback: Some(Self::plat_c_tcp_disconnected),
                mReceiveBuffer: rx_buf as *mut c_void,
                mReceiveBufferSize: rx_buf_len,
            };

            ot!(unsafe { otTcpEndpointInitialize(instance, &raw mut ctx.ot_endpoint, &args) })?;

            ctx.taken = true;

            slot
        };

        Ok(Self { ot, slot })
    }

    /// Wait until the connection is established or fails.
    async fn wait_connected(&self) -> Result<(), OtError> {
        poll_fn(|cx| {
            self.poll_until(cx, TcpEndpointCtx::rx, |ctx| match ctx.state {
                TcpState::Connected | TcpState::Closed => Ok(Some(())),
                TcpState::Failed(err) => Err(OtError::new(err)),
                _ => Ok(None),
            })
        })
        .await
    }

    /// Poll `check` on the socket's context until it returns a result, waiting for
    /// `signal` in between.
    fn poll_until<R>(
        &self,
        cx: &mut Context<'_>,
        signal: fn(&mut TcpEndpointCtx) -> &mut Signal<()>,
        mut check: impl FnMut(&mut TcpEndpointCtx) -> Result<Option<R>, OtError>,
    ) -> Poll<Result<R, OtError>> {
        let mut ot = self.ot.activate();
        let ctx = &mut ot.state().tcp()?.endpoints[self.slot];

        loop {
            if let Some(result) = check(ctx).transpose() {
                break Poll::Ready(result);
            }

            if signal(ctx).poll_wait(cx).is_pending() {
                break Poll::Pending;
            }
        }
    }

    /// Run `f` on the context of `endpoint`, from an OpenThread callback.
    fn callback_ctx(endpoint: *mut otTcpEndpoint, f: impl FnOnce(&mut TcpEndpointCtx)) {
        let slot = unsafe { otTcpEndpointGetContext(endpoint) } as usize;

        let mut ot = OtContext::callback(core::ptr::null_mut());

        f(&mut unwrap!(ot.state().tcp()).endpoints[slot]);
    }

    extern "C" fn plat_c_tcp_established(endpoint: *mut otTcpEndpoint) {
        Self::callback_ctx(endpoint, |ctx| {
            if matches!(
                ctx.state,
                TcpState::Connecting | TcpState::Accepting { claimed: true, .. }
            ) {
                ctx.state = TcpState::Connected;
            }

            ctx.rx.signal(());
            ctx.tx.signal(());
        });
    }

    extern "C" fn plat_c_tcp_forward_progress(
        endpoint: *mut otTcpEndpoint,
        in_send_buffer: usize,
        _backlog: usize,
    ) {
        Self::callback_ctx(endpoint, |ctx| {
            unsafe {
                otTcpCircularSendBufferHandleForwardProgress(
                    &raw mut ctx.ot_send_buffer,
                    in_send_buffer,
                );
            }

            ctx.tx.signal(());
        });
    }

    extern "C" fn plat_c_tcp_receive_available(
        endpoint: *mut otTcpEndpoint,
        _available: usize,
        end_of_stream: bool,
        _remaining: usize,
    ) {
        Self::callback_ctx(endpoint, |ctx| {
            ctx.eof |= end_of_stream;
            ctx.rx.signal(());
        });
    }

    #[allow(non_upper_case_globals)]
    extern "C" fn plat_c_tcp_disconnected(
        endpoint: *mut otTcpEndpoint,
        reason: otTcpDisconnectedReason,
    ) {
        Self::callback_ctx(endpoint, |ctx| {
            unsafe { otTcpCircularSendBufferForceDiscardAll(&raw mut ctx.ot_send_buffer) };

            ctx.state = match ctx.state {
                // Setting up an incoming connection failed; wait for the next one
                TcpState::Accepting { listener, .. } => TcpState::Accepting {
                    listener,
                    claimed: false,
                },
                // Called a second time when TIME-WAIT ends
                TcpState::Closed | TcpState::Failed(_) => ctx.state,
                _ => match reason {
                    otTcpDisconnectedReason_OT_TCP_DISCONNECTED_REASON_NORMAL
                    | otTcpDisconnectedReason_OT_TCP_DISCONNECTED_REASON_TIME_WAIT => {
                        TcpState::Closed
                    }
                    otTcpDisconnectedReason_OT_TCP_DISCONNECTED_REASON_REFUSED => {
                        TcpState::Failed(otError_OT_ERROR_REJECTED)
                    }
                    otTcpDisconnectedReason_OT_TCP_DISCONNECTED_REASON_TIMED_OUT => {
                        TcpState::Failed(otError_OT_ERROR_RESPONSE_TIMEOUT)
                    }
                    _ => TcpState::Failed(otError_OT_ERROR_ABORT),
                },
            };

            ctx.rx.signal(());
            ctx.tx.signal(());
        });
    }
}

impl Drop for TcpSocket<'_> {
    fn drop(&mut self) {
        let mut ot = self.ot.activate();
        let endpoint = &raw mut unwrap!(ot.state().tcp()).endpoints[self.slot].ot_endpoint;

        // Resets the connection if it is open, and may call `plat_c_tcp_disconnected`
        unwrap!(ot!(unsafe { otTcpEndpointDeinitialize(endpoint) }));

        let ctx = &mut unwrap!(ot.state().tcp()).endpoints[self.slot];

        unsafe { otTcpCircularSendBufferForceDiscardAll(&raw mut ctx.ot_send_buffer) };
        unwrap!(ot!(unsafe {
            otTcpCircularSendBufferDeinitialize(&raw mut ctx.ot_send_buffer)
        }));

        ctx.taken = false;
    }
}

impl embedded_io_async::ErrorType for TcpSocket<'_> {
    type Error = OtError;
}

impl embedded_io_async::Read for TcpSocket<'_> {
    fn read(&mut self, buf: &mut [u8]) -> impl Future<Output = Result<usize, Self::Error>> {
        TcpSocket::read(self, buf)
    }
}

impl embedded_io_async::Write for TcpSocket<'_> {
    fn write(&mut self, buf: &[u8]) -> impl Future<Output = Result<usize, Self::Error>> {
        TcpSocket::write(self, buf)
    }

    fn flush(&mut self) -> impl Future<Output = Result<(), Self::Error>> {
        TcpSocket::flush(self)
    }
}

impl embedded_io_async::ErrorType for &TcpSocket<'_> {
    type Error = OtError;
}

impl embedded_io_async::Read for &TcpSocket<'_> {
    fn read(&mut self, buf: &mut [u8]) -> impl Future<Output = Result<usize, Self::Error>> {
        TcpSocket::read(self, buf)
    }
}

impl embedded_io_async::Write for &TcpSocket<'_> {
    fn write(&mut self, buf: &[u8]) -> impl Future<Output = Result<usize, Self::Error>> {
        TcpSocket::write(self, buf)
    }

    fn flush(&mut self) -> impl Future<Output = Result<(), Self::Error>> {
        TcpSocket::flush(self)
    }
}

/// A native OpenThread TCP listener, which accepts incoming connections on a local address.
pub struct TcpListener<'a> {
    /// The OpenThread stack that the listener is associated with.
    ot: OpenThread<'a>,
    /// The slot in the OpenThread stack's TCP listener array that this listener occupies.
    slot: usize,
}

impl<'a> TcpListener<'a> {
    /// Listen for incoming connections on `local`.
    ///
    /// The unspecified address listens on all local addresses.
    pub fn bind(ot: OpenThread<'a>, local: &SocketAddrV6) -> Result<Self, OtError> {
        let slot = {
            let mut active_ot = ot.activate();
            let state = active_ot.state();
            let instance = state.ot.instance;
            let tcp = state.tcp()?;

            let slot = tcp
                .listeners
                .iter()
                .position(|listener| !listener.taken)
                .ok_or(OtError::new(otError_OT_ERROR_NO_BUFS))?;

            let listener = &raw mut tcp.listeners[slot].ot_listener;

            let args = otTcpListenerInitializeArgs {
                mContext: slot as *mut c_void,
                mAcceptReadyCallback: Some(Self::plat_c_tcp_accept_ready),
                mAcceptDoneCallback: Some(Self::plat_c_tcp_accept_done),
            };

            ot!(unsafe { otTcpListenerInitialize(instance, listener, &args) })?;

            if let Err(err) = ot!(unsafe { otTcpListen(listener, &to_ot_addr(local)) }) {
                unsafe { otTcpListenerDeinitialize(listener) };

                Err(err)?;
            }

            tcp.listeners[slot].taken = true;

            slot
        };

        Ok(Self { ot, slot })
    }

    /// Wait for an incoming connection and accept it.
    ///
    /// Returns the connection and the address of its peer.
    ///
    /// The connection takes its socket from the TCP resources already while waiting.
    /// Several tasks can wait at the same time; each incoming connection goes to one of
    /// them. While no task waits, OpenThread ignores incoming connections and the peers retry.
    pub async fn accept(&self) -> Result<(TcpSocket<'a>, SocketAddrV6), OtError> {
        let socket = TcpSocket::new(self.ot.clone())?;

        {
            let mut ot = self.ot.activate();

            ot.state().tcp()?.endpoints[socket.slot].state = TcpState::Accepting {
                listener: self.slot,
                claimed: false,
            };
        }

        socket.wait_connected().await?;

        let peer = socket.peer_addr()?;

        Ok((socket, peer))
    }

    extern "C" fn plat_c_tcp_accept_ready(
        listener: *mut otTcpListener,
        _peer: *const otSockAddr,
        accept_into: *mut *mut otTcpEndpoint,
    ) -> otTcpIncomingConnectionAction {
        let listener = unsafe { otTcpListenerGetContext(listener) } as usize;

        let mut ot = OtContext::callback(core::ptr::null_mut());
        let tcp = unwrap!(ot.state().tcp());

        let waiting = TcpState::Accepting {
            listener,
            claimed: false,
        };

        if let Some(ctx) = tcp
            .endpoints
            .iter_mut()
            .find(|ctx| ctx.taken && ctx.state == waiting)
        {
            ctx.state = TcpState::Accepting {
                listener,
                claimed: true,
            };

            unsafe { *accept_into = &raw mut ctx.ot_endpoint };

            otTcpIncomingConnectionAction_OT_TCP_INCOMING_CONNECTION_ACTION_ACCEPT
        } else {
            debug!("No task accepts on the TCP listener, ignoring an incoming connection");

            otTcpIncomingConnectionAction_OT_TCP_INCOMING_CONNECTION_ACTION_DEFER
        }
    }

    extern "C" fn plat_c_tcp_accept_done(
        _listener: *mut otTcpListener,
        endpoint: *mut otTcpEndpoint,
        _peer: *const otSockAddr,
    ) {
        TcpSocket::callback_ctx(endpoint, |ctx| {
            if matches!(ctx.state, TcpState::Accepting { claimed: true, .. }) {
                ctx.state = TcpState::Connected;
            }

            ctx.rx.signal(());
        });
    }
}

impl Drop for TcpListener<'_> {
    fn drop(&mut self) {
        let mut ot = self.ot.activate();
        let listener = &mut unwrap!(ot.state().tcp()).listeners[self.slot];

        unwrap!(ot!(unsafe {
            otTcpListenerDeinitialize(&raw mut listener.ot_listener)
        }));

        listener.taken = false;
    }
}

/// The resources (data) that is necessary for the OpenThread stack to operate with TCP sockets.
///
/// A separate type so that it can be allocated outside of the OpenThread futures,
/// thus avoiding expensive mem-moves.
///
/// Can also be statically-allocated.
///
/// - `TCP_SOCKETS`: How many [`TcpSocket`]s can exist at the same time, counting the ones
///   that [`TcpListener::accept`] holds while it waits.
/// - `TCP_LISTENERS`: How many [`TcpListener`]s can exist at the same time.
/// - `TCP_RX_SZ`: The size of the receive buffer of each socket, which limits the receive
///   window. The default has room for two segments. For more throughput, OpenThread suggests
///   2598 bytes for paths of a few hops and 4157 bytes for many.
/// - `TCP_TX_SZ`: The size of the send buffer of each socket, which limits how much sent data
///   can wait for an acknowledgement. The default has room for two segments.
pub struct OtTcpResources<
    const TCP_SOCKETS: usize = 2,
    const TCP_LISTENERS: usize = 1,
    const TCP_RX_SZ: usize = DEFAULT_TCP_RX_SZ,
    const TCP_TX_SZ: usize = DEFAULT_TCP_TX_SZ,
> {
    /// The TCP sockets that are available for use.
    endpoints: MaybeUninit<[TcpEndpointCtx; TCP_SOCKETS]>,
    /// The TCP listeners that are available for use.
    listeners: MaybeUninit<[TcpListenerCtx; TCP_LISTENERS]>,
    /// The receive buffers of the sockets.
    rx_buffers: MaybeUninit<[[u8; TCP_RX_SZ]; TCP_SOCKETS]>,
    /// The send buffers of the sockets.
    tx_buffers: MaybeUninit<[[u8; TCP_TX_SZ]; TCP_SOCKETS]>,
    /// The state of the OpenThread stack, from Rust POV.
    state: MaybeUninit<RefCell<OtTcpState<'static>>>,
}

impl<
        const TCP_SOCKETS: usize,
        const TCP_LISTENERS: usize,
        const TCP_RX_SZ: usize,
        const TCP_TX_SZ: usize,
    > OtTcpResources<TCP_SOCKETS, TCP_LISTENERS, TCP_RX_SZ, TCP_TX_SZ>
{
    /// Create a new `OtTcpResources` instance.
    pub const fn new() -> Self {
        Self {
            endpoints: MaybeUninit::uninit(),
            listeners: MaybeUninit::uninit(),
            rx_buffers: MaybeUninit::uninit(),
            tx_buffers: MaybeUninit::uninit(),
            state: MaybeUninit::uninit(),
        }
    }

    /// Initialize the resources, as they start their life as `MaybeUninit` so as to avoid mem-moves.
    ///
    /// Returns:
    /// - A reference to a `RefCell<OtTcpState>` value that represents the initialized OpenThread TCP state.
    pub(crate) fn init(&mut self) -> &RefCell<OtTcpState<'static>> {
        let endpoints = self.endpoints.as_mut_ptr() as *mut TcpEndpointCtx;
        for index in 0..TCP_SOCKETS {
            unsafe { endpoints.add(index).write(TcpEndpointCtx::new()) };
        }

        let listeners = self.listeners.as_mut_ptr() as *mut TcpListenerCtx;
        for index in 0..TCP_LISTENERS {
            unsafe { listeners.add(index).write(TcpListenerCtx::new()) };
        }

        // The buffers stay uninitialized: only OpenThread uses them, and it writes before it reads
        self.state.write(RefCell::new(OtTcpState {
            endpoints: unsafe { core::slice::from_raw_parts_mut(endpoints, TCP_SOCKETS) },
            listeners: unsafe { core::slice::from_raw_parts_mut(listeners, TCP_LISTENERS) },
            rx_buffers: self.rx_buffers.as_mut_ptr() as *mut u8,
            rx_buf_len: TCP_RX_SZ,
            tx_buffers: self.tx_buffers.as_mut_ptr() as *mut u8,
            tx_buf_len: TCP_TX_SZ,
        }));

        info!("OpenThread TCP resources initialized");

        unsafe { self.state.assume_init_mut() }
    }
}

impl<
        const TCP_SOCKETS: usize,
        const TCP_LISTENERS: usize,
        const TCP_RX_SZ: usize,
        const TCP_TX_SZ: usize,
    > Default for OtTcpResources<TCP_SOCKETS, TCP_LISTENERS, TCP_RX_SZ, TCP_TX_SZ>
{
    fn default() -> Self {
        Self::new()
    }
}

/// The TCP state of the OpenThread stack, from Rust POV.
///
/// This data lives behind a `RefCell` and is mutably borrowed each time
/// the OpenThread stack is activated, by creating an `OtContext` instance.
pub(crate) struct OtTcpState<'a> {
    /// The TCP sockets that are available for use.
    endpoints: &'a mut [TcpEndpointCtx],
    /// The TCP listeners that are available for use.
    listeners: &'a mut [TcpListenerCtx],
    /// The receive buffers of the sockets, `rx_buf_len` bytes each.
    ///
    /// Raw pointers, as OpenThread writes to the buffers.
    rx_buffers: *mut u8,
    /// The length of each receive buffer.
    rx_buf_len: usize,
    /// The send buffers of the sockets, `tx_buf_len` bytes each.
    tx_buffers: *mut u8,
    /// The length of each send buffer.
    tx_buf_len: usize,
}

/// The internal data associated with each `TcpSocket` instance.
pub(crate) struct TcpEndpointCtx {
    /// Whether the data (slot) is taken by a `TcpSocket` instance or not.
    taken: bool,
    /// The state of the connection.
    state: TcpState,
    /// Whether the peer ended its stream: no data arrives after what is in the receive buffer.
    eof: bool,
    /// The OpenThread native TCP endpoint.
    ot_endpoint: otTcpEndpoint,
    /// The OpenThread send buffer of the endpoint.
    ot_send_buffer: otTcpCircularSendBuffer,
    /// Signaled when data or the end of the stream arrives, and when the state changes.
    rx: Signal<()>,
    /// Signaled when the send buffer has more room, and when the state changes.
    tx: Signal<()>,
}

impl TcpEndpointCtx {
    /// Create a new `TcpEndpointCtx` instance.
    fn new() -> Self {
        Self {
            taken: false,
            state: TcpState::Idle,
            eof: false,
            ot_endpoint: Default::default(),
            ot_send_buffer: Default::default(),
            rx: Signal::new(),
            tx: Signal::new(),
        }
    }

    /// The signal for reading.
    fn rx(&mut self) -> &mut Signal<()> {
        &mut self.rx
    }

    /// The signal for writing.
    fn tx(&mut self) -> &mut Signal<()> {
        &mut self.tx
    }

    /// Return the number of bytes in the receive buffer.
    fn available(&mut self) -> Result<usize, OtError> {
        let mut link: *const otLinkedBuffer = core::ptr::null();
        ot!(unsafe { otTcpReceiveByReference(&raw mut self.ot_endpoint, &mut link) })?;

        let mut len = 0;

        while let Some(chunk) = unsafe { link.as_ref() } {
            len += chunk.mLength;
            link = chunk.mNext;
        }

        Ok(len)
    }

    /// Move data from the receive buffer to `buf`.
    ///
    /// Returns the number of bytes moved.
    fn receive(&mut self, buf: &mut [u8]) -> Result<usize, OtError> {
        let mut link: *const otLinkedBuffer = core::ptr::null();
        ot!(unsafe { otTcpReceiveByReference(&raw mut self.ot_endpoint, &mut link) })?;

        let mut len = 0;

        while let Some(chunk) = unsafe { link.as_ref() } {
            let chunk_len = chunk.mLength.min(buf.len() - len);

            if chunk_len > 0 {
                buf[len..len + chunk_len].copy_from_slice(unsafe {
                    core::slice::from_raw_parts(chunk.mData, chunk_len)
                });
                len += chunk_len;
            }

            if len == buf.len() {
                break;
            }

            link = chunk.mNext;
        }

        if len > 0 {
            ot!(unsafe { otTcpCommitReceive(&raw mut self.ot_endpoint, len, 0) })?;
        }

        Ok(len)
    }
}

/// The internal data associated with each `TcpListener` instance.
pub(crate) struct TcpListenerCtx {
    /// Whether the data (slot) is taken by a `TcpListener` instance or not.
    taken: bool,
    /// The OpenThread native TCP listener.
    ot_listener: otTcpListener,
}

impl TcpListenerCtx {
    /// Create a new `TcpListenerCtx` instance.
    fn new() -> Self {
        Self {
            taken: false,
            ot_listener: Default::default(),
        }
    }
}

/// The state of the connection of a `TcpSocket`.
#[derive(Copy, Clone, PartialEq, Eq)]
enum TcpState {
    /// Neither connecting nor accepting yet.
    Idle,
    /// Waiting in [`TcpListener::accept`] for a connection to the listener in slot `listener`.
    ///
    /// `claimed` while OpenThread sets up a connection in the endpoint.
    Accepting { listener: usize, claimed: bool },
    /// Waiting in [`TcpSocket::connect`].
    Connecting,
    /// The connection is established.
    Connected,
    /// Both sides closed the connection.
    Closed,
    /// The connection was refused, reset or timed out.
    Failed(otError),
}
