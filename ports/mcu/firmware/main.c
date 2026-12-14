/* Single-shot, read-only bus test. Inspect esop_probe_result in a debugger.
 * No scheduler, no drive configuration and no periodic retransmission. */
#include "esop_mcu.h"
static const uint8_t mac[6] = { 0x02, 0xe5, 0x00, 0x00, 0x00, 0x01 };
volatile int32_t esop_probe_result;

#if defined(STM32H743xx)
#include "stm32h7xx_hal.h"

/* CMSIS startup expects a C runtime constructor walker. No heap or libc. */
typedef void (*init_fn)(void);
extern init_fn __preinit_array_start[], __preinit_array_end[];
extern init_fn __init_array_start[], __init_array_end[];
void __libc_init_array(void)
{
    for (init_fn *f = __preinit_array_start; f != __preinit_array_end; ++f) (*f)();
    for (init_fn *f = __init_array_start; f != __init_array_end; ++f) (*f)();
}

void SysTick_Handler(void) { HAL_IncTick(); }

static int init_port(void)
{
    /* Use the reset HSI clock and undivided APB1 from CMSIS SystemInit. */
    SCB->VTOR = FLASH_BASE;
    if (HAL_Init() != HAL_OK || HAL_RCC_GetHCLKFreq() != HSI_VALUE) return -1;
    HAL_Delay(100); /* allow PHY reset to complete */
    return esop_nucleo_init(mac, HSI_VALUE, UINT32_MAX);
}
#elif defined(__riscv)
#include "board.h"

/* The freestanding BSP has no stdout. Its clock-failure message remains
 * available to the debugger even if board_init() cannot return. */
const char *volatile esop_bsp_message;
int esop_bsp_report(const char *format, ...)
{
    esop_bsp_message = format;
    esop_probe_result = -103;
    return -1;
}

static int init_port(void)
{
    board_init();
    return esop_hpm6750_init(mac);
}
#else
#error "Unsupported probe board"
#endif

static int32_t run_once(void)
{
    esop_probe_result = -100;
    if (init_port()) return -101;
    esop_probe_result = -102;
    /* Read link only until negotiation settles. No frames are sent yet. */
    uint32_t start = esop_mcu_ticks();
    uint32_t hz = esop_mcu_timer_hz();
    if (!hz || hz > UINT32_MAX / 5U) return -101;
    for (unsigned attempts = 0; attempts < 100000; ++attempts) {
        if (esop_mcu_ticks() - start >= 5U * hz) break;
        int32_t link = esop_mcu_phy_100fd();
        if (link < 0) return -104;
        if (link == 1) return esop_mcu_probe(mac);
    }
    return -2;
}

int main(void)
{
    esop_probe_result = run_once();
    for (;;) __asm__ volatile("nop");
}
