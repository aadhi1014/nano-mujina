#ifndef BOARD_CONFIG_H
#define BOARD_CONFIG_H

/*
 * Board selection for the rtos_core A3197S driver.
 *
 * Define BOARD_AVALON_Q at build time (-DBOARD_AVALON_Q) to target the
 * Avalon Q (160-chip, mains-PSU flagship). Otherwise the Nano3s (12-chip,
 * USB-C PD) defaults apply.
 *
 * Hardware map for the Q was reverse-engineered + live-verified over SSH on a
 * stock unit (2026-12-02); see docs/AVALON_Q_HW.md. Both chips are the same
 * A3197S silicon; the SoC is the same K230(D). Only the board wiring differs.
 */

#if defined(BOARD_AVALON_Q)

/* ---- Avalon Q ---- */
#define BOARD_NAME "avalon-q"

/* ASIC chain reset: GPIO2 on the Q (live-verified: bank0 pin2 = output, driven
 * by the RT core, active-high, low = chains running). Nano3s uses GPIO31. */
#define ASIC_RST_PIN 2

/* ASIC chain UART: UART1 (IO40 TX / IO41 RX) -> /dev/uart1 = channel index 0
 * in uart_transport.c. Nano3s uses UART3 (/dev/uart3 = channel 2). */
#define ASIC_UART_CHANNEL 0

/* One logical chain of 160 A3197S (10 parallel strings of 16 in series). */
#define ASIC_CHIP_COUNT 160

/* Control-board CONFIG/WORK relay: the Q does NOT share the Nano3s relay pins
 * {2,3,4,5} -- pin 2 is the reset and pin 5 is UART2_TXD on the Q. The Q's
 * chain mode switching (if any, across its 10-string topology) is not yet
 * characterised. Leave the relay list empty until confirmed on hardware.
 * TODO(avalon-q): determine how the 10-string chain selects config/work mode. */
#define BOARD_HAS_CONFIG_WORK_RELAY 0

#else

/* ---- Avalon Nano3s (default) ---- */
#define BOARD_NAME "nano3s"
#define ASIC_RST_PIN 31
#define ASIC_UART_CHANNEL 2
#define ASIC_CHIP_COUNT 12
#define BOARD_HAS_CONFIG_WORK_RELAY 1

#endif /* BOARD_AVALON_Q */

#endif /* BOARD_CONFIG_H */
