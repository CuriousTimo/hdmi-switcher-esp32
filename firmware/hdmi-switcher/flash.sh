#!/bin/sh
# Flash over USB and keep the settings (NVS): ESP-IDF's own bootloader (with rollback), the
# partition table with two app slots, the firmware into ota_0, otadata erased so ota_0 boots.
# After this, updates can go through the web page (Settings > Firmware).
#
# Usage: ./flash.sh [serial port]     (build first: cargo build --release)
set -eu
cd "$(dirname "$0")"
PORT=${1:+--port "$1"}
BOOTLOADER=$(ls -t target/xtensa-esp32-espidf/release/build/esp-idf-sys-*/out/build/bootloader/bootloader.bin | head -1)
espflash flash $PORT --chip esp32 --flash-size 4mb --bootloader "$BOOTLOADER" --partition-table partitions.csv \
  --erase-parts otadata target/xtensa-esp32-espidf/release/hdmi-switcher
