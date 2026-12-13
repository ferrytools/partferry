//! Windows side of a partition move: raw disk access, volume locking and
//! partition table updates. The crash-safety logic lives in [`crate::mover`].
//!
//! Sequence (each step is recorded in the journal before the next starts):
//!
//! 1. lock + dismount the volume (fails cleanly if files are open)
//! 2. journal `Prepared`
//! 3. partition type → "move in progress" (Windows stops mounting it), journal `Copying`
//! 4. copy with checkpoints
//! 5. patch boot sector(s), journal `Finalizing`
//! 6. partition table: new offset + original type
//! 7. remove journal

use std::io;
use std::path::Path;
use std::thread::sleep;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::model::PartitionStyle;
use crate::mover::{
    copy_range, patch_boot_sectors, CopyError, CopyPlan, CrashAfter, Journal, MoveState, RawDisk,
    MOVE_IN_PROGRESS_GPT_TYPE, MOVE_IN_PROGRESS_MBR_TYPE,
};
use crate::types::{guid_from_str, guid_to_string};
use crate::windows::*;

const GENERIC_READ_WRITE: u32 = 0x8000_0000 | 0x4000_0000;
const FILE_FLAG_WRITE_THROUGH: u32 = 0x8000_0000;
const FILE_BEGIN: u32 = 0;
const IOCTL_DISK_SET_DRIVE_LAYOUT_EX: u32 = 0x0007_C054;
const IOCTL_DISK_UPDATE_PROPERTIES: u32 = 0x0007_0140;
const IOCTL_DISK_GET_DRIVE_GEOMETRY_EX: u32 = 0x0007_00A0;
const FSCTL_LOCK_VOLUME: u32 = 0x0009_0018;
const FSCTL_DISMOUNT_VOLUME: u32 = 0x0009_0020;
const PART_REWRITE: usize = 28;
const PART_MBR_RECOGNIZED: usize = 34;
const PART_MBR_HIDDEN_SECTORS: usize = 36;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveRequest {
    pub disk: u32,
    pub start_bytes: u64,
    pub new_start_bytes: u64,
    pub journal_path: String,
    /// The caller disabled WinRE before the move and wants it re-enabled afterwards.
    #[serde(default)]
    pub reenable_winre: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveOutcome {
    pub notes: Vec<String>,
    /// Mount points the partition had before; the caller restores missing ones.
    pub mount_points: Vec<String>,
    pub reenable_winre: bool,
    pub disk: u32,
    pub new_start_bytes: u64,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Handle opened with read/write access, closed on drop.
pub(crate) struct RwHandle(OwnedHandle);

impl RwHandle {
    fn open(path: &str, flags: u32) -> io::Result<Self> {
        let w = wide(path);
        // SAFETY: `w` is NUL-terminated and outlives the call.
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                GENERIC_READ_WRITE,
                FILE_SHARE_READ_WRITE,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                flags,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(OwnedHandle(h)))
        }
    }

    fn raw(&self) -> Handle {
        self.0 .0
    }
}

/// `\\.\PhysicalDriveN` with write-through, implementing [`RawDisk`].
pub(crate) struct PhysicalDisk(RwHandle);

impl PhysicalDisk {
    fn seek(&self, offset: u64) -> io::Result<()> {
        let pos = i64::try_from(offset).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset"))?;
        // SAFETY: valid handle; null new-position pointer is allowed.
        if unsafe { SetFilePointerEx(self.0.raw(), pos, std::ptr::null_mut(), FILE_BEGIN) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl RawDisk for PhysicalDisk {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.seek(offset)?;
        let mut read = 0u32;
        // SAFETY: buffer valid for its length.
        if unsafe { ReadFile(self.0.raw(), buf.as_mut_ptr(), buf.len() as u32, &mut read, std::ptr::null_mut()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if read as usize != buf.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short read"));
        }
        Ok(())
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
        self.seek(offset)?;
        let mut written = 0u32;
        // SAFETY: buffer valid for its length.
        if unsafe { WriteFile(self.0.raw(), buf.as_ptr(), buf.len() as u32, &mut written, std::ptr::null_mut()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if written as usize != buf.len() {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short write"));
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        // SAFETY: valid handle.
        if unsafe { FlushFileBuffers(self.0.raw()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

pub(crate) fn open_disk(number: u32) -> Result<PhysicalDisk, String> {
    RwHandle::open(&format!(r"\\.\PhysicalDrive{number}"), FILE_FLAG_WRITE_THROUGH)
        .map(PhysicalDisk)
        .map_err(|e| format!("Datenträger {number} kann nicht zum Schreiben geöffnet werden: {e}"))
}

pub(crate) struct Layout {
    raw: Vec<u8>,
    style: PartitionStyle,
    disk_id: String,
    pub(crate) sector_size: u32,
}

impl Layout {
    pub(crate) fn read(disk: &PhysicalDisk) -> Result<Self, String> {
        let raw = ioctl_raw(disk.0.raw(), IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], LAYOUT_ENTRIES + 32 * PART_SIZE)
            .map_err(err)?;
        let geo = ioctl_raw(disk.0.raw(), IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], 256).map_err(err)?;
        let sector_size = u32_at(&geo, 20).max(512);
        let (style, disk_id) = match u32_at(&raw, LAYOUT_STYLE) {
            STYLE_GPT => (PartitionStyle::Gpt, guid_to_string(&guid_at(&raw, LAYOUT_GPT_DISK_ID))),
            STYLE_MBR => (PartitionStyle::Mbr, format!("0x{:08X}", u32_at(&raw, LAYOUT_MBR_SIGNATURE))),
            _ => return Err("Datenträger hat keine Partitionstabelle".into()),
        };
        Ok(Self { raw, style, disk_id, sector_size })
    }

    fn count(&self) -> usize {
        u32_at(&self.raw, LAYOUT_COUNT) as usize
    }

    pub(crate) fn entry(&self, i: usize) -> &[u8] {
        let o = LAYOUT_ENTRIES + i * PART_SIZE;
        &self.raw[o..o + PART_SIZE]
    }

    fn entry_mut(&mut self, i: usize) -> &mut [u8] {
        let o = LAYOUT_ENTRIES + i * PART_SIZE;
        &mut self.raw[o..o + PART_SIZE]
    }

    fn start(&self, i: usize) -> u64 {
        u64_at(self.entry(i), PART_START)
    }

    pub(crate) fn length(&self, i: usize) -> u64 {
        u64_at(self.entry(i), PART_LENGTH)
    }

    fn type_id(&self, i: usize) -> String {
        match self.style {
            PartitionStyle::Gpt => guid_to_string(&guid_at(self.entry(i), PART_GPT_TYPE)),
            _ => format!("0x{:02X}", self.entry(i)[PART_MBR_TYPE]),
        }
    }

    fn unique_id(&self, i: usize) -> Option<String> {
        (self.style == PartitionStyle::Gpt).then(|| guid_to_string(&guid_at(self.entry(i), PART_GPT_ID)))
    }

    fn is_used(&self, i: usize) -> bool {
        self.length(i) > 0
            && match self.style {
                PartitionStyle::Gpt => guid_at(self.entry(i), PART_GPT_TYPE) != [0; 16],
                _ => self.entry(i)[PART_MBR_TYPE] != 0,
            }
    }

    /// Index of a used entry at `start` (MBR: primary entries only).
    pub(crate) fn find(&self, start: u64, unique_id: Option<&str>) -> Option<usize> {
        (0..self.count()).find(|&i| {
            self.is_used(i)
                && self.start(i) == start
                && (self.style != PartitionStyle::Mbr || i < 4)
                && unique_id.is_none_or(|u| self.unique_id(i).as_deref() == Some(u))
        })
    }

    fn set(&mut self, i: usize, start: u64, type_id: &str) -> Result<(), String> {
        let style = self.style;
        let ss = u64::from(self.sector_size);
        let e = self.entry_mut(i);
        e[PART_START..PART_START + 8].copy_from_slice(&start.to_le_bytes());
        match style {
            PartitionStyle::Gpt => {
                let g = guid_from_str(type_id).ok_or_else(|| format!("ungültige Typ-GUID {type_id}"))?;
                e[PART_GPT_TYPE..PART_GPT_TYPE + 16].copy_from_slice(&g);
            }
            _ => {
                let t = u8::from_str_radix(type_id.trim_start_matches("0x"), 16)
                    .map_err(|_| format!("ungültiger MBR-Typ {type_id}"))?;
                e[PART_MBR_TYPE] = t;
                e[PART_MBR_RECOGNIZED] = u8::from(t != MOVE_IN_PROGRESS_MBR_TYPE);
                let hidden = u32::try_from(start / ss).map_err(|_| "Offset jenseits der MBR-Grenze".to_string())?;
                e[PART_MBR_HIDDEN_SECTORS..PART_MBR_HIDDEN_SECTORS + 4].copy_from_slice(&hidden.to_le_bytes());
            }
        }
        Ok(())
    }

    /// Write the whole layout back (all entries marked for rewrite).
    fn write(&mut self, disk: &PhysicalDisk) -> Result<(), String> {
        for i in 0..self.count() {
            self.entry_mut(i)[PART_REWRITE] = 1;
        }
        let len = LAYOUT_ENTRIES + self.count() * PART_SIZE;
        ioctl_raw(disk.0.raw(), IOCTL_DISK_SET_DRIVE_LAYOUT_EX, &self.raw[..len], 8)
            .map_err(|e| format!("Partitionstabelle konnte nicht geschrieben werden: {e}"))?;
        // Not critical: Windows rescans on its own as well.
        let _ = ioctl_raw(disk.0.raw(), IOCTL_DISK_UPDATE_PROPERTIES, &[], 8);
        Ok(())
    }
}

/// Lock and dismount the volume of a partition so nobody writes to it.
pub(crate) fn lock_volume(volume_path: &str) -> Result<RwHandle, String> {
    let h =
        RwHandle::open(volume_path.trim_end_matches('\\'), 0).map_err(|e| format!("Volume nicht zugreifbar: {e}"))?;
    // Virus scanners or the indexer often hold files open for a moment.
    let mut last = None;
    for _ in 0..15 {
        match ioctl_raw(h.raw(), FSCTL_LOCK_VOLUME, &[], 8) {
            Ok(_) => {
                ioctl_raw(h.raw(), FSCTL_DISMOUNT_VOLUME, &[], 8)
                    .map_err(|e| format!("Aushängen fehlgeschlagen: {e}"))?;
                return Ok(h);
            }
            Err(e) => last = Some(e),
        }
        sleep(Duration::from_secs(1));
    }
    Err(format!(
        "Das Laufwerk wird gerade verwendet und kann nicht gesperrt werden ({}). \
         Bitte geöffnete Dateien und Programme schließen. Es wurde nichts verändert.",
        last.map(|e| e.to_string()).unwrap_or_default()
    ))
}

fn crash_hook() -> Option<CrashAfter> {
    if std::env::var("PARTFERRY_TEST_MODE").ok().as_deref() != Some("1") {
        return None;
    }
    let after = std::env::var("PARTFERRY_TEST_CRASH_AFTER").ok()?.parse().ok()?;
    Some(CrashAfter { after, torn_write: true })
}

/// Receives `(bytes done, total bytes)` after every checkpoint of the copy.
pub type Progress<'a> = &'a mut dyn FnMut(u64, u64);

pub fn move_partition(req: MoveRequest) -> Result<MoveOutcome, String> {
    move_partition_with_progress(req, &mut |_, _| {})
}

pub fn move_partition_with_progress(req: MoveRequest, progress: Progress) -> Result<MoveOutcome, String> {
    let journal_path = Path::new(&req.journal_path);
    if Journal::load(journal_path).map_err(err)?.is_some() {
        return Err("Es gibt eine unterbrochene Verschiebung. Bitte zuerst fortsetzen.".into());
    }
    let _quiet = ErrorModeGuard::new();
    let disk = open_disk(req.disk)?;
    let mut layout = Layout::read(&disk)?;
    let i = layout.find(req.start_bytes, None).ok_or_else(|| {
        format!("Keine primäre Partition bei Offset {} auf Datenträger {}", req.start_bytes, req.disk)
    })?;
    let size = layout.length(i);
    let original_type = layout.type_id(i);
    if original_type.eq_ignore_ascii_case(MOVE_IN_PROGRESS_GPT_TYPE) || original_type == "0x7F" {
        return Err("Die Partition ist als „Verschiebung läuft“ markiert. Bitte zuerst fortsetzen.".into());
    }

    // Destination must not touch any other partition.
    let (new_start, new_end) = (req.new_start_bytes, req.new_start_bytes + size);
    for j in (0..layout.count()).filter(|&j| j != i && layout.is_used(j)) {
        let (s, e) = (layout.start(j), layout.start(j) + layout.length(j));
        let is_container =
            layout.style == PartitionStyle::Mbr && crate::types::is_mbr_extended(layout.entry(j)[PART_MBR_TYPE]);
        if new_start < e && s < new_end && !(is_container && j >= 4) {
            return Err("Der Zielbereich überschneidet sich mit einer anderen Partition.".into());
        }
    }
    let plan = CopyPlan::new(req.start_bytes, new_start, size, layout.sector_size)?;

    let partition_number = u32_at(layout.entry(i), PART_NUMBER);
    let volume = enumerate_volumes().into_iter().find(|v| v.disk == req.disk && v.partition == partition_number);
    let mount_points = volume.as_ref().map(|v| v.mount_points.clone()).unwrap_or_default();
    let filesystem = volume.as_ref().and_then(|v| v.filesystem.clone());
    let lock = match &volume {
        Some(v) => Some(lock_volume(&v.path)?),
        None => None,
    };

    let mut journal = Journal {
        version: Journal::VERSION,
        state: MoveState::Prepared,
        disk_number: req.disk,
        disk_id: layout.disk_id.clone(),
        partition_id: layout.unique_id(i),
        original_type: original_type.clone(),
        plan,
        done: 0,
        filesystem,
        mount_points,
        reenable_winre: req.reenable_winre,
    };
    journal.save(journal_path).map_err(|e| format!("Journal konnte nicht geschrieben werden: {e}"))?;

    // Hide the partition from Windows for the duration of the move.
    let hidden_type = match layout.style {
        PartitionStyle::Gpt => MOVE_IN_PROGRESS_GPT_TYPE.to_string(),
        _ => format!("0x{MOVE_IN_PROGRESS_MBR_TYPE:02X}"),
    };
    layout.set(i, req.start_bytes, &hidden_type)?;
    let hidden = layout.write(&disk);
    let lock = if hidden.is_err() {
        // Some systems refuse the layout change while the volume handle is open.
        drop(lock);
        layout.write(&disk).inspect_err(|_| {
            let _ = Journal::remove(journal_path);
        })?;
        None
    } else {
        lock
    };
    journal.state = MoveState::Copying;
    journal.save(journal_path).map_err(err)?;
    drop(lock);

    finish(disk, journal, journal_path, progress)
}

/// Continue an interrupted move. Returns `None` if there is no journal.
pub fn resume(journal_path: &str) -> Result<Option<MoveOutcome>, String> {
    resume_with_progress(journal_path, &mut |_, _| {})
}

pub fn resume_with_progress(journal_path: &str, progress: Progress) -> Result<Option<MoveOutcome>, String> {
    let path = Path::new(journal_path);
    let Some(mut journal) = Journal::load(path).map_err(err)? else { return Ok(None) };
    let _quiet = ErrorModeGuard::new();
    let disk = open_disk(journal.disk_number)?;
    let layout = Layout::read(&disk)?;
    if layout.disk_id != journal.disk_id {
        return Err(format!(
            "Datenträger {} ist nicht mehr derselbe wie beim Start der Verschiebung (Kennung {} statt {}). \
             Nichts verändert; bitte den richtigen Datenträger anschließen.",
            journal.disk_number, layout.disk_id, journal.disk_id
        ));
    }
    let plan = journal.plan;
    let pid = journal.partition_id.clone();
    let at_old = layout.find(plan.old_start, pid.as_deref());
    let at_new = layout.find(plan.new_start, pid.as_deref());
    let hidden = |i: usize| {
        let t = layout.type_id(i);
        t.eq_ignore_ascii_case(MOVE_IN_PROGRESS_GPT_TYPE) || t == "0x7F"
    };

    match (journal.state, at_old, at_new) {
        // Crash before the partition was hidden: nothing was copied.
        (MoveState::Prepared, Some(i), _) if !hidden(i) => {
            Journal::remove(path).map_err(err)?;
            return Ok(Some(MoveOutcome {
                notes: vec!["Die Verschiebung hatte noch nicht begonnen. Es wurde nichts verändert.".into()],
                mount_points: journal.mount_points,
                reenable_winre: journal.reenable_winre,
                disk: journal.disk_number,
                new_start_bytes: plan.old_start,
            }));
        }
        (MoveState::Prepared | MoveState::Copying | MoveState::Finalizing, Some(i), _) if hidden(i) => {
            if journal.state == MoveState::Prepared {
                journal.state = MoveState::Copying;
                journal.done = 0;
                journal.save(path).map_err(err)?;
            }
        }
        // Crash after the final table was written.
        (MoveState::Finalizing, _, Some(i)) if !hidden(i) => {
            Journal::remove(path).map_err(err)?;
            return Ok(Some(MoveOutcome {
                notes: vec!["Die Verschiebung war bereits abgeschlossen.".into()],
                mount_points: journal.mount_points,
                reenable_winre: journal.reenable_winre,
                disk: journal.disk_number,
                new_start_bytes: plan.new_start,
            }));
        }
        _ => {
            return Err(
                "Der Zustand des Datenträgers passt nicht zum Journal. Aus Sicherheitsgründen wird nichts verändert. \
                 Bitte den Datenträger nicht weiter benutzen und das Journal sichern."
                    .into(),
            )
        }
    }
    finish(disk, journal, path, progress).map(Some)
}

fn finish(
    mut disk: PhysicalDisk,
    mut journal: Journal,
    path: &Path,
    progress: Progress,
) -> Result<MoveOutcome, String> {
    let plan = journal.plan;
    let mut notes = Vec::new();

    if journal.state == MoveState::Copying {
        let resume_from = journal.done;
        progress(resume_from, plan.size);
        let mut checkpoint = |done: u64| -> io::Result<()> {
            journal.done = done;
            journal.save(path)?;
            progress(done, plan.size);
            Ok(())
        };
        match copy_range(&mut disk, &plan, resume_from, &mut checkpoint, crash_hook()) {
            Ok(()) => {}
            Err(CopyError::SimulatedCrash) => return Err("SIMULATED_CRASH".into()),
            Err(CopyError::Io(e)) => {
                return Err(format!(
                    "Fehler beim Kopieren: {e}. Die Verschiebung kann mit „Fortsetzen“ wieder aufgenommen werden."
                ))
            }
        }
        if matches!(journal.filesystem.as_deref(), Some("NTFS" | "FAT32")) {
            notes.extend(patch_boot_sectors(&mut disk, plan.new_start, plan.size, plan.sector_size).map_err(err)?);
        }
        journal.state = MoveState::Finalizing;
        journal.save(path).map_err(err)?;
    }

    let mut layout = Layout::read(&disk)?;
    let i = layout
        .find(plan.old_start, journal.partition_id.as_deref())
        .ok_or("Partitionseintrag für den Abschluss nicht gefunden; Journal bleibt erhalten.")?;
    layout.set(i, plan.new_start, &journal.original_type)?;
    layout.write(&disk)?;
    Journal::remove(path).map_err(err)?;
    notes.push("Partitionstabelle aktualisiert".into());

    Ok(MoveOutcome {
        notes,
        mount_points: journal.mount_points,
        reenable_winre: journal.reenable_winre,
        disk: journal.disk_number,
        new_start_bytes: plan.new_start,
    })
}
