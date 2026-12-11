//! The state the monitor publishes and everything else (control, web, MQTT) reads or waits on.

use std::sync::{Condvar, Mutex};
use std::time::Duration;

use crate::decoder::{Origin, State};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub state: State,
    /// The switch MCU talks on the bus (transactions in the last second).
    pub bus_active: bool,
    pub tx_per_s: u32,
    pub drop: u32,
    pub glitch: u32,
    pub partial: u32,
    pub anomalies: u32,
    pub switches: u32,
}

impl Snapshot {
    const fn empty() -> Self {
        Snapshot {
            state: State {
                power: None,
                port: None,
                origin: Origin::Unknown,
                sources: None,
                sink: None,
            },
            bus_active: false,
            tx_per_s: 0,
            drop: 0,
            glitch: 0,
            partial: 0,
            anomalies: 0,
            switches: 0,
        }
    }
}

struct Inner {
    version: u32,
    snap: Snapshot,
}

static INNER: Mutex<Inner> = Mutex::new(Inner {
    version: 0,
    snap: Snapshot::empty(),
});
static CHANGED: Condvar = Condvar::new();

/// Store a new snapshot; wakes the waiters when anything differs.
pub fn publish(snap: Snapshot) {
    let mut g = INNER.lock().unwrap();
    if g.snap != snap {
        g.snap = snap;
        g.version = g.version.wrapping_add(1);
        CHANGED.notify_all();
    }
}

pub fn get() -> (u32, Snapshot) {
    let g = INNER.lock().unwrap();
    (g.version, g.snap)
}

/// Wait until the version differs from `seen`, or `timeout`; returns the current one either way.
pub fn wait(seen: u32, timeout: Duration) -> (u32, Snapshot) {
    let g = INNER.lock().unwrap();
    let (g, _) = CHANGED
        .wait_timeout_while(g, timeout, |g| g.version == seen)
        .unwrap();
    (g.version, g.snap)
}
