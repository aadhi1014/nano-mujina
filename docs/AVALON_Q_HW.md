# Avalon Q hardware map (from stock firmware)

Source: Canaan's `Firmware_Avalon_Q_release_25052801_51389ea-b8a2.zip`
(static.canaan.io, MD5 d1321b128e9c2b3340bb47285de80247), compared with the
Nano3s `Avalon_Nano3s_release_2025061101_4ba23e3` and Canaan's open SDK
(`canaan_sdk_for_linux` v1.1.2-alpha). Extracted 2026-12-02.

Same SoC (K230), same ASIC (A3197S), same flash layout and partition table.
U-Boot board name `K230_quiet`; stock app tree `avalon_quiet/` (Nano3s: `nano3s/`).
The big core runs `asic_miner`, stored encrypted as `asic_miner_e` and
decrypted at boot by `rtt_decrypt` using the K230 hardware AES with an OTP key.
`init.sh` writes the plaintext to `/sharefs/asic_miner`. It cannot be decrypted
off the device.

## Pins (U-Boot iomux table, decoded with Canaan's K230 pin-function list)

| Function | Avalon Q | Nano3s |
|---|---|---|
| **ASIC chain UART** | **UART1: TX IO40, RX IO41** -> `/dev/uart1` on RT-Smart (only UART the Q's RT kernel registers) | UART3: TX IO32, RX IO33 -> `/dev/uart3` |
| Console | UART0 TX IO38 | UART1 IO3/IO4 |
| UART2 | IO5/IO6 (same on both) | IO5/IO6 |
| Hashboard MCU I2C | I2C0 IO32/IO33, `/dev/i2c-0`, addr 0x10, version magic `'q','h'` | n/a |
| Hashboard MCU reset | GPIO30 (low pulse 1 ms, then high) | n/a |
| Hashboard MCU BSL/boot | GPIO31 held low, 100 ms before the reset | GPIO31 = ASIC RST (big core) |
| PSU (PMBus-style) | I2C2 IO11/IO12, `/dev/i2c-2`, addr 0x2C | I2C2: PD chip 0x42 (bus 2), DC-DC 0x48 (bus 3) |
| Fan-board MCU | I2C3 IO36/IO37, `/dev/i2c-3`, addr 0x10, magic `'q','f'` | PWM fan + `/dev/timer5` tach |
| Fan MCU reset / BSL | GPIO26 (reset pulse) / GPIO27 (held low) | GPIO27 = PULSE_CNTR5 (tach) |
| Fan board present | GPIO45 input, pull-up; 0 = present (`fb_present`) | n/a |
| GPIO59 | driven low at init (purpose unknown) | n/a |
| OLED (SPI) | QSPI1 IO20-22 `/dev/spidev1.0`, DC GPIO23, RES GPIO24 | ST7789 LCD |
| Net select | GPIO1 (`netif_select`) | n/a |
| I2C4 | IO7/IO8, not opened by `mm_miner` | IO7/8 = PWM2/3 |

**ASIC reset = GPIO2 (control board, big core).** The user confirmed the reset
comes from the control board. Evidence for GPIO2: on both images, pins the big
core owns are left out of the Linux DT (Nano3s GPIO31, ASIC RST, is not enabled
there). On the Q, GPIO10 and GPIO28 are Linux-enabled and GPIO2 is not. GPIO2's
iomux value is 0x1cf (OE/IE/PU), identical to the Nano3s GPIO31. Not yet checked
on hardware.

Linux-enabled GPIOs, Q: 0 1 6 7 8 10 11 12 13 23 24 26 27 28 30 31 32 33 36 37 45 59.
Nano3s: 0 10 11 12 25 28 29 30 34 36 37 41 44.

Port gotcha: rtos_core `gpio_init()` drives `relay_pins {2,3,4,5}` as outputs.
On the Q, IO5 is UART2_TXD, so that table must change for the Q.

`mm_miner` gpio_set_direction codes: 0 = in, 1 = out, 2 = out low, 3 = out high.

## Corroboration: TNA-OS report (CryptoIceMLH/AvalonQ, "Nikos", 2026-07-13)
A high-level independent reverse-engineering report (withholds low-level specifics).
Its claims line up with the stock-firmware analysis above and add scale numbers:
- **160× A3197S**, arranged as **10 parallel strings of 16 chips in series** (one
  logical chain; stock `hb_addr_map={0x10}`, cgminer `ASC Count:1`). ~90–100+ TH/s
  (live unit measured ~94 TH/s @ ~500 MHz, consistent with 160 chips).
- SoC is **K230D** (dual-core RISC-V), 512 MiB GigaDevice SPI-NAND.
- **Mains PSU (Avalon PSU4100-G3)** on the I²C control bus = confirmed `i2c-2 @0x2C`
  (`power_get_reg` reads addr 0x2C on /dev/i2c-2). Programmable **string rail
  ~21.5–26 V**; a single power register **hard-kills** the rail (the only hard power
  cut — no GPIO power path like the Nano); programmable **overload ceiling**
  (`power_set_over_load`). Functions present in stock mm_miner: `power_set_vol`,
  `power_onoff`, `power_set_over_load`, `power_get_pout`, `power_set_reg`.
- **Two aux MCUs**: fan controller (i2c-3 @0x10) — powered from the string rail, so
  it only answers when energised, and **must be PWM-initialised before tach reads**;
  board-thermal controller (i2c-0 @0x10) — hashboard intake/exhaust air temps.
  Per-chip die temp/voltage come from the ASICs, not the MCUs.
- **Chain reset line is Q-specific** and was recovered from the stock RT-core image
  — consistent with our GPIO2 deduction above (report withholds the number).
- TNA-OS preserves bootloaders, Linux kernel and the RT-core image byte-for-byte and
  replaces the app area + host mining binary (same structural approach as our build).
  No code or download-mode steps are published; the report is reference only.

## Compared with the Canaan SDK
- The SDK's `hashmcu.c` uses `HASHMCU_ADDR 0x10` behind a TCA9546A mux (0x70),
  with temperature registers 0x15 (outlet) and 0x16 (inlet). The address matches the Q.
  The Q's stock build has one hashboard (`hb_reset_map = {30}`, `hb_addr_map = {0x10}`).
- The SDK has no PSU4100 (PMBus) driver. It only covers the PD + DC-DC path the Nano3s uses.
- The SDK runs the ASIC UART on Linux (`/dev/ttyS3` on the Nano3s). The stock Q
  and our rtos_core do it on the big core.

## LIVE-VERIFIED on the running Q (2026-12-02, via root SSH)
All confirmed on the actual device (not just firmware analysis):
- **ASIC chain reset = GPIO2.** GPIO bank0 @0x9140B000: DDR=0xDD800C86 (pin2=output), DR=0x55800880 (pin2=LOW). Pin2 is an output driven LOW by the RT core (NOT in Linux /sys/class/gpio export set {1,10,23,24,26,27,30,31,45,59}). Active-high reset; low = chains running. (Nano3s uses GPIO31.)
- **PSU = i2c-2 @0x2c** (i2cdetect confirmed), plus EEPROM @0x50 on the same bus.
- **Hashboard monitor MCU = i2c-0 @0x10** (i2cdetect confirmed).
- **Fan MCU = i2c-3 @0x10** (i2cdetect confirmed).
- Linux kernel = 5.10.4; OS = Avalon_Q_release_2025052801; SDK v1.6-20250528.
- Per-chip factory data: /data/factory/efuse_info.txt (160 chips), hashrate_cali.ini
  (mode0=800-65-2239-267-20, mode1=1300-80-2338-417-20, mode2=1600-85-2415-480-20 = freq-?-Vstring_mV-W-?).

## rtos_core port changes needed (Nano3s -> Q)
- ASIC_RST_PIN: 31 -> 2  (rtos_core/include/pin_ctrl.h). Active-high, low=run (same polarity as Nano3s).
- Chain UART: /dev/uart3 (channel 2) -> /dev/uart1 (channel 0). STAGE*_UART_CHANNEL 2 -> 0.
- gpio_init relay_pins {2,3,4,5}: pin2 is now the RESET on Q -- MUST remove 2 from the control-board relay list (and IO5 is UART2_TXD). Rework for Q board.
- Chip chain: 12 -> 160 (10 strings x 16). Enumeration/work-metering scale.
- PSU (minerd side, not rtos_core): Q uses PSU4100 PMBus @ i2c-2 0x2c, NOT the Nano3s PD(0x42,bus2)+DCDC(0x48,bus3). Needs a new PSU HAL in mujina-miner.
- Fan/board-thermal MCUs (minerd side): i2c-3@0x10 fan (needs PWM init before tach), i2c-0@0x10 board temps.

## PSU & FAN protocols (reversed from mm_miner + live i2c read, 2026-12-02)
### PSU — i2c-2, addr 0x2c (custom register protocol, 16-bit LE words)
WRITE:
- reg 0x12: string voltage setpoint, u16 LE, units 10mV, valid (2149,2600] = 21.49-26.00V. (power_set_vol)
- reg 0x24: overload power limit, u16, watts (live=0x07b2=1970W ceiling). (power_set_over_load)
- on/off: global `poweron` (2=on,1=off) written by power_polling to a reg (TBD which).
READ (telemetry, u16 LE) — live values in (): maps to cgminer PS[flags,Vin,Vstring,temp,?,Vset,Pout]:
- 0x06 Vin ~12.18V (0x04c2=1218); 0x07 Vstring 24.11V (0x096b); 0x08 temp 66C (0x0042);
- 0x09 (0x0649=1609); 0x12 Vset readback (0x096c=2412); 0x21 Vmax 26.00V (0x0a28=2600).
API: power_set_reg(reg,buf,len)=i2c_write(addr0x2c), power_get_reg(reg,buf,len)=i2c_read.

### FAN MCU — i2c-3, addr 0x10 (powered from string rail; PWM-init before tach)
- reg 0x00: version 'q'(0x71); version magic 'q','f' (0x71,0x66).
- reg 0x15: PWM period, 3-byte write / live word 0x61a8=25000 (init this first). (fan_freq_set)
- reg 0x11: fan duty %, 1-byte write (0-100). (fan_duty_set)
- reg 0x14: tach, read 8 bytes = 4 fans x u16 LE (live 0x3678,0x36a2,0x363e,0x3678 -> 2158/2168/2158/2150 RPM). (fan_spd_get)
- fan board present = GPIO45 (in, 0=present). reset GPIO26, bsl GPIO27.

### HASHBOARD MCU — i2c-0, addr 0x10 (board temps; TCA9546A mux @0x70 per SDK)
- temp regs 0x15 (outlet) 0x16 (inlet), T=0.0625C/count (SDK hashmcu.c). reset GPIO30, bsl GPIO31.

### FAN control — LIVE-TESTED (2026-12-02, direct i2c, mm_miner SIGSTOP'd)
Wrote reg 0x11 duty directly and read reg 0x14 tach; fans responded correctly:
- reg 0x11 = duty, 1 byte, 0x00-0x64 (0-100%), write takes effect immediately.
- reg 0x14 = tach, read 8 bytes = 4 fans x u16 LE, value is a PERIOD (lower=faster).
  RPM ~= 30e6 / period  (duty100%->period~10200~2940rpm; duty30%->period~34000~880rpm;
  baseline72%->period~13744~2180rpm). Exact constant TBD (fan_spd_get does <<1 + scaling).
- Control test method (no reboot): killall -STOP cg_miner mm_miner; i2cset -y 3 0x10 0x11 <duty>;
  i2ctransfer -y 3 w1@0x10 0x14 r8; ... ; killall -CONT cg_miner mm_miner.

## ★ PSU protocol — LIVE-CONFIRMED by i2c sniff (2026-12-02)
Captured with kernel ftrace (`events/i2c/i2c_write` + `i2c_reply`, filter `addr==0x2c`) on /dev/i2c-2
while driving voltage through the stock cgminer API (`ascset 0,voltage,<10mV>`), cross-checked against
mm_miner's disassembly (binary not stripped, has debug_info). PSU @ i2c-2 0x2c, I2C_RDWR. All u16 LITTLE-ENDIAN.
Write = [reg, lo, hi]; read = write [reg], then read reply bytes.

| reg | R/W | sz | meaning | live sample |
|-----|-----|----|---------|-------------|
| 0x02 | R/W | u8  | rail on/off (1=on, 0=off)      | reply `[01]` |
| 0x06 | R   | u16 | 12 V aux rail (10 mV)          | `0x04c1`=1217 → 12.17 V |
| 0x07 | R   | u16 | actual string-rail V (10 mV)  | `0x095f`=2399 → 23.99 V (tracks setpoint) |
| 0x08 | R   | u16 | PSU temperature               | `0x0042`=66 °C |
| 0x09 | R   | u16 | power out, WATTS              | `0x063e`=1598 W (mode2 ~94 TH/s) |
| 0x12 | R/W | u16 | voltage SETPOINT (10 mV)      | wrote 2400→`[12-60-09]`, RB `[60-09]` |
| 0x24 | W   | u16 | overload/power limit (W)      | from mm_miner disasm (power_set_over_load) |

Setpoint valid range 2149..2600 (21.49–26.00 V). mm_miner fns: power_set_vol(0x12,2B), power_set_onoff(0x02,1B),
power_set_over_load(0x24,2B + usleep 1ms), power_get_pout(0x09,2B), via i2c_write(g_power_i2c_fd, 0x2c, reg, buf, len).
mm_miner runs closed-loop MICRO_REGULATION, dithering the setpoint ~2411..2415 around mode2's 2415 target.
cgminer API (query from a remote host — device busybox nc has no half-close): ascset 0,{voltage|workmode|frequency},<v>.
Factory hashrate_cali.ini modes (freq-tempC-Vset10mV-pwr-margin): m0 800-65-2239-267-20, m1 1300-80-2338-417-20,
m2(active) 1600-85-2415-480-20.
