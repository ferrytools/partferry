//! FAT32 formatter for volumes Windows refuses to format as FAT32 (> 32 GB).
//!
//! Layout follows Microsoft's FAT specification (fatgen103): 32 reserved
//! sectors with boot sector, FSInfo and their backups at sectors 6/7, two
//! FATs, root directory in cluster 2. The data area is aligned to the cluster
//! size. Verified against `fsck.fat` in the tests and `chkdsk` in CI.

use std::io;

use crate::mover::RawDisk;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fat32Layout {
    pub bytes_per_sector: u32,
    pub sectors_per_cluster: u32,
    pub reserved_sectors: u32,
    pub fat_sectors: u32,
    pub total_sectors: u32,
    pub clusters: u32,
}

const MIN_CLUSTERS: u64 = 65_525;
const MAX_CLUSTERS: u64 = 0x0FFF_FFF5;
const NUM_FATS: u64 = 2;

/// Cluster size like Microsoft's defaults for large volumes, reduced for
/// small ones so that the volume still has at least 65 525 clusters.
fn default_cluster_bytes(size: u64) -> u64 {
    const GIB: u64 = 1 << 30;
    match size {
        s if s < 8 * GIB => 4096,
        s if s < 16 * GIB => 8192,
        s if s < 32 * GIB => 16384,
        _ => 32768,
    }
}

pub fn compute_layout(size: u64, bytes_per_sector: u32) -> Result<Fat32Layout, String> {
    let bps = u64::from(bytes_per_sector);
    if !matches!(bytes_per_sector, 512 | 1024 | 2048 | 4096) {
        return Err(format!("Sektorgröße {bytes_per_sector} wird für FAT32 nicht unterstützt"));
    }
    let total = size / bps;
    if total > u64::from(u32::MAX) {
        return Err("FAT32 unterstützt höchstens 2^32 Sektoren".into());
    }
    let mut cluster = default_cluster_bytes(size).max(bps);
    loop {
        let spc = cluster / bps;
        // Size of one FAT in sectors (fat32format / fatgen103 formula).
        let mut reserved = 32u64;
        let fat = (4 * (total - reserved + 2 * spc)) / (spc * bps + 4 * NUM_FATS) + 1;
        // Align the data area to the cluster size.
        let meta = reserved + NUM_FATS * fat;
        reserved += (spc - meta % spc) % spc;
        let data = total.saturating_sub(reserved + NUM_FATS * fat);
        let clusters = data / spc;
        if (MIN_CLUSTERS..=MAX_CLUSTERS).contains(&clusters) {
            return Ok(Fat32Layout {
                bytes_per_sector,
                sectors_per_cluster: spc as u32,
                reserved_sectors: reserved as u32,
                fat_sectors: fat as u32,
                total_sectors: total as u32,
                clusters: clusters as u32,
            });
        }
        if clusters > MAX_CLUSTERS && cluster < 32768 {
            cluster *= 2;
        } else if clusters < MIN_CLUSTERS && cluster > bps {
            cluster /= 2;
        } else {
            return Err(format!("Für {size} Bytes lässt sich kein gültiges FAT32 anlegen"));
        }
    }
}

fn label_bytes(label: Option<&str>) -> [u8; 11] {
    let mut out = [b' '; 11];
    let text = match label {
        Some(l) if !l.is_empty() => l.to_uppercase(),
        _ => "NO NAME".to_string(),
    };
    for (i, b) in text.bytes().filter(|b| b.is_ascii()).take(11).enumerate() {
        out[i] = b;
    }
    out
}

/// Format the byte range `[start, start + size)` of `disk` as FAT32.
pub fn format(
    disk: &mut dyn RawDisk,
    start: u64,
    size: u64,
    bytes_per_sector: u32,
    label: Option<&str>,
    volume_id: u32,
) -> io::Result<Fat32Layout> {
    let l = compute_layout(size, bytes_per_sector).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let bps = bytes_per_sector as usize;
    let hidden = u32::try_from(start / u64::from(bytes_per_sector)).unwrap_or(0);
    let label = label_bytes(label);

    // Boot sector
    let mut boot = vec![0u8; bps];
    boot[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
    boot[3..11].copy_from_slice(b"MSWIN4.1");
    boot[11..13].copy_from_slice(&(bytes_per_sector as u16).to_le_bytes());
    boot[13] = l.sectors_per_cluster as u8;
    boot[14..16].copy_from_slice(&(l.reserved_sectors as u16).to_le_bytes());
    boot[16] = NUM_FATS as u8;
    boot[21] = 0xF8;
    boot[24..26].copy_from_slice(&63u16.to_le_bytes());
    boot[26..28].copy_from_slice(&255u16.to_le_bytes());
    boot[28..32].copy_from_slice(&hidden.to_le_bytes());
    boot[32..36].copy_from_slice(&l.total_sectors.to_le_bytes());
    boot[36..40].copy_from_slice(&l.fat_sectors.to_le_bytes());
    boot[44..48].copy_from_slice(&2u32.to_le_bytes()); // root cluster
    boot[48..50].copy_from_slice(&1u16.to_le_bytes()); // FSInfo sector
    boot[50..52].copy_from_slice(&6u16.to_le_bytes()); // backup boot sector
    boot[64] = 0x80;
    boot[66] = 0x29;
    boot[67..71].copy_from_slice(&volume_id.to_le_bytes());
    boot[71..82].copy_from_slice(&label);
    boot[82..90].copy_from_slice(b"FAT32   ");
    // Minimal boot code: print nothing, halt. The volume is not meant to be booted from BIOS.
    boot[90..93].copy_from_slice(&[0xF4, 0xEB, 0xFD]); // hlt; jmp $-1
    boot[510] = 0x55;
    boot[511] = 0xAA;

    // FSInfo sector
    let mut info = vec![0u8; bps];
    info[0..4].copy_from_slice(&0x4161_5252u32.to_le_bytes());
    info[484..488].copy_from_slice(&0x6141_7272u32.to_le_bytes());
    info[488..492].copy_from_slice(&(l.clusters - 1).to_le_bytes());
    info[492..496].copy_from_slice(&3u32.to_le_bytes());
    info[508..512].copy_from_slice(&0xAA55_0000u32.to_le_bytes());

    // Sector 2 carries only the boot signature (as written by Windows).
    let mut sector2 = vec![0u8; bps];
    sector2[510] = 0x55;
    sector2[511] = 0xAA;

    // Zero reserved area, FATs and the root directory cluster in 1 MiB blocks.
    let cluster_bytes = u64::from(l.sectors_per_cluster) * bps as u64;
    let zero_len = (u64::from(l.reserved_sectors) + NUM_FATS * u64::from(l.fat_sectors)) * bps as u64 + cluster_bytes;
    let zeros = vec![0u8; 1 << 20];
    let mut off = 0;
    while off < zero_len {
        let n = (zero_len - off).min(zeros.len() as u64);
        disk.write_at(start + off, &zeros[..n as usize])?;
        off += n;
    }

    let sector = |n: u64| start + n * bps as u64;
    for base in [0, 6] {
        disk.write_at(sector(base), &boot)?;
        disk.write_at(sector(base + 1), &info)?;
        disk.write_at(sector(base + 2), &sector2)?;
    }

    // First FAT sector: media descriptor, reserved entry, end-of-chain for the root directory.
    let mut fat0 = vec![0u8; bps];
    fat0[0..4].copy_from_slice(&0x0FFF_FFF8u32.to_le_bytes());
    fat0[4..8].copy_from_slice(&0x0FFF_FFFFu32.to_le_bytes());
    fat0[8..12].copy_from_slice(&0x0FFF_FFFFu32.to_le_bytes());
    for f in 0..NUM_FATS {
        disk.write_at(sector(u64::from(l.reserved_sectors) + f * u64::from(l.fat_sectors)), &fat0)?;
    }

    // Root directory: volume label entry.
    if label != *b"NO NAME    " {
        let mut root = vec![0u8; bps];
        root[0..11].copy_from_slice(&label);
        root[11] = 0x08;
        disk.write_at(sector(u64::from(l.reserved_sectors) + NUM_FATS * u64::from(l.fat_sectors)), &root)?;
    }
    disk.flush()?;
    Ok(l)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mover::MemDisk;

    const MIB: u64 = 1 << 20;
    const GIB: u64 = 1 << 30;

    #[test]
    fn layouts_are_valid_across_sizes() {
        for size in [33 * MIB, 100 * MIB, 4 * GIB, 40 * GIB, 500 * GIB, 2047 * GIB] {
            for bps in [512, 4096] {
                let Ok(l) = compute_layout(size, bps) else {
                    assert!(bps == 4096 && size < 300 * MIB, "no layout for {size} / {bps}");
                    continue;
                };
                let spc = u64::from(l.sectors_per_cluster);
                assert!((MIN_CLUSTERS..=MAX_CLUSTERS).contains(&u64::from(l.clusters)), "{size}: {l:?}");
                // FAT must hold all clusters + 2 reserved entries.
                assert!(u64::from(l.fat_sectors) * u64::from(bps) / 4 >= u64::from(l.clusters) + 2);
                // Data area aligned to the cluster size.
                assert_eq!((u64::from(l.reserved_sectors) + 2 * u64::from(l.fat_sectors)) % spc, 0);
                assert!(spc * u64::from(bps) <= 32768);
            }
        }
        assert_eq!(compute_layout(40 * GIB, 512).unwrap().sectors_per_cluster, 64);
        assert!(compute_layout(16 * MIB, 512).is_err());
    }

    #[test]
    fn formatted_volume_is_recognized() {
        let size = 64 * MIB;
        let mut disk = MemDisk(vec![0xAB; (size + 2 * MIB) as usize]);
        format(&mut disk, MIB, size, 512, Some("Daten"), 0x1234_5678).unwrap();
        let vbr = &disk.0[MIB as usize..MIB as usize + 512];
        let probe = crate::fs::probe(vbr).unwrap();
        assert_eq!(probe.filesystem, "FAT32");
        assert_eq!(probe.label.as_deref(), Some("DATEN"));
        assert_eq!(u32::from_le_bytes(vbr[28..32].try_into().unwrap()), 2048, "hidden sectors = start LBA");
        assert_eq!(&disk.0[MIB as usize + 6 * 512..MIB as usize + 7 * 512], vbr, "backup boot sector");
    }

    /// Cross-check with the Linux reference implementation if available.
    #[cfg(unix)]
    #[test]
    fn fsck_fat_accepts_volume() {
        let Ok(out) = std::process::Command::new("fsck.fat").arg("--help").output() else { return };
        let _ = out;
        for (size, bps) in [(48 * MIB, 512u32), (300 * MIB, 4096), (2 * GIB, 512)] {
            let path = std::env::temp_dir().join(format!("partferry-fat32-{}-{size}-{bps}.img", std::process::id()));
            {
                let file = std::fs::File::create(&path).unwrap();
                file.set_len(size).unwrap();
            }
            struct FileDisk(std::fs::File);
            impl RawDisk for FileDisk {
                fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
                    std::os::unix::fs::FileExt::read_exact_at(&self.0, buf, offset)
                }
                fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
                    std::os::unix::fs::FileExt::write_all_at(&self.0, buf, offset)
                }
                fn flush(&mut self) -> io::Result<()> {
                    self.0.sync_all()
                }
            }
            let mut disk = FileDisk(std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap());
            format(&mut disk, 0, size, bps, Some("TEST"), 0xCAFE_F00D).unwrap();
            let out = std::process::Command::new("fsck.fat").args(["-n", "-v"]).arg(&path).output().unwrap();
            std::fs::remove_file(&path).ok();
            let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "fsck.fat failed for {size}/{bps}:\n{text}");
            assert!(text.contains("1 files"), "root directory should only hold the label:\n{text}");
        }
    }
}
