/* HPM6750EVK2 CPU0, ENET1/RMII with RTL8201. HPM SDK v1.13.0.
 * The SDK configures the noncacheable PMA in board_init(). */
#include "esop_mcu.h"
#include "board.h"
#include "hpm_enet_drv.h"
#include "hpm_enet_phy_port.h"
#include "hpm_mchtmr_drv.h"
#include "hpm_rtl8201.h"
#include "hpm_rtl8201_regs.h"
#include <string.h>

#if !defined(HPM_ENET_RMII) || !HPM_ENET_RMII || BOARD_RUNNING_CORE != HPM_CORE0
#error "Select hpm6750evk2 CPU0 with one RMII Ethernet port"
#endif

enum { COUNT = 4, SLOT = 1536 };
struct dma_area {
    _Alignas(64) enet_tx_desc_t tx[COUNT];
    _Alignas(64) enet_rx_desc_t rx[COUNT];
    _Alignas(64) uint8_t tx_bytes[COUNT][SLOT];
    _Alignas(64) uint8_t rx_bytes[COUNT][SLOT];
};
static ATTR_PLACE_AT_NONCACHEABLE_BSS_WITH_ALIGNMENT(64) struct dma_area dma;
static enet_desc_t ring;
static uint32_t timer_hz;
static hpm_enet_phy_port_config_t phy = {
    .base = BOARD_ENET_RMII, .type = hpm_enet_phy_rtl8201,
    .addr = HPM_ENET_PHY_USE_DEFAULT_ADDR, .interface = BOARD_ENET_RMII_PHY_ITF,
    .rmii_refclk_dir = BOARD_ENET_RMII_INT_REF_CLK
};
_Static_assert(sizeof(enet_rx_desc_t) % ENET_SOC_DESC_ADDR_ALIGNMENT == 0 &&
               sizeof(enet_tx_desc_t) % ENET_SOC_DESC_ADDR_ALIGNMENT == 0, "descriptor alignment");

static inline void barrier(void)
{
    __asm__ volatile("fence iorw, iorw" ::: "memory");
}

static int valid_dma_area(void)
{
    extern uint32_t __noncacheable_start__[], __noncacheable_end__[];
    uintptr_t base = (uintptr_t)&dma;
    uintptr_t start = (uintptr_t)__noncacheable_start__;
    uintptr_t end = (uintptr_t)__noncacheable_end__;
    /* Chained hardware descriptors contain both CPU and DMA addresses.
     * Require shared-address memory, never core-local ILM/DLM aliases. */
    return base >= start && base < end && sizeof dma <= end - base &&
           core_local_mem_to_sys_address(HPM_CORE0, base) == base;
}

int32_t esop_hpm6750_init(const uint8_t mac[6])
{
    uint32_t hz = clock_get_frequency(clock_mchtmr0);
    ENET_Type *dev = BOARD_ENET_RMII;
    if (timer_hz || !mac || (mac[0] & 1U) || !hz || dev != HPM_ENET1 || !valid_dma_area())
        return ESOP_FAULT;
    if (board_disable_enet_irq(dev) != status_success ||
        board_init_enet_pins(dev) != status_success ||
        board_init_enet_rmii_reference_clock(dev, BOARD_ENET_RMII_INT_REF_CLK) != status_success ||
        board_reset_enet_phy(dev) != status_success) return ESOP_FAULT;
    memset(&dma, 0, sizeof dma);
    ring.tx_desc_list_head = dma.tx;
    ring.rx_desc_list_head = dma.rx;
    ring.tx_buff_cfg = (enet_buff_config_t){ (uint32_t)dma.tx_bytes, COUNT, SLOT };
    ring.rx_buff_cfg = (enet_buff_config_t){ (uint32_t)dma.rx_bytes, COUNT, SLOT };
    enet_mac_config_t config = { .valid_max_count = 1, .sarc = enet_sarc_disable,
        .dma_pbl = board_get_enet_dma_pbl(dev) };
    config.mac_addr_low[0] = mac[0] | ((uint32_t)mac[1] << 8) |
                             ((uint32_t)mac[2] << 16) | ((uint32_t)mac[3] << 24);
    config.mac_addr_high[0] = mac[4] | ((uint32_t)mac[5] << 8);
    enet_int_config_t irq = {0};
    enet_get_default_interrupt_config(dev, &irq);
    irq.int_enable = 0;
    enet_get_default_tx_control_config(dev, &ring.tx_control_config);
    ring.tx_control_config.cic = enet_cic_disable;
    enet_tx_control_set_hw_crc_mode(dev, &ring.tx_control_config, enet_tx_hw_crc_append);
    barrier();
    if (enet_controller_init(dev, enet_inf_rmii, &ring, &config, &irq) != status_success ||
        board_init_enet_phy(dev) != status_success) return ESOP_FAULT;
    enet_set_line_speed(dev, enet_line_speed_100mbps);
    enet_set_duplex_mode(dev, enet_full_duplex);
    timer_hz = hz;
    return 0;
}

uint32_t esop_mcu_timer_hz(void) { return timer_hz; }
uint32_t esop_mcu_ticks(void) { return (uint32_t)mchtmr_get_count(HPM_MCHTMR); }

int32_t esop_mcu_phy_100fd(void)
{
    enet_phy_status_t status = {0};
    uint16_t bmsr;
    /* A floating MDIO bus can return 0xffff with no controller error. */
    if (!timer_hz || hpm_enet_phy_port_get_status(&phy, &status) != status_success ||
        enet_read_phy(phy.base, RTL8201_ADDR, RTL8201_BMSR, &bmsr) != status_success ||
        bmsr == UINT16_MAX)
        return ESOP_FAULT;
    return RTL8201_BMSR_LINK_STATUS_GET(bmsr) && !RTL8201_BMSR_REMOTE_FAULT_GET(bmsr) &&
           enet_phy_link_up_with_valid_speed(&status) &&
           status.enet_phy_speed == enet_phy_port_speed_100mbps &&
           status.enet_phy_duplex == enet_phy_duplex_full;
}

int32_t esop_mcu_tx(const uint8_t *frame, uint32_t len)
{
    ENET_Type *dev = BOARD_ENET_RMII;
    if (!timer_hz || !frame || len < 64 || len > ESOP_MAX_FRAME ||
        (dev->DMA_STATUS & ENET_DMA_STATUS_FBI_MASK)) return ESOP_FAULT;
    volatile enet_tx_desc_t *slot = ring.tx_desc_list_cur;
    if (slot->tdes0_bm.own) return ESOP_BUSY;
    barrier();
    if (slot->tdes0_bm.es) return ESOP_FAULT;
    memcpy((void *)(uintptr_t)slot->tdes2_bm.buffer1, frame, len);
    barrier();
    /* The SDK fences before setting OWN, kicks DMA and advances the cursor. */
    return enet_prepare_tx_desc(dev, &ring.tx_desc_list_cur, &ring.tx_control_config,
                                (uint16_t)len, SLOT) == ENET_SUCCESS ? 0 : ESOP_FAULT;
}

int32_t esop_mcu_rx(uint8_t *dst, uint32_t capacity)
{
    ENET_Type *dev = BOARD_ENET_RMII;
    if (!timer_hz || !dst || (dev->DMA_STATUS & ENET_DMA_STATUS_FBI_MASK)) return ESOP_FAULT;
    volatile enet_rx_desc_t *slot = ring.rx_desc_list_cur;
    if (slot->rdes0_bm.own) return 0;
    barrier();
    uint32_t total = slot->rdes0_bm.fl; /* includes FCS on this MAC */
    int32_t result = ESOP_BAD_RX;
    if (slot->rdes0_bm.fs && slot->rdes0_bm.ls && !slot->rdes0_bm.es &&
        total >= 14 + ENET_CRC && total <= SLOT && total - ENET_CRC <= capacity) {
        uint32_t len = total - ENET_CRC;
        memcpy(dst, (const void *)(uintptr_t)slot->rdes2_bm.buffer1, len);
        result = (int32_t)len;
    }
    /* Reject split or corrupt frames, but always recycle that descriptor. */
    ring.rx_desc_list_cur = (enet_rx_desc_t *)(uintptr_t)slot->rdes3_bm.next_desc;
    barrier();
    slot->rdes0_bm.own = 1;
    barrier();
    enet_rx_resume(dev);
    return result;
}
