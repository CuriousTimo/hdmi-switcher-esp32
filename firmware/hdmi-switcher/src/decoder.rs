//! The switch state from the switch MCU's I2C traffic. Pure logic, no ESP-IDF: the replay tool
//! (`firmware/decoder-replay`) runs the same file on the Mac against the captures.
//!
//! Rules (docs/how-it-works.md), found from bus captures:
//! - `0x38` drives OUT; its input 3 is the output of `0x39`.
//! - A switch ends with the `EA` write to `0x38`. Port = `0x38 EA` (01→6, 02→7, 04→5), or when that
//!   is `08` (cascade): `0x39 EA` (01→3, 02→4, 04→2, 08→1).
//! - Off: `C4=8A` (on both chips; `0x38` is used). On: `C4=82`, then the EA writes of the last port.
//! - `F7[3:0]` = source present per input (bit = 1 << input, same order as EA); `0x38` bit 3 is
//!   the cascade and means nothing.
//! - `0x38 F5` bit 0 = OUT (TV) hot-plug.
//! - `CA`/`EA` are never read. The bank-FB block (`R F2`) of `0x39` is polled only while `0x39` is
//!   in the path (ports 1-4). After an ESP restart that, plus `F7`, can name the port when the chip
//!   in use has exactly one source (the switch never sits on a port without a source).

pub const CHIP_IN: u8 = 0x39; // inputs of ports 1-4
pub const CHIP_OUT: u8 = 0x38; // inputs of ports 5-7 + cascade, drives OUT

/// How long an `F7`/`F5` value must hold before it counts (they wobble while a source locks).
pub const SETTLE_MS: u32 = 200;
/// After a restart: how long to watch the polling before inferring a port.
pub const INFER_AFTER_MS: u32 = 1500;
/// A polled block counts as "polled now" when seen this recently (the poll loop is ~6 ms).
const POLL_RECENT_MS: u32 = 300;

/// Port per input bit (bit n = input n), for each chip. 0 = no port (cascade).
const PORTS_39: [u8; 4] = [3, 4, 2, 1];
const PORTS_38: [u8; 4] = [6, 7, 5, 0];

const MASK_1_4: u8 = 0b000_1111;
const MASK_5_7: u8 = 0b111_0000;

/// Where `port` (and `power`) come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Origin {
    #[default]
    Unknown,
    /// Kept in RTC memory over an ESP restart: probably right, not seen.
    Restored,
    /// From `F7` and the polling after a restart: right unless a second source is on that chip.
    Inferred,
    /// Seen on the bus.
    Bus,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Unknown => "unknown",
            Origin::Restored => "restored",
            Origin::Inferred => "inferred",
            Origin::Bus => "bus",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct State {
    /// `None` until seen (or restored).
    pub power: Option<bool>,
    /// The selected port 1-7; while off: the port it returns to.
    pub port: Option<u8>,
    pub origin: Origin,
    /// Bit `n - 1` = a source with signal on port `n`.
    pub sources: Option<u8>,
    /// OUT connected (TV or dummy plug).
    pub sink: Option<bool>,
}

impl State {
    pub fn has_source(&self, port: u8) -> Option<bool> {
        self.sources.map(|s| s & (1 << (port - 1)) != 0)
    }
}

pub fn port_of(ea39: u8, ea38: u8) -> Option<u8> {
    fn input(ea: u8) -> Option<usize> {
        match ea {
            0x01 => Some(0),
            0x02 => Some(1),
            0x04 => Some(2),
            0x08 => Some(3),
            _ => None,
        }
    }
    let i38 = input(ea38)?;
    if i38 == 3 {
        Some(PORTS_39[input(ea39)?])
    } else {
        Some(PORTS_38[i38])
    }
}

fn sources_of(f7_39: u8, f7_38: u8) -> u8 {
    let mut m = 0u8;
    for bit in 0..4 {
        if f7_39 & (1 << bit) != 0 {
            m |= 1 << (PORTS_39[bit] - 1);
        }
        if f7_38 & (1 << bit) != 0 && PORTS_38[bit] != 0 {
            m |= 1 << (PORTS_38[bit] - 1);
        }
    }
    m
}

#[derive(Default)]
struct Settled {
    value: Option<u8>,
    cand: Option<u8>,
    since: u32,
}

impl Settled {
    fn feed(&mut self, ms: u32, v: u8) {
        if self.cand != Some(v) {
            self.cand = Some(v);
            self.since = ms;
        }
    }

    /// True when the value changed.
    fn settle(&mut self, ms: u32) -> bool {
        match self.cand {
            Some(c) if self.value != Some(c) && ms.wrapping_sub(self.since) >= SETTLE_MS => {
                self.value = Some(c);
                true
            }
            _ => false,
        }
    }
}

pub struct Decoder {
    state: State,
    ea39: u8,
    ea38: u8,
    f7_39: Settled,
    f7_38: Settled,
    f5: Settled,
    polled_39: Option<u32>,
    polled_38: Option<u32>,
    start: u32,
    restored_port: Option<u8>,
    /// Switches seen on the bus (EA writes to 0x38 that name a port).
    pub switches: u32,
    /// EA combinations that name no port (should stay 0).
    pub anomalies: u32,
}

impl Decoder {
    pub fn new(ms: u32, restored: Option<(Option<bool>, Option<u8>)>) -> Self {
        let mut state = State::default();
        if let Some((power, port)) = restored {
            state.power = power;
            state.port = port;
            state.origin = Origin::Restored;
        }
        Decoder {
            state,
            ea39: 0,
            ea38: 0,
            f7_39: Settled::default(),
            f7_38: Settled::default(),
            f5: Settled::default(),
            polled_39: None,
            polled_38: None,
            start: ms,
            restored_port: restored.and_then(|r| r.1),
            switches: 0,
            anomalies: 0,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    /// A write of `data` starting at register `reg`.
    pub fn write(&mut self, _ms: u32, addr: u8, reg: u8, data: &[u8]) {
        for (i, &v) in data.iter().enumerate() {
            let r = reg.wrapping_add(i as u8);
            match (addr, r) {
                (CHIP_IN, 0xEA) => self.ea39 = v,
                (CHIP_OUT, 0xEA) => {
                    self.ea38 = v;
                    if v != 0 {
                        match port_of(self.ea39, v) {
                            Some(p) => {
                                self.state.port = Some(p);
                                self.state.power = Some(true);
                                self.state.origin = Origin::Bus;
                                self.switches = self.switches.wrapping_add(1);
                            }
                            None => self.anomalies = self.anomalies.wrapping_add(1),
                        }
                    }
                }
                (CHIP_OUT, 0xC4) => match v {
                    0x8A => self.state.power = Some(false),
                    0x82 => self.state.power = Some(true),
                    _ => {}
                },
                _ => {}
            }
        }
    }

    /// A read of `data` starting at register `reg`.
    pub fn read(&mut self, ms: u32, addr: u8, reg: u8, data: &[u8]) {
        for (i, &v) in data.iter().enumerate() {
            let r = reg.wrapping_add(i as u8);
            match (addr, r) {
                (CHIP_IN, 0xF7) => self.f7_39.feed(ms, v),
                (CHIP_OUT, 0xF7) => self.f7_38.feed(ms, v),
                (CHIP_OUT, 0xF5) => self.f5.feed(ms, v),
                (CHIP_IN, 0xF2) => self.polled_39 = Some(ms),
                (CHIP_OUT, 0xF2) => self.polled_38 = Some(ms),
                _ => {}
            }
        }
    }

    /// Call often (each batch of events, and at least every few ms of wall time).
    pub fn tick(&mut self, ms: u32) {
        let a = self.f7_39.settle(ms);
        let b = self.f7_38.settle(ms);
        if a || b {
            if let (Some(x), Some(y)) = (self.f7_39.value, self.f7_38.value) {
                self.state.sources = Some(sources_of(x, y));
            }
        }
        if self.f5.settle(ms) {
            self.state.sink = self.f5.value.map(|v| v & 1 != 0);
        }
        if self.state.origin != Origin::Bus {
            self.infer(ms);
        }
    }

    fn infer(&mut self, ms: u32) {
        if self.state.power == Some(false) || ms.wrapping_sub(self.start) < INFER_AFTER_MS {
            return;
        }
        let Some(sources) = self.state.sources else { return };
        let recent = |t: Option<u32>| t.is_some_and(|t| ms.wrapping_sub(t) <= POLL_RECENT_MS);
        if !recent(self.polled_38) {
            return; // not polling (yet): nothing to go on
        }
        let group = if recent(self.polled_39) { MASK_1_4 } else { MASK_5_7 };
        let cands = sources & group;
        if let Some(p) = self.restored_port {
            if cands & (1 << (p - 1)) != 0 {
                return; // the restored port fits: keep it as restored
            }
        }
        if cands.count_ones() == 1 {
            self.state.port = Some(cands.trailing_zeros() as u8 + 1);
            self.state.origin = Origin::Inferred;
        } else if self.state.origin != Origin::Unknown {
            self.state.port = None;
            self.state.origin = Origin::Unknown;
        }
        self.restored_port = None;
    }
}
