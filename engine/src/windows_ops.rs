//! Raw operations the Storage Management API cannot do: FAT32 above 32 GB
//! and partition copies. Both run in the elevated worker.

use serde::{Deserialize, Serialize};

use crate::mover::{patch_boot_sectors, RawDisk};
use crate::windows::{enumerate_volumes, u32_at, ErrorModeGuard, PART_NUMBER};
use crate::windows_move::{lock_volume, open_disk, Layout, RwHandle};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormatRequest {
    pub disk: u32,
    pub start_bytes: u64,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CopyRequest {
    pub disk: u32,
    pub start_bytes: u64,
    pub target_disk: u32,
    pub target_start_bytes: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RawOutcome {
    pub notes: Vec<String>,
}

/// Lock the volume of the partition at `start`, if Windows has one for it.
fn lock_partition_volume(disk: u32, layout: &Layout, index: usize) -> Result<Option<RwHandle>, String> {
    let number = u32_at(layout.entry(index), PART_NUMBER);
    match enumerate_volumes().into_iter().find(|v| v.disk == disk && v.partition == number) {
        Some(v) => lock_volume(&v.path).map(Some),
        None => Ok(None),
    }
}

pub fn format_fat32(req: FormatRequest) -> Result<RawOutcome, String> {
    let _quiet = ErrorModeGuard::new();
    let mut disk = open_disk(req.disk)?;
    let layout = Layout::read(&disk)?;
    let i = layout.find(req.start_bytes, None).ok_or("Partition für die Formatierung nicht gefunden")?;
    let size = layout.length(i);
    let lock = lock_partition_volume(req.disk, &layout, i)?;
    let volume_id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as u32 ^ d.subsec_nanos())
        .unwrap_or(0x5046_5459);
    let l = crate::fat32::format(&mut disk, req.start_bytes, size, layout.sector_size, req.label.as_deref(), volume_id)
        .map_err(|e| format!("FAT32-Formatierung fehlgeschlagen: {e}"))?;
    // Closing the locked handle lets Windows mount the new file system.
    drop(lock);
    Ok(RawOutcome {
        notes: vec![format!(
            "als FAT32 formatiert ({} KB Cluster, {} Cluster)",
            l.sectors_per_cluster * l.bytes_per_sector / 1024,
            l.clusters
        )],
    })
}

pub fn copy_partition(req: CopyRequest) -> Result<RawOutcome, String> {
    const CHUNK: u64 = 4 << 20;
    let _quiet = ErrorModeGuard::new();
    let mut src = open_disk(req.disk)?;
    let src_layout = Layout::read(&src)?;
    let si = src_layout.find(req.start_bytes, None).ok_or("Quellpartition nicht gefunden")?;
    let size = src_layout.length(si);

    let same_disk = req.disk == req.target_disk;
    let mut dst_owned = if same_disk { None } else { Some(open_disk(req.target_disk)?) };
    let dst_layout = match &dst_owned {
        Some(d) => Layout::read(d)?,
        None => Layout::read(&src)?,
    };
    let di = dst_layout.find(req.target_start_bytes, None).ok_or("Zielpartition nicht gefunden")?;
    if dst_layout.length(di) < size {
        return Err("Die Zielpartition ist kleiner als die Quelle".into());
    }
    if same_disk && req.target_start_bytes < req.start_bytes + size && req.start_bytes < req.target_start_bytes + size {
        return Err("Quelle und Ziel überschneiden sich".into());
    }

    let src_lock = lock_partition_volume(req.disk, &src_layout, si)?;
    let dst_lock = lock_partition_volume(req.target_disk, &dst_layout, di)?;

    let mut buf = vec![0u8; CHUNK as usize];
    let mut done = 0;
    while done < size {
        let n = CHUNK.min(size - done) as usize;
        src.read_at(req.start_bytes + done, &mut buf[..n]).map_err(|e| format!("Lesefehler: {e}"))?;
        let dst: &mut dyn RawDisk = match dst_owned.as_mut() {
            Some(d) => d,
            None => &mut src,
        };
        dst.write_at(req.target_start_bytes + done, &buf[..n]).map_err(|e| format!("Schreibfehler: {e}"))?;
        done += n as u64;
    }
    let dst: &mut dyn RawDisk = match dst_owned.as_mut() {
        Some(d) => d,
        None => &mut src,
    };
    dst.flush().map_err(|e| e.to_string())?;
    let mut notes = vec![format!("{} kopiert", crate::plan::fmt_size(size))];
    notes.extend(
        patch_boot_sectors(dst, req.target_start_bytes, size, dst_layout.sector_size).map_err(|e| e.to_string())?,
    );
    drop(dst_lock);
    drop(src_lock);
    Ok(RawOutcome { notes })
}
