//! Commands (from web, WebSocket, MQTT): sent as IR, then checked on the bus, and sent again when
//! the switch did not follow.

use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::time::{Duration, Instant};

use crate::decoder::Origin;
use crate::ir::{Ir, ON_OFF, PORT_CODES};
use crate::shared::{self, Snapshot};

#[derive(Clone, Copy, Debug)]
pub enum Cmd {
    Port(u8),
    Power(bool),
    Toggle,
    /// One raw 32-bit frame, sent once: no check, no retry (serial test command).
    Raw(u32),
}

/// The control channel, for the serial test commands (set once in main).
pub static CTL: std::sync::OnceLock<Control> = std::sync::OnceLock::new();

pub struct Request {
    pub cmd: Cmd,
    pub reply: Option<Sender<Result<(), String>>>,
}

pub type Control = SyncSender<Request>;

const TRIES: usize = 3;
/// The switch's bus writes come ~100 ms after the IR frame (capture 11); generous margin.
const PORT_WAIT: Duration = Duration::from_millis(900);
const POWER_WAIT: Duration = Duration::from_millis(1500);

/// Send `cmd` and wait for the result (blocks up to a few seconds).
pub fn call(ctl: &Control, cmd: Cmd) -> Result<(), String> {
    let (tx, rx) = mpsc::channel();
    ctl.try_send(Request { cmd, reply: Some(tx) })
        .map_err(|_| "busy".to_string())?;
    rx.recv_timeout(Duration::from_secs(15))
        .map_err(|_| "no answer".to_string())?
}

/// Send `cmd` without waiting.
pub fn post(ctl: &Control, cmd: Cmd) {
    let _ = ctl.try_send(Request { cmd, reply: None });
}

pub fn spawn(ir: Option<Ir>) -> std::io::Result<Control> {
    let (tx, rx) = mpsc::sync_channel::<Request>(4);
    std::thread::Builder::new()
        .name("control".into())
        .stack_size(6144)
        .spawn(move || worker(ir, rx))?;
    Ok(tx)
}

fn worker(mut ir: Option<Ir>, rx: Receiver<Request>) {
    while let Ok(req) = rx.recv() {
        let result = match ir.as_mut() {
            None => Err("IR not available".to_string()),
            Some(ir) => run(ir, req.cmd),
        };
        match &result {
            Ok(()) => log::info!("{:?}: ok", req.cmd),
            Err(e) => log::warn!("{:?}: {e}", req.cmd),
        }
        if let Some(r) = req.reply {
            let _ = r.send(result);
        }
    }
}

/// Wait until `done(snapshot)` or `timeout`.
fn wait_for(timeout: Duration, done: impl Fn(&Snapshot) -> bool) -> bool {
    let end = Instant::now() + timeout;
    let (mut ver, mut snap) = shared::get();
    loop {
        if done(&snap) {
            return true;
        }
        let now = Instant::now();
        if now >= end {
            return false;
        }
        (ver, snap) = shared::wait(ver, end - now);
    }
}

fn send(ir: &mut Ir, code: u32) -> Result<(), String> {
    ir.send(code).map_err(|e| format!("IR send failed: {e}"))
}

fn run(ir: &mut Ir, cmd: Cmd) -> Result<(), String> {
    match cmd {
        Cmd::Toggle => send(ir, ON_OFF),
        Cmd::Raw(code) => send(ir, code),
        Cmd::Power(on) => power(ir, on),
        Cmd::Port(p) => {
            if !(1..=7).contains(&p) {
                return Err("port is 1-7".into());
            }
            port(ir, p)
        }
    }
}

fn power(ir: &mut Ir, on: bool) -> Result<(), String> {
    for _ in 0..TRIES {
        let s = shared::get().1.state;
        if s.power == Some(on) {
            return Ok(());
        }
        let before = s.power;
        send(ir, ON_OFF)?;
        // Wait for a change, then look again (an unknown state may toggle the wrong way).
        wait_for(POWER_WAIT, |n| n.state.power != before && n.state.power.is_some());
    }
    if shared::get().1.state.power == Some(on) {
        Ok(())
    } else {
        Err(format!("the switch did not turn {}", if on { "on" } else { "off" }))
    }
}

fn port(ir: &mut Ir, p: u8) -> Result<(), String> {
    let s = shared::get().1;
    if !s.bus_active {
        return Err("no bus traffic: is the switch powered?".into());
    }
    if s.state.power == Some(false) {
        power(ir, true)?;
    }
    let is_there = |n: &Snapshot| {
        n.state.port == Some(p) && n.state.power == Some(true) && n.state.origin == Origin::Bus
    };
    for attempt in 0..TRIES {
        if is_there(&shared::get().1) {
            return Ok(());
        }
        let before = shared::get().1.switches;
        send(ir, PORT_CODES[usize::from(p - 1)])?;
        if wait_for(PORT_WAIT, |n| is_there(n) || n.switches != before) && is_there(&shared::get().1) {
            return Ok(());
        }
        // The switch ignores a port without a source (capture 06): no use repeating.
        if attempt == 0 && shared::get().1.state.has_source(p) == Some(false) {
            return Err(format!("no source on port {p}"));
        }
    }
    // Restored or inferred already on `p`: the switch may not announce a port it already has.
    let n = shared::get().1.state;
    if n.port == Some(p) && n.power != Some(false) {
        return Ok(());
    }
    Err(format!("the switch did not go to port {p}"))
}
