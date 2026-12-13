//! Crash-safe partition move: the platform independent core.
//!
//! A move copies `size` bytes from `old_start` to `new_start` on the same disk.
//! Source and destination may overlap. The copy is made restartable after a
//! power loss at *any* point by three rules:
//!
//! 1. **Direction.** Moving left copies front-to-back, moving right copies
//!    back-to-front, so a chunk's destination only ever overwrites source data
//!    that has already been copied.
//! 2. **Chunk size ≤ shift.** A chunk's destination never overlaps its own
//!    source, so a torn (half written) chunk can simply be written again.
//! 3. **Checkpoint interval ≤ shift.** After an interruption the copy restarts
//!    at the last checkpoint. Everything written since then lies within one
//!    shift distance, so the source data of every chunk that is redone is still
//!    intact.
//!
//! The journal records the checkpoint; it is written (and flushed) only after
//! the data up to that checkpoint has been flushed to the disk.

use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::model::MIB;

pub const MAX_CHUNK: u64 = 4 * MIB;
pub const MAX_CHECKPOINT_INTERVAL: u64 = 64 * MIB;

/// GPT type used while a move is in progress. Windows does not mount
/// partitions of unknown type, so an interrupted move is left alone (no
/// automount, no chkdsk) until Partferry resumes it.
pub const MOVE_IN_PROGRESS_GPT_TYPE: &str = "7A3D9F51-6C2E-4B8A-9E1D-50415254464D";
/// MBR type byte used while a move is in progress ("reserved for local use").
pub const MOVE_IN_PROGRESS_MBR_TYPE: u8 = 0x7F;

/// Random-access raw disk with explicit flush.
pub trait RawDisk {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()>;
    /// Must not return before written data is on stable storage.
    fn flush(&mut self) -> io::Result<()>;
}

/// Geometry of one move, including the chunking derived from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyPlan {
    pub old_start: u64,
    pub new_start: u64,
    pub size: u64,
    pub sector_size: u32,
    pub chunk: u64,
    pub interval: u64,
}

impl CopyPlan {
    pub fn new(old_start: u64, new_start: u64, size: u64, sector_size: u32) -> Result<Self, String> {
        Self::with_limits(old_start, new_start, size, sector_size, MAX_CHUNK, MAX_CHECKPOINT_INTERVAL)
    }

    pub fn with_limits(
        old_start: u64,
        new_start: u64,
        size: u64,
        sector_size: u32,
        max_chunk: u64,
        max_interval: u64,
    ) -> Result<Self, String> {
        let ss = u64::from(sector_size);
        if ss == 0 || !ss.is_power_of_two() {
            return Err(format!("invalid sector size {sector_size}"));
        }
        if [old_start, new_start, size].iter().any(|v| !v.is_multiple_of(ss)) {
            return Err("move offsets and size must be sector aligned".into());
        }
        let shift = old_start.abs_diff(new_start);
        if shift == 0 || size == 0 {
            return Err("nothing to move".into());
        }
        let chunk = (max_chunk.min(shift) / ss * ss).max(ss);
        let interval = (max_interval.min(shift) / chunk).max(1) * chunk;
        Ok(Self { old_start, new_start, size, sector_size, chunk, interval })
    }

    pub fn moves_left(&self) -> bool {
        self.new_start < self.old_start
    }

    /// Offset (relative to the partition start) and length of the chunk that
    /// begins after `done` bytes have been copied in copy order.
    fn chunk_at(&self, done: u64) -> (u64, u64) {
        let len = self.chunk.min(self.size - done);
        if self.moves_left() {
            (done, len)
        } else {
            (self.size - done - len, len)
        }
    }
}

/// Test hook: stop the copy abruptly (simulating a crash) once `after` bytes
/// are done, optionally leaving the next chunk half written.
#[derive(Debug, Clone, Copy)]
pub struct CrashAfter {
    pub after: u64,
    pub torn_write: bool,
}

#[derive(Debug)]
pub enum CopyError {
    Io(io::Error),
    /// Only produced by the test hook.
    SimulatedCrash,
}

impl From<io::Error> for CopyError {
    fn from(e: io::Error) -> Self {
        CopyError::Io(e)
    }
}

/// Copy from `done` (a checkpoint, or 0) to the end. `checkpoint` is called
/// with the new progress after the data up to it has been flushed.
pub fn copy_range(
    disk: &mut dyn RawDisk,
    plan: &CopyPlan,
    mut done: u64,
    checkpoint: &mut dyn FnMut(u64) -> io::Result<()>,
    crash: Option<CrashAfter>,
) -> Result<(), CopyError> {
    if done > plan.size || (!done.is_multiple_of(plan.chunk) && done != plan.size) {
        return Err(CopyError::Io(io::Error::new(io::ErrorKind::InvalidInput, "checkpoint not on the chunk grid")));
    }
    let mut buf = vec![0u8; plan.chunk as usize];
    let mut since_checkpoint = 0;
    while done < plan.size {
        let (rel, len) = plan.chunk_at(done);
        let data = &mut buf[..len as usize];
        disk.read_at(plan.old_start + rel, data)?;

        if let Some(c) = crash {
            if done >= c.after {
                if c.torn_write {
                    let half = (len / 2 / u64::from(plan.sector_size)) * u64::from(plan.sector_size);
                    disk.write_at(plan.new_start + rel, &data[..half as usize])?;
                    disk.flush()?;
                }
                return Err(CopyError::SimulatedCrash);
            }
        }

        disk.write_at(plan.new_start + rel, data)?;
        done += len;
        since_checkpoint += len;
        if since_checkpoint >= plan.interval || done == plan.size {
            disk.flush()?;
            checkpoint(done)?;
            since_checkpoint = 0;
        }
    }
    Ok(())
}

// ----------------------------------------------------------------- progress

/// One console line for the boot environment, e.g.
/// `[##########----------]  50 %   12,3 GB von 24,6 GB   180 MB/s   noch ca. 1 min`.
/// Plain ASCII, because the WinPE console font may lack block characters.
///
/// `copied` is what this run copied in `elapsed_secs` (less than `done` after a
/// resume); speed and remaining time are based on it.
pub fn progress_line(done: u64, total: u64, copied: u64, elapsed_secs: f64) -> String {
    const WIDTH: usize = 30;
    let fraction = if total == 0 { 1.0 } else { (done as f64 / total as f64).clamp(0.0, 1.0) };
    let filled = (fraction * WIDTH as f64).round() as usize;
    let bar = format!("{}{}", "#".repeat(filled), "-".repeat(WIDTH - filled));
    let mut line = format!(
        "[{bar}] {:>3} %   {} von {}",
        (fraction * 100.0).floor() as u32,
        crate::plan::fmt_size(done),
        crate::plan::fmt_size(total)
    );
    if elapsed_secs >= 2.0 && copied > 0 && done < total {
        let rate = copied as f64 / elapsed_secs;
        let remaining = (total - done) as f64 / rate;
        line.push_str(&format!("   {}/s   noch ca. {}", crate::plan::fmt_size(rate as u64), fmt_duration(remaining)));
    }
    line
}

fn fmt_duration(secs: f64) -> String {
    let s = secs.ceil() as u64;
    match s {
        0..=59 => "1 min".to_string(),
        60..=3599 => format!("{} min", s.div_ceil(60)),
        _ => format!("{} h {:02} min", s / 3600, (s % 3600).div_ceil(60).min(59)),
    }
}

// ------------------------------------------------------------------ journal

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MoveState {
    /// Journal written, partition table not yet touched.
    Prepared,
    /// Partition hidden (temporary type), data being copied.
    Copying,
    /// Data copied, final partition table being written.
    Finalizing,
}

/// Everything needed to finish an interrupted move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Journal {
    pub version: u32,
    pub state: MoveState,
    pub disk_number: u32,
    /// GPT disk GUID or MBR signature – guards against resuming on the wrong disk.
    pub disk_id: String,
    /// GPT unique partition GUID (None on MBR).
    pub partition_id: Option<String>,
    /// Original type (GPT GUID or `0x07`) restored after the move.
    pub original_type: String,
    pub plan: CopyPlan,
    /// Bytes copied and flushed (checkpoint).
    pub done: u64,
    pub filesystem: Option<String>,
    /// Drive letters / mount folders to restore afterwards.
    pub mount_points: Vec<String>,
    /// WinRE was disabled before the move and must be re-enabled.
    pub reenable_winre: bool,
}

impl Journal {
    pub const VERSION: u32 = 1;

    pub fn load(path: &Path) -> io::Result<Option<Journal>> {
        match fs::read_to_string(path) {
            Ok(s) => serde_json::from_str(&s).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Atomic replace: write a temp file, flush it, rename over the journal.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("tmp");
        {
            let mut f = fs::File::create(&tmp)?;
            io::Write::write_all(&mut f, serde_json::to_string_pretty(self).unwrap().as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, path)
    }

    pub fn remove(path: &Path) -> io::Result<()> {
        match fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

// ---------------------------------------------------------- boot sectors

/// Update the "hidden sectors" field (partition start LBA) in the boot sector
/// and its backup after a move. Windows does not need it for data volumes,
/// but boot loaders and some tools do. exFAT is left alone (its boot region
/// is checksummed and the field is optional).
pub fn patch_boot_sectors(
    disk: &mut dyn RawDisk,
    new_start: u64,
    size: u64,
    sector_size: u32,
) -> io::Result<Vec<String>> {
    let ss = u64::from(sector_size);
    let lba = new_start / ss;
    let Ok(hidden) = u32::try_from(lba) else { return Ok(vec!["Startsektor > 2^32, Bootsektor unverändert".into()]) };
    let mut sector = vec![0u8; sector_size as usize];
    disk.read_at(new_start, &mut sector)?;
    if sector.len() < 512 || sector[510] != 0x55 || sector[511] != 0xAA {
        return Ok(vec![]);
    }
    let bps = u64::from(u16::from_le_bytes([sector[11], sector[12]]));
    let mut patched = Vec::new();

    let backup = if &sector[3..11] == b"NTFS    " {
        let total = u64::from_le_bytes(sector[0x28..0x30].try_into().unwrap());
        Some(("NTFS", total * bps))
    } else if &sector[82..90] == b"FAT32   " {
        let backup_sector = u64::from(u16::from_le_bytes([sector[0x32], sector[0x33]]));
        Some(("FAT32", if backup_sector == 0 || backup_sector == 0xFFFF { 0 } else { backup_sector * bps }))
    } else {
        None
    };
    let Some((fs, backup_offset)) = backup else { return Ok(vec![]) };

    sector[0x1C..0x20].copy_from_slice(&hidden.to_le_bytes());
    disk.write_at(new_start, &sector)?;
    patched.push(format!("{fs}-Bootsektor angepasst"));

    if backup_offset > 0 && backup_offset + ss <= size {
        let mut b = vec![0u8; sector_size as usize];
        disk.read_at(new_start + backup_offset, &mut b)?;
        if b[510] == 0x55 && b[511] == 0xAA && b[3..11] == sector[3..11] {
            b[0x1C..0x20].copy_from_slice(&hidden.to_le_bytes());
            disk.write_at(new_start + backup_offset, &b)?;
            patched.push(format!("{fs}-Sicherungsbootsektor angepasst"));
        }
    }
    disk.flush()?;
    Ok(patched)
}

#[cfg(test)]
pub(crate) struct MemDisk(pub Vec<u8>);

#[cfg(test)]
impl RawDisk for MemDisk {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let o = offset as usize;
        buf.copy_from_slice(&self.0[o..o + buf.len()]);
        Ok(())
    }
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        let o = offset as usize;
        self.0[o..o + buf.len()].copy_from_slice(buf);
        Ok(())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SS: u32 = 512;

    /// Deterministic, position-dependent test pattern.
    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| ((i * 31 + i / 512 * 7) % 251) as u8).collect()
    }

    fn disk_with_partition(disk_size: usize, start: usize, data: &[u8]) -> MemDisk {
        let mut d = vec![0xEEu8; disk_size];
        d[start..start + data.len()].copy_from_slice(data);
        MemDisk(d)
    }

    /// Run a move, optionally crashing after `crash_after` bytes (with a torn
    /// write), then resume from the last checkpoint like the real resume path.
    fn run_move(old: usize, new: usize, size: usize, max_chunk: u64, max_interval: u64, crash: Option<CrashAfter>) {
        let data = pattern(size);
        let mut disk = disk_with_partition(old.max(new) + size + 4096, old, &data);
        let plan = CopyPlan::with_limits(old as u64, new as u64, size as u64, SS, max_chunk, max_interval).unwrap();
        assert!(plan.chunk <= old.abs_diff(new) as u64);
        assert!(plan.interval <= (old.abs_diff(new) as u64).max(plan.chunk));

        let mut journal_done = 0u64;
        let first = copy_range(
            &mut disk,
            &plan,
            0,
            &mut |d| {
                journal_done = d;
                Ok(())
            },
            crash,
        );
        match (first, crash) {
            (Ok(()), None) => {}
            (Err(CopyError::SimulatedCrash), Some(_)) => {
                let mut ignored = 0;
                copy_range(
                    &mut disk,
                    &plan,
                    journal_done,
                    &mut |d| {
                        ignored = d;
                        Ok(())
                    },
                    None,
                )
                .unwrap_or_else(|e| panic!("resume failed: {e:?}"));
            }
            (other, _) => panic!("unexpected result {other:?}"),
        }
        assert!(disk.0[new..new + size] == data[..], "data mismatch after move {old}->{new} ({crash:?})");
    }

    #[test]
    fn chunking_respects_shift() {
        let p = CopyPlan::new(100 * MIB, 99 * MIB, 50 * MIB, SS).unwrap();
        assert_eq!(p.chunk, MIB);
        assert_eq!(p.interval, MIB);
        let p = CopyPlan::new(MIB, 501 * MIB, 50 * MIB, SS).unwrap();
        assert_eq!(p.chunk, MAX_CHUNK);
        assert_eq!(p.interval, MAX_CHECKPOINT_INTERVAL);
        // Odd legacy offsets: 63-sector start moved to 1 MiB.
        let p = CopyPlan::new(63 * 512, MIB, 10 * MIB, SS).unwrap();
        assert!(p.chunk <= MIB - 63 * 512 && p.chunk.is_multiple_of(512));
        assert!(CopyPlan::new(MIB, MIB, MIB, SS).is_err());
        assert!(CopyPlan::new(MIB + 1, 2 * MIB, MIB, SS).is_err());
    }

    #[test]
    fn moves_without_crash() {
        for (old, new) in [(8192, 4096), (4096, 8192), (65536, 1024), (1024, 65536), (4096, 3584), (3584, 4096)] {
            run_move(old, new, 40_960, 2048, 8192, None);
        }
    }

    #[test]
    fn overlapping_moves_survive_crashes_anywhere() {
        // Shifts smaller, equal and larger than chunk/interval; size not a
        // multiple of the chunk; crashes at every possible point, with and
        // without a torn write.
        let size = 20 * 1024 + 512;
        for (old, new) in
            [(10_240, 6_144), (6_144, 10_240), (5_120, 4_608), (4_608, 5_120), (40_960, 512), (512, 40_960)]
        {
            let probe = CopyPlan::with_limits(old as u64, new as u64, size as u64, SS, 2048, 6144).unwrap();
            let mut after = 0;
            while after < size as u64 {
                for torn_write in [false, true] {
                    run_move(old, new, size, 2048, 6144, Some(CrashAfter { after, torn_write }));
                }
                after += probe.chunk;
            }
        }
    }

    #[test]
    fn resume_from_finished_copy_is_a_no_op() {
        let data = pattern(8192);
        let mut disk = disk_with_partition(32_768, 8192, &data);
        let plan = CopyPlan::with_limits(8192, 0, 8192, SS, 1024, 4096).unwrap();
        copy_range(&mut disk, &plan, 0, &mut |_| Ok(()), None).unwrap();
        copy_range(&mut disk, &plan, plan.size, &mut |_| panic!("no checkpoint expected"), None).unwrap();
        assert_eq!(&disk.0[..8192], &data[..]);
    }

    #[test]
    fn progress_line_formats() {
        let l = progress_line(0, 100 * MIB, 0, 0.0);
        assert!(l.starts_with("[------------------------------]   0 %"), "{l}");
        let l = progress_line(50 * MIB, 100 * MIB, 50 * MIB, 10.0);
        assert!(l.contains("###############---------------"), "{l}");
        assert!(l.contains(" 50 %") && l.contains("50,0 MB von 100 MB") && l.contains("5,0 MB/s"), "{l}");
        assert!(l.contains("noch ca. 1 min"), "{l}");
        let l = progress_line(1 << 30, 200 << 30, 1 << 30, 60.0);
        assert!(l.contains("noch ca. 3 h"), "{l}");
        let l = progress_line(100 * MIB, 100 * MIB, 100 * MIB, 10.0);
        // Resumed at 80 MB: speed from the 10 MB copied in this run.
        let l2 = progress_line(90 * MIB, 100 * MIB, 10 * MIB, 10.0);
        assert!(l2.contains(" 90 %") && l2.contains("1,0 MB/s"), "{l2}");
        assert!(l.contains("100 %") && !l.contains("noch"), "{l}");
    }

    #[test]
    fn journal_roundtrip() {
        let dir = std::env::temp_dir().join(format!("partferry-journal-{}", std::process::id()));
        let path = dir.join("journal.json");
        assert!(Journal::load(&path).unwrap().is_none());
        let j = Journal {
            version: Journal::VERSION,
            state: MoveState::Copying,
            disk_number: 2,
            disk_id: "11111111-2222-3333-4444-555555555555".into(),
            partition_id: Some("AAAAAAAA-0000-0000-0000-000000000001".into()),
            original_type: crate::types::GPT_BASIC_DATA.into(),
            plan: CopyPlan::new(100 * MIB, 16 * MIB, 300 * MIB, SS).unwrap(),
            done: 64 * MIB,
            filesystem: Some("NTFS".into()),
            mount_points: vec!["X:\\".into()],
            reenable_winre: false,
        };
        j.save(&path).unwrap();
        assert_eq!(Journal::load(&path).unwrap().unwrap(), j);
        Journal::remove(&path).unwrap();
        Journal::remove(&path).unwrap();
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn patches_ntfs_and_fat32_boot_sectors() {
        // NTFS: 4 MiB volume at 1 MiB, moved to 2 MiB; backup boot sector in the last sector.
        let mut img = vec![0u8; 8 * MIB as usize];
        let start = 2 * MIB as usize;
        let mut vbr = crate::fs::testdata::ntfs();
        vbr[11..13].copy_from_slice(&512u16.to_le_bytes());
        let total = 4 * MIB / 512 - 1;
        vbr[0x28..0x30].copy_from_slice(&total.to_le_bytes());
        img[start..start + 512].copy_from_slice(&vbr);
        let backup = start + total as usize * 512;
        img[backup..backup + 512].copy_from_slice(&vbr);
        let mut disk = MemDisk(img);
        let notes = patch_boot_sectors(&mut disk, start as u64, 4 * MIB, SS).unwrap();
        assert_eq!(notes.len(), 2);
        let hidden = |o: usize| u32::from_le_bytes(disk.0[o + 0x1C..o + 0x20].try_into().unwrap());
        assert_eq!(hidden(start), 4096);
        assert_eq!(hidden(backup), 4096);

        // FAT32 with backup boot sector at sector 6.
        let mut img = vec![0u8; 4 * MIB as usize];
        let mut vbr = crate::fs::testdata::fat32("TEST");
        vbr[11..13].copy_from_slice(&512u16.to_le_bytes());
        vbr[0x32..0x34].copy_from_slice(&6u16.to_le_bytes());
        img[MIB as usize..MIB as usize + 512].copy_from_slice(&vbr);
        img[MIB as usize + 3072..MIB as usize + 3584].copy_from_slice(&vbr);
        let mut disk = MemDisk(img);
        assert_eq!(patch_boot_sectors(&mut disk, MIB, 2 * MIB, SS).unwrap().len(), 2);
        assert_eq!(u32::from_le_bytes(disk.0[MIB as usize + 0x1C..MIB as usize + 0x20].try_into().unwrap()), 2048);

        // Unknown content is left alone.
        let mut disk = MemDisk(vec![0u8; 4096]);
        assert!(patch_boot_sectors(&mut disk, 0, 4096, SS).unwrap().is_empty());
    }
}
