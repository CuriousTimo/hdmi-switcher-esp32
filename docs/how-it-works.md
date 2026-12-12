# How it works

The switch is controlled by a small MCU (Geehy APM32F003, U3) that talks I2C to two Lontium LT8641UX switch chips. That bus is on header **J3** (CSCL, CSDA, GND). The ESP32 only listens: it never drives the bus, so the switch behaves exactly as before.

## The two chips

| I2C address | Inputs | Notes |
|---|---|---|
| `0x39` | ports 1–4 | its output feeds input 3 of `0x38` (cascade) |
| `0x38` | ports 5–7, plus the cascade | drives OUT |

## Registers the firmware uses

| Register | Meaning |
|---|---|
| `EA` (write) | input select; a port change ends with the `EA` write to `0x38` |
| `C4` (write) | `8A` = off, `82` = on |
| `F7` (read, bits 3:0) | a source with signal, one bit per input |
| `F5` on `0x38` (read, bit 0) | OUT connected (TV hot-plug) |

Port from `EA`:

| `0x38 EA` | Port | | `0x39 EA` (when `0x38 EA` = `08`) | Port |
|---|---|---|---|---|
| `01` | 6 | | `01` | 3 |
| `02` | 7 | | `02` | 4 |
| `04` | 5 | | `04` | 2 |
| `08` | cascade → see `0x39` | | `08` | 1 |

`F7` and `F5` wobble while a source locks, so a value counts only after it holds for 200 ms. Bit 3 of `0x38 F7` is the cascade and is ignored.

## Switching by IR

The ESP32 sends the switch's own NEC remote codes, but not as light. GPIO25 is wired through 1 kΩ to the OUT line of the IR receiver (`CN10`), which carries the decoded signal: active low, no 38 kHz carrier. The pin is open-drain and only pulls low, so the receiver and the remote keep working.

| Button | Code (sent MSB first) |
|---|---|
| port 1 … 7 | `01FEA05F` `01FEE01F` `01FE10EF` `01FE906F` `01FED827` `01FE58A7` `01FE7887` |
| on/off | `01FE48B7` |

Timing (RMT): 9 ms mark, 4.5 ms space, then per bit a 560 µs mark and a 560 µs (0) or 1690 µs (1) space. Sent LSB first, the switch ignores the codes.

After each command the firmware waits for the matching write on the bus (900 ms for a port, 1.5 s for power) and sends again if it does not come, up to 3 times. The switch ignores a command that arrives too soon after the previous switch.

## After the ESP32 restarts

`EA` and `C4` are only written on a change, never read. So after a restart the firmware has to work out the port another way:

- **Software restart** (update, crash): the last state is kept in RTC memory and restored.
- **Power loss**: the MCU polls a register block of `0x39` only while `0x39` is in the path (ports 1–4). Together with `F7` that names the port when the chip in use has exactly one source. Otherwise the port shows as unknown until the next switch.

## Checking the decoder

`firmware/decoder-replay` runs the firmware's own `decoder.rs` on a computer against recorded bus logs:

```sh
cd firmware/decoder-replay
cargo run --release -- ../../captures/*.txt
```

`captures/11-rust-all-transitions.txt` holds every switch between ports 1, 2, 5 and 7 in both directions. `captures/10-tv-p7.txt` covers the TV cable pulled and put back (the switch turns off and on), and sources removed one by one (when the active one goes, the switch moves to the next port with a source).
