#!/usr/bin/env python3
"""Check executable, boot vectors, DMA placement and reconstruct the physical image."""
import hashlib
from pathlib import Path
import struct
import subprocess
import sys


def require(condition, message):
    if not condition:
        raise ValueError(message)


def build_image(elf, nm):
    name = elf.stem
    machine, base, limit, dma_base = {
        "nucleo-h743zi": (40, 0x08000000, 2048 * 1024, 0x30000000),
        "hpm6750evk2-ram": (243, 0, 256 * 1024, 0x0113C000),
        "hpm6750evk2-xip": (243, 0x80000000, 16 * 1024 * 1024, 0x0113C000),
    }[name]
    data = elf.read_bytes()
    require(data[:6] == b"\x7fELF\x01\x01", "expected little-endian ELF32")
    kind, arch, _, entry, phoff, _, flags, _, stride, count = struct.unpack_from(
        "<HHIIIIIHHH", data, 16
    )
    require((kind, arch, stride) == (2, machine, 32), "wrong ELF type, CPU or headers")
    require(not subprocess.check_output([nm, "-u", elf]).strip(), "unresolved symbols")
    lines = subprocess.check_output([nm, "--defined-only", elf], text=True).splitlines()
    symbols = {s[2]: int(s[0], 16) for line in lines if len(s := line.split()) == 3}
    for symbol in ("main", "esop_probe_result", "esop_mcu_probe", "esop_mcu_tx", "esop_mcu_rx"):
        require(symbol in symbols, f"missing {symbol}")
    require(symbols["dma"] == dma_base, "DMA region moved")
    image = bytearray()
    segments = []
    dma_ok = False
    executable = False
    for i in range(count):
        typ, off, vma, addr, size, capacity, bits, _ = struct.unpack_from(
            "<8I", data, phoff + stride * i
        )
        if typ != 1:  # PT_LOAD
            continue
        if vma == dma_base and size == 0 and 0 < capacity <= 16384 and bits == 6:
            dma_ok = True
        if bits & 1 and vma <= (entry & ~1) < vma + size:
            executable = True
        if size:
            require(size <= capacity and off + size <= len(data), "truncated segment")
            require(base <= addr and addr + size <= base + limit, "invalid load address")
            segments.append((addr - base, data[off:off + size]))
    require(dma_ok and executable, "missing DMA reservation or executable entry")
    for offset, payload in sorted(segments):
        require(offset >= len(image), "overlapping physical load segments")
        image.extend(b"\xff" * (offset - len(image)))
        image.extend(payload)
    if machine == 40:
        stack, reset = struct.unpack_from("<II", image)
        require(flags & 0x400 and stack == symbols["_estack"] and stack % 8 == 0,
                "wrong ARM ABI or initial stack")
        require(reset == entry == (symbols["Reset_Handler"] | 1), "invalid ARM reset vector")
        require(struct.unpack_from("<I", image, 15 * 4)[0] == (symbols["SysTick_Handler"] | 1),
                "missing STM32 SysTick handler")
    else:
        require(flags & 6 == 2 and entry == symbols["_start"], "wrong RISC-V ABI or entry")
        require(symbols["__noncacheable_end__"] - dma_base == 16384, "wrong PMA region")
        if base:
            # XIP has a 1 KiB gap before the NOR options. An unpadded objcopy
            # binary would place the header at the wrong boot ROM offset.
            require(struct.unpack_from("<I", image, 0x400)[0] == 0xFCF90002, "wrong NOR options")
            require(image[0x1000:0x1004] == b"\xbf\x10\x90\0", "wrong boot header")
            offset, length, _, _, load, _, start = struct.unpack_from("<7I", image, 0x1010)
            require(0x1000 + offset + length == len(image), "wrong firmware table length")
            require(base + 0x1000 + offset == load == start == entry, "bad XIP address")
        else:
            require(entry == 0, "unexpected ILM base")
    elf.with_suffix(".bin").write_bytes(image)
    print(f"{name}: {len(image)} bytes, entry 0x{entry:08x}, sha256 {hashlib.sha256(image).hexdigest()}")


if __name__ == "__main__":
    build_image(Path(sys.argv[1]), sys.argv[2])
