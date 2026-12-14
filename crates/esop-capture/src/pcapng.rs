//! Offline PCAPNG 1.0 inspection, independent of the ESOP replay contract.
//! Only untagged EtherCAT frames in Ethernet Enhanced Packet Blocks (EPBs)
//! reach the visitor. No direction, clock domain or product binding is inferred.

use crate::MAX_CAPTURE_RECORDS;
use esop_ethercat_core::wire::{ETHERCAT_ETHERTYPE, ETHERNET_HEADER_LEN, MAX_ETHERNET_FRAME_LEN};
use std::{
    fmt,
    io::{self, BufReader, Read},
};

const SECTION: u32 = 0x0a0d_0d0a;
const INTERFACE: u32 = 1;
const ENHANCED_PACKET: u32 = 6;
const BYTE_ORDER_MAGIC: u32 = 0x1a2b_3c4d;
const MAX_BLOCK: usize = 1 << 20;
const MAX_BYTES: u64 = 1 << 30;
const MAX_INTERFACES: usize = 256;
const MAX_BLOCKS: u64 = 1_000_000;

pub struct Packet<'a> {
    /// One-based EPB ordinal across the file, including packets filtered out.
    pub number: u64,
    /// One-based section number.
    pub section: u32,
    /// Zero-based IDB index in this section.
    pub interface: u32,
    /// As captured, without PCAPNG alignment padding.
    pub bytes: &'a [u8],
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Summary {
    pub packets: u64,
    pub ethercat_packets: u64,
    pub sections: u32,
    pub interfaces: u32,
    /// Blocks other than SHB, IDB and EPB, including interface statistics.
    pub skipped_blocks: u64,
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Invalid { block: u64, reason: &'static str },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "PCAPNG read failed: {e}"),
            Self::Invalid { block, reason } => write!(f, "PCAPNG block {block}: {reason}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Invalid { .. } => None,
        }
    }
}

#[derive(Clone, Copy)]
enum Order {
    Little,
    Big,
}

impl Order {
    // Callers validate the fixed header size before reading its fields.
    fn u16(self, b: &[u8]) -> u16 {
        let n = [b[0], b[1]];
        match self {
            Self::Little => u16::from_le_bytes(n),
            Self::Big => u16::from_be_bytes(n),
        }
    }

    fn u32(self, b: &[u8]) -> u32 {
        let n = [b[0], b[1], b[2], b[3]];
        match self {
            Self::Little => u32::from_le_bytes(n),
            Self::Big => u32::from_be_bytes(n),
        }
    }

    fn options_valid(self, mut bytes: &[u8]) -> bool {
        while bytes.len() >= 4 {
            let code = self.u16(bytes);
            let len = usize::from(self.u16(&bytes[2..]));
            if code == 0 {
                return len == 0 && bytes.len() == 4;
            }
            let Some(rest) = bytes.get(4 + len.next_multiple_of(4)..) else {
                return false;
            };
            bytes = rest;
        }
        bytes.is_empty()
    }
}

/// Read up to 1 GiB, one million blocks, 256 interfaces per section and
/// [MAX_CAPTURE_RECORDS] packets, reusing a buffer of at most 1 MiB.
/// Unsupported packet block types and truncated captures fail closed.
/// Metadata blocks are skipped after checking their framing. The visitor may
/// see a valid prefix before a later error, so commit results only on success.
pub fn read_ethercat<R: Read>(
    reader: R,
    mut visit: impl FnMut(Packet<'_>),
) -> Result<Summary, Error> {
    let mut reader = BufReader::new(reader);
    let mut summary = Summary::default();
    let mut order = Order::Little;
    let mut remaining = None::<u64>;
    let mut total_bytes = 0u64;
    let mut snaplens = [0u32; MAX_INTERFACES];
    let mut interface_count = 0;
    let mut storage = vec![0; MAX_BLOCK];
    let mut number = 0u64;
    loop {
        number += 1;
        let invalid = |reason| Error::Invalid {
            block: number,
            reason,
        };
        let read_error = |e: io::Error| match e.kind() {
            io::ErrorKind::UnexpectedEof => invalid("truncated block"),
            _ => Error::Io(e),
        };
        // The SHB type is byte-order invariant. Its magic determines the
        // byte order of the preceding length as well as subsequent blocks.
        let mut prefix = [0u8; 12];
        match reader.read_exact(&mut prefix[..1]) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                if summary.sections == 0 {
                    return Err(invalid("missing section header"));
                }
                if remaining.is_some_and(|n| n != 0) {
                    return Err(invalid("truncated section"));
                }
                return Ok(summary);
            }
            Err(e) => return Err(Error::Io(e)),
            Ok(()) => {}
        }
        reader.read_exact(&mut prefix[1..]).map_err(read_error)?;
        let kind = order.u32(&prefix);
        if kind == SECTION {
            if remaining.is_some_and(|n| n != 0) {
                return Err(invalid("section ended before its declared length"));
            }
            order = if prefix[8..] == BYTE_ORDER_MAGIC.to_le_bytes() {
                Order::Little
            } else if prefix[8..] == BYTE_ORDER_MAGIC.to_be_bytes() {
                Order::Big
            } else {
                return Err(invalid("invalid byte order magic"));
            };
        } else if summary.sections == 0 {
            return Err(invalid("missing section header"));
        }
        let len = order.u32(&prefix[4..]) as usize;
        if !(12..=MAX_BLOCK).contains(&len) || !len.is_multiple_of(4) {
            return Err(invalid("invalid block length"));
        }
        total_bytes += len as u64;
        if total_bytes > MAX_BYTES || number > MAX_BLOCKS {
            return Err(invalid("capture exceeds inspection bounds"));
        }
        if kind != SECTION
            && let Some(n) = remaining.as_mut()
        {
            *n = n
                .checked_sub(len as u64)
                .ok_or_else(|| invalid("block exceeds section"))?;
        }
        let block = &mut storage[..len];
        block[..12].copy_from_slice(&prefix);
        reader.read_exact(&mut block[12..]).map_err(read_error)?;
        if order.u32(&block[len - 4..]) as usize != len {
            return Err(invalid("block length trailer mismatch"));
        }
        let body = &block[8..len - 4];
        match kind {
            SECTION => {
                if body.len() < 16
                    || order.u16(&body[4..]) != 1
                    || order.u16(&body[6..]) != 0
                    || !order.options_valid(&body[16..])
                {
                    return Err(invalid("invalid or unsupported section header"));
                }
                let mut raw = [0; 8];
                raw.copy_from_slice(&body[8..16]);
                let length = match order {
                    Order::Little => i64::from_le_bytes(raw),
                    Order::Big => i64::from_be_bytes(raw),
                };
                remaining = match length {
                    -1 => None,
                    n if n >= 0 && n % 4 == 0 && n as u64 <= MAX_BYTES - total_bytes => {
                        Some(n as u64)
                    }
                    _ => return Err(invalid("invalid section length")),
                };
                summary.sections += 1;
                interface_count = 0;
            }
            INTERFACE => {
                if body.len() < 8
                    || order.u16(body) != 1
                    || order.u16(&body[2..]) != 0
                    || !order.options_valid(&body[8..])
                {
                    return Err(invalid("expected a valid Ethernet interface"));
                }
                if interface_count == MAX_INTERFACES {
                    return Err(invalid("too many interfaces"));
                }
                snaplens[interface_count] = order.u32(&body[4..]);
                interface_count += 1;
                summary.interfaces += 1;
            }
            ENHANCED_PACKET => {
                if body.len() < 20 {
                    return Err(invalid("short enhanced packet header"));
                }
                let interface = order.u32(body);
                let snaplen = *snaplens[..interface_count]
                    .get(interface as usize)
                    .ok_or_else(|| invalid("unknown interface"))?;
                let cap = order.u32(&body[12..]);
                if cap != order.u32(&body[16..])
                    || (snaplen != 0 && cap > snaplen)
                    || (cap as usize) < ETHERNET_HEADER_LEN
                    || cap as usize > body.len() - 20
                {
                    return Err(invalid("truncated packet or invalid captured length"));
                }
                let size = cap as usize;
                if !order.options_valid(&body[20 + size.next_multiple_of(4)..]) {
                    return Err(invalid("malformed packet options"));
                }
                summary.packets += 1;
                if summary.packets > MAX_CAPTURE_RECORDS as u64 {
                    return Err(invalid("too many packets"));
                }
                let bytes = &body[20..20 + size];
                if bytes[12..14] != ETHERCAT_ETHERTYPE.to_be_bytes() {
                    continue;
                }
                if size > MAX_ETHERNET_FRAME_LEN {
                    return Err(invalid("oversized EtherCAT packet"));
                }
                visit(Packet {
                    number: summary.packets,
                    section: summary.sections,
                    interface,
                    bytes,
                });
                summary.ethercat_packets += 1;
            }
            2 | 3 => return Err(invalid("only enhanced packet blocks are supported")),
            _ => summary.skipped_blocks += 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Order {
        fn word(self, n: u32) -> [u8; 4] {
            match self {
                Self::Little => n.to_le_bytes(),
                Self::Big => n.to_be_bytes(),
            }
        }
        fn half(self, n: u16) -> [u8; 2] {
            match self {
                Self::Little => n.to_le_bytes(),
                Self::Big => n.to_be_bytes(),
            }
        }
        fn block(self, kind: u32, body: &[u8]) -> Vec<u8> {
            let length = self.word(body.len() as u32 + 12);
            [&self.word(kind)[..], &length, body, &length].concat()
        }
        fn section(self, size: i64) -> Vec<u8> {
            let length = match self {
                Self::Little => size.to_le_bytes(),
                Self::Big => size.to_be_bytes(),
            };
            self.block(
                SECTION,
                &[
                    &self.word(BYTE_ORDER_MAGIC)[..],
                    &self.half(1),
                    &self.half(0),
                    &length,
                ]
                .concat(),
            )
        }
        fn interface(self, snaplen: u32) -> Vec<u8> {
            self.block(
                INTERFACE,
                &[&self.half(1)[..], &self.half(0), &self.word(snaplen)].concat(),
            )
        }
        fn packet(self, interface: u32, bytes: &[u8]) -> Vec<u8> {
            let length = self.word(bytes.len() as u32);
            let mut body = [&self.word(interface)[..], &[0; 8], &length, &length, bytes].concat();
            body.resize(body.len().next_multiple_of(4), 0);
            self.block(ENHANCED_PACKET, &body)
        }
    }

    // Deliberately not a valid EtherCAT PDU. Parsing its contents belongs to
    // the wire inspector and it must still receive the exact packet.
    const ECAT: [u8; 15] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 0x88, 0xa4, 0xfe];

    #[test]
    fn sections_change_endianness_and_reset_interfaces_but_keep_global_epb_numbers() {
        let le = Order::Little;
        let be = Order::Big;
        let first = [
            le.interface(4096),
            le.interface(0),
            le.packet(0, &[0; 60]),
            le.block(0xabadcafe, &[0; 12]),
            le.packet(1, &ECAT),
        ]
        .concat();
        let capture = [
            le.section(first.len() as i64),
            first,
            be.section(-1),
            be.interface(512),
            be.packet(0, &ECAT),
            be.block(5, &[0; 12]),
        ]
        .concat();
        let mut seen = Vec::new();
        let result = read_ethercat(capture.as_slice(), |p| {
            assert_eq!(p.bytes, ECAT);
            seen.push((p.number, p.section, p.interface));
        })
        .unwrap();
        assert_eq!(seen, [(2, 1, 1), (3, 2, 0)]);
        assert_eq!(
            result,
            Summary {
                packets: 3,
                ethercat_packets: 2,
                sections: 2,
                interfaces: 3,
                skipped_blocks: 2
            }
        );
        let bad = [
            le.section(-1),
            le.interface(0),
            be.section(-1),
            be.packet(0, &ECAT),
        ]
        .concat();
        reject(&bad);
    }

    fn reject(data: &[u8]) {
        let result = read_ethercat(data, |_| panic!("unexpected visitor call"));
        assert!(matches!(result, Err(Error::Invalid { .. })), "{result:?}");
    }

    #[test]
    fn invalid_lengths_mirrors_interfaces_and_partial_reads_fail_before_delivery() {
        let le = Order::Little;
        let body = [le.interface(64), le.packet(0, &ECAT)].concat();
        let valid = [le.section(body.len() as i64), body].concat();
        for length in 0..valid.len() {
            reject(&valid[..length]);
        }
        // SHB starts at 0, IDB at 28 and EPB at 48.
        for (offset, changed) in [
            (4, 11),
            (4, 29),
            (8, 0),
            (12, 2),
            (24, 27),
            (32, 0),
            (36, 101),
            (38, 1),
            (40, 14),
            (44, 21),
            (56, 1),
            (68, 14),
            (72, 14),
            (valid.len() - 4, 47),
        ] {
            let mut bad = valid.clone();
            bad[offset] = changed;
            reject(&bad);
        }
        let mut oversized = le.section(-1);
        oversized[4..8].copy_from_slice(&le.word(MAX_BLOCK as u32 + 4));
        reject(&oversized);
        reject(&[le.section(-2), le.interface(0)].concat());
        reject(&[le.section(16), le.interface(0)].concat());
        reject(&[le.section(20), le.section(0)].concat());
        reject(&[le.interface(0), le.packet(0, &ECAT)].concat());
    }

    #[test]
    fn enforce_packet_and_interface_limits_without_assuming_a_minimum_wire_padding() {
        let be = Order::Big;
        let mut capture = be.section(-1);
        capture.extend(be.interface(0).repeat(MAX_INTERFACES + 1));
        reject(&capture);
        for size in [13, MAX_ETHERNET_FRAME_LEN + 1] {
            let mut data = ECAT.to_vec();
            data.resize(size, 0);
            reject(&[be.section(-1), be.interface(0), be.packet(0, &data)].concat());
        }
        let mut too_long = be.packet(0, &ECAT);
        too_long[20..24].copy_from_slice(&be.word(u32::MAX));
        too_long[24..28].copy_from_slice(&be.word(u32::MAX));
        reject(&[be.section(-1), be.interface(0), too_long].concat());
        for (kind, body) in [(INTERFACE, 4), (ENHANCED_PACKET, 16), (2, 20), (3, 16)] {
            reject(
                &[
                    be.section(-1),
                    be.interface(0),
                    be.block(kind, &vec![0; body]),
                ]
                .concat(),
            );
        }
    }

    #[test]
    fn option_lengths_cannot_escape_their_block() {
        let le = Order::Little;
        let section = le.section(-1);
        let idb = le.interface(60);
        let mut epb_body = le.packet(0, &ECAT);
        epb_body.truncate(epb_body.len() - 4);
        let mut body = epb_body.split_off(8);
        body.extend_from_slice(&[1, 0, 1, 0, 42, 0, 0, 0, 0, 0, 0, 0]);
        let valid = [
            section.clone(),
            idb.clone(),
            le.block(ENHANCED_PACKET, &body),
        ]
        .concat();
        assert_eq!(
            read_ethercat(valid.as_slice(), |p| assert_eq!(p.bytes, ECAT))
                .unwrap()
                .ethercat_packets,
            1
        );
        body[38] = 255;
        reject(
            &[
                section.clone(),
                idb.clone(),
                le.block(ENHANCED_PACKET, &body),
            ]
            .concat(),
        );
        let bad_idb = le.block(INTERFACE, &[1, 0, 0, 0, 60, 0, 0, 0, 9, 0, 1, 0]);
        reject(&[section.clone(), bad_idb].concat());
        let mut trailer = le.block(0xabc, &[]);
        trailer[8] ^= 1;
        reject(&[section, idb, trailer].concat());
    }
}
