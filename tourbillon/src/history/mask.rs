//! PE/ELF/Mach-O volatile-field masking (DESIGN section 6.1).
//!
//! Masked fields are outside executed code, so masking can only produce
//! false misses (re-measure), never false hits. Truncated or malformed
//! binaries hash with whatever ranges could be located safely; parse
//! failures degrade to the raw hash, never to an error.

/// Zero the volatile fields of `bytes` in place.
///
/// PE: COFF `TimeDateStamp` (file offset `e_lfanew + 8`), every
/// debug-directory entry `TimeDateStamp`, and the CodeView `RSDS` GUID
/// (research-verified; `docs/research/cache-identity.md` section 1.2).
/// ELF: nothing (`.note.gnu.build-id` is content-derived). Mach-O: the
/// 16-byte `LC_UUID` payload.
pub fn mask_volatile(bytes: &mut [u8]) {
    match detect_format(bytes) {
        Format::Elf | Format::Unknown => {},
        Format::Pe => mask_pe(bytes),
        Format::MachO => mask_macho(bytes),
    }
}

/// Object-format magic classification. ELF is recognized but unmasked so
/// the format discrimination stays explicit.
enum Format {
    Pe,
    Elf,
    MachO,
    Unknown,
}

fn detect_format(bytes: &[u8]) -> Format {
    if bytes.starts_with(b"\x7fELF") {
        Format::Elf
    } else if bytes.starts_with(b"MZ") {
        Format::Pe
    } else if bytes.len() >= 4
        && matches!(
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            0xfeed_facf | 0xfeed_face | 0xcefa_edfe | 0xcffa_edfe
        )
    {
        Format::MachO
    } else {
        Format::Unknown
    }
}

/// `IMAGE_DIRECTORY_ENTRY_DEBUG`.
const PE_DEBUG_DIR: usize = 6;
/// `IMAGE_DEBUG_TYPE_CODEVIEW`.
const PE_DEBUG_TYPE_CODEVIEW: u32 = 2;

fn mask_pe(b: &mut [u8]) {
    let Some(lfanew) = read_u32le(b, 0x3c) else {
        return;
    };
    let lfanew = lfanew as usize;
    if b.get(lfanew..lfanew + 4) != Some(b"PE\0\0") {
        return;
    }
    zero(b, lfanew + 8, 4); // COFF TimeDateStamp
    let Some(opt_size) = read_u16le(b, lfanew + 20) else {
        return;
    };
    let opt = lfanew + 24;
    let Some(magic) = read_u16le(b, opt) else {
        return;
    };
    // DataDirectory[] offset inside the optional header: 96 for PE32, 112 for PE32+.
    let data_dir = match magic {
        0x10b => opt + 96,
        0x20b => opt + 112,
        _ => return,
    };
    let Some(debug_rva) = read_u32le(b, data_dir + 8 * PE_DEBUG_DIR) else {
        return;
    };
    let Some(debug_size) = read_u32le(b, data_dir + 8 * PE_DEBUG_DIR + 4) else {
        return;
    };
    let Some(debug_off) = rva_to_offset(b, lfanew, opt, opt_size, debug_rva) else {
        return;
    };
    for i in 0..debug_size as usize / 28 {
        let entry = debug_off + i * 28;
        zero(b, entry + 4, 4); // entry TimeDateStamp
        if read_u32le(b, entry + 12) == Some(PE_DEBUG_TYPE_CODEVIEW) {
            let Some(cv_off) = read_u32le(b, entry + 24) else {
                continue;
            }; // PointerToRawData
            let cv_off = cv_off as usize;
            if b.get(cv_off..cv_off + 4) == Some(b"RSDS") {
                // GUID sits between the RSDS signature and the age.
                zero(b, cv_off + 4, 16);
            }
        }
    }
}

/// Map an RVA to a file offset through the section table. A header-resident
/// RVA (below every section's raw offset) maps to itself.
fn rva_to_offset(b: &[u8], lfanew: usize, opt: usize, opt_size: u16, rva: u32) -> Option<usize> {
    let sections = read_u16le(b, lfanew + 6)?;
    let table = opt + opt_size as usize;
    let mut first_raw: Option<u32> = None;
    for i in 0..sections as usize {
        let s = table + i * 40;
        let (Some(vsize), Some(va), Some(raw)) = (
            read_u32le(b, s + 8),
            read_u32le(b, s + 12),
            read_u32le(b, s + 20),
        ) else {
            return None;
        };
        let rsize = read_u32le(b, s + 16).unwrap_or(vsize);
        first_raw.get_or_insert(raw);
        if rva >= va && rva - va < vsize.max(rsize) {
            return Some((rva - va + raw) as usize);
        }
    }
    match first_raw {
        Some(raw) if rva < raw => Some(rva as usize),
        _ => None,
    }
}

/// `LC_UUID`.
const LC_UUID: u32 = 0x1b;

fn mask_macho(b: &mut [u8]) {
    let magic = read_u32le(b, 0).unwrap_or(0);
    let (is_64, little) = match magic {
        0xfeed_facf => (true, true),
        0xfeed_face => (false, true),
        0xcffa_edfe => (true, false),
        0xcefa_edfe => (false, false),
        _ => return,
    };
    let Some(ncmds) = read_u32(b, 16, little) else {
        return;
    };
    let Some(sizeofcmds) = read_u32(b, 20, little) else {
        return;
    };
    let start = if is_64 { 32 } else { 28 };
    let end = start + sizeofcmds as usize;
    let mut off = start;
    for _ in 0..ncmds {
        if off + 8 > end || off + 8 > b.len() {
            return;
        }
        let Some(cmd) = read_u32(b, off, little) else {
            return;
        };
        let Some(cmdsize) = read_u32(b, off + 4, little) else {
            return;
        };
        if cmdsize < 8 {
            return;
        }
        if cmd == LC_UUID {
            zero(b, off + 8, 16);
        }
        off += cmdsize as usize;
    }
}

/// Zero `len` bytes at `off`. Out-of-range requests are ignored, so a
/// truncated file never panics or masks past its end.
fn zero(b: &mut [u8], off: usize, len: usize) {
    if let Some(range) = b.get_mut(off..off + len) {
        range.fill(0);
    }
}

fn read_u16le(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32le(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u32be(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_u32(b: &[u8], off: usize, little: bool) -> Option<u32> {
    if little { read_u32le(b, off) } else { read_u32be(b, off) }
}

/// Minimal PE32+ image for tests: DOS header, COFF header, one section, an
/// optional header with a debug data directory, one CodeView debug entry,
/// and an RSDS record. Layout mirrors a real image closely enough to
/// exercise every masked field through section-RVA mapping.
#[cfg(test)]
pub(crate) fn pe_fixture(coff_ts: u32, dbg_ts: u32, guid: [u8; 16], code: u8) -> Vec<u8> {
    let mut b = vec![0u8; 0x800];
    b[0..2].copy_from_slice(b"MZ");
    b[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes()); // e_lfanew
    let pe = 0x80;
    b[pe..pe + 4].copy_from_slice(b"PE\0\0");
    b[pe + 4..pe + 6].copy_from_slice(&0x8664u16.to_le_bytes()); // Machine = AMD64
    b[pe + 6..pe + 8].copy_from_slice(&1u16.to_le_bytes()); // NumberOfSections
    b[pe + 8..pe + 12].copy_from_slice(&coff_ts.to_le_bytes()); // TimeDateStamp
    b[pe + 20..pe + 22].copy_from_slice(&240u16.to_le_bytes()); // SizeOfOptionalHeader
    let opt = pe + 24; // 0x98
    b[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes()); // PE32+ magic
    b[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes
    let dd = opt + 112; // 0x108
    b[dd + 48..dd + 52].copy_from_slice(&0x1000u32.to_le_bytes()); // debug dir RVA
    b[dd + 52..dd + 56].copy_from_slice(&28u32.to_le_bytes()); // debug dir size
    let sec = opt + 240; // 0x188
    b[sec + 8..sec + 12].copy_from_slice(&0x400u32.to_le_bytes()); // VirtualSize
    b[sec + 12..sec + 16].copy_from_slice(&0x1000u32.to_le_bytes()); // VirtualAddress
    b[sec + 16..sec + 20].copy_from_slice(&0x400u32.to_le_bytes()); // SizeOfRawData
    b[sec + 20..sec + 24].copy_from_slice(&0x400u32.to_le_bytes()); // PointerToRawData
    // Debug directory entry at file offset 0x400 (RVA 0x1000).
    b[0x404..0x408].copy_from_slice(&dbg_ts.to_le_bytes()); // TimeDateStamp
    b[0x40c..0x410].copy_from_slice(&2u32.to_le_bytes()); // Type = CODEVIEW
    b[0x414..0x418].copy_from_slice(&0x1100u32.to_le_bytes()); // AddressOfRawData
    b[0x418..0x41c].copy_from_slice(&0x500u32.to_le_bytes()); // PointerToRawData
    // RSDS record at file offset 0x500 (RVA 0x1100).
    b[0x500..0x504].copy_from_slice(b"RSDS");
    b[0x504..0x514].copy_from_slice(&guid);
    b[0x600] = code; // stand-in code byte
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pe_mask_zeroes_exactly_the_volatile_fields() {
        let mut bytes = pe_fixture(0x1111_1111, 0x2222_2222, [0xab; 16], 0x90);
        mask_volatile(&mut bytes);
        // COFF TimeDateStamp.
        assert!(bytes[0x88..0x8c].iter().all(|&x| x == 0));
        // Debug entry TimeDateStamp.
        assert!(bytes[0x404..0x408].iter().all(|&x| x == 0));
        // RSDS GUID.
        assert!(bytes[0x504..0x514].iter().all(|&x| x == 0));
        // Everything else, including code and the RSDS signature, is intact.
        assert_eq!(&bytes[0x500..0x504], b"RSDS");
        assert_eq!(bytes[0x600], 0x90);
        assert_eq!(&bytes[0..2], b"MZ");
        assert_eq!(&bytes[0x80..0x84], b"PE\0\0");
    }

    #[test]
    fn truncated_pe_does_not_panic_or_mask() {
        let mut bytes = pe_fixture(0x1111_1111, 0x2222_2222, [0xab; 16], 0x90);
        bytes.truncate(0x100); // header claims sections beyond the file end
        let snapshot = bytes.clone();
        mask_volatile(&mut bytes);
        // COFF timestamp is still in range and still masked; nothing past the
        // truncation point is touched.
        assert_eq!(bytes[0x88..0x8c], [0, 0, 0, 0]);
        bytes[0x88..0x8c].copy_from_slice(&snapshot[0x88..0x8c]);
        assert_eq!(bytes, snapshot);
    }

    #[test]
    fn macho_lc_uuid_is_masked() {
        // 64-bit little-endian Mach-O with one LC_UUID load command.
        let mut b = vec![0u8; 64];
        b[0..4].copy_from_slice(&0xfeed_facf_u32.to_le_bytes());
        b[16..20].copy_from_slice(&1u32.to_le_bytes()); // ncmds
        b[20..24].copy_from_slice(&24u32.to_le_bytes()); // sizeofcmds
        b[32..36].copy_from_slice(&LC_UUID.to_le_bytes());
        b[36..40].copy_from_slice(&24u32.to_le_bytes()); // cmdsize
        b[40..56].fill(0x5a);
        mask_volatile(&mut b);
        assert!(b[40..56].iter().all(|&x| x == 0));
    }

    #[test]
    fn elf_and_unknown_format_left_unmasked() {
        let elf = b"\x7fELF\x02\x01\x01\x00";
        let mut bytes = elf.to_vec();
        mask_volatile(&mut bytes);
        assert_eq!(bytes, elf);

        let raw = [1u8, 2, 3, 4, 5];
        let mut bytes = raw;
        mask_volatile(&mut bytes);
        assert_eq!(bytes, raw);
    }
}
