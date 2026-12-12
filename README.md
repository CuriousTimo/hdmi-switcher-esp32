# HDMI Switcher ESP32

![The switch](photos/switch.jpg)

ESP32 firmware that adds Home Assistant to a cheap 7-in-1 HDMI switch (board `OZQ13 7X1 2023-11-16`). It reads the active port, which inputs have a signal, and whether a TV is connected, by listening to the switch's internal I2C bus. It switches ports by sending the switch's own IR codes.

The switch: "7x1 HDMI Switch 4K@60Hz" with remote, 5 V DC input, IR window and a Switch button on the front. Sold on Amazon, for example [B0D8J1QT7J](https://www.amazon.nl/dp/B0D8J1QT7J). Other brands may use the same board; check for `OZQ13 7X1` on the PCB.

> **Status:** reading the state and switching ports by IR from the ESP32 both work and are tested on one switch.

## Features

- Active port, power, sources with signal (per port), TV connected.
- Switching by the switch's own IR codes, fed into its IR receiver: no IR LED, and the remote keeps working. Each command is checked on the bus and sent again if the switch did not follow.
- Home Assistant via MQTT discovery: the entities appear on their own.
- Web page with live state, and an HTTP API (`/api/state`, `/api/port`, `/api/power`, WebSocket `/api/ws`).
- Setup through its own Wi-Fi hotspot; firmware updates from the web page, with automatic rollback (not tested yet).

## Wiring

The ESP32 only listens on the bus. Everything runs at 3.3 V, and the ESP32 is powered from the switch's own 3.3 V.

![Wiring diagram](docs/images/wiring-diagram.png)

| Switch | ESP32 | |
|---|---|---|
| J3 `CSDA` | GPIO21 | I2C data, listen only |
| J3 `CSCL` | GPIO22 | I2C clock, listen only |
| J3 `GND` | GND | |
| IR receiver OUT | GPIO25 via 1 kΩ | open-drain, pulls low only; the remote keeps working |
| 3.3 V of the switch | 3V3 | powers the ESP32, Wi-Fi included |

The ESP32 starts and stops with the switch's power. Unplug the 3.3 V wire while USB is in for flashing, so two supplies do not meet; after the first flash, updates can go over Wi-Fi.

J3 is the 3-pin header at the top left of the board, next to the MCU (U3). Its pin names are printed on the board:

![J3 and the MCU](photos/IMG_1725.jpeg)

Overview of the board (J3 top left; the IR part `CN10` top right):

![Board](photos/IMG_1726.jpeg)

## Build and flash

Needs the [esp-rs](https://docs.esp-rs.org/book/) toolchain (`espup`, `espflash`).

```sh
cd firmware/hdmi-switcher
cargo build --release
./flash.sh            # or ./flash.sh /dev/cu.usbserial-XXXX
```

`flash.sh` keeps the settings. Later updates can go through the web page.

## Setup

1. After the first flash the ESP32 opens a hotspot `HDMI-Switcher-XXXX` (password `hdmisetup`).
2. Join it; the setup page opens (or go to `http://192.168.4.1`). Enter your Wi-Fi and, optionally, MQTT.
3. The board joins your network as `http://hdmi-switcher.local`.

The web page shows the active port and lets you switch:

![Web page](docs/images/web-page.png)

If it cannot join the network, the hotspot comes back. Hold BOOT for 10 seconds to erase the settings.

The board joins Wi-Fi with its own MAC address, derived from the chip's: the "locally administered" bit set in the first byte and the last byte XOR `5A` (for example `f8:b3:b7:20:a1:68` → `fa:b3:b7:20:a1:32`). It is the same on every boot. Use that address for a DHCP reservation; the boot log shows it as `station MAC`.

### Serial console

Over USB (921600 baud) the firmware logs the bus and takes commands, one per line:

| Command | |
|---|---|
| `i 1` … `i 7` | send the IR code for that port, once |
| `i p` | send the on/off IR code, once |
| `s` / `c` / `a` | log stats only / changes (default) / every transaction |
| `d` | dump the last value of every register seen |

The `i` commands test the IR wire without Wi-Fi.

## Home Assistant

With MQTT set, Home Assistant finds the switch on its own:

| Entity | |
|---|---|
| `select.hdmi_switcher_input` | choose port 1–7 |
| `switch.hdmi_switcher_power` | on/off |
| `sensor.hdmi_switcher_port` | active port |
| `binary_sensor.hdmi_switcher_source_1_…` … `source_7_…` | signal on that input (the entity ID ends with the port name) |
| `binary_sensor.hdmi_switcher_tv_connected` | TV on OUT |
| `binary_sensor.hdmi_switcher_switch_bus` | the ESP32 sees bus traffic |

### Blueprint: switch to a console when it turns on

[![Import blueprint](https://my.home-assistant.io/badges/blueprint_import.svg)](https://my.home-assistant.io/redirect/blueprint_import/?blueprint_url=https%3A%2F%2Fgithub.com%2FCuriousTimo%2Fhdmi-switcher-esp32%2Fblob%2Fmain%2Fhomeassistant%2Fconsole_on_switch_port.yaml)

[`homeassistant/console_on_switch_port.yaml`](homeassistant/console_on_switch_port.yaml): when the source on a port gets a signal, the switcher goes to that port. Make one automation per console: pick its `Source N` sensor, the input selector and the port number.

## HTTP API

| | |
|---|---|
| `GET /api/state` | current state (JSON) |
| `POST /api/port` `{"port": 1-7}` | switch; answers once the bus confirms it |
| `POST /api/power` `{"on": true}` or `{"toggle": true}` | on/off |
| `GET /api/ws` | WebSocket: the state on every change; takes the same JSON commands |

CORS is open, so other apps on the network can use it.

## How it works

- [docs/how-it-works.md](docs/how-it-works.md): the two switch chips, the registers, the IR line, and how the port is found after a restart.
- [docs/reverse-engineering.md](docs/reverse-engineering.md): how it was found: reading the board, sniffing the bus, decoding the protocol, and the approach in short.

## License

MIT, see [LICENSE](LICENSE).
