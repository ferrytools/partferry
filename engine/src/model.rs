//! Data model shared by all backends (Windows live disks, image files) and
//! serialized as JSON across the C ABI to the .NET UI.

use serde::{Deserialize, Serialize};

/// Partition table style of a disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PartitionStyle {
    Gpt,
    Mbr,
    Raw,
}

/// A physical disk (or disk image) with its partition layout.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Disk {
    /// Windows disk number (`\\.\PhysicalDriveN`); `None` for image files.
    pub number: Option<u32>,
    /// Device path or image file path.
    pub path: String,
    /// Vendor/product string reported by the device, if any.
    pub model: Option<String>,
    pub bus_type: Option<String>,
    pub removable: bool,
    pub size_bytes: u64,
    pub sector_size: u32,
    pub style: PartitionStyle,
    /// GPT disk GUID or MBR disk signature (`0x1234ABCD`).
    pub disk_id: Option<String>,
    /// True if the running Windows lives on this disk.
    pub is_system_disk: bool,
    pub partitions: Vec<Partition>,
    /// Unpartitioned space usable for new partitions (gaps ≥ 1 MiB).
    pub unallocated: Vec<Region>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Partition {
    /// Partition number as used by Windows (1-based).
    pub number: u32,
    pub start_bytes: u64,
    pub size_bytes: u64,
    /// GPT type GUID or MBR type byte (`0x07`).
    pub type_id: String,
    /// Human readable partition type ("EFI System", "Microsoft Reserved", ...).
    pub type_name: String,
    /// What the partition is used for; drives UI colors and safety rules.
    pub role: PartitionRole,
    /// GPT partition name.
    pub name: Option<String>,
    /// GPT unique partition GUID.
    pub unique_id: Option<String>,
    /// GPT attribute bits.
    pub gpt_attributes: Option<u64>,
    /// MBR active/boot flag.
    pub active: bool,
    /// MBR logical partition inside an extended partition.
    pub logical: bool,
    /// Detected file system ("NTFS", "FAT32", "exFAT", ...).
    pub filesystem: Option<String>,
    pub label: Option<String>,
    /// Drive letters / mount folders, e.g. `C:\`.
    pub mount_points: Vec<String>,
    pub free_bytes: Option<u64>,
    /// Holds the running Windows installation.
    pub is_system: bool,
    /// Set in plan previews for partitions changed by queued operations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending: Option<PendingChange>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PendingChange {
    New,
    Formatted,
    Resized,
    Moved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PartitionRole {
    #[default]
    Data,
    EfiSystem,
    MicrosoftReserved,
    Recovery,
    /// MBR extended partition container.
    Extended,
    /// Protective MBR entry or other placeholder.
    Protective,
    Linux,
    Swap,
    Other,
}

/// A byte range on a disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Region {
    pub start_bytes: u64,
    pub size_bytes: u64,
    /// Free space inside an MBR extended partition (only usable for logical partitions).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub logical: bool,
}

impl Region {
    pub fn end(&self) -> u64 {
        self.start_bytes + self.size_bytes
    }
}

pub const MIB: u64 = 1024 * 1024;

/// Compute unallocated gaps between `usable_start` and `usable_end` that are
/// at least 1 MiB in size. Extended-partition containers count as used; free
/// space inside them is computed separately with [`compute_logical_unallocated`].
pub fn compute_unallocated(partitions: &[Partition], usable_start: u64, usable_end: u64) -> Vec<Region> {
    let mut used: Vec<Region> = partitions
        .iter()
        .filter(|p| !p.logical && p.role != PartitionRole::Protective && p.size_bytes > 0)
        .map(|p| Region { start_bytes: p.start_bytes, size_bytes: p.size_bytes, logical: false })
        .collect();
    gaps_between(&mut used, usable_start, usable_end, false)
}

/// Free space inside an MBR extended partition, between its logical partitions.
pub fn compute_logical_unallocated(partitions: &[Partition], extended: &Region) -> Vec<Region> {
    let mut used: Vec<Region> = partitions
        .iter()
        .filter(|p| p.logical && p.size_bytes > 0)
        .map(|p| Region { start_bytes: p.start_bytes, size_bytes: p.size_bytes, logical: true })
        .collect();
    gaps_between(&mut used, extended.start_bytes, extended.end(), true)
}

fn gaps_between(used: &mut [Region], usable_start: u64, usable_end: u64, logical: bool) -> Vec<Region> {
    used.sort_by_key(|r| r.start_bytes);
    let mut gaps = Vec::new();
    let mut cursor = usable_start;
    for r in used.iter() {
        if r.start_bytes > cursor {
            push_gap(&mut gaps, cursor, r.start_bytes, logical);
        }
        cursor = cursor.max(r.end());
    }
    if usable_end > cursor {
        push_gap(&mut gaps, cursor, usable_end, logical);
    }
    gaps
}

fn push_gap(gaps: &mut Vec<Region>, start: u64, end: u64, logical: bool) {
    // Align to 1 MiB like Windows does, so the UI never offers unusable slivers.
    let aligned_start = start.div_ceil(MIB) * MIB;
    let aligned_end = end / MIB * MIB;
    // Inside an extended partition every logical partition is preceded by its
    // EBR (usually 1 MiB including alignment), so smaller gaps are not usable.
    let min = if logical { 2 * MIB } else { MIB };
    if aligned_end > aligned_start && aligned_end - aligned_start >= min {
        gaps.push(Region { start_bytes: aligned_start, size_bytes: aligned_end - aligned_start, logical });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(start_mib: u64, size_mib: u64) -> Partition {
        Partition { start_bytes: start_mib * MIB, size_bytes: size_mib * MIB, ..Default::default() }
    }

    #[test]
    fn finds_gaps_between_and_after_partitions() {
        let parts = vec![part(1, 100), part(200, 50)];
        let gaps = compute_unallocated(&parts, 17 * 1024, 1000 * MIB);
        assert_eq!(
            gaps,
            vec![
                Region { start_bytes: 101 * MIB, size_bytes: 99 * MIB, logical: false },
                Region { start_bytes: 250 * MIB, size_bytes: 750 * MIB, logical: false },
            ]
        );
    }

    #[test]
    fn ignores_slivers_below_one_mib() {
        let parts = vec![part(1, 100)];
        let gaps = compute_unallocated(&parts, MIB, 101 * MIB + 4096);
        assert!(gaps.is_empty());
    }

    #[test]
    fn extended_container_separates_primary_and_logical_gaps() {
        let mut ext = part(100, 500);
        ext.role = PartitionRole::Extended;
        let mut logical = part(101, 100);
        logical.logical = true;
        let parts = vec![part(1, 99), ext, logical];
        let gaps = compute_unallocated(&parts, MIB, 1000 * MIB);
        assert_eq!(gaps, vec![Region { start_bytes: 600 * MIB, size_bytes: 400 * MIB, logical: false }]);
        let ext_region = Region { start_bytes: 100 * MIB, size_bytes: 500 * MIB, logical: false };
        let inner = compute_logical_unallocated(&parts, &ext_region);
        assert_eq!(inner, vec![Region { start_bytes: 201 * MIB, size_bytes: 399 * MIB, logical: true }]);
    }
}
