//! Platform independent GPT / MBR parser working on any [`BlockSource`].
//!
//! On Windows the live view comes from `IOCTL_DISK_GET_DRIVE_LAYOUT_EX`
//! (no admin rights needed). This parser is used for disk images, tests,
//! and – once write support lands – to verify tables before and after a change.

use std::fmt;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::fs;
use crate::model::{
    compute_logical_unallocated, compute_unallocated, Disk, Partition, PartitionRole, PartitionStyle, Region,
};
use crate::types::{gpt_type_info, guid_to_string, is_mbr_extended, mbr_type_info};

#[derive(Debug)]
pub enum TableError {
    Io(std::io::Error),
    Corrupt(String),
}

impl fmt::Display for TableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TableError::Io(e) => write!(f, "I/O error: {e}"),
            TableError::Corrupt(m) => write!(f, "corrupt partition table: {m}"),
        }
    }
}

impl std::error::Error for TableError {}

impl From<std::io::Error> for TableError {
    fn from(e: std::io::Error) -> Self {
        TableError::Io(e)
    }
}

/// Read-only random access to a disk or disk image.
pub trait BlockSource {
    fn size(&self) -> u64;
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<()>;
}

/// A raw disk image file (`.img`, flat `.vhd` data, `dd` dumps).
pub struct FileSource {
    file: File,
    size: u64,
}

impl FileSource {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        Ok(Self { file, size })
    }
}

impl BlockSource for FileSource {
    fn size(&self) -> u64 {
        self.size
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read_exact(buf)
    }
}

/// In-memory source, used by tests.
impl BlockSource for Vec<u8> {
    fn size(&self) -> u64 {
        self.len() as u64
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        let start = usize::try_from(offset).map_err(|_| std::io::ErrorKind::UnexpectedEof)?;
        let end = start.checked_add(buf.len()).ok_or(std::io::ErrorKind::UnexpectedEof)?;
        let src = self.get(start..end).ok_or(std::io::ErrorKind::UnexpectedEof)?;
        buf.copy_from_slice(src);
        Ok(())
    }
}

/// Parse the partition table of `src`. `sector_size` may be `None`, in which
/// case 512 and 4096 byte sectors are tried (GPT signature decides).
pub fn read_disk(src: &mut dyn BlockSource, path: &str, sector_size: Option<u32>) -> Result<Disk, TableError> {
    let sizes: Vec<u32> = match sector_size {
        Some(s) => vec![s],
        None => vec![512, 4096],
    };

    let mut mbr = [0u8; 512];
    if src.size() >= 512 {
        src.read_at(0, &mut mbr)?;
    }
    let has_mbr = mbr[510] == 0x55 && mbr[511] == 0xAA;
    let protective = has_mbr && (0..4).any(|i| mbr[446 + i * 16 + 4] == 0xEE);

    if protective || !has_mbr {
        for &ss in &sizes {
            if let Some(disk) = try_gpt(src, path, ss)? {
                return Ok(disk);
            }
        }
    }

    let ss = sizes[0];
    if has_mbr && !protective {
        return read_mbr(src, path, ss, &mbr);
    }
    if protective {
        return Err(TableError::Corrupt("protective MBR present but no valid GPT header found".into()));
    }

    Ok(Disk {
        number: None,
        path: path.to_string(),
        model: None,
        bus_type: None,
        removable: false,
        size_bytes: src.size(),
        sector_size: ss,
        style: PartitionStyle::Raw,
        disk_id: None,
        is_system_disk: false,
        partitions: vec![],
        unallocated: compute_unallocated(&[], 0, src.size()),
    })
}

fn le_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn le_u64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

fn guid_at(b: &[u8], o: usize) -> [u8; 16] {
    b[o..o + 16].try_into().unwrap()
}

/// Parse a GPT header + entry array at `lba`. Returns `Ok(None)` if there is
/// no valid header there (wrong signature or CRC).
/// Raw GPT header sector and entry array.
type RawGpt = (Vec<u8>, Vec<u8>);

fn parse_gpt_header(src: &mut dyn BlockSource, lba: u64, ss: u32) -> Result<Option<RawGpt>, TableError> {
    let ss64 = u64::from(ss);
    if (lba + 1) * ss64 > src.size() {
        return Ok(None);
    }
    let mut hdr = vec![0u8; ss as usize];
    src.read_at(lba * ss64, &mut hdr)?;
    if &hdr[0..8] != b"EFI PART" {
        return Ok(None);
    }
    let hdr_size = le_u32(&hdr, 12) as usize;
    if !(92..=ss as usize).contains(&hdr_size) {
        return Ok(None);
    }
    let stored_crc = le_u32(&hdr, 16);
    let mut tmp = hdr[..hdr_size].to_vec();
    tmp[16..20].fill(0);
    if crc32fast::hash(&tmp) != stored_crc {
        return Ok(None);
    }

    let entries_lba = le_u64(&hdr, 72);
    let count = le_u32(&hdr, 80) as usize;
    let entry_size = le_u32(&hdr, 84) as usize;
    if entry_size < 128 || count > 1024 || entry_size > 4096 {
        return Err(TableError::Corrupt(format!("implausible GPT entry array ({count} × {entry_size} bytes)")));
    }
    let mut entries = vec![0u8; count * entry_size];
    src.read_at(entries_lba * ss64, &mut entries)?;
    if crc32fast::hash(&entries) != le_u32(&hdr, 88) {
        return Ok(None);
    }
    Ok(Some((hdr, entries)))
}

fn try_gpt(src: &mut dyn BlockSource, path: &str, ss: u32) -> Result<Option<Disk>, TableError> {
    let ss64 = u64::from(ss);
    let primary = parse_gpt_header(src, 1, ss)?;
    let (hdr, entries) = match primary {
        Some(v) => v,
        None => {
            // Fall back to the backup header in the last sector.
            let last_lba = src.size() / ss64;
            if last_lba < 2 {
                return Ok(None);
            }
            match parse_gpt_header(src, last_lba - 1, ss)? {
                Some(v) => v,
                None => return Ok(None),
            }
        }
    };

    let first_usable = le_u64(&hdr, 40) * ss64;
    let last_usable = (le_u64(&hdr, 48) + 1) * ss64;
    let entry_size = le_u32(&hdr, 84) as usize;

    let mut partitions = Vec::new();
    for (i, e) in entries.chunks_exact(entry_size).enumerate() {
        let type_guid = guid_at(e, 0);
        if type_guid == [0u8; 16] {
            continue;
        }
        let first = le_u64(e, 32);
        let last = le_u64(e, 40);
        if last < first {
            return Err(TableError::Corrupt(format!("GPT entry {} ends before it starts", i + 1)));
        }
        let name_units: Vec<u16> =
            e[56..128].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|&u| u != 0).collect();
        let name = String::from_utf16_lossy(&name_units);
        let type_id = guid_to_string(&type_guid);
        let (type_name, role) = gpt_type_info(&type_id);

        partitions.push(Partition {
            number: (i + 1) as u32,
            start_bytes: first * ss64,
            size_bytes: (last - first + 1) * ss64,
            type_id,
            type_name,
            role,
            name: (!name.is_empty()).then_some(name),
            unique_id: Some(guid_to_string(&guid_at(e, 16))),
            gpt_attributes: Some(le_u64(e, 48)),
            ..Default::default()
        });
    }

    probe_filesystems(src, &mut partitions);
    let unallocated = compute_unallocated(&partitions, first_usable, last_usable);
    Ok(Some(Disk {
        number: None,
        path: path.to_string(),
        model: None,
        bus_type: None,
        removable: false,
        size_bytes: src.size(),
        sector_size: ss,
        style: PartitionStyle::Gpt,
        disk_id: Some(guid_to_string(&guid_at(&hdr, 56))),
        is_system_disk: false,
        partitions,
        unallocated,
    }))
}

fn read_mbr(src: &mut dyn BlockSource, path: &str, ss: u32, mbr: &[u8; 512]) -> Result<Disk, TableError> {
    let ss64 = u64::from(ss);
    let mut partitions = Vec::new();
    let mut extended_start: Option<u64> = None;

    for i in 0..4 {
        let e = &mbr[446 + i * 16..446 + (i + 1) * 16];
        let ptype = e[4];
        if ptype == 0 {
            continue;
        }
        let start_lba = u64::from(le_u32(e, 8));
        let sectors = u64::from(le_u32(e, 12));
        let (type_name, role) = mbr_type_info(ptype);
        if is_mbr_extended(ptype) {
            extended_start = Some(start_lba);
        }
        partitions.push(Partition {
            number: (i + 1) as u32,
            start_bytes: start_lba * ss64,
            size_bytes: sectors * ss64,
            type_id: format!("0x{ptype:02X}"),
            type_name,
            role,
            active: e[0] == 0x80,
            ..Default::default()
        });
    }

    if let Some(ext) = extended_start {
        read_logical(src, ss, ext, &mut partitions)?;
    }

    probe_filesystems(src, &mut partitions);
    let mut unallocated = compute_unallocated(&partitions, ss64, src.size());
    if let Some(ext) = partitions.iter().find(|p| p.role == PartitionRole::Extended) {
        let region = Region { start_bytes: ext.start_bytes, size_bytes: ext.size_bytes, logical: false };
        unallocated.extend(compute_logical_unallocated(&partitions, &region));
        unallocated.sort_by_key(|r| r.start_bytes);
    }
    Ok(Disk {
        number: None,
        path: path.to_string(),
        model: None,
        bus_type: None,
        removable: false,
        size_bytes: src.size(),
        sector_size: ss,
        style: PartitionStyle::Mbr,
        disk_id: Some(format!("0x{:08X}", le_u32(mbr, 440))),
        is_system_disk: false,
        partitions,
        unallocated,
    })
}

/// Walk the EBR chain of an extended partition. Logical partitions are
/// numbered from 5 like Linux does.
fn read_logical(
    src: &mut dyn BlockSource,
    ss: u32,
    ext_start: u64,
    out: &mut Vec<Partition>,
) -> Result<(), TableError> {
    let ss64 = u64::from(ss);
    let mut ebr_lba = ext_start;
    let mut number = 5;
    let mut seen = std::collections::HashSet::new();

    while seen.insert(ebr_lba) {
        if seen.len() > 128 {
            return Err(TableError::Corrupt("EBR chain too long".into()));
        }
        let mut ebr = [0u8; 512];
        src.read_at(ebr_lba * ss64, &mut ebr)?;
        if ebr[510] != 0x55 || ebr[511] != 0xAA {
            return Err(TableError::Corrupt(format!("missing EBR signature at LBA {ebr_lba}")));
        }
        let e0 = &ebr[446..462];
        if e0[4] != 0 {
            let start = ebr_lba + u64::from(le_u32(e0, 8));
            let (type_name, role) = mbr_type_info(e0[4]);
            out.push(Partition {
                number,
                start_bytes: start * ss64,
                size_bytes: u64::from(le_u32(e0, 12)) * ss64,
                type_id: format!("0x{:02X}", e0[4]),
                type_name,
                role,
                logical: true,
                ..Default::default()
            });
            number += 1;
        }
        let e1 = &ebr[462..478];
        if e1[4] == 0 || !is_mbr_extended(e1[4]) {
            break;
        }
        ebr_lba = ext_start + u64::from(le_u32(e1, 8));
    }
    Ok(())
}

fn probe_filesystems(src: &mut dyn BlockSource, partitions: &mut [Partition]) {
    let mut vbr = [0u8; 512];
    for p in partitions.iter_mut() {
        if matches!(p.role, PartitionRole::Extended | PartitionRole::Protective | PartitionRole::MicrosoftReserved) {
            continue;
        }
        if p.start_bytes + 512 > src.size() || src.read_at(p.start_bytes, &mut vbr).is_err() {
            continue;
        }
        if let Some(probe) = fs::probe(&vbr) {
            p.filesystem = Some(probe.filesystem.to_string());
            p.label = probe.label;
        }
    }
}

#[cfg(test)]
pub(crate) mod builder {
    //! Builds synthetic disk images for tests (and later for the write path's
    //! round-trip checks).
    use crate::types::guid_from_str;

    pub struct GptPart<'a> {
        pub type_guid: &'a str,
        pub unique_guid: &'a str,
        pub first_lba: u64,
        pub last_lba: u64,
        pub name: &'a str,
    }

    pub fn gpt_image(size: usize, ss: usize, parts: &[GptPart]) -> Vec<u8> {
        let mut img = vec![0u8; size];
        let total_lba = (size / ss) as u64;

        // Protective MBR
        let e = 446;
        img[e + 4] = 0xEE;
        img[e + 8..e + 12].copy_from_slice(&1u32.to_le_bytes());
        img[e + 12..e + 16].copy_from_slice(&((total_lba - 1).min(u32::MAX as u64) as u32).to_le_bytes());
        img[510] = 0x55;
        img[511] = 0xAA;

        let entries_per_array = 128usize;
        let entry_size = 128usize;
        let array_bytes = entries_per_array * entry_size;
        let array_lbas = (array_bytes / ss) as u64;
        let mut entries = vec![0u8; array_bytes];
        for (i, p) in parts.iter().enumerate() {
            let o = i * entry_size;
            entries[o..o + 16].copy_from_slice(&guid_from_str(p.type_guid).unwrap());
            entries[o + 16..o + 32].copy_from_slice(&guid_from_str(p.unique_guid).unwrap());
            entries[o + 32..o + 40].copy_from_slice(&p.first_lba.to_le_bytes());
            entries[o + 40..o + 48].copy_from_slice(&p.last_lba.to_le_bytes());
            for (j, u) in p.name.encode_utf16().enumerate() {
                entries[o + 56 + j * 2..o + 58 + j * 2].copy_from_slice(&u.to_le_bytes());
            }
        }
        let entries_crc = crc32fast::hash(&entries);

        let first_usable = 2 + array_lbas;
        let last_usable = total_lba - 2 - array_lbas;
        let disk_guid = guid_from_str("11111111-2222-3333-4444-555555555555").unwrap();

        let mk_header = |my_lba: u64, alt_lba: u64, entries_lba: u64| {
            let mut h = vec![0u8; 92];
            h[0..8].copy_from_slice(b"EFI PART");
            h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
            h[12..16].copy_from_slice(&92u32.to_le_bytes());
            h[24..32].copy_from_slice(&my_lba.to_le_bytes());
            h[32..40].copy_from_slice(&alt_lba.to_le_bytes());
            h[40..48].copy_from_slice(&first_usable.to_le_bytes());
            h[48..56].copy_from_slice(&last_usable.to_le_bytes());
            h[56..72].copy_from_slice(&disk_guid);
            h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
            h[80..84].copy_from_slice(&(entries_per_array as u32).to_le_bytes());
            h[84..88].copy_from_slice(&(entry_size as u32).to_le_bytes());
            h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
            let crc = crc32fast::hash(&h);
            h[16..20].copy_from_slice(&crc.to_le_bytes());
            h
        };

        let primary = mk_header(1, total_lba - 1, 2);
        img[ss..ss + 92].copy_from_slice(&primary);
        img[2 * ss..2 * ss + array_bytes].copy_from_slice(&entries);

        let backup_entries_lba = total_lba - 1 - array_lbas;
        let backup = mk_header(total_lba - 1, 1, backup_entries_lba);
        let b = ((total_lba - 1) as usize) * ss;
        img[b..b + 92].copy_from_slice(&backup);
        let be = (backup_entries_lba as usize) * ss;
        img[be..be + array_bytes].copy_from_slice(&entries);
        img
    }

    pub fn write_mbr_entry(sector: &mut [u8], slot: usize, ptype: u8, start_lba: u32, sectors: u32, active: bool) {
        let e = 446 + slot * 16;
        sector[e] = if active { 0x80 } else { 0 };
        sector[e + 4] = ptype;
        sector[e + 8..e + 12].copy_from_slice(&start_lba.to_le_bytes());
        sector[e + 12..e + 16].copy_from_slice(&sectors.to_le_bytes());
        sector[510] = 0x55;
        sector[511] = 0xAA;
    }
}

#[cfg(test)]
mod tests {
    use super::builder::*;
    use super::*;
    use crate::fs::testdata;
    use crate::model::MIB;
    use crate::types::*;

    const SIZE: usize = 64 * MIB as usize;

    fn windows_like_gpt(ss: usize) -> Vec<u8> {
        let lba = |bytes: u64| bytes / ss as u64;
        let parts = [
            GptPart {
                type_guid: GPT_EFI_SYSTEM,
                unique_guid: "AAAAAAAA-0000-0000-0000-000000000001",
                first_lba: lba(MIB),
                last_lba: lba(5 * MIB) - 1,
                name: "EFI system partition",
            },
            GptPart {
                type_guid: GPT_MS_RESERVED,
                unique_guid: "AAAAAAAA-0000-0000-0000-000000000002",
                first_lba: lba(5 * MIB),
                last_lba: lba(6 * MIB) - 1,
                name: "Microsoft reserved partition",
            },
            GptPart {
                type_guid: GPT_BASIC_DATA,
                unique_guid: "AAAAAAAA-0000-0000-0000-000000000003",
                first_lba: lba(6 * MIB),
                last_lba: lba(50 * MIB) - 1,
                name: "Basic data partition",
            },
            GptPart {
                type_guid: GPT_WINDOWS_RECOVERY,
                unique_guid: "AAAAAAAA-0000-0000-0000-000000000004",
                first_lba: lba(50 * MIB),
                last_lba: lba(55 * MIB) - 1,
                name: "",
            },
        ];
        let mut img = gpt_image(SIZE, ss, &parts);
        let fat = testdata::fat32("SYSTEM");
        img[MIB as usize..MIB as usize + 512].copy_from_slice(&fat);
        let ntfs = testdata::ntfs();
        img[6 * MIB as usize..6 * MIB as usize + 512].copy_from_slice(&ntfs);
        img[50 * MIB as usize..50 * MIB as usize + 512].copy_from_slice(&ntfs);
        img
    }

    #[test]
    fn parses_windows_style_gpt() {
        let mut img = windows_like_gpt(512);
        let disk = read_disk(&mut img, "test.img", None).unwrap();
        assert_eq!(disk.style, PartitionStyle::Gpt);
        assert_eq!(disk.sector_size, 512);
        assert_eq!(disk.disk_id.as_deref(), Some("11111111-2222-3333-4444-555555555555"));
        assert_eq!(disk.partitions.len(), 4);

        let efi = &disk.partitions[0];
        assert_eq!(efi.role, PartitionRole::EfiSystem);
        assert_eq!(efi.filesystem.as_deref(), Some("FAT32"));
        assert_eq!(efi.label.as_deref(), Some("SYSTEM"));
        assert_eq!(efi.size_bytes, 4 * MIB);
        assert_eq!(efi.name.as_deref(), Some("EFI system partition"));

        assert_eq!(disk.partitions[1].role, PartitionRole::MicrosoftReserved);
        assert_eq!(disk.partitions[1].filesystem, None);
        assert_eq!(disk.partitions[2].filesystem.as_deref(), Some("NTFS"));
        assert_eq!(disk.partitions[3].role, PartitionRole::Recovery);
        assert_eq!(disk.partitions[3].name, None);

        // Free space after the recovery partition up to the backup GPT.
        assert_eq!(disk.unallocated.len(), 1);
        assert_eq!(disk.unallocated[0].start_bytes, 55 * MIB);
        assert_eq!(disk.unallocated[0].size_bytes, 8 * MIB);
    }

    #[test]
    fn detects_4k_sector_gpt() {
        let mut img = windows_like_gpt(4096);
        let disk = read_disk(&mut img, "4k.img", None).unwrap();
        assert_eq!(disk.sector_size, 4096);
        assert_eq!(disk.partitions.len(), 4);
        assert_eq!(disk.partitions[2].start_bytes, 6 * MIB);
    }

    #[test]
    fn falls_back_to_backup_gpt_header() {
        let mut img = windows_like_gpt(512);
        img[512..520].copy_from_slice(b"BROKEN!!");
        let disk = read_disk(&mut img, "test.img", None).unwrap();
        assert_eq!(disk.style, PartitionStyle::Gpt);
        assert_eq!(disk.partitions.len(), 4);
    }

    #[test]
    fn rejects_gpt_with_bad_entry_crc() {
        let mut img = windows_like_gpt(512);
        // Corrupt primary and backup entry arrays.
        img[2 * 512 + 40] ^= 0xFF;
        let backup_entries = SIZE - 512 - 128 * 128;
        img[backup_entries + 40] ^= 0xFF;
        assert!(matches!(read_disk(&mut img, "x", Some(512)), Err(TableError::Corrupt(_))));
    }

    #[test]
    fn parses_mbr_with_logical_partitions() {
        let ss = 512u32;
        let mut img = vec![0u8; SIZE];
        let mib_lba = (MIB / 512) as u32;

        let mut mbr = [0u8; 512];
        write_mbr_entry(&mut mbr, 0, 0x07, mib_lba, 20 * mib_lba, true);
        write_mbr_entry(&mut mbr, 1, 0x0F, 21 * mib_lba, 30 * mib_lba, false);
        mbr[440..444].copy_from_slice(&0xCAFE_F00Du32.to_le_bytes());
        img[..512].copy_from_slice(&mbr);

        // EBR 1 at extended start: logical #5 (FAT32) + link to EBR 2.
        let ext = 21 * mib_lba;
        let mut ebr1 = [0u8; 512];
        write_mbr_entry(&mut ebr1, 0, 0x0C, 2048, 10 * mib_lba - 2048, false);
        write_mbr_entry(&mut ebr1, 1, 0x05, 10 * mib_lba, 10 * mib_lba, false);
        img[ext as usize * 512..ext as usize * 512 + 512].copy_from_slice(&ebr1);

        // EBR 2: logical #6 (Linux).
        let ebr2_lba = ext + 10 * mib_lba;
        let mut ebr2 = [0u8; 512];
        write_mbr_entry(&mut ebr2, 0, 0x83, 2048, 10 * mib_lba - 2048, false);
        img[ebr2_lba as usize * 512..ebr2_lba as usize * 512 + 512].copy_from_slice(&ebr2);

        let ntfs = testdata::ntfs();
        img[MIB as usize..MIB as usize + 512].copy_from_slice(&ntfs);
        let fat_off = (ext as usize + 2048) * 512;
        img[fat_off..fat_off + 512].copy_from_slice(&testdata::fat32("DATEN"));

        let disk = read_disk(&mut img, "mbr.img", Some(ss)).unwrap();
        assert_eq!(disk.style, PartitionStyle::Mbr);
        assert_eq!(disk.disk_id.as_deref(), Some("0xCAFEF00D"));
        let numbers: Vec<u32> = disk.partitions.iter().map(|p| p.number).collect();
        assert_eq!(numbers, vec![1, 2, 5, 6]);
        assert!(disk.partitions[0].active);
        assert_eq!(disk.partitions[0].filesystem.as_deref(), Some("NTFS"));
        assert_eq!(disk.partitions[1].role, PartitionRole::Extended);
        assert!(disk.partitions[2].logical);
        assert_eq!(disk.partitions[2].label.as_deref(), Some("DATEN"));
        assert_eq!(disk.partitions[3].role, PartitionRole::Linux);
        // Free space inside the extended partition (41..51 MiB, logical only)
        // and after it (51..64 MiB, primary).
        let gaps: Vec<(u64, u64, bool)> =
            disk.unallocated.iter().map(|r| (r.start_bytes / MIB, r.size_bytes / MIB, r.logical)).collect();
        assert_eq!(gaps, vec![(41, 10, true), (51, 13, false)]);
    }

    #[test]
    fn ebr_loop_is_detected_not_hung() {
        let mut img = vec![0u8; SIZE];
        let mut mbr = [0u8; 512];
        write_mbr_entry(&mut mbr, 0, 0x0F, 2048, 4096, false);
        img[..512].copy_from_slice(&mbr);
        let mut ebr = [0u8; 512];
        // Link pointing back to itself.
        write_mbr_entry(&mut ebr, 1, 0x05, 0, 2048, false);
        img[2048 * 512..2049 * 512].copy_from_slice(&ebr);
        let disk = read_disk(&mut img, "loop.img", Some(512)).unwrap();
        assert_eq!(disk.partitions.len(), 1);
    }

    #[test]
    fn empty_disk_is_raw() {
        let mut img = vec![0u8; SIZE];
        let disk = read_disk(&mut img, "raw.img", None).unwrap();
        assert_eq!(disk.style, PartitionStyle::Raw);
        assert_eq!(disk.unallocated[0].size_bytes, SIZE as u64);
    }
}
