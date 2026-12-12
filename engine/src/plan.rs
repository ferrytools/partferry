//! Operation queue: simulates a list of pending operations on the current
//! layout, validates every step and produces a preview – like GParted's
//! "pending operations". Nothing here touches a disk; execution happens in the
//! elevated worker, which runs the same plan again before doing anything.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::model::{compute_logical_unallocated, compute_unallocated, Disk, Partition, PartitionRole, PartitionStyle};
use crate::model::{PendingChange, Region, MIB};
use crate::types::{GPT_BASIC_DATA, GPT_EFI_SYSTEM, GPT_MS_RESERVED};

pub const GIB: u64 = 1024 * MIB;
/// Windows refuses to format FAT32 volumes above 32 GiB; Partferry's own
/// formatter (see `fat32.rs`) handles everything up to 2 TiB.
pub const FAT32_WINDOWS_MAX: u64 = 32 * GIB;
pub const FAT32_MAX: u64 = 2048 * GIB;
pub const FAT32_MIN: u64 = 33 * MIB;
pub const NTFS_MIN: u64 = 8 * MIB;
/// Safety margin on top of the used space when shrinking.
pub const SHRINK_MARGIN: u64 = 64 * MIB;
const GPT_MAX_ENTRIES: usize = 128;
/// End of the MSR partition Windows creates when initializing a GPT disk.
const MSR_END: u64 = 16 * MIB;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Operation {
    /// Write an empty partition table to a RAW disk.
    Initialize {
        disk: u32,
        style: PartitionStyle,
    },
    Create {
        disk: u32,
        start_bytes: u64,
        size_bytes: u64,
        /// `None` = leave unformatted.
        #[serde(default)]
        filesystem: Option<String>,
        #[serde(default)]
        label: Option<String>,
        /// `"auto"` (default), `"none"` or a single letter `"E"`.
        #[serde(default)]
        drive_letter: Option<String>,
    },
    Delete {
        disk: u32,
        start_bytes: u64,
    },
    Format {
        disk: u32,
        start_bytes: u64,
        filesystem: String,
        #[serde(default)]
        label: Option<String>,
    },
    Resize {
        disk: u32,
        start_bytes: u64,
        new_size_bytes: u64,
    },
    /// Move a partition (same size) to a new start offset.
    Move {
        disk: u32,
        start_bytes: u64,
        new_start_bytes: u64,
    },
    /// Copy a partition into free space (same or another disk).
    Copy {
        disk: u32,
        start_bytes: u64,
        target_disk: u32,
        target_start_bytes: u64,
        /// `"auto"` (default), `"none"` or a letter.
        #[serde(default)]
        drive_letter: Option<String>,
    },
    SetLabel {
        disk: u32,
        start_bytes: u64,
        label: String,
    },
    /// `"none"` removes all drive letters.
    SetDriveLetter {
        disk: u32,
        start_bytes: u64,
        drive_letter: String,
    },
}

impl Operation {
    pub fn disk(&self) -> u32 {
        match self {
            Operation::Initialize { disk, .. }
            | Operation::Create { disk, .. }
            | Operation::Delete { disk, .. }
            | Operation::Format { disk, .. }
            | Operation::Resize { disk, .. }
            | Operation::Move { disk, .. }
            | Operation::Copy { disk, .. }
            | Operation::SetLabel { disk, .. }
            | Operation::SetDriveLetter { disk, .. } => *disk,
        }
    }

    /// All disks the operation changes (copy also writes to the target disk).
    pub fn touched_disks(&self) -> Vec<u32> {
        match self {
            Operation::Copy { target_disk, .. } => vec![*target_disk],
            other => vec![other.disk()],
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanInput {
    pub disks: Vec<Disk>,
    pub operations: Vec<Operation>,
    /// Experimental: allow operations that need a restart into the boot
    /// environment (moving the running Windows partition).
    #[serde(default)]
    pub allow_boot_mode: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    pub index: usize,
    pub description: String,
    pub warnings: Vec<String>,
    /// Runs in the boot environment after a restart, not online.
    pub requires_reboot: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanError {
    /// Index of the operation that failed validation.
    pub index: usize,
    pub message: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanOutput {
    /// Layout after all valid operations (up to the first error).
    pub disks: Vec<Disk>,
    pub steps: Vec<Step>,
    pub error: Option<PlanError>,
    /// Fingerprint of the *current* layout of every disk touched by the plan.
    /// The worker refuses to run if the live layout no longer matches.
    pub fingerprints: BTreeMap<u32, String>,
}

/// Stable description of a disk layout; changes whenever a partition is
/// added, removed, moved or resized, or the partition table is replaced.
pub fn fingerprint(disk: &Disk) -> String {
    let mut parts: Vec<&Partition> = disk.partitions.iter().collect();
    parts.sort_by_key(|p| p.start_bytes);
    let mut s = format!("{:?}|{}|{}", disk.style, disk.disk_id.as_deref().unwrap_or("-"), disk.size_bytes);
    for p in parts {
        s.push_str(&format!("|{}+{}:{}", p.start_bytes, p.size_bytes, p.type_id));
    }
    s
}

pub fn plan(input: PlanInput) -> PlanOutput {
    let mut disks: Vec<Disk> = input.disks.into_iter().filter(|d| d.number.is_some()).collect();
    let fingerprints = input
        .operations
        .iter()
        .flat_map(|op| {
            let mut all = op.touched_disks();
            all.push(op.disk());
            all
        })
        .filter_map(|n| disks.iter().find(|d| d.number == Some(n)))
        .map(|d| (d.number.unwrap(), fingerprint(d)))
        .collect();

    let mut steps = Vec::new();
    let mut error = None;
    // Online steps may come before and after one block of boot-mode steps:
    // online → restart into the boot environment → online again.
    let mut boot_block_done = false;
    let mut in_boot_block = false;
    for (index, op) in input.operations.iter().enumerate() {
        let reboot = is_boot_mode_op(&disks, op);
        if reboot && !input.allow_boot_mode {
            error = Some(PlanError {
                index,
                message: "Die laufende Windows-Partition kann im Betrieb nicht verschoben werden. \
                          Das geht nur mit dem experimentellen Boot-Modus."
                    .into(),
            });
            break;
        }
        if reboot && boot_block_done {
            error = Some(PlanError {
                index,
                message: "Es ist nur ein Neustart pro Durchgang möglich: Schritte im Boot-Modus bitte direkt \
                          hintereinander einplanen."
                    .into(),
            });
            break;
        }
        if in_boot_block && !reboot {
            boot_block_done = true;
        }
        in_boot_block = reboot;
        match apply(&mut disks, op) {
            Ok((description, mut warnings)) => {
                if reboot {
                    warnings.extend(boot_mode_warnings());
                }
                steps.push(Step { index, description, warnings, requires_reboot: reboot })
            }
            Err(message) => {
                error = Some(PlanError { index, message });
                break;
            }
        }
    }
    PlanOutput { disks, steps, error, fingerprints }
}

type StepResult = Result<(String, Vec<String>), String>;

/// Moving the running Windows partition can only happen from the boot environment.
fn is_boot_mode_op(disks: &[Disk], op: &Operation) -> bool {
    let Operation::Move { disk, start_bytes, .. } = op else { return false };
    disks
        .iter()
        .find(|d| d.number == Some(*disk))
        .and_then(|d| d.partitions.iter().find(|p| p.start_bytes == *start_bytes))
        .is_some_and(|p| p.is_system)
}

fn boot_mode_warnings() -> Vec<String> {
    vec![
        "EXPERIMENTELL: Dieser Schritt läuft nach einem Neustart in einer Partferry-Umgebung (WinRE). \
         Bitte zuerst in einer virtuellen Maschine testen und vorher ein vollständiges Backup anlegen."
            .into(),
        "Der Rechner startet dafür neu und darf bis zum Abschluss nicht ausgeschaltet werden. \
         Danach startet Windows wieder normal; die übrigen Operationen werden dann erneut zur Bestätigung angezeigt."
            .into(),
        "Ist BitLocker aktiv, wird der Schutz für zwei Neustarts ausgesetzt.".into(),
    ]
}

fn apply(disks: &mut [Disk], op: &Operation) -> StepResult {
    let used_letters: Vec<char> = disks
        .iter()
        .flat_map(|d| d.partitions.iter())
        .flat_map(|p| p.mount_points.iter())
        .filter_map(|m| drive_letter_of(m))
        .collect();

    if let Operation::Copy { disk, start_bytes, target_disk, target_start_bytes, drive_letter } = op {
        return copy_partition(
            disks,
            *disk,
            *start_bytes,
            *target_disk,
            *target_start_bytes,
            drive_letter.as_deref(),
            &used_letters,
        );
    }

    let number = op.disk();
    let disk =
        disks.iter_mut().find(|d| d.number == Some(number)).ok_or(format!("Datenträger {number} nicht gefunden"))?;

    let result = match op {
        Operation::Initialize { style, .. } => initialize(disk, *style),
        Operation::Create { start_bytes, size_bytes, filesystem, label, drive_letter, .. } => create(
            disk,
            *start_bytes,
            *size_bytes,
            filesystem.as_deref(),
            label.as_deref(),
            drive_letter.as_deref(),
            &used_letters,
        ),
        Operation::Delete { start_bytes, .. } => delete(disk, *start_bytes),
        Operation::Format { start_bytes, filesystem, label, .. } => {
            format(disk, *start_bytes, filesystem, label.as_deref())
        }
        Operation::Resize { start_bytes, new_size_bytes, .. } => resize(disk, *start_bytes, *new_size_bytes),
        Operation::Move { start_bytes, new_start_bytes, .. } => move_partition(disk, *start_bytes, *new_start_bytes),
        Operation::SetLabel { start_bytes, label, .. } => set_label(disk, *start_bytes, label),
        Operation::SetDriveLetter { start_bytes, drive_letter, .. } => {
            set_drive_letter(disk, *start_bytes, drive_letter, &used_letters)
        }
        Operation::Copy { .. } => unreachable!("handled above"),
    }?;
    recompute_unallocated(disk);
    Ok(result)
}

// ------------------------------------------------------------------ helpers

fn drive_letter_of(mount: &str) -> Option<char> {
    let b = mount.as_bytes();
    (b.len() == 3 && b[1] == b':' && b[2] == b'\\' && b[0].is_ascii_alphabetic())
        .then(|| (b[0] as char).to_ascii_uppercase())
}

/// German size formatting for messages, matching the UI ("476,9 GB").
pub fn fmt_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    let s = if i == 0 || v >= 100.0 { format!("{v:.0}") } else { format!("{v:.1}") };
    format!("{} {}", s.replace('.', ","), UNITS[i])
}

fn describe(disk: &Disk, p: &Partition) -> String {
    let letters: Vec<String> =
        p.mount_points.iter().filter_map(|m| drive_letter_of(m)).map(|c| format!("{c}:")).collect();
    let id = if p.pending == Some(PendingChange::New) {
        "neue Partition".to_string()
    } else {
        format!("Partition #{}", p.number)
    };
    let disk_name = disk.number.map(|n| format!("Datenträger {n}")).unwrap_or_default();
    if letters.is_empty() {
        format!("{id} auf {disk_name}")
    } else {
        format!("{id} ({}) auf {disk_name}", letters.join(", "))
    }
}

/// Last byte (exclusive) usable for partitions.
fn usable_end(disk: &Disk) -> u64 {
    let ss = u64::from(disk.sector_size.max(512));
    match disk.style {
        // Backup GPT: header sector + 16 KiB entry array at the end of the disk.
        PartitionStyle::Gpt => disk.size_bytes.saturating_sub(ss + 16 * 1024) / ss * ss,
        PartitionStyle::Mbr => disk.size_bytes.min((u64::from(u32::MAX) + 1) * ss),
        PartitionStyle::Raw => disk.size_bytes,
    }
}

fn recompute_unallocated(disk: &mut Disk) {
    let start = if disk.style == PartitionStyle::Raw { 0 } else { MIB };
    let mut free = compute_unallocated(&disk.partitions, start, usable_end(disk));
    if let Some(ext) = disk.partitions.iter().find(|p| p.role == PartitionRole::Extended && !p.logical) {
        let region = Region { start_bytes: ext.start_bytes, size_bytes: ext.size_bytes, logical: false };
        free.extend(compute_logical_unallocated(&disk.partitions, &region));
    }
    free.sort_by_key(|r| r.start_bytes);
    disk.unallocated = free;
}

fn find_partition(disk: &Disk, start: u64) -> Result<usize, String> {
    disk.partitions
        .iter()
        .position(|p| p.start_bytes == start && !matches!(p.role, PartitionRole::Extended | PartitionRole::Protective))
        .ok_or_else(|| format!("Keine Partition bei Offset {start} auf Datenträger {}", disk.number.unwrap_or(0)))
}

/// Partitions Windows needs to boot; never deleted or formatted on the system disk.
fn guard_system(disk: &Disk, p: &Partition, action: &str) -> Result<(), String> {
    if p.is_system {
        return Err(format!("Die Windows-Systempartition kann nicht {action} werden."));
    }
    if disk.is_system_disk
        && matches!(p.role, PartitionRole::EfiSystem | PartitionRole::MicrosoftReserved | PartitionRole::Recovery)
    {
        return Err(format!("{} wird zum Starten von Windows benötigt und kann nicht {action} werden.", p.type_name));
    }
    Ok(())
}

fn validate_fs(fs: &str, size: u64, label: Option<&str>) -> Result<String, String> {
    let canonical = match fs.to_ascii_uppercase().as_str() {
        "NTFS" => "NTFS",
        "FAT32" => "FAT32",
        "EXFAT" => "exFAT",
        other => return Err(format!("Dateisystem {other} wird noch nicht unterstützt (möglich: NTFS, FAT32, exFAT).")),
    };
    match canonical {
        "FAT32" if size > FAT32_MAX => {
            return Err(format!(
                "FAT32 ist auf 2 TB begrenzt ({} angefordert). Für größere Partitionen exFAT oder NTFS wählen.",
                fmt_size(size)
            ))
        }
        "FAT32" if size < FAT32_MIN => return Err(format!("FAT32 benötigt mindestens {}.", fmt_size(FAT32_MIN))),
        "NTFS" if size < NTFS_MIN => return Err(format!("NTFS benötigt mindestens {}.", fmt_size(NTFS_MIN))),
        _ => {}
    }
    if let Some(label) = label {
        let max = if canonical == "NTFS" { 32 } else { 11 };
        if label.chars().count() > max {
            return Err(format!("Die Bezeichnung darf bei {canonical} höchstens {max} Zeichen lang sein."));
        }
        if canonical != "NTFS" {
            if let Some(c) = label.chars().find(|c| "*?.,;:/\\|+=<>[]\"".contains(*c)) {
                return Err(format!("Das Zeichen „{c}“ ist in {canonical}-Bezeichnungen nicht erlaubt."));
            }
        }
    }
    Ok(canonical.to_string())
}

fn quoted_label(label: Option<&str>) -> String {
    match label {
        Some(l) if !l.is_empty() => format!(" „{l}“"),
        _ => String::new(),
    }
}

// --------------------------------------------------------------- operations

fn initialize(disk: &mut Disk, style: PartitionStyle) -> StepResult {
    if disk.style != PartitionStyle::Raw || !disk.partitions.is_empty() {
        return Err(format!(
            "Datenträger {} hat bereits eine Partitionstabelle. Initialisieren ist nur für leere (RAW) Datenträger möglich.",
            disk.number.unwrap_or(0)
        ));
    }
    let mut warnings = Vec::new();
    let name = match style {
        PartitionStyle::Gpt => "GPT",
        PartitionStyle::Mbr => {
            if disk.size_bytes > (u64::from(u32::MAX) + 1) * u64::from(disk.sector_size) {
                warnings.push("Mit MBR sind nur die ersten 2 TB nutzbar. Für große Datenträger GPT verwenden.".into());
            }
            "MBR"
        }
        PartitionStyle::Raw => return Err("Ungültiger Partitionsstil.".into()),
    };
    disk.style = style;
    disk.disk_id = None;
    let mut desc = format!("Datenträger {} als {name} initialisieren", disk.number.unwrap_or(0));
    if style == PartitionStyle::Gpt {
        // Windows (Storage API / Disk Management) creates a 16 MB MSR partition
        // when initializing GPT; model it so later steps see the real free space.
        let ss = u64::from(disk.sector_size.max(512));
        let start = 34 * ss;
        disk.partitions.push(Partition {
            number: 1,
            start_bytes: start,
            size_bytes: MSR_END - start,
            type_id: GPT_MS_RESERVED.to_string(),
            type_name: "Microsoft Reserved".into(),
            role: PartitionRole::MicrosoftReserved,
            pending: Some(PendingChange::New),
            ..Default::default()
        });
        desc.push_str(" (inkl. 16 MB MSR-Partition)");
    }
    Ok((desc, warnings))
}

fn create(
    disk: &mut Disk,
    start: u64,
    size: u64,
    filesystem: Option<&str>,
    label: Option<&str>,
    drive_letter: Option<&str>,
    used_letters: &[char],
) -> StepResult {
    let n = disk.number.unwrap_or(0);
    if disk.style == PartitionStyle::Raw {
        return Err(format!("Datenträger {n} ist nicht initialisiert. Bitte zuerst initialisieren (GPT oder MBR)."));
    }
    if !start.is_multiple_of(MIB) || !size.is_multiple_of(MIB) || size == 0 {
        return Err("Start und Größe neuer Partitionen müssen Vielfache von 1 MB sein.".into());
    }
    let end = start + size;
    let region = disk.unallocated.iter().find(|r| r.start_bytes <= start && end <= r.end());
    match region {
        None => {
            return Err(format!("Der Bereich {} ab {} ist nicht vollständig frei.", fmt_size(size), fmt_size(start)))
        }
        Some(r) if r.logical => {
            return Err("Neue logische Partitionen in erweiterten Partitionen werden noch nicht unterstützt.".into())
        }
        Some(_) => {}
    }
    match disk.style {
        PartitionStyle::Gpt if disk.partitions.len() >= GPT_MAX_ENTRIES => {
            return Err("Die GPT-Partitionstabelle ist voll (128 Einträge).".into())
        }
        PartitionStyle::Mbr if disk.partitions.iter().filter(|p| !p.logical).count() >= 4 => {
            return Err("MBR erlaubt höchstens 4 primäre Partitionen. Für mehr Partitionen GPT verwenden.".into())
        }
        _ => {}
    }

    let fs = filesystem.map(|f| validate_fs(f, size, label)).transpose()?;
    if fs.is_none() && label.is_some_and(|l| !l.is_empty()) {
        return Err("Eine Bezeichnung ist nur mit Dateisystem möglich.".into());
    }

    let mut mount_points = Vec::new();
    let letter_text = match drive_letter.unwrap_or("auto") {
        "auto" | "" => "Laufwerksbuchstabe automatisch".to_string(),
        "none" => "ohne Laufwerksbuchstaben".to_string(),
        l => {
            let c =
                l.chars().next().filter(|c| c.is_ascii_alphabetic() && l.len() == 1).map(|c| c.to_ascii_uppercase());
            let Some(c) = c else { return Err(format!("Ungültiger Laufwerksbuchstabe „{l}“.")) };
            if used_letters.contains(&c) {
                return Err(format!("Laufwerksbuchstabe {c}: ist bereits vergeben."));
            }
            mount_points.push(format!("{c}:\\"));
            format!("Laufwerk {c}:")
        }
    };

    let (type_id, type_name) = match (disk.style, fs.as_deref()) {
        (PartitionStyle::Gpt, _) => (GPT_BASIC_DATA.to_string(), "Basic Data".to_string()),
        (_, Some("FAT32")) => ("0x0C".to_string(), "FAT32".to_string()),
        _ => ("0x07".to_string(), "NTFS / exFAT".to_string()),
    };
    disk.partitions.push(Partition {
        number: 0,
        start_bytes: start,
        size_bytes: size,
        type_id,
        type_name,
        role: PartitionRole::Data,
        filesystem: fs.clone(),
        label: label.filter(|l| !l.is_empty()).map(str::to_string),
        mount_points,
        pending: Some(PendingChange::New),
        ..Default::default()
    });
    disk.partitions.sort_by_key(|p| p.start_bytes);

    let what = fs.as_deref().unwrap_or("unformatiert");
    Ok((
        format!("Neue Partition auf Datenträger {n}: {} {what}{}, {letter_text}", fmt_size(size), quoted_label(label)),
        vec![],
    ))
}

fn delete(disk: &mut Disk, start: u64) -> StepResult {
    let i = find_partition(disk, start)?;
    let p = &disk.partitions[i];
    guard_system(disk, p, "gelöscht")?;
    let desc = format!("{} löschen", describe(disk, p));
    let mut warnings = Vec::new();
    if p.pending != Some(PendingChange::New) {
        warnings.push(format!("Alle Daten auf {} gehen verloren.", describe(disk, p)));
    }
    if p.role == PartitionRole::EfiSystem {
        warnings.push(
            "Das ist eine EFI-Systempartition. Andere Betriebssysteme starten danach eventuell nicht mehr.".into(),
        );
    }
    disk.partitions.remove(i);
    Ok((desc, warnings))
}

fn format(disk: &mut Disk, start: u64, filesystem: &str, label: Option<&str>) -> StepResult {
    let i = find_partition(disk, start)?;
    let p = &disk.partitions[i];
    guard_system(disk, p, "formatiert")?;
    if p.role == PartitionRole::MicrosoftReserved {
        return Err("Die MSR-Partition enthält kein Dateisystem und kann nicht formatiert werden.".into());
    }
    let fs = validate_fs(filesystem, p.size_bytes, label)?;
    let desc = format!("{} als {fs} formatieren{}", describe(disk, p), quoted_label(label));
    let mut warnings = Vec::new();
    if p.pending != Some(PendingChange::New) {
        warnings.push(format!("Alle Daten auf {} gehen verloren.", describe(disk, p)));
    }
    let p = &mut disk.partitions[i];
    if disk.style == PartitionStyle::Mbr {
        p.type_id = if fs == "FAT32" { "0x0C".into() } else { "0x07".into() };
    } else if p.type_id.eq_ignore_ascii_case(GPT_EFI_SYSTEM) {
        warnings.push("Die Partition behält den Typ „EFI System“.".into());
    }
    p.filesystem = Some(fs);
    p.label = label.filter(|l| !l.is_empty()).map(str::to_string);
    p.free_bytes = None;
    if p.pending != Some(PendingChange::New) {
        p.pending = Some(PendingChange::Formatted);
    }
    Ok((desc, warnings))
}

fn resize(disk: &mut Disk, start: u64, new_size: u64) -> StepResult {
    let i = find_partition(disk, start)?;
    let ss = u64::from(disk.sector_size.max(512));
    let p = &disk.partitions[i];
    if p.filesystem.as_deref() != Some("NTFS") {
        return Err("Die Größe kann derzeit nur bei NTFS-Partitionen geändert werden.".into());
    }
    if !new_size.is_multiple_of(ss) {
        return Err(format!("Die neue Größe muss ein Vielfaches der Sektorgröße ({ss} Bytes) sein."));
    }
    if new_size == p.size_bytes {
        return Err("Die Größe ist unverändert.".into());
    }
    if new_size < NTFS_MIN {
        return Err(format!("NTFS benötigt mindestens {}.", fmt_size(NTFS_MIN)));
    }

    let mut warnings = Vec::new();
    let verb = if new_size > p.size_bytes {
        // The partition can only grow into directly following free space.
        let limit = disk
            .partitions
            .iter()
            .filter(|o| o.start_bytes > p.start_bytes && o.logical == p.logical)
            .filter(|o| !(p.logical && o.role == PartitionRole::Extended))
            .map(|o| o.start_bytes)
            .min()
            .unwrap_or_else(|| {
                if p.logical {
                    disk.partitions
                        .iter()
                        .find(|e| e.role == PartitionRole::Extended && !e.logical)
                        .map(|e| e.start_bytes + e.size_bytes)
                        .unwrap_or(usable_end(disk))
                } else {
                    usable_end(disk)
                }
            });
        let max = limit.saturating_sub(p.start_bytes);
        if new_size > max {
            return Err(format!(
                "Nach der Partition sind nur {} frei, die Partition kann höchstens {} groß werden.",
                fmt_size(max.saturating_sub(p.size_bytes)),
                fmt_size(max)
            ));
        }
        "vergrößern"
    } else {
        if let Some(free) = p.free_bytes {
            let used = p.size_bytes.saturating_sub(free);
            let min = used + SHRINK_MARGIN;
            if new_size < min {
                return Err(format!(
                    "Auf der Partition sind {} belegt. Sie kann auf höchstens {} verkleinert werden.",
                    fmt_size(used),
                    fmt_size(min.div_ceil(MIB) * MIB)
                ));
            }
        }
        warnings.push(
            "Unverschiebbare Dateien (Auslagerungsdatei, Schattenkopien) können das Verkleinern begrenzen. \
             Die tatsächliche Mindestgröße wird beim Anwenden geprüft."
                .into(),
        );
        "verkleinern"
    };

    let desc = format!("{} von {} auf {} {verb}", describe(disk, p), fmt_size(p.size_bytes), fmt_size(new_size));
    let p = &mut disk.partitions[i];
    if let Some(free) = p.free_bytes {
        p.free_bytes = Some(if new_size > p.size_bytes {
            free + (new_size - p.size_bytes)
        } else {
            free - (p.size_bytes - new_size)
        });
    }
    p.size_bytes = new_size;
    if p.pending.is_none() {
        p.pending = Some(PendingChange::Resized);
    }
    Ok((desc, warnings))
}

/// Parse `"auto"`, `"none"` or a free drive letter.
fn parse_letter(value: Option<&str>, used: &[char]) -> Result<LetterChoice, String> {
    match value.unwrap_or("auto") {
        "auto" | "" => Ok(LetterChoice::Auto),
        "none" => Ok(LetterChoice::None),
        l => {
            let c = l
                .chars()
                .next()
                .filter(|c| c.is_ascii_alphabetic() && l.trim_end_matches([':', '\\']).len() == 1)
                .map(|c| c.to_ascii_uppercase())
                .ok_or_else(|| format!("Ungültiger Laufwerksbuchstabe „{l}“."))?;
            if used.contains(&c) {
                return Err(format!("Laufwerksbuchstabe {c}: ist bereits vergeben."));
            }
            Ok(LetterChoice::Letter(c))
        }
    }
}

enum LetterChoice {
    Auto,
    None,
    Letter(char),
}

impl LetterChoice {
    fn describe(&self) -> String {
        match self {
            LetterChoice::Auto => "Laufwerksbuchstabe automatisch".into(),
            LetterChoice::None => "ohne Laufwerksbuchstaben".into(),
            LetterChoice::Letter(c) => format!("Laufwerk {c}:"),
        }
    }

    fn mount_points(&self) -> Vec<String> {
        match self {
            LetterChoice::Letter(c) => vec![format!("{c}:\\")],
            _ => vec![],
        }
    }
}

fn set_label(disk: &mut Disk, start: u64, label: &str) -> StepResult {
    let i = find_partition(disk, start)?;
    let p = &disk.partitions[i];
    let Some(fs) = p.filesystem.clone() else {
        return Err("Die Partition hat kein Dateisystem, eine Bezeichnung ist nicht möglich.".into());
    };
    if !matches!(fs.as_str(), "NTFS" | "FAT32" | "exFAT") {
        return Err(format!("Bezeichnungen für {fs} werden nicht unterstützt."));
    }
    validate_fs(&fs, p.size_bytes, Some(label))?;
    let desc = if label.is_empty() {
        format!("Bezeichnung von {} entfernen", describe(disk, p))
    } else {
        format!("Bezeichnung von {} in „{label}“ ändern", describe(disk, p))
    };
    disk.partitions[i].label = (!label.is_empty()).then(|| label.to_string());
    Ok((desc, vec![]))
}

fn set_drive_letter(disk: &mut Disk, start: u64, letter: &str, used: &[char]) -> StepResult {
    let i = find_partition(disk, start)?;
    let p = &disk.partitions[i];
    if p.is_system {
        return Err("Der Laufwerksbuchstabe der Windows-Systempartition kann nicht geändert werden.".into());
    }
    if p.filesystem.is_none() {
        return Err("Ohne Dateisystem kann kein Laufwerksbuchstabe vergeben werden.".into());
    }
    let own: Vec<char> = p.mount_points.iter().filter_map(|m| drive_letter_of(m)).collect();
    let others: Vec<char> = used.iter().copied().filter(|c| !own.contains(c)).collect();
    let choice = match parse_letter(Some(letter), &others)? {
        LetterChoice::Auto => return Err("Bitte einen bestimmten Laufwerksbuchstaben oder „keiner“ wählen.".into()),
        c => c,
    };
    let desc = match &choice {
        LetterChoice::None => format!("Laufwerksbuchstaben von {} entfernen", describe(disk, p)),
        c => format!("{} erhält {}", describe(disk, p), c.describe()),
    };
    let mut warnings = vec![];
    if !own.is_empty() {
        warnings.push("Programme oder Verknüpfungen, die den alten Laufwerksbuchstaben nutzen, funktionieren danach eventuell nicht mehr.".into());
    }
    let p = &mut disk.partitions[i];
    p.mount_points.retain(|m| drive_letter_of(m).is_none());
    p.mount_points.extend(choice.mount_points());
    Ok((desc, warnings))
}

fn copy_partition(
    disks: &mut [Disk],
    disk: u32,
    start: u64,
    target_disk: u32,
    target_start: u64,
    drive_letter: Option<&str>,
    used: &[char],
) -> StepResult {
    let src_disk = disks.iter().find(|d| d.number == Some(disk)).ok_or(format!("Datenträger {disk} nicht gefunden"))?;
    let i = find_partition(src_disk, start)?;
    let src = src_disk.partitions[i].clone();
    if src.is_system {
        return Err("Die laufende Windows-Partition kann im Betrieb nicht kopiert werden.".into());
    }
    if !matches!(src.filesystem.as_deref(), Some("NTFS" | "FAT32" | "exFAT")) {
        return Err("Kopiert werden können Partitionen mit NTFS, FAT32 oder exFAT.".into());
    }
    if src.pending == Some(PendingChange::New) {
        return Err("Eine neu geplante Partition kann erst nach dem Anwenden kopiert werden.".into());
    }
    let src_desc = describe(src_disk, &src);
    let src_sector = src_disk.sector_size;

    let target = disks
        .iter_mut()
        .find(|d| d.number == Some(target_disk))
        .ok_or(format!("Datenträger {target_disk} nicht gefunden"))?;
    if target.sector_size != src_sector {
        return Err("Quelle und Ziel haben unterschiedliche Sektorgrößen; Kopieren ist so nicht möglich.".into());
    }
    let choice = parse_letter(drive_letter, used)?;
    // Same checks as for a new partition of the same size.
    let size = src.size_bytes;
    create(target, target_start, size.div_ceil(MIB) * MIB, None, None, Some("none"), used)
        .map_err(|e| e.replace("Start und Größe neuer Partitionen", "Die Zielposition"))?;
    let new = target.partitions.iter_mut().find(|p| p.start_bytes == target_start).expect("just created");
    new.size_bytes = size;
    new.filesystem = src.filesystem.clone();
    new.label = src.label.clone();
    new.free_bytes = src.free_bytes;
    new.mount_points = choice.mount_points();
    if target.style == PartitionStyle::Gpt && src.role == PartitionRole::Recovery {
        new.type_id = src.type_id.clone();
        new.type_name = src.type_name.clone();
    }
    recompute_unallocated(target);

    let mut warnings = vec![];
    if !src.mount_points.is_empty() {
        warnings.push(format!("{src_desc} ist während des Kopierens gesperrt. Bitte geöffnete Dateien schließen."));
    }
    let minutes = size / ESTIMATED_COPY_BYTES_PER_SEC / 60;
    if minutes >= 1 {
        warnings.push(format!("Dauer ungefähr {minutes} Minute(n)."));
    }
    Ok((
        format!("{src_desc} nach Datenträger {target_disk} kopieren ({}, {})", fmt_size(size), choice.describe()),
        warnings,
    ))
}

/// Rough copy speed for duration estimates in warnings.
const ESTIMATED_COPY_BYTES_PER_SEC: u64 = 150 * MIB;

fn move_partition(disk: &mut Disk, start: u64, new_start: u64) -> StepResult {
    let i = find_partition(disk, start)?;
    let p = &disk.partitions[i];
    if p.is_system && disk.style != PartitionStyle::Gpt {
        return Err("Der Boot-Modus unterstützt nur GPT-Datenträger (UEFI).".into());
    }
    if disk.is_system_disk && matches!(p.role, PartitionRole::EfiSystem | PartitionRole::MicrosoftReserved) {
        return Err(format!("{} wird zum Starten von Windows benötigt und wird nicht verschoben.", p.type_name));
    }
    if p.logical {
        return Err("Logische Partitionen können noch nicht verschoben werden.".into());
    }
    if p.pending == Some(PendingChange::New) {
        return Err("Neue Partitionen bitte gleich an der gewünschten Stelle anlegen.".into());
    }
    if new_start == start {
        return Err("Die Position ist unverändert.".into());
    }
    if !new_start.is_multiple_of(MIB) {
        return Err("Die neue Position muss auf 1 MB ausgerichtet sein.".into());
    }
    let ss = u64::from(disk.sector_size.max(512));
    if !p.size_bytes.is_multiple_of(ss) {
        return Err("Die Partitionsgröße ist kein Vielfaches der Sektorgröße.".into());
    }
    let (new_end, size) = (new_start + p.size_bytes, p.size_bytes);
    let first_usable = if disk.style == PartitionStyle::Gpt { 34 * ss } else { ss };
    if new_start < first_usable || new_end > usable_end(disk) {
        return Err("Die neue Position liegt außerhalb des nutzbaren Bereichs.".into());
    }
    let overlaps = disk.partitions.iter().enumerate().any(|(j, o)| {
        j != i
            && !(o.logical || matches!(o.role, PartitionRole::Protective))
            && new_start < o.start_bytes + o.size_bytes
            && o.start_bytes < new_end
    });
    if overlaps {
        return Err("Am Ziel liegt eine andere Partition. Verschieben geht nur in angrenzenden freien Platz.".into());
    }

    let mut warnings = vec![];
    let name = describe(disk, p);
    if !p.mount_points.is_empty() {
        warnings.push(format!(
            "{name} ist während des Verschiebens nicht verfügbar. Bitte vorher alle geöffneten Dateien schließen."
        ));
    }
    let minutes = size / ESTIMATED_COPY_BYTES_PER_SEC / 60;
    if minutes >= 1 {
        warnings.push(format!("Dauer ungefähr {minutes} Minute(n), abhängig vom Datenträger."));
    }
    warnings.push(
        "Bei einer Unterbrechung (z. B. Stromausfall) bleibt die Partition ausgeblendet und die Verschiebung \
         kann mit Partferry fortgesetzt werden. Den Rechner währenddessen nicht ausschalten."
            .into(),
    );
    if p.role == PartitionRole::Recovery && disk.is_system_disk {
        warnings.push(
            "Die Windows-Wiederherstellung (WinRE) wird dafür kurz deaktiviert und danach wieder aktiviert.".into(),
        );
    }
    let direction = if new_start < start { "nach vorne" } else { "nach hinten" };
    let desc = format!("{name} um {} {direction} verschieben", fmt_size(start.abs_diff(new_start)));

    let p = &mut disk.partitions[i];
    p.start_bytes = new_start;
    if p.pending.is_none() {
        p.pending = Some(PendingChange::Moved);
    }
    disk.partitions.sort_by_key(|p| p.start_bytes);
    Ok((desc, warnings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{GPT_MS_RESERVED, GPT_WINDOWS_RECOVERY};

    fn part(
        number: u32,
        start_mib: u64,
        size_mib: u64,
        type_id: &str,
        role: PartitionRole,
        fs: Option<&str>,
    ) -> Partition {
        Partition {
            number,
            start_bytes: start_mib * MIB,
            size_bytes: size_mib * MIB,
            type_id: type_id.into(),
            type_name: format!("{role:?}"),
            role,
            filesystem: fs.map(Into::into),
            ..Default::default()
        }
    }

    /// Fictional system disk: EFI, MSR, C: (NTFS, 60 % used), recovery, 2 GiB free at the end.
    fn system_disk() -> Disk {
        let mut c = part(3, 117, 50 * 1024, GPT_BASIC_DATA, PartitionRole::Data, Some("NTFS"));
        c.mount_points = vec!["C:\\".into()];
        c.is_system = true;
        c.free_bytes = Some(20 * GIB);
        let mut d = Disk {
            number: Some(0),
            path: r"\\.\PhysicalDrive0".into(),
            model: None,
            bus_type: None,
            removable: false,
            size_bytes: 60 * GIB,
            sector_size: 512,
            style: PartitionStyle::Gpt,
            disk_id: Some("11111111-2222-3333-4444-555555555555".into()),
            is_system_disk: true,
            partitions: vec![
                part(1, 1, 100, GPT_EFI_SYSTEM, PartitionRole::EfiSystem, Some("FAT32")),
                part(2, 101, 16, GPT_MS_RESERVED, PartitionRole::MicrosoftReserved, None),
                c,
                part(4, 117 + 50 * 1024, 700, GPT_WINDOWS_RECOVERY, PartitionRole::Recovery, Some("NTFS")),
            ],
            unallocated: vec![],
        };
        recompute_unallocated(&mut d);
        d
    }

    fn data_disk() -> Disk {
        let mut d = system_disk();
        d.number = Some(1);
        d.path = r"\\.\PhysicalDrive1".into();
        d.style = PartitionStyle::Raw;
        d.disk_id = None;
        d.is_system_disk = false;
        d.partitions.clear();
        d.size_bytes = 8 * GIB;
        recompute_unallocated(&mut d);
        d
    }

    fn run(disks: Vec<Disk>, ops: Vec<Operation>) -> PlanOutput {
        plan(PlanInput { disks, operations: ops, allow_boot_mode: false })
    }

    fn create(disk: u32, start_mib: u64, size_mib: u64, fs: Option<&str>) -> Operation {
        Operation::Create {
            disk,
            start_bytes: start_mib * MIB,
            size_bytes: size_mib * MIB,
            filesystem: fs.map(Into::into),
            label: None,
            drive_letter: None,
        }
    }

    #[test]
    fn json_shape_of_operations() {
        let json = r#"[{"op":"create","disk":1,"startBytes":1048576,"sizeBytes":1048576,"filesystem":"NTFS","driveLetter":"auto"},
                       {"op":"resize","disk":0,"startBytes":5,"newSizeBytes":6},
                       {"op":"initialize","disk":1,"style":"gpt"},
                       {"op":"delete","disk":1,"startBytes":7,"filesystem":null}]"#;
        let ops: Vec<Operation> = serde_json::from_str(json).unwrap();
        assert_eq!(ops.len(), 4);
        assert_eq!(ops[2], Operation::Initialize { disk: 1, style: PartitionStyle::Gpt });
    }

    #[test]
    fn initialize_then_create_and_format() {
        let out = run(
            vec![system_disk(), data_disk()],
            vec![
                Operation::Initialize { disk: 1, style: PartitionStyle::Gpt },
                create(1, 16, 1024, Some("ntfs")),
                Operation::Format {
                    disk: 1,
                    start_bytes: 16 * MIB,
                    filesystem: "exFAT".into(),
                    label: Some("Daten".into()),
                },
            ],
        );
        assert!(out.error.is_none(), "{:?}", out.error);
        assert_eq!(out.steps.len(), 3);
        let d = &out.disks[1];
        assert_eq!(d.style, PartitionStyle::Gpt);
        assert_eq!(d.partitions[0].role, PartitionRole::MicrosoftReserved, "Windows creates an MSR on GPT init");
        let p = &d.partitions[1];
        assert_eq!(p.filesystem.as_deref(), Some("exFAT"));
        assert_eq!(p.pending, Some(PendingChange::New), "formatting a new partition keeps it 'new'");
        assert!(out.steps[2].warnings.is_empty(), "no data-loss warning for a new partition");
        assert_eq!(d.unallocated[0].start_bytes, 1040 * MIB);
        assert_eq!(out.fingerprints.len(), 1);
    }

    #[test]
    fn create_requires_free_space_and_initialized_disk() {
        let out = run(vec![data_disk()], vec![create(1, 1, 100, None)]);
        assert!(out.error.unwrap().message.contains("nicht initialisiert"));

        let out = run(vec![system_disk()], vec![create(0, 200, 100, Some("NTFS"))]);
        assert!(out.error.unwrap().message.contains("nicht vollständig frei"));
    }

    #[test]
    fn fat32_limits() {
        let ops = vec![
            Operation::Initialize { disk: 1, style: PartitionStyle::Gpt },
            create(1, 16, 2100 * 1024, Some("FAT32")),
        ];
        let mut big = data_disk();
        big.size_bytes = 4096 * GIB;
        let err = run(vec![big], ops).error.unwrap();
        assert_eq!(err.index, 1);
        assert!(err.message.contains("2 TB"));
    }

    #[test]
    fn labels_are_checked() {
        let mut op = create(1, 16, 100, Some("FAT32"));
        if let Operation::Create { label, .. } = &mut op {
            *label = Some("ZU LANGER NAME".into());
        }
        let out = run(vec![data_disk()], vec![Operation::Initialize { disk: 1, style: PartitionStyle::Gpt }, op]);
        assert!(out.error.unwrap().message.contains("höchstens 11"));
    }

    #[test]
    fn drive_letter_conflicts() {
        let mut op = create(0, 117 + 50 * 1024 + 700, 500, Some("NTFS"));
        if let Operation::Create { drive_letter, .. } = &mut op {
            *drive_letter = Some("c".into());
        }
        assert!(run(vec![system_disk()], vec![op]).error.unwrap().message.contains("bereits vergeben"));
    }

    #[test]
    fn system_partitions_are_protected() {
        for (start, word) in [(117, "Systempartition"), (1, "benötigt"), (101, "benötigt")] {
            let out = run(vec![system_disk()], vec![Operation::Delete { disk: 0, start_bytes: start * MIB }]);
            assert!(out.error.unwrap().message.contains(word));
        }
        let out = run(
            vec![system_disk()],
            vec![Operation::Format { disk: 0, start_bytes: 117 * MIB, filesystem: "NTFS".into(), label: None }],
        );
        assert!(out.error.is_some());
    }

    #[test]
    fn gpt_init_reserves_msr_space() {
        let out = run(
            vec![data_disk()],
            vec![Operation::Initialize { disk: 1, style: PartitionStyle::Gpt }, create(1, 1, 100, None)],
        );
        assert!(out.error.unwrap().message.contains("nicht vollständig frei"));
    }

    #[test]
    fn mbr_primary_limit() {
        let mut ops = vec![Operation::Initialize { disk: 1, style: PartitionStyle::Mbr }];
        for i in 0..5 {
            ops.push(create(1, 1 + i * 100, 100, Some("NTFS")));
        }
        let out = run(vec![data_disk()], ops);
        let err = out.error.unwrap();
        assert_eq!(err.index, 5);
        assert!(err.message.contains("4 primäre"));
        assert_eq!(out.disks[0].partitions.len(), 4);
    }

    #[test]
    fn shrink_respects_used_space() {
        // C: is 50 GiB with 20 GiB free → 30 GiB used.
        let too_small = run(
            vec![system_disk()],
            vec![Operation::Resize { disk: 0, start_bytes: 117 * MIB, new_size_bytes: 25 * GIB }],
        );
        assert!(too_small.error.unwrap().message.contains("belegt"));

        let ok = run(
            vec![system_disk()],
            vec![Operation::Resize { disk: 0, start_bytes: 117 * MIB, new_size_bytes: 40 * GIB }],
        );
        assert!(ok.error.is_none());
        let c = &ok.disks[0].partitions[2];
        assert_eq!(c.size_bytes, 40 * GIB);
        assert_eq!(c.free_bytes, Some(10 * GIB));
        assert_eq!(c.pending, Some(PendingChange::Resized));
        assert!(!ok.steps[0].warnings.is_empty());
        // Freed space shows up between C: and the recovery partition.
        assert!(ok.disks[0]
            .unallocated
            .iter()
            .any(|r| r.start_bytes == 117 * MIB + 40 * GIB && r.size_bytes == 10 * GIB));
    }

    #[test]
    fn extend_is_blocked_by_recovery_partition() {
        // The classic case: free space exists, but behind the recovery partition.
        let out = run(
            vec![system_disk()],
            vec![Operation::Resize { disk: 0, start_bytes: 117 * MIB, new_size_bytes: 51 * GIB }],
        );
        assert!(out.error.unwrap().message.contains("höchstens"));
    }

    #[test]
    fn shrink_then_extend_again() {
        let out = run(
            vec![system_disk()],
            vec![
                Operation::Resize { disk: 0, start_bytes: 117 * MIB, new_size_bytes: 40 * GIB },
                Operation::Resize { disk: 0, start_bytes: 117 * MIB, new_size_bytes: 50 * GIB },
            ],
        );
        assert!(out.error.is_none(), "{:?}", out.error);
    }

    #[test]
    fn resize_only_for_ntfs() {
        let out =
            run(vec![system_disk()], vec![Operation::Resize { disk: 0, start_bytes: MIB, new_size_bytes: 200 * MIB }]);
        assert!(out.error.unwrap().message.contains("NTFS"));
    }

    #[test]
    fn delete_new_partition_and_reuse_space() {
        let out = run(
            vec![data_disk()],
            vec![
                Operation::Initialize { disk: 1, style: PartitionStyle::Gpt },
                create(1, 16, 500, Some("NTFS")),
                Operation::Delete { disk: 1, start_bytes: 16 * MIB },
                create(1, 16, 1000, Some("exFAT")),
            ],
        );
        assert!(out.error.is_none(), "{:?}", out.error);
        assert!(out.steps[2].warnings.is_empty());
        assert_eq!(out.disks[0].partitions.len(), 2);
    }

    #[test]
    fn fingerprint_changes_with_layout() {
        let a = system_disk();
        let mut b = system_disk();
        assert_eq!(fingerprint(&a), fingerprint(&b));
        b.partitions[2].size_bytes -= MIB;
        assert_ne!(fingerprint(&a), fingerprint(&b));
        // Free space or labels do not matter.
        let mut c = system_disk();
        c.partitions[2].free_bytes = Some(1);
        c.partitions[2].label = Some("X".into());
        assert_eq!(fingerprint(&a), fingerprint(&c));
    }

    /// The classic case: move the recovery partition to the end, then extend C:.
    #[test]
    fn move_recovery_then_extend_system_partition() {
        let recovery_start = (117 + 50 * 1024) * MIB;
        let free_end = system_disk().unallocated.last().unwrap().end();
        let new_start = (free_end - 700 * MIB) / MIB * MIB;
        let out = run(
            vec![system_disk()],
            vec![
                Operation::Move { disk: 0, start_bytes: recovery_start, new_start_bytes: new_start },
                Operation::Resize { disk: 0, start_bytes: 117 * MIB, new_size_bytes: new_start - 117 * MIB },
            ],
        );
        assert!(out.error.is_none(), "{:?}", out.error);
        assert!(out.steps[0].warnings.iter().any(|w| w.contains("WinRE")));
        let d = &out.disks[0];
        assert_eq!(d.partitions[3].pending, Some(PendingChange::Moved));
        assert_eq!(d.partitions[2].size_bytes + d.partitions[2].start_bytes, d.partitions[3].start_bytes);
    }

    #[test]
    fn move_rules() {
        let recovery = (117 + 50 * 1024) * MIB;
        let cases = [
            (117 * MIB, 200 * MIB, "laufende Windows-Partition"),
            (MIB, 300 * MIB, "benötigt"),
            (recovery, recovery + 12345, "ausgerichtet"),
            (recovery, 200 * MIB, "andere Partition"),
            (recovery, 64 * GIB, "außerhalb"),
            (recovery, recovery, "unverändert"),
        ];
        for (start, new_start, expected) in cases {
            let out = run(
                vec![system_disk()],
                vec![Operation::Move { disk: 0, start_bytes: start, new_start_bytes: new_start }],
            );
            let msg = out.error.map(|e| e.message).unwrap_or_default();
            assert!(msg.contains(expected), "{start}->{new_start}: {msg}");
        }
    }

    #[test]
    fn fat32_above_32_gb_uses_own_formatter() {
        let mut big = data_disk();
        big.size_bytes = 64 * GIB;
        let ops = vec![
            Operation::Initialize { disk: 1, style: PartitionStyle::Gpt },
            create(1, 16, 40 * 1024, Some("FAT32")),
        ];
        let out = run(vec![big], ops);
        assert!(out.error.is_none(), "{:?}", out.error);
    }

    #[test]
    fn label_and_letter_changes() {
        let out = run(
            vec![system_disk()],
            vec![
                Operation::SetLabel { disk: 0, start_bytes: 117 * MIB, label: "Windows".into() },
                Operation::SetDriveLetter { disk: 0, start_bytes: (117 + 50 * 1024) * MIB, drive_letter: "R".into() },
            ],
        );
        assert!(out.error.is_none(), "{:?}", out.error);
        assert_eq!(out.disks[0].partitions[2].label.as_deref(), Some("Windows"));
        assert_eq!(out.disks[0].partitions[3].mount_points, vec!["R:\\".to_string()]);

        let err = |op| run(vec![system_disk()], vec![op]).error.unwrap().message;
        assert!(err(Operation::SetDriveLetter { disk: 0, start_bytes: 117 * MIB, drive_letter: "D".into() })
            .contains("Systempartition"));
        assert!(err(Operation::SetLabel { disk: 0, start_bytes: MIB, label: "VIEL ZU LANGER NAME".into() })
            .contains("höchstens 11"));
        assert!(err(Operation::SetLabel { disk: 0, start_bytes: 101 * MIB, label: "X".into() })
            .contains("kein Dateisystem"));
    }

    #[test]
    fn copy_to_other_disk() {
        let mut src = system_disk();
        src.is_system_disk = false;
        src.partitions[2].is_system = false;
        src.partitions[2].mount_points = vec!["D:\\".into()];
        let mut target = data_disk();
        target.style = PartitionStyle::Gpt;
        target.size_bytes = 64 * GIB;
        recompute_unallocated(&mut target);
        let op = Operation::Copy {
            disk: 0,
            start_bytes: 117 * MIB,
            target_disk: 1,
            target_start_bytes: MIB,
            drive_letter: Some("E".into()),
        };
        let out = run(vec![src, target], vec![op]);
        assert!(out.error.is_none(), "{:?}", out.error);
        assert_eq!(out.fingerprints.len(), 2, "source and target disk are both fingerprinted");
        let copy = &out.disks[1].partitions[0];
        assert_eq!(copy.size_bytes, 50 * GIB);
        assert_eq!(copy.filesystem.as_deref(), Some("NTFS"));
        assert_eq!(copy.mount_points, vec!["E:\\".to_string()]);
        assert_eq!(copy.pending, Some(PendingChange::New));
        assert!(out.steps[0].warnings.iter().any(|w| w.contains("gesperrt")));
    }

    #[test]
    fn copy_rules() {
        let op = Operation::Copy {
            disk: 0,
            start_bytes: 117 * MIB,
            target_disk: 0,
            target_start_bytes: 60 * GIB,
            drive_letter: None,
        };
        assert!(run(vec![system_disk()], vec![op]).error.unwrap().message.contains("laufende Windows-Partition"));
        let mut d = system_disk();
        d.partitions[2].is_system = false;
        d.is_system_disk = false;
        let op = Operation::Copy {
            disk: 0,
            start_bytes: 117 * MIB,
            target_disk: 0,
            target_start_bytes: 59 * GIB,
            drive_letter: None,
        };
        assert!(run(vec![d], vec![op]).error.unwrap().message.contains("nicht vollständig frei"));
    }

    /// Fictional disk with 1 GB free space in front of C: (e.g. after deleting an old partition).
    fn disk_with_gap_before_c() -> Disk {
        let mut d = system_disk();
        d.partitions[2].start_bytes = 1117 * MIB;
        d.partitions[2].size_bytes = 49 * GIB;
        recompute_unallocated(&mut d);
        d
    }

    #[test]
    fn boot_mode_moves_system_partition_first() {
        let input = |ops, allow| {
            plan(PlanInput { disks: vec![disk_with_gap_before_c()], operations: ops, allow_boot_mode: allow })
        };
        let mv = Operation::Move { disk: 0, start_bytes: 1117 * MIB, new_start_bytes: 117 * MIB };
        let grow = Operation::Resize { disk: 0, start_bytes: 117 * MIB, new_size_bytes: 50 * GIB };

        let out = input(vec![mv.clone(), grow.clone()], false);
        assert!(out.error.unwrap().message.contains("Boot-Modus"));

        let out = input(vec![mv.clone(), grow], true);
        assert!(out.error.is_none(), "{:?}", out.error);
        assert!(out.steps[0].requires_reboot && !out.steps[1].requires_reboot);
        assert!(out.steps[0].warnings.iter().any(|w| w.contains("EXPERIMENTELL")));
        assert_eq!(out.disks[0].partitions[2].start_bytes, 117 * MIB);
        assert_eq!(out.disks[0].partitions[2].size_bytes, 50 * GIB);

        // Online steps before the boot block are fine (e.g. delete the partition in front of C: first).
        let label = Operation::SetLabel { disk: 0, start_bytes: 1117 * MIB, label: "X".into() };
        let out = input(vec![label.clone(), mv.clone()], true);
        assert!(out.error.is_none(), "{:?}", out.error);
        assert!(!out.steps[0].requires_reboot && out.steps[1].requires_reboot);

        // …but only one boot block per run.
        let back = Operation::Move { disk: 0, start_bytes: 117 * MIB, new_start_bytes: 1117 * MIB };
        let relabel = Operation::SetLabel { disk: 0, start_bytes: 117 * MIB, label: "Y".into() };
        let out = input(vec![mv, relabel, back], true);
        assert!(out.error.unwrap().message.contains("nur ein Neustart"));
    }

    #[test]
    fn boot_mode_needs_gpt() {
        let mut d = disk_with_gap_before_c();
        d.style = PartitionStyle::Mbr;
        let out = plan(PlanInput {
            disks: vec![d],
            operations: vec![Operation::Move { disk: 0, start_bytes: 1117 * MIB, new_start_bytes: 117 * MIB }],
            allow_boot_mode: true,
        });
        assert!(out.error.unwrap().message.contains("GPT"));
    }

    #[test]
    fn german_sizes() {
        assert_eq!(fmt_size(1536 * 1024 * 1024), "1,5 GB");
        assert_eq!(fmt_size(500 * MIB), "500 MB");
    }
}
