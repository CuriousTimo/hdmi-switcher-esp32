# How the switch was reverse engineered

The switch worked fine as a switch. What it lacked was a way to tell Home Assistant which port is active and a reliable way to change it. The goal was to add both without replacing or reflashing anything on the switch. Its own MCU stays in charge; the ESP32 only listens, and sends the same IR codes the remote does.

This page describes how that went: reading the board, sniffing the I2C bus, decoding what the MCU tells the two HDMI chips, and injecting IR. At the end is the approach in short, for anyone taking on a similar device.

## 1. Read the board first

Before any probe went on the board, the photos were read part by part:

- Two Lontium **LT8641UX** chips. The LT8641UX is a 4-input HDMI switch, so 7 ports means two of them, with one feeding the other.
- A small MCU, a Geehy **APM32F003** (U3), next to three labelled headers:
  - **J1** `GND`, `UART_TX`: a serial output.
  - **J2** `NRST`, `ICPCLK`, `ICPDAT`, `VDD`: the MCU's programming port.
  - **J3** `CSCL`, `CSDA`, `GND`: the control I2C bus, between the MCU and the Lontium chips.
- `CN10`, labelled `IR`: the IR receiver.

J1 stayed silent while switching ports, so it was no help. J3 was the place to listen: whatever the MCU decides, it has to tell the Lontium chips over that bus.

## 2. The first capture: what the bus looks like

The first recording was made with a logic analyser on J3 and exported from PulseView: 46,667 I2C transactions, all to two addresses, `0x38` and `0x39`. During the recording the port was switched 3 → 6 → 7 → 3.

Most of the traffic is a polling loop that never stops. Every few milliseconds the MCU reads a handful of status registers on both chips (`F7`, `F5`, a block behind a bank select at `05`, and others). Hidden in that stream, each port change is a short burst of writes. The same steps appeared every time:

1. A few preparation writes on each chip (`A6`, `C4`, `CB`, a pulse on `02`).
2. `EA=00` on both chips.
3. A write to `CA` on the chip whose input changes.
4. `EA` set to its new value on both chips, `0x39` first and then `0x38`.
5. Often, a while later, a long sweep of `D6` values with reads in between. This looked like equaliser training, not port selection.

From those three switches came two hypotheses. They were written down as hypotheses, to be tested:

- **`CA` bits 7:6 select an input, and `EA` is the same choice as a one-hot value** (`1 << input`).
- **`0x38` drives the output, and its input 3 is the output of `0x39`.** Port 3 needed `0x39` on input 0 *and* `0x38` on input 3.

An earlier attempt with an Arduino sniffer had reported two different register values for port 3. The capture explained that. The two `EA` writes come within the same millisecond, and the old sniffer printed after the first one and missed the second. It had seen a "variant" that the switch was never in.

## 3. One question per capture

To test the hypotheses, the logic analyser was replaced by a dedicated debug sniffer on an ESP32. It was listen-only on J3, with Wi-Fi off, and it logged the bus over USB to a script on the Mac: by default only the registers that changed, and every transaction when asked. The bus runs at about 160 kHz with around 7,000 transactions a second, all day.

Each capture after that had one question, and each action was written down with its time, so every event in the log could be matched to what was done:

| Capture | Question | Answer |
|---|---|---|
| 02 | Do ports 1, 2, 5 and 7 follow the proposed mapping? | Yes. `F7` matches exactly the ports with a source. |
| 03 | What happens when a source moves to another port? | Unplugging an inactive source changes only `F7`. Plugging one in switches to it at once, with the same write sequence as a remote press. An IR command sent 0.8 s after the previous one was ignored. |
| 04 | Does the front button look different? | No: same sequence. The button steps to the next port with a source. |
| 05 | What if the active source goes away? | The switch moves to the next port with a source. |
| 06, 07 | Every port from every other port | Every switch matched. The sequence depends only on the target port, never on the previous one. |
| 08 | Can the port be read back while idle? | No. `CA` and `EA` are never read, and no polled register holds the port number. |
| 08 | Power off and on by remote | Off = `C4=8A` on both chips. On = `C4=82`, then the last port. |
| 09, 10 | TV unplugged, TV in standby, all sources removed | `0x38 F5` bit 0 is the TV hot-plug. A TV in standby keeps it set. Losing the TV, or the last source, turns the switch off. |

That gave the full picture:

- **Port** = `0x38 EA` (`01`→6, `02`→7, `04`→5). When `0x38 EA` is `08`, it is `0x39 EA` instead (`01`→3, `02`→4, `04`→2, `08`→1).
- **Every** change of port, whether from the remote, the front button, a source appearing or the active source disappearing, ends with the same write: `EA` on `0x38`. That one write is the moment to decide on. The firmware does not need to know what caused the switch.
- **`F7` bits 3:0** are "source present" per input. Bit 3 on `0x38` is the cascade and means nothing.
- **Off and on** show up as writes to `C4`.

The analysis of each capture was saved next to the recording. The raw logs became test data later.

## 4. Sniffing I2C in software

The ESP32's I2C hardware is made to take part in a bus. This firmware only has to watch one, so it reads the two pins itself:

- One core is given over to it entirely. A tight loop on core 1 reads the GPIO input register with interrupts masked, and finds START, repeated START, each byte with its ACK, and STOP. The events go into a ring buffer, and core 0 does everything else: decoding, Wi-Fi, MQTT, the web page.
- The loop and everything it calls live in IRAM, so it never waits for flash.
- One snag: when the other core writes flash (settings, a firmware update), ESP-IDF wants to stop core 1 by running a task on it, which can never happen in a loop with interrupts masked. The firmware wraps those calls at link time. The loop runs the request itself in a quiet gap on the bus, then picks the bus up again. A transaction cut by that is marked partial.
- Both pins are inputs without pull-ups and are never driven.

The Rust version was checked the same way as the C debug sniffer. Capture 11 has 13 port switches sent from Home Assistant covering every transition between four ports, in both directions. It shows all 13 with the right port, no dropped or broken transactions in about 200 seconds, and the ring buffer never more than 32 entries full out of 8,192.

The decoder that turns transactions into "port 5, TV connected, sources on 1, 2, 5, 7" is plain logic with no ESP-IDF in it. A small tool (`firmware/decoder-replay`) runs the same source file on a computer against the recorded captures. That way every change to the decoder can be checked against real bus traffic without touching the hardware.

## 5. The port after a restart

Capture 08 left one problem. The MCU writes the port on a change and never reads it back, so an ESP32 that just started does not know the port. Two things help:

- After a software restart (an update or a crash) the last state is kept in RTC memory.
- After power loss, the polling itself gives a clue. The MCU polls one block of `0x39` registers only while `0x39` is in the signal path (ports 1–4). Together with `F7` that names the port when the chip in use has exactly one source, since the switch never sits on a port without a source. Otherwise the port shows as unknown until the next switch.

## 6. Switching: the switch's own IR codes, without an IR LED

To change ports, the ESP32 could have written to the bus. It does not: that would put a second master on a bus the MCU expects to own. Instead it uses the path the switch already has: the IR receiver.

- The IR codes were already known, because Home Assistant had been switching the switch with an IR blaster. They are NEC codes; all eight start with `01FE`.
- Rather than adding an IR LED that has to point at the window, the ESP32 is wired to the **OUT line of the switch's IR receiver**. That line carries the decoded signal, active low, without the 38 kHz carrier. GPIO25 drives it through 1 kΩ as open-drain: it only ever pulls the line low and otherwise lets go. The receiver and the remote keep working as before.
- The ESP32's RMT peripheral times the frame: 9 ms lead mark, 4.5 ms space, then 32 bits of 560 µs marks with short or long spaces.
- **The bit order was tested, not assumed.** Over the serial console, the port 1 code was sent MSB first and the bus showed the switch going to port 1. The same code sent bit-reversed, LSB first, produced no bus activity at all. MSB first is the right order.

Because the bus shows every switch, each command is checked: after an IR frame the firmware waits for the matching `EA` write, and sends again if it does not come (up to 3 tries). That matters because capture 03 showed the switch ignoring an IR command sent shortly after the previous switch.

The ESP32 is powered from the switch's own 3.3 V, so it starts and stops with the switch.

## The approach in short

What worked on this device, and would work on the next:

1. **Read the board before probing it.** Chip markings and silkscreen labels (here `CSCL`, `CSDA`, `IR`) tell you where to look and what the parts can do.
2. **Listen before you talk.** A passive sniffer cannot break anything, and the device keeps working while you learn.
3. **Record everything and decode afterwards.** A sniffer that prints as it goes can miss the second of two quick writes and invent a state that does not exist.
4. **One question per capture, with a written timeline.** Every line in the log can then be matched to an action.
5. **Treat earlier findings as hypotheses** until a capture confirms them.
6. **Find the one event that always means the same thing.** Here that is the `EA` write to `0x38`, whatever caused the switch.
7. **Keep the captures as test data**, and run the real decoder against them off the device.
8. **Control through the device's own input path** (here its IR receiver) rather than taking over its bus, so its own firmware stays in charge.
9. **Close the loop.** Check that each command had its effect on the bus, and retry when it did not.
10. **Test what you are unsure of on purpose.** For example, send both bit orders and see which one the device accepts.
