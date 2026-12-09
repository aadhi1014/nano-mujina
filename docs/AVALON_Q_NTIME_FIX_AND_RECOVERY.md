# Avalon Q — ntime-roll fix, hashing-pipeline audit, SSH/flash recovery (2026-12-07)

This documents the root cause of the Q's low pool hashrate, the fix, a full audit of
the hashing pipeline, and the SSH/flash recovery lessons from this session.

---

## 1. ROOT CAUSE of low pool hashrate — dropped ntime-roll offset

**Symptom:** chain hashes at full power, but the pool sees only ~2.5–5 TH/s (vs stock
~94 TH/s), with **0 rejects** and full power draw.

**It is NOT vmask and NOT difficulty/target** — both wire formats are byte-for-byte
identical to the Canaan `Avalon_mm` reference:
- target: bytes `[20:28)` of the 256-bit LE target, LE-packed into `REG_TARGET_LO/HI`
  (matches `set_miner_target()` / `g_last_target`).
- vmask: candidate list + bswap + 8 VERSION regs + per-nonce `mid_id` reconstruction
  (matches `set_vmask`/`get_vmask`). 0 pool rejects confirms version reconstruction.

**The bug:** the A3197S rolls `ntime` within its `REG_ROLLTIME` window (reg 0x214 =
`ROLLTIME_TIMEOUT_CONST/freq3`, CONST=335000000) and reports a per-nonce **ntime
offset byte**. mujina was **ignoring that offset** — it rebuilt/submitted every share
at the job's *base* `ntime`. The chip reaches tens of distinct ntime values per work
packet, so every nonce found at a rolled ntime failed mujina's own local hash check and
was effectively wrong on submit. Only nonces at offset 0 (~1/37) were correct →
94 × ~2.7% ≈ 2.5 TH/s with 0 rejects. The math matches the observed rate exactly.

Canaan does this right in `roll_work_ntime()` (cgminer.c):
`ntime = be32toh(header[68]); ntime += noffset; header[68] = htobe32(ntime)`.

### The fix (mujina-miner/src/board/avalon_q/mod.rs)
- `verify_and_build_share(ctx, nonce2, nonce, mid_id, ntime_offset: u8)` now computes
  `let rolled_ntime = ctx.ntime.wrapping_add(ntime_offset as u32);` and uses
  `rolled_ntime` for **both** the hashed header (`time:`) and the submitted
  `Share.ntime`.
- The live nonce-poll caller passes `nonce.ntime` (the chip's reported offset).
- Added `VERIFY_PASS`/`VERIFY_TOTAL` counters logging `local-verify X/Y (Z%)` every 256
  nonces as a diagnostic.
- Built binary **md5 `a815ff47ed84ac72069908e5515ffe63`** (static riscv64, 23,226,360 B).

### Caveat on the VERIFY_PASS diagnostic
The chip filters on `template.share_target` (pool / Layer-3) but the local verify in
`JobContext` uses `task.share_target` (scheduler / Layer-2) — a *different* target. So
the counter may not reach 100% even when everything is correct. **The real success
signal is pool-accepted hashrate** climbing from ~2.5 → ~90 TH/s with 0 rejects.

---

## 2. Hashing-pipeline audit — clean apart from the (now-fixed) ntime bug

Full read of `avalon_q/mod.rs` (3684 lines). All other stages match the vendor:
- `compute_merkle_root_for_nonce2` — coinbase rebuild (cb1 + en1 + chip-nonce2 +
  en2_high + cb2) + branch climb. Correct.
- `send_task_to_chain` — nonce2 split (low 32b to chip reg, high bytes fixed in
  coinbase), merkle flatten (≤30 branches), vmask bswap, target. Correct.
- Job eviction — keeps the last 4 job_ids, evicts oldest by monotonic counter. Sound;
  a nonce is only dropped if its `job_id` was already evicted (stale work).
- Nonce poll/submit — submits every nonce (not gated on local verify); the pool judges.
- `build_header_bytes` / `target_bytes_for` — byte-order + offsets match vendor.

**Conclusion:** the ntime-drop was *the* bug; nothing else in the pipeline caps hashrate.

---

## 3. SSH incident (2026-12-07) — it was a wiped password file, NOT a device wedge

**What happened:** SSH appeared to "wedge" — TCP + KEX succeeded, then auth hung with no
reply, across multiple reboots and even a full reflash. Hours were spent theorising a
device-side auth wedge (full `/data` overlay, reverse-DNS, PAM/lastlog).

**Actual root cause:** `/tmp/q_root_pw.txt` had been **deleted by a `/tmp` cleanup**.
`sshpass -f <missing-file>` sends no password → ssh hangs at the password method. The
device and sshd were fine the whole time.

**GOTCHA / rule:** `/tmp` is volatile (reboot/cleanup wipes it). When SSH "hangs at
auth," **FIRST check `/tmp/q_root_pw.txt` exists** before blaming the device. Recreate
it from the value documented in `~/Desktop/avalon-q-ssh/README.txt`:
`printf '%s' '<root-pw-from-README>' > /tmp/q_root_pw.txt` (no trailing newline needed).
Consider keeping the password file somewhere non-volatile.

**Also:** SSH option strings must be **inlined** into the `ssh`/`scp` command — zsh
mangles them when stored in a shell variable (`$SSH`/`$SCP` fails with
"no such file or directory").

---

## 4. Flash / reflash recovery (full procedure is in ~/Desktop/avalon-q-ssh/RECOVERY.md)

A reflash was done this session (unnecessary in hindsight — the SSH issue was the pw
file — but it left a verified-clean state). Key points:

- **THE ONE RULE:** always flash full-MTD-size Mode-1 **raw writes**, NEVER the full
  `.kdimg` for the UBI partitions (kdimg writes content-size into the larger MTD →
  stale UBI tail → "frankenstein" volume → no boot).
- Download mode: power OFF, hold RST, power ON holding ~3s; USB enumerates as
  **vid 0x29F1 / pid 0x0230**. Tool: `k230-flash` v1.4.0 (`python3 -m k230_flash`).
- Working command (restores this device's rootfs+app+data cleanly, ~18s):
  ```
  cd ~/Desktop/avalon-q-ssh
  python3 -m k230_flash -m SPI_NAND \
    0x1200000 rootfs_48.img   0x4200000 app_48.img   0xc800000 data_48.img
  ```
  Images MUST equal full MTD size: rootfs_48=50331648, app_48=12582912, data_48=58720256.
- `data_48.img` is THIS device's `/data` snapshot (WiFi + pool + factory). Flashing it
  **restores** factory cali (efuse_info.txt 160 lines) — it does not wipe it. The
  per-unit `hashrate_cali.ini` is legitimately empty on this device (uses compiled-in
  cali); `efuse_info.txt` is the critical per-chip data.
- Then clean COLD power cycle (NOT download mode); WiFi dongle plugged back in.
- A reflash wipes the mujina staging (rtos_core.elf, init.sh variants, mujina-minerd,
  run_q2.sh) — see §5 to redeploy. Pool may need re-entry via the web UI.

---

## 5. Mode switch + redeploy + how to run the ntime-fix test

### Mode switch
`/sharefs/init.sh` selects the big-core app; compare it to the `.stock`/`.mujina`
backups to know the mode:
- `init.sh.stock`  = `cd /sharefs; ./rtt_decrypt asic_miner_e asic_miner &`
- `init.sh.mujina` = `cd /sharefs; ./rtos_core.elf --ipc6loop`
Switch = `cp /sharefs/init.sh.<mode> /sharefs/init.sh; sync; reboot`.

### Redeploy (after a reflash) — what goes where
| file | dest | md5 / note |
|------|------|-----------|
| rtos_core.elf | /sharefs/rtos_core.elf | VM-built big-core app |
| mujina-minerd | /data/mujina-minerd | **a815ff47** (ntime fix), chmod +x |
| run_q2.sh (hardened v3) | /data/run_q2.sh | chmod +x |
| fanctl.sh | /data/fanctl.sh | chmod +x |
| init.sh.stock / init.sh.mujina | /sharefs/ | created from the two lines above |

Mac caches of the binaries live in the session scratchpad and on the build VM
(`~/b/nano/mujina-upstream/target/riscv64gc-unknown-linux-gnu/release/mujina-minerd`
and `rtos_core/build/rtos_core.elf`).

### Hardened watchdog handoff (run_q2.sh v3 — the fix for last session's bite)
This K230 watchdog driver ignores `WDIOS_DISABLECARD` and keeps biting after the
previous petter (stock mm_miner) dies. v2 opened `/dev/watchdog` **once** and silently
gave up if still "busy" (stock holding the fd), leaving the ~1-min enum/power-cycle
window UNPROTECTED → bite → reboot mid-test. **v3:**
- launches **retry-opening** petters FIRST (they grab the fd the instant stock frees it),
- then kills stock,
- then a **hard GATE** refuses to proceed into the power-cycle/enum until a petter
  actually holds a watchdog fd (aborts after 40s rather than run unprotected).

### Run the test
1. `cp /sharefs/init.sh.mujina /sharefs/init.sh; sync; reboot`.
2. Race SSH back in; confirm rtos_core came up clean (`/sharefs/ipc6.log` past "waiting
   for IPC connect", HEARTBEAT).
3. `sh /data/run_q2.sh` (logs to `/data/mujina.log`).
4. Watch **pool-accepted hashrate** (the real signal) climb ~2.5 → ~90 TH/s with 0
   rejects; and the `[nano3s] local-verify X/Y (Z%)` counter (diagnostic only — see §1
   caveat). `MUJINA_AVALON_Q_FACTORY_CALI=1` pins the Q's factory V/F
   ([480,500,520,540] MHz @ 24.11V) for full hash.
5. Restore stock when done: `cp /sharefs/init.sh.stock /sharefs/init.sh; sync; reboot`.

---

## 6. Current device state (end of 2026-12-07 session)
- On **STOCK**, earning (pool `pool.256foundation.org:3333`, worker kept secret),
  ramped healthy, 0 rejects.
- SSH **healthy** (pw file recreated at `/tmp/q_root_pw.txt`).
- `/data` clean (reflashed), factory cali intact.
- Mujina stack **redeployed and staged** (binary a815ff47, hardened run_q2.sh). Mode is
  STOCK; flip to mujina + reboot to run the test (§5). **The ntime fix has NOT yet been
  validated on hardware** — the test still needs to run end-to-end.

---

## 7. HARDWARE VALIDATION of the ntime fix (2026-12-08) — SUCCESS

Ran end-to-end on the live Q. The ntime fix is **validated on real hardware**.

### What finally worked (the procedure that mattered)
1. **COLD power cycle** to load a new rtos_core on the big core (RT-Smart in reserved
   DDR; a warm `reboot` can reload it but a cold cycle is the reliable way — matches the
   user's "always powercycle when settings change" rule).
2. Use the **confirmed-mining rtos build md5 `3237139f`** (`scratchpad/rtos_core_q_setvolt.elf`,
   the SET_VOLTAGE fire-and-forget fix). The early `ea5af99d` STALLS at stage6
   "post-connect settle 3400ms" **before enum** (enum MATCH=0) — do NOT use it.
3. **run_q2 v4** (fixed watchdog petter — v3's `exec 9>node` in the retry loop was fatal
   in busybox when the fd was busy): secures /dev/watchdog, kills mm_miner, chip
   power-cycle, launches mujina-minerd.
4. Result: **160/160 chips enumerated**, "entering mining loop", pool Subscribed,
   first share accepted, shares climbed steadily (2→16→34→49→…→192), **0 rejects**.

### Measured result (ntime fix)
- **Pool-side hashrate ≈ 40–45 TH/s** at the low fallback freq (derived from accepted
  shares × difficulty 27.94K over time), **0 rejects** — vs **~2.5 TH/s pre-fix**. ~17×.
- This is the fix doing exactly its job: nonces found at a rolled ntime are now
  reconstructed/submitted correctly instead of being dropped.
- (mujina's self-reported 150–1800 TH/s is an **estimator bug**, see §9, not real.)

### Frequency bump (to approach stock 94 TH/s)
- Freq is set live via the control file `/tmp/mujina_control`:
  `printf "tune:f0,f1,f2,f3,<core_mv>,," > /tmp/mujina_control`. The run loop applies it
  (voltage-before-freq), rtos ramps 10MHz/s.
- Rail mapping: core_mv 3392→24.00V, 3704→24.60V (stock full-hash). For 400–480MHz used
  `tune:400,430,460,480,3704,,` → rail 24.59V.
- Live result: SET_MODE[400,430,460,480] applied, CORE_RST+noncemask reconfigured,
  **err_crc=0 nre=0 nbl=0 nov=0** (chain healthy at 480MHz), **~1666W, 67°C**. The chain
  did NOT fault at 480MHz@24.6V. (Did not capture settled pool hashrate at 480 before
  reverting to stock.)

## 8. OPEN ISSUES (pending, device reverted to stock)
- **ghsmm=0 / dashboard "Waiting for the first IPC_MSG_STATUS"**: rtos STATUS telemetry
  reports `ghsmm=0 ghsspd=0`, so mujina's board panel never populates and `/dashboard`
  (and `/data`) return 503. User recalls this was fixed before — there is a dedicated
  **`scratchpad/deploy/rtos_core.ghsmm.elf` (md5 99d6ce3e)** build that likely addresses
  it; we ran `3237139f` instead. NEXT: deploy the ghsmm build (cold cycle) and recheck.
- **Fans under stock can't be pinned to a const %**: the fan MCU is i2c-3 @0x10 regs
  0x11/0x12/0x13, scale 0–255 (0xFF=max). Stock mm_miner's fan PID **overrides** any manual
  `i2cset` within ~3s (observed: set 0xB3 → read back 0xFF). A const duty only holds in
  mujina mode (our fanctl.sh owns the MCU). Stock runs fans at 0xFF (100%) anyway.
- **Full 94 TH/s**: needs the freq bump (§7) to stick under mujina with the ghsmm build +
  sustained-run validation; the ntime fix alone gives ~40 TH/s at low freq.

## 9. "Copium" hashrate estimator fix (PATCHED in source, NOT yet built/deployed)
mujina's `scheduler.rs:544` records `share.expected_work` for every reported nonce, and
the board set `expected_work = capped_diff.to_target().to_work()` — the nonce's **achieved**
difficulty, capped at 1e11. Occasional very-low hashes (huge achieved diff) dominate →
wildly inflated/noisy hashrate (150–1800 TH/s vs ~45 real). Correct "shares method" counts
each nonce as the **search-target** difficulty.
- FIX APPLIED to VM source `mujina-miner/src/board/avalon_q/mod.rs` (verify_and_build_share):
  `expected_work: ctx.share_target.to_work()` (was `capped_diff.to_target().to_work()`).
- STATUS: patched in source only. NEEDS: rebuild mujina-minerd (`--features avalon_q`,
  static), scp to /data, restart (NO cold cycle — Linux-side). Validate the displayed
  hashrate then tracks the pool-side ~40–45 TH/s.

---

## 10. BOTH FIXES BUILT + STAGED for the next cold-cycle test (2026-12-08)

Device is on STOCK (earning). All staged; nothing runs until init.sh=mujina + cold cycle.

### (a) Copium estimator fix — mujina-minerd md5 `e44f9470` (staged at /data/mujina-minerd)
- Root cause: `scheduler.rs:544` records `share.expected_work` for every reported nonce,
  and the board set it to the nonce's **achieved** difficulty (capped 1e11) -> rare very-low
  hashes dominate -> inflated/noisy 150-1800 TH/s.
- Fix (avalon_q/mod.rs): added a `chip_target` field to JobContext (= `template.share_target`,
  the target actually written to the chip), and `expected_work: ctx.chip_target.to_work()`.
  Now each reported nonce is weighted by the chip's SEARCH target (constant) -> converges to
  the true rate. Used `template.share_target` (chip) not `task.share_target` (scheduler L2),
  which can diverge. Built clean (static riscv64; benign getaddrinfo/getpwuid warnings).

### (b) ghsmm=0 / dashboard "Waiting for IPC_MSG_STATUS" fix — rtos_core md5 `3b0afb7a`
- Root cause: `a3197s_calculate_hashrate()` already has the right Q fallback (when the
  SmartSpeed `REG_SS_CORE_DIST` pllcnt reads 0, derive the DESIGN nameplate from the
  commanded `set_pll` freq). BUT it was only ever called INSIDE
  `a3197s_read_smartspeed_log()`'s `if (REG_SS_LOG_TIMER == SS_TIMER_VALID_VALUE)` branch,
  which on the Q rarely/never validates -> `set_ghsmm()` never ran -> ghsmm stuck at 0 ->
  mujina board panel never populates -> /dashboard + /data 503.
- Fix: new `void asic_recompute_ghsmm(void)` (asic_telemetry.c) that calls
  `a3197s_calculate_hashrate()`+`set_ghsmm()`; called every STATUS cycle in
  `stage6_worker` (main.c, before `st.ghsmm = get_ghsmm()`). Declared in asic_engine.h.
  Rebuilt clean with the k230rtt toolchain.

### Staged on device /sharefs
- `/sharefs/rtos_core.elf`         = `3b0afb7a`  (ghsmm fix, PRIMARY for next test)
- `/sharefs/rtos_core.setvolt.elf` = `3237139f`  (confirmed-mining FALLBACK)
- `/data/mujina-minerd`            = `e44f9470`  (copium fix)

### NEXT-TEST procedure (unchanged + the fixes)
1. `cp /sharefs/init.sh.mujina /sharefs/init.sh; sync` then **COLD power cycle**.
2. Race SSH in; run the hardened launcher (/data/run_q2.sh v4, or the inline petter+mujina).
3. Expect: 160 enum, shares, 0 rejects, **dashboard now shows a real nameplate hashrate**
   (ghsmm fix) and **mujina's reported TH/s now tracks the pool** (copium fix).
4. **If the new rtos `3b0afb7a` fails to enumerate** (it is built from the latest source,
   not the exact confirmed-mining `3237139f`): `cp /sharefs/rtos_core.setvolt.elf
   /sharefs/rtos_core.elf; sync` + COLD cycle to fall back to the proven build.
5. For full ~94 TH/s: `printf "tune:400,430,460,480,3704,," > /tmp/mujina_control` (rail 24.6V).
6. Restore stock when done: `cp /sharefs/init.sh.stock /sharefs/init.sh; sync; reboot`.

---

## 11. Test run results + FAN CONTROL correction (2026-12-08)

### Both fixes validated live on the new builds (rtos 3b0afb7a + mujina e44f9470)
- 160/160 enum CLEAN, "entering mining loop", err_crc=0 nre=0, **0 rejects**.
- **ghsmm fix ✅**: ghsmm non-zero and tracks the freq ramp (3370 -> ... -> ~51800 GH/s).
  ghsspd (SmartSpeed) also came up non-zero once the chain settled (~32000 GH/s).
  Dashboard /data now populates (board hashrate_ths ~51.8); /dashboard no longer 503s.
- **copium fix ✅**: mujina `hashrate=` now shows sane values tracking the operating point
  (3 -> 51 TH/s as it ramped), NOT the old inflated 150-1800 TH/s.
- **Pool-side (accepted shares x 27.94K diff / time): ~32-44 TH/s, 0 rejects** at the
  persisted [400,430,460,480] freq. (Dashboard board ghsmm nameplate ~51.8 reads a bit high
  vs the real ~36; ghsspd ~32 matches the pool better. Remaining per-chip chips[] hashrate
  shows null in /data -- minor per-chip telemetry display gap, aggregate is fine.)

### FAN CONTROL -- CORRECTED (the earlier note was WRONG; user-confirmed)
Fan MCU i2c-3 @0x10. Duty regs 0x11 (all) / 0x12 / 0x13.
- **DUTY SCALE IS 0-100. MAX = 0x64 (=100). `0xFF` and `0xB3` are OUT OF RANGE and are
  silently ignored -> fans DO NOT SPIN** (tach stays 0x8xxx). The prior note "MAX=0xFF,
  0-255 scale, 0x64 is only ~40%" was WRONG. 70% = 0x46 (70 decimal).
- PERIOD reg 0x15 must be set (3-byte block write: `i2cset -y 3 0x10 0x15 0xa8 0x61 0xc9 i`)
  or duty does nothing.
- tach reg 0x14 (word): **0x8xxx = STOPPED**, ~0x2exx = spinning fast. ALWAYS verify tach,
  not the duty readback (duty reg can read 0xFF even when ignored/stopped).
- **GOTCHA: the fan MCU is powered from the STRING RAIL.** A chip-rail power-cycle
  (PSU i2c-2 0x02=0) DEPOWERS the fan MCU and wipes its period. So fan init MUST happen
  AFTER the rail-cycle, not before. (This bug left the fans stopped at 51 TH/s until caught;
  temp hit 75.5C before re-init.)
- To hold a constant duty: a refresh loop is required (set period + duty every ~5s), because
  the MCU loses state / failsafes. Running loop: /tmp/fanhold.sh (70%=0x46, forces 0x64 at
  temp_max>=78C). On STOCK, mm_miner's PID owns the MCU and overrides manual writes in ~3s --
  const duty is only holdable in mujina mode.

### fanctl.sh fixed to be the real fan controller (2026-12-08)
`fanctl.sh` is a PID targeting chip temp_max=78C (hard-max 84C). It was correct on the
0-100 scale (MAX=0x64), but had a real bug + needed tuning:
- **BUG: it never set the PWM PERIOD (reg 0x15)** -> its duty writes were ignored -> no
  actual fan control. FIX: added `setfan()` that writes the 3-byte period (0xa8 0x61 0xc9)
  THEN the duty, every cycle (also survives the string-rail power-cycle that depowers the
  fan MCU and wipes the period).
- MIN floor 50% -> **35%** so it can throttle down when chips run cold (a fixed 70% loop had
  over-cooled them to 46C).
- Verified live: at 46C it correctly dropped to duty=35 (0x23) and lets the chain warm toward
  78C. `/data/fanctl.sh` updated; `run_q2.sh` auto-starts it on bring-up (ad-hoc test harnesses
  that skip fanctl must do the period+duty init themselves, AFTER the rail power-cycle).

---

## 12. SESSION BUILD INVENTORY + ALL FIXES (2026-12-08) — consolidated

Device ended this session on **STOCK, earning ~99 TH/s, 0 rejects, :80 up**. All mujina
work is staged for the next cold-cycle test. Fixes, with validation status:

| # | Fix | Where | Status |
|---|-----|-------|--------|
| 1 | **ntime-roll** (base+offset reconstruction+submit) | mujina avalon_q/mod.rs | VALIDATED on HW (~40 TH/s pool, 0 rejects, vs ~2.5 pre-fix) |
| 2 | **copium estimator** (expected_work = chip_target work, not achieved-diff) | mujina avalon_q/mod.rs | VALIDATED (sane hashrate, not 1800) |
| 3 | **ghsmm=0** (asic_recompute_ghsmm every STATUS cycle) | rtos asic_telemetry.c + main.c + asic_engine.h | VALIDATED (ghsmm non-zero, dashboard populates) |
| 4 | **hashrate display = measured ghsspd** (not ghsmm nameplate; fallback to nameplate when ghsspd=0) | mujina avalon_q/mod.rs (3 sites) | VALIDATED (mujina switched to ghsspd when it populated) |
| 5 | **fanctl.sh** (set PWM period every cycle; 0-100 scale; MIN=35) | /data/fanctl.sh | VALIDATED (PID holds temp, no over-cool) |
| 6 | **STATUS cadence 15s->5s** (3x faster telemetry) | rtos main.c STAGE6_STATUS_INTERVAL_SEC | built, staged (needs cold-cycle to run) |

### Binary md5 inventory (Mac scratchpad + device)
- mujina-minerd **05a64b09** (ntime + copium + measured-hashrate) -> /data/mujina-minerd
- rtos_core.elf **f16c653a** (ghsmm fix + 5s cadence) -> /sharefs/rtos_core.elf (PRIMARY)
- rtos_core.elf **3237139f** (confirmed-mining) -> /sharefs/rtos_core.setvolt.elf (FALLBACK)
- fanctl.sh (period-fix, MIN=35) -> /data/fanctl.sh ; ~/Desktop/avalon-q-ssh/fanctl.sh

### The "11 TH/s diff" — ROOT CAUSE (answered)
Dashboard was showing `ghsmm` = NAMEPLATE (160 chips x A3197S_CORE_COUNT=152 x freq x 8,
theoretical 100%) ~51 TH/s. Measured `ghsspd` (SmartSpeed pass-counts) = ~40.6 TH/s = matches
pool. The ~11 TH/s is the nameplate over-stating actual by ~21% (fail rate ~0.9%). Fix #4
switches the display to the measured ghsspd.

### Chip health (checked)
All 160 chips: **enum=160/160, addr_match=160/160 CLEAN**, chain errors all zero
(err_crc=0 nre=0 nbl=0 nov=0 rre=0). Per-chip chips[] detail in /data is a rolling window
(IPC_STATUS_MAX_CHIPS=12 over 160 => ~14 cycles) -> slow to fill; this is what task B addresses.

### K230 IPC limits (from sdk/k_comm_ipcmsg.h)
- `K_IPCMSG_MAX_CONTENT_LEN = 1024` (per-message cap, fixed hardware mailbox).
- `IPCMSG_MAX_PORT_NUM = 512` (plenty of ports for a dedicated telemetry channel).

### TASK B (in progress): dedicated telemetry IPC port
Goal: stream all 160 chips' per-chip detail every few seconds instead of 14-cycle rolling.
Design: open a 2nd IPC service (e.g. "mujina_telem") on the big core; a telemetry thread
bursts ceil(160 / chips-per-1024B-msg) messages covering all 160 chips each cycle, on its own
port so it doesn't contend with job/nonce/STATUS. mujina opens the telem port, reassembles the
160-entry table. Both-core change (rtos service + C shim + Rust receiver). 1024B/msg cap holds,
so ~22 chips/msg x ~7 msgs = 160 per burst.

---

## 13. TASK B IMPLEMENTED — dedicated telemetry IPC port (2026-12-08)

Full dual-core implementation, built + staged. Supersedes the §12 binaries.

### New binaries (staged on device; stock untouched)
- rtos_core.elf **9deae03b** -> /sharefs/rtos_core.elf  (ghsmm fix + 5s STATUS cadence + telem port)
- mujina-minerd **1d5f04fe** -> /data/mujina-minerd  (ntime + copium + measured-hashrate + telem receiver)
- FALLBACK rtos **3237139f** -> /sharefs/rtos_core.setvolt.elf (confirmed-mining; swap if 9deae03b won't enum)

### What was added (4 layers)
1. **Protocol** (ipc_protocol.h): `IPC_MSG_TELEM=14` + `struct ipc_telem_chunk`
   (total_chips, chip_base, chip_count, seq, chips[IPC_TELEM_CHUNK_MAX_CHIPS=20]).
2. **rtos** (main.c): `g_chip_table[160]` accumulated in the stage6 per-chip read loop;
   `telem_thread_main` opens a 2nd IPC service `mujina_telem`/port 301 (own thread so the
   connect-rendezvous never stalls mining) and bursts the whole 160-chip table in
   ceil(160/20)=8 chunks every STATUS interval (5s).
3. **C shim** (nano3s_ipc_shim.c/.h): `telem_run_thread` add_service+connect+run on
   mujina_telem with `handle_telem_message` scattering chunks into `g_telem_chips[160]`;
   new `nano3s_ipc_get_full_telem(out,max)` accessor.
4. **mujina Rust** (avalon_q/mod.rs): extern `nano3s_ipc_get_full_telem`; in the dashboard
   per-chip build it now fills all 160 from the telem port each cycle (supersedes the
   rolling 12-chip window; rolling + chip_ghs4 remain as pre-telem fallback).

### Design notes / why this way
- K230 caps a message at 1024B (K_IPCMSG_MAX_CONTENT_LEN) -> 20 chips/chunk -> 8-chunk burst.
- 512 ports available (IPCMSG_MAX_PORT_NUM) -> dedicated port costs nothing, avoids
  contending with job/nonce/STATUS on mujina_svc/300.
- No extra UART reads: telem re-transmits the table the rolling sweep already populates, so
  it fills the dashboard fast (one cycle) WITHOUT costing mining time. (Per-chip *freshness*
  still = the read cadence; B only speeds the transmission/fill.)

### NOT YET VALIDATED ON HARDWARE
Needs a cold-cycle mujina test. RISK: a 2nd concurrent IPC service rendezvous is untested on
this setup; if it misbehaves, the primary mujina_svc could be affected. Mitigations in place:
telem opens in its own thread on both sides (never blocks mining/connect), and the
confirmed-mining rtos 3237139f is staged as a one-cp fallback. If telem breaks enum/IPC:
`cp /sharefs/rtos_core.setvolt.elf /sharefs/rtos_core.elf; sync` + cold cycle.

### TASK B — VALIDATED ON HARDWARE (2026-12-08)
Cold/warm-boot mujina test with rtos 9deae03b + mujina 1d5f04fe:
- Telem port rendezvous SUCCEEDED both sides: rtos "telemetry port (mujina_telem/301) thread
  started" + shim "telem connected". TWO IPC services (mujina_svc/300 + mujina_telem/301)
  coexist with no disruption -- the integration risk is cleared.
- **All 160/160 chips' per-chip detail delivered via the telem port** -- /data boards[0].chips[]
  showed temp_c populated for all 160 (51-63C), vs the old rolling 14-window.
- Mining healthy throughout: 160 enum, chain hashrate ramped to ~51 TH/s, **0 rejects**.
- Note: /data per-chip fields are {index, temp_c, ghs}; temp (PVT) fills first, per-chip
  `ghs` (SmartSpeed) validates later (same PVT/SS latency as the chain ghsspd) -- expected.
- Reverted to STOCK after the test (earning).

---

## 14. STOCK MODES + PLL-660 UNLOCK + PVT FAST-SWEEP + FREQ-CEILING FIX (2026-12-07)

Device returned to **STOCK earning (~94 TH/s, PSU 1607W)** after this work. All items below
are **built + staged but NOT yet HW-validated**.

### Staged binaries (device on STOCK; next mujina boot picks these up)
- `/sharefs/rtos_core.elf` = **6d70deca** — PLL-660 unlock + PVT fast-sweep (+ chunk-24 telem, ghsmm recompute, stock modes)
- `/data/mujina-minerd` = **aad90780** — freq-ceiling fix (on top of ntime + copium + measured-hashrate + telem-rx + chunk-24 + stock modes)
- `/sharefs/rtos_core.setvolt.elf` = **3237139f** — confirmed-mining FALLBACK (cp over + reboot if 6d70deca misbehaves)

### Stock PLL modes implemented (mujina `avalon_q/mod.rs`)
Read from live stock `gp_cali_param` (hashrate_cali.ini empty on this unit):
- MODE0 LOW  `[267,287,307,327]` @ core_mv 3392 (~22.4V, ≤800W)
- MODE1 MED  `[417,437,457,477]` @ core_mv 3496 (~23.4V, ≤1300W)
- MODE2 HIGH `[480,500,520,540]` @ core_mv 3704 (24.6V, ≤1600W) — matches stock mode2 ~94 TH/s
Env `MUJINA_AVALON_Q_MODE=0|1|2` selects it. **Default (unset) = HIGH.**

### CRITICAL: cold-starting at HIGH stalls rtos (do NOT default-boot HIGH)
`SET_MODE [480,500,520,540]` at COLD start → CORE_RST → rtos stage6 stuck at `phase=top iter=1`,
chips idle (PSU drops), **no enum, no mining**. Stock ramps to 540 *gradually* via gp_cali from a
working low point; it never cold-boots there. **Correct model: enum at LOW (MODE=0), then ramp to
HIGH at runtime.** Restarting mujina does NOT un-stall a stalled rtos — only a reboot resets the big
core. Bring-up scripts must pass `MUJINA_AVALON_Q_MODE=0`.

### BUG — PSU freq-ceiling reverted every tune-up to LOW (FIXED, mujina aad90780)
`tune:` handler set `temp_throttle_base_freq = last_applied_pll_freq` but NOT `psu_ceiling_freq`.
`psu_ceiling_freq` recovers only +TEMP_TARGET_STEP_MHZ per 30s and the combined apply does
`clamped[i] = last_applied_pll_freq[i].min(psu_ceiling_freq[i])`, so a tune to [420,440,460,480]
got dragged straight back to [267,287,307,327]. **Fix: snap `psu_ceiling_freq = last_applied_pll_freq`
on a tune: freq command** (`avalon_q/mod.rs`, right after the temp_throttle_base_freq assignment).
Log signature of the bug: `[nano3s] PSU freq-ceiling: power=1056.0W ceiling=1900.0W freq=[420,440,460,480] -> [267,287,307,327]`.
This was why HIGH never held via `tune:`.

### PVT fast-sweep (rtos 6d70deca) — "most chips didn't send PVT yet"
Root cause: stage6 per-chip detail read used a **12-chip rotating window** (`IPC_STATUS_MAX_CHIPS`)
at a 5s cadence → `ceil(160/12) * 5s = 70s` for the first full temp sweep.
Fix (`rtos_core/src/main.c`):
- `STAGE6_PVT_WINDOW 24` — read 24 chips/cycle of full detail into a local `cs`, write `g_chip_table[phys]`
  (the 160-entry telem table), decoupled from the 12-chip IPC_STATUS message window (st.chips[] still
  carries the first 12 for the legacy STATUS msg).
- `STAGE6_STATUS_INTERVAL_SEC 5 -> 2`.
→ full temp sweep ~`ceil(160/24)*2s = 14s`. Per-chip GHS was already all-160/cycle (cached, no UART).
**Caveat:** 24@2s is ~4-7x the UART load of 12@5s; the HW test MUST watch `err_crc` and hashrate —
if mining degrades, dial `STAGE6_PVT_WINDOW`/interval back.

### PLL table unlocked to 660 MHz (rtos 6d70deca)
`cpm_table` stopped at `{600}`; `get_cpm_pll(freq>600)` returned 0 (invalid) → no PLL set.
- Appended rows 603–660 into `cpm_table` (`pll_cpm_table.c`), `PLL_TABLE_ROWS 293 -> 313` (`pll_cpm_table.h`).
- `pll_mux_word` already covered 600–800 (div_mode 8); `asic_ramp_pll_freq` already ramps 10 MHz/s.
- Natural cap at 660 (requests >660 → code 0).
**660 is UNVALIDATED silicon** (stock max 480, vendor + validated table max 600). Reach only via a
deliberate, slow runtime ramp with live temp/err monitoring. The 603–699 `cpm_table_ABOVE_600MHZ_UNVALIDATED`
array's 603–660 rows were the source; see that array's warning comment.

### Next mujina test procedure
1. `cp /sharefs/init.sh.mujina /sharefs/init.sh; sync; reboot`; bring up with `MUJINA_AVALON_Q_MODE=0`
   (kill stock, watchdog petter, chip-rail power-cycle, fanctl.sh, launch mujina). Expect enum 160/160, mining.
2. Confirm per-chip temps populate in ~14s on the dashboard (PVT fast-sweep).
3. `printf "tune:480,500,520,540,3704,," > /tmp/mujina_control` → with the freq-ceiling fix it should
   HOLD at HIGH and climb toward ~94 TH/s (watch err_crc=0, temp_max, PSU ~1600W).
4. Revert: `cp /sharefs/init.sh.stock /sharefs/init.sh; sync; reboot`.

### STILL OPEN (not started)
Dashboard UI overhaul for Q (view live in Chrome + iterate): mode selector shows stale `MED 338-398MHz`
instead of the stock modes; add a 160-chip thermal grid fed by the fast PVT; show stock LOW/MED/HIGH values.

---

## 2026-12-08 — Warm-reboot reset/enum ROOT CAUSE found + two fixes VALIDATED on HW

Two independent firmware bugs were found and fixed, then tested end-to-end on a **warm reboot**
(the path that had *always* failed before, forcing physical cold-cycles). Both fixes work; the
remaining blocker has moved downstream to nonce production.

### Bug 1 — chips never held in reset during a warm reboot (the 0/160 enum spiral)
**Root cause (confirmed against the K230 reset map, TRM-level):**
- ASIC chain reset = GPIO2, active-high (HIGH=in reset), owned by the RT core, iomux `0x1cf` (pull-up).
- The A3197S needs a true power-on-reset: RST held HIGH *while the 24 V rail ramps*.
- **Cold boot:** the SoC gets the external RSTN pin → the K230 GPIO block resets → GPIO2 reverts to its
  iomux pull-up = HIGH = chips held in reset through the whole power ramp → clean POR → 160/160.
- **Warm reboot:** the K230 has **NO self-triggered full-SoC reset**. A software `reboot` resets only the
  CPU hart(s) and returns to the bootloader; it does NOT re-assert RSTN and does NOT reset the GPIO block.
  The K230 reset controller (RMU) dt-bindings (`canaan-k230-reset.h`, 80 reset lines) lists only
  per-peripheral resets — GPIO_APB (reg 0x24 bit 19) and GPIO_DB (bit 18) are **SW_SET_DONE type**
  (software must explicitly assert AND clear; nothing in the reboot path touches them). So GPIO bank0
  (`0x9140B000`) retains its state across a warm reboot → GPIO2 stays OUTPUT+LOW (chips "running", NOT in
  reset). When the rail is then cycled, chips power-ramp un-reset → bad PLL/UART latch → `a3197s_enumerate()`
  returns 0, chips silent on UART. Only the physical RSTN pin (power cycle) resets GPIO2.
**Fix — "RST high by default":** assert GPIO2 HIGH as the very first action in `main()` (right after
`disable_kernel_watchdog()`, before any stage or `ipc_link_open()`), so the chain is held in reset
regardless of retained GPIO state, through the IPC-connect + 3.4 s rail-settle window; the existing pulse
in `stage6_bounded()` (~main.c:2482) releases it after the rail is stable. Also made `gpio_init()`
idempotent (guard the `open()`) so the early call + per-stage calls don't leak the `/dev/gpio` fd.
Files: `rtos_core/src/main.c`, `rtos_core/src/pin_ctrl.c`.

### Bug 2 — stall-watchdog false-fires on the NTP clock step (killed rtos ~8 s after every boot)
`stage6_hard_watchdog` used `time(NULL)` (CLOCK_REALTIME): `if (time(NULL) - g_stage6_last_progress <
STAGE6_STALL_SEC)`. The device boots with the clock at 1970; `g_stage6_last_progress` is stamped ~1970+8s;
then `ntpd` steps the clock to 2026. The next watchdog tick computes `2026 − 1970` ≈ **1.7e9 s ≫ 900** →
false "genuine stall" → `_exit(3)`. rtos dies before enum ever runs, and nothing relaunches it → the box
falls back to stock. This had been mis-attributed to UART/enum "stalls".
**Fix:** use the monotonic clock for the stall detector — `g_stage6_last_progress = monotonic_ms()/1000`
at all three stamp sites, and `monotonic_ms()/1000 - g_stage6_last_progress` in the check. Immune to the
NTP step. `rtos_core/src/main.c` (~1626, 1893, 1907, 2651, 2689).

### HW test result (warm reboot, MODE=0, rtos build `a7ab4ac8`)
- **rtos SURVIVED boot** — monotonic fix held, no false `exit(3)` (every prior warm boot died here).
- **Chips enumerated/addressed: 158/160 MATCH** on a warm reboot (chips 2–159 all correct). Chip 0
  (`ret=1`, invalid frame) and chip 1 (`ret=2`, silent) at the chain head failed. **Before the RST-high
  fix a warm reboot gave 0/160, raw=0x0, all silent.** Core reset/enum root cause = FIXED.
- IPC connected (`nano3s_ipc_shim id=11`), SET_MODE MODE=0 applied (3392 mV, [267,287,307,327]), rail 24 V,
  Pout 365 W.
- **Strict enum-broadcast count still returns 0** (`post-reset re-enum chip_count=0`); per-chip addressing
  fell back to 160 and found 158. So `a3197s_enumerate()`'s broadcast readback is still not returning the
  count even though the chain is addressable — secondary, worth a look.
- **NOT hashing:** `hashrate=--`, shares=0. Bring-up completed (`post-TARGETH write`) but no nonce frames
  flowed. This is the known separate nonce-production blocker (+ pool 503 on the test worker). The test was
  cut short before this could be chased (see watchdog lesson below).

### LESSON — the watchdog petter must be DETACHED from any monitor process group
`/dev/watchdog` (major 10,130) is the biter (unheld → reboot in ~60–90 s). `/dev/watchdog0` (major 251,0)
has empty `/sys/class/watchdog/watchdog0` attrs and did NOT bite while unheld during a ~200 s run — treat it
as a non-biting stub, but pet it too to be safe. run_q2.sh launches a retry-petter on `/dev/watchdog` FIRST
(correct). **The self-inflicted bite this session:** the monitoring harness ran `sh run_q2.sh` as its child,
so killing the harness killed run_q2's petter → `/dev/watchdog` unheld → bite → reboot → stock. **Rule:**
launch run_q2 fully detached (`setsid`, own session, `</dev/null`), and keep the monitor strictly READ-ONLY.
`/data/go_mujina.sh` does this (detached wd0 petter + run_q2).

### LESSON — rtos_core is a BIG-CORE (RT-Smart) process, invisible to Linux `ps`/`pidof`
`pidof rtos_core.elf` on the Linux side returns nothing even when rtos is alive and running on the big core.
Do NOT use it as a liveness check (an earlier harness falsely concluded "rtos died" from it). Check rtos
liveness via `/sharefs/ipc6.log` growth instead. Also: a manual `./rtos_core.elf --ipc6loop` from Linux is
wrong — rtos is brought up by the boot handoff on the big core; a manual Linux relaunch dies instantly.

### Build (both fixes), toolchain k230rtt GCC 12.0.1 20220505, BOARD=q
`rtos_core_rstfix2.elf` md5 `a7ab4ac8…` → deployed to `/sharefs/rtos_core.elf`. Prev crash build
(`8d25b61b`, O_NONBLOCK uart) backed up at `/sharefs/rtos_core.elf.8d25b61b.bak`. uart_write is the safe
original blocking `write()` (the select/O_NONBLOCK attempts both failed on HW earlier — do not re-try them).

### Next
1. Re-run via `/data/go_mujina.sh` (detached, both watchdogs petted) and chase **nonce production**
   (shares=0 / hashrate=-- despite 158/160 addressable @ 365 W) and the 2 head chips (0,1).
2. Look at why `a3197s_enumerate()` broadcast readback returns 0 while per-chip addressing works.

---

## 2026-12-09 (late2) — ★ FULL STACK WORKING ★ — hashing + live dashboard + thermal ramp. Winning build `6735ff38`

**mujina now: enum 160/160, hashing (~52 TH/s real / 76 nameplate at [340,360,380,400]@3600), live INFO
dashboard fully populated (160 chips, temps, pool shares), chips held 75–80 °C, err_crc=0, 0-rejects.**

### The winning build: `6735ff38` (what it is + why)
Built from the **VM upstream tree** `~/b/nano/mujina-upstream/rtos_core` (copied to `~/up_build`), NOT the Mac
checkout, with ONE patch: the runtime `SET_VOLTAGE_RAW` call changed `send_sync` → `send_only`. Scratchpad:
`rtos_up_fnf_6735ff38.elf`. Pairs with deployed minerd `aad90780`.
- Has (from upstream): **TASK B dedicated telemetry port (mujina_telem / port 301, IPC_MSG_TELEM)**, the
  **struct ipc_status / STATUS protocol that minerd `aad90780` actually expects**, `asic_recompute_ghsmm()`,
  the bring-up SET_VOLTAGE already fire-and-forget (its line ~2928), RST-high.
- Patched by us: runtime `SET_VOLTAGE_RAW` (its line ~2225) `ipc_link_send_sync` → `ipc_link_send_only`.
- Does NOT have (acceptable — booted + hashed reliably this session): my Mac tree's enum-retry loop and
  monotonic-watchdog. Upstream uses `time(NULL)` watchdog + single-shot enum. Add later as insurance.

### TWO divergent source trees — pick upstream for anything shipping
- **Mac checkout** (`~/Desktop/nano-mujina`): has this session's enum-retry + monotonic + both SET_VOLTAGE
  fire-and-forget + ghsmm (I added). HASHES. But **no telem port** and its STATUS struct does NOT match minerd
  `aad90780` → dashboard stays blank ("waiting for first IPC_MSG_STATUS"). Builds: `cd1f59bd`, `790657a3`, `365fbff7`.
- **VM upstream** (`~/b/nano/mujina-upstream`): has telem port + ghsmm + matching protocol, bring-up SET_VOLTAGE
  fire-and-forget. But its runtime SET_VOLTAGE was still `send_sync` (froze at phase=ramp) and it lacks
  enum-retry/monotonic. → fixed to `6735ff38`.
- **Lesson:** the Mac checkout is an OLD branch; the upstream is the canonical dev tree minerd was built
  against. For a build that both hashes AND drives the dashboard, start from upstream.

### The phase=ramp FREEZE — SECOND blocking SET_VOLTAGE (not uart_write)
Earlier builds and upstream froze at `HEARTBEAT iter=1 phase=ramp chip=-1 progress_age=climbing wtmo=0` right
after `CORE_RST pulse + noncemask reconfigured after ramp` — worker never reached the `rr` nonce-read loop, so
no nonces. Long mis-attributed to a blocking `uart_write` after CORE_RST (select/O_NONBLOCK don't work on
RT-Smart). **Real cause: a SECOND blocking SET_VOLTAGE** — the runtime `SET_VOLTAGE_RAW` that minerd sends
after the first SET_MODE ramp. `ipc_link_send_sync` on it never returns (same kd_ipcmsg_send_sync no-timeout
bug as the bring-up one) → frozen at phase=ramp. Both uart_writes are identical safe `write(ch->fd,...)` — NOT
the culprit. Fix = `send_only` on the runtime one too. After the fix: `HEARTBEAT ... phase=rr chip=66` and
shares flow. So BOTH SET_VOLTAGE sites (bring-up + runtime) must be fire-and-forget.

### The INFO page / dashboard ("waiting for first IPC_MSG_STATUS from rtos_core.elf")
The modern dashboard (`:7785/info`, `/dashboard`, `/data`) is driven by minerd `aad90780` from the rtos STATUS +
the dedicated telem port. It stays blank unless the rtos build (a) actually reaches the mining loop and sends
STATUS (needs both SET_VOLTAGE fire-and-forget), (b) uses the **upstream struct ipc_status / telem protocol**
minerd expects, and (c) opens the TASK B telem port (301). `6735ff38` satisfies all three → page populates:
CHAIN SUMMARY (160 online, MINING, real+nameplate hashrate, temp avg/max), commanded PLL/voltage, error
counters, INA226 power, pool shares, and the 160-chip hashrate grid. `ghsmm=0` alone is a separate
display-only gap fixed by `asic_recompute_ghsmm()` (both trees now have it).

### Thermal ramp (live tuning via `/tmp/mujina_control`)
`printf "tune:f0,f1,f2,f3,core_mv,," > /tmp/mujina_control` (read + cleared by minerd's run loop; applies over
IPC in ~200ms, no reboot). core_mv 3392→24.0V, 3600→~24.4V, 3704→24.6V. Ramp 10MHz/s; SET_MODE triggers a
CORE_RST pulse (brief nonce pause — fine now that SET_VOLTAGE is fire-and-forget). Observed bands (ambient had
warmed from the long session, so these run hot sooner than cold runs):
- MODE=0 `[267,287,307,327]@3392`: ~800–900 W, chip temp_max ~71 °C, ~59 TH/s nameplate.
- `[340,360,380,400]@3600`: ~1150 W, **temp_max 75–80 °C**, **~52 TH/s REAL / 76 nameplate**, err_crc=0, 0 rejects. ← held here (75–80 °C target).
- `[420,440,460,480]@3704` (earlier, cooler ambient): ~1550–1600 W (≈ stock power), temp_max ~84 °C.
- Rule: hold when chip `temp_max` reaches the target; hard backstop cut/back-off at 85 °C or >1700 W. For more
  thermal headroom at a given freq, raise fan duty (i2c-3 @0x10 regs 0x11/0x12/0x13, 0–255) and/or drop core_mv
  a notch (user request: "use fans / drop voltage slightly when temp is reached").

### Watchdog-safe launch recap (unchanged, still required)
Flip `init.sh.mujina` → reboot → `setsid nohup sh /data/run_q5.sh </dev/null >/data/run_q5.boot 2>&1 &`.
run_q5 kills stock `-9`, runs `/data/wdt_disable_hold` (WDIOS_DISABLECARD ioctl, md5 `b2b6fcc8`) and gates on
"disabled /dev/watchdog", rail-cycles, launches minerd @ MODE=0 with `MUJINA_LOG=debug`. Revert:
`cp /sharefs/init.sh.stock /sharefs/init.sh; sync; reboot`.

---

## 2026-12-09 (late) — ★ HASHING ACHIEVED on mujina ★ — the no-nonce root cause was a blocking SET_VOLTAGE IPC

**mujina now mines: pool-accepted shares climbing (9→31→47→58→78…), 0 rejects, ~1050 W @ MODE=0 LOW, err_crc=0.**

**Root cause of "enum 160/160 but hashrate=--/shares=0" (the long-standing no-nonce blocker):** rtos stage6
bring-up froze at `stage6: post-TARGETH write`. A clean 150 s capture showed the worker's `entering mining
loop` line NEVER appeared and `/sharefs/pll_lock.log` was never created (so `a3197s_pll_apply()` never ran —
it was NOT a PLL-lock problem). rtos was stuck on the `ipc_link_send_sync(IPC_MSG_SET_VOLTAGE, …, 5000)` call
at `main.c:2646`, right after the TARGET writes and BEFORE `spawn_worker`. That `send_sync` never returned
(the vendor `kd_ipcmsg_send_sync` did not honor its 5 s timeout), so `stage6_worker()` was never spawned →
no nonce reads → no hashing. The minerd shim ACKs that message as **"no-op; PSU on i2c-2 driven by qpsu"** —
i.e. SET_VOLTAGE does nothing on the Q (the PSU is driven over i2c-2 by the launcher), yet the entire mining
bring-up was blocking on it. Doc §7 had named the historical **"SET_VOLTAGE fire-and-forget" hashing build
(md5 `3237139f`)**; `a7ab4ac8`/`365fbff7` had regressed to the blocking call and were therefore NEVER able to
hash (their earlier "validation" only ever covered enum, never nonces).

**Fix:** both no-op SET_VOLTAGE calls in stage6 — bring-up (`main.c:2646`) and runtime voltage tuning
(`main.c:2056`) — changed from blocking `ipc_link_send_sync` to fire-and-forget **`ipc_link_send_only`**, so
bring-up always reaches the mining loop and a live tune can never freeze it. Build on top of the enum-retry
fix: **`scratchpad/rtos_setvolt_fnf.elf` md5 `790657a3`** (BOARD=q, riscv k230rtt GCC 12.0.1). Deployed to
`/sharefs/rtos_core.elf`.

**HW result (warm reboot → mujina → run_q5):** log now shows `SET_VOLTAGE … send_only (fire-and-forget) rc=0`
→ `entering mining loop` → jobs applied per-chip → STATUS flowing → `First share accepted` → shares climbing,
0 rejects, power ramping to ~1050 W, temps ~75 °C, err_crc=0. **This is the first confirmed mujina hashing run
of this session cycle.** Remaining/cosmetic: STATUS `ghsmm=0 ghsspd=0` is the known telemetry-estimator display
bug (real signal = pool-accepted shares, which are flowing); MODE=0 LOW ≈ ~40 TH/s (vs stock ~94) — reaching
full needs the freq ramp (watch the historical phase=top/CORE_RST watchdog interaction when ramping).

---

## 2026-12-09 — BLOCKER #1 SOLVED (watchdog), BLOCKER #2 RE-DIAGNOSED (stratum OK; enum reliability is the real blocker)

A full test cycle today. **The watchdog handoff is solved, and the "no pool jobs" theory was wrong.**
Net: the remaining blocker is **warm-reboot enum reliability** + nonce production — not the watchdog, not stratum.

### ✅ BLOCKER #1 SOLVED — the watchdog is DISABLED via the vendor ioctl, not petted
Every prior attempt (run_q2 v3/v4 "petter-first", run_q3 "kill-first") failed because `/dev/watchdog`
(major 10,130) is **exclusive-open AND nowayout**: while mm_miner holds it, open returns `EBUSY`; after
mm_miner is killed `-9` and its fd closes, the in-kernel watchdog keeps running and the node still
refuses re-open. So **no petter can ever grab `/dev/watchdog` on this box.** Observed directly:
`sh -c 'exec 9>/dev/watchdog'` → `can't create /dev/watchdog: Device or resource busy` with no userspace holder.
- **The real fix already existed in-repo:** `rtos_core/tools/wdt_disable_hold.c` (compiled binary at
  `scratchpad/deploy/wdt_disable_hold`, md5 `b2b6fcc8`, static RISC-V). It replays the EXACT ioctl the
  vendor mm_miner uses in its **SIGTERM** handler — `ioctl(fd, WDIOC_SETOPTIONS, &WDIOS_DISABLECARD)`
  (confirmed from the vendor disassembly, VA `0x4e9ec`) — to genuinely **disable** the watchdog, then
  holds the fd open forever (never close → no nowayout re-arm). `-9` skips mm_miner's own disable, which
  is why every earlier run bit; this helper does it for us so mm_miner can still be killed `-9` (SIGTERM
  poisons the ASIC chain, so -9 is required).
- The doc's earlier claim (§5 "run_q2 v3") that *"this K230 driver ignores WDIOS_DISABLECARD"* was **WRONG**.
  It does honor it — the vendor's own binary relies on it. That mistaken belief sent three sessions down
  the petter rabbit hole.
- **Validated on HW:** `run_q4.sh` → kill stock `-9` → `wdt_disable_hold` → log `watchdog: disabled /dev/watchdog`,
  fd held by its pid → **no bite, stable for minutes** across multiple runs. Launcher: `/data/run_q4.sh` (and
  `run_q5.sh`, identical but `MUJINA_LOG=debug`). Helper + petter deployed at `/data/wdt_disable_hold`,
  `/data/watchdog_pet.sh`. (The ioctl-disable is strictly better than `watchdog_pet.sh`; keep the petter only
  as a fallback.)

### ✅ BLOCKER #2 RE-DIAGNOSED — stratum/pool is FINE; "no jobs" was a logging artifact
Earlier I concluded the pool never sent work (saw `Subscribed.` then nothing). **That was a log-filter
artifact**, not reality: the modules log under bare targets (`stratum_v1::client`, `job_source::stratum_v1`),
so `MUJINA_LOG=info,mujina_miner=debug` matched NONE of them — only global `info` applied, hiding every
DEBUG line. Re-running with **`MUJINA_LOG=debug`** showed the full handshake working perfectly:
```
Pool authorized version rolling → Subscribing → Subscribed → Authorized
Pool difficulty changed 125K → 27.9K
Received job from pool   (repeating every ~10s, continuously)
```
So the pool authorizes worker `Unknown_aadhi.Avalon_Q_testing_MUJINA` and **streams jobs + difficulty fine**.
`hashrate=--, shares=0` is purely a **downstream consequence of enum failing** (no chips → no nonces → no
shares). The 503s in the log are mujina's OWN HTTP API server (`tower_http` on :7785) returning 503 until
telemetry populates — harmless, unrelated. **Lesson: always test mujina with `MUJINA_LOG=debug`.**

### ⛔ THE REAL BLOCKER — warm-reboot enum is intermittent (RST fix improved it, didn't make it deterministic)
Two back-to-back runs, **identical build (`a7ab4ac8`) and identical launcher**, different results:
| run | enum | power at enum | note |
|-----|------|---------------|------|
| q4  | **160/160** MATCH | ~388 W (chips powered) | clean POR |
| q5  | **0/160** (all `ret=2` silent) | ~100 W, decaying to 63 W (chips never powered) | bad latch |

rtos stage6 enum sequence (`main.c:2408–2508`): `ipc_link_open()` blocks for minerd →
**blind `delay_ms(3400)` rail-settle** → **single** RST pulse (deassert 5ms / assert 10ms / deassert 100ms) →
`a3197s_enumerate()` **exactly once** (no retry). When the 24 V rail hasn't fully settled at that instant,
the chips latch a bad PLL/UART state and go silent (`ret=2`), enum returns 0, and **nothing retries** → the
whole run is dead at 63 W. The RST-high-default fix (holds chips in reset through the ramp) removed the
*retained-LOW* failure, raising odds to ~160/160, but the single-shot blind-delay enum is still a coin-flip
on a warm reboot. This matches doc §7's standing observation that a **cold power cycle is the reliable path**.

### RECOMMENDED FIXES (ranked, for next session — all offline code changes)
1. **Enum retry loop in rtos stage6 (highest value).** ✅ **IMPLEMENTED + BUILT 2026-12-09.** Wrapped the
   RST-pulse + `uart_init` + `a3197s_enumerate()` in a retry loop (`main.c` ~2484–2548): up to
   `STAGE6_ENUM_RETRIES=5` attempts, keeps the best count, stops as soon as the full chain (`STAGE6_CHIP_COUNT=160`)
   answers; each retry adds a `delay_ms(400)` extra settle before re-pulsing RST so a slow rail gets more time;
   `gpio_asic_rst_init()` once before the loop; preserves the original fallback (chip_count defaults to 160 if
   every attempt returns 0). New log lines: `post-reset re-enum attempt N/5 chip_count=X` and
   `enum settled chip_count=X (target 160) FULL|PARTIAL`. Build: `scratchpad/rtos_enumretry.elf` **md5 `365fbff7`**
   (riscv toolchain k230rtt GCC 12.0.1, BOARD=q, 524800 B; retry strings verified embedded).
   **TESTED ON HW 2026-12-09:** deployed to `/sharefs/rtos_core.elf` (prev `a7ab4ac8` → `.a7ab4ac8.bak`), warm reboot →
   mujina → run_q5. Log: `re-enum attempt 1/5 chip_count=160` → `enum settled chip_count=160 (target 160) FULL`,
   160/160 MATCH, chips powered STABLE ~365–387 W @ MODE=0 (no decay). Hit 160 on attempt 1 so the retry didn't fire
   this run, but the loop is in place for the ~50% of warm boots that would've been 0/160. **Still NOT hashing** at
   160/160: `hashrate=--`, `shares=0` for 2m+, NO `STATUS`/nonce lines in ipc6.log — though the pool streams jobs.
   Nonce-production blocker now cleanly isolated AT 160/160 (not an enum artifact). NEXT: why does rtos stage6 worker
   emit no STATUS/nonce after `post-TARGETH write` (compare §7, which hashed ~40 TH/s at 160/160 on an earlier build).
   — Binary/vendor investigation that led here: our rtos binary `a7ab4ac8` == source (verified via riscv objdump
   in the VM — `a3197s_enumerate` is broadcast UART_INIT → `delay_ms(150)` → `read_fifo`, single-shot, returns 0
   on silent read; no corruption). The vendor A3197S chain-enum reference is UNAVAILABLE (big-core `asic_miner`
   is encrypted; the `Avalon_mm` scratchpad clone is empty; SDK not cloned). The vendor little-core (`mm_miner`,
   confirmed Avalon Q = `avalon_quiet`) does one extra step we skip: `hashmcu_init → hashmcu_reset` drives the
   hashboard-MCU reset GPIO30 (`hb_reset_map[0]=0x1e`) low 1 ms → high → 10 ms via sysfs — candidate secondary
   lead (mujina reached 160/160 in q4 without it, so not strictly required).
2. **Replace the blind `delay_ms(3400)` with a rail-voltage poll.** Read PSU Vstring (`i2cget -y 2 0x2c 0x07 w`,
   10 mV units) — but rtos can't do i2c-2 from the big core, so either (a) have the LITTLE-core launcher
   confirm the rail is ≥ target before letting minerd connect, or (b) lengthen the settle to ~5–6 s. Lower
   value than #1 but complementary.
3. **Drop run_q4/q5's own rail OFF/ON cycle** and let rtos own reset/settle timing (RST-high already holds
   chips through the ramp); the extra cycle only adds a second settle race. Test with/without.
4. Then confirm **nonce production** on a 160/160 run: with jobs flowing (confirmed) + MODE=0, watch for
   `First share accepted` and `hashrate`. If still zero at 160/160, chase the nonce-return path (chain head
   chips, noncemask, TARGET). The earlier §7 run hashed ~40 TH/s at 160/160, so the path can work.

### Device state at stop (2026-12-09)
- **Reverted to STOCK, earning ~94 TH/s.** `init.sh`=stock, mm_miner+cg_miner, rail on, watchdog held by stock. Safe.
- `/sharefs/rtos_core.elf` still md5 `a7ab4ac8` (RST-high + monotonic). No new rtos build this session (fixes above are NOT yet coded).
- New on device: `/data/run_q4.sh`, `/data/run_q5.sh`, `/data/wdt_disable_hold` (md5 `b2b6fcc8`), `/data/watchdog_pet.sh`.
- Source `main.c`/`pin_ctrl.c` RST+monotonic fixes still in working tree, NOT git-committed.

### How to launch (watchdog-safe, CURRENT working procedure)
1. `cp /sharefs/init.sh.mujina /sharefs/init.sh; sync; : > /sharefs/ipc6.log; : > /data/mujina.log; reboot`.
2. After boot (rtos shows `waiting for IPC connect`), launch FULLY DETACHED:
   `setsid nohup sh /data/run_q4.sh </dev/null >/data/run_q4.boot 2>&1 &`
   (run_q4 kills stock `-9`, runs `wdt_disable_hold` + gates on `disabled /dev/watchdog`, rail-cycles, launches minerd @ MODE=0).
   Use `run_q5.sh` instead when you need the full `MUJINA_LOG=debug` stratum trace.
3. Monitor READ-ONLY: `/sharefs/ipc6.log` for `re-enum chip_count` / `addr-check…MATCH`; `/data/mujina.log`
   for `Received job` / `First share accepted` / `hashrate`; i2c power. rail-off ONLY on real >85 °C / >1700 W.
   rtos liveness = ipc6.log growth, NOT `pidof` (big-core invisible).
4. **If enum < 160: it's the intermittency above — reboot and retry (or implement fix #1).** A 160/160 run is
   the prerequisite for any hashing.
5. Revert to stock: `cp /sharefs/init.sh.stock /sharefs/init.sh; sync; reboot` → confirm mm_miner + rail ramp to ~1600 W.
