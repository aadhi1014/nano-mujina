//! Avalon Nano3s board driver.
//!
//! Bridges the mujina-miner scheduler/stratum stack to `rtos_core.elf`
//! (the RTOS/big-core side that owns UART3 to the A3197S chain) over the
//! IPCM protocol, via a C shim (`rtos_core/tools/nano3s_ipc_shim.c`,
//! linked in by `build.rs` when the `nano3s` feature is enabled).
//!
//! Modeled as a SINGLE [`HashThread`] for the whole 12-chip chain, not
//! twelve -- there is one UART and one IPC channel, and `rtos_core.elf`
//! does its own per-chip addressing internally (`toast_chip_select`).
//!
//! # Extranonce2 width
//!
//! Pools negotiate different `extranonce2_size`s (e.g. 3, 4, 6, 8 bytes).
//! The A3197S chip has exactly one 32-bit `nonce2` slot
//! (`struct ipc_job.nonce2_start`, a `uint32_t`), so it varies the low
//! `min(size, 4)` bytes (`nonce2_size` in the IPC job); for sizes above
//! 4 the fixed upper bytes (`en2_high`) are spliced into the coinbase
//! right after it, so the coinbase length and merkle root match what the
//! pool expects. Ported from IxTechCrypto/mujina.
//!
//! # Byte-order notes
//!
//! - `prev_blockhash` goes into the header buffer via
//!   `BlockHash::to_byte_array()` unchanged -- no word-reversal, no
//!   byte-swap.
//! - Merkle branches (`MerkleRootTemplate::merkle_branches`) are used
//!   raw, no reversal, matching
//!   `MerkleRootTemplate::compute_merkle_root()`'s climb algorithm.
//! - The 4-byte nonce2 is written into the coinbase in little-endian byte
//!   order (`nonce2.to_le_bytes()`), matching `miner_gen_nonce2_work()`'s
//!   raw `memcpy` of nonce2's native in-memory bytes.
//! - version/ntime/nbits are stored as plain native (little-endian on
//!   this riscv64 target) `u32` words, no swap.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use bitcoin::hashes::Hash;
use bitcoin::hashes::sha256d;
use tokio::sync::{mpsc, watch};

use super::{BackplaneConnector, BoardInfo, VirtualBoardDescriptor};
use crate::api_client::types::{
    BoardTelemetry, Fan, PowerMeasurement, TemperatureSensor, ThreadTelemetry,
};
use crate::asic::hash_thread::{
    HashTask, HashThread, HashThreadCapabilities, HashThreadEvent, HashThreadStatus, Share,
};
use crate::job_source::{Extranonce2, GeneralPurposeBits, MerkleRootKind, MerkleRootTemplate};
use crate::types::{Difficulty, HashRate, Temperature};

// ---------------------------------------------------------------------------
// FFI: rtos_core/tools/nano3s_ipc_shim.{h,c}
// ---------------------------------------------------------------------------

/// Mirrors `nano3s_nonce_t` (nano3s_ipc_shim.h) field-for-field.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Nano3sNonce {
    job_id: u32,
    nonce2: u32,
    nonce: u32,
    asic_id: u16,
    miner_id: u8,
    ntime: u8,
    mid_id: u8,
}

const NANO3S_STATUS_MAX_CHIPS: usize = 12;

/// Mirrors `nano3s_chip_status_t` (nano3s_ipc_shim.h) field-for-field.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Nano3sChipStatus {
    temp_c: f32,
    volt_mv: f32,
    pll_cnt: [u8; 4],
    pll_freq: [u16; 4],
    nonce_timeout: u32,
    nonce_heartbeat: u32,
    nonce_data: u32,
    ghsspd: f32,
    spd_dh: f32,
}

/// Mirrors `nano3s_status_t` (nano3s_ipc_shim.h) field-for-field. Carries a
/// per-chip breakdown plus measured hashrate/fail-rate and chain-wide
/// error counters.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Nano3sStatus {
    asics_total: u32,
    ghsmm: u32,
    ghsspd: u32,
    spd_dh: f32,
    temp_avg: f32,
    temp_max: f32,
    pll_freq: [u32; 4],
    err_crc: u32,
    voltage_mv: u32,
    paused: u8,
    nonce_read_err: u32,
    nonce_bad_len: u32,
    nonce_overflow: u32,
    regread_err: u32,
    chip_count: u8,
    chips: [Nano3sChipStatus; NANO3S_STATUS_MAX_CHIPS],
}

/// Per-chip detail for the dashboard's Info page -- JSON-friendly
/// reshaping of `Nano3sChipStatus` (wire types stay as-is, no unit
/// conversion here; the page does that).
#[derive(Clone, Debug, Default, serde::Serialize)]
pub(crate) struct Nano3sChipDetail {
    pub chip: u8,
    pub temp_c: f32,
    pub volt_mv: f32,
    pub pll_cnt: [u8; 4],
    pub pll_freq: [u16; 4],
    pub nonce_timeout: u32,
    pub nonce_heartbeat: u32,
    pub nonce_data: u32,
    pub ghsspd: f32,
    pub spd_dh: f32,
}

/// Full chain + per-chip detail snapshot -- everything the dashboard's
/// Info page shows, sourced from the `IPC_MSG_STATUS` wire struct plus
/// the INA226 power read and pool accept/reject counters. Built once per
/// status poll (~200ms) in `run_worker()`, stored in `NANO3S_DETAIL`,
/// read by `dashboard.rs`'s `/nano3s-detail` route. Kept separate from
/// the generic multi-board `BoardTelemetry` (api_client/types.rs), which
/// has no per-chip fields.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub(crate) struct Nano3sDetail {
    pub ipc_connected: bool,
    pub paused: bool,
    pub asics_total: u32,
    /// Theoretical nameplate hashrate (PLL config * core count), GH/s.
    pub ghsmm: u32,
    /// Measured hashrate (SmartSpeed pass-count based), GH/s.
    pub ghsspd: u32,
    /// Internal SmartSpeed fail rate, percent.
    pub spd_dh: f32,
    pub temp_avg: f32,
    pub temp_max: f32,
    /// Last commanded (not read back) PLL frequency per domain, MHz.
    pub pll_freq_commanded: [u32; 4],
    /// Last commanded (not read back) core voltage, mV.
    pub voltage_mv_commanded: u32,
    pub err_crc: u32,
    pub nonce_read_err: u32,
    pub nonce_bad_len: u32,
    pub nonce_overflow: u32,
    /// Chain-wide only; no per-chip breakdown exists.
    pub regread_err: u32,
    pub chips: Vec<Nano3sChipDetail>,
    /// USB-C PD input rail (INA226), not the ASIC core rail. ~27V typical.
    pub ina_bus_v: f64,
    pub ina_current_a: f64,
    pub ina_power_w: f64,
    pub shares_found: u32,
    pub shares_accepted: u64,
    pub shares_rejected: u64,
    pub difficulty: f64,
    pub job_id: Option<u32>,
    /// Highest difficulty achieved by any nonce this process has seen
    /// (session-scoped, resets on restart), regardless of whether it
    /// cleared the pool's share target. See [`BEST_SHARE_DIFF`].
    pub best_share_diff: f64,
}

static NANO3S_DETAIL: std::sync::Mutex<Option<Nano3sDetail>> = std::sync::Mutex::new(None);

/// Running max of every nonce's achieved difficulty, updated in
/// `verify_and_build_share()`. Same overflow guard as the hashrate
/// estimator (`NANO3S_MAX_SANE_DIFFICULTY`) -- a corrupted/garbled nonce
/// can otherwise report a spurious near-infinite difficulty that would
/// dominate this forever.
static BEST_SHARE_DIFF: std::sync::Mutex<f64> = std::sync::Mutex::new(0.0);

/// Ring buffer of recent hashrate-autotune log lines (every `eprintln!`
/// under the `[nano3s] autotune:` prefix also lands here, via
/// [`autotune_log`]), so the dashboard's Tuning page can show a live
/// history without tailing the process's own log file -- there's no
/// guarantee the caller even has filesystem access to it (a different
/// container/supervisor setup, no known fixed path in this crate at all).
static AUTOTUNE_LOG: std::sync::Mutex<VecDeque<AutotuneLogLine>> =
    std::sync::Mutex::new(VecDeque::new());
/// Capped generously past what the Tuning page needs to show (a
/// scrollable handful of recent lines) -- cheap to keep more since each
/// line is short and this never touches disk.
const AUTOTUNE_LOG_CAPACITY: usize = 100;

#[derive(Clone, serde::Serialize)]
pub(crate) struct AutotuneLogLine {
    /// Unix seconds -- the dashboard formats this client-side rather than
    /// this crate pulling in a timezone-aware formatting dependency for
    /// one field.
    pub ts: u64,
    pub line: String,
}

/// Logs an autotune state-transition message both to stderr (unchanged
/// behavior, still visible in whatever supervisor/log file captures
/// stdout/stderr) and into [`AUTOTUNE_LOG`] for the dashboard. All
/// `[nano3s] autotune: ...` messages in the hashrate-autotune loop and its
/// enable/disable match arms go through this rather than a bare
/// `eprintln!`, so the two never drift out of sync.
fn autotune_log(msg: String) {
    eprintln!("{msg}");
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut log = AUTOTUNE_LOG.lock().unwrap_or_else(|e| e.into_inner());
    log.push_back(AutotuneLogLine { ts, line: msg });
    while log.len() > AUTOTUNE_LOG_CAPACITY {
        log.pop_front();
    }
}

/// Snapshot of recent autotune log lines, newest last -- same order the
/// dashboard wants to render them in. Called from `dashboard.rs`'s
/// `/api/v0/boards/{name}/autotune-log` route.
pub(crate) fn get_autotune_log() -> Vec<AutotuneLogLine> {
    AUTOTUNE_LOG
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .collect()
}

/// Latest full detail snapshot, or `None` if no STATUS has arrived yet
/// (e.g. IPC not connected). Called from `dashboard.rs`'s `/nano3s-detail`
/// route.
pub(crate) fn get_detail_snapshot() -> Option<Nano3sDetail> {
    NANO3S_DETAIL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

unsafe extern "C" {
    fn nano3s_ipc_open() -> i32;
    #[allow(clippy::too_many_arguments)]
    fn nano3s_ipc_send_job(
        job_id: u32,
        nonce2_start: u32,
        nonce2_offset: i32,
        nonce2_size: i32,
        coinbase: *const u8,
        coinbase_len: u32,
        merkle_offset: i32,
        merkles: *const u8,
        nmerkles: i32,
        header: *const u8,
        target: *const u8,
        work_restart: u8,
        vmask: *const u32,
    ) -> i32;
    fn nano3s_ipc_poll_nonce(out: *mut Nano3sNonce) -> i32;
    fn nano3s_ipc_get_status(out: *mut Nano3sStatus) -> i32;
    fn nano3s_ipc_pause() -> i32;
    fn nano3s_ipc_resume() -> i32;
    fn nano3s_ipc_set_mode(pll_freq: *const u32, work_mode: u8) -> i32;
    /// Triggers rtos_core's IPC_MSG_SET_VOLTAGE round trip at runtime with
    /// an externally-supplied target. Used by the dashboard/API tuning
    /// endpoint (`write_tuning_command()` below) to change core voltage
    /// live, no reboot required.
    fn nano3s_ipc_set_voltage_raw(target_mv: i32) -> i32;
    fn nano3s_ipc_close();
}

/// PLL ramp target sent once at board startup via IPC_MSG_SET_MODE.
/// `[0]` is the ramp target rtos_core ramps toward; the rest step by
/// `[1]-[0]` per domain (see main.c's stage6_worker()).
///
/// Values are the factory calibration for work_mode=0 (LOW), from
/// `/data/factory/hashrate_cali.ini` (`[mode0] cali_param0 =
/// 62-80-3392-210-20`), parsed per `cali_param_t`:
/// `max_pout(W)-temp(C)-volt(mV)-pll_start(MHz)-pll_interval(MHz)`.
/// `pll_start`=210MHz, `pll_interval`=20MHz -> ramp target
/// [210,230,250,270], kept under a 280MHz safety ceiling.
const NANO3S_PLL_FREQ_TARGET: [u32; 4] = [210, 230, 250, 270];
/// Placeholder pre-STATUS hashrate estimate, used only until real STATUS
/// telemetry (cal_ghsmm() in rtos_core/src/toast.c) arrives.
const NANO3S_EXPECTED_HASHRATE_GHS: f64 = 100.0;

/// Ceiling on a single nonce's recorded difficulty for the fleet-level
/// hashrate estimator. `verify_and_build_share()` records every reported
/// nonce's achieved difficulty; `Difficulty::from_hash()` returns
/// `Difficulty::MAX` if the computed hash is exactly zero (e.g. from a
/// corrupted/garbled nonce), which would otherwise dominate the
/// estimator's sliding window. Values above this ceiling are clamped
/// before being fed into the estimator.
const NANO3S_MAX_SANE_DIFFICULTY: u64 = 100_000_000_000;

/// Power-target voltage loop: given a target power in watts
/// (`MUJINA_NANO3S_POWER_TARGET_W`, unset = feature off), steps core
/// voltage up when measured power is below target and down when above,
/// based on `ina_power_w` feedback (see `read_power_estimate()`), via the
/// same live-tuning IPC path the dashboard/API use.
///
/// Step size matches the DC/DC controller's voltage quantization
/// (`mV = 3600 +/- magnitude*26`), so every step lands on a value the
/// hardware can represent exactly.
const POWER_TARGET_STEP_MV: i32 = 26;
/// Dead-band around the target -- avoids stepping on every check for
/// sample-to-sample noise in `ina_power_w`.
const POWER_TARGET_DEADBAND_W: f64 = 5.0;
/// Allowed voltage range for MED's frequency table (338-398MHz). Steps
/// never go outside this range regardless of how far off-target power
/// reads.
const POWER_TARGET_MIN_MV: i32 = 3496;
const POWER_TARGET_MAX_MV: i32 = 3800;
/// Voltage value to avoid landing on exactly (causes core-domain
/// migration collapse). A step that would land here takes one further
/// step in the same direction instead.
const POWER_TARGET_AVOID_MV: i32 = 3600;
/// Hard safety trip, independent of the configured target: step down
/// immediately, ignoring hysteresis/interval, if power ever reads above
/// this. Raised from the original 120W (itself under a documented 133W
/// device ceiling) to 137W on 2026-09-16 at explicit user request, after
/// confirming this device's connected PSU (28V EPR, verified via
/// pd_ceiling_w_for_voltage -- see that function's doc comment) can
/// actually supply up to 140W, and after flagging that this overrides
/// the previously-established 133W limit.
const POWER_TARGET_SAFETY_W: f64 = 137.0;
/// How often this loop is allowed to change voltage -- gated past the
/// SmartSpeed accumulation window (~131.1s, see toast.c's
/// read_asic_spdlog()) so each step gets a chance to settle before being
/// judged. The condition is still evaluated on every ~15s STATUS refresh,
/// just not acted on that often.
const POWER_TARGET_CHECK_INTERVAL: Duration = Duration::from_secs(150);

/// How often the PSU-ceiling frequency floor-extension is allowed to
/// step (either direction) -- unlike voltage, frequency changes power
/// draw near-instantly, so with no gate at all the measurement one tick
/// later just reflects the step just taken, and the loop chases its own
/// tail: live-verified 2026-09-16 a full down-to-floor-then-back-up
/// sawtooth completing in well under 30s with no gate. Shorter than
/// POWER_TARGET_CHECK_INTERVAL since frequency (unlike voltage's
/// SmartSpeed accumulation window) has no comparable settling
/// requirement of its own -- this exists purely to break the
/// self-referential loop above.
const PSU_FREQ_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Temperature-target PLL frequency auto-throttle: given a target chip
/// temperature (`temp_target_c` local var below, unset = feature off),
/// steps PLL frequency down when the hottest chip (`temp_max`) reads
/// above target and back up when comfortably under, recovering only up
/// to the last dashboard-commanded frequency. Mirrors the vendor's own
/// stock dashboard's "PLL Temperature-Target Control" (P-controller on
/// TMax, dead-band, per-tick step, emergency step near the thermal
/// ceiling -- see NANO3S_DOCS.md SS19/20). Runs on every ~15s STATUS
/// refresh, same cadence the emergency case needs to react promptly.
///
/// Distinct from the Fan Control card's `target_temp_c`
/// (`PATCH /boards/{name}/fan`): that adjusts fan duty via the C
/// harness's PID and never touches PLL frequency. This loop is the
/// reverse -- it never touches the fan, only clock speed -- for when fan
/// alone can't hold the chain at target.
const TEMP_TARGET_DEADBAND_C: f64 = 2.0;
const TEMP_TARGET_STEP_MHZ: i32 = 10;
/// Immediate step (bypassing the dead-band) once `temp_max` reaches this,
/// regardless of the configured target -- matches the vendor's own
/// emergency threshold.
const TEMP_TARGET_EMERGENCY_C: f64 = 92.0;
const TEMP_TARGET_EMERGENCY_STEP_MHZ: i32 = 30;
/// Never throttle below this -- keeps the chain hashing something even
/// under sustained thermal pressure rather than stepping to a stall.
/// Matches the frequency floor `patch_board_tuning` already validates.
const TEMP_TARGET_MIN_MHZ: u32 = 100;

/// Hashrate-mode autotune: given a target TH/s (`autotune_hashrate_target_ths`
/// local var below, unset = feature off), searches for the lowest-power
/// frequency/voltage combination that reliably sustains it, taking over
/// both frequency and voltage (power-target/temp-target go idle while
/// this runs -- see the `autotune_hashrate:` match arm).
///
/// The search is a single scalar "level" in `[0.0, 1.0]`
/// (0.0=LOW/0.5=MED/1.0=HIGH), linearly interpolated between the three
/// real calibrated anchor points from `hashrate_cali.ini` (see
/// `AUTOTUNE_ANCHORS`) rather than independently searching frequency
/// and voltage -- every point the search can land on is a blend of
/// already-validated operating points, never a wild, untested
/// combination. `level_to_freq_voltage_limit()` does the interpolation,
/// including skipping `POWER_TARGET_AVOID_MV` (straight-line
/// interpolation between MED's 3496mV and HIGH's 3704mV would otherwise
/// cross exactly through it) and quantizing to the real 26mV step grid.
///
/// Step size/cadence trade gradualness for speed -- the settling
/// rationale from POWER_TARGET_CHECK_INTERVAL/PSU_FREQ_CHECK_INTERVAL
/// (a tick judged against the effect of the step just taken chases its
/// own tail) still applies, but hashrate is a direct nonce count rather
/// than the SmartSpeed-accumulated stat those two are gated around, so
/// there's more room to move: step size raised from an initial 0.05 to
/// 0.15 and the interval trimmed from 150s to 90s at explicit user
/// request ("make it climb faster") once the original conservative
/// values were live-verified to converge safely with no oscillation.
/// Lowered from an initial 0.15 at explicit user request ("why is pll
/// going up too fast") -- live-verified 2026-09-17 that 0.15 could
/// overshoot the 137W ceiling by a real amount (140W measured briefly)
/// between a step and the safety check catching it, since power/temp
/// lag a frequency/voltage change by more than one tick (SmartSpeed
/// accumulation, thermal mass). A smaller step directly bounds how
/// large that per-step overshoot can be, independent of the check
/// interval. Still faster than the original 0.05 this session started
/// with.
const AUTOTUNE_LEVEL_STEP: f64 = 0.08;
/// How far past HIGH (level=1.0) the search is allowed to extrapolate,
/// at explicit user request ("go above HIGH as long as power stays
/// under 137W") -- a generous backstop against unbounded growth, not
/// the real limiting factor: `level_to_freq_voltage_limit`'s own
/// per-field clamps (500MHz/domain, 3800mV) saturate the useful range
/// well before this at roughly level~=1.12-1.15, and the power/temp
/// hard safety checks apply at every level regardless of range.
const AUTOTUNE_LEVEL_MAX: f64 = 2.0;
const AUTOTUNE_CHECK_INTERVAL: Duration = Duration::from_secs(90);
/// Minimum gap between forced-down safety steps -- live-verified
/// 2026-09-16 that with no gate at all, a genuine 91.2C reading (a real
/// trip, correctly overriding the search direction) got judged on every
/// loop iteration while `nano3s_ipc_get_status()` kept returning that
/// exact same cached value faster than the sensor itself refreshes,
/// cascading ~48 consecutive steps straight to the floor instead of the
/// one or two steps actually needed to clear it. Not a safety problem
/// (dropping to LOW is always the safe direction), but it threw away
/// all search progress on a single stale-read burst.
///
/// Raised from an initial 5s at explicit user request ("power dropped
/// too fast to 92W") after a genuine (non-stale) over-limit condition
/// still produced six back-to-back steps in ~30s -- each individually
/// justified, but each fired before the previous step's real cooling
/// effect had time to show up in a fresh reading. Still short enough
/// to react to a real emergency far faster than the normal
/// AUTOTUNE_CHECK_INTERVAL search cadence, and less load-bearing now
/// that AUTOTUNE_TEMP_CEILING_C is a rare last-resort rather than
/// routine control (see that constant's doc comment).
const AUTOTUNE_FORCED_STEP_COOLDOWN: Duration = Duration::from_secs(15);
/// Below-target dead-band -- steps up promptly, since under-target is
/// the "not doing the job" direction.
const AUTOTUNE_HASHRATE_DEADBAND_THS: f64 = 0.15;
/// Above-target dead-band before a down-step is even considered --
/// deliberately wider than the up dead-band. Hashrate is noisy
/// (pool-difficulty/share-timing driven, not a smooth signal like power
/// or temperature), so a symmetric band here would walk the level up
/// and down forever chasing noise.
const AUTOTUNE_HASHRATE_DEADBAND_ABOVE_THS: f64 = 0.30;
/// Consecutive over-target ticks required before actually stepping
/// down, on top of the wider dead-band above -- the second half of the
/// same anti-oscillation guard.
const AUTOTUNE_HASHRATE_DOWN_CONFIRM_TICKS: u32 = 3;
/// Autotune's own hard temp ceiling -- deliberately decoupled from
/// AUTOTUNE_ANCHORS' 90C HIGH-mode limit (used elsewhere for
/// interpolation) at explicit user request ("use fans to control
/// temps then voltage for power"). Routine temperature regulation is
/// now the fan PID's job (mujina_test_harness.c, targeting 90C with
/// its own 100C emergency) -- live-verified 2026-09-17 that autotune's
/// level backing off at the same 90C the fan already handles caused a
/// jarring, fast power/hashrate drop (six consecutive forced-down
/// steps in ~30s) on top of what the fan was already doing. This stays
/// as a genuine last-resort backstop for if the fan can't keep pace at
/// all, not a routine control input -- kept a real margin under the
/// fan's own 100C emergency so it's never the first thing to trip.
const AUTOTUNE_TEMP_CEILING_C: f64 = 97.0;

/// `(level, pll_freq_mhz, voltage_mv, temp_limit_c)` calibration anchors
/// from `/data/factory/hashrate_cali.ini` -- LOW/MED/HIGH, the same
/// three real validated operating points every other feature in this
/// file (temp-target's recovery ceiling, the power-target voltage
/// range) is ultimately anchored to.
const AUTOTUNE_ANCHORS: [(f64, [u32; 4], u32, f64); 3] = [
    (0.0, [210, 230, 250, 270], 3392, 80.0),
    (0.5, [338, 358, 378, 398], 3496, 85.0),
    (1.0, [420, 440, 460, 480], 3704, 90.0),
];

/// Interpolates `(pll_freq_mhz, voltage_mv, temp_limit_c)` for a given
/// autotune level -- see `AUTOTUNE_LEVEL_STEP`'s doc comment for why
/// this is the whole search space rather than two independent axes.
///
/// `level > 1.0` (past HIGH) is allowed, at explicit user request
/// ("go above HIGH as long as power stays under 137W") -- continues the
/// same MED->HIGH slope rather than refusing to extrapolate, but every
/// output field is still hard-clamped to this project's own absolute
/// validated bounds: 500MHz/domain (`patch_board_tuning`'s own
/// validator) and `POWER_TARGET_MAX_MV` (3800mV) for frequency/voltage.
/// `temp_limit_c` is NOT interpolated at all -- fixed at the highest
/// limit across `AUTOTUNE_ANCHORS` (HIGH's 90C) regardless of level, at
/// explicit user request. Power itself is bounded separately by
/// `effective_safety_w` in the autotune block, regardless of level.
/// Voltage/frequency ordering, per Canaan's reference V/F loop
/// (canaan_sdk_for_linux `mm_vf.c`, `vf_step_toward()`): raise voltage
/// *before* raising frequency, and lower frequency *before* lowering
/// voltage, so the chips never run a clock at a voltage meant for a
/// lower one. rtos_core ramps frequency asynchronously (10MHz/s), so a
/// voltage decrease is queued and applied only once every chip's
/// read-back PLL frequency has come down (`pll_settled_at_or_below`).
/// Increases (and the first-ever voltage, when nothing is known) apply
/// immediately.
fn is_voltage_decrease(current_mv: Option<i32>, new_mv: i32) -> bool {
    current_mv.is_some_and(|cur| new_mv < cur)
}

/// Upper bound on how long a queued voltage decrease waits for the
/// frequency ramp -- a full LOW<->HIGH-plus ramp is ~25s at 10MHz/s.
/// After this the decrease is applied anyway, so a missing/stale status
/// read can't pin the rail high indefinitely.
const VOLTAGE_DOWN_SETTLE_TIMEOUT: Duration = Duration::from_secs(45);

/// Read-back tolerance: the PLL table's code for a requested frequency
/// rounds up to the next entry (~1.5MHz spacing), e.g. 380 -> 381.
const PLL_READBACK_TOLERANCE_MHZ: u32 = 3;

/// True when the status carries at least one chip and every chip's
/// read-back PLL frequency (per domain) is at or below `commanded`,
/// within `PLL_READBACK_TOLERANCE_MHZ`.
fn pll_settled_at_or_below(st: &Nano3sStatus, commanded: &[u32; 4]) -> bool {
    let n = (st.chip_count as usize).min(NANO3S_STATUS_MAX_CHIPS);
    n > 0
        && st.chips[..n].iter().all(|c| {
            c.pll_freq
                .iter()
                .zip(commanded)
                .all(|(&got, &want)| got as u32 <= want + PLL_READBACK_TOLERANCE_MHZ)
        })
}

fn level_to_freq_voltage_limit(level: f64) -> ([u32; 4], u32, f64) {
    let level = level.max(0.0);
    let (lo, hi) = if level <= 0.5 {
        (AUTOTUNE_ANCHORS[0], AUTOTUNE_ANCHORS[1])
    } else {
        (AUTOTUNE_ANCHORS[1], AUTOTUNE_ANCHORS[2])
    };
    let (lo_level, lo_freq, lo_volt, _lo_limit) = lo;
    let (hi_level, hi_freq, hi_volt, _hi_limit) = hi;
    let span = hi_level - lo_level;
    // frac can exceed 1.0 when level > 1.0 -- deliberate extrapolation,
    // bounded by the per-field clamps below rather than by frac itself.
    let frac = if span > 0.0 { (level - lo_level) / span } else { 0.0 };

    // Interpolate/extrapolate the base domain only, then rebuild the
    // other three with the fixed +20MHz-per-domain spacing every
    // calibration anchor shares -- keeps every generated point
    // non-decreasing across domains, which `patch_board_tuning`'s own
    // validator requires, rather than risking independent per-domain
    // rounding drift. Clamped to 440 so domain3 (base+60) never exceeds
    // the 500MHz/domain absolute ceiling.
    let base = (lo_freq[0] as f64 + frac * (hi_freq[0] as f64 - lo_freq[0] as f64)).round() as i32;
    let base = base.clamp(TEMP_TARGET_MIN_MHZ as i32, 440);
    let freq = [base as u32, (base + 20) as u32, (base + 40) as u32, (base + 60) as u32];

    let volt_f = lo_volt as f64 + frac * (hi_volt as f64 - lo_volt as f64);
    let steps = (volt_f / POWER_TARGET_STEP_MV as f64).round() as i32;
    let mut volt_mv = steps * POWER_TARGET_STEP_MV;
    if volt_mv == POWER_TARGET_AVOID_MV {
        // Straight-line interpolation between MED (3496mV) and HIGH
        // (3704mV) passes through 3600mV -- the documented core-domain
        // migration-collapse voltage POWER_TARGET_AVOID_MV exists to
        // dodge. Step one grid unit further in the direction of travel.
        volt_mv += if frac >= 0.5 { POWER_TARGET_STEP_MV } else { -POWER_TARGET_STEP_MV };
    }
    volt_mv = volt_mv.clamp(POWER_TARGET_MIN_MV, POWER_TARGET_MAX_MV);

    let limit_c = AUTOTUNE_TEMP_CEILING_C;
    (freq, volt_mv as u32, limit_c)
}

/// Builds the 8 AsicBoost version-rolling candidates for a job's mid_id
/// slots. `set_vmask()`-equivalent: candidate list is
/// `[0, full_mask, individual_bit_15, individual_bit_16, ...,
/// individual_bit_28]` (bits 13-14 of the mask never get their own slot;
/// the loop starts at bit 15), each OR'd with the job's base version.
/// Callers bswap the result before sending it over the wire
/// (`get_vmask()`-equivalent).
fn nano3s_vmask_candidates(base: bitcoin::block::Version, mask: u32) -> [u32; 8] {
    let mut candidates = [0u32; 8];
    let mut idx = 0usize;
    candidates[idx] = 0;
    idx += 1;
    if idx < 8 {
        candidates[idx] = mask;
        idx += 1;
    }
    for bit in 15..=28u32 {
        if idx >= 8 {
            break;
        }
        if (mask >> bit) & 1 == 1 {
            candidates[idx] = 1u32 << bit;
            idx += 1;
        }
    }
    let base_u32 = base.to_consensus() as u32;
    candidates.map(|c| base_u32 | c)
}

/// Recovers the pool's raw 32-bit version-rolling mask (e.g. 0x1fffe000)
/// from `VersionTemplate::gp_bits_mask()`'s compact 16-bit form (bits
/// 13-28), for use with `nano3s_vmask_candidates()`, which needs the real
/// mask value, not a pre-extracted bit pattern.
fn gp_bits_mask_to_raw(gp_mask: GeneralPurposeBits) -> u32 {
    (u16::from_be_bytes(*gp_mask.as_bytes()) as u32) << 13
}

/// Reverses the byte order of each 4-byte word in `bytes` in place
/// position -- i.e. `[a,b,c,d, e,f,g,h, ...]` becomes
/// `[d,c,b,a, h,g,f,e, ...]`, word positions unchanged. `bytes.len()`
/// must be a multiple of 4.
fn word_bswap32(bytes: &[u8]) -> Vec<u8> {
    bytes.chunks_exact(4).flat_map(|w| w.iter().rev().copied()).collect()
}

/// Header layout offset for the merkle root field, matching the wire
/// contract `rtos_core.elf`'s `miner_gen_nonce2_work()` parses.
const HEADER_MERKLE_OFFSET: i32 = 36;

// ---------------------------------------------------------------------------
// Board registration
// ---------------------------------------------------------------------------

inventory::submit! {
    VirtualBoardDescriptor {
        device_type: "nano3s",
        name: "Avalon Nano3s",
        create_fn: || Box::pin(create_nano3s_board()),
    }
}

fn env_enabled() -> bool {
    std::env::var("MUJINA_NANO3S_ENABLE")
        .map(|v| v == "1")
        .unwrap_or(false)
}

async fn create_nano3s_board() -> Result<BackplaneConnector> {
    if !env_enabled() {
        anyhow::bail!("nano3s board not configured (MUJINA_NANO3S_ENABLE not set to 1)");
    }

    let info = BoardInfo {
        model: "Avalon Nano3s (A3197S x12)".into(),
        firmware_version: None,
        serial_number: Some("nano3s-0".into()),
    };

    let initial_state = BoardTelemetry {
        name: info.serial_number.clone().unwrap(),
        model: info.model.clone(),
        serial: info.serial_number.clone(),
        ..Default::default()
    };
    // telemetry_tx is moved into the worker thread (`run_worker`), which
    // sends an update on every fresh IPC_MSG_STATUS.
    let (telemetry_tx, telemetry_rx) = watch::channel(initial_state);

    let thread = Nano3sHashThread::new(telemetry_tx)?;

    Ok(BackplaneConnector {
        info,
        threads: vec![Box::new(thread)],
        telemetry_rx,
        shutdown: None,
    })
}

// ---------------------------------------------------------------------------
// Job bookkeeping (needed to verify/reconstruct a Share once a nonce comes
// back -- rtos_core.elf only echoes job_id/nonce2/nonce, not the full job).
// ---------------------------------------------------------------------------

struct JobContext {
    version_base: bitcoin::block::Version,
    prev_blockhash: bitcoin::BlockHash,
    bits: bitcoin::pow::CompactTarget,
    /// Raw coinbase parts, kept so a per-nonce2 coinbase can be rebuilt
    /// exactly as `rtos_core.elf`'s `miner_gen_nonce2_work()` builds it.
    coinbase1: Vec<u8>,
    coinbase2: Vec<u8>,
    extranonce1: Vec<u8>,
    /// Pool-negotiated extranonce2 width in bytes (e.g. 3, 4, 6, 8). The
    /// chip varies the low `min(en2_size, 4)` bytes; any bytes past 4
    /// come from `en2_high`.
    en2_size: u8,
    /// Fixed upper 32 bits of the pool's 8-byte extranonce2 space for
    /// this job. The chip only varies the lower 32 bits (its one 32-bit
    /// nonce2 register); this fixed upper half is spliced into the
    /// coinbase right after it so the full 8-byte field, coinbase length,
    /// and merkle root match what the pool expects.
    en2_high: u32,
    merkle_branches: Vec<bitcoin::TxMerkleNode>,
    ntime: u32,
    share_target: bitcoin::pow::Target,
    share_tx: mpsc::Sender<Share>,
    /// Pre-bswap `base_version | candidate[mid_id]` values, one per
    /// AsicBoost mid_id slot -- see `nano3s_vmask_candidates()`.
    /// `send_task_to_chain()` bswaps these before wire transmission;
    /// `verify_and_build_share()` uses them as stored here.
    vmask_candidates: [u32; 8],
}

/// Rebuilds the coinbase for a specific 4-byte nonce2 (little-endian) and
/// climbs the Merkle branches to produce the root, matching
/// `rtos_core.elf`'s `miner_gen_nonce2_work()`. Hashes the coinbase as an
/// opaque byte string (not via `bitcoin`'s `Transaction` deserializer):
/// the coinbase is 4 bytes shorter than the script-length prefix baked
/// into `coinbase1` declares, so it is not a well-formed, parseable
/// transaction, but `sha256d` doesn't care.
fn compute_merkle_root_for_nonce2(ctx: &JobContext, nonce2: u32) -> bitcoin::TxMerkleNode {
    let en2_size = ctx.en2_size as usize;
    let chip_bytes = en2_size.min(4);
    let high_bytes = en2_size.saturating_sub(4);
    let mut coinbase =
        Vec::with_capacity(ctx.coinbase1.len() + ctx.extranonce1.len() + en2_size + ctx.coinbase2.len());
    coinbase.extend_from_slice(&ctx.coinbase1);
    coinbase.extend_from_slice(&ctx.extranonce1);
    coinbase.extend_from_slice(&nonce2.to_le_bytes()[..chip_bytes]);
    coinbase.extend_from_slice(&ctx.en2_high.to_le_bytes()[..high_bytes]);
    coinbase.extend_from_slice(&ctx.coinbase2);

    let mut current = sha256d::Hash::hash(&coinbase).to_byte_array();
    for branch in &ctx.merkle_branches {
        let mut combined = [0u8; 64];
        combined[..32].copy_from_slice(&current);
        combined[32..].copy_from_slice(branch.as_byte_array());
        current = sha256d::Hash::hash(&combined).to_byte_array();
    }
    bitcoin::TxMerkleNode::from_byte_array(current)
}

/// Rebuilds a share's header hash from a reported nonce and mid_id, and
/// returns `(share, local_verify_passed)`. The `Share` is always built
/// and submitted regardless of `local_verify_passed`, which is returned
/// for diagnostic logging only.
///
/// `mid_id` (mirrors `Nano3sNonce.mid_id` / `struct toast_nonce.mid_id`)
/// selects which of the 8 AsicBoost vmask candidates the chip used for
/// this nonce; the header's version field is set from
/// `ctx.vmask_candidates[mid_id]`, falling back to `ctx.version_base` for
/// an out-of-range index. `ctx.ntime` is used directly, with no
/// carry-reconstruction (ntime-rolling is disabled on this chip).
///
/// The 80-byte header message is hashed with the following byte layout:
/// version and nonce in natural big-endian byte form (no transform);
/// prev_blockhash, ntime, and bits each with their 32-bit words
/// byte-reversed in place (word positions unchanged); merkle_root used
/// raw, exactly as `compute_merkle_root_for_nonce2()` returns it.
/// `bitcoin::block::Header::block_hash()` cannot express this byte
/// layout (it always uses standard consensus serialization), so `nonce`
/// is byte-swapped before being handed to `Header`, which then produces
/// the correct hash via its normal little-endian consensus encoding.
fn verify_and_build_share(ctx: &JobContext, nonce2: u32, nonce: u32, mid_id: u8) -> (Share, bool) {
    let merkle_root = compute_merkle_root_for_nonce2(ctx, nonce2);
    // Select this mid_id slot's vmask candidate as the version field.
    let version_word = ctx
        .vmask_candidates
        .get(mid_id as usize)
        .copied()
        .unwrap_or(ctx.version_base.to_consensus() as u32);
    let version = bitcoin::block::Version::from_consensus(version_word as i32);

    // Standard consensus serialization is the canonical hash once
    // prevhash/ntime/bits/version are each in their plain,
    // untransformed form. `nonce` is byte-swapped here so that
    // `Header`'s little-endian consensus encoding reproduces the
    // chip's natural big-endian nonce byte order.
    // `share.nonce` below stays unswapped -- `SubmitParams::to_stratum_json()`
    // formats it via `format!("{:08x}", nonce)`, which already emits the
    // nonce's natural byte order for the raw value.
    let std_header = bitcoin::block::Header {
        version,
        prev_blockhash: ctx.prev_blockhash,
        merkle_root,
        time: ctx.ntime,
        bits: ctx.bits,
        nonce: nonce.swap_bytes(),
    };
    let hash = std_header.block_hash();
    let diff = Difficulty::from_hash(&hash);
    // See NANO3S_MAX_SANE_DIFFICULTY's doc comment. Only the value fed
    // into the hashrate estimator below is capped -- `hash`/`nonce` used
    // for pool submission and local verification are untouched.
    let capped_diff = if diff.as_u64() > NANO3S_MAX_SANE_DIFFICULTY {
        Difficulty::from_f64(NANO3S_MAX_SANE_DIFFICULTY as f64)
    } else {
        diff
    };

    {
        let mut best = BEST_SHARE_DIFF.lock().unwrap_or_else(|e| e.into_inner());
        let d = capped_diff.as_f64();
        if d > *best {
            *best = d;
        }
    }

    // Local pre-verification against ctx.share_target does not gate
    // submission from this function; scheduler.rs's own gate re-checks
    // `hash` independently before submitting.
    let local_verify_passed = ctx.share_target.is_met_by(hash);
    let share = Share {
        nonce,
        hash,
        version,
        ntime: ctx.ntime,
        // Exactly the pool-negotiated width (`ctx.en2_size`): the chip's
        // low bytes, plus `en2_high` above 4 bytes. Ported from
        // IxTechCrypto/mujina (dynamic extranonce2).
        extranonce2: {
            let val = if ctx.en2_size <= 4 {
                let mask = if ctx.en2_size == 4 { 0xFFFF_FFFFu64 } else { (1u64 << (ctx.en2_size * 8)) - 1 };
                (nonce2 as u64) & mask
            } else {
                ((ctx.en2_high as u64) << 32) | (nonce2 as u64)
            };
            Extranonce2::new(val, ctx.en2_size).ok()
        },
        // Uses this nonce's own achieved difficulty (`diff`, computed
        // above) rather than `ctx.share_target`, since every reported
        // nonce is recorded (not just accepted shares) -- an unbiased
        // "shares method" estimator once averaged over many nonces.
        expected_work: capped_diff.to_target().to_work(),
    };
    (share, local_verify_passed)
}

// ---------------------------------------------------------------------------
// HashThread implementation
// ---------------------------------------------------------------------------

enum WorkerCommand {
    UpdateTask {
        task: HashTask,
        replace: bool,
        response_tx: tokio::sync::oneshot::Sender<Result<Option<HashTask>>>,
    },
    GoIdle {
        response_tx: tokio::sync::oneshot::Sender<Result<Option<HashTask>>>,
    },
    Shutdown,
}

pub struct Nano3sHashThread {
    command_tx: std::sync::mpsc::Sender<WorkerCommand>,
    event_rx: Option<mpsc::Receiver<HashThreadEvent>>,
    status: Arc<Mutex<HashThreadStatus>>,
    capabilities: HashThreadCapabilities,
    _thread_handle: Option<std::thread::JoinHandle<()>>,
}

impl Nano3sHashThread {
    fn new(telemetry_tx: watch::Sender<BoardTelemetry>) -> Result<Self> {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (evt_tx, evt_rx) = mpsc::channel(100);
        let status = Arc::new(Mutex::new(HashThreadStatus::default()));
        let status_clone = Arc::clone(&status);

        let handle = std::thread::Builder::new()
            .name("nano3s-worker".into())
            .spawn(move || run_worker(cmd_rx, evt_tx, status_clone, telemetry_tx))
            .map_err(|e| anyhow!("failed to spawn nano3s worker thread: {e}"))?;

        Ok(Self {
            command_tx: cmd_tx,
            event_rx: Some(evt_rx),
            status,
            capabilities: HashThreadCapabilities::default(),
            _thread_handle: Some(handle),
        })
    }
}

impl Drop for Nano3sHashThread {
    fn drop(&mut self) {
        let _ = self.command_tx.send(WorkerCommand::Shutdown);
    }
}

#[async_trait]
impl HashThread for Nano3sHashThread {
    fn name(&self) -> &str {
        "Avalon Nano3s (A3197S x12)"
    }

    fn capabilities(&self) -> &HashThreadCapabilities {
        &self.capabilities
    }

    async fn configure(&mut self) -> Result<()> {
        // nano3s_ipc_open() is a blocking call (documented to take up to
        // ~180s, sometimes longer -- see nano3s_ipc_shim.h) already
        // performed by the worker thread's startup before it processes
        // any commands; nothing to do here beyond declaring an initial
        // expected hashrate. Real hashrate arrives via status polling
        // once rtos_core.elf starts reporting IPC_MSG_STATUS.
        Ok(())
    }

    async fn update_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>> {
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.command_tx
            .send(WorkerCommand::UpdateTask {
                task: new_task,
                replace: false,
                response_tx,
            })
            .map_err(|_| anyhow!("nano3s worker command channel closed"))?;
        response_rx
            .await
            .map_err(|_| anyhow!("no response from nano3s worker"))?
    }

    async fn replace_task(&mut self, new_task: HashTask) -> Result<Option<HashTask>> {
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.command_tx
            .send(WorkerCommand::UpdateTask {
                task: new_task,
                replace: true,
                response_tx,
            })
            .map_err(|_| anyhow!("nano3s worker command channel closed"))?;
        response_rx
            .await
            .map_err(|_| anyhow!("no response from nano3s worker"))?
    }

    async fn go_idle(&mut self) -> Result<Option<HashTask>> {
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.command_tx
            .send(WorkerCommand::GoIdle { response_tx })
            .map_err(|_| anyhow!("nano3s worker command channel closed"))?;
        response_rx
            .await
            .map_err(|_| anyhow!("no response from nano3s worker"))?
    }

    fn take_event_receiver(&mut self) -> Option<mpsc::Receiver<HashThreadEvent>> {
        self.event_rx.take()
    }

    fn status(&self) -> HashThreadStatus {
        self.status.lock().unwrap().clone()
    }
}

/// Builds the 128-byte header buffer `rtos_core.elf` expects -- see the
/// module doc comment's byte-order notes.
///
/// `version` is written little-endian. `prev_blockhash` is written via
/// `word_bswap32()` (each 4-byte word reversed in place) to recover the
/// raw wire byte order the chip's register-loading expects. `ntime` and
/// `bits` are written big-endian.
fn build_header_bytes(version: bitcoin::block::Version, prev_blockhash: bitcoin::BlockHash, ntime: u32, bits: bitcoin::pow::CompactTarget) -> [u8; 128] {
    let mut header = [0u8; 128];
    header[0..4].copy_from_slice(&(version.to_consensus() as u32).to_le_bytes());
    header[4..36].copy_from_slice(&word_bswap32(&prev_blockhash.to_byte_array()));
    // header[36:68] (merkle root) intentionally left zero -- rtos_core.elf
    // fills this in on every work refresh from coinbase+merkles+nonce2.
    header[68..72].copy_from_slice(&ntime.to_be_bytes());
    // `bits` also feeds the chip's difficulty comparator via the separate
    // `target` IPC parameter (target_bytes_for(ctx.share_target)), not
    // via this header buffer.
    header[72..76].copy_from_slice(&bits.to_consensus().to_be_bytes());
    header
}

/// Computes share difficulty from the target via
/// `Difficulty::from_target()` (`Target::difficulty_float()`).
fn difficulty_of(share_target: bitcoin::pow::Target) -> f64 {
    share_target.difficulty_float()
}

/// Extracts target bytes [20:28) of the 256-bit little-endian target,
/// which is stored as four sequential 64-bit LE "digits" at byte offsets
/// 24/16/8/0 (most-significant digit at offset 24). Bytes [20:28) span
/// the low half of that top digit plus the high half of the next one
/// down, where the target's magnitude lives for realistic difficulties.
fn target_bytes_for(share_target: bitcoin::pow::Target) -> [u8; 32] {
    let full = share_target.to_le_bytes();
    let mut target = [0u8; 32];
    target[0..8].copy_from_slice(&full[20..28]);
    target
}

fn send_task_to_chain(job_id: u32, task: &HashTask, work_restart: bool) -> Result<Option<JobContext>> {
    let template = task.template.as_ref();
    let mrt: &MerkleRootTemplate = match &template.merkle_root {
        MerkleRootKind::Computed(mrt) => mrt,
        MerkleRootKind::Fixed(_) => {
            anyhow::bail!(
                "nano3s: header-only (Stratum v2 simple mode) jobs are not supported -- \
                 this hardware needs raw coinbase+branches for per-chip nonce2 rolling"
            );
        }
    };

    let en2 = task
        .en2
        .ok_or_else(|| anyhow!("nano3s: task has no extranonce2 assigned"))?;
    // Chip has a single 32-bit nonce2 register, so only the low 32 bits
    // of the scheduler's (up to 8-byte) en2 allocation are what the chip
    // actually varies.
    let nonce2_start = (en2.value() & 0xFFFF_FFFF) as u32;
    // Upper 32 bits of the 8-byte en2 allocation, fixed for this job
    // since only the chip's one register varies. Spliced into the
    // coinbase right after the chip's 4-byte region, so the coinbase
    // length (and merkle root) match what the pool's reconstruction
    // expects, and `verify_and_build_share()` reports the full 8-byte
    // value at submission time. rtos_core.elf only ever varies bytes
    // [nonce2_offset, nonce2_offset+4) and copies the rest of the
    // coinbase (including this fixed segment) verbatim.
    // Pool-negotiated width (Ocean/Parasite/Braiins/PowerPool differ):
    // the chip writes the low `min(en2_size, 4)` bytes; anything past 4
    // is this fixed `en2_high` segment.
    let en2_size = en2.size();
    let chip_nonce2_size = en2_size.min(4) as i32;
    let high_en2_bytes = en2_size.saturating_sub(4) as usize;
    let en2_high = if high_en2_bytes > 0 { (en2.value() >> 32) as u32 } else { 0 };

    let coinbase1 = mrt.coinbase1.clone();
    let extranonce1 = mrt.extranonce1.clone();
    let coinbase2 = mrt.coinbase2.clone();
    let nonce2_offset = (coinbase1.len() + extranonce1.len()) as i32;

    // Nonce2 embedded little-endian, matching miner_gen_nonce2_work()'s
    // convention. rtos_core.elf's miner_gen_nonce2_work() overwrites these
    // bytes on every task_send_work() call using its own internal nonce2
    // counter, so this initial value only matters for the first send.
    let mut coinbase = Vec::with_capacity(coinbase1.len() + extranonce1.len() + en2_size as usize + coinbase2.len());
    coinbase.extend_from_slice(&coinbase1);
    coinbase.extend_from_slice(&extranonce1);
    coinbase.extend_from_slice(&nonce2_start.to_le_bytes()[..chip_nonce2_size as usize]);
    coinbase.extend_from_slice(&en2_high.to_le_bytes()[..high_en2_bytes]);
    coinbase.extend_from_slice(&coinbase2);

    let nmerkles = mrt.merkle_branches.len();
    if nmerkles > 30 {
        anyhow::bail!("nano3s: job has {nmerkles} merkle branches, hardware wire format supports at most 30");
    }
    let mut merkles_flat = vec![0u8; nmerkles * 32];
    for (i, branch) in mrt.merkle_branches.iter().enumerate() {
        merkles_flat[i * 32..(i + 1) * 32].copy_from_slice(branch.as_byte_array());
    }

    let header = build_header_bytes(template.version.base(), template.prev_blockhash, task.ntime, template.bits);
    // `template.share_target` is the current pool session target (Layer
    // 3), not the scheduler's flood-control target (Layer 2). No floor is
    // applied.
    let target = target_bytes_for(template.share_target);
    // `vmask_candidates` (pre-bswap, per-slot consensus version) is
    // stored in JobContext for verify_and_build_share() to use unchanged;
    // `dynamic_vmask` (sent over the wire) is the bswapped form.
    let raw_mask = gp_bits_mask_to_raw(template.version.gp_bits_mask());
    let vmask_candidates = nano3s_vmask_candidates(template.version.base(), raw_mask);
    let dynamic_vmask: [u32; 8] = vmask_candidates.map(|v| v.swap_bytes());

    let rc = unsafe {
        nano3s_ipc_send_job(
            job_id,
            nonce2_start,
            nonce2_offset,
            chip_nonce2_size,
            coinbase.as_ptr(),
            coinbase.len() as u32,
            HEADER_MERKLE_OFFSET,
            merkles_flat.as_ptr(),
            nmerkles as i32,
            header.as_ptr(),
            target.as_ptr(),
            if work_restart { 1 } else { 0 },
            dynamic_vmask.as_ptr(),
        )
    };
    if rc != 0 {
        anyhow::bail!("nano3s_ipc_send_job failed (job_id=0x{job_id:08x})");
    }

    Ok(Some(JobContext {
        version_base: template.version.base(),
        prev_blockhash: template.prev_blockhash,
        bits: template.bits,
        coinbase1,
        coinbase2,
        extranonce1,
        en2_size,
        en2_high,
        merkle_branches: mrt.merkle_branches.clone(),
        ntime: task.ntime,
        share_target: task.share_target,
        share_tx: task.share_tx.clone(),
        vmask_candidates,
    }))
}

/// INA226 power monitor. Bus voltage: 1.25 mV/LSB (reg 0x02). Shunt
/// voltage: 2.5 uV/LSB, signed (reg 0x01). `i2cget`'s word mode returns
/// SMBus LSB-first byte order, swapped back before applying the scale.
/// Power = bus_v * (shunt_v / assumed_shunt_ohms), assuming a 10mOhm
/// shunt. Returns 0.0 on any read failure ("unavailable", not "0W
/// measured").
const POWER_I2C_BUS: u32 = 2;
const POWER_I2C_ADDR: u32 = 0x40;

fn i2c_read_word(bus: u32, addr: u32, reg: u32) -> Option<u32> {
    let output = std::process::Command::new("i2cget")
        .args(["-y", &bus.to_string(), &format!("0x{addr:02x}"), &format!("0x{reg:02x}"), "w"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.trim();
    let val = if let Some(hex) = text.strip_prefix("0x") {
        u32::from_str_radix(hex, 16).ok()?
    } else {
        text.parse().ok()?
    };
    if val > 0xFFFF { None } else { Some(val) }
}

/// Reads the INA226 and returns `(bus_v, current_a, power_w)`. This is
/// the USB-C PD input rail, not the ASIC core rail.
fn read_power_estimate() -> (f64, f64, f64) {
    let (Some(raw_bus), Some(raw_shunt)) = (
        i2c_read_word(POWER_I2C_BUS, POWER_I2C_ADDR, 0x02),
        i2c_read_word(POWER_I2C_BUS, POWER_I2C_ADDR, 0x01),
    ) else {
        return (0.0, 0.0, 0.0);
    };

    let bv_swapped = ((raw_bus & 0xff) << 8) | ((raw_bus >> 8) & 0xff);
    let sv_swapped = ((raw_shunt & 0xff) << 8) | ((raw_shunt >> 8) & 0xff);
    let shunt_signed = sv_swapped as u16 as i16;

    let bus_v = bv_swapped as f64 * 1.25 / 1000.0;
    let shunt_v = shunt_signed as f64 * 0.0025 / 1000.0;
    let current_a = shunt_v / 0.010; // assumed 10mOhm shunt, unconfirmed

    (bus_v, current_a, bus_v * current_a)
}

fn i2c_read_byte(bus: u32, addr: u32, reg: u32) -> Option<u8> {
    let output = std::process::Command::new("i2cget")
        .args(["-y", &bus.to_string(), &format!("0x{addr:02x}"), &format!("0x{reg:02x}")])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.trim();
    if let Some(hex) = text.strip_prefix("0x") {
        u8::from_str_radix(hex, 16).ok()
    } else {
        text.parse().ok()
    }
}

/// Margin subtracted from the classified/overridden PD ceiling before
/// it's allowed to constrain POWER_TARGET_SAFETY_W (see
/// pd_ceiling_w_for_voltage and read_psu_status). Originally 10W;
/// narrowed to 3W on 2026-09-16 at explicit user request so a 137W
/// safety ceiling stays reachable against this device's 140W EPR
/// contract -- defensible here specifically because the 28V/36V/48V EPR
/// tiers are a spec-guaranteed exact 5A pairing (not an estimate, see
/// pd_ceiling_w_for_voltage's doc comment), unlike the SPR tiers below
/// it in that same function, where the assumed current is a real guess
/// and this margin is the only thing guarding against it being wrong.
const PD_CEILING_MARGIN_W: f64 = 3.0;

const PD_I2C_ADDR: u32 = 0x42;

/// HUSB238A `PD_STATUS1` (reg `0x01`) bit 6 = ATTACH -- whether a PD
/// contract is currently established. This is the only bit read from
/// this chip; `PD_STATUS0`'s voltage/current code nibbles are NOT
/// decoded here -- live-verified 2026-09-16 that they read wrong for
/// this board: `PD_STATUS0=0x40` decodes on the standard (base
/// HUSB238) code table to 15V/0.5A, while the INA226 on the same bus
/// simultaneously measures 27.64V/3.05A. This chip variant negotiates
/// USB PD 3.1 EPR (28/36/48V), which uses code values the base table
/// doesn't cover, so its raw codes are not trustworthy here -- bus
/// voltage from the INA226 is used as the sole ground truth instead
/// (see [`pd_ceiling_w_for_voltage`]).
fn read_pd_attached() -> Option<bool> {
    i2c_read_byte(POWER_I2C_BUS, PD_I2C_ADDR, 0x01).map(|v| v & 0x40 != 0)
}

/// Conservative USB-C PD power-contract ceiling, classified from
/// measured INA226 bus voltage alone -- never from HUSB238A's own
/// status codes (see [`read_pd_attached`]'s doc comment for why).
/// Current is *assumed* at each voltage tier's typical/spec maximum,
/// never measured, so this only ever misclassifies in the conservative
/// direction (a charger that can't sustain the assumed current at a
/// given voltage would show it as a power/voltage sag long before this
/// classification would matter) -- it never raises the ceiling above
/// what [`POWER_TARGET_SAFETY_W`] already validates, only ever adds a
/// tighter cap when a weaker supply than the board's own 28V EPR
/// design point is detected.
///
/// The 28V/36V/48V EPR tier is a hard USB PD 3.1 spec rule (Fixed EPR
/// PDOs are always exactly 5A, unlike SPR tiers which vary by
/// charger), so 140W at >=26V is not a guess. The SPR tiers below it
/// are deliberately conservative real-world ceilings. This is now only
/// the fallback/upper bound: [`detect_pd_ceiling_w`] reads the charger's
/// actual advertised current from the PD chip when it can.
fn pd_ceiling_w_for_voltage(bus_v: f64) -> f64 {
    if bus_v >= 26.0 {
        140.0 // 28V EPR Fixed @ 5A (spec-mandated pairing)
    } else if bus_v >= 18.0 {
        100.0 // 20V SPR Fixed @ 5A (common PD3.0 100W ceiling)
    } else if bus_v >= 13.0 {
        45.0 // 15V @ 3A
    } else if bus_v >= 7.0 {
        27.0 // 9V @ 3A
    } else if bus_v > 0.0 {
        15.0 // 5V @ 3A
    } else {
        f64::INFINITY // no reading -- unavailable, not "0V measured"; don't force the ceiling down on an I2C glitch
    }
}

/// HUSB238A source-capability registers, one per fixed PDO the charger
/// can offer: `(register, nominal volts)`. Each reads bit 7 = offered,
/// bits 0-6 = max current in 100mA units. Register map and decoding from
/// Canaan's reference driver (canaan_sdk_for_linux
/// `hal/platform/linux/psu_dcdc_pd.c`, `PDO[]`/`pd_source()`);
/// live-verified 2026-12-01 on a 100W 20V charger: 0x6A/0x6B/0x6D = 0x9e
/// (5/9/15V @ 3.0A), 0x6E = 0xb2 (20V @ 5.0A), 0x6C/0x6F = 0x00.
const PD_SRC_CAP_REGS: [(u32, f64); 6] =
    [(0x6A, 5.0), (0x6B, 9.0), (0x6C, 12.0), (0x6D, 15.0), (0x6E, 20.0), (0x6F, 28.0)];

/// How long a PD source-capability read stays cached. The charger's
/// advertised capabilities only change on re-plug, and the worker loop
/// would otherwise spawn an extra `i2cget` every status tick.
const PD_SRC_CAP_CACHE: Duration = Duration::from_secs(30);

static PD_SRC_CAP: std::sync::Mutex<Option<(std::time::Instant, f64, Option<f64>)>> =
    std::sync::Mutex::new(None);

/// The charger's advertised wattage for the PDO it is currently
/// supplying, read from the PD chip rather than guessed: picks the PDO
/// whose nominal voltage is closest to the measured `bus_v`, and returns
/// `volts * max_current` if that PDO is marked offered with a non-zero
/// current. `None` if the read fails or the chip's answer doesn't match
/// what's measured (caller falls back to [`pd_ceiling_w_for_voltage`]).
fn read_pd_source_capability_w(bus_v: f64) -> Option<f64> {
    if bus_v <= 0.0 {
        return None;
    }
    let &(reg, volts) = PD_SRC_CAP_REGS
        .iter()
        .min_by(|a, b| (a.1 - bus_v).abs().total_cmp(&(b.1 - bus_v).abs()))?;
    // Measured voltage has to plausibly be this PDO (within 3V -- PD
    // allows +-5%, plus cable drop under load).
    if (volts - bus_v).abs() > 3.0 {
        return None;
    }
    pd_src_cap_watts(i2c_read_byte(POWER_I2C_BUS, PD_I2C_ADDR, reg)?, volts)
}

/// Decodes one source-capability register: bit 7 = offered, bits 0-6 =
/// max current in 100mA units. `None` if not offered or zero current.
fn pd_src_cap_watts(cap: u8, volts: f64) -> Option<f64> {
    let max_ma = (cap & 0x7F) as f64 * 100.0;
    (cap & 0x80 != 0 && max_ma > 0.0).then(|| volts * max_ma / 1000.0)
}

/// Charger power ceiling: the PD chip's advertised capability when it can
/// be read (exact, catches e.g. a 65W 20V charger), else the voltage-tier
/// estimate. Never above the voltage-tier value, so reading the chip can
/// only tighten the ceiling. Cached per [`PD_SRC_CAP_CACHE`] and per
/// voltage tier, so a re-negotiation to a different voltage re-reads it.
fn detect_pd_ceiling_w(bus_v: f64) -> f64 {
    let estimate = pd_ceiling_w_for_voltage(bus_v);
    if !estimate.is_finite() {
        return estimate;
    }
    let mut cache = PD_SRC_CAP.lock().unwrap_or_else(|e| e.into_inner());
    let fresh = matches!(*cache, Some((at, tier, _))
        if at.elapsed() < PD_SRC_CAP_CACHE && tier == estimate);
    if !fresh {
        *cache = Some((std::time::Instant::now(), estimate, read_pd_source_capability_w(bus_v)));
    }
    match cache.and_then(|(_, _, w)| w) {
        Some(advertised) => advertised.min(estimate),
        None => estimate,
    }
}

/// User-overridable PSU capability cap, for when auto-detection (see
/// [`pd_ceiling_w_for_voltage`]) is unavailable or wrong for a
/// particular charger. `None` (the default/cleared state) means "trust
/// auto-detection." Persisted so it survives reboots, same pattern as
/// [`TUNING_CONF_PATH`].
const PSU_CONF_PATH: &str = "/data/userconfig/psu.conf";

fn load_psu_override_w() -> Option<f64> {
    let contents = std::fs::read_to_string(PSU_CONF_PATH).ok()?;
    contents
        .lines()
        .find_map(|line| line.strip_prefix("override_max_w="))
        .and_then(|v| v.trim().parse::<f64>().ok())
}

fn write_psu_override_w(override_max_w: Option<f64>) {
    let out = match override_max_w {
        Some(w) => format!("override_max_w={w}\n"),
        None => String::new(),
    };
    if let Err(e) = std::fs::write(PSU_CONF_PATH, out) {
        eprintln!("[nano3s] failed to write {PSU_CONF_PATH}: {e}");
    }
}

/// Snapshot for `GET /api/v0/boards/{name}/psu` -- a fresh on-demand
/// read (both I2C reads, plus the persisted override file), not the
/// worker loop's cached tick, since this endpoint is polled
/// infrequently by the dashboard and a fresh read costs one `i2cget`
/// round-trip either way.
pub(crate) fn read_psu_status() -> (Option<f64>, Option<bool>, Option<f64>, Option<f64>, f64) {
    let (bus_v, _current_a, _power_w) = read_power_estimate();
    let bus_v = if bus_v > 0.0 { Some(bus_v) } else { None };
    let attached = read_pd_attached();
    let detected_ceiling_w = bus_v.map(detect_pd_ceiling_w).filter(|w| w.is_finite());
    let override_max_w = load_psu_override_w();
    let base_ceiling = override_max_w
        .or(detected_ceiling_w)
        .unwrap_or(f64::INFINITY);
    let effective_ceiling_w = POWER_TARGET_SAFETY_W.min(base_ceiling - PD_CEILING_MARGIN_W);
    (bus_v, attached, detected_ceiling_w, override_max_w, effective_ceiling_w)
}

/// Snapshot for `GET /api/v0/boards/{name}/autotune-hashrate` -- reads
/// fresh from `TUNING_CONF_PATH` rather than the worker loop's own
/// state, same reasoning as `read_psu_status`.
pub(crate) fn read_autotune_hashrate_status() -> (bool, Option<f64>, f64, u32, u32) {
    let cfg = load_tuning();
    let enabled = cfg.autotune_hashrate_target_ths.is_some();
    let level = cfg.autotune_level.unwrap_or(0.5);
    let (freq, volt, _) = level_to_freq_voltage_limit(level);
    (enabled, cfg.autotune_hashrate_target_ths, level, freq[0], volt)
}

/// Control file the harness (mujina_test_harness.c) polls independently
/// of IPC to drive power_en (GPIO34) and the fan.
const HARNESS_CONTROL_FILE: &str = "/tmp/harness_control";

fn write_harness_control(cmd: &str) {
    if let Err(e) = std::fs::write(HARNESS_CONTROL_FILE, cmd) {
        eprintln!("[nano3s] failed to write {HARNESS_CONTROL_FILE}: {e}");
    }
}

/// Status file the harness's `fan_tach_loop()` writes once per second:
/// `rpm=<int>\nduty=<int>\n`. `rpm=-1` means the tach device couldn't be
/// opened/armed at harness startup.
const FAN_STATUS_FILE: &str = "/tmp/fan_status";

/// Reads [`FAN_STATUS_FILE`], or `None` if the harness hasn't written one
/// yet (not started, or too old a build without tach support).
fn read_fan_status() -> Option<Fan> {
    let contents = std::fs::read_to_string(FAN_STATUS_FILE).ok()?;
    let mut rpm = None;
    let mut percent = None;
    for line in contents.lines() {
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        match key {
            "rpm" => rpm = val.parse::<i32>().ok().filter(|v| *v >= 0).map(|v| v as u32),
            "duty" => percent = val.parse::<u8>().ok(),
            _ => {}
        }
    }
    Some(Fan {
        name: "fan0".into(),
        rpm,
        percent,
        target_percent: None,
    })
}

/// Board outlet-air NTC thermistor (Shiheng B57891S0103), wired through
/// the SoC's own ADC -- entirely on the Linux side, no harness/IPC
/// round-trip needed (confirmed via a live `i2cdetect` scan of both i2c
/// buses, 2026-09-14: only the known INA226/HUSB238A/DC-DC/EEPROM chips
/// are present, nothing else -- this ADC-based thermistor is the only
/// discrete external temperature sensor on this board). There is no
/// inlet-side sensor on this hardware -- Nano3s is a single-board design;
/// the vendor's inlet-temp code (`get_inlet_temp()` in the recovered
/// `mm_miner` source) only exists for larger multi-board Avalon models
/// this codebase doesn't target.
///
/// Reads the raw ADC register directly and does the NTC resistance/
/// temperature conversion here, rather than going through the kernel's
/// `ntc-thermistor` hwmon driver (as this function used to, via
/// `temp1_input` on the hwmon device named "mf52a104f3950"): that
/// driver's built-in lookup table for this part is too coarse and rounds
/// a wide span of real readings to a flat, unmoving 50.0C -- confirmed
/// live 2026-09-19 against the raw ADC register, which moves smoothly
/// across the same real thermal swings. See the C-side harness's
/// identical fix (rtos_core/tools/mujina_test_harness.c,
/// read_outlet_temp_c()) for the full writeup, including the live
/// fan-duty-step test that pinned down circuit polarity (not derivable
/// from the devicetree alone) and the part constants below. Circuit: 10k
/// pullup to a 1.8V rail, NTC to ground (thermistor0's real devicetree
/// properties); R25=10k from the part's "103" code, B=3950 from this
/// project's earlier datasheet lookup.
const OUTLET_ADC_RAW_PATH: &str =
    "/sys/devices/platform/soc/9140d000.adc/iio:device0/in_voltage1_raw";
const OUTLET_ADC_SCALE_PATH: &str =
    "/sys/devices/platform/soc/9140d000.adc/iio:device0/in_voltage_scale";
const OUTLET_NTC_PULLUP_OHM: f64 = 10000.0;
const OUTLET_NTC_PULLUP_MV: f64 = 1800.0;
const OUTLET_NTC_R25_OHM: f64 = 10000.0;
const OUTLET_NTC_B: f64 = 3950.0;
const OUTLET_NTC_T25_K: f64 = 298.15;
/// Light exponential smoothing, same reasoning as the C-side fix's own
/// OUTLET_TEMP_EMA_ALPHA: the raw ADC is noisy sample to sample in a way
/// the old hwmon path's internal driver filtering had been hiding.
/// Smaller than the C side's 0.2 to match this function's much faster
/// ~200ms poll cadence (status_poll_loop) rather than the harness's ~1s
/// -- both land on roughly a 4-5s time constant.
const OUTLET_TEMP_EMA_ALPHA: f64 = 0.05;
static OUTLET_TEMP_EMA: std::sync::Mutex<Option<f64>> = std::sync::Mutex::new(None);

fn read_outlet_temp_c() -> Option<f64> {
    let scale_mv: f64 = std::fs::read_to_string(OUTLET_ADC_SCALE_PATH)
        .ok()?
        .trim()
        .parse()
        .ok()?;
    if scale_mv <= 0.0 {
        return None;
    }
    let raw: f64 = std::fs::read_to_string(OUTLET_ADC_RAW_PATH)
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let vadc_mv = raw * scale_mv;
    if vadc_mv <= 0.0 || vadc_mv >= OUTLET_NTC_PULLUP_MV {
        return None;
    }

    let r_ntc = OUTLET_NTC_PULLUP_OHM * vadc_mv / (OUTLET_NTC_PULLUP_MV - vadc_mv);
    let inv_t =
        (1.0 / OUTLET_NTC_T25_K) + (1.0 / OUTLET_NTC_B) * (r_ntc / OUTLET_NTC_R25_OHM).ln();
    let temp_c = (1.0 / inv_t) - 273.15;

    let mut ema = OUTLET_TEMP_EMA.lock().unwrap_or_else(|e| e.into_inner());
    let smoothed = match *ema {
        Some(prev) => prev + OUTLET_TEMP_EMA_ALPHA * (temp_c - prev),
        None => temp_c,
    };
    *ema = Some(smoothed);
    Some(smoothed)
}

/// Control file this worker's own loop polls for pause/resume/tune
/// commands, bypassing the generic scheduler pause API
/// (`PATCH /api/v0/miner {"paused":true}`).
const MUJINA_CONTROL_FILE: &str = "/tmp/mujina_control";

/// Persisted Live Tuning state, surviving reboots the same way pool
/// config and the fan curve already do -- unlike those two, tuning
/// (PLL frequency, voltage, power-target, temp-target) previously lived
/// only in `run_worker()`'s own local variables, so it silently reset to
/// hardcoded defaults on every reboot despite the dashboard implying it
/// was a saved setting (a real reported bug, not a hypothetical).
const TUNING_CONF_PATH: &str = "/data/userconfig/tuning.conf";

#[derive(Debug, Clone, Default)]
struct PersistedTuning {
    pll_freq_mhz: Option<[u32; 4]>,
    voltage_mv: Option<u32>,
    power_target_w: Option<f64>,
    temp_target_c: Option<f64>,
    /// Hashrate-mode autotune target, TH/s. `Some` means the autotuner
    /// owns frequency+voltage (power-target/temp-target go idle while
    /// this is set) -- see AUTOTUNE_LEVEL_STEP's doc comment.
    autotune_hashrate_target_ths: Option<f64>,
    /// The autotuner's own search state (0.0=LOW..1.0=HIGH), so a reboot
    /// resumes searching from where it left off instead of restarting
    /// from the middle.
    autotune_level: Option<f64>,
}

/// Reads [`TUNING_CONF_PATH`], or all-`None` if missing/unparseable --
/// callers fall back to the existing hardcoded/env-var defaults either
/// way, same as `pool_config`'s own `load()`.
fn load_tuning() -> PersistedTuning {
    let mut cfg = PersistedTuning::default();
    let Ok(contents) = std::fs::read_to_string(TUNING_CONF_PATH) else {
        return cfg;
    };
    let mut freq = [None; 4];
    for line in contents.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key.trim() {
            "freq0" => freq[0] = value.parse::<u32>().ok(),
            "freq1" => freq[1] = value.parse::<u32>().ok(),
            "freq2" => freq[2] = value.parse::<u32>().ok(),
            "freq3" => freq[3] = value.parse::<u32>().ok(),
            "voltage_mv" => cfg.voltage_mv = value.parse::<u32>().ok(),
            "power_target_w" => cfg.power_target_w = value.parse::<f64>().ok(),
            "temp_target_c" => cfg.temp_target_c = value.parse::<f64>().ok(),
            "autotune_hashrate_target_ths" => {
                cfg.autotune_hashrate_target_ths = value.parse::<f64>().ok()
            }
            "autotune_level" => cfg.autotune_level = value.parse::<f64>().ok(),
            _ => {}
        }
    }
    if let [Some(f0), Some(f1), Some(f2), Some(f3)] = freq {
        cfg.pll_freq_mhz = Some([f0, f1, f2, f3]);
    }
    cfg
}

fn write_tuning_conf(cfg: &PersistedTuning) {
    let mut out = String::new();
    if let Some(f) = cfg.pll_freq_mhz {
        out.push_str(&format!("freq0={}\nfreq1={}\nfreq2={}\nfreq3={}\n", f[0], f[1], f[2], f[3]));
    }
    if let Some(v) = cfg.voltage_mv {
        out.push_str(&format!("voltage_mv={v}\n"));
    }
    if let Some(w) = cfg.power_target_w {
        out.push_str(&format!("power_target_w={w}\n"));
    }
    if let Some(t) = cfg.temp_target_c {
        out.push_str(&format!("temp_target_c={t}\n"));
    }
    if let Some(t) = cfg.autotune_hashrate_target_ths {
        out.push_str(&format!("autotune_hashrate_target_ths={t}\n"));
    }
    if let Some(l) = cfg.autotune_level {
        out.push_str(&format!("autotune_level={l}\n"));
    }
    if let Err(e) = std::fs::write(TUNING_CONF_PATH, out) {
        eprintln!("[nano3s] failed to write {TUNING_CONF_PATH}: {e}");
    }
}

/// Merges the given `Some` fields into the persisted tuning state and
/// writes it back. Mirrors the live `tune:` directive's own "`None` means
/// leave this field alone" semantics -- freq/voltage/power-target/
/// temp-target are only ever *set* here, never cleared (there's no
/// "unset frequency" concept); explicit disable for power-target/
/// temp-target goes through [`persist_tuning_clear_power_target`]/
/// [`persist_tuning_clear_temp_target`] instead, matching those two
/// fields' own dedicated-endpoint "`None` means explicitly off" meaning.
fn persist_tuning_set(
    pll_freq_mhz: Option<[u32; 4]>,
    voltage_mv: Option<u32>,
    power_target_w: Option<f64>,
    temp_target_c: Option<f64>,
) {
    let mut cfg = load_tuning();
    if pll_freq_mhz.is_some() {
        cfg.pll_freq_mhz = pll_freq_mhz;
    }
    if voltage_mv.is_some() {
        cfg.voltage_mv = voltage_mv;
    }
    if power_target_w.is_some() {
        cfg.power_target_w = power_target_w;
    }
    if temp_target_c.is_some() {
        cfg.temp_target_c = temp_target_c;
    }
    write_tuning_conf(&cfg);
}

fn persist_tuning_clear_power_target() {
    let mut cfg = load_tuning();
    cfg.power_target_w = None;
    write_tuning_conf(&cfg);
}

fn persist_tuning_clear_temp_target() {
    let mut cfg = load_tuning();
    cfg.temp_target_c = None;
    write_tuning_conf(&cfg);
}

/// `Some(target_ths)` enables hashrate-mode autotune, resetting its
/// search state to start from MED (`level=0.5`) only when actually
/// turning it on from off; `None` disables it, leaving `autotune_level`
/// (and the freq/voltage it last applied) untouched, same "leaves things
/// wherever they were" convention as `persist_tuning_clear_temp_target`.
///
/// Previously reset `autotune_level` unconditionally on every call --
/// this is the API-handler-side persist path (called synchronously from
/// `write_autotune_hashrate_command`, independent of and earlier than
/// `run_worker()`'s own in-memory handling of the same command), so it
/// has its own copy of the same bug fixed in that loop's match arm: a
/// live target-only tweak (e.g. 6.8 -> 6.5 TH/s) while already running
/// silently wrote `autotune_level=0.5` to disk even though the in-memory
/// search correctly kept climbing from its converged level -- invisible
/// until the next reboot, which resumes from the (wrongly reset)
/// persisted value instead of where the search actually was,
/// live-observed 2026-09-18 via `GET .../autotune-hashrate` reporting
/// level=0.5 (MED) while real hashrate stayed at the converged ~6.7-6.9
/// TH/s the whole time.
fn persist_autotune_hashrate_target(target_ths: Option<f64>) {
    let mut cfg = load_tuning();
    let was_enabled = cfg.autotune_hashrate_target_ths.is_some();
    cfg.autotune_hashrate_target_ths = target_ths;
    if target_ths.is_some() && !was_enabled {
        cfg.autotune_level = Some(0.5);
    }
    write_tuning_conf(&cfg);
}

fn persist_autotune_level(level: f64) {
    let mut cfg = load_tuning();
    cfg.autotune_level = Some(level);
    write_tuning_conf(&cfg);
}

/// Writes a `tune:` directive to [`MUJINA_CONTROL_FILE`] for the run loop
/// to pick up on its next poll (~200ms latency). Encodes frequency,
/// voltage, power-target, and temp-target into one line so a single write
/// applies atomically. Format: `tune:f0,f1,f2,f3,v,pt,tt` -- always
/// exactly 7 comma-separated fields, empty string for any omitted value
/// (e.g. voltage-only is `tune:,,,,3704,,`, frequency-only is
/// `tune:338,358,378,398,,,`). At least one of `pll_freq_mhz`/
/// `voltage_mv`/`power_target_w`/`temp_target_c` must be `Some`, or this
/// is a no-op. `power_target_w: None`/`temp_target_c: None` leave those
/// loops untouched (do not disable them) -- use
/// `write_power_target_command(None)`/`write_temp_target_command(None)`
/// to explicitly disable.
pub(crate) fn write_tuning_command(
    pll_freq_mhz: Option<[u32; 4]>,
    voltage_mv: Option<u32>,
    power_target_w: Option<f64>,
    temp_target_c: Option<f64>,
) -> std::io::Result<()> {
    if pll_freq_mhz.is_none()
        && voltage_mv.is_none()
        && power_target_w.is_none()
        && temp_target_c.is_none()
    {
        return Ok(());
    }
    persist_tuning_set(pll_freq_mhz, voltage_mv, power_target_w, temp_target_c);
    let f = pll_freq_mhz;
    let fields = [
        f.map(|f| f[0].to_string()).unwrap_or_default(),
        f.map(|f| f[1].to_string()).unwrap_or_default(),
        f.map(|f| f[2].to_string()).unwrap_or_default(),
        f.map(|f| f[3].to_string()).unwrap_or_default(),
        voltage_mv.map(|v| v.to_string()).unwrap_or_default(),
        power_target_w.map(|w| w.to_string()).unwrap_or_default(),
        temp_target_c.map(|t| t.to_string()).unwrap_or_default(),
    ];
    std::fs::write(MUJINA_CONTROL_FILE, format!("tune:{}", fields.join(",")))
}

/// Live-edits the power-target voltage loop -- see `POWER_TARGET_STEP_MV`'s
/// doc comment for the full loop design. `Some(w)` sets a new target in
/// watts, taking effect on the next check rather than waiting out the
/// normal 150s interval; `None` disables the loop (voltage stays wherever
/// it last was).
pub(crate) fn write_power_target_command(target_w: Option<f64>) -> std::io::Result<()> {
    let body = match target_w {
        Some(w) => {
            persist_tuning_set(None, None, Some(w), None);
            format!("power_target:{w}")
        }
        None => {
            persist_tuning_clear_power_target();
            "power_target:off".to_string()
        }
    };
    std::fs::write(MUJINA_CONTROL_FILE, body)
}

/// Live-edits the temperature-target PLL frequency auto-throttle -- see
/// `TEMP_TARGET_DEADBAND_C`'s doc comment for the full loop design.
/// `Some(c)` sets a new target in Celsius (measured against `temp_max`,
/// the hottest chip), taking effect on the next status refresh (~15s);
/// `None` disables the loop and leaves frequency wherever it last was --
/// it does not restore the pre-throttle frequency automatically.
pub(crate) fn write_temp_target_command(target_c: Option<f64>) -> std::io::Result<()> {
    let body = match target_c {
        Some(c) => {
            persist_tuning_set(None, None, None, Some(c));
            format!("temp_target:{c}")
        }
        None => {
            persist_tuning_clear_temp_target();
            "temp_target:off".to_string()
        }
    };
    std::fs::write(MUJINA_CONTROL_FILE, body)
}

/// Live-edits hashrate-mode autotune -- see `AUTOTUNE_LEVEL_STEP`'s doc
/// comment for the full search design. `Some(target_ths)` enables it
/// (taking over frequency+voltage; power-target/temp-target go idle
/// while it's active -- both auto-disabled here, and re-enabling either
/// of those disables autotune, see the match arms in `run_worker()`);
/// `None` disables it and leaves frequency/voltage wherever they last
/// were, same convention as `write_temp_target_command(None)`.
pub(crate) fn write_autotune_hashrate_command(target_ths: Option<f64>) -> std::io::Result<()> {
    let body = match target_ths {
        Some(t) => {
            persist_autotune_hashrate_target(Some(t));
            format!("autotune_hashrate:{t}")
        }
        None => {
            persist_autotune_hashrate_target(None);
            "autotune_hashrate:off".to_string()
        }
    };
    std::fs::write(MUJINA_CONTROL_FILE, body)
}

/// Live-edits the manual PSU capability override -- see
/// `pd_ceiling_w_for_voltage`'s doc comment for the auto-detection this
/// overrides. `Some(w)` forces the PD contract ceiling used by the
/// power-target safety trip to `w` watts (still bounded by
/// `POWER_TARGET_SAFETY_W`, never raised above it); `None` reverts to
/// trusting the INA226 bus-voltage classification.
pub(crate) fn write_psu_override_command(override_max_w: Option<f64>) -> std::io::Result<()> {
    let body = match override_max_w {
        Some(w) => format!("psu_override:{w}"),
        None => "psu_override:off".to_string(),
    };
    std::fs::write(MUJINA_CONTROL_FILE, body)
}

/// Live idle/resume, for a dashboard "Pause Mining" button. Writes
/// "pause"/"resume" to `MUJINA_CONTROL_FILE`, handled by
/// `run_worker()`'s manual-pause match arms: `pause` sends
/// `nano3s_ipc_pause()` before touching the harness; `resume` calls
/// `resume_from_idle()` (re-power + settle).
pub(crate) fn write_pause_command(pause: bool) -> std::io::Result<()> {
    std::fs::write(MUJINA_CONTROL_FILE, if pause { "pause" } else { "resume" })
}

/// Live fan control, written to HARNESS_CONTROL_FILE (the C harness
/// process's control channel, separate from MUJINA_CONTROL_FILE which
/// run_worker() reads). `fan:` commands only touch PWM/fan state on the
/// harness side, never `power_en_set()`/`harness_apply_idle()`.
pub(crate) fn write_fan_control_command(cmd: &str) -> std::io::Result<()> {
    std::fs::write(HARNESS_CONTROL_FILE, cmd)
}

/// Path the C harness persists the fan curve to (`fan_curve_save()` in
/// `mujina_test_harness.c`) -- sole writer is the harness itself, not
/// this process; [`read_fan_curve`] only reads it back for display.
const FAN_CURVE_CONF_PATH: &str = "/data/userconfig/fan_curve.conf";

/// Writes a `fancurve:t1:d1,t2:d2,...` directive to `HARNESS_CONTROL_FILE`.
/// The harness validates, sorts by temp, applies live, and persists to
/// [`FAN_CURVE_CONF_PATH`] -- this function itself does no validation
/// beyond formatting; range/count checks happen in the API handler.
pub(crate) fn write_fan_curve_command(points: &[(f64, f64)]) -> std::io::Result<()> {
    let body = points
        .iter()
        .map(|(t, d)| format!("{t}:{d}"))
        .collect::<Vec<_>>()
        .join(",");
    std::fs::write(HARNESS_CONTROL_FILE, format!("fancurve:{body}"))
}

/// Reads the currently persisted fan curve directly from
/// [`FAN_CURVE_CONF_PATH`] -- the same file the harness writes, so this
/// always reflects the harness's actual live-applied curve, not a
/// separately-tracked copy. Empty if the harness hasn't run yet (it seeds
/// this file with its own built-in default on first startup, so in
/// practice it's only ever empty before the harness's very first boot).
pub(crate) fn read_fan_curve() -> Vec<(f64, f64)> {
    let Ok(contents) = std::fs::read_to_string(FAN_CURVE_CONF_PATH) else {
        return Vec::new();
    };
    contents
        .lines()
        .filter_map(|line| {
            let (t, d) = line.split_once(',')?;
            Some((t.trim().parse::<f64>().ok()?, d.trim().parse::<f64>().ok()?))
        })
        .collect()
}

/// Returns Some("pause"/"resume"/"tune:..."/...) and clears the file, or
/// None if empty/unreadable. Read-then-truncate.
fn read_and_clear_control_file() -> Option<String> {
    let contents = std::fs::read_to_string(MUJINA_CONTROL_FILE).ok()?;
    let cmd = contents.trim();
    if cmd.is_empty() {
        return None;
    }
    let cmd = cmd.to_string();
    let _ = std::fs::write(MUJINA_CONTROL_FILE, "");
    Some(cmd)
}

/// Status LED strip driven via the `/dev/ws2812` char device (see
/// `NANO3S_GPIO_MAP.md`'s I2S-WS2812 entry). Wire format confirmed by
/// direct hardware test (not from any vendor source): one `write()` of
/// exactly `WS2812_LED_COUNT * 3` bytes, 3 bytes per LED in
/// green,red,blue order. Physical LED index 0 is the rightmost LED as
/// viewed from the front of the board; index `WS2812_LED_COUNT - 1` is
/// leftmost -- irrelevant here since every state below lights the whole
/// strip one uniform color.
const WS2812_DEV_PATH: &str = "/dev/ws2812";
const WS2812_LED_COUNT: usize = 9;

/// Status colors, deliberately dim (out of 255 per channel) since this is
/// a close-range status indicator, not a display.
mod led_color {
    pub const INITIALIZING: (u8, u8, u8) = (0, 0, 40); // dim blue
    pub const HASHING: (u8, u8, u8) = (0, 40, 0); // dim green
    pub const IDLE: (u8, u8, u8) = (40, 25, 0); // dim amber
    pub const FAULT: (u8, u8, u8) = (60, 0, 0); // dim red
}

struct Ws2812Strip {
    file: Option<std::fs::File>,
    last: Option<[(u8, u8, u8); WS2812_LED_COUNT]>,
}

impl Ws2812Strip {
    fn open() -> Self {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(WS2812_DEV_PATH)
            .map_err(|e| eprintln!("[nano3s] failed to open {WS2812_DEV_PATH}: {e}"))
            .ok();
        Self { file, last: None }
    }

    /// Sets each LED individually. No-op (no write issued) if this is the
    /// same set of colors already applied.
    fn set(&mut self, colors: [(u8, u8, u8); WS2812_LED_COUNT]) {
        if self.last == Some(colors) {
            return;
        }
        if let Some(file) = self.file.as_mut() {
            use std::io::Write;
            let mut buf = [0u8; WS2812_LED_COUNT * 3];
            for (chunk, (r, g, b)) in buf.chunks_exact_mut(3).zip(colors.iter()) {
                chunk.copy_from_slice(&[*g, *r, *b]);
            }
            if let Err(e) = file.write_all(&buf) {
                eprintln!("[nano3s] failed to write {WS2812_DEV_PATH}: {e}");
            }
        }
        self.last = Some(colors);
    }

    /// Sets every LED to the same color.
    fn set_all(&mut self, rgb: (u8, u8, u8)) {
        self.set([rgb; WS2812_LED_COUNT]);
    }

    fn off(&mut self) {
        self.set_all((0, 0, 0));
    }
}

/// Manual LED override, written via `PATCH /api/v0/boards/{name}/led`
/// (see [`write_led_command`]) and read every ~200ms tick by
/// `run_worker()`. `Auto` (the default) means "no override -- show
/// automatic status color" (`led_color`); the other effects hand the
/// whole strip to the `/led` dashboard page until switched back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LedEffect {
    Auto,
    Off,
    Solid,
    /// Full hue cycle spread evenly across the strip, rotating.
    Rainbow,
    /// Whole strip one color, that color's hue slowly rotating (unlike
    /// Rainbow, every LED always matches).
    Colorloop,
    /// `color` at `brightness`, sinusoidally pulsing.
    Breathe,
    /// `color` at `brightness`, hard on/off toggle.
    Blink,
    /// WLED "Theater Chase": every 3rd LED lit in `color`, the pattern
    /// shifting by one LED per step.
    Chase,
    /// Chase, but each lit group's hue advances over time instead of
    /// using a fixed `color`.
    ChaseRainbow,
    /// Single lit LED (with a soft decaying tail) bouncing end to end
    /// ("Larson scanner"/Cylon eye), in `color`.
    Scanner,
    /// Random LEDs flash to full brightness in `color`, then decay.
    Twinkle,
    /// Warm flicker (WLED "Fire Flicker"): every LED independently
    /// jitters brightness and hue within a red/orange/amber range.
    /// Ignores `color` -- always warm.
    FireFlicker,
}

impl LedEffect {
    fn as_str(self) -> &'static str {
        match self {
            LedEffect::Auto => "auto",
            LedEffect::Off => "off",
            LedEffect::Solid => "solid",
            LedEffect::Rainbow => "rainbow",
            LedEffect::Colorloop => "colorloop",
            LedEffect::Breathe => "breathe",
            LedEffect::Blink => "blink",
            LedEffect::Chase => "chase",
            LedEffect::ChaseRainbow => "chase_rainbow",
            LedEffect::Scanner => "scanner",
            LedEffect::Twinkle => "twinkle",
            LedEffect::FireFlicker => "fire_flicker",
        }
    }

    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(LedEffect::Auto),
            "off" => Ok(LedEffect::Off),
            "solid" => Ok(LedEffect::Solid),
            "rainbow" => Ok(LedEffect::Rainbow),
            "colorloop" => Ok(LedEffect::Colorloop),
            "breathe" => Ok(LedEffect::Breathe),
            "blink" => Ok(LedEffect::Blink),
            "chase" => Ok(LedEffect::Chase),
            "chase_rainbow" => Ok(LedEffect::ChaseRainbow),
            "scanner" => Ok(LedEffect::Scanner),
            "twinkle" => Ok(LedEffect::Twinkle),
            "fire_flicker" => Ok(LedEffect::FireFlicker),
            other => Err(format!(
                "unknown LED effect '{other}' (want auto/off/solid/rainbow/colorloop/breathe/blink/chase/chase_rainbow/scanner/twinkle/fire_flicker)"
            )),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct LedOverrideState {
    effect: LedEffect,
    color: (u8, u8, u8),
    brightness: u8,
    speed: u8,
}

/// Global manual LED state, shared between the API handler (async, in the
/// axum server task) and `run_worker()`'s own OS thread. Defaults to
/// `Auto`/off-brightness-doesn't-matter until a `PATCH .../led` request
/// sets something else.
static LED_OVERRIDE: std::sync::Mutex<LedOverrideState> = std::sync::Mutex::new(LedOverrideState {
    effect: LedEffect::Auto,
    color: (255, 0, 0),
    brightness: 128,
    speed: 128,
});

fn parse_hex_color(s: &str) -> Result<(u8, u8, u8), String> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 {
        return Err(format!("invalid color '{s}' (want #RRGGBB)"));
    }
    let byte = |i: usize| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| format!("invalid color '{s}' (want #RRGGBB)"));
    Ok((byte(0)?, byte(2)?, byte(4)?))
}

/// Live-edits the WS2812 status strip's manual override, no reboot
/// required. See [`crate::api_client::types::BoardLedRequest`] for field
/// semantics. Any argument left `None` keeps that field's current value.
/// Returns an error string (for the handler to turn into a 400) on an
/// unknown effect name or malformed color.
pub(crate) fn write_led_command(effect: Option<String>, color: Option<String>, brightness: Option<u8>, speed: Option<u8>) -> Result<(), String> {
    let mut state = LED_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = effect {
        state.effect = LedEffect::parse(&e)?;
    }
    if let Some(c) = color {
        state.color = parse_hex_color(&c)?;
    }
    if let Some(b) = brightness {
        state.brightness = b;
    }
    if let Some(s) = speed {
        state.speed = s;
    }
    Ok(())
}

/// Current commanded LED state, for `GET /api/v0/boards/{name}/led`.
pub(crate) fn get_led_state() -> crate::api_client::types::BoardLedState {
    let state = *LED_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner());
    crate::api_client::types::BoardLedState {
        effect: state.effect.as_str().to_string(),
        color: format!("#{:02x}{:02x}{:02x}", state.color.0, state.color.1, state.color.2),
        brightness: state.brightness,
        speed: state.speed,
    }
}

/// Standard HSV -> RGB conversion. `h` in degrees (any range, wrapped
/// mod 360); `s`/`v` in `[0,1]`.
fn hsv_to_rgb(h: f32, s: f32, v: f32) -> (u8, u8, u8) {
    let h = h.rem_euclid(360.0);
    let c = v * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let m = v - c;
    let (r1, g1, b1) = match (h / 60.0) as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    (((r1 + m) * 255.0).round() as u8, ((g1 + m) * 255.0).round() as u8, ((b1 + m) * 255.0).round() as u8)
}

/// Degrees the rainbow-chase phase advances per ~200ms tick at
/// `speed=255` -- one full 9-LED hue spacing per tick. `speed=0` freezes
/// the pattern (step is 0).
fn rainbow_step_deg(speed: u8) -> f32 {
    (speed as f32 / 255.0) * (360.0 / WS2812_LED_COUNT as f32)
}

/// Renders one frame of the rainbow-chase effect: a full hue cycle spread
/// evenly across the strip at the given phase (degrees; the caller owns
/// and advances this each tick by [`rainbow_step_deg`], wrapping happens
/// naturally via `hsv_to_rgb`'s `rem_euclid`). `brightness` (0-255)
/// scales value (HSV `v`), not saturation, so colors stay fully
/// saturated while dimming.
fn rainbow_frame(phase_deg: f32, brightness: u8) -> [(u8, u8, u8); WS2812_LED_COUNT] {
    let v = brightness as f32 / 255.0;
    let mut colors = [(0u8, 0u8, 0u8); WS2812_LED_COUNT];
    for (i, c) in colors.iter_mut().enumerate() {
        let hue = phase_deg + i as f32 * (360.0 / WS2812_LED_COUNT as f32);
        *c = hsv_to_rgb(hue, 1.0, v);
    }
    colors
}

/// Scales an (r,g,b) color by a `[0,1]` level (clamped), for effects that
/// dim/pulse a fixed user color rather than working in HSV.
fn scale_color(rgb: (u8, u8, u8), level: f32) -> (u8, u8, u8) {
    let level = level.clamp(0.0, 1.0);
    ((rgb.0 as f32 * level).round() as u8, (rgb.1 as f32 * level).round() as u8, (rgb.2 as f32 * level).round() as u8)
}

/// Tiny xorshift32 PRNG for Twinkle/FireFlicker's per-pixel randomness --
/// not worth pulling in the `rand` crate for a couple of sparkle rolls
/// per tick. Not cryptographic, doesn't need to be.
fn xorshift32(state: &mut u32) -> u32 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *state = x;
    x
}

fn rand_unit(state: &mut u32) -> f32 {
    (xorshift32(state) as f32) / (u32::MAX as f32)
}

/// Per-tick animation memory for effects that need more than the single
/// [`LedOverrideState`] snapshot: phase accumulators, per-pixel decay,
/// PRNG state. Owned by `run_worker()`'s thread. Auto/Off/Solid are
/// simple enough to render directly in `run_worker()` and don't use
/// this; every other [`LedEffect`] goes through [`AnimState::frame`].
struct AnimState {
    effect: LedEffect,
    phase_deg: f32,
    chase_pos: f32,
    scanner_pos: f32,
    scanner_dir: f32,
    blink_on: bool,
    blink_accum: f32,
    twinkle: [f32; WS2812_LED_COUNT],
    fire: [f32; WS2812_LED_COUNT],
    rng: u32,
}

impl AnimState {
    fn new() -> Self {
        let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0).max(1);
        Self {
            effect: LedEffect::Auto,
            phase_deg: 0.0,
            chase_pos: 0.0,
            scanner_pos: 0.0,
            scanner_dir: 1.0,
            blink_on: true,
            blink_accum: 0.0,
            twinkle: [0.0; WS2812_LED_COUNT],
            fire: [0.6; WS2812_LED_COUNT],
            rng: seed,
        }
    }

    /// Resets phase/decay memory when the commanded effect changes, so
    /// e.g. Scanner doesn't resume mid-sweep after time spent on Solid.
    fn sync_effect(&mut self, effect: LedEffect) {
        if self.effect != effect {
            self.effect = effect;
            self.phase_deg = 0.0;
            self.chase_pos = 0.0;
            self.scanner_pos = 0.0;
            self.scanner_dir = 1.0;
            self.blink_on = true;
            self.blink_accum = 0.0;
            self.twinkle = [0.0; WS2812_LED_COUNT];
        }
    }

    /// Renders one frame for `ov.effect` and advances this state by one
    /// ~200ms tick. Must be preceded by [`Self::sync_effect`] in the same
    /// tick. Panics-free fallback (all-off) for Auto/Off/Solid, which
    /// `run_worker()` never actually routes here.
    fn frame(&mut self, ov: LedOverrideState) -> [(u8, u8, u8); WS2812_LED_COUNT] {
        let v = ov.brightness as f32 / 255.0;
        let speed_frac = ov.speed as f32 / 255.0;
        match ov.effect {
            LedEffect::Rainbow => {
                self.phase_deg += rainbow_step_deg(ov.speed);
                rainbow_frame(self.phase_deg, ov.brightness)
            }
            LedEffect::Colorloop => {
                self.phase_deg = (self.phase_deg + speed_frac * 6.0) % 360.0;
                [hsv_to_rgb(self.phase_deg, 1.0, v); WS2812_LED_COUNT]
            }
            LedEffect::Breathe => {
                self.phase_deg = (self.phase_deg + speed_frac * 12.0) % 360.0;
                // Floor at 8% so the color never fully vanishes into a
                // dead-looking black between breaths.
                let level = 0.08 + 0.92 * (0.5 - 0.5 * self.phase_deg.to_radians().cos());
                [scale_color(ov.color, v * level); WS2812_LED_COUNT]
            }
            LedEffect::Blink => {
                self.blink_accum += 4.0 + speed_frac * 40.0;
                if self.blink_accum >= 100.0 {
                    self.blink_accum = 0.0;
                    self.blink_on = !self.blink_on;
                }
                let level = if self.blink_on { v } else { 0.0 };
                [scale_color(ov.color, level); WS2812_LED_COUNT]
            }
            LedEffect::Chase => {
                self.chase_pos = (self.chase_pos + 0.2 + speed_frac * 2.0) % WS2812_LED_COUNT as f32;
                let mut colors = [(0u8, 0u8, 0u8); WS2812_LED_COUNT];
                let pos = self.chase_pos as i32;
                for (i, c) in colors.iter_mut().enumerate() {
                    if (i as i32 - pos).rem_euclid(3) == 0 {
                        *c = scale_color(ov.color, v);
                    }
                }
                colors
            }
            LedEffect::ChaseRainbow => {
                self.chase_pos = (self.chase_pos + 0.2 + speed_frac * 2.0) % WS2812_LED_COUNT as f32;
                self.phase_deg = (self.phase_deg + 3.0 + speed_frac * 6.0) % 360.0;
                let mut colors = [(0u8, 0u8, 0u8); WS2812_LED_COUNT];
                let pos = self.chase_pos as i32;
                for (i, c) in colors.iter_mut().enumerate() {
                    if (i as i32 - pos).rem_euclid(3) == 0 {
                        *c = hsv_to_rgb(self.phase_deg + i as f32 * 15.0, 1.0, v);
                    }
                }
                colors
            }
            LedEffect::Scanner => {
                let span = (WS2812_LED_COUNT - 1) as f32;
                self.scanner_pos += self.scanner_dir * (0.1 + speed_frac * 0.9);
                if self.scanner_pos >= span {
                    self.scanner_pos = span;
                    self.scanner_dir = -1.0;
                } else if self.scanner_pos <= 0.0 {
                    self.scanner_pos = 0.0;
                    self.scanner_dir = 1.0;
                }
                let mut colors = [(0u8, 0u8, 0u8); WS2812_LED_COUNT];
                for (i, c) in colors.iter_mut().enumerate() {
                    let dist = (i as f32 - self.scanner_pos).abs();
                    let level = (1.0 - dist / 1.5).clamp(0.0, 1.0);
                    *c = scale_color(ov.color, v * level);
                }
                colors
            }
            LedEffect::Twinkle => {
                // Spawn chance per LED per tick scales with speed; each
                // spark decays geometrically toward 0.
                let spawn_chance = 0.02 + speed_frac * 0.2;
                for t in self.twinkle.iter_mut() {
                    if *t <= 0.01 && rand_unit(&mut self.rng) < spawn_chance {
                        *t = 1.0;
                    } else {
                        *t *= 0.80;
                    }
                }
                let mut colors = [(0u8, 0u8, 0u8); WS2812_LED_COUNT];
                for (i, c) in colors.iter_mut().enumerate() {
                    *c = scale_color(ov.color, v * self.twinkle[i]);
                }
                colors
            }
            LedEffect::FireFlicker => {
                // Always warm (deep red -> orange -> amber), ignoring
                // `ov.color` entirely -- `color` persists across effect
                // switches (see write_led_command()'s "unset keeps
                // current value" semantics), so a fixed-hue interpretation
                // of it here would inherit whatever was last picked for a
                // *different* effect (e.g. white from Twinkle), which
                // isn't fire-colored at all.
                let mut colors = [(0u8, 0u8, 0u8); WS2812_LED_COUNT];
                for (i, c) in colors.iter_mut().enumerate() {
                    let jitter = 0.55 + rand_unit(&mut self.rng) * 0.45;
                    self.fire[i] = self.fire[i] * 0.5 + jitter * 0.5;
                    let hue = 8.0 + rand_unit(&mut self.rng) * 22.0;
                    *c = hsv_to_rgb(hue, 1.0, v * self.fire[i]);
                }
                colors
            }
            LedEffect::Auto | LedEffect::Off | LedEffect::Solid => [(0, 0, 0); WS2812_LED_COUNT],
        }
    }
}

/// Status file read by fb_draw (the LCD renderer). Fields with no direct
/// source here are approximated or omitted; fb_draw treats a missing key
/// as "unknown"/false rather than a wrong value.
const NANO3S_LIVE_FILE: &str = "/tmp/nano3s_live.txt";

#[allow(clippy::too_many_arguments)]
fn write_live_status(ipc_ok: bool, current_job_id: Option<u32>, shares_found: u32, is_idle: bool, st: &Nano3sStatus, power_w: f64, difficulty: f64) {
    let job_id_str = match current_job_id {
        Some(id) => format!("{id:016x}"),
        None => "-".to_string(),
    };
    let body = format!(
        "pool_connected={ipc}\n\
         ipc_connected={ipc}\n\
         job_id={job_id_str}\n\
         shares_found={shares_found}\n\
         power_w={power_w:.1}\n\
         difficulty={difficulty:.4}\n\
         paused={paused}\n\
         asics_total={asics_total}\n\
         hashrate_ghs={ghsmm}\n\
         temp_avg={temp_avg:.1}\n\
         temp_max={temp_max:.1}\n\
         pll0={pll0}\n\
         pll1={pll1}\n\
         pll2={pll2}\n\
         pll3={pll3}\n\
         err_crc={err_crc}\n\
         voltage_mv={voltage_mv}\n",
        ipc = if ipc_ok { 1 } else { 0 },
        paused = if is_idle { 1 } else { 0 },
        asics_total = st.asics_total,
        ghsmm = st.ghsmm,
        temp_avg = st.temp_avg,
        temp_max = st.temp_max,
        pll0 = st.pll_freq[0],
        pll1 = st.pll_freq[1],
        pll2 = st.pll_freq[2],
        pll3 = st.pll_freq[3],
        err_crc = st.err_crc,
        voltage_mv = st.voltage_mv,
    );
    if let Err(e) = std::fs::write(NANO3S_LIVE_FILE, body) {
        eprintln!("[nano3s] failed to write {NANO3S_LIVE_FILE}: {e}");
    }
}

/// Re-powers the chain and waits for a settle gap (power_en HIGH to RST
/// release) before resuming rtos_core.elf, which then does its own
/// RST-deassert/re-enum sequence.
fn resume_from_idle() {
    write_harness_control("resume");
    std::thread::sleep(Duration::from_secs(5));
    let rc = unsafe { nano3s_ipc_resume() };
    if rc != 0 {
        eprintln!("[nano3s] nano3s_ipc_resume failed");
    }
}

fn run_worker(
    cmd_rx: std::sync::mpsc::Receiver<WorkerCommand>,
    event_tx: mpsc::Sender<HashThreadEvent>,
    status: Arc<Mutex<HashThreadStatus>>,
    telemetry_tx: watch::Sender<BoardTelemetry>,
) {
    let mut led = Ws2812Strip::open();
    led.set_all(led_color::INITIALIZING);
    // Phase/decay/PRNG memory for the animated LED effects (everything
    // except Auto/Off/Solid); persists across ticks.
    let mut anim = AnimState::new();

    // Loaded once, up front, so both the startup ramp below and the
    // loop-local state after it agree on the same values -- see
    // TUNING_CONF_PATH's doc comment for why this exists at all (this
    // used to live only in local variables and silently reset to
    // hardcoded defaults on every reboot, a real reported bug).
    let persisted_tuning = load_tuning();
    let startup_pll_freq = persisted_tuning.pll_freq_mhz.unwrap_or(NANO3S_PLL_FREQ_TARGET);
    let mut psu_override_max_w = load_psu_override_w();
    let mut last_pd_ceiling_logged_w: Option<f64> = None;

    let rc = unsafe { nano3s_ipc_open() };
    let ipc_ok = rc == 0;
    if !ipc_ok {
        eprintln!("[nano3s] nano3s_ipc_open failed -- board will report no status/hashrate");
        led.set_all(led_color::FAULT);
        // Fall through: still process commands so the scheduler doesn't
        // hang waiting on responses, but nothing will ever hash.
    } else {
        // Ramp the chain up from its ~100MHz cold bring-up default via
        // IPC_MSG_SET_MODE -- to the persisted frequency if one was saved,
        // otherwise the hardcoded LOW-mode-ish default. Fire-and-forget --
        // rtos_core applies the gradual ramp on its own worker thread.
        let rc = unsafe { nano3s_ipc_set_mode(startup_pll_freq.as_ptr(), 0) };
        if rc != 0 {
            eprintln!("[nano3s] nano3s_ipc_set_mode failed -- chain will stay at cold bring-up clock");
        }
        if let Some(mv) = persisted_tuning.voltage_mv {
            let rc = unsafe { nano3s_ipc_set_voltage_raw(mv as i32) };
            if rc != 0 {
                eprintln!("[nano3s] startup nano3s_ipc_set_voltage_raw failed");
            }
        }

        // Declare a known-good estimate immediately rather than leaving
        // this at the trait's zero default. Status updates below
        // supersede this once rtos_core.elf starts reporting.
        let _ = event_tx.try_send(HashThreadEvent::ExpectedHashRate(HashRate::from_gigahashes(NANO3S_EXPECTED_HASHRATE_GHS)));
    }

    let job_id_counter = AtomicU32::new(1);
    let mut current_task: Option<HashTask> = None;
    let mut jobs: HashMap<u32, JobContext> = HashMap::new();
    let mut current_job_id: Option<u32> = None;
    // Cached power-draw estimate, refreshed only when a new IPC_MSG_STATUS
    // arrives (~every 15s), not on every 200ms loop tick -- an i2cget
    // subprocess is too expensive to run that often.
    let mut last_power_w: f64 = 0.0;
    // Tracks whether GoIdle has been called without a subsequent task --
    // resuming from idle needs the harness to re-power the chain (and
    // settle) before rtos_core.elf can accept a fresh job.
    let mut is_idle = false;
    // Set only by MUJINA_CONTROL_FILE (manual/external pause), never by the
    // scheduler's own GoIdle. Distinguishes "stay idle even though a new
    // task just arrived" (manual) from "a task just arrived, auto-resume"
    // (scheduler-driven idle) -- see UpdateTask's handling below.
    let mut manual_pause = false;
    let mut shares_found: u32 = 0;
    let mut current_difficulty: f64 = 0.0;
    // Power-target voltage loop -- see POWER_TARGET_STEP_MV's comment
    // block for the full design. Persisted tuning (see TUNING_CONF_PATH)
    // takes precedence over the env var, which remains the fallback for a
    // device that's never had this set via the dashboard/API; live-editable
    // via a `power_target:<W>`/`power_target:off` control-file command
    // (see the match arm below and `write_power_target_command()`/
    // `PATCH /api/v0/boards/{name}/power-target`). `None` means the
    // feature is off.
    // Autotune owns frequency+voltage when enabled -- power_target_w
    // must resolve to None at startup, full stop, not just when its own
    // persisted field is empty. Live-verified 2026-09-16 that skipping
    // this check let the MUJINA_NANO3S_POWER_TARGET_W env var fallback
    // (a stale 62W default baked into the startup script from much
    // earlier work) silently wake the power-target loop anyway even
    // though the persisted field itself was correctly cleared -- its
    // own internal voltage step then wrote a `tune:` directive that
    // disabled autotune as a side effect (same failure class as the
    // persisted-field version of this bug, fixed the same day, via a
    // path that fix didn't close).
    let mut power_target_w: Option<f64> = if persisted_tuning.autotune_hashrate_target_ths.is_some() {
        None
    } else {
        persisted_tuning.power_target_w.or_else(|| {
            std::env::var("MUJINA_NANO3S_POWER_TARGET_W")
                .ok()
                .and_then(|s| s.trim().parse::<f64>().ok())
        })
    };
    let mut next_power_check = std::time::Instant::now() + POWER_TARGET_CHECK_INTERVAL;
    // `resume_from_idle()` re-powers and re-enumerates the chain, which
    // lands back at rtos_core's ~100MHz cold bring-up default. Track what
    // was actually last applied via a `tune:` command (defaulting to the
    // startup ramp target, which already accounts for persisted tuning
    // above) and reapply both after every resume.
    let mut last_applied_pll_freq: [u32; 4] = startup_pll_freq;
    let mut last_applied_voltage_mv: Option<i32> = persisted_tuning.voltage_mv.map(|v| v as i32);
    // A voltage decrease waiting for the frequency ramp to finish first
    // -- `(target_mv, queued_at)`. See is_voltage_decrease()'s doc comment.
    let mut pending_voltage_down: Option<(i32, std::time::Instant)> = None;
    // Temp-target PLL throttle -- see TEMP_TARGET_DEADBAND_C's doc comment.
    // `None` means the feature is off (no automatic frequency changes).
    // Same "autotune wins at startup, full stop" guard as power_target_w
    // above -- no env var fallback exists for this one today, but this
    // keeps the invariant explicit rather than relying on that being
    // true forever.
    let mut temp_target_c: Option<f64> = if persisted_tuning.autotune_hashrate_target_ths.is_some() {
        None
    } else {
        persisted_tuning.temp_target_c
    };
    // The ceiling the throttle recovers back up to -- the last frequency
    // actually *commanded* (dashboard/API `tune:`, not the throttle's own
    // steps, and now also a persisted value from a previous boot), so
    // throttling down and back up never overshoots what the user asked
    // for. Updated only in the `tune:` match arm below, deliberately
    // never by the throttle block itself.
    // If autotune was already enabled before this boot, its own valid
    // range (not whatever frequency happened to be persisted) is the
    // real ceiling -- see the autotune_hashrate: match arm's identical
    // reasoning for why this must not be limited to a stale manual
    // ceiling.
    let mut temp_throttle_base_freq: [u32; 4] = if persisted_tuning.autotune_hashrate_target_ths.is_some() {
        AUTOTUNE_ANCHORS[2].1
    } else {
        startup_pll_freq
    };
    // PSU power-ceiling's own frequency floor -- see its block below for
    // the full design. Starts unrestricted (equal to the commanded
    // ceiling) and only ever tightens when voltage-only stepping has
    // bottomed out and power still exceeds the PD-detected ceiling.
    let mut psu_ceiling_freq: [u32; 4] = temp_throttle_base_freq;
    let mut next_psu_freq_check = std::time::Instant::now() + PSU_FREQ_CHECK_INTERVAL;
    // Hashrate-mode autotune -- see AUTOTUNE_LEVEL_STEP's doc comment.
    // `Some` means it owns frequency+voltage; power-target/temp-target
    // are force-disabled whenever this is set (see the
    // `autotune_hashrate:` match arm), and a manual `tune:`/
    // `power_target:`/`temp_target:` command disables this in turn (see
    // those match arms) -- exactly one of {autotune, power-target +
    // temp-target} ever actively drives frequency/voltage at a time.
    let mut autotune_hashrate_target_ths: Option<f64> = persisted_tuning.autotune_hashrate_target_ths;
    let mut autotune_level: f64 = persisted_tuning.autotune_level.unwrap_or(0.5);
    let mut next_autotune_check = std::time::Instant::now() + AUTOTUNE_CHECK_INTERVAL;
    let mut autotune_over_ticks: u32 = 0;
    let mut next_autotune_forced_check = std::time::Instant::now();

    loop {
        // Poll for an external pause/resume via MUJINA_CONTROL_FILE,
        // bypassing the scheduler's own pause API.
        match read_and_clear_control_file().as_deref() {
            Some("pause") if !manual_pause => {
                let rc = unsafe { nano3s_ipc_pause() };
                if rc != 0 {
                    eprintln!("[nano3s] nano3s_ipc_pause failed");
                }
                write_harness_control("pause");
                is_idle = true;
                manual_pause = true;
                eprintln!("[nano3s] manual PAUSE via {MUJINA_CONTROL_FILE}");
            }
            Some("resume") if manual_pause => {
                resume_from_idle();
                // Re-apply the last commanded PLL frequency and voltage,
                // since a fresh re-enum resets the chip's PLL to 100MHz.
                // Fire-and-forget, same as the initial startup ramp.
                let rc = unsafe { nano3s_ipc_set_mode(last_applied_pll_freq.as_ptr(), 0) };
                if rc != 0 {
                    eprintln!("[nano3s] post-resume nano3s_ipc_set_mode failed -- chain may stay at cold bring-up clock");
                }
                if let Some(mv) = last_applied_voltage_mv {
                    let rc = unsafe { nano3s_ipc_set_voltage_raw(mv) };
                    if rc != 0 {
                        eprintln!("[nano3s] post-resume nano3s_ipc_set_voltage_raw failed");
                    }
                }
                is_idle = false;
                manual_pause = false;
                eprintln!("[nano3s] manual RESUME via {MUJINA_CONTROL_FILE} (reapplied pll_freq={last_applied_pll_freq:?} voltage_mv={last_applied_voltage_mv:?})");
            }
            Some(s) if s.starts_with("tune:") => {
                // A manual command always wins over the autotuner --
                // same "explicit action overrides automatic" precedent
                // as the Fan Control card's manual/auto split.
                if autotune_hashrate_target_ths.is_some() {
                    autotune_hashrate_target_ths = None;
                    persist_autotune_hashrate_target(None);
                    autotune_log("[nano3s] autotune: disabled by manual tune command".to_string());
                }
                // See write_tuning_command()'s doc comment for the exact
                // "always 7 fields" wire format this expects.
                let fields: Vec<&str> = s["tune:".len()..].split(',').collect();
                if fields.len() != 7 {
                    eprintln!("[nano3s] malformed tune directive (want 7 fields): {s}");
                } else {
                    // Voltage/frequency order -- see is_voltage_decrease():
                    // a voltage increase goes before the frequency change,
                    // a decrease that comes with a frequency change waits
                    // for it to settle.
                    let tune_mv: Option<i32> = fields[4].parse::<i32>().ok();
                    let freq_changing = !fields[0].is_empty();
                    let defer_voltage = freq_changing
                        && tune_mv.is_some_and(|mv| is_voltage_decrease(last_applied_voltage_mv, mv));
                    let voltage_first = !fields[4].is_empty() && !defer_voltage;
                    let apply_tune_voltage = |last_applied_voltage_mv: &mut Option<i32>,
                                                  pending_voltage_down: &mut Option<(i32, std::time::Instant)>| {
                        match fields[4].parse::<i32>() {
                            Ok(mv) => {
                                *pending_voltage_down = None;
                                let rc = unsafe { nano3s_ipc_set_voltage_raw(mv) };
                                if rc != 0 {
                                    eprintln!("[nano3s] tuning: nano3s_ipc_set_voltage_raw failed");
                                } else {
                                    *last_applied_voltage_mv = Some(mv);
                                    eprintln!("[nano3s] tuning: SET_VOLTAGE_RAW target_mv={mv} (via dashboard/API)");
                                }
                            }
                            Err(_) => eprintln!("[nano3s] malformed tune voltage field: {s}"),
                        }
                    };
                    if voltage_first {
                        apply_tune_voltage(&mut last_applied_voltage_mv, &mut pending_voltage_down);
                    } else if let (true, Some(mv)) = (defer_voltage, tune_mv) {
                        pending_voltage_down = Some((mv, std::time::Instant::now()));
                        eprintln!("[nano3s] tuning: voltage decrease to {mv}mV queued until frequency settles");
                    }
                    if !fields[0].is_empty() {
                        match fields[0..4].iter().map(|f| f.parse::<u32>()).collect::<Result<Vec<u32>, _>>() {
                            Ok(freq) => {
                                let rc = unsafe { nano3s_ipc_set_mode(freq.as_ptr(), 0) };
                                if rc != 0 {
                                    eprintln!("[nano3s] tuning: nano3s_ipc_set_mode failed");
                                } else {
                                    last_applied_pll_freq = [freq[0], freq[1], freq[2], freq[3]];
                                    // A dashboard/API-commanded frequency
                                    // is the new ceiling the temp-target
                                    // throttle recovers back up to -- see
                                    // temp_throttle_base_freq's doc comment.
                                    temp_throttle_base_freq = last_applied_pll_freq;
                                    eprintln!("[nano3s] tuning: SET_MODE pll_freq={freq:?} (via dashboard/API)");
                                }
                            }
                            Err(_) => eprintln!("[nano3s] malformed tune frequency fields: {s}"),
                        }
                    }
                    if !fields[5].is_empty() {
                        match fields[5].parse::<f64>() {
                            Ok(w) => {
                                power_target_w = Some(w);
                                next_power_check = std::time::Instant::now();
                                eprintln!("[nano3s] tuning: power-target set to {w:.1}W (via dashboard/API)");
                            }
                            Err(_) => eprintln!("[nano3s] malformed tune power-target field: {s}"),
                        }
                    }
                    if !fields[6].is_empty() {
                        match fields[6].parse::<f64>() {
                            Ok(c) => {
                                temp_target_c = Some(c);
                                eprintln!("[nano3s] tuning: temp-target set to {c:.1}C (via dashboard/API)");
                            }
                            Err(_) => eprintln!("[nano3s] malformed tune temp-target field: {s}"),
                        }
                    }
                }
            }
            Some(s) if s.starts_with("power_target:") => {
                let v = &s["power_target:".len()..];
                if v == "off" {
                    power_target_w = None;
                    eprintln!("[nano3s] power-target: disabled via dashboard/API");
                } else {
                    match v.parse::<f64>() {
                        Ok(w) => {
                            if autotune_hashrate_target_ths.is_some() {
                                autotune_hashrate_target_ths = None;
                                persist_autotune_hashrate_target(None);
                                autotune_log("[nano3s] autotune: disabled by manual power-target command".to_string());
                            }
                            power_target_w = Some(w);
                            // Act on the new target at the next check
                            // rather than waiting out the old interval.
                            next_power_check = std::time::Instant::now();
                            eprintln!("[nano3s] power-target: live target set to {w:.1}W via dashboard/API");
                        }
                        Err(_) => eprintln!("[nano3s] malformed power_target directive: {s}"),
                    }
                }
            }
            Some(s) if s.starts_with("psu_override:") => {
                let v = &s["psu_override:".len()..];
                if v == "off" {
                    psu_override_max_w = None;
                    write_psu_override_w(None);
                    last_pd_ceiling_logged_w = None;
                    eprintln!("[nano3s] psu-override: cleared, trusting auto-detected PD ceiling");
                } else {
                    match v.parse::<f64>() {
                        Ok(w) => {
                            psu_override_max_w = Some(w);
                            write_psu_override_w(Some(w));
                            last_pd_ceiling_logged_w = None;
                            eprintln!("[nano3s] psu-override: manual ceiling set to {w:.1}W via dashboard/API");
                        }
                        Err(_) => eprintln!("[nano3s] malformed psu_override directive: {s}"),
                    }
                }
            }
            Some(s) if s.starts_with("temp_target:") => {
                let v = &s["temp_target:".len()..];
                if v == "off" {
                    temp_target_c = None;
                    eprintln!("[nano3s] temp-target: disabled via dashboard/API");
                } else {
                    match v.parse::<f64>() {
                        Ok(c) => {
                            if autotune_hashrate_target_ths.is_some() {
                                autotune_hashrate_target_ths = None;
                                persist_autotune_hashrate_target(None);
                                autotune_log("[nano3s] autotune: disabled by manual temp-target command".to_string());
                            }
                            temp_target_c = Some(c);
                            eprintln!("[nano3s] temp-target: live target set to {c:.1}C via dashboard/API");
                        }
                        Err(_) => eprintln!("[nano3s] malformed temp_target directive: {s}"),
                    }
                }
            }
            Some(s) if s.starts_with("autotune_hashrate:") => {
                let v = &s["autotune_hashrate:".len()..];
                if v == "off" {
                    autotune_hashrate_target_ths = None;
                    persist_autotune_hashrate_target(None);
                    autotune_log("[nano3s] autotune: disabled via dashboard/API".to_string());
                } else {
                    match v.parse::<f64>() {
                        Ok(t) => {
                            // Autotune owns frequency+voltage -- disable
                            // the other two loops so they don't fight
                            // over the same actuators. Persisted too
                            // (not just the local vars) -- live-verified
                            // 2026-09-16 that leaving power_target_w
                            // persisted let a reboot resurrect it
                            // alongside autotune, whose own internal
                            // voltage step then wrote a `tune:` directive
                            // that the manual-command guard mistook for
                            // a real user command and used to disable
                            // autotune again.
                            power_target_w = None;
                            temp_target_c = None;
                            persist_tuning_clear_power_target();
                            persist_tuning_clear_temp_target();
                            // Only reset the search back to MED when
                            // actually turning autotune on from off --
                            // previously reset unconditionally, so even a
                            // small target tweak (e.g. 7.0 -> 6.9 TH/s)
                            // while already running threw away a fully
                            // converged level and cost several minutes of
                            // reduced hashrate re-climbing from scratch,
                            // live-observed 2026-09-18. A target change on
                            // an already-running search should just let
                            // the next check (forced below) re-evaluate
                            // the current level against the new target,
                            // same as a reboot already resumes from the
                            // persisted level instead of restarting.
                            let was_enabled = autotune_hashrate_target_ths.is_some();
                            autotune_hashrate_target_ths = Some(t);
                            if !was_enabled {
                                autotune_level = 0.5;
                            }
                            autotune_over_ticks = 0;
                            next_autotune_check = std::time::Instant::now();
                            // psu_ceiling_freq's own recovery is bounded
                            // by temp_throttle_base_freq (see that
                            // block's doc comment) -- raise it to
                            // autotune's own full range so a stale
                            // manual-command ceiling (e.g. MED's 338MHz)
                            // can't silently prevent the search from
                            // ever reaching HIGH.
                            //
                            // Previously hardcoded to AUTOTUNE_ANCHORS[2].1
                            // (HIGH's exact anchor, 420MHz base) -- a real
                            // bug found live 2026-09-18: this silently
                            // capped applied frequency at HIGH regardless
                            // of how far `level` climbed past 1.0, while
                            // voltage (applied via a separate uncapped
                            // path) kept rising with it -- pure wasted
                            // power/heat for zero hashrate gain once level
                            // exceeded ~1.0, live-observed oscillating
                            // 1.06<->1.14 against the 137W ceiling with
                            // frequency pinned at 420MHz the whole time.
                            // Now derived from level_to_freq_voltage_limit
                            // itself at AUTOTUNE_LEVEL_MAX, so this ceiling
                            // always matches that function's own real
                            // per-field clamps (440MHz base / 500MHz
                            // domain3) instead of duplicating a stale
                            // constant that can silently drift out of sync
                            // with it.
                            let (autotune_max_freq, _, _) =
                                level_to_freq_voltage_limit(AUTOTUNE_LEVEL_MAX);
                            temp_throttle_base_freq = autotune_max_freq;
                            autotune_log(format!(
                                "[nano3s] autotune: hashrate target set to {t:.2} TH/s via dashboard/API (power-target/temp-target disabled){}",
                                if was_enabled { " -- resuming search from current level, not reset" } else { "" }
                            ));
                        }
                        Err(_) => eprintln!("[nano3s] malformed autotune_hashrate directive: {s}"),
                    }
                }
            }
            _ => {}
        }

        // Drain pending commands (non-blocking).
        loop {
            match cmd_rx.try_recv() {
                Ok(WorkerCommand::UpdateTask { task, replace, response_tx }) => {
                    if manual_pause {
                        // Stay idle -- remember the latest task to apply
                        // once a "resume" arrives. Do not touch RST/UART
                        // here.
                        let old = current_task.replace(task);
                        let _ = response_tx.send(Ok(old));
                        continue;
                    }
                    if is_idle {
                        resume_from_idle();
                        is_idle = false;
                    }
                    let _ = replace; // both paths behave the same on this hardware today
                    let job_id = job_id_counter.fetch_add(1, Ordering::Relaxed);
                    let work_restart = replace;
                    match send_task_to_chain(job_id, &task, work_restart) {
                        Ok(ctx) => {
                            if let Some(ctx) = ctx {
                                current_difficulty = difficulty_of(ctx.share_target);
                                jobs.insert(job_id, ctx);
                                // Bound job history -- keep the last 4.
                                if jobs.len() > 4 {
                                    if let Some(&oldest) = jobs.keys().min() {
                                        jobs.remove(&oldest);
                                    }
                                }
                                current_job_id = Some(job_id);
                            }
                            let old = current_task.replace(task);
                            let _ = response_tx.send(Ok(old));
                        }
                        Err(e) => {
                            eprintln!("[nano3s] send_task_to_chain failed: {e}");
                            let _ = response_tx.send(Err(e));
                        }
                    }
                }
                Ok(WorkerCommand::GoIdle { response_tx }) => {
                    let rc = unsafe { nano3s_ipc_pause() };
                    if rc != 0 {
                        eprintln!("[nano3s] nano3s_ipc_pause failed");
                    }
                    // Tell the harness to cut power_en/fan too, after
                    // rtos_core asserts RST.
                    write_harness_control("pause");
                    is_idle = true;
                    let old = current_task.take();
                    let _ = response_tx.send(Ok(old));
                }
                Ok(WorkerCommand::Shutdown) => {
                    led.off();
                    unsafe { nano3s_ipc_close() };
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    led.off();
                    unsafe { nano3s_ipc_close() };
                    return;
                }
            }
        }

        // Drain any nonce reports and verify/submit shares.
        loop {
            let mut nonce = Nano3sNonce::default();
            let got = unsafe { nano3s_ipc_poll_nonce(&mut nonce as *mut _) };
            if got != 1 {
                break;
            }
            // Submission is not gated on local_verify_passed; the pool
            // judges shares independently.
            match jobs.get(&nonce.job_id) {
                None => {
                    eprintln!(
                        "[nano3s] DIAG nonce for unknown job_id=0x{:08x} nonce2=0x{:08x} nonce=0x{:08x} mid_id={} (known job_ids: {:?})",
                        nonce.job_id, nonce.nonce2, nonce.nonce, nonce.mid_id,
                        jobs.keys().map(|k| format!("0x{k:08x}")).collect::<Vec<_>>()
                    );
                }
                Some(ctx) => {
                    let (share, _local_verify_passed) =
                        verify_and_build_share(ctx, nonce.nonce2, nonce.nonce, nonce.mid_id);
                    shares_found += 1;
                    let _ = ctx.share_tx.blocking_send(share);
                }
            }
        }

        // Refresh cached status from the latest IPC_MSG_STATUS.
        let mut st = Nano3sStatus::default();
        if unsafe { nano3s_ipc_get_status(&mut st as *mut _) } == 1 {
            let mut s = status.lock().unwrap();
            s.hashrate = HashRate::from_gigahashes(st.ghsmm as f64);
            s.temperature_c = if st.temp_avg > 0.0 { Some(st.temp_avg) } else { None };
            s.is_active = current_task.is_some() && st.paused == 0;
            drop(s);

            // Push the hardware-measured hashrate (ghsmm, from
            // rtos_core.elf's cal_ghsmm()) to the scheduler as a
            // StatusUpdate event, so it can prefer this over its
            // shares-based statistical estimator.
            let _ = event_tx.try_send(HashThreadEvent::StatusUpdate(HashThreadStatus {
                hashrate: HashRate::from_gigahashes(st.ghsmm as f64),
                temperature_c: if st.temp_avg > 0.0 { Some(st.temp_avg) } else { None },
                is_active: current_task.is_some() && st.paused == 0,
                ..Default::default()
            }));

            let (last_bus_v, last_current_a, power_w) = read_power_estimate();
            last_power_w = power_w;

            // Power-target voltage loop -- see POWER_TARGET_STEP_MV's doc
            // comment. Safety check runs on every status refresh (~15s);
            // normal target-seeking steps are gated to
            // POWER_TARGET_CHECK_INTERVAL.
            // Real USB-C PD contract ceiling, from the INA226 bus
            // voltage measured just above -- see
            // pd_ceiling_w_for_voltage's doc comment. Overridable via
            // PSU_CONF_PATH when auto-detection is unavailable/wrong.
            // Only ever tightens the existing POWER_TARGET_SAFETY_W
            // trip, never loosens it.
            let pd_ceiling_w = psu_override_max_w
                .unwrap_or_else(|| detect_pd_ceiling_w(last_bus_v));
            let effective_safety_w = POWER_TARGET_SAFETY_W.min(pd_ceiling_w - PD_CEILING_MARGIN_W);
            if pd_ceiling_w.is_finite()
                && last_pd_ceiling_logged_w != Some(pd_ceiling_w)
                && pd_ceiling_w - PD_CEILING_MARGIN_W < POWER_TARGET_SAFETY_W
            {
                eprintln!(
                    "[nano3s] PSU: bus={last_bus_v:.2}V -> detected contract ceiling={pd_ceiling_w:.0}W (below the {POWER_TARGET_SAFETY_W:.0}W design ceiling -- capping power-target safety trip to {effective_safety_w:.0}W)"
                );
                last_pd_ceiling_logged_w = Some(pd_ceiling_w);
            }

            // Unconditional PD-ceiling hard trip -- fires even with no
            // power target configured (manual Live Tuning only), since a
            // weak PSU is a hardware safety concern independent of
            // whether the power-target loop below is in use. When a
            // target IS set, that loop's own check against
            // effective_safety_w already covers this tick, so this only
            // acts when power_target_w is None to avoid double-stepping.
            // Also skipped while autotune owns voltage -- its own block
            // below applies the same effective_safety_w check directly
            // via IPC, and this one writes voltage through a different
            // path (write_tuning_command's control-file round-trip)
            // that would otherwise race it.
            if power_target_w.is_none() && autotune_hashrate_target_ths.is_none() && power_w > effective_safety_w {
                let cur_mv = st.voltage_mv as i32;
                let mut new_mv = cur_mv - POWER_TARGET_STEP_MV;
                if new_mv == POWER_TARGET_AVOID_MV {
                    new_mv -= POWER_TARGET_STEP_MV;
                }
                new_mv = new_mv.clamp(POWER_TARGET_MIN_MV, POWER_TARGET_MAX_MV);
                if new_mv != cur_mv {
                    eprintln!(
                        "[nano3s] PSU safety trip: power={power_w:.1}W exceeds ceiling={effective_safety_w:.1}W (no power-target configured) cur={cur_mv}mV -> {new_mv}mV"
                    );
                    if let Err(e) = write_tuning_command(None, Some(new_mv as u32), None, None) {
                        eprintln!("[nano3s] PSU safety trip: failed to write tuning command: {e}");
                    }
                }
            }

            if let Some(target_w) = power_target_w {
                let cur_mv = st.voltage_mv as i32;
                let now = std::time::Instant::now();

                let step = if power_w > effective_safety_w {
                    // Hard safety trip -- always allowed, ignores the
                    // interval gate.
                    Some(-POWER_TARGET_STEP_MV)
                } else if now >= next_power_check {
                    if power_w < target_w - POWER_TARGET_DEADBAND_W {
                        Some(POWER_TARGET_STEP_MV)
                    } else if power_w > target_w + POWER_TARGET_DEADBAND_W {
                        Some(-POWER_TARGET_STEP_MV)
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some(step) = step {
                    let mut new_mv = cur_mv + step;
                    if new_mv == POWER_TARGET_AVOID_MV {
                        new_mv += step;
                    }
                    new_mv = new_mv.clamp(POWER_TARGET_MIN_MV, POWER_TARGET_MAX_MV);

                    if new_mv != cur_mv {
                        eprintln!(
                            "[nano3s] power-target: power={power_w:.1}W target={target_w:.1}W cur={cur_mv}mV -> {new_mv}mV"
                        );
                        if let Err(e) = write_tuning_command(None, Some(new_mv as u32), None, None) {
                            eprintln!("[nano3s] power-target: failed to write tuning command: {e}");
                        }
                    }
                    next_power_check = now + POWER_TARGET_CHECK_INTERVAL;
                }
            }

            // Temp-target PLL frequency auto-throttle -- see
            // TEMP_TARGET_DEADBAND_C's doc comment. Composes with the PSU
            // frequency-ceiling trip just below via a single combined
            // apply (see that block's doc comment for why) instead of
            // calling nano3s_ipc_set_mode() directly here. Deliberately
            // does NOT update temp_throttle_base_freq -- only a
            // dashboard/API-commanded frequency (the `tune:` arm above)
            // moves that ceiling.
            let mut temp_candidate: Option<[u32; 4]> = None;
            if let Some(target_c) = temp_target_c {
                let temp_max = st.temp_max as f64;
                if temp_max > 0.0 {
                    let step_mhz = if temp_max >= TEMP_TARGET_EMERGENCY_C {
                        // Hard safety trip -- always allowed, ignores the
                        // dead-band.
                        Some(-TEMP_TARGET_EMERGENCY_STEP_MHZ)
                    } else if temp_max > target_c + TEMP_TARGET_DEADBAND_C {
                        Some(-TEMP_TARGET_STEP_MHZ)
                    } else if temp_max < target_c - TEMP_TARGET_DEADBAND_C {
                        Some(TEMP_TARGET_STEP_MHZ)
                    } else {
                        None
                    };

                    if let Some(step_mhz) = step_mhz {
                        let mut new_freq = last_applied_pll_freq;
                        for i in 0..4 {
                            let candidate = new_freq[i] as i32 + step_mhz;
                            // Respect psu_ceiling_freq too, not just
                            // temp_throttle_base_freq -- live-verified
                            // 2026-09-16 that without this, this recovery
                            // step fights the PSU trip below every tick
                            // (each one unaware of the other's state),
                            // thrashing frequency up and down instead of
                            // settling. Recovering above the PSU ceiling
                            // is only possible once psu_ceiling_freq
                            // itself has recovered that far (see that
                            // block's own stepping).
                            let ceiling = temp_throttle_base_freq[i].min(psu_ceiling_freq[i]) as i32;
                            new_freq[i] = candidate.clamp(TEMP_TARGET_MIN_MHZ as i32, ceiling) as u32;
                        }
                        if new_freq != last_applied_pll_freq {
                            eprintln!(
                                "[nano3s] temp-target: temp_max={temp_max:.1}C target={target_c:.1}C freq={last_applied_pll_freq:?} -> {new_freq:?}"
                            );
                            temp_candidate = Some(new_freq);
                        }
                    }
                }
            }

            // PSU power-ceiling PLL frequency floor-extension -- once the
            // power-target safety trip's voltage stepping above has
            // bottomed out at POWER_TARGET_MIN_MV, voltage alone can no
            // longer bring power under effective_safety_w. Steps
            // frequency down the same way the temp-target throttle does
            // above (same step size/floor, for consistency), tracked in
            // its own psu_ceiling_freq. The temp-target block above
            // clamps its own recovery to `.min(psu_ceiling_freq)`, so it
            // can only climb back up as fast as this ceiling itself
            // recovers -- live-verified 2026-09-16 that without that
            // cross-reference, the two throttles fight every tick
            // (temp-throttle recovering toward temp_throttle_base_freq
            // with no visibility into why PSU just clamped down),
            // thrashing frequency instead of settling.
            let voltage_at_floor = (st.voltage_mv as i32) <= POWER_TARGET_MIN_MV;
            let psu_freq_now = std::time::Instant::now();
            if psu_freq_now >= next_psu_freq_check {
                if voltage_at_floor && power_w > effective_safety_w {
                    for i in 0..4 {
                        let candidate = psu_ceiling_freq[i] as i32 - TEMP_TARGET_STEP_MHZ;
                        psu_ceiling_freq[i] =
                            candidate.clamp(TEMP_TARGET_MIN_MHZ as i32, temp_throttle_base_freq[i] as i32) as u32;
                    }
                    next_psu_freq_check = psu_freq_now + PSU_FREQ_CHECK_INTERVAL;
                } else if power_w < effective_safety_w - POWER_TARGET_DEADBAND_W {
                    for i in 0..4 {
                        let candidate = psu_ceiling_freq[i] as i32 + TEMP_TARGET_STEP_MHZ;
                        psu_ceiling_freq[i] =
                            candidate.clamp(TEMP_TARGET_MIN_MHZ as i32, temp_throttle_base_freq[i] as i32) as u32;
                    }
                    next_psu_freq_check = psu_freq_now + PSU_FREQ_CHECK_INTERVAL;
                }
            }
            let mut psu_candidate: Option<[u32; 4]> = None;
            {
                let mut clamped = last_applied_pll_freq;
                for i in 0..4 {
                    clamped[i] = clamped[i].min(psu_ceiling_freq[i]);
                }
                if clamped != last_applied_pll_freq {
                    eprintln!(
                        "[nano3s] PSU freq-ceiling: power={power_w:.1}W ceiling={effective_safety_w:.1}W freq={last_applied_pll_freq:?} -> {clamped:?}"
                    );
                    psu_candidate = Some(clamped);
                }
            }

            // Hashrate-mode autotune -- see AUTOTUNE_LEVEL_STEP's doc
            // comment for the full search design. Mutually exclusive
            // with power-target/temp-target (both force-disabled when
            // this is enabled -- see the autotune_hashrate: match arm,
            // and manual tune:/power_target:/temp_target: commands
            // disable this in turn), but still respects the PSU
            // frequency ceiling via the combined apply below, and its
            // own hard safety checks (the device's effective power
            // ceiling, and this level's own interpolated temp limit)
            // always override its search direction.
            let mut autotune_candidate: Option<[u32; 4]> = None;
            if let Some(target_ths) = autotune_hashrate_target_ths {
                let (_, _, limit_c) = level_to_freq_voltage_limit(autotune_level);
                let temp_max = st.temp_max as f64;
                let now = std::time::Instant::now();

                let forced_down = if now < next_autotune_forced_check {
                    false
                } else if power_w > effective_safety_w {
                    autotune_level = (autotune_level - AUTOTUNE_LEVEL_STEP).max(0.0);
                    autotune_log(format!(
                        "[nano3s] autotune: power={power_w:.1}W exceeds {effective_safety_w:.1}W ceiling -- level -> {autotune_level:.2}"
                    ));
                    true
                } else if temp_max > 0.0 && temp_max >= limit_c {
                    autotune_level = (autotune_level - AUTOTUNE_LEVEL_STEP).max(0.0);
                    autotune_log(format!(
                        "[nano3s] autotune: temp_max={temp_max:.1}C exceeds this level's {limit_c:.1}C limit -- level -> {autotune_level:.2}"
                    ));
                    true
                } else {
                    false
                };

                if forced_down {
                    next_autotune_check = now + AUTOTUNE_CHECK_INTERVAL;
                    next_autotune_forced_check = now + AUTOTUNE_FORCED_STEP_COOLDOWN;
                    persist_autotune_level(autotune_level);
                } else if now >= next_autotune_check {
                    let current_ths = st.ghsmm as f64 / 1000.0;
                    if current_ths < target_ths - AUTOTUNE_HASHRATE_DEADBAND_THS {
                        autotune_level = (autotune_level + AUTOTUNE_LEVEL_STEP).min(AUTOTUNE_LEVEL_MAX);
                        autotune_over_ticks = 0;
                        autotune_log(format!(
                            "[nano3s] autotune: hashrate={current_ths:.2}TH/s under target={target_ths:.2}TH/s -- level -> {autotune_level:.2}"
                        ));
                        persist_autotune_level(autotune_level);
                    } else if current_ths > target_ths + AUTOTUNE_HASHRATE_DEADBAND_ABOVE_THS {
                        autotune_over_ticks += 1;
                        if autotune_over_ticks >= AUTOTUNE_HASHRATE_DOWN_CONFIRM_TICKS {
                            autotune_level = (autotune_level - AUTOTUNE_LEVEL_STEP).max(0.0);
                            autotune_over_ticks = 0;
                            autotune_log(format!(
                                "[nano3s] autotune: hashrate={current_ths:.2}TH/s comfortably over target={target_ths:.2}TH/s for {AUTOTUNE_HASHRATE_DOWN_CONFIRM_TICKS} ticks -- level -> {autotune_level:.2}"
                            ));
                            persist_autotune_level(autotune_level);
                        }
                    } else {
                        autotune_over_ticks = 0;
                    }
                    next_autotune_check = now + AUTOTUNE_CHECK_INTERVAL;
                }

                let (mut new_freq, new_volt, _) = level_to_freq_voltage_limit(autotune_level);
                // Clamp against psu_ceiling_freq directly rather than
                // relying on the fold below to catch it via
                // psu_candidate -- psu_candidate only fires (Some) when
                // it differs from last_applied_pll_freq, so if autotune
                // jumps straight past a ceiling that last_applied_pll_freq
                // hadn't reached yet, psu_candidate would stay None and
                // silently fail to constrain it.
                for i in 0..4 {
                    new_freq[i] = new_freq[i].min(psu_ceiling_freq[i]);
                }
                if new_freq != last_applied_pll_freq {
                    autotune_candidate = Some(new_freq);
                }
                let new_mv = new_volt as i32;
                if Some(new_mv) != last_applied_voltage_mv {
                    if is_voltage_decrease(last_applied_voltage_mv, new_mv) {
                        // Frequency first, voltage once it has settled --
                        // applied by the pending-voltage block below.
                        if pending_voltage_down.map(|(mv, _)| mv) != Some(new_mv) {
                            pending_voltage_down = Some((new_mv, std::time::Instant::now()));
                        }
                    } else {
                        pending_voltage_down = None;
                        let rc = unsafe { nano3s_ipc_set_voltage_raw(new_mv) };
                        if rc != 0 {
                            autotune_log("[nano3s] autotune: nano3s_ipc_set_voltage_raw failed".to_string());
                        } else {
                            last_applied_voltage_mv = Some(new_mv);
                        }
                    }
                }
            }

            // Combined apply -- elementwise min of whichever candidate(s)
            // fired this tick (a throttle that didn't fire this tick
            // contributes no constraint here, since its own state --
            // temp_throttle_base_freq / psu_ceiling_freq -- already
            // carries forward independently for next tick).
            let combined = [temp_candidate, psu_candidate, autotune_candidate]
                .into_iter()
                .flatten()
                .fold(None::<[u32; 4]>, |acc, cand| {
                    Some(match acc {
                        Some(mut m) => {
                            for i in 0..4 {
                                m[i] = m[i].min(cand[i]);
                            }
                            m
                        }
                        None => cand,
                    })
                });
            if let Some(new_freq) = combined
                && new_freq != last_applied_pll_freq
            {
                let rc = unsafe { nano3s_ipc_set_mode(new_freq.as_ptr(), 0) };
                if rc != 0 {
                    eprintln!("[nano3s] frequency-throttle: nano3s_ipc_set_mode failed");
                } else {
                    last_applied_pll_freq = new_freq;
                }
            }

            // Deferred voltage decrease -- see is_voltage_decrease()'s doc
            // comment. Applied once every chip's read-back PLL frequency
            // has ramped down to the commanded one, or after
            // VOLTAGE_DOWN_SETTLE_TIMEOUT as a fallback.
            if let Some((mv, since)) = pending_voltage_down {
                let settled = pll_settled_at_or_below(&st, &last_applied_pll_freq);
                let timed_out = since.elapsed() >= VOLTAGE_DOWN_SETTLE_TIMEOUT;
                if settled || timed_out {
                    let rc = unsafe { nano3s_ipc_set_voltage_raw(mv) };
                    if rc != 0 {
                        eprintln!("[nano3s] deferred voltage decrease: nano3s_ipc_set_voltage_raw failed");
                    } else {
                        last_applied_voltage_mv = Some(mv);
                        pending_voltage_down = None;
                        eprintln!(
                            "[nano3s] voltage -> {mv}mV after frequency settled{}",
                            if settled { "" } else { " (timeout fallback)" }
                        );
                    }
                }
            }

            // Publish telemetry to the REST API's board registry. Modeled
            // as one HashThread == one ThreadTelemetry entry (the whole
            // 12-chip chain is a single HashThread).
            telemetry_tx.send_modify(|t| {
                t.threads = vec![ThreadTelemetry {
                    name: "chain".into(),
                    hashrate: (st.ghsmm as u64).saturating_mul(1_000_000_000),
                    is_active: current_task.is_some() && st.paused == 0,
                }];
                t.temperatures = vec![
                    TemperatureSensor {
                        name: "asic".into(),
                        temperature: if st.temp_avg > 0.0 {
                            Some(Temperature::from_celsius(st.temp_avg))
                        } else {
                            None
                        },
                    },
                    TemperatureSensor {
                        name: "outlet".into(),
                        temperature: read_outlet_temp_c()
                            .map(|c| Temperature::from_celsius(c as f32)),
                    },
                ];
                t.powers = vec![
                    PowerMeasurement {
                        name: "core".into(),
                        voltage_v: Some(st.voltage_mv as f32 / 1000.0),
                        current_a: if last_current_a > 0.0 {
                            Some(last_current_a as f32)
                        } else {
                            None
                        },
                        power_w: if last_power_w > 0.0 {
                            Some(last_power_w as f32)
                        } else {
                            None
                        },
                    },
                    // Real USB-C PD input rail (INA226 bus voltage) --
                    // distinct from "core" above, whose voltage_v is the
                    // ASIC core rail (~3.5V) despite sharing the same
                    // INA226 current/power reading. See
                    // pd_ceiling_w_for_voltage's doc comment for how this
                    // voltage is used to classify the PD contract.
                    PowerMeasurement {
                        name: "input".into(),
                        voltage_v: if last_bus_v > 0.0 { Some(last_bus_v as f32) } else { None },
                        current_a: if last_current_a > 0.0 {
                            Some(last_current_a as f32)
                        } else {
                            None
                        },
                        power_w: if last_power_w > 0.0 {
                            Some(last_power_w as f32)
                        } else {
                            None
                        },
                    },
                ];
                t.fans = read_fan_status().into_iter().collect();
            });

            // Full per-chip + chain-wide detail snapshot for the
            // dashboard's Info page (GET /nano3s-detail).
            let (shares_accepted, shares_rejected) =
                crate::job_source::stratum_v1::share_accept_reject_counts();
            let chips: Vec<Nano3sChipDetail> = (0..st.chip_count as usize)
                .filter(|&i| i < NANO3S_STATUS_MAX_CHIPS)
                .map(|i| {
                    let c = &st.chips[i];
                    Nano3sChipDetail {
                        chip: i as u8,
                        temp_c: c.temp_c,
                        volt_mv: c.volt_mv,
                        pll_cnt: c.pll_cnt,
                        pll_freq: c.pll_freq,
                        nonce_timeout: c.nonce_timeout,
                        nonce_heartbeat: c.nonce_heartbeat,
                        nonce_data: c.nonce_data,
                        ghsspd: c.ghsspd,
                        spd_dh: c.spd_dh,
                    }
                })
                .collect();
            let detail = Nano3sDetail {
                ipc_connected: ipc_ok,
                paused: st.paused != 0,
                asics_total: st.asics_total,
                ghsmm: st.ghsmm,
                ghsspd: st.ghsspd,
                spd_dh: st.spd_dh,
                temp_avg: st.temp_avg,
                temp_max: st.temp_max,
                pll_freq_commanded: st.pll_freq,
                voltage_mv_commanded: st.voltage_mv,
                err_crc: st.err_crc,
                nonce_read_err: st.nonce_read_err,
                nonce_bad_len: st.nonce_bad_len,
                nonce_overflow: st.nonce_overflow,
                regread_err: st.regread_err,
                chips,
                ina_bus_v: last_bus_v,
                ina_current_a: last_current_a,
                ina_power_w: last_power_w,
                shares_found,
                shares_accepted,
                shares_rejected,
                difficulty: current_difficulty,
                job_id: current_job_id,
                best_share_diff: *BEST_SHARE_DIFF.lock().unwrap_or_else(|e| e.into_inner()),
            };
            if let Ok(mut d) = NANO3S_DETAIL.lock() {
                *d = Some(detail);
            }
        }
        write_live_status(ipc_ok, current_job_id, shares_found, is_idle, &st, last_power_w, current_difficulty);

        {
            let ov = *LED_OVERRIDE.lock().unwrap_or_else(|e| e.into_inner());
            anim.sync_effect(ov.effect);
            match ov.effect {
                LedEffect::Auto => {
                    led.set_all(if !ipc_ok {
                        led_color::FAULT
                    } else if is_idle || manual_pause {
                        led_color::IDLE
                    } else if current_task.is_some() {
                        led_color::HASHING
                    } else {
                        led_color::INITIALIZING
                    });
                }
                LedEffect::Off => led.off(),
                LedEffect::Solid => led.set_all(scale_color(ov.color, ov.brightness as f32 / 255.0)),
                _ => led.set(anim.frame(ov)),
            }
        }

        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod vf_order_tests {
    use super::*;

    fn status_with(freqs: &[[u16; 4]]) -> Nano3sStatus {
        let mut st = Nano3sStatus::default();
        st.chip_count = freqs.len() as u8;
        for (i, f) in freqs.iter().enumerate() {
            st.chips[i].pll_freq = *f;
        }
        st
    }

    #[test]
    fn voltage_decrease_only_when_lower_than_known_current() {
        assert!(is_voltage_decrease(Some(3704), 3496));
        assert!(!is_voltage_decrease(Some(3496), 3704));
        assert!(!is_voltage_decrease(Some(3496), 3496));
        // Nothing applied yet: never deferred.
        assert!(!is_voltage_decrease(None, 3392));
    }

    #[test]
    fn settled_requires_every_chip_at_or_below_commanded() {
        let cmd = [380, 400, 420, 440];
        // Read-back rounds up by ~1.5MHz -- still settled.
        assert!(pll_settled_at_or_below(&status_with(&[[381, 400, 420, 441]; 12]), &cmd));
        // One chip still on the old, higher clock.
        let mut chips = [[381u16, 400, 420, 441]; 12];
        chips[7] = [400, 420, 440, 460];
        assert!(!pll_settled_at_or_below(&status_with(&chips), &cmd));
        // No chips reported: not settled (timeout fallback handles it).
        assert!(!pll_settled_at_or_below(&status_with(&[]), &cmd));
    }

    #[test]
    fn pd_source_capability_decoding_matches_live_charger() {
        // Values read live 2026-12-01 from a 100W 20V charger.
        assert_eq!(pd_src_cap_watts(0xb2, 20.0), Some(100.0)); // 20V @ 5.0A
        assert_eq!(pd_src_cap_watts(0x9e, 15.0), Some(45.0)); // 15V @ 3.0A
        assert_eq!(pd_src_cap_watts(0x00, 28.0), None); // not offered
        assert_eq!(pd_src_cap_watts(0x80, 20.0), None); // offered, 0mA
        // A 65W 20V charger (3.25A -> 0xa0 rounds to 3.2A) is no longer
        // mistaken for 100W.
        assert_eq!(pd_src_cap_watts(0xa0, 20.0), Some(64.0));
    }

    #[test]
    fn dynamic_extranonce2_coinbase_and_share_construction() {
        // Ported from IxTechCrypto/mujina.
        let (tx, _rx) = mpsc::channel(1);
        let cases: &[(u8, u32, u32, &[u8])] = &[
            // (en2_size, nonce2, en2_high, expected_en2_bytes)
            (3, 0x123456, 0, &[0x56, 0x34, 0x12]),
            (4, 0x12345678, 0, &[0x78, 0x56, 0x34, 0x12]),
            (6, 0x12345678, 0x00000001, &[0x78, 0x56, 0x34, 0x12, 0x01, 0x00]),
            (8, 0x12345678, 0x9abcdef0, &[0x78, 0x56, 0x34, 0x12, 0xf0, 0xde, 0xbc, 0x9a]),
        ];
        for &(en2_size, nonce2, en2_high, exp_bytes) in cases {
            let ctx = JobContext {
                version_base: bitcoin::block::Version::from_consensus(0x20000000),
                prev_blockhash: bitcoin::BlockHash::all_zeros(),
                bits: bitcoin::pow::CompactTarget::from_consensus(0x180222f9),
                coinbase1: vec![0x11; 42],
                coinbase2: vec![0x22; 42],
                extranonce1: vec![0xaa, 0xbb, 0xcc, 0xdd],
                en2_size,
                en2_high,
                merkle_branches: vec![bitcoin::TxMerkleNode::all_zeros()],
                ntime: 1700000000,
                share_target: bitcoin::pow::Target::MAX,
                share_tx: tx.clone(),
                vmask_candidates: [0x20000000; 8],
            };
            // The merkle root must hash a coinbase with exactly en2_size
            // extranonce2 bytes: compare against a hand-built coinbase.
            let mut cb = vec![0x11u8; 42];
            cb.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd]);
            cb.extend_from_slice(exp_bytes);
            cb.extend_from_slice(&[0x22u8; 42]);
            let leaf = sha256d::Hash::hash(&cb).to_byte_array();
            let mut combined = [0u8; 64];
            combined[..32].copy_from_slice(&leaf);
            let want = sha256d::Hash::hash(&combined).to_byte_array();
            assert_eq!(
                compute_merkle_root_for_nonce2(&ctx, nonce2).to_byte_array(),
                want,
                "merkle root mismatch for en2_size={en2_size}"
            );

            let (share, _passed) = verify_and_build_share(&ctx, nonce2, 0x99999999, 0);
            let share_en2 = share.extranonce2.expect("share must have extranonce2");
            assert_eq!(share_en2.size(), en2_size, "extranonce2 size mismatch");
            assert_eq!(Vec::<u8>::from(share_en2), exp_bytes, "serialized bytes mismatch");
        }
    }
}
