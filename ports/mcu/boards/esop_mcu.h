#ifndef ESOP_MCU_H
#define ESOP_MCU_H
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Link exactly one adapter. Call the matching init once after board clocks
 * are stable. Use a unicast MAC and a dedicated, isolated network. */
/* Pass UINT32_MAX to look for one LAN8742 strapped address on MDIO. */
int32_t esop_nucleo_init(const uint8_t mac[6], uint32_t tim2_input_hz, uint32_t phy_address);
int32_t esop_hpm6750_init(const uint8_t mac[6]);

/* Internal ABI for the Rust owner. No concurrent access or retained pointers. */
enum { ESOP_BUSY = 1, ESOP_FAULT = -1, ESOP_BAD_RX = -2, ESOP_MAX_FRAME = 1514 };
uint32_t esop_mcu_timer_hz(void); /* zero until initialized */
uint32_t esop_mcu_ticks(void);    /* wrapping low 32 bits */
int32_t esop_mcu_phy_100fd(void); /* 1=100M full duplex, 0=down, negative=error */
int32_t esop_mcu_tx(const uint8_t *frame, uint32_t len); /* 0=queued, 1=busy */
int32_t esop_mcu_rx(uint8_t *dst, uint32_t capacity);   /* 0=empty, >0=len w/o FCS */

/* Optional Rust bus_probe static library: one broadcast read, positive WKC or
 * a negative diagnostic code. Never call while another owner is attached. */
int32_t esop_mcu_probe(const uint8_t mac[6]);

#ifdef __cplusplus
}
#endif
#endif
