//! Settings, kept as one JSON value in NVS (namespace `hdmi`, key `cfg`). Passwords go in, never
//! out: the API shows only whether one is set.

use esp_idf_svc::nvs::{EspDefaultNvsPartition, EspNvs, NvsDefault};
use serde::{Deserialize, Serialize};

const NAMESPACE: &str = "hdmi";
const KEY: &str = "cfg";
pub const DEFAULT_MQTT_PORT: u16 = 1883;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub wifi_ssid: String,
    pub wifi_pass: String,
    pub mqtt_host: String,
    pub mqtt_port: u16,
    pub mqtt_user: String,
    pub mqtt_pass: String,
    pub names: [String; 7],
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            wifi_ssid: String::new(),
            wifi_pass: String::new(),
            mqtt_host: String::new(),
            mqtt_port: DEFAULT_MQTT_PORT,
            mqtt_user: String::new(),
            mqtt_pass: String::new(),
            names: core::array::from_fn(|i| format!("HDMI {}", i + 1)),
        }
    }
}

/// What the API shows: everything but the passwords.
#[derive(Serialize)]
pub struct Public<'a> {
    pub wifi_ssid: &'a str,
    pub wifi_pass_set: bool,
    pub mqtt_host: &'a str,
    pub mqtt_port: u16,
    pub mqtt_user: &'a str,
    pub mqtt_pass_set: bool,
    pub names: &'a [String; 7],
}

/// A change from the API: absent fields stay; an empty password keeps the old one, except
/// `wifi_pass` together with a new `wifi_ssid` (an open network).
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Change {
    pub wifi_ssid: Option<String>,
    pub wifi_pass: Option<String>,
    pub mqtt_host: Option<String>,
    pub mqtt_port: Option<u16>,
    pub mqtt_user: Option<String>,
    pub mqtt_pass: Option<String>,
    pub names: Option<Vec<String>>,
}

impl Settings {
    pub fn load(part: &EspDefaultNvsPartition) -> Settings {
        let Ok(nvs) = EspNvs::new(part.clone(), NAMESPACE, true) else {
            return Settings::default();
        };
        let mut buf = vec![0u8; 2048];
        match nvs.get_str(KEY, &mut buf) {
            Ok(Some(s)) => serde_json::from_str(s).unwrap_or_default(),
            _ => Settings::default(),
        }
    }

    pub fn save(&self, part: &EspDefaultNvsPartition) -> anyhow::Result<()> {
        let nvs: EspNvs<NvsDefault> = EspNvs::new(part.clone(), NAMESPACE, true)?;
        nvs.set_str(KEY, &serde_json::to_string(self)?)?;
        Ok(())
    }

    pub fn erase(part: &EspDefaultNvsPartition) {
        if let Ok(nvs) = EspNvs::<NvsDefault>::new(part.clone(), NAMESPACE, true) {
            let _ = nvs.remove(KEY);
        }
    }

    pub fn configured(&self) -> bool {
        !self.wifi_ssid.is_empty()
    }

    pub fn public(&self) -> Public<'_> {
        Public {
            wifi_ssid: &self.wifi_ssid,
            wifi_pass_set: !self.wifi_pass.is_empty(),
            mqtt_host: &self.mqtt_host,
            mqtt_port: self.mqtt_port,
            mqtt_user: &self.mqtt_user,
            mqtt_pass_set: !self.mqtt_pass.is_empty(),
            names: &self.names,
        }
    }

    /// Apply `c`; `Err` is a text for the page.
    pub fn apply(&self, c: Change) -> Result<Settings, String> {
        let mut s = self.clone();
        if let Some(ssid) = c.wifi_ssid {
            let ssid = ssid.trim().to_string();
            let new_net = ssid != s.wifi_ssid;
            s.wifi_ssid = ssid;
            match c.wifi_pass {
                Some(p) if !p.is_empty() || new_net => s.wifi_pass = p,
                _ => {}
            }
        } else if let Some(p) = c.wifi_pass.filter(|p| !p.is_empty()) {
            s.wifi_pass = p;
        }
        if let Some(h) = c.mqtt_host {
            s.mqtt_host = h.trim().to_string();
        }
        if let Some(p) = c.mqtt_port {
            s.mqtt_port = p;
        }
        if let Some(u) = c.mqtt_user {
            s.mqtt_user = u.trim().to_string();
            if s.mqtt_user.is_empty() {
                s.mqtt_pass.clear();
            }
        }
        if let Some(p) = c.mqtt_pass.filter(|p| !p.is_empty()) {
            s.mqtt_pass = p;
        }
        if let Some(n) = c.names {
            if n.len() != 7 {
                return Err("Give 7 port names.".into());
            }
            for (i, name) in n.into_iter().enumerate() {
                s.names[i] = name.trim().to_string();
            }
        }
        s.check()?;
        Ok(s)
    }

    fn check(&self) -> Result<(), String> {
        // ESP32 limits (wifi_sta_config_t: ssid 32 bytes, password 64).
        if self.wifi_ssid.is_empty() || self.wifi_ssid.len() > 32 {
            return Err("Fill in the Wi-Fi network (at most 32 characters).".into());
        }
        if self.wifi_pass.len() > 64 || (!self.wifi_pass.is_empty() && self.wifi_pass.len() < 8) {
            return Err("A Wi-Fi password is 8 to 64 characters, or empty for an open network.".into());
        }
        if self.mqtt_host.len() > 64 || self.mqtt_host.contains(['/', ' ', ':']) {
            return Err("MQTT server: a name or IP address, without mqtt:// or a port.".into());
        }
        if self.mqtt_port == 0 {
            return Err("The MQTT port is 1 to 65535.".into());
        }
        if self.mqtt_user.len() > 64 || self.mqtt_pass.len() > 64 {
            return Err("MQTT user and password: at most 64 characters.".into());
        }
        for (i, n) in self.names.iter().enumerate() {
            if n.is_empty() || n.chars().count() > 24 {
                return Err(format!("Port {} needs a name of at most 24 characters.", i + 1));
            }
            if self.names[..i].contains(n) {
                return Err(format!("Port names must differ (\"{n}\")."));
            }
        }
        Ok(())
    }
}
