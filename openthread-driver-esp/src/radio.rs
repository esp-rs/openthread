//! The `Radio` implementation for the IEEE 802.15.4 radio of the ESP32 chips, over `esp-radio`.

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;

use esp_radio::ieee802154::Config as EspConfig;
pub use esp_radio::ieee802154::Ieee802154;

use openthread_driver::{
    Capabilities, Config, PsduRxInfo, PsduTxInfo, Radio, RadioCaps, RadioErrorKind, RadioEvent,
    SrcMatchConfig,
};

use crate::fmt::Bytes;

/// The `esp-hal` ESP IEEE 802.15.4 radio.
pub struct EspRadio<'a> {
    driver: Ieee802154<'a>,
    config: Config,
    channel: u8,
    power: i8,
    cca_threshold: i8,
    rx_queue_size: usize,
    modem_sleep: bool,
    asleep: bool,
}

impl<'a> EspRadio<'a> {
    const DEFAULT_CONFIG: Config = Config::new();

    /// The transmit power the radio starts with, reported to the stack as
    /// this radio's default (`RadioCaps::default_tx_power`) and used until
    /// OpenThread sets another. Matches `esp-radio`'s own default.
    const DEFAULT_TX_POWER: i8 = 10;

    /// The CCA energy-detect threshold the radio starts with, in dBm - the
    /// ESP-IDF default (`CONFIG_IEEE802154_CCA_THRESHOLD`), which is also
    /// `esp-radio`'s.
    const DEFAULT_CCA_THRESHOLD: i8 = -60;

    /// The channel the radio starts on, until the stack commands another.
    const DEFAULT_CHANNEL: u8 = 11;

    /// Default esp-radio receive-queue depth (frames buffered before drops).
    ///
    /// esp-radio's own default of 10 is too small for OpenThread's RX bursts; 50
    /// is a safer baseline. Bursty Matter commissioning/SRP may need more — see
    /// [`EspRadio::with_rx_queue_size`].
    pub const DEFAULT_RX_QUEUE_SIZE: usize = 50;

    /// Create a new `EspRadio` instance.
    pub fn new(ieee802154: Ieee802154<'a>) -> Self {
        let mut this = Self {
            driver: ieee802154,
            config: Self::DEFAULT_CONFIG,
            channel: Self::DEFAULT_CHANNEL,
            power: Self::DEFAULT_TX_POWER,
            cca_threshold: Self::DEFAULT_CCA_THRESHOLD,
            rx_queue_size: Self::DEFAULT_RX_QUEUE_SIZE,
            modem_sleep: false,
            asleep: false,
        };

        this.driver.set_rx_available_callback_fn(Self::rx_callback);
        this.driver.set_tx_done_callback_fn(Self::tx_done_callback);
        this.driver
            .set_tx_failed_callback_fn(Self::tx_failed_callback);

        this.update_driver_config();

        this
    }

    /// Set the esp-radio receive-queue depth: frames buffered before further
    /// incoming frames are dropped (logged as `Receive queue full`).
    ///
    /// Raising the default ([`Self::DEFAULT_RX_QUEUE_SIZE`], e.g. to 200) gives
    /// headroom when the OpenThread consumer stalls under bursty load (e.g.
    /// crypto during commissioning). Each queued frame is a heap buffer of
    /// ~130 bytes, allocated on demand and not freed until reset, so the depth
    /// caps the worst-case RX heap (e.g. 200 ≈ 26 KB).
    #[must_use]
    pub fn with_rx_queue_size(mut self, rx_queue_size: usize) -> Self {
        self.rx_queue_size = rx_queue_size;
        self.update_driver_config();
        self
    }

    /// Give the PHY back while the radio sleeps, so that the RF is closed unless
    /// another radio (BLE) still uses it. Off by default, as in `esp-radio` and
    /// ESP-IDF: the RF then stays on while the radio sleeps.
    ///
    /// While asleep with this option, the radio is not a source of true random
    /// numbers.
    #[must_use]
    pub fn with_modem_sleep(mut self, modem_sleep: bool) -> Self {
        self.modem_sleep = modem_sleep;
        self.update_driver_config();
        self
    }

    fn update_driver_config(&mut self) {
        let config = &self.config;

        // Keeps building if `esp-radio` adds fields
        #[allow(clippy::needless_update)]
        let esp_config = EspConfig {
            auto_ack_tx: true,
            auto_ack_rx: true,
            enhance_ack_tx: true,
            promiscuous: config.promiscuous,
            coordinator: false,
            rx_when_idle: !config.auto_sleep,
            modem_sleep: self.modem_sleep,
            txpower: self.power,
            channel: self.channel,
            cca_threshold: self.cca_threshold,
            cca_mode: esp_radio::ieee802154::CcaMode::Ed,
            pan_id: config.pan_id,
            short_addr: config.short_addr,
            // `config.alt_short_addr` (the second short address an FTD accepts
            // during a child-to-router role transition) is NOT programmed here.
            //
            // The ESP 802.15.4 MAC *does* have the hardware for it — up to 4
            // multi-PAN address-filter slots, so the alternate could live in slot
            // 1 alongside the primary in slot 0, keeping full hardware filtering.
            // But `esp-radio` (0.18) exposes neither a second short address on
            // `Config` nor its `set_multipan_*` / `set_short_address(index, …)`
            // primitives publicly (they are in a private `raw` module). So there
            // is no way to reach slot 1 from here.
            //
            // So on ESP the alternate RLOC16 is simply not honored, and frames to
            // it during the ~8 s transition window are dropped (recovered by
            // higher-layer retransmission).
            //
            // TODO: implement once `esp-radio` gains a public multi-PAN /
            // second-short-address API (an upstream `esp-radio` addition, akin to
            // exposing the HW security registers) — then program slot 1 with the
            // alternate + the primary PAN ID and enable slots 0 and 1.
            ext_addr: config.ext_addr,
            rx_queue_size: self.rx_queue_size,
            ..Default::default()
        };

        self.driver.set_config(esp_config);
    }

    /// Apply the operation parameters that now arrive per-operation, pushing
    /// a driver config only when one of them actually changed.
    fn set_op_params(&mut self, channel: u8, power: i8, cca_threshold: i8) {
        if self.channel != channel || self.power != power || self.cca_threshold != cca_threshold {
            self.channel = channel;
            self.power = power;
            self.cca_threshold = cca_threshold;

            self.update_driver_config();
        }
    }

    fn rx_callback() {
        RX_SIGNAL.signal(());
    }

    fn tx_done_callback() {
        TX_SIGNAL.signal(true); // success
    }

    fn tx_failed_callback() {
        TX_SIGNAL.signal(false); // failure
    }
}

impl Radio for EspRadio<'_> {
    type Error = RadioErrorKind;

    async fn init(&mut self) -> Result<RadioCaps, Self::Error> {
        // Fixed, statically-known capabilities of the ESP 802.15.4 radio: it does
        // full MAC offload (auto-ACK, filtering) and CSMA/ACK-timeout in hardware.
        //
        // No `ENERGY_SCAN` (and no `Radio::energy_scan` impl): the ESP 802.15.4
        // hardware does have an energy detector, but `esp-radio`'s `Ieee802154`
        // driver does not expose it (as of 0.18). Until it does, energy scans on
        // this radio yield no measurements (see `Radio::energy_scan`).
        let mut caps = RadioCaps::new();
        caps.phy = Capabilities::ACK_TIMEOUT.union(Capabilities::CSMA_BACKOFF);
        // .union(Capabilities::AUTO_SLEEP) TODO: Depends on coex being off in ESP-IDF
        //
        // TODO: Report the ESP 802.15.4 hardware's real receive sensitivity.
        caps.default_tx_power = Self::DEFAULT_TX_POWER;
        caps.default_cca_threshold = Self::DEFAULT_CCA_THRESHOLD;

        Ok(caps)
    }

    async fn set_src_match_config(&mut self, _config: &SrcMatchConfig) -> Result<(), Self::Error> {
        // Ignored: `esp-radio` has no source match table (yet)
        Ok(())
    }

    async fn set_receive(&mut self, channel: u8) -> Result<(), Self::Error> {
        self.set_op_params(channel, self.power, self.cca_threshold);

        self.asleep = false;
        self.driver.start_receive();

        Ok(())
    }

    async fn set_sleep(&mut self) -> Result<(), Self::Error> {
        // The receiver goes off, so frames sent to a sleeping node are
        // genuinely missed, as the radio contract requires; frames already
        // in the driver queue were received while awake and remain deliverable.
        self.driver.sleep();
        self.asleep = true;

        Ok(())
    }

    async fn set_config(&mut self, config: &Config) -> Result<(), Self::Error> {
        if self.config != *config {
            debug!("Setting radio config: {:?}", config);

            self.config = config.clone();
            self.update_driver_config();
        }

        Ok(())
    }

    async fn transmit(
        &mut self,
        psdu: &mut [u8],
        _psdu_tx: &mut PsduTxInfo,
        channel: u8,
        power: i8,
        cca_threshold: Option<i8>,
        ack_psdu_buf: &mut [u8],
    ) -> Result<Option<PsduRxInfo>, Self::Error> {
        TX_SIGNAL.reset();

        // The threshold only matters when CCA is performed at all; keep the
        // current one otherwise, so a no-CCA frame does not churn the config.
        self.set_op_params(channel, power, cca_threshold.unwrap_or(self.cca_threshold));

        trace!("802.15.4: About to TX {} bytes ch{}", psdu.len(), channel);

        self.driver
            .transmit_raw(psdu, cca_threshold.is_some())
            .map_err(|_| RadioErrorKind::Other)?;

        let success = TX_SIGNAL.wait().await;

        if success {
            trace!("802.15.4: TX done");

            // After tx_done signal received, get the ACK frame:
            if let Some(ack_frame) = self.driver.get_ack_frame() {
                if !ack_frame.data.is_empty() {
                    // Must have at least 1 byte for PSDU
                    let ack_psdu_len =
                        (ack_frame.data.len() - 1).min((ack_frame.data[0] & 0x7f) as usize);

                    if ack_psdu_len <= ack_psdu_buf.len() {
                        ack_psdu_buf[..ack_psdu_len]
                            .copy_from_slice(&ack_frame.data[1..][..ack_psdu_len]);

                        trace!(
                            "802.15.4: ACK: {} on ch{}",
                            Bytes(&ack_psdu_buf[..ack_psdu_len]),
                            ack_frame.channel
                        );

                        let (rssi, lqi) = rssi_lqi(&ack_psdu_buf[..ack_psdu_len]);

                        let mut ack_info = PsduRxInfo::new(ack_psdu_len, ack_frame.channel);
                        ack_info.rssi = rssi;
                        ack_info.lqi = lqi;

                        return Ok(Some(ack_info));
                    } else {
                        trace!(
                            "802.15.4: ACK frame too large for provided buffer: {} bytes",
                            ack_psdu_len
                        );
                    }
                }
            }

            Ok(None)
        } else {
            trace!("802.15.4: TX failed");

            // `esp-radio` does not tell why (busy channel, no ACK, ...), so every
            // failure is reported as a channel access failure, which OpenThread
            // retries.
            Err(RadioErrorKind::ChannelAccessFailure)
        }
    }

    async fn next_event(&mut self, psdu_buf: &mut [u8]) -> Result<RadioEvent, Self::Error> {
        RX_SIGNAL.reset();

        trace!("802.15.4: About to RX on ch{}", self.channel);

        // Idempotent: `set_receive` has normally armed the driver already, but
        // `esp-radio` does not return to receiving after a transmit, and a
        // cancelled `transmit` cannot re-arm it. Not while asleep, as it would
        // wake the radio.
        if !self.asleep {
            self.driver.start_receive();
        }

        let raw = loop {
            if let Some(frame) = self.driver.raw_received() {
                break frame;
            }

            RX_SIGNAL.wait().await;
        };

        if raw.data.is_empty() {
            // Must have at least 1 byte for PSDU
            return Err(RadioErrorKind::Other);
        }

        let psdu_len = (raw.data.len() - 1).min((raw.data[0] & 0x7f) as usize);
        if psdu_len > psdu_buf.len() {
            // PSDU length is larger than the provided buffer
            trace!(
                "802.15.4: Received frame too large for provided buffer: {} bytes",
                psdu_len
            );
            return Err(RadioErrorKind::Other);
        }

        psdu_buf[..psdu_len].copy_from_slice(&raw.data[1..][..psdu_len]);

        let (rssi, lqi) = rssi_lqi(&psdu_buf[..psdu_len]);

        trace!(
            "802.15.4: RX {} bytes ch{} rssi={:?} lqi={:?}",
            psdu_len,
            raw.channel,
            rssi,
            lqi
        );

        let mut info = PsduRxInfo::new(psdu_len, raw.channel);
        info.rssi = rssi;
        info.lqi = lqi;

        Ok(RadioEvent::Rx(info))
    }
}

/// Extract the RSSI and LQI of a received PSDU.
///
/// The ESP radio does not write the FCS into the RX buffer; it stores the
/// RSSI and LQI in its place, i.e. in the last two bytes of the PSDU.
fn rssi_lqi(psdu: &[u8]) -> (Option<i8>, Option<u8>) {
    match psdu {
        [.., rssi, lqi] => (Some(*rssi as i8), Some(*lqi)),
        _ => (None, None),
    }
}

// Esp chips have a single radio, so having statics for these is OK
static TX_SIGNAL: Signal<CriticalSectionRawMutex, bool> = Signal::new();
static RX_SIGNAL: Signal<CriticalSectionRawMutex, ()> = Signal::new();
