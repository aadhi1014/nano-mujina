/*
 * A3197S PLL programming: MHz<->register-encoding table lookups, the
 * blocking one-second-per-step ramp, and a3197s_pll_apply() (formerly
 * asic_set_miner_pll()) -- the PLL0-3 register write sequence bracketed
 * by the SmartSpeed SS_CTRL PRE/MID/COMMIT handshake (see
 * asic_smartspeed.c's a3197s_smartspeed_set_ctrl()). Since 2026-12-01
 * the sequence follows Canaan's open-source reference driver exactly
 * (lock checks, clock-mux divider, ROLLTIME position) -- see
 * a3197s_pll_apply()'s doc comment.
 */

#include <stdint.h>
#include <stdio.h>
#include "util.h"
#include "pll_cpm_table.h"
#include "asic_engine.h"
#include "asic_internal.h"

a3197s_pll_state_t g_pll_state;

static uint32_t get_cpm_pll(uint32_t freq)
{
	uint32_t i;
	for (i = 0; i < PLL_TABLE_ROWS; i++)
	{
		if (freq <= cpm_table[i][0])
			return cpm_table[i][1];
	}

	return 0;
}

uint32_t get_cpm_freq(uint32_t pll)
{
	uint32_t i, freq = 0;

	pll = (pll & 0x9fffffff) | 1;
	for (i = 0; i < PLL_TABLE_ROWS; i++)
	{
		if (pll == cpm_table[i][1])
		{
			return cpm_table[i][0];
		}
	}

	return 0;
}

/* Sets g_pll_state.set_pll[miner_id][0][0..3] and applies it via
 * a3197s_pll_apply(), which broadcasts to the whole chain. */
void asic_apply_pll_freq(uint8_t miner_id, const uint32_t pll_freq[4])
{
	int k;

	for (k = 0; k < 4; k++)
		g_pll_state.set_pll[miner_id][0][k] = (uint16_t)pll_freq[k];

	a3197s_pll_apply(miner_id, 0);
}

/* Blocking PLL ramp across all 4 domains independently: each step moves
 * every domain at most PLL_RAMP_STEP_MHZ toward its own target, applies
 * the result via asic_apply_pll_freq(), and waits one second -- the same
 * 10MHz/s pacing as Canaan's reference V/F loop (MODE_FREQ_STEP=10,
 * MODE_STEP_TICK_MS=1000). Returns once every domain equals its target
 * exactly; does nothing if they already match. */
#define PLL_RAMP_STEP_MHZ 10

void asic_ramp_pll_freq(uint8_t miner_id, const uint32_t init_freq[4], const uint32_t target_freq[4])
{
	uint32_t cur[4];
	int k, moving;

	for (k = 0; k < 4; k++)
		cur[k] = init_freq[k];

	do {
		moving = 0;
		for (k = 0; k < 4; k++) {
			if (cur[k] < target_freq[k]) {
				uint32_t d = target_freq[k] - cur[k];

				cur[k] += d > PLL_RAMP_STEP_MHZ ? PLL_RAMP_STEP_MHZ : d;
				moving = 1;
			} else if (cur[k] > target_freq[k]) {
				uint32_t d = cur[k] - target_freq[k];

				cur[k] -= d > PLL_RAMP_STEP_MHZ ? PLL_RAMP_STEP_MHZ : d;
				moving = 1;
			}
		}
		if (moving) {
			asic_apply_pll_freq(miner_id, cur);
			delay_ms(1000);
		}
	} while (moving);
}

/* Clock-mux word (REG_PLL_COMMIT, 0x303c) for a given PLL0 frequency:
 * DEFAULT_PLL_COMMIT with its divider-mode field (bits 21-24) set by
 * frequency band. Matches Canaan's reference driver (canaan_sdk_for_linux
 * hal/asic/a3197s/a3197s_pll_seq.c, calc_mux_div_mode()/mux_word()).
 * Below 400MHz this equals DEFAULT_PLL_COMMIT (mode 4) exactly, so
 * behavior at LOW/MED is unchanged; 400MHz+ previously stayed at mode 4. */
static uint32_t pll_mux_word(uint32_t freq)
{
	uint32_t div_mode;

	if (freq < 400)
		div_mode = 4;
	else if (freq < 600)
		div_mode = 6;
	else if (freq < 800)
		div_mode = 8;
	else
		div_mode = 10;

	return (DEFAULT_PLL_COMMIT & ~(0x0Fu << 21)) | (div_mode << 21);
}

/* PLL lock check, per Canaan's reference pll_lock_check(): after an
 * SS_CTRL global-PLL switch, wait 5ms then read the per-PLL core count
 * register (REG_SS_CORE_DIST, 0x420, one byte per PLL) from chip 0 and
 * confirm every core moved. Like the reference, a mismatch is logged
 * and counted, not acted on. Leaves the broadcast chip select in place
 * for the caller. */
uint32_t g_pll_lock_fail_count;
static FILE *g_pll_lock_fp;
static uint32_t g_pll_lock_log_lines;
#define PLL_LOCK_LOG_PATH "/sharefs/pll_lock.log"
#define PLL_LOCK_LOG_MAX_LINES 200

static void pll_lock_check(uint8_t miner_id, const char *pll, uint32_t want)
{
	uint32_t cnt;

	delay_ms(PLL_LOCK_SETTLE_MS);
	a3197s_select_chip(miner_id, 0);
	cnt = a3197s_get_reg(miner_id, REG_SS_CORE_DIST);
	a3197s_select_chip(miner_id, CHIP_ADDR_BROADCAST);

	if (cnt == want)
		return;

	g_pll_lock_fail_count++;
	if (!g_pll_lock_fp)
		g_pll_lock_fp = fopen(PLL_LOCK_LOG_PATH, "a");
	if (g_pll_lock_fp && g_pll_lock_log_lines < PLL_LOCK_LOG_MAX_LINES) {
		fprintf(g_pll_lock_fp,
			"board %u: %s did not lock (core count 0x%08x, expected 0x%08x), fail #%u\n",
			miner_id, pll, cnt, want, g_pll_lock_fail_count);
		fflush(g_pll_lock_fp);
		g_pll_lock_log_lines++;
	}
}

/* One broadcast PLL step, in the exact order of Canaan's reference
 * a3197s_set_pll_seq() (pll0_update=1 path, the runtime/work-mode path):
 *   1. SS_CTRL glbset=1 (all cores onto PLL0), lock check
 *   2. PLL1-3 + ROLLTIME
 *   3. SS_CTRL glbset=2 (all cores onto PLL1), lock check
 *   4. mux to PLL1's band (+bit 4) while PLL0 is rewritten, then mux to
 *      PLL0's band
 *   5. SS_CTRL SmartSpeed enable, glbset=2
 * SS_CTRL_RAMP_PRE/MID/COMMIT decode exactly to the reference's
 * spdlow=1/spdhigh=4/ss_sel=1/pll_select=2 configuration. */
void a3197s_pll_apply(uint8_t miner_id, uint16_t asic_id)
{
	uint32_t tmp32;
	uint32_t freq0, freq1, freq2, freq3;
	uint16_t chip_select_id;

	(void)asic_id;
	chip_select_id = asic_get_chip_select();

	freq0 = g_pll_state.set_pll[miner_id][0][0];
	freq1 = g_pll_state.set_pll[miner_id][0][1];
	freq2 = g_pll_state.set_pll[miner_id][0][2];
	freq3 = g_pll_state.set_pll[miner_id][0][3];

	a3197s_select_chip(miner_id, CHIP_ADDR_BROADCAST);

	/* 1. All cores onto PLL0. */
	a3197s_smartspeed_set_ctrl(miner_id, SS_CTRL_RAMP_PRE);
	pll_lock_check(miner_id, "PLL0", A3197S_CORE_COUNT);

	/* 2. Retune PLL1-3 (no cores on them now). */
	tmp32 = get_cpm_pll(freq1);
	a3197s_set_reg(miner_id, REG_PLL1_FREQ, tmp32);
	tmp32 = get_cpm_pll(freq2);
	a3197s_set_reg(miner_id, REG_PLL2_FREQ, tmp32);
	tmp32 = get_cpm_pll(freq3);
	a3197s_set_reg(miner_id, REG_PLL3_FREQ, tmp32);
	tmp32 = ROLLTIME_TIMEOUT_CONST / freq3;
	a3197s_set_reg(miner_id, REG_ROLLTIME, tmp32);
	delay_ms(1);

	/* 3. All cores onto PLL1. */
	a3197s_smartspeed_set_ctrl(miner_id, SS_CTRL_RAMP_MID);
	pll_lock_check(miner_id, "PLL1", A3197S_CORE_COUNT << 8);

	/* 4. Retune PLL0 with the clock mux parked on PLL1's band. */
	a3197s_set_reg(miner_id, REG_PLL_COMMIT, pll_mux_word(freq1) | (1u << 4));
	tmp32 = get_cpm_pll(freq0);
	a3197s_set_reg(miner_id, REG_PLL0_FREQ, tmp32);
	delay_ms(1);
	a3197s_set_reg(miner_id, REG_PLL_COMMIT, pll_mux_word(freq0));
	delay_ms(1);

	/* 5. Re-enable SmartSpeed. */
	a3197s_smartspeed_set_ctrl(miner_id, SS_CTRL_RAMP_COMMIT);

	/* Read-only diagnostic: logs the LOCK/LOCK_IP bits inside the PLLxL1
	 * registers just written, read back from chip 0 as a representative
	 * sample. Not used to gate anything. */
	if (g_lock_diag_fp && g_lock_diag_count < PLL_LOCK_DIAG_MAX_LINES) {
		uint32_t pll0_raw, pll1_raw, pll2_raw, pll3_raw;

		a3197s_select_chip(miner_id, 0);
		pll0_raw = a3197s_get_reg(miner_id, REG_PLL0_FREQ);
		pll1_raw = a3197s_get_reg(miner_id, REG_PLL1_FREQ);
		pll2_raw = a3197s_get_reg(miner_id, REG_PLL2_FREQ);
		pll3_raw = a3197s_get_reg(miner_id, REG_PLL3_FREQ);

		fprintf(g_lock_diag_fp,
			"PLL_LOCK_DIAG chip0 pll0=0x%08x(lock=%d,lock_ip=%d) "
			"pll1=0x%08x(lock=%d,lock_ip=%d) pll2=0x%08x(lock=%d,lock_ip=%d) "
			"pll3=0x%08x(lock=%d,lock_ip=%d)\n",
			pll0_raw, !!(pll0_raw & PLL_LOCK_MASK), !!(pll0_raw & PLL_LOCK_IP_MASK),
			pll1_raw, !!(pll1_raw & PLL_LOCK_MASK), !!(pll1_raw & PLL_LOCK_IP_MASK),
			pll2_raw, !!(pll2_raw & PLL_LOCK_MASK), !!(pll2_raw & PLL_LOCK_IP_MASK),
			pll3_raw, !!(pll3_raw & PLL_LOCK_MASK), !!(pll3_raw & PLL_LOCK_IP_MASK));
		fflush(g_lock_diag_fp);
		g_lock_diag_count++;
	}

	a3197s_select_chip(miner_id, chip_select_id);
}

/* Periodic REG_ROLLTIME refresh, computed from freq3. Deliberately
 * separate from a3197s_pll_apply() so it doesn't also rewrite the
 * PLL0-3 dividers. */
void asic_refresh_rolltime(uint8_t miner_id, uint16_t freq3)
{
	uint16_t chip_select_id = asic_get_chip_select();
	uint32_t tmp32 = ROLLTIME_TIMEOUT_CONST / freq3;

	a3197s_select_chip(miner_id, CHIP_ADDR_BROADCAST);
	a3197s_set_reg(miner_id, REG_ROLLTIME, tmp32);
	a3197s_select_chip(miner_id, chip_select_id);
}
