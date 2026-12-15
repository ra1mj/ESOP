/* Pass as a second -T script after the application linker script.
 * Exclude [0x30000000,0x30004000) from every other SRAM region. */
MEMORY { ESOP_DMA (rw) : ORIGIN = 0x30000000, LENGTH = 16K }
SECTIONS
{
  .esop_eth (NOLOAD) : ALIGN(32)
  {
    KEEP(*(.esop_eth))
  } > ESOP_DMA
}
ASSERT(ADDR(.esop_eth) == 0x30000000 && SIZEOF(.esop_eth) > 0, "bad ETH DMA placement")
