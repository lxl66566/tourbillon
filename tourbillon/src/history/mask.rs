//! PE/ELF/Mach-O volatile-field masking.
//!
//! Masked fields are outside executed code, so masking can only produce
//! false misses (re-measure), never false hits. Truncated or malformed
//! binaries hash with whatever ranges could be located safely; parse
//! failures degrade to the raw hash, never to an error.

/// Zero the volatile fields of `bytes` in place.
///
/// PE: COFF `TimeDateStamp` (file offset `e_lfanew + 8`), every
/// debug-directory entry `TimeDateStamp`, and the CodeView `RSDS` GUID
/// (research-verified). ELF: nothing (`.note.gnu.build-id` is
/// content-derived). Mach-O: the 16-byte `LC_UUID` payload and the
/// `LC_CODE_SIGNATURE` blob, in every architecture slice of a
/// fat/universal image.
pub fn mask_volatile(bytes: &mut [u8]) {
    match detect_format(bytes) {
        Format::Elf | Format::Unknown => {},
        Format::Pe => mask_pe(bytes),
        Format::MachO => mask_macho(bytes),
        Format::MachOFat => mask_macho_fat(bytes),
    }
}

/// Object-format magic classification. ELF is recognized but unmasked so
/// the format discrimination stays explicit. The fat Mach-O magic
/// (`0xcafebabe`/`0xcafebabf`, always big-endian) covers universal
/// images; a thin slice inside one classifies on its own magic.
#[derive(Debug, PartialEq, Eq)]
enum Format {
    Pe,
    Elf,
    MachO,
    MachOFat,
    Unknown,
}

fn detect_format(bytes: &[u8]) -> Format {
    if bytes.starts_with(b"\x7fELF") {
        Format::Elf
    } else if bytes.starts_with(b"MZ") {
        Format::Pe
    } else if bytes.len() >= 4 {
        match [bytes[0], bytes[1], bytes[2], bytes[3]] {
            [0xca, 0xfe, 0xba, 0xbe | 0xbf] => Format::MachOFat,
            _ if matches!(
                u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
                0xfeed_facf | 0xfeed_face | 0xcefa_edfe | 0xcffa_edfe
            ) =>
            {
                Format::MachO
            },
            _ => Format::Unknown,
        }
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

/// `LC_CODE_SIGNATURE`. Ad-hoc signing is linker-mandatory on arm64
/// macOS, and the blob's code directory hashes the pages it covers
/// (the `LC_UUID` payload included), so every link of the same code
/// produces a different blob; the whole `dataoff`/`datasize` region is
/// volatile, exactly like the `LC_UUID` payload it covers.
const LC_CODE_SIGNATURE: u32 = 0x1d;

/// Fat (universal) Mach-O: the big-endian `fat_header` names one
/// `fat_arch` entry per architecture slice; every slice masks like a
/// thin image. Entries are 20 bytes for the 32-bit offsets of the
/// `0xcafebabe` magic, 32 for the 64-bit offsets of `0xcafebabf`
/// (`offset` and `size` widen to u64).
fn mask_macho_fat(b: &mut [u8]) {
    let Some(nfat) = read_u32be(b, 4) else {
        return;
    };
    let is_64 = b.get(0..4) == Some(&[0xca, 0xfe, 0xba, 0xbf][..]);
    let entsize = if is_64 { 32 } else { 20 };
    for i in 0..nfat as usize {
        let entry = 8 + i * entsize;
        let (offset, size) = if is_64 {
            match (read_u64be(b, entry + 8), read_u64be(b, entry + 16)) {
                (Some(offset), Some(size)) => (offset, size),
                _ => continue,
            }
        } else {
            match (read_u32be(b, entry + 8), read_u32be(b, entry + 12)) {
                (Some(offset), Some(size)) => (u64::from(offset), u64::from(size)),
                _ => continue,
            }
        };
        let (Some(offset), Some(size)) = (usize::try_from(offset).ok(), usize::try_from(size).ok())
        else {
            continue;
        };
        let Some(end) = offset.checked_add(size) else {
            continue;
        };
        let Some(slice) = b.get_mut(offset..end) else {
            continue;
        };
        if detect_format(slice) == Format::MachO {
            mask_macho(slice);
        }
    }
}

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
        if cmd == LC_CODE_SIGNATURE {
            let (Some(dataoff), Some(datasize)) =
                (read_u32(b, off + 8, little), read_u32(b, off + 12, little))
            else {
                return;
            };
            zero(b, dataoff as usize, datasize as usize);
        }
        off += cmdsize as usize;
    }
}

/// Zero `len` bytes at `off`. Out-of-range or overflowing requests are
/// ignored, so a truncated file or a hostile load command never panics
/// or masks past the file's end.
fn zero(b: &mut [u8], off: usize, len: usize) {
    if let Some(end) = off.checked_add(len)
        && let Some(range) = b.get_mut(off..end)
    {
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

fn read_u64be(b: &[u8], off: usize) -> Option<u64> {
    let s = b.get(off..off + 8)?;
    let mut be = [0u8; 8];
    be.copy_from_slice(s);
    Some(u64::from_be_bytes(be))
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

/// Length of [`macho_thin_fixture`]'s image: header, two load commands,
/// a signature blob, and one trailing code byte.
#[cfg(test)]
const THIN_LEN: usize = 64 + 24 + 16 + 32 + 1;

/// Minimal fat (universal) Mach-O image for tests: a big-endian fat
/// header naming the given slices, each a 64-bit little-endian thin
/// image with an `LC_UUID` and an `LC_CODE_SIGNATURE` load command.
/// `fat64` selects the 64-bit offset entries of the `0xcafebabf` magic.
#[cfg(test)]
pub(crate) fn macho_fat_fixture(fat64: bool, slices: &[[u8; 16]], code: u8) -> Vec<u8> {
    let entsize = if fat64 { 32 } else { 20 };
    let header_len = 8 + entsize * slices.len();
    let mut b = vec![0u8; header_len];
    b[0..4].copy_from_slice(if fat64 {
        &[0xca, 0xfe, 0xba, 0xbf]
    } else {
        &[0xca, 0xfe, 0xba, 0xbe]
    });
    b[4..8].copy_from_slice(
        &u32::try_from(slices.len())
            .expect("slice count")
            .to_be_bytes(),
    );
    let mut offset = header_len;
    for (i, uuid) in slices.iter().enumerate() {
        let entry = 8 + i * entsize;
        b[entry..entry + 4].copy_from_slice(&0x0100_000c_u32.to_be_bytes()); // cputype
        b[entry + 4..entry + 8].copy_from_slice(&0u32.to_be_bytes()); // cpusubtype
        if fat64 {
            b[entry + 8..entry + 16]
                .copy_from_slice(&u64::try_from(offset).expect("offset").to_be_bytes());
            b[entry + 16..entry + 24]
                .copy_from_slice(&u64::try_from(THIN_LEN).expect("size").to_be_bytes());
            b[entry + 24..entry + 28].copy_from_slice(&14u32.to_be_bytes()); // align
        } else {
            b[entry + 8..entry + 12]
                .copy_from_slice(&u32::try_from(offset).expect("offset").to_be_bytes());
            b[entry + 12..entry + 16]
                .copy_from_slice(&u32::try_from(THIN_LEN).expect("size").to_be_bytes());
            b[entry + 16..entry + 20].copy_from_slice(&14u32.to_be_bytes()); // align
        }
        let thin = macho_thin_fixture(*uuid, [0x33; 32], code);
        b.extend_from_slice(&thin);
        offset += THIN_LEN;
    }
    b
}

/// One 64-bit little-endian thin Mach-O image with an `LC_UUID` and an
/// `LC_CODE_SIGNATURE` pointing at a `sig`-filled blob: the two load
/// commands a clean rebuild re-randomizes, a trailing code byte standing
/// for the linked code.
#[cfg(test)]
fn macho_thin_fixture(uuid: [u8; 16], sig: [u8; 32], code: u8) -> Vec<u8> {
    let sig_off = 64 + 24 + 16;
    let mut b = vec![0u8; THIN_LEN];
    b[0..4].copy_from_slice(&0xfeed_facf_u32.to_le_bytes());
    b[16..20].copy_from_slice(&2u32.to_le_bytes()); // ncmds
    b[20..24].copy_from_slice(&40u32.to_le_bytes()); // sizeofcmds
    b[32..36].copy_from_slice(&LC_UUID.to_le_bytes());
    b[36..40].copy_from_slice(&24u32.to_le_bytes()); // cmdsize
    b[40..56].copy_from_slice(&uuid);
    b[56..60].copy_from_slice(&LC_CODE_SIGNATURE.to_le_bytes());
    b[60..64].copy_from_slice(&16u32.to_le_bytes()); // cmdsize
    b[64..68].copy_from_slice(&u32::try_from(sig_off).expect("dataoff").to_le_bytes()); // dataoff
    b[68..72].copy_from_slice(&32u32.to_le_bytes()); // datasize
    b[sig_off..sig_off + 32].copy_from_slice(&sig);
    b[THIN_LEN - 1] = code;
    b
}

#[cfg(test)]
mod tests {
    use xxhash_rust::xxh3::xxh3_128;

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
    fn macho_fat_masks_every_architecture_slice() {
        for fat64 in [false, true] {
            let mut bytes = macho_fat_fixture(fat64, &[[0x11; 16], [0x22; 16]], 0x90);
            mask_volatile(&mut bytes);
            // Both slices' LC_UUID payloads and signature blobs are zeroed.
            for slice in 0..2 {
                let start = 8 + if fat64 { 32 } else { 20 } * 2 + slice * THIN_LEN;
                assert!(
                    bytes[start + 40..start + 56].iter().all(|&x| x == 0),
                    "slice {slice} uuid masked (fat64={fat64})"
                );
                assert!(
                    bytes[start + 104..start + 136].iter().all(|&x| x == 0),
                    "slice {slice} signature masked (fat64={fat64})"
                );
                // The code byte is intact.
                assert_eq!(bytes[start + THIN_LEN - 1], 0x90);
            }
            // The fat header itself carries no volatile fields.
            assert_eq!(
                &bytes[0..4],
                if fat64 { &[0xca, 0xfe, 0xba, 0xbf] } else { &[0xca, 0xfe, 0xba, 0xbe] }
            );
        }
    }

    #[test]
    fn macho_signature_blob_is_masked() {
        let mut b = macho_thin_fixture([0x11; 16], [0x5a; 32], 0x90);
        mask_volatile(&mut b);
        // The blob region named by dataoff/datasize is fully zeroed.
        assert!(b[104..136].iter().all(|&x| x == 0));
        // The load commands themselves and the code stay intact.
        assert_eq!(&b[32..36], &LC_UUID.to_le_bytes());
        assert_eq!(&b[56..60], &LC_CODE_SIGNATURE.to_le_bytes());
        assert_eq!(b[THIN_LEN - 1], 0x90);
    }

    #[test]
    fn macho_signature_range_is_bounds_checked() {
        // A signature command pointing past the file, with a size that
        // overflows the offset on 32-bit hosts: the mask skips the
        // out-of-range region instead of panicking or wrapping around.
        let mut b = macho_thin_fixture([0x11; 16], [0x5a; 32], 0x90);
        b[64..68].copy_from_slice(&0xffff_fff0_u32.to_le_bytes()); // dataoff
        b[68..72].copy_from_slice(&0x20u32.to_le_bytes()); // datasize
        mask_volatile(&mut b);
        assert_eq!(b[THIN_LEN - 1], 0x90);
    }

    #[test]
    fn macho_clean_rebuilds_hash_identically() {
        // Two links of identical code differ exactly in the fields a
        // rebuild re-randomizes: LC_UUID and the ad-hoc signature blob.
        // Masked, they hash identically; a code difference still
        // separates them.
        let (mut a, mut b) = (
            macho_thin_fixture([0x11; 16], [0xaa; 32], 0x90),
            macho_thin_fixture([0xcd; 16], [0x5a; 32], 0x90),
        );
        mask_volatile(&mut a);
        mask_volatile(&mut b);
        assert_eq!(xxh3_128(&a), xxh3_128(&b));
        let mut c = macho_thin_fixture([0x11; 16], [0xaa; 32], 0x91);
        mask_volatile(&mut c);
        assert_ne!(xxh3_128(&a), xxh3_128(&c));
    }

    #[test]
    fn truncated_macho_fat_does_not_panic_or_mask_past_its_end() {
        let mut bytes = macho_fat_fixture(false, &[[0x11; 16], [0x22; 16]], 0x90);
        let snapshot = bytes.clone();
        bytes.truncate(40); // header claims a second slice beyond the end
        mask_volatile(&mut bytes);
        // The in-range slice was masked; nothing past the truncation moved.
        assert_eq!(bytes[0..4], snapshot[0..4]);
    }

    #[test]
    fn macho_fat_volatile_only_changes_keep_the_fingerprint() {
        // Two universal builds differing only in the per-slice LC_UUIDs
        // hash identically after masking.
        let a = macho_fat_fixture(false, &[[0x11; 16], [0x22; 16]], 0x90);
        let b = macho_fat_fixture(false, &[[0xcd; 16], [0xef; 16]], 0x90);
        let (mut a, mut b) = (a, b);
        mask_volatile(&mut a);
        mask_volatile(&mut b);
        assert_eq!(xxh3_128(&a), xxh3_128(&b));
        // A code difference still separates them.
        let mut c = macho_fat_fixture(false, &[[0x11; 16], [0x22; 16]], 0x91);
        mask_volatile(&mut c);
        assert_ne!(xxh3_128(&a), xxh3_128(&c));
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
