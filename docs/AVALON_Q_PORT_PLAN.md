# Avalon Q — Linux-side mujina port plan (2026-12-03)

## Status / what already works
- **rtos_core (big core) `BOARD=q` BOOTS on the Q's RT-Smart big core** — `/sharefs/hello.log`
  shows `rtos_core Stage 0 hello`; built with the K230 `k230rtt` toolchain (GCC 12.0.1).
  It reaches **stage6 and blocks waiting for the Linux IPC peer to connect** before it
  touches RST/enum (`/sharefs/ipc6.log`: "waiting for IPC connect ... power_en/RST sync").
- Deployed via `/sharefs/init.sh` = `cd /sharefs; ./rtos_core.elf --ipc6loop`
  (stock backed up at `/sharefs/init.sh.stock`; restore + reboot = stock).
- Device: 192.168.1.151, root pw in /tmp/q_root_pw.txt. Fully SSH-recoverable
  (bad big-core app does NOT take Linux down). SPI-NAND, k230-flash recovery documented in
  memory `avalon-q-port` (use raw full-MTD-size writes, NEVER full-kdimg → franken rootfs).

## Goal
"Adapt all to Q": make the **Linux-side mujina-minerd** drive the Avalon Q so the full stack
(rtos_core big core + mujina-minerd Linux) mines. rtos_core already does the chain; the Linux
side is nano3s-only and must gain a Q board.

## Architecture (nano3s model, to mirror for Q)
- `mujina-miner/src/board/nano3s.rs` (3417 lines) = per-board module. Talks to rtos_core via a
  C FFI shim `rtos_core/tools/nano3s_ipc_shim.{c,h}` over K230 IPCM (libipcmsg).
  Shim fns: `nano3s_ipc_open/send_job/poll_nonce/get_status/pause/resume/set_mode/set_voltage_raw/close`.
- Board selected by **Cargo feature** (`nano3s = []` in `mujina-miner/Cargo.toml`) + runtime env
  (`MUJINA_NANO3S_ENABLE`, `MUJINA_NANO3S_POWER_TARGET_W`).
- nano3s specifics to change for Q: `NANO3S_STATUS_MAX_CHIPS=12`, cali `62-80-3392-210-20`,
  PLL targets `[210,230,250,270]`, DC/DC voltage range `3496-3800 mV` step `26`.

## Q hardware constants (authoritative — from live reverse-engineering, see docs/AVALON_Q_HW.md)
- 160× A3197S (10 strings × 16 series), ONE logical chain on **/dev/uart1** (chain), reset GPIO2.
- **Mains PSU4100-G3** on **i2c-2 @0x2c** (Linux `/dev/i2c-2`), LE regs:
  0x12=voltage setpoint (10mV units, range 2149-2600), 0x02=on/off(1=on), 0x24=overload W,
  0x07=actual Vout(10mV), 0x09=Pout(W), 0x08=temp, 0x06=12V aux.
- **Fan MCU** on i2c-3 @0x10: reg0x11 duty, reg0x15 period(3B LE 0x61a8), reg0x14 tach(4×u16 LE, RPM≈30e6/val).
- **Cali (per mode) {max_pout_W, temp_C, volt_10mV, pll_start_MHz, pll_interval}** — from SDK board_cali_q.h:
  mode0 {800,65,2239,267,20}  mode1 {1300,80,2338,417,20}  mode2 {1600,85,2415,480,20}.
  (Device /data/factory/hashrate_cali.ini is EMPTY on this unit — use these compiled-in values.)
- Power class ~800-1600 W (NOT nano3s 62 W). Voltage in PSU 10mV units (2149-2600), not mV DC/DC.

## Design decisions
1. **PSU driven from LINUX** (mujina-minerd avalon_q.rs) via `/dev/i2c-2` @0x2c (protocol proven
   with i2cset), NOT via the big core. The big core only does the chain. The IPC *connect* remains
   the RST/enum sync; voltage/power loop lives Linux-side in avalon_q.rs.
2. **Fan driven from Linux** via /dev/i2c-3 @0x10.
3. **Chain-wide status first** (no 160-entry per-chip array initially); extend shim later.
4. rtos_core `BOARD=q` unchanged unless enum reveals a protocol gap (it already has board_config.h:
   uart1, GPIO2 reset, 160 chips). Linux sends freq/voltage/mode over IPC like nano3s.

## Work items (file-by-file)
### A. mujina-minerd (Rust) — PRIMARY
- `mujina-miner/src/board/avalon_q.rs` — NEW, port of nano3s.rs: 160 chips, Q cali/PLL targets,
  Q PSU power-target loop in PSU 10mV units (range 2149-2600), **direct /dev/i2c-2 PSU control**
  (rail on, setpoint, read Vout/Pout/temp) + /dev/i2c-3 fan.
- `mujina-miner/src/board/mod.rs` — add `#[cfg(feature="avalon_q")] pub(crate) mod avalon_q;` + register.
- `mujina-miner/Cargo.toml` — add `avalon_q = []` feature.
- config/daemon — `MUJINA_AVALON_Q_ENABLE` + `MUJINA_AVALON_Q_POWER_TARGET_W` env, wire board activation.
### B. IPC shim (C)
- `rtos_core/tools/avalon_q_ipc_shim.{c,h}` (or parameterize nano3s shim): same IPC protocol, chain-wide
  status OK. Confirm protocol matches rtos_core `--ipc6loop` (ipc6). Link as static lib for the Q feature.
### C. Build/deploy
- Build mujina-minerd `--features avalon_q`, target riscv64gc-unknown-linux-gnu, **static** (proven to run;
  use numeric-IP pool to avoid getaddrinfo/NSS). Strip.
- Deploy to /data/mujina-minerd; launch with MUJINA_AVALON_Q_ENABLE=1 + pool env (numeric IP
  34.196.36.85:3333, worker from device backup — keep secret). Stop stock mm_miner/cg_miner first.

## Verification milestones (report real numbers only)
1. mujina-minerd connects IPC → rtos_core ipc6.log advances past "waiting for IPC connect".
2. rtos_core performs RST + **enumerates 160 chips** over uart1 (biglog).
3. PLL ramp per cali; PSU Pout rises (i2c-2 0x09) toward target.
4. Shares accepted at pool.

## Recovery (always available)
`cp /sharefs/init.sh.stock /sharefs/init.sh; reboot` → stock big core. Linux stays up throughout.
