# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]
* Breaking: `embassy-sync` 0.9, so `SharedRamSettings` takes a raw mutex that implements `ScopedRawMutex` and `ConstInit` from `mutex-traits`
* Breaking: `OpenThread::new_with` with an `OtOptions` replaces `new_with_udp`, `new_with_srp` and `new_with_udp_srp`
* New: native TCP sockets with the `tcp` feature: `TcpSocket`, `TcpListener` and `OtTcpResources`; `TcpSocket` and `&TcpSocket` implement `embedded-io-async`'s `Read` and `Write`
* New: `OtError` implements `embedded-io-async`'s `Error`; `embedded-io-async` is no longer an optional dependency
* Fix: a `UdpSocket` dropped a packet that arrived before the previous one was read (#134)
  * Breaking: `OtUdpResources`'s `UDP_RX_SZ` is now one receive buffer that queues the packets of all sockets (default 3000 bytes)
* Breaking: `UdpSocket::recv` fails with `NO_BUFS` for a packet longer than the buffer, rather than truncating it silently
* Fix: `OpenThread::rx` (and so `enet`) dropped an IPv6 packet that came in a burst, before the reader could take the previous one
* Fix: `OpenThread::rx` also received what OpenThread handles itself: MLE, packets for its own sockets, the echo requests it answers
* New: `msg-bufs-*` features (from `openthread-sys`) for the size of OpenThread's message pool (128 buffers without one, as before)
* New: a CoAP server and client with the `coap` feature: `CoapResource`, `OpenThread::coap_request`, `OpenThread::coap_respond` and `OtCoapResources`; subscriptions (`CoapObserve`) and notifications (`OpenThread::coap_notify`) with the `coap-observe` feature
* Fix: `UdpSocket::send` leaked the message when sending failed

## [0.5.0] - 2026-11-27
* Breaking: the `mbedtls-rs-sys` feature uses mbedtls-rs-sys v0.4
* Update MSRV to 1.88, which `heapless` 0.9.4 needs
* New: `OpenThread::discover`, an MLE Discovery scan whose results carry the network name and the extended PAN ID
* Breaking: the `Radio` and `Settings` traits and their types are in the new `openthread-driver` crate, which `openthread` re-exports. Radio drivers can depend on it alone
* Breaking: `Radio` is a radio that does the time-critical part of the MAC itself:
  * `MacCapabilities` and `RadioCaps::mac` are gone
  * `receive` is now `next_event`, which returns a `RadioEvent`
  * The ACK buffer of `transmit` is required
  * `RadioErrorKind` is `ChannelAccessFailure`, `NoAck` or `Other`
  * `RadioCaps`, `Config`, `SrcMatchConfig`, `PsduRxInfo`, `PsduTxInfo` and `CslConfig` are `#[non_exhaustive]`; `PsduRxInfo::new` and `PsduTxInfo::new` are new
* Breaking: remove `NrfRadio`, `ProxyRadio` and `MacRadio`, and the `embassy-nrf` feature; the nRF radio is `NrfRadio` in the new `openthread-driver-nrf` crate
* Breaking: `EspRadio` is in the new `openthread-driver-esp` crate, and the `esp-radio` feature is gone
* Fix: `SpinelRadio` turned the receiver on when asked for the next frame, also between the receive windows of a CSL child
* `MacRadio`: secured enhanced ACKs (with a CSL IE) for 802.15.4-2015 frames, and Frame Pending on data frames too; the CSL scenarios run in the simulated itests (#126)
* Fix: a CSL child did not resync its parent with a data poll after a retransmitted frame, as OpenThread never saw its retransmissions flagged as such (#126)
* Thread diagnostics: `ActiveDatasetDiag` gains `active_timestamp`; new `OpenThread::pending_dataset_diag` (pending timestamp and delay timer) (#126)
* Breaking: CSL (Thread 1.2 Synchronized Sleepy End Device) support (#122):
  * New CSL and enhanced ACKs APIs
  * `Radio` trait: new defaulted CSL and enhanced ACK methods; a radio advertising `Capabilities::RECEIVE_TIMING` **must** implement them
  * `otPlatRadioGetNow` and the microsecond alarm run on the radio clock when the radio has one
  * `Radio::transmit` takes the PSDU mutably now plus a `PsduTxInfo` extra struct
  * `PsduMeta` renamed to `PsduRxInfo`
  * CSL transmitter for FTDs: `PsduTxInfo` gains `tx_at_us` (handed to radios advertising `Capabilities::TRANSMIT_TIMING`; the glue times the frame itself for the others) and `max_csma_backoffs`
  * `PsduRxInfo` gains `acked_with_frame_pending`: the Frame Pending bit of the ACK the radio sent
  * `RadioCaps` gains `bus_speed` and `bus_latency_us`, for an FTD to hand frames for its CSL children to a remote radio early enough
  * `SpinelRadio`: CSL transmitter support (timed transmission in the RCP clock, MAC keys and frame counter handed to the RCP)
  * `OpenThread::new*` take the radio's capabilities (`&RadioCaps`): the user calls `Radio::init` before constructing, as OpenThread reads them only once, when constructed
* Fix: the radio runner kept just one pending radio command, which any later one replaced - or cancelled mid-way - so a transmission or energy scan could be lost, or cut short without OpenThread hearing about it (it then waited for it), and a CSL receive window could be skipped or cut short. Now replaced with a set of states the radio runner works through.
* Fix: with a radio that does not secure its own frames, a retried indirect frame (to a sleepy or CSL child) was secured with a null key, crashing the node
* Fix: `SpinelRadio` reported failed transmissions as successes, so OpenThread never retried or counted them
* Fix: `SpinelRadio` read the radio capabilities from the wrong property, and retuned the RCP to a frame's channel instead of returning to the receive channel after it
* Fix: a data poll in an 802.15.4-2015 frame (as a CSL child polls) was not recognized as acknowledged with Frame Pending, so the parent never answered it from its indirect queue
* Fix: a CSL child on a timed-receive radio kept its receiver on after its own transmissions, and indefinitely once CSL was turned off
* Fix: OpenThread never learned that a radio sleeps by itself when idle (`Capabilities::AUTO_SLEEP`): it read the radio capabilities before the radio was brought up
* `serial_bridge`: wait out the reboot an acknowledged `factoryreset` still has ahead of it before talking to the device
* Fix: OpenThread refcount underflow in the new_with_* constructors on drop (#123)

## [0.4.0] - 2026-09-14
* (Breaking) Update to `rand_core` 0.10; `OpenThread` now needs a CSPRNG
* Update MSRV to 1.85
* Remove the `portable-atomic` dependency

## [0.3.0] - 2026-08-20
* (Breaking) Changes to the Radio trait to fill in functionality gaps, fix bugs and bring more clarity (#109)
  * `PsduRxInfo` extended with an `lqi` field
  * API for fetching initial TX power (in dBm) and CCA energy detect threshold (in dBm)
  * `Cca` enum retired, as OpenThread is anyway unaware of the various ways of doing CCA (Carrier / EnergyDetect / both)
  * Explicit "receive on channel" and "sleep" APIs (the latter important for Sleepy End Devices)
* (Breaking) `MacRadio` is no longer automatically instantiated by the crate; instead, it is now expected that the user will explicitly wrap its native radio with it if it does not support all required `MacCapabilities`. Reason - `MacRadio` now takes a user-sizable `MacRadioResources` in its constructor fn (#109)
* (Breaking) `heap-int-65536` renamed to `heap-int-65528` as this is the ceiling of an internal heap OpenThread can support (#109)
* Implemented a configurable RX queue in `MacRadio`, which helps to not lose RX frames when wrapping and operating basic PHY-only radios like the NrfRadio (#109)
* Run upstream OpenThread timing and functional E2E tests against `openthread`-derived binaries, for testing `openthread`'s async plumbing and the Rust 802.15.4 drivers (#109)
  * New `tests` (crate `openthread-tests`) sub-project containing the test binaries exercised during E2E tests
  * The `xtask` sub-project CLI can now run the E2E tests
  * E2E tests exercised as part of the CI
* Wire OpenThread's callbacks for getting/setting current CCA threshold and current TX power with the drivers (#109)
* Safe CLI API - necessary for running the upstream OpenThread E2E functionality and timing tests with `openthread`-derived binaries (#109)
* Added features for enabling even more OpenThread functionality: `cli`, `anycast-locator`, `neighbor-discovery-agent`, `ip6-fragmentation`, `diagnostic`, `netdiag-client`, `reference-device` - necessary for passing functionality and timing E2E tests (#109)
* `NrfRadio`: convert the LQI energy reading into RSSI dBm according to nRF Product Specifications (#108)
* Fix FTD Routers silently dropping mesh-local unicasts (#106)
  * Report OpenThread's default receive sensitivity (-110 dBm) instead of 0 dBm as the noise floor for link-quality grading
* Advertise **Thread 1.4** instead of Thread 1.1 (#103)
  * The stack now reports Thread version 1.4. Note that Thread 1.3+ is the floor Matter-over-Thread expects; for a plain node (no Border Router, no TREL) the on-air/radio contract is unchanged past 1.2, so this is effectively a version bump plus a few benign internal behaviors (e.g. a more thorough parent search at attach).
  * CSL is deliberately **not** compiled in: both `OPENTHREAD_CONFIG_MAC_CSL_TRANSMITTER_ENABLE` (which otherwise defaults on at >= 1.2) and `OT_CSL_RECEIVER` are forced off. This keeps the radio-platform contract identical to 1.1 — no `EnableCsl` / `ReceiveAt` / `GetCslAccuracy` callbacks are referenced — so every existing `Radio` driver keeps working unchanged. Low-power CSL (SSED) remains a future opt-in.
  * HW-validated over an RCP: attach, SRP registration, and a `ping-stress` datapath sweep against a live Border Router.
* Alternate short address support (Thread 1.4 FTD) (#103)
  * Implements `otPlatRadioSetAlternateShortAddress`, which OpenThread calls during a child-to-router role transition so the node keeps receiving frames addressed to its previous RLOC16 for a short window (~8s). Surfaced as `Config::alt_short_addr`.
  * Honored by the software `MacRadio` filter, so radios with no MAC offload (e.g. `NrfRadio`) accept both the primary and alternate short address for free. `SpinelRadio` programs the RCP's alternate-short-address property, but only when the RCP advertises the `ALT_SHORT_ADDR` capability (stock RCPs without it fall back to the primary only). `EspRadio` does not yet honor it: `esp-radio` exposes no public multi-PAN / second-short-address API, so the alternate is dropped by the hardware filter for now. In all unsupported cases the alternate is a reliability optimization — peers relearn the new RLOC16 within the window and higher layers retransmit.
* New APIs for calling into OpenThread directly (#103)
  * `OpenThread::with_instance`: an `unsafe` escape hatch that runs a closure with the raw `*mut otInstance`, inside an active state scope, for calling OpenThread C APIs this crate does not yet wrap.
  * `OpenThread::become_router` (`ftd`): request an immediate router upgrade (`otThreadBecomeRouter`) instead of waiting for OpenThread's jittered automatic one. New std example `become_router` demonstrates it (and deterministically exercises the alternate-short-address transition).
* NRF52: Fix a corruption issue where Clang compiled the C code with `short-enums = false`, while bindgen generated bindings with `short-enums = true` (#102)
* The default MbedTLS backend is now OpenThread's own **bundled** MbedTLS, not the external `mbedtls-rs-sys` crate. A default-features build reuses the committed prebuilt libraries and needs **no C toolchain** (clang/cmake/ninja). (#101)
  * To build OpenThread against the external `mbedtls-rs-sys` instead, enable the `mbedtls-rs-sys` feature. Do this when another crate in the graph already provides `mbedtls-rs-sys` (e.g. `rs-matter`), so a single MbedTLS serves both, or when you need the HW accel capabilities of `mbedtls-rs-sys`.
  * WARNING: do not combine a default (bundled-MbedTLS) OpenThread with a separate `mbedtls-rs-sys` in the same firmware — that links two MbedTLS copies. If your graph needs `mbedtls-rs-sys`, enable this feature so OpenThread reuses it.
* Address the Tier 2 API gaps:
  * `OpenThread::energy_scan`: per-channel max-RSSI survey, e.g. for picking the quietest channel before forming a network
    * `SpinelRadio` performs real scans on the RCP via the spinel `MAC_SCAN` properties (validated on an ESP32-C6 `ot-rcp`); works even when the RCP under-reports the `ENERGY_SCAN` capability
    * `otPlatRadioGetRssi` now reports "invalid RSSI" instead of a fake -128 dBm, and `otPlatRadioEnergyScan` routes to the radio instead of panicking
    * NOTE: the `esp`/`nrf` SoC radios yield no measurements for now — their HALs (`esp-radio` 0.18, `embassy-nrf` 0.10) do not expose the hardware energy detector yet
  * `OpenThread::create_new_network_dataset` (`ftd`): generate the Operational Dataset for a brand-new network with random security parameters
  * `OpenThread::join` (new `joiner` feature): Thread-native MeshCoP commissioning with a pre-shared joiner key (PSKd)
  * `OpenThread::ping` (`ping-sender` feature, now part of the default `matter` bundle): ICMPv6 Echo diagnostics with per-reply callback and final statistics
  * Bugfix: `OperationalDataset::store_raw` wrote the *pending* timestamp into the *active* timestamp field
  * New std (RCP-over-serial) examples: `ping` (attach + ping the Leader ALOC), `form` (energy scan + form a new network as Leader), `joiner` (Thread-native commissioning)
* Address all Tier 1 API gaps (#99):
  * `OpenThread::join_multicast` / `leave_multicast`: interface-level IPv6 multicast group subscription (needed e.g. for Matter group messaging); idempotent
  * Sleepy End Device tuning: `poll_period` / `set_poll_period`, `child_timeout` / `set_child_timeout`, and the child-supervision interval / check-timeout getters and setters
  * Counters and diagnostics: `mac_counters`, `mle_counters`, `ip_counters` (with resets), `uptime_millis`, and the `OpenThread::version` / `OpenThread::thread_version` associated functions
  * `detach_gracefully`: announce departure to the mesh and stop Thread — the proper "forget network" / decommissioning path
* Remote Radio Support (Spinel-RCP) (#98)
* Streamline several features (#97):
  * Put dns-client as part of the default / matter feature
  * Rename the srp feature to srp-client
  * Remove the udp feature
* API for all metrics necessary so as to implement the Thread Diagnostics Matter cluster (#96)
* Keep looping forever in receive, if rx_on_idle is active (#95)
* Implement an API for fetching buffer usage stats (#93)
* Add EspRadio::with_rx_queue_size to make the RX queue depth tunable (#91)

## [0.2.0] - 2026-06-25
* Initial release
