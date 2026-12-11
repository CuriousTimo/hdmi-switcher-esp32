//! MQTT with Home Assistant discovery. Topics under `hdmi-switcher/<id>/`, all states retained,
//! `status` online/offline (last will).
//!
//! Entities: select `input` (port names), switch `power`, sensor `port` (number; attribute
//! `origin`), binary sensors `sink` (TV), `source_1..7`, `bus` (diagnostic).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use esp_idf_svc::mqtt::client::{
    EspMqttClient, EventPayload, LwtConfiguration, MqttClientConfiguration, QoS,
};
use serde_json::json;

use crate::control::{self, Cmd, Control};
use crate::settings::Settings;
use crate::shared::{self, Snapshot};

static CONNECTED: AtomicBool = AtomicBool::new(false);

pub fn connected() -> bool {
    CONNECTED.load(Ordering::Relaxed)
}

enum Ev {
    Connected,
    Disconnected,
    Msg(String, String),
}

pub fn start(s: &Settings, id: &str, ctl: Control) -> anyhow::Result<()> {
    if s.mqtt_host.is_empty() {
        log::info!("MQTT: no server set");
        return Ok(());
    }
    let base = format!("hdmi-switcher/{id}");
    let url = format!("mqtt://{}:{}", s.mqtt_host, s.mqtt_port);
    let status = format!("{base}/status");
    let client_id = format!("hdmi-switcher-{id}");
    let conf = MqttClientConfiguration {
        client_id: Some(&client_id),
        username: (!s.mqtt_user.is_empty()).then_some(s.mqtt_user.as_str()),
        password: (!s.mqtt_pass.is_empty()).then_some(s.mqtt_pass.as_str()),
        keep_alive_interval: Some(Duration::from_secs(30)),
        reconnect_timeout: Some(Duration::from_secs(5)),
        lwt: Some(LwtConfiguration {
            topic: &status,
            payload: b"offline",
            qos: QoS::AtLeastOnce,
            retain: true,
        }),
        task_stack: 6144,
        ..Default::default()
    };
    let (tx, rx) = mpsc::channel::<Ev>();
    let client = EspMqttClient::new_cb(&url, &conf, move |ev| {
        let e = match ev.payload() {
            EventPayload::Connected(_) => Ev::Connected,
            EventPayload::Disconnected => Ev::Disconnected,
            EventPayload::Received { topic: Some(t), data, .. } => {
                Ev::Msg(t.to_string(), String::from_utf8_lossy(data).into_owned())
            }
            _ => return,
        };
        let _ = tx.send(e);
    })?;
    let names = s.names.clone();
    let id = id.to_string();
    std::thread::Builder::new()
        .name("mqtt".into())
        .stack_size(8192)
        .spawn(move || run(client, rx, base, id, names, ctl))?;
    log::info!("MQTT: {url}");
    Ok(())
}

struct Mq {
    client: EspMqttClient<'static>,
    base: String,
}

impl Mq {
    fn publish(&mut self, sub: &str, payload: &str) {
        let topic = format!("{}/{sub}", self.base);
        if let Err(e) = self.client.enqueue(&topic, QoS::AtLeastOnce, true, payload.as_bytes()) {
            log::warn!("MQTT publish {topic}: {e}");
        }
    }
}

fn onoff(v: Option<bool>) -> &'static str {
    match v {
        Some(true) => "ON",
        Some(false) => "OFF",
        None => "None",
    }
}

fn run(client: EspMqttClient<'static>, rx: mpsc::Receiver<Ev>, base: String, id: String, names: [String; 7], ctl: Control) {
    let mut mq = Mq { client, base };
    let mut last: Option<Snapshot> = None;
    let mut ver = 0;
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Ev::Connected) => {
                CONNECTED.store(true, Ordering::Relaxed);
                log::info!("MQTT connected");
                for t in [format!("{}/input/set", mq.base), format!("{}/power/set", mq.base), "homeassistant/status".to_string()] {
                    let _ = mq.client.subscribe(&t, QoS::AtLeastOnce);
                }
                discovery(&mut mq, &id, &names);
                mq.publish("status", "online");
                last = None; // publish everything again
            }
            Ok(Ev::Disconnected) => {
                CONNECTED.store(false, Ordering::Relaxed);
            }
            Ok(Ev::Msg(topic, data)) => {
                let data = data.trim();
                if topic == "homeassistant/status" {
                    if data == "online" {
                        discovery(&mut mq, &id, &names);
                        mq.publish("status", "online");
                        last = None;
                    }
                } else if topic.ends_with("/input/set") {
                    let port = names
                        .iter()
                        .position(|n| n == data)
                        .map(|i| i as u8 + 1)
                        .or_else(|| data.parse().ok());
                    match port {
                        Some(p) => control::post(&ctl, Cmd::Port(p)),
                        None => log::warn!("MQTT: unknown input {data:?}"),
                    }
                } else if topic.ends_with("/power/set") {
                    match data {
                        "ON" => control::post(&ctl, Cmd::Power(true)),
                        "OFF" => control::post(&ctl, Cmd::Power(false)),
                        _ => {}
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        if !connected() {
            continue;
        }
        let (v, snap) = shared::get();
        if v == ver && last.is_some() {
            continue;
        }
        ver = v;
        publish_state(&mut mq, &snap, last.as_ref(), &names);
        last = Some(snap);
    }
}

fn publish_state(mq: &mut Mq, n: &Snapshot, o: Option<&Snapshot>, names: &[String; 7]) {
    let s = n.state;
    let changed = |f: &dyn Fn(&Snapshot) -> String| o.is_none_or(|o| f(o) != f(n));
    let input = |x: &Snapshot| match (x.state.power, x.state.port) {
        (Some(false), _) | (_, None) => "None".to_string(),
        (_, Some(p)) => names[usize::from(p - 1)].clone(),
    };
    if changed(&input) {
        mq.publish("input", &input(n));
    }
    let port = |x: &Snapshot| match (x.state.power, x.state.port) {
        (Some(false), _) => "0".to_string(),
        (_, Some(p)) => p.to_string(),
        (_, None) => "None".to_string(),
    };
    if changed(&port) {
        mq.publish("port", &port(n));
    }
    if changed(&|x: &Snapshot| x.state.origin.as_str().to_string()) {
        mq.publish("attributes", &json!({"origin": s.origin.as_str()}).to_string());
    }
    if changed(&|x: &Snapshot| onoff(x.state.power).to_string()) {
        mq.publish("power", onoff(s.power));
    }
    if changed(&|x: &Snapshot| onoff(x.state.sink).to_string()) {
        mq.publish("sink", onoff(s.sink));
    }
    if changed(&|x: &Snapshot| onoff(Some(x.bus_active)).to_string()) {
        mq.publish("bus", onoff(Some(n.bus_active)));
    }
    for p in 1..=7u8 {
        let f = move |x: &Snapshot| onoff(x.state.has_source(p)).to_string();
        if changed(&f) {
            mq.publish(&format!("source_{p}"), &f(n));
        }
    }
}

fn discovery(mq: &mut Mq, id: &str, names: &[String; 7]) {
    let base = mq.base.clone();
    let device = json!({
        "identifiers": [format!("hdmi_switcher_{id}")],
        "name": "HDMI Switcher",
        "model": "7x1 HDMI switch, I2C listener",
        "manufacturer": "DIY",
        "sw_version": env!("CARGO_PKG_VERSION"),
    });
    let avail = format!("{base}/status");
    let uid = |k: &str| format!("hdmi_switcher_{id}_{k}");
    let mut put = |component: &str, key: &str, mut cfg: serde_json::Value| {
        cfg["unique_id"] = json!(uid(key));
        cfg["availability_topic"] = json!(avail);
        cfg["device"] = device.clone();
        let topic = format!("homeassistant/{component}/hdmi_switcher_{id}/{key}/config");
        if let Err(e) = mq.client.enqueue(&topic, QoS::AtLeastOnce, true, cfg.to_string().as_bytes()) {
            log::warn!("MQTT discovery {topic}: {e}");
        }
    };
    put("select", "input", json!({
        "name": "Input",
        "icon": "mdi:hdmi-port",
        "state_topic": format!("{base}/input"),
        "command_topic": format!("{base}/input/set"),
        "options": names,
    }));
    put("switch", "power", json!({
        "name": "Power",
        "icon": "mdi:power",
        "state_topic": format!("{base}/power"),
        "command_topic": format!("{base}/power/set"),
    }));
    put("sensor", "port", json!({
        "name": "Port",
        "icon": "mdi:numeric",
        "state_topic": format!("{base}/port"),
        "json_attributes_topic": format!("{base}/attributes"),
    }));
    put("binary_sensor", "sink", json!({
        "name": "TV connected",
        "device_class": "plug",
        "state_topic": format!("{base}/sink"),
    }));
    put("binary_sensor", "bus", json!({
        "name": "Switch bus",
        "device_class": "connectivity",
        "entity_category": "diagnostic",
        "state_topic": format!("{base}/bus"),
    }));
    for (i, name) in names.iter().enumerate() {
        let p = i + 1;
        put("binary_sensor", &format!("source_{p}"), json!({
            "name": format!("Source {p} ({name})"),
            "device_class": "plug",
            "state_topic": format!("{base}/source_{p}"),
        }));
    }
}
