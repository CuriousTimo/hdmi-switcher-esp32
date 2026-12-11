//! Wi-Fi setup pieces (pattern from Maker-Connect door-controller-esp32/src/setup.rs):
//! - Not set up: hotspot `HDMI-Switcher-XXXX` (password [`SETUP_PASS`]); every DNS name answers
//!   with the board, so a phone opens the setup page by itself.
//! - Set up, but the network not reachable for [`RESCUE_AFTER`]: the hotspot comes back next to
//!   the station (which keeps trying), with the same page.
//! - Back to empty: the BOOT button (GPIO0) held for [`RESET_HOLD_MS`].

use std::net::{Ipv4Addr, UdpSocket};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use esp_idf_svc::hal::gpio::{Gpio0, PinDriver, Pull};
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use esp_idf_svc::sys;

use crate::settings::Settings;

pub const AP_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 4, 1);
pub const SETUP_PASS: &str = "hdmisetup";
pub const RESET_HOLD_MS: u32 = 10_000;
pub const RESCUE_AFTER: Duration = Duration::from_secs(60);

/// What `/` shows.
#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    /// Hotspot on: the setup page, with a message.
    Setup(Option<String>),
    /// On the network: the normal page.
    Normal,
}

pub static PHASE: Mutex<Phase> = Mutex::new(Phase::Normal);
/// The station has an IP address.
pub static STA_UP: AtomicBool = AtomicBool::new(false);

pub fn phase() -> Phase {
    PHASE.lock().unwrap().clone()
}

pub fn set_phase(p: Phase) {
    *PHASE.lock().unwrap() = p;
}

/// BOOT held for [`RESET_HOLD_MS`]: settings erased, restart into setup.
pub fn watch_reset_button(pin: Gpio0<'static>, part: EspDefaultNvsPartition) -> anyhow::Result<()> {
    let button = PinDriver::input(pin, Pull::Up)?;
    std::thread::Builder::new()
        .name("button".into())
        .stack_size(4096)
        .spawn(move || {
            let mut held_ms = 0u32;
            loop {
                std::thread::sleep(Duration::from_millis(100));
                if button.is_low() {
                    held_ms += 100;
                    if held_ms >= RESET_HOLD_MS {
                        log::warn!("BOOT held {RESET_HOLD_MS} ms: settings erased");
                        Settings::erase(&part);
                        // SAFETY: plain restart.
                        unsafe { esp_idf_svc::sys::esp_restart() };
                    }
                } else {
                    held_ms = 0;
                }
            }
        })?;
    Ok(())
}

static DNS_STARTED: AtomicBool = AtomicBool::new(false);

/// Answers every DNS question with the hotspot's address (once; stays running).
pub fn captive_dns() -> anyhow::Result<()> {
    if DNS_STARTED.swap(true, Ordering::Relaxed) {
        return Ok(());
    }
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 53))?;
    std::thread::Builder::new()
        .name("dns".into())
        .stack_size(4096)
        .spawn(move || {
            let mut buf = [0u8; 512];
            loop {
                let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
                // Only for phones on the hotspot; the station side gets no answers.
                if let std::net::SocketAddr::V4(a) = from {
                    if a.ip().octets()[..3] != AP_IP.octets()[..3] {
                        continue;
                    }
                }
                if let Some(answer) = dns_answer(&buf[..n]) {
                    let _ = sock.send_to(&answer, from);
                }
            }
        })?;
    Ok(())
}

/// One A record for the first question (RFC 1035 4.1).
fn dns_answer(q: &[u8]) -> Option<Vec<u8>> {
    if q.len() < 12 || q[2] & 0x80 != 0 || u16::from_be_bytes([q[4], q[5]]) == 0 {
        return None;
    }
    let mut i = 12;
    while *q.get(i)? != 0 {
        i += 1 + usize::from(q[i]);
    }
    let end = i + 5;
    let question = q.get(12..end)?;
    let is_a = question[question.len() - 4..question.len() - 2] == [0, 1];
    let mut r = Vec::with_capacity(end + 16);
    r.extend_from_slice(&q[0..2]);
    r.extend_from_slice(&[0x84 | (q[2] & 0x01), 0x80]);
    r.extend_from_slice(&[0, 1, 0, u8::from(is_a), 0, 0, 0, 0]);
    r.extend_from_slice(question);
    if is_a {
        r.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
        r.extend_from_slice(&AP_IP.octets());
    }
    Some(r)
}

/// Join Wi-Fi with a locally administered station MAC, derived from the factory one: the
/// "locally administered" bit set in the first byte, the last byte XOR 0x5A
/// (f8:b3:b7:20:a1:68 -> fa:b3:b7:20:a1:32). The same on every boot.
///
/// Why: on the owner's network the factory MAC stopped getting DHCP answers (DISCOVERs sent,
/// never seen by the server), while the same board with this MAC got an address at once.
/// Call after the station mode is configured and before `start`.
pub fn set_station_mac() {
    let mut mac = [0u8; 6];
    // SAFETY: valid 6-byte buffers; plain driver calls.
    let r = unsafe {
        sys::esp_wifi_get_mac(sys::wifi_interface_t_WIFI_IF_STA, mac.as_mut_ptr());
        mac[0] |= 0x02;
        mac[5] ^= 0x5A;
        sys::esp_wifi_set_mac(sys::wifi_interface_t_WIFI_IF_STA, mac.as_ptr())
    };
    if r == sys::ESP_OK {
        log::info!(
            "station MAC {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
        );
    } else {
        log::warn!("setting the station MAC failed ({r}): factory MAC in use");
    }
}
