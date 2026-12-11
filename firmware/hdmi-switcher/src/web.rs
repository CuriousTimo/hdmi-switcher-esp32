//! HTTP on port 80: the pages, the JSON API (CORS open, for other local apps), a WebSocket that
//! pushes the state, and the firmware upload.
//!
//! API:
//!   GET  /api/state                      current state (JSON)
//!   POST /api/port      {"port": 1-7}    switch, waits for the bus to confirm
//!   POST /api/power     {"on": bool} | {"toggle": true}
//!   GET  /api/settings, POST /api/settings (JSON; saving restarts the board)
//!   GET  /api/info
//!   POST /api/update    the .bin as the body: written to the other slot, then restart
//!   POST /api/restart
//!   GET  /api/ws        WebSocket: the state on every change; accepts the same JSON commands

use std::sync::{Arc, Mutex};
use std::time::Duration;

use esp_idf_svc::http::Method;
use esp_idf_svc::http::server::ws::EspHttpWsDetachedSender;
use esp_idf_svc::http::server::{Configuration, EspHttpConnection, EspHttpServer, Request};
use esp_idf_svc::io::Write;
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use esp_idf_svc::ota::EspOta;
use esp_idf_svc::ws::FrameType;
use serde::Deserialize;
use serde_json::json;

use crate::control::{self, Cmd, Control};
use crate::net::{self, Phase};
use crate::settings::{Change, Settings};
use crate::shared::{self, Snapshot};
use crate::{mqtt, page};

pub struct Ctx {
    pub ctl: Control,
    pub settings: Mutex<Settings>,
    pub part: EspDefaultNvsPartition,
    pub id: String,
}

const CORS: [(&str, &str); 4] = [
    ("Access-Control-Allow-Origin", "*"),
    ("Access-Control-Allow-Methods", "GET, POST, OPTIONS"),
    ("Access-Control-Allow-Headers", "Content-Type"),
    ("Access-Control-Allow-Private-Network", "true"),
];

type Req<'a, 'b> = Request<&'a mut EspHttpConnection<'b>>;

fn send(req: Req, status: u16, ctype: &str, body: &[u8]) -> anyhow::Result<()> {
    let mut h: Vec<(&str, &str)> = vec![("Content-Type", ctype), ("Cache-Control", "no-store")];
    h.extend_from_slice(&CORS);
    req.into_response(status, None, &h)?.write_all(body)?;
    Ok(())
}

fn send_json(req: Req, status: u16, v: &serde_json::Value) -> anyhow::Result<()> {
    send(req, status, "application/json", v.to_string().as_bytes())
}

fn html(req: Req, body: &str) -> anyhow::Result<()> {
    send(req, 200, "text/html; charset=utf-8", body.as_bytes())
}

fn body(req: &mut Req, max: usize) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        let n = req.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if out.len() + n > max {
            anyhow::bail!("body too large");
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

fn result_json(r: Result<(), String>) -> (u16, serde_json::Value) {
    match r {
        Ok(()) => (200, json!({"ok": true})),
        Err(e) => (409, json!({"ok": false, "error": e})),
    }
}

pub fn state_json(snap: &Snapshot, names: &[String; 7]) -> serde_json::Value {
    let s = snap.state;
    let sources: Option<Vec<bool>> = s.sources.map(|m| (0..7).map(|i| m & (1 << i) != 0).collect());
    json!({
        "power": s.power,
        "port": s.port,
        "origin": s.origin.as_str(),
        "sources": sources,
        "sink": s.sink,
        "names": names,
        "bus_active": snap.bus_active,
        "mqtt": mqtt::connected(),
        "stats": {
            "tx_per_s": snap.tx_per_s, "drop": snap.drop, "glitch": snap.glitch,
            "partial": snap.partial, "anomalies": snap.anomalies, "switches": snap.switches,
        },
    })
}

#[derive(Deserialize)]
struct CmdJson {
    port: Option<u8>,
    on: Option<bool>,
    power: Option<bool>,
    toggle: Option<bool>,
}

impl CmdJson {
    fn cmd(&self) -> Option<Cmd> {
        if let Some(p) = self.port {
            Some(Cmd::Port(p))
        } else if let Some(on) = self.on.or(self.power) {
            Some(Cmd::Power(on))
        } else if self.toggle == Some(true) {
            Some(Cmd::Toggle)
        } else {
            None
        }
    }
}

fn restart_soon() {
    let _ = std::thread::Builder::new().stack_size(2048).spawn(|| {
        std::thread::sleep(Duration::from_millis(800));
        // SAFETY: plain restart.
        unsafe { esp_idf_svc::sys::esp_restart() };
    });
}

static WS: Mutex<Vec<EspHttpWsDetachedSender>> = Mutex::new(Vec::new());

pub fn start(ctx: Arc<Ctx>) -> anyhow::Result<EspHttpServer<'static>> {
    let mut server = EspHttpServer::new(&Configuration {
        uri_match_wildcard: true,
        max_uri_handlers: 20,
        stack_size: 10240,
        max_open_sockets: 8,
        lru_purge_enable: true,
        ..Default::default()
    })?;

    server.fn_handler("/", Method::Get, |req| -> anyhow::Result<()> {
        match net::phase() {
            Phase::Setup(_) => html(req, page::SETUP),
            Phase::Normal => html(req, page::INDEX),
        }
    })?;
    {
        let ctx = ctx.clone();
        server.fn_handler("/api/setup-status", Method::Get, move |req| -> anyhow::Result<()> {
            let error = match net::phase() {
                Phase::Setup(e) => e,
                Phase::Normal => None,
            };
            let ssid = ctx.settings.lock().unwrap().wifi_ssid.clone();
            send_json(req, 200, &json!({"error": error, "wifi_ssid": ssid}))
        })?;
    }
    server.fn_handler("/settings", Method::Get, |req| -> anyhow::Result<()> {
        html(req, page::SETTINGS)
    })?;

    {
        let ctx = ctx.clone();
        server.fn_handler("/api/state", Method::Get, move |req| -> anyhow::Result<()> {
            let names = ctx.settings.lock().unwrap().names.clone();
            send_json(req, 200, &state_json(&shared::get().1, &names))
        })?;
    }
    {
        let ctx = ctx.clone();
        server.fn_handler("/api/port", Method::Post, move |mut req| -> anyhow::Result<()> {
            let b = body(&mut req, 256)?;
            let (st, v) = match serde_json::from_slice::<CmdJson>(&b).ok().and_then(|c| c.port) {
                Some(p) => result_json(control::call(&ctx.ctl, Cmd::Port(p))),
                None => (400, json!({"ok": false, "error": "send {\"port\": 1-7}"})),
            };
            send_json(req, st, &v)
        })?;
    }
    {
        let ctx = ctx.clone();
        server.fn_handler("/api/power", Method::Post, move |mut req| -> anyhow::Result<()> {
            let b = body(&mut req, 256)?;
            let cmd = serde_json::from_slice::<CmdJson>(&b).ok().and_then(|c| c.cmd());
            let (st, v) = match cmd {
                Some(c @ (Cmd::Power(_) | Cmd::Toggle)) => result_json(control::call(&ctx.ctl, c)),
                _ => (400, json!({"ok": false, "error": "send {\"on\": true|false} or {\"toggle\": true}"})),
            };
            send_json(req, st, &v)
        })?;
    }
    {
        let ctx = ctx.clone();
        server.fn_handler("/api/settings", Method::Get, move |req| -> anyhow::Result<()> {
            let s = ctx.settings.lock().unwrap().clone();
            send_json(req, 200, &serde_json::to_value(s.public())?)
        })?;
    }
    {
        let ctx = ctx.clone();
        server.fn_handler("/api/settings", Method::Post, move |mut req| -> anyhow::Result<()> {
            let b = body(&mut req, 2048)?;
            let change: Change = match serde_json::from_slice(&b) {
                Ok(c) => c,
                Err(e) => return send_json(req, 400, &json!({"ok": false, "error": e.to_string()})),
            };
            let new = ctx.settings.lock().unwrap().apply(change);
            match new {
                Ok(s) => {
                    s.save(&ctx.part)?;
                    *ctx.settings.lock().unwrap() = s;
                    send_json(req, 200, &json!({"ok": true, "restart": true}))?;
                    restart_soon();
                    Ok(())
                }
                Err(e) => send_json(req, 400, &json!({"ok": false, "error": e})),
            }
        })?;
    }
    {
        let ctx = ctx.clone();
        server.fn_handler("/api/info", Method::Get, move |req| -> anyhow::Result<()> {
            let ota = EspOta::new()?;
            let running = ota.get_running_slot()?;
            send_json(req, 200, &json!({
                "firmware": env!("CARGO_PKG_VERSION"),
                "id": ctx.id,
                "slot": running.label.as_str(),
                "slot_state": format!("{:?}", running.state),
                "uptime_s": unsafe { esp_idf_svc::sys::esp_timer_get_time() } / 1_000_000,
                "rssi": rssi(),
                "free_heap": unsafe { esp_idf_svc::sys::esp_get_free_heap_size() },
            }))
        })?;
    }
    server.fn_handler("/api/update", Method::Post, |mut req| -> anyhow::Result<()> {
        let r = update(&mut req);
        let ok = r.is_ok();
        send_json(req, if ok { 200 } else { 400 }, &match r {
            Ok(()) => json!({"ok": true, "restart": true}),
            Err(e) => json!({"ok": false, "error": e}),
        })?;
        if ok {
            restart_soon();
        }
        Ok(())
    })?;
    server.fn_handler("/api/restart", Method::Post, |req| -> anyhow::Result<()> {
        send_json(req, 200, &json!({"ok": true}))?;
        restart_soon();
        Ok(())
    })?;
    server.fn_handler("/api/*", Method::Options, |req| -> anyhow::Result<()> {
        req.into_response(204, None, &CORS)?;
        Ok(())
    })?;
    {
        let ctx = ctx.clone();
        server.ws_handler("/api/ws", None, move |ws| -> anyhow::Result<()> {
            if ws.is_new() {
                // The detached sender waits on this (httpd) task: the first frame goes direct.
                let sender = ws.create_detached_sender()?;
                let names = ctx.settings.lock().unwrap().names.clone();
                let first = state_json(&shared::get().1, &names).to_string();
                ws.send(FrameType::Text(false), first.as_bytes())?;
                WS.lock().unwrap().push(sender);
                return Ok(());
            }
            if ws.is_closed() {
                return Ok(());
            }
            let mut buf = [0u8; 256];
            let (kind, len) = ws.recv(&mut buf)?;
            if let FrameType::Text(_) = kind {
                // Text frames carry a trailing NUL in esp-idf-svc's length.
                let text = &buf[..len.min(buf.len())];
                let text = text.strip_suffix(&[0]).unwrap_or(text);
                if let Some(cmd) = serde_json::from_slice::<CmdJson>(text).ok().and_then(|c| c.cmd()) {
                    control::post(&ctx.ctl, cmd);
                }
            }
            Ok(())
        })?;
    }
    server.fn_handler("/*", Method::Get, |req| -> anyhow::Result<()> {
        match net::phase() {
            Phase::Setup(_) => {
                let location = format!("http://{}/", net::AP_IP);
                req.into_response(302, None, &[("Location", location.as_str())])?;
                Ok(())
            }
            Phase::Normal => send(req, 404, "text/plain", b"Not found"),
        }
    })?;

    {
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("ws-push".into())
            .stack_size(6144)
            .spawn(move || {
                let mut ver = 0;
                loop {
                    let (v, snap) = shared::wait(ver, Duration::from_secs(5));
                    ver = v;
                    // Out of the list while sending: a send waits on the httpd task, which may
                    // itself be waiting for this lock (a new client).
                    let mut list = std::mem::take(&mut *WS.lock().unwrap());
                    list.retain(|s| !s.is_closed());
                    if !list.is_empty() {
                        let names = ctx.settings.lock().unwrap().names.clone();
                        let text = state_json(&snap, &names).to_string();
                        list.retain_mut(|s| s.send(FrameType::Text(false), text.as_bytes()).is_ok());
                    }
                    WS.lock().unwrap().append(&mut list);
                }
            })?;
    }
    Ok(server)
}

/// The uploaded image into the other app slot; ESP-IDF checks it (`esp_ota_end`) and makes it the
/// boot slot. The new build runs on trial until main.rs marks it valid; else the bootloader goes
/// back to this one.
fn update(req: &mut Req) -> Result<(), String> {
    let len: usize = req
        .header("Content-Length")
        .and_then(|v| v.parse().ok())
        .ok_or("no Content-Length")?;
    if len < 1024 {
        return Err("that is not a firmware image".into());
    }
    let mut ota = EspOta::new().map_err(|e| e.to_string())?;
    let mut up = ota.initiate_update().map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 4096];
    let mut done = 0usize;
    let mut first = true;
    while done < len {
        let n = match req.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                let _ = up.abort();
                return Err(format!("upload broke off: {e:?}"));
            }
        };
        // An ESP32 app image starts with 0xE9.
        if first && buf[0] != 0xE9 {
            let _ = up.abort();
            return Err("that is not an ESP32 app image (.bin)".into());
        }
        first = false;
        if let Err(e) = up.write(&buf[..n]) {
            let _ = up.abort();
            return Err(format!("writing failed: {e}"));
        }
        done += n;
    }
    if done != len {
        let _ = up.abort();
        return Err(format!("got {done} of {len} bytes"));
    }
    up.complete().map_err(|e| format!("image rejected: {e}"))?;
    log::warn!("update written ({len} bytes): restarting");
    Ok(())
}

pub fn rssi() -> Option<i8> {
    let mut info = esp_idf_svc::sys::wifi_ap_record_t::default();
    // SAFETY: valid out-pointer.
    (unsafe { esp_idf_svc::sys::esp_wifi_sta_get_ap_info(&mut info) } == 0).then_some(info.rssi)
}
