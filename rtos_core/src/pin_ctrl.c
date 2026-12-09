/*
 * GPIO control for this board's control-board relay outputs (RO0-RO3)
 * and the ASIC chain reset line, via the RT-Smart /dev/gpio character
 * device.
 */

#include <stdint.h>
#include <fcntl.h>
#include <unistd.h>
#include <sys/ioctl.h>
#include "pin_ctrl.h"

/* ioctl command numbers: 'G'-magic ioctls on /dev/gpio, each taking a
 * {pin, value} pair. */
#define KD_IOCTL_SET_OUTPUT  _IOW('G', 0, int)
#define KD_IOCTL_SET_INPUT   _IOW('G', 1, int)
#define KD_IOCTL_WRITE_LOW   _IOW('G', 4, int)
#define KD_IOCTL_WRITE_HIGH  _IOW('G', 5, int)
#define KD_IOCTL_READ_VALUE  _IOW('G', 12, int)

typedef struct {
        unsigned short pin;
        unsigned short value;
} gpio_ioctl_arg_t;

#if BOARD_HAS_CONFIG_WORK_RELAY
/* Control-board relay outputs (RO0-RO3), by GPIO number (Nano3s). */
static const int relay_pins[4] = { 2, 3, 4, 5 };
#endif

static int gpio_dev_fd = -1;

void gpio_init(uint8_t cnt)
{
        /* Idempotent: /dev/gpio is opened once and the fd kept. Repeated
         * calls (the early reset-assert in main() plus each stage's own
         * bring-up) must not reopen and leak the previous descriptor. */
        if (gpio_dev_fd < 0)
                gpio_dev_fd = open("/dev/gpio", O_RDWR);
        if (gpio_dev_fd < 0) {
                return;
        }

#if BOARD_HAS_CONFIG_WORK_RELAY
        gpio_ioctl_arg_t arg;
        for (int i = 0; i < cnt; i++) {
                arg.pin = relay_pins[i];
                ioctl(gpio_dev_fd, KD_IOCTL_SET_OUTPUT, &arg);
        }
#else
        /* Avalon Q: no control-board relay. The chain reset (GPIO2) is set up
         * separately by gpio_asic_rst_init(). TODO(avalon-q): if the 10-string
         * chain needs other GPIOs configured here, add them. */
        (void)cnt;
#endif
}

void gpio_set_value(uint8_t m, uint8_t value)
{
#if BOARD_HAS_CONFIG_WORK_RELAY
        gpio_ioctl_arg_t arg;
        arg.pin = relay_pins[m];
        ioctl(gpio_dev_fd, value ? KD_IOCTL_WRITE_HIGH : KD_IOCTL_WRITE_LOW, &arg);
#else
        (void)m;
        (void)value;
#endif
}

int gpio_asic_rst_init(void)
{
        gpio_ioctl_arg_t arg;

        if (gpio_dev_fd < 0)
                return -1;

        arg.pin = ASIC_RST_PIN;
        return ioctl(gpio_dev_fd, KD_IOCTL_SET_OUTPUT, &arg);
}

void gpio_asic_rst_assert(void)
{
        gpio_ioctl_arg_t arg;

        arg.pin = ASIC_RST_PIN;
        ioctl(gpio_dev_fd, KD_IOCTL_WRITE_HIGH, &arg);
}

void gpio_asic_rst_deassert(void)
{
        gpio_ioctl_arg_t arg;

        arg.pin = ASIC_RST_PIN;
        ioctl(gpio_dev_fd, KD_IOCTL_WRITE_LOW, &arg);
}

int gpio_read_pin(uint16_t pin)
{
        gpio_ioctl_arg_t arg;
        int rc;

        if (gpio_dev_fd < 0)
                return -1;

        arg.pin = pin;
        arg.value = 0xffff; /* sentinel to detect if the driver leaves it untouched */
        rc = ioctl(gpio_dev_fd, KD_IOCTL_READ_VALUE, &arg);
        if (rc < 0)
                return -1;
        return arg.value;
}
