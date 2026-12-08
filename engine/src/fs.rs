//! File system detection from a partition's first sector (boot sector / VBR).

/// Result of probing a volume boot record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsProbe {
    pub filesystem: &'static str,
    pub label: Option<String>,
}

/// Detect NTFS, exFAT, FAT12/16/32 and ReFS from the first 512 bytes of a partition.
/// Returns `None` if the sector does not look like any supported file system.
pub fn probe(vbr: &[u8]) -> Option<FsProbe> {
    if vbr.len() < 512 {
        return None;
    }
    if &vbr[3..11] == b"NTFS    " {
        // The NTFS label lives in the $Volume MFT record, not in the boot sector.
        return Some(FsProbe { filesystem: "NTFS", label: None });
    }
    if &vbr[3..11] == b"EXFAT   " {
        return Some(FsProbe { filesystem: "exFAT", label: None });
    }
    if &vbr[3..11] == b"ReFS\0\0\0\0" {
        return Some(FsProbe { filesystem: "ReFS", label: None });
    }
    let has_boot_sig = vbr[510] == 0x55 && vbr[511] == 0xAA;
    if has_boot_sig && &vbr[82..90] == b"FAT32   " {
        return Some(FsProbe { filesystem: "FAT32", label: fat_label(&vbr[71..82]) });
    }
    if has_boot_sig && (&vbr[54..62] == b"FAT16   " || &vbr[54..62] == b"FAT12   " || &vbr[54..62] == b"FAT     ") {
        let fs = if &vbr[54..62] == b"FAT12   " { "FAT12" } else { "FAT16" };
        return Some(FsProbe { filesystem: fs, label: fat_label(&vbr[43..54]) });
    }
    None
}

fn fat_label(raw: &[u8]) -> Option<String> {
    let s: String = raw.iter().map(|&b| b as char).collect::<String>().trim_end().to_string();
    if s.is_empty() || s == "NO NAME" {
        None
    } else {
        Some(s)
    }
}

/// Normalize file system names reported by Windows (`GetVolumeInformationW`).
pub fn normalize_windows_fs_name(name: &str) -> String {
    match name.to_ascii_uppercase().as_str() {
        "NTFS" => "NTFS".into(),
        "FAT32" => "FAT32".into(),
        "FAT" => "FAT16".into(),
        "EXFAT" => "exFAT".into(),
        "REFS" => "ReFS".into(),
        "UDF" => "UDF".into(),
        _ => name.to_string(),
    }
}

#[cfg(test)]
pub(crate) mod testdata {
    /// Minimal boot sectors for tests – only the fields the probe looks at.
    pub fn ntfs() -> Vec<u8> {
        let mut s = vec![0u8; 512];
        s[0..3].copy_from_slice(&[0xEB, 0x52, 0x90]);
        s[3..11].copy_from_slice(b"NTFS    ");
        s[510] = 0x55;
        s[511] = 0xAA;
        s
    }

    pub fn fat32(label: &str) -> Vec<u8> {
        let mut s = vec![0u8; 512];
        s[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
        let mut l = [b' '; 11];
        l[..label.len()].copy_from_slice(label.as_bytes());
        s[71..82].copy_from_slice(&l);
        s[82..90].copy_from_slice(b"FAT32   ");
        s[510] = 0x55;
        s[511] = 0xAA;
        s
    }

    pub fn exfat() -> Vec<u8> {
        let mut s = vec![0u8; 512];
        s[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
        s[3..11].copy_from_slice(b"EXFAT   ");
        s[510] = 0x55;
        s[511] = 0xAA;
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_supported_filesystems() {
        assert_eq!(probe(&testdata::ntfs()).unwrap().filesystem, "NTFS");
        assert_eq!(probe(&testdata::exfat()).unwrap().filesystem, "exFAT");
        let fat = probe(&testdata::fat32("BEISPIEL")).unwrap();
        assert_eq!(fat.filesystem, "FAT32");
        assert_eq!(fat.label.as_deref(), Some("BEISPIEL"));
    }

    #[test]
    fn empty_sector_is_unknown() {
        assert_eq!(probe(&[0u8; 512]), None);
    }

    #[test]
    fn fat32_without_label() {
        assert_eq!(probe(&testdata::fat32("NO NAME")).unwrap().label, None);
    }
}
