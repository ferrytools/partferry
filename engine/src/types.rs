//! Partition type tables (GPT type GUIDs, MBR type bytes) and GUID helpers.

use crate::model::PartitionRole;

/// Format a GUID stored in the on-disk mixed-endian layout
/// (`Data1` LE u32, `Data2` LE u16, `Data3` LE u16, `Data4` 8 raw bytes).
pub fn guid_to_string(b: &[u8; 16]) -> String {
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        u16::from_le_bytes([b[4], b[5]]),
        u16::from_le_bytes([b[6], b[7]]),
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

/// Inverse of [`guid_to_string`]. Used by tests and later by the write path.
pub fn guid_from_str(s: &str) -> Option<[u8; 16]> {
    let hex: String = s.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        return None;
    }
    let mut raw = [0u8; 16];
    for (i, byte) in raw.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&[raw[3], raw[2], raw[1], raw[0]]);
    out[4..6].copy_from_slice(&[raw[5], raw[4]]);
    out[6..8].copy_from_slice(&[raw[7], raw[6]]);
    out[8..16].copy_from_slice(&raw[8..16]);
    Some(out)
}

pub const GPT_EFI_SYSTEM: &str = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
pub const GPT_MS_RESERVED: &str = "E3C9E316-0B5C-4DB8-817D-F92DF00215AE";
pub const GPT_BASIC_DATA: &str = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7";
pub const GPT_WINDOWS_RECOVERY: &str = "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC";

const GPT_TYPES: &[(&str, &str, PartitionRole)] = &[
    (GPT_EFI_SYSTEM, "EFI System", PartitionRole::EfiSystem),
    (GPT_MS_RESERVED, "Microsoft Reserved", PartitionRole::MicrosoftReserved),
    (GPT_BASIC_DATA, "Basic Data", PartitionRole::Data),
    (GPT_WINDOWS_RECOVERY, "Windows Recovery", PartitionRole::Recovery),
    ("5808C8AA-7E8F-42E0-85D2-E1E90434CFB3", "LDM Metadata", PartitionRole::Other),
    ("AF9B60A0-1431-4F62-BC68-3311714A69AD", "LDM Data", PartitionRole::Other),
    ("E75CAF8F-F680-4CEE-AFA3-B001E56EFC2D", "Storage Spaces", PartitionRole::Other),
    ("0FC63DAF-8483-4772-8E79-3D69D8477DE4", "Linux Filesystem", PartitionRole::Linux),
    ("4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709", "Linux Root (x86-64)", PartitionRole::Linux),
    ("0657FD6D-A4AB-43C4-84E5-0933C84B4F4F", "Linux Swap", PartitionRole::Swap),
    ("E6D6D379-F507-44C2-A23C-238F2A3DF928", "Linux LVM", PartitionRole::Linux),
    ("BC13C2FF-59E6-4262-A352-B275FD6F7172", "Linux Extended Boot", PartitionRole::Linux),
    ("21686148-6449-6E6F-744E-656564454649", "BIOS Boot", PartitionRole::Other),
    ("48465300-0000-11AA-AA11-00306543ECAC", "Apple HFS+", PartitionRole::Other),
    ("7C3457EF-0000-11AA-AA11-00306543ECAC", "Apple APFS", PartitionRole::Other),
    (crate::mover::MOVE_IN_PROGRESS_GPT_TYPE, "Partferry: Verschiebung läuft", PartitionRole::Other),
];

pub fn gpt_type_info(type_guid: &str) -> (String, PartitionRole) {
    GPT_TYPES
        .iter()
        .find(|(g, _, _)| g.eq_ignore_ascii_case(type_guid))
        .map(|(_, name, role)| (name.to_string(), *role))
        .unwrap_or_else(|| ("Unknown".to_string(), PartitionRole::Other))
}

pub fn mbr_type_info(t: u8) -> (String, PartitionRole) {
    let (name, role) = match t {
        0x01 => ("FAT12", PartitionRole::Data),
        0x04 | 0x06 | 0x0E => ("FAT16", PartitionRole::Data),
        0x05 | 0x0F | 0x85 => ("Extended", PartitionRole::Extended),
        0x07 => ("NTFS / exFAT", PartitionRole::Data),
        0x0B | 0x0C => ("FAT32", PartitionRole::Data),
        0x12 => ("OEM Service", PartitionRole::Recovery),
        0x27 => ("Windows Recovery", PartitionRole::Recovery),
        0x42 => ("Windows Dynamic", PartitionRole::Other),
        0x82 => ("Linux Swap", PartitionRole::Swap),
        0x83 => ("Linux", PartitionRole::Linux),
        0x8E => ("Linux LVM", PartitionRole::Linux),
        0xEE => ("GPT Protective", PartitionRole::Protective),
        0xEF => ("EFI System", PartitionRole::EfiSystem),
        crate::mover::MOVE_IN_PROGRESS_MBR_TYPE => ("Partferry: Verschiebung läuft", PartitionRole::Other),
        _ => ("Unknown", PartitionRole::Other),
    };
    (name.to_string(), role)
}

pub fn is_mbr_extended(t: u8) -> bool {
    matches!(t, 0x05 | 0x0F | 0x85)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_roundtrip() {
        let raw = guid_from_str(GPT_BASIC_DATA).unwrap();
        // Known on-disk bytes of the Basic Data GUID.
        assert_eq!(&raw[..4], &[0xA2, 0xA0, 0xD0, 0xEB]);
        assert_eq!(guid_to_string(&raw), GPT_BASIC_DATA);
    }

    #[test]
    fn known_types() {
        assert_eq!(gpt_type_info(GPT_EFI_SYSTEM).1, PartitionRole::EfiSystem);
        assert_eq!(gpt_type_info("de94bba4-06d1-4d40-a16a-bfd50179d6ac").1, PartitionRole::Recovery);
        assert_eq!(mbr_type_info(0x27).1, PartitionRole::Recovery);
        assert!(is_mbr_extended(0x0F));
    }
}
