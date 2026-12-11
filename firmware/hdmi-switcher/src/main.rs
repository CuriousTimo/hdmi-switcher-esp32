//! HDMI switcher firmware (ESP32): listens on the switch's internal I2C bus (J3) and drives its IR
//! receiver line, so the switch can be seen and controlled from Home Assistant (MQTT) and over HTTP.
//!
//! Core 1: the sniffer ([`sniffer`], interrupts masked, never leaves). Core 0: everything else.
//!
//! Wiring: GPIO21 = CSDA, GPIO22 = CSCL, GND = GND (listen only); GPIO25 = IR receiver OUT
//! (open-drain, pulls low only). BOOT (GPIO0) held 10 s = settings erased.
#![feature(asm_experimental_arch)]

mod control;
mod decoder;
mod ir;
mod monitor;
mod mqtt;
mod net;
mod page;
mod settings;
mod shared;
mod sniffer;
mod web;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::peripherals::Peripherals;
use esp_idf_svc::ipv4::{Configuration as IpConfiguration, Mask, RouterConfiguration, Subnet};
use esp_idf_svc::mdns::EspMdns;
use esp_idf_svc::netif::{EspNetif, NetifConfiguration};
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use esp_idf_svc::ota::EspOta;
use esp_idf_svc::sys;
use esp_idf_svc::wifi::{
    AccessPointConfiguration, AuthMethod, BlockingWifi, ClientConfiguration, Configuration, EspWifi,
};

use net::Phase;
use settings::Settings;

const PIN_SDA: u32 = 21;
const PIN_SCL: u32 = 22;
const PIN_IR: i32 = 25;
const HOSTNAME: &str = "hdmi-switcher";

fn client_conf(s: &Settings) -> anyhow::Result<ClientConfiguration> {
    Ok(ClientConfiguration {
        ssid: s.wifi_ssid.as_str().try_into().map_err(|_| anyhow::anyhow!("SSID too long"))?,
        password: s.wifi_pass.as_str().try_into().map_err(|_| anyhow::anyhow!("password too long"))?,
        auth_method: if s.wifi_pass.is_empty() { AuthMethod::None } else { AuthMethod::WPA2Personal },
        ..Default::default()
    })
}

fn mark_valid() {
    match EspOta::new().and_then(|mut o| o.mark_running_slot_valid()) {
        Ok(()) => log::info!("this build is kept"),
        Err(e) => log::error!("marking the build valid failed: {e}"),
    }
}

fn main() -> anyhow::Result<()> {
    sys::link_patches();
    esp_idf_svc::log::EspLogger::initialize_default();

    // Everything that takes an interrupt is set up from this task, on core 0.
    monitor::init_uart();
    let ir = match ir::Ir::new(PIN_IR) {
        Ok(ir) => Some(ir),
        Err(e) => {
            log::error!("IR (RMT) init failed: {e}");
            None
        }
    };
    sniffer::start(PIN_SDA, PIN_SCL);
    std::thread::Builder::new()
        .name("monitor".into())
        .stack_size(8192)
        .spawn(|| monitor::run(PIN_SDA, PIN_SCL))?;
    let ctl = control::spawn(ir)?;
    let _ = control::CTL.set(ctl.clone());

    let peripherals = Peripherals::take()?;
    let sysloop = EspSystemEventLoop::take()?;
    let part = EspDefaultNvsPartition::take()?;
    net::watch_reset_button(peripherals.pins.gpio0, part.clone())?;
    let settings = Settings::load(&part);

    let mac = {
        let mut m = [0u8; 6];
        // SAFETY: valid 6-byte buffer.
        unsafe { sys::esp_efuse_mac_get_default(m.as_mut_ptr()) };
        m
    };
    let id = format!("{:02x}{:02x}{:02x}", mac[3], mac[4], mac[5]);
    log::info!("hdmi-switcher {} id {id}", env!("CARGO_PKG_VERSION"));

    // No NVS for the Wi-Fi driver: the settings live only in our own key.
    let mut wifi = BlockingWifi::wrap(EspWifi::new(peripherals.modem, sysloop.clone(), None)?, sysloop)?;
    // Hotspot at 192.168.4.1, handing out itself as DNS (captive portal).
    wifi.wifi_mut().swap_netif_ap(EspNetif::new_with_conf(&NetifConfiguration {
        ip_configuration: Some(IpConfiguration::Router(RouterConfiguration {
            subnet: Subnet { gateway: net::AP_IP, mask: Mask(24) },
            dhcp_enabled: true,
            dns: Some(net::AP_IP),
            secondary_dns: None,
        })),
        key: "hdmi_ap".try_into().map_err(|_| anyhow::anyhow!("netif key"))?,
        ..NetifConfiguration::wifi_default_router()
    })?)?;
    let ap = AccessPointConfiguration {
        ssid: format!("HDMI-Switcher-{}", id[2..].to_uppercase())
            .as_str()
            .try_into()
            .map_err(|_| anyhow::anyhow!("AP SSID"))?,
        password: net::SETUP_PASS.try_into().map_err(|_| anyhow::anyhow!("AP password"))?,
        auth_method: AuthMethod::WPA2Personal,
        ..Default::default()
    };

    let ctx = Arc::new(web::Ctx {
        ctl: ctl.clone(),
        settings: Mutex::new(settings.clone()),
        part: part.clone(),
        id: id.clone(),
    });
    let boot = Instant::now();
    let mut valid = false;

    if !settings.configured() {
        net::set_phase(Phase::Setup(None));
        wifi.set_configuration(&Configuration::AccessPoint(ap))?;
        wifi.start()?;
        net::captive_dns()?;
        let _server = web::start(ctx)?;
        log::info!("setup hotspot on (password {})", net::SETUP_PASS);
        // Saving the settings restarts the board.
        loop {
            std::thread::sleep(Duration::from_secs(1));
            if !valid && boot.elapsed() > Duration::from_secs(30) {
                mark_valid();
                valid = true;
            }
        }
    }

    net::set_phase(Phase::Normal);
    let client = client_conf(&settings)?;
    wifi.set_configuration(&Configuration::Client(client.clone()))?;
    net::set_station_mac();
    wifi.start()?;
    // SAFETY: plain driver call; no power save keeps HTTP and MQTT answers quick.
    unsafe { sys::esp_wifi_set_ps(sys::wifi_ps_type_t_WIFI_PS_NONE) };
    let _server = web::start(ctx)?;
    let mut mdns = EspMdns::take()?;
    mdns.set_hostname(HOSTNAME)?;
    mdns.set_instance_name("HDMI Switcher")?;
    mdns.add_service(None, "_http", "_tcp", 80, &[])?;
    mqtt::start(&settings, &id, ctl)?;

    let mut down_since = Some(Instant::now());
    let mut rescue = false;
    loop {
        let up = wifi.wifi().is_up().unwrap_or(false);
        let was = net::STA_UP.swap(up, Ordering::Relaxed);
        if up {
            if !was {
                if let Ok(info) = wifi.wifi().sta_netif().get_ip_info() {
                    log::info!("Wi-Fi up: http://{} (http://{HOSTNAME}.local)", info.ip);
                }
            }
            down_since = None;
            if rescue {
                wifi.set_configuration(&Configuration::Client(client.clone()))?;
                net::set_phase(Phase::Normal);
                rescue = false;
                log::info!("back on the network: hotspot off");
            }
            if !valid && boot.elapsed() > Duration::from_secs(30) {
                mark_valid();
                valid = true;
            }
        } else {
            let since = *down_since.get_or_insert_with(Instant::now);
            if !rescue && since.elapsed() > net::RESCUE_AFTER {
                log::warn!("cannot join {}: hotspot on for setup", settings.wifi_ssid);
                wifi.set_configuration(&Configuration::Mixed(client.clone(), ap.clone()))?;
                net::captive_dns()?;
                net::set_phase(Phase::Setup(Some(format!(
                    "Could not join \"{}\". Check the network and its password.",
                    settings.wifi_ssid
                ))));
                rescue = true;
            }
            if !wifi.wifi().is_connected().unwrap_or(false) {
                if let Err(e) = wifi.connect() {
                    log::warn!("joining {}: {e}", settings.wifi_ssid);
                }
            }
            if wifi.wifi().is_connected().unwrap_or(false) {
                let _ = wifi.wait_netif_up();
            }
            // A build that never gets on the network is still kept after a while: the rescue
            // hotspot can take the next upload.
            if !valid && boot.elapsed() > Duration::from_secs(180) {
                mark_valid();
                valid = true;
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}
