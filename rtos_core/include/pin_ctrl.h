#ifndef PIN_CTRL_H
#define PIN_CTRL_H

#include <stdint.h>
#include "board_config.h"

void gpio_init(uint8_t cnt);
void gpio_set_value(uint8_t m, uint8_t value);

/* Control-board CONFIG/WORK relay. On the Nano3s a relay (GPIO2-5) switches the
 * ASIC UART between config and work mode. The Avalon Q has no such relay (pin 2
 * is the chain reset there), so these are no-ops on the Q until its 10-string
 * chain mode mechanism is characterised -- TODO(avalon-q). */
#if BOARD_HAS_CONFIG_WORK_RELAY
#define ENTER_CONFIG_MODE(i) do { gpio_set_value(i, 1); } while (0)
#define ENTER_WORK_MODE(i)   do { gpio_set_value(i, 0); } while (0)
#else
#define ENTER_CONFIG_MODE(i) do { (void)(i); } while (0)
#define ENTER_WORK_MODE(i)   do { (void)(i); } while (0)
#endif

/*
 * ASIC chain RST -- output, ACTIVE-HIGH (held LOW during normal operation,
 * chips running; HIGH = held in reset). The pin is board-specific:
 * Nano3s = GPIO31, Avalon Q = GPIO2. ASIC_RST_PIN comes from board_config.h.
 */

int gpio_asic_rst_init(void);
void gpio_asic_rst_assert(void);   /* HIGH -- hold chips in reset */
void gpio_asic_rst_deassert(void); /* LOW -- release, chips run */
int gpio_read_pin(uint16_t pin);   /* -1 on failure, else 0/1 */

/*
 * power_en (GPIO34) is controlled via /sys/class/gpio by the harness/
 * Linux side, not by this file.
 */

#endif
