/* STM32H743ZI, dedicated RMII MAC, LAN8742, STM32H7xx HAL v1.11.7.
 * This file owns the ETH callbacks. Do not also link LwIP's ethernetif.c. */
#include "esop_mcu.h"
#include "stm32h7xx_hal.h"
#include "lan8742.h"
#include <string.h>

#if !defined(STM32H743xx) || USE_HAL_ETH_REGISTER_CALLBACKS != 0
#error "Select STM32H743xx and HAL weak callbacks"
#endif

enum { SLOT = 1536, TIMER_HZ = 1000000, DMA_BASE = 0x30000000 };
struct dma_area {
    _Alignas(32) ETH_DMADescTypeDef rx_desc[ETH_RX_DESC_CNT];
    _Alignas(32) ETH_DMADescTypeDef tx_desc[ETH_TX_DESC_CNT];
    _Alignas(32) uint8_t rx[ETH_RX_DESC_CNT][SLOT];
    _Alignas(32) uint8_t tx[ETH_TX_DESC_CNT][SLOT];
};
static struct dma_area dma __attribute__((section(".esop_eth"), aligned(32)));
_Static_assert(sizeof dma <= 16384, "ETH ring exceeds reserved D2 SRAM1");
static ETH_HandleTypeDef eth;
static uint8_t local_mac[6];
static uint32_t phy;
static uint8_t ready;
static uint8_t rx_used[ETH_RX_DESC_CNT];
static struct {
    uint8_t *dst;
    uint32_t capacity;
    int32_t result;
} poll;

/* Called once during boot, before enabling D-cache. Region 15 must be free.
 * Normal, noncacheable, shareable, XN memory for descriptors AND frame data. */
static int configure_dma(void)
{
    if ((uintptr_t)&dma != DMA_BASE || (SCB->CCR & SCB_CCR_DC_Msk) ||
        ((MPU->TYPE & MPU_TYPE_DREGION_Msk) >> MPU_TYPE_DREGION_Pos) < 16U) {
        return ESOP_FAULT;
    }
    __HAL_RCC_D2SRAM1_CLK_ENABLE();
    uint32_t irq = __get_PRIMASK();
    __disable_irq();
    uint32_t region = MPU->RNR;
    MPU->RNR = 15;
    if (MPU->RASR & MPU_RASR_ENABLE_Msk) {
        MPU->RNR = region;
        __set_PRIMASK(irq);
        return ESOP_FAULT;
    }
    uint32_t ctrl = MPU->CTRL;
    __DMB();
    MPU->CTRL = 0;
    ARM_MPU_SetRegionEx(15, DMA_BASE,
        ARM_MPU_RASR(1, ARM_MPU_AP_FULL, 1, 1, 0, 0, 0, ARM_MPU_REGION_SIZE_16KB));
    MPU->RNR = region;
    MPU->CTRL = (ctrl & MPU_CTRL_ENABLE_Msk) ? ctrl :
                (MPU_CTRL_ENABLE_Msk | MPU_CTRL_PRIVDEFENA_Msk);
    __DSB();
    __ISB();
    __set_PRIMASK(irq);
    return 0;
}

void HAL_ETH_MspInit(ETH_HandleTypeDef *handle)
{
    if (handle != &eth) return;
    __HAL_RCC_SYSCFG_CLK_ENABLE();
    __HAL_RCC_GPIOA_CLK_ENABLE();
    __HAL_RCC_GPIOB_CLK_ENABLE();
    __HAL_RCC_GPIOC_CLK_ENABLE();
    __HAL_RCC_GPIOG_CLK_ENABLE();
    GPIO_InitTypeDef pin = { .Mode = GPIO_MODE_AF_PP, .Pull = GPIO_NOPULL,
        .Speed = GPIO_SPEED_FREQ_HIGH, .Alternate = GPIO_AF11_ETH };
    pin.Pin = GPIO_PIN_1 | GPIO_PIN_2 | GPIO_PIN_7;
    HAL_GPIO_Init(GPIOA, &pin);
    pin.Pin = GPIO_PIN_13;
    HAL_GPIO_Init(GPIOB, &pin);
    pin.Pin = GPIO_PIN_1 | GPIO_PIN_4 | GPIO_PIN_5;
    HAL_GPIO_Init(GPIOC, &pin);
    pin.Pin = GPIO_PIN_2 | GPIO_PIN_11 | GPIO_PIN_13;
    HAL_GPIO_Init(GPIOG, &pin);
    __HAL_RCC_ETH1MAC_CLK_ENABLE();
    __HAL_RCC_ETH1RX_CLK_ENABLE();
    __HAL_RCC_ETH1TX_CLK_ENABLE();
    NVIC_DisableIRQ(ETH_IRQn);
}

void HAL_ETH_RxAllocateCallback(uint8_t **buf)
{
    *buf = NULL;
    for (unsigned i = 0; i < ETH_RX_DESC_CNT; ++i) {
        if (!rx_used[i]) {
            rx_used[i] = 1;
            *buf = dma.rx[i];
            __DMB();
            return;
        }
    }
}

void HAL_ETH_RxLinkCallback(void **start, void **end, uint8_t *buf, uint16_t len)
{
    /* HAL has observed OWN clear. Recycle only after copying. If an oversized
     * packet spans descriptors, drain every fragment but never deliver it. */
    __DMB();
    poll.result = ESOP_FAULT;
    for (unsigned i = 0; i < ETH_RX_DESC_CNT; ++i) {
        if (dma.rx[i] != buf || !rx_used[i]) continue;
        poll.result = ESOP_BAD_RX;
        if (*start == NULL && poll.dst && len >= 14 && len <= poll.capacity && len <= SLOT) {
            memcpy(poll.dst, buf, len);
            poll.result = len;
        }
        __DMB();
        rx_used[i] = 0;
        break;
    }
    *start = *end = &poll; /* HAL token only, never a borrowed Rust pointer */
}

int32_t esop_nucleo_init(const uint8_t mac[6], uint32_t tim2_input_hz, uint32_t phy_address)
{
    if (ready || !mac || (mac[0] & 1U) || (phy_address > 31 && phy_address != UINT32_MAX) ||
        tim2_input_hz < TIMER_HZ || tim2_input_hz % TIMER_HZ || configure_dma()) {
        return ESOP_FAULT;
    }
    __HAL_RCC_TIM2_CLK_ENABLE();
    __HAL_RCC_TIM2_FORCE_RESET();
    __HAL_RCC_TIM2_RELEASE_RESET();
    TIM2->PSC = tim2_input_hz / TIMER_HZ - 1U;
    TIM2->ARR = UINT32_MAX;
    TIM2->EGR = TIM_EGR_UG;
    TIM2->SR = 0;
    TIM2->CR1 = TIM_CR1_CEN;

    memset(&dma, 0, sizeof dma);
    memcpy(local_mac, mac, sizeof local_mac);
    phy = phy_address;
    eth.Instance = ETH;
    eth.Init.MACAddr = local_mac;
    eth.Init.MediaInterface = HAL_ETH_RMII_MODE;
    eth.Init.TxDesc = dma.tx_desc;
    eth.Init.RxDesc = dma.rx_desc;
    eth.Init.RxBuffLen = SLOT;
    if (HAL_ETH_Init(&eth) != HAL_OK) return ESOP_FAULT;
    HAL_ETH_SetMDIOClockRange(&eth);
    /* Match the strapped address in Special Modes. Reject ambiguous responses. */
    unsigned matches = 0;
    for (uint32_t address = 0; address < 32; ++address) {
        if (phy_address != UINT32_MAX && address != phy_address) continue;
        uint32_t mode;
        if (HAL_ETH_ReadPHYRegister(&eth, address, LAN8742_SMR, &mode) == HAL_OK &&
            mode != 0 && mode != 0xffffU && (mode & LAN8742_SMR_PHY_ADDR) == address) {
            phy = address;
            ++matches;
        }
    }
    if (matches != 1) return ESOP_FAULT;
    ETH_MACConfigTypeDef config;
    if (HAL_ETH_GetMACConfig(&eth, &config) != HAL_OK) return ESOP_FAULT;
    config.DuplexMode = ETH_FULLDUPLEX_MODE;
    config.Speed = ETH_SPEED_100M;
    config.ChecksumOffload = DISABLE;
    config.CRCStripTypePacket = ENABLE;
    config.AutomaticPadCRCStrip = ENABLE;
    if (HAL_ETH_SetMACConfig(&eth, &config) != HAL_OK ||
        HAL_ETH_Start(&eth) != HAL_OK || eth.RxDescList.RxBuildDescCnt != 0) return ESOP_FAULT;
    ready = 1;
    return 0;
}

uint32_t esop_mcu_timer_hz(void) { return ready ? TIMER_HZ : 0; }
uint32_t esop_mcu_ticks(void) { return TIM2->CNT; }

int32_t esop_mcu_phy_100fd(void)
{
    uint32_t bsr, status;
    /* BSR link status is latched low, read again for current state. */
    if (!ready || HAL_ETH_ReadPHYRegister(&eth, phy, LAN8742_BSR, &bsr) != HAL_OK ||
        HAL_ETH_ReadPHYRegister(&eth, phy, LAN8742_BSR, &bsr) != HAL_OK ||
        HAL_ETH_ReadPHYRegister(&eth, phy, LAN8742_PHYSCSR, &status) != HAL_OK ||
        bsr == 0xffffU || status == 0xffffU) return ESOP_FAULT;
    return (bsr & LAN8742_BSR_LINK_STATUS) && !(bsr & LAN8742_BSR_REMOTE_FAULT) &&
           (status & LAN8742_PHYSCSR_HCDSPEEDMASK) == LAN8742_PHYSCSR_100BTX_FD;
}

int32_t esop_mcu_tx(const uint8_t *frame, uint32_t len)
{
    if (!ready || !frame || len < 64 || len > ESOP_MAX_FRAME ||
        (ETH->DMACSR & ETH_DMACSR_FBE)) return ESOP_FAULT;
    /* Transmit_IT only submits. With interrupts masked, reclaim completed
     * pData entries by polling the HAL before each submission. */
    if (HAL_ETH_ReleaseTxPacket(&eth) != HAL_OK) return ESOP_FAULT;
    unsigned i = eth.TxDescList.CurTxDesc;
    if (i >= ETH_TX_DESC_CNT) return ESOP_FAULT;
    if (eth.TxDescList.PacketAddress[i] ||
        (dma.tx_desc[i].DESC3 & ETH_DMATXNDESCWBF_OWN)) return ESOP_BUSY;
    __DMB();
    if (dma.tx_desc[i].DESC3 & ETH_DMATXNDESCWBF_ES) return ESOP_FAULT;
    memcpy(dma.tx[i], frame, len);
    ETH_BufferTypeDef buffer = { .buffer = dma.tx[i], .len = len };
    ETH_TxPacketConfigTypeDef packet = { .Attributes = ETH_TX_PACKETS_FEATURES_CRCPAD,
        .CRCPadCtrl = ETH_CRC_PAD_INSERT, .Length = len,
        .TxBuffer = &buffer, .pData = dma.tx[i] };
    __DMB();
    return HAL_ETH_Transmit_IT(&eth, &packet) == HAL_OK ? 0 : ESOP_FAULT;
}

int32_t esop_mcu_rx(uint8_t *dst, uint32_t capacity)
{
    if (!ready || !dst || (ETH->DMACSR & ETH_DMACSR_FBE)) return ESOP_FAULT;
    void *token = NULL;
    poll.dst = dst;
    poll.capacity = capacity;
    poll.result = 0;
    HAL_StatusTypeDef status = HAL_ETH_ReadData(&eth, &token);
    poll.dst = NULL;
    if (eth.RxDescList.RxBuildDescCnt != 0 || eth.gState != HAL_ETH_STATE_STARTED ||
        poll.result == ESOP_FAULT) return ESOP_FAULT;
    if (status != HAL_OK) return 0; /* HAL_ERROR also means no complete frame */
    if (token != &poll || eth.RxDescList.RxDescCnt != 1 ||
        (eth.RxDescList.pRxLastRxDesc & ETH_DMARXNDESCWBF_ES)) return ESOP_BAD_RX;
    return poll.result;
}
