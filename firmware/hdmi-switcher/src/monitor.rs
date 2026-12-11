//! Core 0 side of the sniffer: turns the ring's events into transactions, feeds the [`Decoder`],
//! publishes the state ([`crate::shared`]) and writes a debug log of the bus on UART0 (the format
//! of captures/*.txt).
//!
//! Commands over USB serial (921600 baud), one per line:
//!   a = print every transaction, c = changes only (default), s = stats only,
//!   q XX = toggle quiet register XX, d = dump register shadow, r = reset shadow.

use core::fmt::Write as _;
use core::ptr::null_mut;

use esp_idf_svc::sys;

use crate::decoder::{Decoder, Origin};
use crate::shared;
use crate::sniffer::{self, EV_BYTE, EV_PARTIAL, EV_RSTART, EV_START, EV_STOP};

const UART: sys::uart_port_t = 0;

pub fn now_ms() -> u32 {
    // SAFETY: plain getter.
    (unsafe { sys::esp_timer_get_time() } / 1000) as u32
}

// ---------------------------------------------------------------- state kept over a restart
// RTC slow memory keeps its contents over a software restart (OTA, crash), not over power loss.
#[unsafe(link_section = ".rtc_noinit.hdmi")]
static mut RTC_SAVED: u32 = 0;
const RTC_MAGIC: u32 = 0x4D5A_0000;

fn rtc_save(power: Option<bool>, port: Option<u8>) {
    let p = match power {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    let v = RTC_MAGIC | (p << 8) | port.unwrap_or(0) as u32;
    // SAFETY: only this thread touches RTC_SAVED after start.
    unsafe { core::ptr::addr_of_mut!(RTC_SAVED).write_volatile(v) };
}

/// The state saved before a software restart; `None` after power-on.
fn rtc_restore() -> Option<(Option<bool>, Option<u8>)> {
    // SAFETY: plain getter.
    let reason = unsafe { sys::esp_reset_reason() };
    if reason == sys::esp_reset_reason_t_ESP_RST_POWERON || reason == sys::esp_reset_reason_t_ESP_RST_BROWNOUT {
        return None;
    }
    // SAFETY: read once at start, before the monitor thread writes it.
    let v = unsafe { core::ptr::addr_of!(RTC_SAVED).read_volatile() };
    if v & 0xFFFF_0000 != RTC_MAGIC {
        return None;
    }
    let power = match (v >> 8) & 0xFF {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    };
    let port = match v & 0xFF {
        p @ 1..=7 => Some(p as u8),
        _ => None,
    };
    Some((power, port))
}

// ---------------------------------------------------------------- output
struct Out {
    line: String,
}

impl Out {
    fn flush(&mut self) {
        if !self.line.is_empty() {
            // SAFETY: valid buffer; blocks while the TX ring is full (backpressure).
            unsafe { sys::uart_write_bytes(UART, self.line.as_ptr() as *const _, self.line.len()) };
            self.line.clear();
        }
    }
}

macro_rules! outln {
    ($o:expr, $($arg:tt)*) => {{
        let _ = write!($o.line, $($arg)*);
        $o.line.push('\n');
        $o.flush();
    }};
}

#[derive(PartialEq, Clone, Copy)]
enum Mode {
    All,
    Changes,
    Stats,
}

struct Shadow {
    v: [u8; 256],
    known: [bool; 256],
    ptr: u8,
}

impl Shadow {
    const fn new() -> Self {
        Shadow { v: [0; 256], known: [false; 256], ptr: 0 }
    }
}

struct Monitor {
    out: Out,
    mode: Mode,
    quiet: [bool; 256],
    s38: Shadow,
    s39: Shadow,
    dec: Decoder,
    tx_active: bool,
    tx_n: usize,
    tx_b: [u8; 40],
    tx_nack0: bool,
    tx_partial: bool,
    tx_t: u32,
    pend: Option<(u8, u8)>,
    c_tx: u32,
    c_nack: u32,
    c_partial: u32,
    c_other: u32,
}

impl Monitor {
    fn shadow(&mut self, addr: u8) -> Option<&mut Shadow> {
        match addr {
            0x38 => Some(&mut self.s38),
            0x39 => Some(&mut self.s39),
            _ => None,
        }
    }

    fn hexlist(&mut self, b: &[u8]) {
        for (i, x) in b.iter().enumerate() {
            let _ = write!(self.out.line, "{}{:02X}", if i > 0 { " " } else { "" }, x);
        }
    }

    fn finish_tx(&mut self, followed_by_rstart: bool) {
        if !self.tx_active {
            return;
        }
        self.tx_active = false;
        self.c_tx += 1;
        if self.tx_partial {
            self.c_partial += 1;
        }
        let n = self.tx_n;
        if n == 0 {
            return;
        }
        let b = self.tx_b;
        let addr = b[0] >> 1;
        let rd = b[0] & 1 != 0;
        let ms = self.tx_t;
        let mode = self.mode;
        if self.tx_nack0 {
            self.c_nack += 1;
            if mode != Mode::Stats {
                outln!(self.out, "{} # NACK addr {:02X} {}", ms, addr, if rd { 'R' } else { 'W' });
            }
            return;
        }
        if self.shadow(addr).is_none() {
            self.c_other += 1;
            if mode != Mode::Stats {
                let _ = write!(self.out.line, "{} {:02X} {} ", ms, addr, if rd { 'R' } else { 'W' });
                self.hexlist(&b[1..n]);
                self.out.line.push('\n');
                self.out.flush();
            }
            return;
        }
        // A partial transaction carries a cut-off last byte: keep it away from the decoder.
        let clean = !self.tx_partial;
        if !rd {
            if n < 2 {
                return; // address only (cut off): nothing to keep
            }
            if n == 2 {
                self.shadow(addr).unwrap().ptr = b[1];
                if followed_by_rstart {
                    self.pend = Some((addr, b[1]));
                } else if mode == Mode::All {
                    outln!(self.out, "{} {:02X} P {:02X}", ms, addr, b[1]);
                }
                return;
            }
            let reg = b[1];
            if clean {
                self.dec.write(ms, addr, reg, &b[2..n]);
            }
            let mut show = mode == Mode::All;
            let quiet = self.quiet;
            let s = self.shadow(addr).unwrap();
            for (i, &v) in b[2..n].iter().enumerate() {
                let r = reg.wrapping_add(i as u8) as usize;
                if mode == Mode::Changes && !quiet[r] && (r == 0xCA || r == 0xEA || !s.known[r] || s.v[r] != v) {
                    show = true;
                }
                s.v[r] = v;
                s.known[r] = true;
            }
            s.ptr = reg.wrapping_add((n - 2) as u8);
            if show {
                let _ = write!(self.out.line, "{} {:02X} W {:02X}=", ms, addr, reg);
                self.hexlist(&b[2..n]);
                self.out.line.push('\n');
                self.out.flush();
            }
            if mode != Mode::Stats {
                for (i, &v) in b[2..n].iter().enumerate() {
                    if reg.wrapping_add(i as u8) == 0xEA {
                        let (e39, e38) = (self.s39.v[0xEA], self.s38.v[0xEA]);
                        let port = crate::decoder::port_of(e39, e38).map_or(0, i32::from);
                        outln!(self.out, "{} ## {:02X} EA={:02X}  (EA 39={:02X} 38={:02X} -> port {})",
                            ms, addr, v, e39, e38, port);
                    }
                }
            }
            return;
        }
        let pend = self.pend.take();
        let quiet = self.quiet;
        let s = self.shadow(addr).unwrap();
        let reg = match pend {
            Some((a, r)) if a == addr => r,
            _ => s.ptr,
        };
        let mut show = mode == Mode::All;
        for (i, &v) in b[1..n].iter().enumerate() {
            let r = reg.wrapping_add(i as u8) as usize;
            if mode == Mode::Changes && !quiet[r] && (!s.known[r] || s.v[r] != v) {
                show = true;
            }
            s.v[r] = v;
            s.known[r] = true;
        }
        s.ptr = reg.wrapping_add((n - 1) as u8);
        if clean {
            self.dec.read(ms, addr, reg, &b[1..n]);
        }
        if show {
            let _ = write!(self.out.line, "{} {:02X} R {:02X}=", ms, addr, reg);
            self.hexlist(&b[1..n]);
            self.out.line.push('\n');
            self.out.flush();
        }
    }

    fn handle(&mut self, ev: u32) {
        match ev >> 24 {
            t @ (EV_START | EV_RSTART) => {
                self.finish_tx(t == EV_RSTART);
                if t == EV_START {
                    self.pend = None;
                }
                self.tx_active = true;
                self.tx_n = 0;
                self.tx_nack0 = false;
                self.tx_partial = false;
                self.tx_t = now_ms();
            }
            EV_BYTE => {
                if self.tx_active && self.tx_n < self.tx_b.len() {
                    if self.tx_n == 0 {
                        self.tx_nack0 = (ev >> 8) & 1 != 0;
                    }
                    self.tx_b[self.tx_n] = ev as u8;
                    self.tx_n += 1;
                }
            }
            EV_PARTIAL => self.tx_partial = true,
            EV_STOP => self.finish_tx(false),
            _ => {}
        }
    }

    fn dump(&mut self) {
        for addr in [0x39u8, 0x38] {
            outln!(self.out, "# shadow {:02X}:", addr);
            let s = if addr == 0x38 { &self.s38 } else { &self.s39 };
            let mut cnt = 0;
            let mut line = String::new();
            for r in 0..256 {
                if s.known[r] {
                    let _ = write!(line, " {:02X}={:02X}", r, s.v[r]);
                    cnt += 1;
                    if cnt % 12 == 0 {
                        line.push('\n');
                    }
                }
            }
            if !line.ends_with('\n') {
                line.push('\n');
            }
            self.out.line.push_str(&line);
            self.out.flush();
        }
    }

    fn command(&mut self, c: &str) {
        let c = c.trim();
        match c.chars().next() {
            Some('a') => { self.mode = Mode::All; outln!(self.out, "# mode all"); }
            Some('c') => { self.mode = Mode::Changes; outln!(self.out, "# mode changes"); }
            Some('s') => { self.mode = Mode::Stats; outln!(self.out, "# mode stats"); }
            Some('q') => {
                if let Ok(r) = u8::from_str_radix(c[1..].trim(), 16) {
                    self.quiet[r as usize] = !self.quiet[r as usize];
                    outln!(self.out, "# quiet {:02X} {}", r, if self.quiet[r as usize] { "on" } else { "off" });
                }
            }
            Some('d') => self.dump(),
            // IR test: i N = port N (MSB first, as the codes are written), j N = the same code
            // bit-reversed (LSB first); N = p: on/off. One frame, no retry.
            Some(k @ ('i' | 'j')) => {
                let arg = c[1..].trim();
                let code = match arg {
                    "p" => Some(crate::ir::ON_OFF),
                    _ => arg.parse::<usize>().ok().filter(|n| (1..=7).contains(n)).map(|n| crate::ir::PORT_CODES[n - 1]),
                };
                match (code, crate::control::CTL.get()) {
                    (Some(code), Some(ctl)) => {
                        let code = if k == 'j' { code.reverse_bits() } else { code };
                        outln!(self.out, "# IR {} {:08X}", arg, code);
                        crate::control::post(ctl, crate::control::Cmd::Raw(code));
                    }
                    (None, _) => outln!(self.out, "# IR: i 1-7 | i p (MSB first), j ... (LSB first)"),
                    (_, None) => outln!(self.out, "# IR: control not ready"),
                }
            }
            Some('r') => { self.s38 = Shadow::new(); self.s39 = Shadow::new(); outln!(self.out, "# shadow reset"); }
            _ => outln!(self.out, "# commands: a=all  c=changes (default)  s=stats only  q XX=toggle quiet reg  d=dump shadow  r=reset shadow  i N/j N=IR port N (MSB/LSB first), i p=on/off  ?=help"),
        }
    }
}

/// Install the UART driver (call on core 0, before [`sniffer::start`]).
pub fn init_uart() {
    // SAFETY: plain driver calls with valid arguments.
    unsafe {
        sys::uart_driver_install(UART, 1024, 16384, 0, null_mut(), 0);
        sys::uart_set_baudrate(UART, 921600);
    }
}

/// The monitor loop; never returns. Run it in its own thread.
pub fn run(pin_sda: u32, pin_scl: u32) -> ! {
    let restored = rtc_restore();
    let mut m = Monitor {
        out: Out { line: String::with_capacity(512) },
        mode: Mode::Changes,
        quiet: [false; 256],
        s38: Shadow::new(),
        s39: Shadow::new(),
        dec: Decoder::new(now_ms(), restored),
        tx_active: false,
        tx_n: 0,
        tx_b: [0; 40],
        tx_nack0: false,
        tx_partial: false,
        tx_t: 0,
        pend: None,
        c_tx: 0,
        c_nack: 0,
        c_partial: 0,
        c_other: 0,
    };
    for r in [0x05, 0xF3, 0xF4] {
        m.quiet[r] = true;
    }
    outln!(m.out, "\n# hdmi-switcher {} sniffer: SDA=GPIO{} SCL=GPIO{}, listen only; restored {:?}",
        env!("CARGO_PKG_VERSION"), pin_sda, pin_scl, restored);
    m.command("?");

    let mut last_stats = now_ms();
    let mut last_sec = last_stats;
    let (mut p_tx, mut p_bytes, mut sec_tx) = (0u32, 0u32, 0u32);
    let mut cmd = String::new();
    let mut rx = [0u8; 64];
    let mut snap = shared::get().1;
    loop {
        for _ in 0..4096 {
            match sniffer::pop() {
                Some(ev) => m.handle(ev),
                None => break,
            }
        }
        let now = now_ms();
        m.dec.tick(now);

        // SAFETY: valid buffer, no wait.
        let n = unsafe { sys::uart_read_bytes(UART, rx.as_mut_ptr() as *mut _, rx.len() as u32, 0) };
        for &ch in rx.iter().take(n.max(0) as usize) {
            if ch == b'\n' || ch == b'\r' {
                if !cmd.is_empty() {
                    let s = core::mem::take(&mut cmd);
                    m.command(&s);
                }
            } else if cmd.len() < 32 {
                cmd.push(ch as char);
            }
        }

        let st = sniffer::stats();
        if now.wrapping_sub(last_sec) >= 1000 {
            let tx_per_s = m.c_tx.wrapping_sub(sec_tx);
            sec_tx = m.c_tx;
            last_sec = now;
            snap.bus_active = tx_per_s > 0;
            snap.tx_per_s = tx_per_s;
            snap.drop = st.drop;
            snap.glitch = st.glitch;
            snap.partial = m.c_partial;
        }
        let state = m.dec.state();
        if state != snap.state {
            let o = snap.state;
            if (state.power, state.port) != (o.power, o.port) && state.origin != Origin::Unknown {
                rtc_save(state.power, state.port);
            }
            if state.origin == Origin::Bus && (state.power, state.port) != (o.power, o.port) {
                outln!(m.out, "{} ## state power={:?} port={:?}", now, state.power, state.port);
            }
        }
        snap.state = state;
        snap.anomalies = m.dec.anomalies;
        snap.switches = m.dec.switches;
        shared::publish(snap);

        if now.wrapping_sub(last_stats) >= 5000 {
            let dt = now.wrapping_sub(last_stats) as f32 / 1000.0;
            let (s39, s38) = (&m.s39, &m.s38);
            let line = format!(
                "{} # stats tx/s={:.0} bytes/s={:.0} drop={} glitch={} partial={} nack={} other={} maxfill={} stalls={} EA39={:02X} EA38={:02X} F7_39={:02X} F7_38={:02X}",
                now, (m.c_tx - p_tx) as f32 / dt, st.bytes.wrapping_sub(p_bytes) as f32 / dt,
                st.drop, st.glitch, m.c_partial, m.c_nack, m.c_other, st.maxfill, st.stalls,
                s39.v[0xEA], s38.v[0xEA], s39.v[0xF7], s38.v[0xF7]);
            outln!(m.out, "{}", line);
            p_tx = m.c_tx;
            p_bytes = st.bytes;
            last_stats = now;
        }
        // Always give core 0 back for a tick: the ring holds ~290 ms, the idle task must run.
        // SAFETY: plain FreeRTOS delay.
        unsafe { sys::vTaskDelay(1) };
    }
}
