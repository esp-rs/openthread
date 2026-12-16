# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]
* `embassy-sync` 0.9
* `set_sleep` stops the receiver (`esp-radio`'s `Ieee802154::sleep`), so a sleeping node misses the frames sent to it
* New: `EspRadio::with_modem_sleep`, which closes the RF while the radio sleeps
* Breaking: on `esp-hal` 1.3 and `esp-radio` 1.0.0-rc.0, which has the sleep API

## [0.1.0] - 2026-11-27
* Initial release: `EspRadio`, from `openthread`
