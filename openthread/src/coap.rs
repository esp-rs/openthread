use core::cell::RefCell;
use core::ffi::{c_char, c_void};
use core::fmt;
use core::future::poll_fn;
use core::mem::MaybeUninit;
use core::net::{Ipv6Addr, SocketAddrV6};
use core::ptr;
use core::task::{Context, Poll};

use crate::message::Message;
use crate::rx_queue::{read_sock_addr, write_sock_addr, RxMessage, RxQueue, SOCK_ADDR_LEN};
use crate::signal::Signal;
use crate::sys::{
    otCoapAddResource, otCoapCode, otCoapMessageAppendObserveOption, otCoapMessageAppendUintOption,
    otCoapMessageAppendUriPathOptions, otCoapMessageGenerateToken, otCoapMessageGetCode,
    otCoapMessageGetMessageId, otCoapMessageGetToken, otCoapMessageGetTokenLength,
    otCoapMessageGetType, otCoapMessageInit, otCoapMessageInitResponse,
    otCoapMessageSetPayloadMarker, otCoapMessageSetToken, otCoapNewMessage, otCoapOptionIterator,
    otCoapOptionIteratorGetFirstOptionMatching, otCoapOptionIteratorGetOptionUintValue,
    otCoapOptionIteratorInit, otCoapOptionType, otCoapOptionType_OT_COAP_OPTION_CONTENT_FORMAT,
    otCoapOptionType_OT_COAP_OPTION_OBSERVE, otCoapRemoveResource, otCoapResource,
    otCoapSendRequestWithParameters, otCoapSendResponseWithParameters, otCoapStart, otCoapStop,
    otCoapType, otCoapType_OT_COAP_TYPE_ACKNOWLEDGMENT, otCoapType_OT_COAP_TYPE_CONFIRMABLE,
    otCoapType_OT_COAP_TYPE_NON_CONFIRMABLE, otCoapType_OT_COAP_TYPE_RESET, otError,
    otError_OT_ERROR_ABORT, otError_OT_ERROR_INVALID_ARGS, otError_OT_ERROR_NONE,
    otError_OT_ERROR_NO_BUFS, otInstance, otMessage, otMessageGetLength, otMessageGetOffset,
    otMessageInfo, otUdpNewMessage, otUdpSendDatagram, OT_COAP_DEFAULT_TOKEN_LENGTH,
};
use crate::{ot, to_ot_addr, to_sock_addr, Bytes, OpenThread, OtContext, OtError};

/// The default UDP port of CoAP.
pub const COAP_DEFAULT_PORT: u16 = 5683;

/// The longest URI path of a resource or a request, in bytes.
pub const COAP_MAX_URI_LEN: usize = 32;

/// The longest token of a CoAP message, in bytes.
pub const COAP_MAX_TOKEN_LEN: usize = 8;

// The metadata of each queued request or response. The offsets below are of its fields.

const RX_LOCAL_ADDR_OFFSET: usize = 0;
const RX_PEER_ADDR_OFFSET: usize = RX_LOCAL_ADDR_OFFSET + SOCK_ADDR_LEN;
const RX_TYPE_OFFSET: usize = RX_PEER_ADDR_OFFSET + SOCK_ADDR_LEN;
const RX_CODE_OFFSET: usize = RX_TYPE_OFFSET + 1;
const RX_TOKEN_LEN_OFFSET: usize = RX_CODE_OFFSET + 1;
const RX_TOKEN_OFFSET: usize = RX_TOKEN_LEN_OFFSET + 1;
const RX_OBSERVE_OFFSET: usize = RX_TOKEN_OFFSET + COAP_MAX_TOKEN_LEN;
const RX_CONTENT_FORMAT_OFFSET: usize = RX_OBSERVE_OFFSET + size_of::<u32>();

/// The length of the metadata of each queued request or response.
const RX_META_LEN: usize = RX_CONTENT_FORMAT_OFFSET + size_of::<u32>();

/// The value in the metadata of an option that the message does not have: no option fits
/// it (Observe has 24 bits, Content-Format 16).
const NO_OPTION: u32 = u32::MAX;

/// The start of an empty acknowledgement, before its message ID: version 1, type
/// Acknowledgement, no token, code 0.00.
const EMPTY_ACK_START: [u8; 2] = [0x60, 0x00];

/// The type of a CoAP message.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum CoapType {
    /// A message that the peer acknowledges; it is sent again until then.
    Confirmable,
    /// A message without an acknowledgement.
    NonConfirmable,
    /// The acknowledgement of a confirmable message.
    Acknowledgment,
    /// The rejection of a message that the peer could not process.
    Reset,
}

impl CoapType {
    /// The raw OpenThread value.
    pub const fn as_raw(self) -> otCoapType {
        match self {
            Self::Confirmable => otCoapType_OT_COAP_TYPE_CONFIRMABLE,
            Self::NonConfirmable => otCoapType_OT_COAP_TYPE_NON_CONFIRMABLE,
            Self::Acknowledgment => otCoapType_OT_COAP_TYPE_ACKNOWLEDGMENT,
            Self::Reset => otCoapType_OT_COAP_TYPE_RESET,
        }
    }

    /// The type of the raw OpenThread value.
    #[allow(non_upper_case_globals)]
    pub const fn from_raw(raw: otCoapType) -> Self {
        match raw {
            otCoapType_OT_COAP_TYPE_CONFIRMABLE => Self::Confirmable,
            otCoapType_OT_COAP_TYPE_NON_CONFIRMABLE => Self::NonConfirmable,
            otCoapType_OT_COAP_TYPE_ACKNOWLEDGMENT => Self::Acknowledgment,
            _ => Self::Reset,
        }
    }
}

/// The code of a CoAP message: the method of a request (class 0), or the result of a
/// response (classes 2, 4 and 5).
///
/// Displayed as `class.detail`, e.g. `2.05` for [`CoapCode::CONTENT`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct CoapCode(pub u8);

impl CoapCode {
    /// The code of an empty message.
    pub const EMPTY: Self = Self::new(0, 0);
    /// 0.01 GET
    pub const GET: Self = Self::new(0, 1);
    /// 0.02 POST
    pub const POST: Self = Self::new(0, 2);
    /// 0.03 PUT
    pub const PUT: Self = Self::new(0, 3);
    /// 0.04 DELETE
    pub const DELETE: Self = Self::new(0, 4);

    /// 2.01 Created
    pub const CREATED: Self = Self::new(2, 1);
    /// 2.02 Deleted
    pub const DELETED: Self = Self::new(2, 2);
    /// 2.03 Valid
    pub const VALID: Self = Self::new(2, 3);
    /// 2.04 Changed
    pub const CHANGED: Self = Self::new(2, 4);
    /// 2.05 Content
    pub const CONTENT: Self = Self::new(2, 5);

    /// 4.00 Bad Request
    pub const BAD_REQUEST: Self = Self::new(4, 0);
    /// 4.01 Unauthorized
    pub const UNAUTHORIZED: Self = Self::new(4, 1);
    /// 4.03 Forbidden
    pub const FORBIDDEN: Self = Self::new(4, 3);
    /// 4.04 Not Found
    pub const NOT_FOUND: Self = Self::new(4, 4);
    /// 4.05 Method Not Allowed
    pub const METHOD_NOT_ALLOWED: Self = Self::new(4, 5);
    /// 4.13 Request Entity Too Large
    pub const REQUEST_ENTITY_TOO_LARGE: Self = Self::new(4, 13);

    /// 5.00 Internal Server Error
    pub const INTERNAL_ERROR: Self = Self::new(5, 0);
    /// 5.01 Not Implemented
    pub const NOT_IMPLEMENTED: Self = Self::new(5, 1);
    /// 5.03 Service Unavailable
    pub const SERVICE_UNAVAILABLE: Self = Self::new(5, 3);

    /// The code of `class` (0 to 7) and `detail` (0 to 31).
    pub const fn new(class: u8, detail: u8) -> Self {
        Self(((class & 0x7) << 5) | (detail & 0x1f))
    }

    /// The class of the code.
    pub const fn class(self) -> u8 {
        (self.0 >> 5) & 0x7
    }

    /// The detail of the code.
    pub const fn detail(self) -> u8 {
        self.0 & 0x1f
    }

    /// The raw OpenThread value.
    pub const fn as_raw(self) -> otCoapCode {
        self.0 as otCoapCode
    }

    /// The code of the raw OpenThread value.
    pub const fn from_raw(raw: otCoapCode) -> Self {
        Self(raw as u8)
    }
}

impl fmt::Display for CoapCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:02}", self.class(), self.detail())
    }
}

#[cfg(feature = "defmt")]
impl defmt::Format for CoapCode {
    fn format(&self, f: defmt::Formatter<'_>) {
        defmt::write!(
            f,
            "{}.{}{}",
            self.class(),
            self.detail() / 10,
            self.detail() % 10
        )
    }
}

/// The Content-Format option of a CoAP message: the format of its payload, as a number
/// from the CoAP Content-Formats registry.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct CoapContentFormat(pub u16);

impl CoapContentFormat {
    /// `text/plain; charset=utf-8`
    pub const TEXT_PLAIN: Self = Self(0);
    /// `application/link-format`
    pub const LINK_FORMAT: Self = Self(40);
    /// `application/xml`
    pub const XML: Self = Self(41);
    /// `application/octet-stream`
    pub const OCTET_STREAM: Self = Self(42);
    /// `application/json`
    pub const JSON: Self = Self(50);
    /// `application/cbor`
    pub const CBOR: Self = Self(60);
}

/// A request that a [`CoapResource`] received.
///
/// Answer it with [`OpenThread::coap_respond`].
#[derive(Clone, Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct CoapRequest {
    /// The type of the request: confirmable or non-confirmable.
    pub coap_type: CoapType,
    /// The method of the request, e.g. [`CoapCode::GET`].
    pub code: CoapCode,
    /// The token of the request, which the response repeats.
    pub token: heapless::Vec<u8, COAP_MAX_TOKEN_LEN>,
    /// The local address that the request was sent to (a multicast address for a
    /// request to a group).
    pub local: SocketAddrV6,
    /// The address of the client.
    pub peer: SocketAddrV6,
    /// The Observe option, if the request has one: 0 when the client subscribes to the
    /// resource (answer it with `OpenThread::coap_notify`, of the `coap-observe` feature),
    /// 1 when it ends its subscription.
    pub observe: Option<u32>,
    /// The format of the payload, if the request says.
    pub content_format: Option<CoapContentFormat>,
}

impl CoapRequest {
    /// The request of the queued metadata `meta`.
    fn from_meta(meta: &[u8]) -> Self {
        let mut token = heapless::Vec::new();
        let _ =
            token.extend_from_slice(&meta[RX_TOKEN_OFFSET..][..meta[RX_TOKEN_LEN_OFFSET] as usize]);

        Self {
            coap_type: CoapType::from_raw(meta[RX_TYPE_OFFSET] as _),
            code: CoapCode(meta[RX_CODE_OFFSET]),
            token,
            local: read_sock_addr(meta, RX_LOCAL_ADDR_OFFSET),
            peer: read_sock_addr(meta, RX_PEER_ADDR_OFFSET),
            observe: read_option(meta, RX_OBSERVE_OFFSET),
            content_format: read_option(meta, RX_CONTENT_FORMAT_OFFSET)
                .map(|format| CoapContentFormat(format as u16)),
        }
    }
}

/// A response that [`OpenThread::coap_request`] or a [`CoapObserve`] subscription received.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct CoapResponse {
    /// The type of the response.
    pub coap_type: CoapType,
    /// The result, e.g. [`CoapCode::CONTENT`].
    pub code: CoapCode,
    /// The value of the Observe option, if the response has one.
    pub observe: Option<u32>,
    /// The format of the payload, if the response says.
    pub content_format: Option<CoapContentFormat>,
    /// The address of the server.
    pub peer: SocketAddrV6,
}

impl CoapResponse {
    /// The response of the queued metadata `meta`.
    fn from_meta(meta: &[u8]) -> Self {
        Self {
            coap_type: CoapType::from_raw(meta[RX_TYPE_OFFSET] as _),
            code: CoapCode(meta[RX_CODE_OFFSET]),
            observe: read_option(meta, RX_OBSERVE_OFFSET),
            content_format: read_option(meta, RX_CONTENT_FORMAT_OFFSET)
                .map(|format| CoapContentFormat(format as u16)),
            peer: read_sock_addr(meta, RX_PEER_ADDR_OFFSET),
        }
    }
}

impl<'a> OpenThread<'a> {
    /// Start the CoAP server and client on UDP `port`, usually [`COAP_DEFAULT_PORT`].
    ///
    /// The resources ([`CoapResource`]) receive requests, and requests can be sent, only
    /// while CoAP is started.
    pub fn coap_start(&self, port: u16) -> Result<(), OtError> {
        let mut ot = self.activate();
        let state = ot.state();
        let _ = state.coap()?;

        ot!(unsafe { otCoapStart(state.ot.instance, port) })
    }

    /// Stop CoAP.
    pub fn coap_stop(&self) -> Result<(), OtError> {
        let mut ot = self.activate();
        let state = ot.state();
        let _ = state.coap()?;

        ot!(unsafe { otCoapStop(state.ot.instance) })
    }

    /// Answer `request` with `code` and `payload`.
    ///
    /// The response is a separate message of the type of the request: a confirmable
    /// response, which the client acknowledges, for a confirmable request, else a
    /// non-confirmable one. (A confirmable request is acknowledged as soon as it arrives.)
    ///
    /// `content_format` is the format of `payload`, if it is to be said.
    pub fn coap_respond(
        &self,
        request: &CoapRequest,
        code: CoapCode,
        content_format: Option<CoapContentFormat>,
        payload: &[u8],
    ) -> Result<(), OtError> {
        let mut ot = self.activate();
        let state = ot.state();
        let instance = state.ot.instance;
        let _ = state.coap()?;

        respond(instance, request, code, None, content_format, payload)?;

        trace!("Transmitted CoAP response {}: {}", code, Bytes(payload));

        Ok(())
    }

    /// Send a request to `peer` and wait for its response.
    ///
    /// Arguments:
    /// - `peer`: The address of the server, e.g. port [`COAP_DEFAULT_PORT`]. A request to a
    ///   multicast address must be non-confirmable; the first response is returned.
    /// - `coap_type`: [`CoapType::Confirmable`] or [`CoapType::NonConfirmable`].
    /// - `code`: The method, e.g. [`CoapCode::GET`].
    /// - `uri_path`: The URI path of the resource, e.g. `sensors/temp`. A leading `/` is
    ///   ignored.
    /// - `content_format`: The format of `payload`, if it is to be said.
    /// - `payload`: The payload of the request; may be empty.
    /// - `buf`: The buffer for the payload of the response.
    ///
    /// Returns the response and the length of its payload.
    ///
    /// Fails with `OT_ERROR_RESPONSE_TIMEOUT` if no response comes (OpenThread waits about
    /// 90 seconds with its default parameters), with `OT_ERROR_ABORT` if the server rejects
    /// the request with a reset, and with `OT_ERROR_NO_BUFS` if the payload is longer than
    /// `buf`: `buf` then holds the first `buf.len()` bytes of it.
    #[allow(clippy::too_many_arguments)]
    pub async fn coap_request(
        &self,
        peer: &SocketAddrV6,
        coap_type: CoapType,
        code: CoapCode,
        uri_path: &str,
        content_format: Option<CoapContentFormat>,
        payload: &[u8],
        buf: &mut [u8],
    ) -> Result<(CoapResponse, usize), OtError> {
        if !matches!(coap_type, CoapType::Confirmable | CoapType::NonConfirmable) {
            Err(OtError::new(otError_OT_ERROR_INVALID_ARGS))?;
        }

        let uri_path = uri_path_buf(uri_path)?;
        let request = RequestSlot::take(self.clone())?;

        {
            let mut ot = self.activate();
            let instance = ot.state().ot.instance;

            let msg = new_message(instance, coap_type, code, None)?;
            append_options(&msg, None, Some(&uri_path), content_format)?;
            append_payload(&msg, payload)?;

            let info = message_info(None, peer);

            msg.send(|msg| unsafe {
                otCoapSendRequestWithParameters(
                    instance,
                    msg,
                    &info,
                    Some(RequestSlot::plat_c_response),
                    request.context(),
                    ptr::null(),
                )
            })?;
        }

        trace!("Transmitted CoAP request {} to {}", code, peer);

        request.recv(buf).await
    }

    /// Subscribe to the resource at `uri_path` (see [`Self::coap_request`]) of `server`,
    /// with a GET request with the Observe option.
    ///
    /// The returned [`CoapObserve`] receives the first response, then a notification each
    /// time the resource changes. Dropping it ends the subscription.
    #[cfg(feature = "coap-observe")]
    pub fn coap_observe(
        &self,
        server: &SocketAddrV6,
        uri_path: &str,
    ) -> Result<CoapObserve<'a>, OtError> {
        let uri_path = uri_path_buf(uri_path)?;
        let request = RequestSlot::take(self.clone())?;

        let mut ot = self.activate();
        let state = ot.state();
        let instance = state.ot.instance;

        let msg = new_message(instance, CoapType::Confirmable, CoapCode::GET, None)?;
        append_options(&msg, Some(0), Some(&uri_path), None)?;

        let token = message_token(msg.as_ptr());
        let info = message_info(None, server);

        msg.send(|msg| unsafe {
            otCoapSendRequestWithParameters(
                instance,
                msg,
                &info,
                Some(RequestSlot::plat_c_response),
                request.context(),
                ptr::null(),
            )
        })?;

        state.coap()?.requests[request.slot].subscription = Some(Subscription {
            server: *server,
            token,
            uri_path,
        });

        info!(
            "Subscribed to CoAP resource {} of {}",
            uri_path_str(&uri_path),
            server
        );

        Ok(CoapObserve { request })
    }

    /// Send a notification to the client that subscribed with `observer` (see
    /// [`CoapRequest::observe`]): `code`, `content_format` and `payload`, with the next
    /// value of the Observe option.
    ///
    /// Answer the request of the subscription itself with a notification too.
    ///
    /// The notification has the type of `observer`. A confirmable notification takes a
    /// request slot (see [`OtCoapResources`]) until the client acknowledges it; this method
    /// fails with `OT_ERROR_ABORT` if the client rejects it with a reset (it has no
    /// subscription any more), and with `OT_ERROR_RESPONSE_TIMEOUT` if no acknowledgement
    /// comes. Forget the subscription then. A non-confirmable notification returns as soon
    /// as it is sent.
    #[cfg(feature = "coap-observe")]
    pub async fn coap_notify(
        &self,
        observer: &CoapRequest,
        code: CoapCode,
        content_format: Option<CoapContentFormat>,
        payload: &[u8],
    ) -> Result<(), OtError> {
        if observer.coap_type != CoapType::Confirmable {
            let mut ot = self.activate();
            let state = ot.state();
            let instance = state.ot.instance;
            let observe = state.coap()?.next_observe();

            return respond(
                instance,
                observer,
                code,
                Some(observe),
                content_format,
                payload,
            );
        }

        let request = RequestSlot::take(self.clone())?;

        {
            let mut ot = self.activate();
            let state = ot.state();
            let instance = state.ot.instance;
            let observe = state.coap()?.next_observe();

            let msg = response(
                instance,
                observer,
                code,
                Some(observe),
                content_format,
                payload,
            )?;
            let info = message_info(Some(&observer.local), &observer.peer);

            // Sent like a request, so that the acknowledgement (or reset) comes back
            msg.send(|msg| unsafe {
                otCoapSendRequestWithParameters(
                    instance,
                    msg,
                    &info,
                    Some(RequestSlot::plat_c_response),
                    request.context(),
                    ptr::null(),
                )
            })?;
        }

        trace!(
            "Transmitted CoAP notification {} to {}",
            code,
            observer.peer
        );

        request.recv(&mut []).await.map(|_| ())
    }
}

/// A resource of the CoAP server: the requests for one URI path.
///
/// Requests for URI paths without a resource get the response 4.04 (Not Found) from
/// OpenThread.
pub struct CoapResource<'a> {
    /// The OpenThread stack that the resource is associated with.
    ot: OpenThread<'a>,
    /// The slot in the OpenThread stack's CoAP resource array that this resource occupies.
    slot: usize,
}

impl<'a> CoapResource<'a> {
    /// Add a resource at `uri_path`, e.g. `sensors/temp`. A leading `/` is ignored.
    pub fn register(ot: OpenThread<'a>, uri_path: &str) -> Result<Self, OtError> {
        let uri_path = uri_path_buf(uri_path)?;

        let slot = {
            let mut active_ot = ot.activate();
            let state = active_ot.state();
            let instance = state.ot.instance;
            let coap = state.coap()?;

            let slot = coap
                .resources
                .iter()
                .position(|resource| !resource.taken)
                .ok_or(OtError::new(otError_OT_ERROR_NO_BUFS))?;

            let resource = &mut coap.resources[slot];
            resource.taken = true;
            resource.rx.reset();
            resource.last_confirmable = None;
            resource.uri_path = uri_path;
            resource.ot_resource = otCoapResource {
                mUriPath: resource.uri_path.as_ptr() as *const c_char,
                mHandler: Some(Self::plat_c_request),
                mContext: slot as *mut c_void,
                mNext: ptr::null_mut(),
            };

            unsafe { otCoapAddResource(instance, &mut resource.ot_resource) };

            slot
        };

        info!("Registered CoAP resource {}", uri_path_str(&uri_path));

        Ok(Self { ot, slot })
    }

    /// Wait for the next request, and copy its payload into `buf`.
    ///
    /// Returns the request and the length of its payload.
    ///
    /// Fails with `OT_ERROR_NO_BUFS` if the payload is longer than `buf`: `buf` then holds
    /// the first `buf.len()` bytes of it, and the client gets the response 4.13 (Request
    /// Entity Too Large).
    ///
    /// NOTE:
    /// It is not advised to call this method concurrently from multiple async tasks
    /// because it uses a single waker registration. Thus, while the method will not panic,
    /// the tasks will fight with each other by each re-registering its own waker, thus keeping the CPU constantly busy.
    pub async fn recv(&self, buf: &mut [u8]) -> Result<(CoapRequest, usize), OtError> {
        poll_fn(move |cx| {
            let mut ot = self.ot.activate();
            let state = ot.state();
            let instance = state.ot.instance;
            let coap = state.coap()?;

            let Poll::Ready(message) = coap.poll_request(self.slot, cx) else {
                return Poll::Pending;
            };

            let request = CoapRequest::from_meta(coap.rx_queue.meta(&message));
            let len = coap.rx_queue.read(&message, buf);
            let payload_len = message.payload_len;

            coap.rx_queue.remove(&message);

            if len < payload_len {
                debug!(
                    "Truncated RX CoAP request of {} bytes to the {} bytes of the buffer",
                    payload_len, len
                );

                // No error responses to group requests
                if !request.local.ip().is_multicast() {
                    if let Err(err) = respond(
                        instance,
                        &request,
                        CoapCode::REQUEST_ENTITY_TOO_LARGE,
                        None,
                        None,
                        &[],
                    ) {
                        warn!("Failed to respond to a truncated CoAP request: {}", err);
                    }
                }

                return Poll::Ready(Err(OtError::new(otError_OT_ERROR_NO_BUFS)));
            }

            trace!(
                "Received CoAP request {}: {}",
                request.code,
                Bytes(&buf[..len])
            );

            Poll::Ready(Ok((request, len)))
        })
        .await
    }

    extern "C" fn plat_c_request(
        context: *mut c_void,
        msg: *mut otMessage,
        msg_info: *const otMessageInfo,
    ) {
        let slot = context as usize;

        let mut ot = OtContext::callback(ptr::null());
        let state = ot.state();
        let instance = state.ot.instance;
        let Ok(coap) = state.coap() else {
            // There are no resources without the CoAP state
            unreachable!();
        };

        if let Err(err) = coap.receive_request(instance, slot, msg, unsafe { &*msg_info }) {
            warn!("Failed to process a CoAP request: {}", err);
        }
    }
}

impl Drop for CoapResource<'_> {
    fn drop(&mut self) {
        let mut ot = self.ot.activate();
        let instance = ot.state().ot.instance;
        let coap = unwrap!(ot.state().coap());

        let resource = &mut coap.resources[self.slot];
        unsafe { otCoapRemoveResource(instance, &mut resource.ot_resource) };
        resource.taken = false;

        coap.rx_queue.remove_all(self.slot);
    }
}

/// A subscription to a resource of a CoAP server, see [`OpenThread::coap_observe`].
///
/// Dropping it ends the subscription: it sends the server a GET request with the Observe
/// option 1 (deregister).
#[cfg(feature = "coap-observe")]
pub struct CoapObserve<'a> {
    request: RequestSlot<'a>,
}

#[cfg(feature = "coap-observe")]
impl CoapObserve<'_> {
    /// Wait for the next response of the subscription: the first response, then a
    /// notification each time the resource changes. Copy its payload into `buf`.
    ///
    /// Returns the response and the length of its payload. When the queue of received
    /// messages is full, older notifications are dropped first.
    ///
    /// A response without the Observe option ends the subscription: the server does not
    /// (or no longer) send notifications. After it, this method fails with
    /// `OT_ERROR_ABORT`, as it does when the server rejects a notification with a reset.
    ///
    /// Fails with `OT_ERROR_NO_BUFS` if the payload is longer than `buf`: `buf` then holds
    /// the first `buf.len()` bytes of it.
    pub async fn recv(&self, buf: &mut [u8]) -> Result<(CoapResponse, usize), OtError> {
        self.request.recv(buf).await
    }
}

#[cfg(feature = "coap-observe")]
impl Drop for CoapObserve<'_> {
    fn drop(&mut self) {
        let mut ot = self.request.ot.activate();
        let state = ot.state();
        let instance = state.ot.instance;

        let Some(subscription) = unwrap!(state.coap()).requests[self.request.slot]
            .subscription
            .take()
        else {
            return;
        };

        // OpenThread ends the subscription with the matching token too
        let result = new_message(
            instance,
            CoapType::Confirmable,
            CoapCode::GET,
            Some(&subscription.token),
        )
        .and_then(|msg| {
            append_options(&msg, Some(1), Some(&subscription.uri_path), None)?;

            let info = message_info(None, &subscription.server);

            msg.send(|msg| unsafe {
                otCoapSendRequestWithParameters(
                    instance,
                    msg,
                    &info,
                    None,
                    ptr::null_mut(),
                    ptr::null(),
                )
            })
        });

        if let Err(err) = result {
            warn!("Failed to end the CoAP subscription: {}", err);
        }
    }
}

/// The resources (data) that is necessary for the OpenThread stack to operate with CoAP.
///
/// A separate type so that it can be allocated outside of the OpenThread futures,
/// thus avoiding expensive mem-moves.
///
/// Can also be statically-allocated.
///
/// - `COAP_RESOURCES`: How many [`CoapResource`]s can exist at the same time.
/// - `COAP_REQUESTS`: How many requests ([`OpenThread::coap_request`]) and subscriptions
///   ([`CoapObserve`]) can be pending at the same time.
/// - `COAP_RX_SZ`: The size of the buffer that holds the received requests and responses
///   waiting to be read, in bytes, shared by all. A message takes the length of its
///   payload plus 59 bytes. A request that does not fit is rejected with the response
///   5.03 (Service Unavailable), or 4.13 (Request Entity Too Large) if it would not fit
///   even in the empty buffer.
pub struct OtCoapResources<
    const COAP_RESOURCES: usize = 4,
    const COAP_REQUESTS: usize = 2,
    const COAP_RX_SZ: usize = 1500,
> {
    /// The resources that are available for use.
    resources: MaybeUninit<[CoapResourceCtx; COAP_RESOURCES]>,
    /// The request slots that are available for use.
    requests: MaybeUninit<[CoapRequestCtx; COAP_REQUESTS]>,
    /// The buffer of the received requests and responses.
    rx_buf: MaybeUninit<[u8; COAP_RX_SZ]>,
    /// The state of the OpenThread stack, from Rust POV.
    state: MaybeUninit<RefCell<OtCoapState<'static>>>,
}

impl<const COAP_RESOURCES: usize, const COAP_REQUESTS: usize, const COAP_RX_SZ: usize>
    OtCoapResources<COAP_RESOURCES, COAP_REQUESTS, COAP_RX_SZ>
{
    #[allow(clippy::declare_interior_mutable_const)]
    const INIT_RESOURCE: CoapResourceCtx = CoapResourceCtx::new();
    #[allow(clippy::declare_interior_mutable_const)]
    const INIT_REQUEST: CoapRequestCtx = CoapRequestCtx::new();

    /// Create a new `OtCoapResources` instance.
    pub const fn new() -> Self {
        Self {
            resources: MaybeUninit::uninit(),
            requests: MaybeUninit::uninit(),
            rx_buf: MaybeUninit::uninit(),
            state: MaybeUninit::uninit(),
        }
    }

    /// Initialize the resources, as they start their life as `MaybeUninit` so as to avoid mem-moves.
    ///
    /// Returns:
    /// - A reference to a `RefCell<OtCoapState>` value that represents the initialized OpenThread CoAP state.
    pub(crate) fn init(&mut self) -> &RefCell<OtCoapState<'static>> {
        self.resources.write([Self::INIT_RESOURCE; COAP_RESOURCES]);
        self.requests.write([Self::INIT_REQUEST; COAP_REQUESTS]);
        self.rx_buf.write([0; COAP_RX_SZ]);

        let resources = unsafe { self.resources.assume_init_mut() };
        let resources = unsafe {
            core::mem::transmute::<
                &mut [CoapResourceCtx; COAP_RESOURCES],
                &'static mut [CoapResourceCtx; COAP_RESOURCES],
            >(resources)
        };

        let requests = unsafe { self.requests.assume_init_mut() };
        let requests = unsafe {
            core::mem::transmute::<
                &mut [CoapRequestCtx; COAP_REQUESTS],
                &'static mut [CoapRequestCtx; COAP_REQUESTS],
            >(requests)
        };

        let rx_buf = unsafe { self.rx_buf.assume_init_mut() };
        let rx_buf = unsafe {
            core::mem::transmute::<&mut [u8; COAP_RX_SZ], &'static mut [u8; COAP_RX_SZ]>(rx_buf)
        };

        self.state.write(RefCell::new(OtCoapState {
            resources,
            requests,
            rx_queue: RxQueue::new(rx_buf, RX_META_LEN),
            #[cfg(feature = "coap-observe")]
            next_observe: 0,
        }));

        info!("OpenThread CoAP resources initialized");

        unsafe { self.state.assume_init_mut() }
    }
}

impl<const COAP_RESOURCES: usize, const COAP_REQUESTS: usize, const COAP_RX_SZ: usize> Default
    for OtCoapResources<COAP_RESOURCES, COAP_REQUESTS, COAP_RX_SZ>
{
    fn default() -> Self {
        Self::new()
    }
}

/// The CoAP state of the OpenThread stack, from Rust POV.
///
/// This data lives behind a `RefCell` and is mutably borrowed each time
/// the OpenThread stack is activated, by creating an `OtContext` instance.
pub(crate) struct OtCoapState<'a> {
    /// The resources that are available for use.
    resources: &'a mut [CoapResourceCtx],
    /// The request slots that are available for use.
    requests: &'a mut [CoapRequestCtx],
    /// The received requests and responses. The slot of a request is its resource; the slot
    /// of a response is the number of resources plus its request slot.
    rx_queue: RxQueue<'a>,
    /// The value of the Observe option of the next notification.
    #[cfg(feature = "coap-observe")]
    next_observe: u32,
}

impl OtCoapState<'_> {
    /// The value of the Observe option of the next notification: 24 bits, increasing.
    #[cfg(feature = "coap-observe")]
    fn next_observe(&mut self) -> u32 {
        let observe = self.next_observe;
        self.next_observe = (observe + 1) & 0xff_ffff;

        observe
    }

    /// Poll for the oldest request of resource `slot`, registering the waker if there is none.
    fn poll_request(&mut self, slot: usize, cx: &mut Context<'_>) -> Poll<RxMessage> {
        loop {
            if let Some(message) = self.rx_queue.oldest(slot) {
                break Poll::Ready(message);
            }

            // A signal left from a request that is read already: poll again, to register the waker
            if self.resources[slot].rx.poll_wait(cx).is_pending() {
                break Poll::Pending;
            }
        }
    }

    /// Poll for the oldest response of request `slot`, or for the end of the request,
    /// registering the waker if there is neither.
    fn poll_response(
        &mut self,
        slot: usize,
        cx: &mut Context<'_>,
    ) -> Poll<Result<RxMessage, OtError>> {
        let queue_slot = self.resources.len() + slot;

        loop {
            if let Some(message) = self.rx_queue.oldest(queue_slot) {
                break Poll::Ready(Ok(message));
            }

            if let Some(err) = self.requests[slot].end {
                break Poll::Ready(Err(err));
            }

            // A signal left from a response that is read already: poll again, to register the waker
            if self.requests[slot].rx.poll_wait(cx).is_pending() {
                break Poll::Pending;
            }
        }
    }

    /// Queue the request `msg`, received with `msg_info`, for resource `slot`, and
    /// acknowledge it if it is confirmable. Reject it if it does not fit.
    fn receive_request(
        &mut self,
        instance: *mut otInstance,
        slot: usize,
        msg: *const otMessage,
        msg_info: &otMessageInfo,
    ) -> Result<(), OtError> {
        let confirmable =
            CoapType::from_raw(unsafe { otCoapMessageGetType(msg) }) == CoapType::Confirmable;
        let message_id = unsafe { otCoapMessageGetMessageId(msg) };
        let peer = to_sock_addr(&msg_info.mPeerAddr, msg_info.mPeerPort, 0);

        // The empty acknowledgement is not kept by OpenThread, so the client sends the
        // request again if it got lost
        if confirmable && self.resources[slot].last_confirmable == Some((peer, message_id)) {
            debug!("Acknowledging a duplicate CoAP request again");

            return send_empty_ack(instance, msg_info, message_id);
        }

        let offset = unsafe { otMessageGetOffset(msg) } as usize;
        let payload_len = unsafe { otMessageGetLength(msg) } as usize - offset;
        let len = self.rx_queue.message_len(payload_len);

        if len > self.rx_queue.free() {
            let code = if len > self.rx_queue.capacity() {
                CoapCode::REQUEST_ENTITY_TOO_LARGE
            } else {
                CoapCode::SERVICE_UNAVAILABLE
            };

            warn!(
                "Rejecting RX CoAP request of {} bytes with {}, no room in the RX buffer",
                payload_len, code
            );

            // No error responses to group requests
            if Ipv6Addr::from(unsafe { msg_info.mSockAddr.mFields.m8 }).is_multicast() {
                return Ok(());
            }

            return send_header_response(instance, msg, msg_info, code);
        }

        self.rx_queue
            .push(slot, msg, offset, |meta| write_meta(meta, msg, msg_info));

        let resource = &mut self.resources[slot];
        resource.rx.signal(());

        if confirmable {
            resource.last_confirmable = Some((peer, message_id));

            send_empty_ack(instance, msg_info, message_id)?;
        }

        Ok(())
    }

    /// Queue the response `msg`, received with `msg_info`, for request `slot` with
    /// `generation`, or end the request with `result`.
    fn receive_response(
        &mut self,
        slot: usize,
        generation: u16,
        msg: *const otMessage,
        msg_info: *const otMessageInfo,
        result: otError,
    ) {
        let queue_slot = self.resources.len() + slot;
        let request = &mut self.requests[slot];

        if !request.taken || request.generation != generation {
            trace!("Dropping RX CoAP response of a request that is gone");
            return;
        }

        if result != otError_OT_ERROR_NONE {
            request.end = Some(OtError::new(result));
            request.rx.signal(());
            return;
        }

        if msg.is_null() {
            // The subscription was ended by its own GET with the Observe option 1
            request.end = Some(OtError::new(otError_OT_ERROR_ABORT));
            request.rx.signal(());
            return;
        }

        let observe = read_uint_option(msg, otCoapOptionType_OT_COAP_OPTION_OBSERVE);
        let subscribed = request.subscribed();

        let offset = unsafe { otMessageGetOffset(msg) } as usize;
        let payload_len = unsafe { otMessageGetLength(msg) } as usize - offset;
        let len = self.rx_queue.message_len(payload_len);

        // Older notifications go first: the new one is more recent
        while self.rx_queue.free() < len {
            let Some(older) = self.rx_queue.oldest(queue_slot) else {
                break;
            };

            self.rx_queue.remove(&older);
        }

        let request = &mut self.requests[slot];

        if self.rx_queue.free() < len {
            warn!(
                "Dropping RX CoAP response of {} bytes, RX buffer full",
                payload_len
            );

            if !subscribed {
                request.end = Some(OtError::new(otError_OT_ERROR_NO_BUFS));
            }
        } else {
            self.rx_queue.push(queue_slot, msg, offset, |meta| {
                write_meta(meta, msg, unsafe { &*msg_info })
            });
        }

        if subscribed && observe.is_none() {
            // OpenThread has ended the subscription
            request.end = Some(OtError::new(otError_OT_ERROR_ABORT));
        }

        request.rx.signal(());
    }
}

/// The internal data associated with each `CoapResource` instance.
pub(crate) struct CoapResourceCtx {
    /// Whether the data (slot) is taken by a `CoapResource` instance or not.
    taken: bool,
    /// The OpenThread native resource.
    ot_resource: otCoapResource,
    /// The URI path of the resource, NUL-terminated.
    uri_path: UriPath,
    /// The signal that is triggered when a request is queued.
    rx: Signal<()>,
    /// The client and message ID of the last confirmable request, to recognize it if it
    /// comes again.
    last_confirmable: Option<(SocketAddrV6, u16)>,
}

impl CoapResourceCtx {
    /// Create a new `CoapResourceCtx` instance.
    pub(crate) const fn new() -> Self {
        Self {
            taken: false,
            ot_resource: otCoapResource {
                mUriPath: ptr::null(),
                mHandler: None,
                mContext: ptr::null_mut(),
                mNext: ptr::null_mut(),
            },
            uri_path: [0; COAP_MAX_URI_LEN + 1],
            rx: Signal::new(),
            last_confirmable: None,
        }
    }
}

/// The internal data of each request slot.
pub(crate) struct CoapRequestCtx {
    /// Whether the slot is taken by a request.
    taken: bool,
    /// Incremented each time the slot is taken, so that the responses of a previous
    /// request, which OpenThread may still deliver, are recognized.
    generation: u16,
    /// The signal that is triggered when a response is queued, or the request ends.
    rx: Signal<()>,
    /// Why the request ended, if it did.
    end: Option<OtError>,
    /// What ending the subscription needs, if the request is a subscription.
    #[cfg(feature = "coap-observe")]
    subscription: Option<Subscription>,
}

impl CoapRequestCtx {
    /// Create a new `CoapRequestCtx` instance.
    pub(crate) const fn new() -> Self {
        Self {
            taken: false,
            generation: 0,
            rx: Signal::new(),
            end: None,
            #[cfg(feature = "coap-observe")]
            subscription: None,
        }
    }

    /// Whether the request is a subscription.
    #[cfg(feature = "coap-observe")]
    fn subscribed(&self) -> bool {
        self.subscription.is_some()
    }

    /// Whether the request is a subscription.
    #[cfg(not(feature = "coap-observe"))]
    fn subscribed(&self) -> bool {
        false
    }
}

/// What ending a subscription needs: the request that ends it repeats the token and the
/// URI path of the request that started it.
#[cfg(feature = "coap-observe")]
struct Subscription {
    /// The address of the server.
    server: SocketAddrV6,
    /// The token of the subscription.
    token: heapless::Vec<u8, COAP_MAX_TOKEN_LEN>,
    /// The URI path of the resource, NUL-terminated.
    uri_path: UriPath,
}

/// A taken request slot, released on drop.
struct RequestSlot<'a> {
    /// The OpenThread stack that the request is associated with.
    ot: OpenThread<'a>,
    /// The slot.
    slot: usize,
    /// The generation of the slot, see [`CoapRequestCtx::generation`].
    generation: u16,
}

impl<'a> RequestSlot<'a> {
    /// Take a free request slot.
    fn take(ot: OpenThread<'a>) -> Result<Self, OtError> {
        let (slot, generation) = {
            let mut active_ot = ot.activate();
            let coap = active_ot.state().coap()?;

            let slot = coap
                .requests
                .iter()
                .position(|request| !request.taken)
                .ok_or(OtError::new(otError_OT_ERROR_NO_BUFS))?;

            let request = &mut coap.requests[slot];
            request.taken = true;
            request.generation = request.generation.wrapping_add(1);
            request.rx.reset();
            request.end = None;

            (slot, request.generation)
        };

        Ok(Self {
            ot,
            slot,
            generation,
        })
    }

    /// The context of the response handler: the slot, and its generation.
    fn context(&self) -> *mut c_void {
        (self.slot | (self.generation as usize) << 16) as *mut c_void
    }

    /// Wait for the next response, and copy its payload into `buf`.
    async fn recv(&self, buf: &mut [u8]) -> Result<(CoapResponse, usize), OtError> {
        poll_fn(move |cx| {
            let mut ot = self.ot.activate();
            let coap = ot.state().coap()?;

            let message = match coap.poll_response(self.slot, cx) {
                Poll::Ready(Ok(message)) => message,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Pending => return Poll::Pending,
            };

            let response = CoapResponse::from_meta(coap.rx_queue.meta(&message));
            let len = coap.rx_queue.read(&message, buf);
            let payload_len = message.payload_len;

            coap.rx_queue.remove(&message);

            if len < payload_len {
                debug!(
                    "Truncated RX CoAP response of {} bytes to the {} bytes of the buffer",
                    payload_len, len
                );

                return Poll::Ready(Err(OtError::new(otError_OT_ERROR_NO_BUFS)));
            }

            trace!(
                "Received CoAP response {}: {}",
                response.code,
                Bytes(&buf[..len])
            );

            Poll::Ready(Ok((response, len)))
        })
        .await
    }

    extern "C" fn plat_c_response(
        context: *mut c_void,
        msg: *mut otMessage,
        msg_info: *const otMessageInfo,
        result: otError,
    ) {
        let context = context as usize;
        let slot = context & 0xffff;
        let generation = (context >> 16) as u16;

        let mut ot = OtContext::callback(ptr::null());
        let Ok(coap) = ot.state().coap() else {
            // There are no requests without the CoAP state
            unreachable!();
        };

        coap.receive_response(slot, generation, msg, msg_info, result);
    }
}

impl Drop for RequestSlot<'_> {
    fn drop(&mut self) {
        let mut ot = self.ot.activate();
        let coap = unwrap!(ot.state().coap());

        let request = &mut coap.requests[self.slot];
        request.taken = false;

        #[cfg(feature = "coap-observe")]
        {
            request.subscription = None;
        }

        let queue_slot = coap.resources.len() + self.slot;
        coap.rx_queue.remove_all(queue_slot);
    }
}

/// A URI path, NUL-terminated.
type UriPath = [u8; COAP_MAX_URI_LEN + 1];

/// The NUL-terminated `uri_path`, without a leading `/`.
///
/// Fails with `OT_ERROR_INVALID_ARGS` if it is longer than [`COAP_MAX_URI_LEN`] or has a
/// NUL byte.
fn uri_path_buf(uri_path: &str) -> Result<UriPath, OtError> {
    let uri_path = uri_path.strip_prefix('/').unwrap_or(uri_path);

    if uri_path.len() > COAP_MAX_URI_LEN || uri_path.as_bytes().contains(&0) {
        Err(OtError::new(otError_OT_ERROR_INVALID_ARGS))?;
    }

    let mut buf = [0; COAP_MAX_URI_LEN + 1];
    buf[..uri_path.len()].copy_from_slice(uri_path.as_bytes());

    Ok(buf)
}

/// The NUL-terminated `uri_path` as a string, for the logs.
fn uri_path_str(uri_path: &UriPath) -> &str {
    let len = uri_path
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(uri_path.len());

    core::str::from_utf8(&uri_path[..len]).unwrap_or("?")
}

/// A new CoAP message of `coap_type` and `code`, with `token` or a new random one.
fn new_message(
    instance: *mut otInstance,
    coap_type: CoapType,
    code: CoapCode,
    token: Option<&[u8]>,
) -> Result<Message, OtError> {
    let msg = Message::new(unsafe { otCoapNewMessage(instance, ptr::null()) })?;

    unsafe { otCoapMessageInit(msg.as_ptr(), coap_type.as_raw(), code.as_raw()) };

    match token {
        Some(token) => {
            ot!(unsafe { otCoapMessageSetToken(msg.as_ptr(), token.as_ptr(), token.len() as u8) })?
        }
        None => unsafe {
            otCoapMessageGenerateToken(msg.as_ptr(), OT_COAP_DEFAULT_TOKEN_LENGTH as u8)
        },
    }

    Ok(msg)
}

/// Append the options to the CoAP message `msg`: the Observe option `observe`, the URI path
/// `uri_path` and the Content-Format option `content_format`, each if any.
fn append_options(
    msg: &Message,
    observe: Option<u32>,
    uri_path: Option<&UriPath>,
    content_format: Option<CoapContentFormat>,
) -> Result<(), OtError> {
    // In the order of their numbers: Observe (6), Uri-Path (11), Content-Format (12)

    if let Some(observe) = observe {
        ot!(unsafe { otCoapMessageAppendObserveOption(msg.as_ptr(), observe) })?;
    }

    if let Some(uri_path) = uri_path {
        ot!(unsafe {
            otCoapMessageAppendUriPathOptions(msg.as_ptr(), uri_path.as_ptr() as *const c_char)
        })?;
    }

    if let Some(content_format) = content_format {
        ot!(unsafe {
            otCoapMessageAppendUintOption(
                msg.as_ptr(),
                otCoapOptionType_OT_COAP_OPTION_CONTENT_FORMAT as u16,
                content_format.0 as u32,
            )
        })?;
    }

    Ok(())
}

/// Append `payload`, if not empty, to the CoAP message `msg`.
fn append_payload(msg: &Message, payload: &[u8]) -> Result<(), OtError> {
    if !payload.is_empty() {
        ot!(unsafe { otCoapMessageSetPayloadMarker(msg.as_ptr()) })?;
        msg.append(payload)?;
    }

    Ok(())
}

/// Send `code`, `content_format` and `payload` to the client of `request`, with the Observe
/// option `observe` if any, in a separate response of the type of the request.
fn respond(
    instance: *mut otInstance,
    request: &CoapRequest,
    code: CoapCode,
    observe: Option<u32>,
    content_format: Option<CoapContentFormat>,
    payload: &[u8],
) -> Result<(), OtError> {
    let msg = response(instance, request, code, observe, content_format, payload)?;

    // OpenThread picks the source address if `local` is a multicast address
    let info = message_info(Some(&request.local), &request.peer);

    msg.send(|msg| unsafe { otCoapSendResponseWithParameters(instance, msg, &info, ptr::null()) })
}

/// A separate response to `request`, of its type: `code`, `content_format` and `payload`,
/// with the Observe option `observe` if any.
fn response(
    instance: *mut otInstance,
    request: &CoapRequest,
    code: CoapCode,
    observe: Option<u32>,
    content_format: Option<CoapContentFormat>,
    payload: &[u8],
) -> Result<Message, OtError> {
    let msg = new_message(instance, request.coap_type, code, Some(&request.token))?;

    append_options(&msg, observe, None, content_format)?;
    append_payload(&msg, payload)?;

    Ok(msg)
}

/// Answer the request `msg`, received with `msg_info`, with `code` and no payload: in the
/// acknowledgement of a confirmable request, else in a non-confirmable response.
fn send_header_response(
    instance: *mut otInstance,
    msg: *const otMessage,
    msg_info: &otMessageInfo,
    code: CoapCode,
) -> Result<(), OtError> {
    let coap_type = match CoapType::from_raw(unsafe { otCoapMessageGetType(msg) }) {
        CoapType::Confirmable => CoapType::Acknowledgment,
        _ => CoapType::NonConfirmable,
    };

    let response = Message::new(unsafe { otCoapNewMessage(instance, ptr::null()) })?;

    ot!(unsafe {
        otCoapMessageInitResponse(response.as_ptr(), msg, coap_type.as_raw(), code.as_raw())
    })?;

    response.send(|response| unsafe {
        otCoapSendResponseWithParameters(instance, response, msg_info, ptr::null())
    })
}

/// Acknowledge the confirmable request with `message_id`, received with `msg_info`, with an
/// empty acknowledgement.
///
/// Sent as a plain UDP datagram: OpenThread's CoAP API puts the token of the request into
/// every response, and an empty message has none.
fn send_empty_ack(
    instance: *mut otInstance,
    msg_info: &otMessageInfo,
    message_id: u16,
) -> Result<(), OtError> {
    let msg = Message::new(unsafe { otUdpNewMessage(instance, ptr::null()) })?;

    msg.append(&EMPTY_ACK_START)?;
    msg.append(&message_id.to_be_bytes())?;

    let mut info = otMessageInfo {
        mSockAddr: msg_info.mSockAddr,
        mSockPort: msg_info.mSockPort,
        mPeerAddr: msg_info.mPeerAddr,
        mPeerPort: msg_info.mPeerPort,
        ..Default::default()
    };

    msg.send(|msg| unsafe { otUdpSendDatagram(instance, msg, &mut info) })
}

/// The message info for sending from `local`, or from an address that OpenThread picks,
/// to `peer`.
fn message_info(local: Option<&SocketAddrV6>, peer: &SocketAddrV6) -> otMessageInfo {
    let mut info = otMessageInfo::default();

    if let Some(local) = local {
        let local = to_ot_addr(local);

        info.mSockAddr = local.mAddress;
        info.mSockPort = local.mPort;
    }

    let peer = to_ot_addr(peer);

    info.mPeerAddr = peer.mAddress;
    info.mPeerPort = peer.mPort;

    info
}

/// Write the metadata of the CoAP message `msg`, received with `msg_info`, into `meta`.
fn write_meta(meta: &mut [u8], msg: *const otMessage, msg_info: &otMessageInfo) {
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

    meta[RX_TYPE_OFFSET] = unsafe { otCoapMessageGetType(msg) } as u8;
    meta[RX_CODE_OFFSET] = unsafe { otCoapMessageGetCode(msg) } as u8;

    let token = message_token(msg);
    meta[RX_TOKEN_LEN_OFFSET] = token.len() as u8;
    meta[RX_TOKEN_OFFSET..][..token.len()].copy_from_slice(&token);

    for (offset, option) in [
        (RX_OBSERVE_OFFSET, otCoapOptionType_OT_COAP_OPTION_OBSERVE),
        (
            RX_CONTENT_FORMAT_OFFSET,
            otCoapOptionType_OT_COAP_OPTION_CONTENT_FORMAT,
        ),
    ] {
        write_u32(
            meta,
            offset,
            read_uint_option(msg, option).unwrap_or(NO_OPTION),
        );
    }
}

/// The option at `offset` of the metadata `meta`, if the message has it.
fn read_option(meta: &[u8], offset: usize) -> Option<u32> {
    let value = read_u32(meta, offset);

    (value != NO_OPTION).then_some(value)
}

/// The token of the CoAP message `msg`.
fn message_token(msg: *const otMessage) -> heapless::Vec<u8, COAP_MAX_TOKEN_LEN> {
    let len = (unsafe { otCoapMessageGetTokenLength(msg) } as usize).min(COAP_MAX_TOKEN_LEN);
    let mut token = heapless::Vec::new();

    if len > 0 {
        let _ = token.extend_from_slice(unsafe {
            core::slice::from_raw_parts(otCoapMessageGetToken(msg), len)
        });
    }

    token
}

/// The value of the unsigned integer option `option` of the CoAP message `msg`, if it has
/// one.
fn read_uint_option(msg: *const otMessage, option: otCoapOptionType) -> Option<u32> {
    let mut iterator = otCoapOptionIterator::default();

    if unsafe { otCoapOptionIteratorInit(&mut iterator, msg) } != otError_OT_ERROR_NONE {
        return None;
    }

    let option =
        unsafe { otCoapOptionIteratorGetFirstOptionMatching(&mut iterator, option as u16) };

    if option.is_null() {
        return None;
    }

    let mut value = 0;

    (unsafe { otCoapOptionIteratorGetOptionUintValue(&mut iterator, &mut value) }
        == otError_OT_ERROR_NONE)
        .then_some(value as u32)
}

/// Write `value` at `offset` of `buf`.
fn write_u32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..][..size_of::<u32>()].copy_from_slice(&value.to_ne_bytes());
}

/// Read the value at `offset` of `buf`.
fn read_u32(buf: &[u8], offset: usize) -> u32 {
    let mut value = [0; size_of::<u32>()];
    value.copy_from_slice(&buf[offset..][..size_of::<u32>()]);

    u32::from_ne_bytes(value)
}
