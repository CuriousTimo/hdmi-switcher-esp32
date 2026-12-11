//! Replays sniffer logs (captures/*.txt, the firmware's serial debug format) through the
//! firmware's decoder and prints every state change.
//!
//! Usage: cargo run --release -- ../../captures/*.txt

#[path = "../../hdmi-switcher/src/decoder.rs"]
mod decoder;

use decoder::{Decoder, State};

fn hex(s: &str) -> Option<u8> {
    u8::from_str_radix(s, 16).ok()
}

fn show(s: &State) -> String {
    let power = match s.power {
        Some(true) => "on",
        Some(false) => "OFF",
        None => "?",
    };
    let port = s.port.map_or("-".to_string(), |p| p.to_string());
    let src: String = match s.sources {
        Some(m) => (1..=7).map(|p| if m & (1 << (p - 1)) != 0 { char::from(b'0' + p) } else { '.' }).collect(),
        None => "???????".into(),
    };
    let sink = match s.sink {
        Some(true) => "tv",
        Some(false) => "no-tv",
        None => "?",
    };
    format!("power={power:3} port={port} ({}) sources={src} sink={sink}", s.origin.as_str())
}

fn main() {
    for path in std::env::args().skip(1) {
        let text = std::fs::read(&path).expect("read");
        let text = String::from_utf8_lossy(&text);
        println!("== {path}");
        let mut dec: Option<Decoder> = None;
        let mut last = State::default();
        let mut last_ms = 0u32;
        for line in text.lines() {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 5 {
                continue;
            }
            let (wall, Ok(ms)) = (f[0], f[1].parse::<u32>()) else { continue };
            // An ESP restart inside a log: the ms column starts again.
            if dec.is_none() || ms < last_ms {
                if dec.is_some() {
                    println!("{wall}  -- ESP restart in log");
                }
                dec = Some(Decoder::new(ms, None));
                last = State::default();
            }
            last_ms = ms;
            let d = dec.as_mut().unwrap();
            let (sw0, pw0) = (d.switches, d.state().power);
            if let (Some(addr), Some((reg, vals))) = (hex(f[2]), f[4].split_once('=')) {
                let mut data: Vec<u8> = vals.split(' ').filter_map(hex).collect();
                data.extend(f[5..].iter().filter_map(|x| hex(x)));
                if let Some(reg) = hex(reg) {
                    match f[3] {
                        "W" => d.write(ms, addr, reg, &data),
                        "R" => d.read(ms, addr, reg, &data),
                        _ => {}
                    }
                }
            }
            d.tick(ms);
            if d.switches != sw0 {
                println!("{wall}  SWITCH {}", d.state().port.unwrap());
            }
            if d.state().power == Some(false) && pw0 != Some(false) {
                println!("{wall}  SWITCH OFF");
            }
            let s = d.state();
            if s != last {
                println!("{wall}  {}", show(&s));
                last = s;
            }
        }
        if let Some(d) = dec {
            println!("   switches={} anomalies={}", d.switches, d.anomalies);
        }
    }
}
