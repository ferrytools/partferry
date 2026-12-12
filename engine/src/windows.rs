//! Live, read-only disk enumeration on Windows.
//!
//! Uses only IOCTLs that are declared with `FILE_ANY_ACCESS`
//! (`IOCTL_DISK_GET_DRIVE_LAYOUT_EX`, `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX`,
//! `IOCTL_STORAGE_QUERY_PROPERTY`, `IOCTL_STORAGE_GET_DEVICE_NUMBER`), so the
//! overview works without administrator rights. Raw sector reads (to detect
//! file systems on partitions that have no mounted volume) are attempted and
//! silently skipped when not elevated.
//!
//! Win32 structures are decoded from byte buffers at documented offsets
//! instead of `#[repr(C)]` mirrors; the offsets are asserted in the tests.

use std::ffi::c_void;
use std::io::{Read, Seek, SeekFrom};

use crate::fs::{normalize_windows_fs_name, probe};
use crate::model::{
    compute_logical_unallocated, compute_unallocated, Disk, Partition, PartitionRole, PartitionStyle, Region,
};
use crate::types::{gpt_type_info, guid_to_string, is_mbr_extended, mbr_type_info};

pub(crate) type Handle = *mut c_void;
type Bool = i32;

pub(crate) const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
pub(crate) const FILE_SHARE_READ_WRITE: u32 = 0x1 | 0x2;
pub(crate) const OPEN_EXISTING: u32 = 3;
const SEM_FAILCRITICALERRORS: u32 = 0x0001;
const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
const ERROR_MORE_DATA: i32 = 234;

pub(crate) const IOCTL_DISK_GET_DRIVE_LAYOUT_EX: u32 = 0x0007_0050;
const IOCTL_DISK_GET_DRIVE_GEOMETRY_EX: u32 = 0x0007_00A0;
const IOCTL_STORAGE_GET_DEVICE_NUMBER: u32 = 0x002D_1080;
const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
const FILE_DEVICE_DISK: u32 = 0x07;

const MAX_PHYSICAL_DRIVES: u32 = 64;

#[cfg_attr(windows, link(name = "kernel32"))]
extern "system" {
    pub(crate) fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        security: *mut c_void,
        disposition: u32,
        flags: u32,
        template: Handle,
    ) -> Handle;
    fn DeviceIoControl(
        device: Handle,
        code: u32,
        in_buf: *const c_void,
        in_size: u32,
        out_buf: *mut c_void,
        out_size: u32,
        returned: *mut u32,
        overlapped: *mut c_void,
    ) -> Bool;
    fn CloseHandle(h: Handle) -> Bool;
    fn FindFirstVolumeW(name: *mut u16, len: u32) -> Handle;
    fn FindNextVolumeW(find: Handle, name: *mut u16, len: u32) -> Bool;
    fn FindVolumeClose(find: Handle) -> Bool;
    fn GetVolumeInformationW(
        root: *const u16,
        volume_name: *mut u16,
        volume_name_len: u32,
        serial: *mut u32,
        max_component: *mut u32,
        flags: *mut u32,
        fs_name: *mut u16,
        fs_name_len: u32,
    ) -> Bool;
    fn GetVolumePathNamesForVolumeNameW(volume: *const u16, names: *mut u16, len: u32, returned: *mut u32) -> Bool;
    fn GetDiskFreeSpaceExW(dir: *const u16, avail: *mut u64, total: *mut u64, free: *mut u64) -> Bool;
    fn GetSystemWindowsDirectoryW(buf: *mut u16, size: u32) -> u32;
    fn SetThreadErrorMode(new_mode: u32, old_mode: *mut u32) -> Bool;
    pub(crate) fn ReadFile(file: Handle, buf: *mut u8, len: u32, read: *mut u32, overlapped: *mut c_void) -> Bool;
    pub(crate) fn WriteFile(file: Handle, buf: *const u8, len: u32, written: *mut u32, overlapped: *mut c_void)
        -> Bool;
    pub(crate) fn SetFilePointerEx(file: Handle, distance: i64, new_pos: *mut i64, method: u32) -> Bool;
    pub(crate) fn FlushFileBuffers(file: Handle) -> Bool;
}

/// Owned Win32 handle.
pub(crate) struct OwnedHandle(pub(crate) Handle);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle was returned by CreateFileW and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}

/// Suppresses "There is no disk in the drive" popups for empty card readers
/// while enumerating, and restores the previous mode afterwards.
pub(crate) struct ErrorModeGuard(u32);

impl ErrorModeGuard {
    pub(crate) fn new() -> Self {
        let mut old = 0;
        // SAFETY: plain Win32 call with a valid out pointer.
        unsafe { SetThreadErrorMode(SEM_FAILCRITICALERRORS, &mut old) };
        Self(old)
    }
}

impl Drop for ErrorModeGuard {
    fn drop(&mut self) {
        // SAFETY: restores the mode captured in `new`.
        unsafe { SetThreadErrorMode(self.0, std::ptr::null_mut()) };
    }
}

pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Open a device for IOCTLs only (access mask 0 – no admin rights required).
pub(crate) fn open_device(path: &str) -> std::io::Result<OwnedHandle> {
    let w = wide(path);
    // SAFETY: `w` is NUL-terminated and outlives the call.
    let h = unsafe {
        CreateFileW(w.as_ptr(), 0, FILE_SHARE_READ_WRITE, std::ptr::null_mut(), OPEN_EXISTING, 0, std::ptr::null_mut())
    };
    if h == INVALID_HANDLE_VALUE {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(OwnedHandle(h))
    }
}

/// Run an IOCTL and return the output bytes, growing the buffer as needed.
pub(crate) fn ioctl(dev: &OwnedHandle, code: u32, input: &[u8], initial: usize) -> std::io::Result<Vec<u8>> {
    ioctl_raw(dev.0, code, input, initial)
}

/// Like [`ioctl`] for any handle (e.g. one opened with write access).
pub(crate) fn ioctl_raw(dev: Handle, code: u32, input: &[u8], initial: usize) -> std::io::Result<Vec<u8>> {
    let mut size = initial.max(8);
    loop {
        // u64 backing storage keeps the buffer 8-byte aligned for the kernel.
        let mut buf = vec![0u64; size.div_ceil(8)];
        let mut returned = 0u32;
        // SAFETY: buffers are valid for the given sizes during the call.
        let ok = unsafe {
            DeviceIoControl(
                dev,
                code,
                if input.is_empty() { std::ptr::null() } else { input.as_ptr().cast() },
                input.len() as u32,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok != 0 {
            // SAFETY: reinterpreting initialized u64s as bytes.
            let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len() * 8) };
            return Ok(bytes[..returned as usize].to_vec());
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(ERROR_INSUFFICIENT_BUFFER) | Some(ERROR_MORE_DATA) if size < 1 << 20 => size *= 2,
            _ => return Err(err),
        }
    }
}

pub(crate) fn u32_at(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap())).unwrap_or(0)
}

pub(crate) fn u64_at(b: &[u8], o: usize) -> u64 {
    b.get(o..o + 8).map(|s| u64::from_le_bytes(s.try_into().unwrap())).unwrap_or(0)
}

pub(crate) fn guid_at(b: &[u8], o: usize) -> [u8; 16] {
    b[o..o + 16].try_into().unwrap()
}

// --- DRIVE_LAYOUT_INFORMATION_EX / PARTITION_INFORMATION_EX offsets (x64) ---
pub(crate) const LAYOUT_STYLE: usize = 0;
pub(crate) const LAYOUT_COUNT: usize = 4;
pub(crate) const LAYOUT_MBR_SIGNATURE: usize = 8;
pub(crate) const LAYOUT_GPT_DISK_ID: usize = 8;
const LAYOUT_GPT_USABLE_OFFSET: usize = 24;
const LAYOUT_GPT_USABLE_LENGTH: usize = 32;
pub(crate) const LAYOUT_ENTRIES: usize = 48;
pub(crate) const PART_SIZE: usize = 144;
pub(crate) const PART_START: usize = 8;
pub(crate) const PART_LENGTH: usize = 16;
pub(crate) const PART_NUMBER: usize = 24;
pub(crate) const PART_MBR_TYPE: usize = 32;
const PART_MBR_BOOT: usize = 33;
pub(crate) const PART_GPT_TYPE: usize = 32;
pub(crate) const PART_GPT_ID: usize = 48;
const PART_GPT_ATTRIBUTES: usize = 64;
const PART_GPT_NAME: usize = 72;
const PART_GPT_NAME_LEN: usize = 72;

pub(crate) const STYLE_MBR: u32 = 0;
pub(crate) const STYLE_GPT: u32 = 1;

/// Decode `DRIVE_LAYOUT_INFORMATION_EX`. Returns style, disk id, partitions
/// and the usable byte range (GPT) if known.
pub(crate) fn decode_layout(b: &[u8], disk_size: u64) -> (PartitionStyle, Option<String>, Vec<Partition>, (u64, u64)) {
    let style = u32_at(b, LAYOUT_STYLE);
    let count = u32_at(b, LAYOUT_COUNT) as usize;
    let mut partitions = Vec::new();

    for i in 0..count {
        let o = LAYOUT_ENTRIES + i * PART_SIZE;
        let Some(e) = b.get(o..o + PART_SIZE) else { break };
        let start = u64_at(e, PART_START);
        let length = u64_at(e, PART_LENGTH);
        let number = u32_at(e, PART_NUMBER);

        match style {
            STYLE_GPT => {
                let type_guid = guid_at(e, PART_GPT_TYPE);
                if type_guid == [0; 16] || length == 0 {
                    continue;
                }
                let name_units: Vec<u16> = e[PART_GPT_NAME..PART_GPT_NAME + PART_GPT_NAME_LEN]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                let name = from_wide(&name_units);
                let type_id = guid_to_string(&type_guid);
                let (type_name, role) = gpt_type_info(&type_id);
                partitions.push(Partition {
                    number,
                    start_bytes: start,
                    size_bytes: length,
                    type_id,
                    type_name,
                    role,
                    name: (!name.is_empty()).then_some(name),
                    unique_id: Some(guid_to_string(&guid_at(e, PART_GPT_ID))),
                    gpt_attributes: Some(u64_at(e, PART_GPT_ATTRIBUTES)),
                    ..Default::default()
                });
            }
            STYLE_MBR => {
                let ptype = e[PART_MBR_TYPE];
                if ptype == 0 || length == 0 {
                    continue;
                }
                // Windows reports MBR layouts in groups of four: index 0..3 is
                // the MBR itself, every following group is one EBR.
                let in_ebr = i >= 4;
                if in_ebr && is_mbr_extended(ptype) {
                    continue; // EBR link entry, not a real partition
                }
                let (type_name, role) = mbr_type_info(ptype);
                partitions.push(Partition {
                    number,
                    start_bytes: start,
                    size_bytes: length,
                    type_id: format!("0x{ptype:02X}"),
                    type_name,
                    role,
                    active: e[PART_MBR_BOOT] != 0,
                    logical: in_ebr,
                    ..Default::default()
                });
            }
            _ => {}
        }
    }

    match style {
        STYLE_GPT => {
            let usable_start = u64_at(b, LAYOUT_GPT_USABLE_OFFSET);
            let usable_end = usable_start + u64_at(b, LAYOUT_GPT_USABLE_LENGTH);
            let id = guid_to_string(&guid_at(b, LAYOUT_GPT_DISK_ID));
            (PartitionStyle::Gpt, Some(id), partitions, (usable_start, usable_end))
        }
        // A never-initialized disk can be reported as MBR with signature 0 and
        // no partitions; Windows itself always writes a signature on init.
        STYLE_MBR if u32_at(b, LAYOUT_MBR_SIGNATURE) == 0 && partitions.is_empty() => {
            (PartitionStyle::Raw, None, partitions, (0, disk_size))
        }
        STYLE_MBR => {
            let sig = format!("0x{:08X}", u32_at(b, LAYOUT_MBR_SIGNATURE));
            // First usable byte is after the MBR sector; 1 MiB alignment is
            // applied by compute_unallocated anyway.
            (PartitionStyle::Mbr, Some(sig), partitions, (512, disk_size))
        }
        _ => (PartitionStyle::Raw, None, partitions, (0, disk_size)),
    }
}

fn bus_type_name(t: u32) -> &'static str {
    match t {
        1 => "SCSI",
        2 => "ATAPI",
        3 => "ATA",
        4 => "IEEE 1394",
        6 => "Fibre Channel",
        7 => "USB",
        8 => "RAID",
        9 => "iSCSI",
        10 => "SAS",
        11 => "SATA",
        12 => "SD",
        13 => "MMC",
        14 => "Virtual",
        15 => "File Backed Virtual",
        16 => "Storage Spaces",
        17 => "NVMe",
        18 => "SCM",
        19 => "UFS",
        _ => "Unknown",
    }
}

/// Model name, bus type and removable flag from `STORAGE_DEVICE_DESCRIPTOR`.
fn query_device(dev: &OwnedHandle) -> (Option<String>, Option<String>, bool) {
    // STORAGE_PROPERTY_QUERY { PropertyId = StorageDeviceProperty (0), QueryType = PropertyStandardQuery (0) }
    let query = [0u8; 12];
    let Ok(d) = ioctl(dev, IOCTL_STORAGE_QUERY_PROPERTY, &query, 1024) else {
        return (None, None, false);
    };
    let removable = d.get(10).copied().unwrap_or(0) != 0;
    let read_str = |offset_pos: usize| -> Option<String> {
        let off = u32_at(&d, offset_pos) as usize;
        if off == 0 || off >= d.len() {
            return None;
        }
        let end = d[off..].iter().position(|&c| c == 0).map(|p| off + p).unwrap_or(d.len());
        let s = String::from_utf8_lossy(&d[off..end]).trim().to_string();
        (!s.is_empty()).then_some(s)
    };
    let model = match (read_str(12), read_str(16)) {
        (Some(v), Some(p)) if !p.starts_with(&v) => Some(format!("{v} {p}")),
        (_, Some(p)) => Some(p),
        (Some(v), None) => Some(v),
        (None, None) => None,
    };
    (model, Some(bus_type_name(u32_at(&d, 28)).to_string()), removable)
}

/// Mounted volume info, keyed by (disk number, partition number).
pub(crate) struct VolumeInfo {
    /// `\\?\Volume{GUID}\`
    pub(crate) path: String,
    pub(crate) disk: u32,
    pub(crate) partition: u32,
    pub(crate) filesystem: Option<String>,
    pub(crate) label: Option<String>,
    pub(crate) mount_points: Vec<String>,
    pub(crate) free_bytes: Option<u64>,
}

pub(crate) fn enumerate_volumes() -> Vec<VolumeInfo> {
    let mut out = Vec::new();
    let mut name = [0u16; 512];
    // SAFETY: buffer valid for its length.
    let find = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
    if find == INVALID_HANDLE_VALUE {
        return out;
    }
    loop {
        let vol = from_wide(&name); // "\\?\Volume{GUID}\"
        if let Some(info) = volume_info(&vol) {
            out.push(info);
        }
        // SAFETY: `find` is a valid search handle.
        if unsafe { FindNextVolumeW(find, name.as_mut_ptr(), name.len() as u32) } == 0 {
            break;
        }
    }
    // SAFETY: closes the search handle opened above.
    unsafe { FindVolumeClose(find) };
    out
}

fn volume_info(vol: &str) -> Option<VolumeInfo> {
    let device = open_device(vol.trim_end_matches('\\')).ok()?;
    // Volumes spanning several disks (dynamic disks, Storage Spaces) fail here – skipped for now.
    let num = ioctl(&device, IOCTL_STORAGE_GET_DEVICE_NUMBER, &[], 12).ok()?;
    if u32_at(&num, 0) != FILE_DEVICE_DISK {
        return None;
    }
    let root = wide(vol);

    let mut label = [0u16; 261];
    let mut fs_name = [0u16; 261];
    // SAFETY: all buffers are valid for their lengths; null out pointers are allowed.
    let has_fs = unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    } != 0;

    let mut paths = vec![0u16; 1024];
    let mut returned = 0u32;
    // SAFETY: buffer valid for its length.
    let mut mount_points = Vec::new();
    if unsafe { GetVolumePathNamesForVolumeNameW(root.as_ptr(), paths.as_mut_ptr(), paths.len() as u32, &mut returned) }
        != 0
    {
        mount_points = paths[..returned as usize]
            .split(|&c| c == 0)
            .filter(|s| !s.is_empty())
            .map(String::from_utf16_lossy)
            .collect();
    }

    let mut free = 0u64;
    // SAFETY: valid out pointer, null for unused values.
    let free_bytes = (has_fs
        && unsafe { GetDiskFreeSpaceExW(root.as_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), &mut free) } != 0)
        .then_some(free);

    let label = from_wide(&label);
    Some(VolumeInfo {
        path: vol.to_string(),
        disk: u32_at(&num, 4),
        partition: u32_at(&num, 8),
        filesystem: has_fs.then(|| normalize_windows_fs_name(&from_wide(&fs_name))),
        label: (!label.is_empty()).then_some(label),
        mount_points,
        free_bytes,
    })
}

/// Volume GUID paths (`\\?\Volume{…}\`) of all volumes.
pub fn volume_paths() -> Vec<String> {
    enumerate_volumes().into_iter().map(|v| v.path).collect()
}

/// Volume GUID path of a partition, if Windows has a volume for it.
pub fn volume_path_of(disk: u32, partition: u32) -> Option<String> {
    enumerate_volumes().into_iter().find(|v| v.disk == disk && v.partition == partition).map(|v| v.path)
}

pub(crate) fn system_root() -> Option<String> {
    let mut buf = [0u16; 261];
    // SAFETY: buffer valid for its length.
    let n = unsafe { GetSystemWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n > buf.len() {
        return None;
    }
    // "C:\Windows" -> "C:\"
    let dir = String::from_utf16_lossy(&buf[..n]);
    dir.get(..3).map(|s| s.to_ascii_uppercase())
}

/// Probe the boot sector of partitions without a mounted volume (EFI,
/// recovery, foreign partitions). Needs admin rights; skipped otherwise.
fn probe_unmounted(path: &str, sector_size: u32, partitions: &mut [Partition]) {
    let needs_probe = |p: &Partition| {
        p.filesystem.is_none()
            && !matches!(p.role, PartitionRole::Extended | PartitionRole::MicrosoftReserved | PartitionRole::Protective)
    };
    if !partitions.iter().any(needs_probe) {
        return;
    }
    let Ok(mut file) = std::fs::File::open(path) else { return };
    let mut sector = vec![0u8; sector_size.max(512) as usize];
    for p in partitions.iter_mut().filter(|p| needs_probe(p)) {
        if file.seek(SeekFrom::Start(p.start_bytes)).is_err() || file.read_exact(&mut sector).is_err() {
            continue;
        }
        if let Some(found) = probe(&sector) {
            p.filesystem = Some(found.filesystem.to_string());
            if p.label.is_none() {
                p.label = found.label;
            }
        }
    }
}

fn read_physical_drive(number: u32, volumes: &[VolumeInfo], system_root: Option<&str>) -> Option<Disk> {
    let path = format!(r"\\.\PhysicalDrive{number}");
    let dev = open_device(&path).ok()?;

    let geo = ioctl(&dev, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], 256).ok()?;
    // DISK_GEOMETRY_EX: DISK_GEOMETRY (24 bytes, BytesPerSector at 20), DiskSize at 24.
    let sector_size = u32_at(&geo, 20).max(512);
    let size_bytes = u64_at(&geo, 24);

    let (model, bus_type, removable) = query_device(&dev);

    let (style, disk_id, mut partitions, (usable_start, usable_end)) =
        match ioctl(&dev, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, &[], LAYOUT_ENTRIES + 16 * PART_SIZE) {
            Ok(layout) => decode_layout(&layout, size_bytes),
            // No media in a card reader etc.
            Err(_) => (PartitionStyle::Raw, None, Vec::new(), (0, size_bytes)),
        };

    for p in partitions.iter_mut() {
        if let Some(v) = volumes.iter().find(|v| v.disk == number && v.partition == p.number && p.number != 0) {
            p.filesystem = v.filesystem.clone();
            p.label = v.label.clone();
            p.mount_points = v.mount_points.clone();
            p.free_bytes = v.free_bytes;
            p.is_system = system_root.is_some_and(|root| v.mount_points.iter().any(|m| m.eq_ignore_ascii_case(root)));
        }
    }
    drop(dev);
    probe_unmounted(&path, sector_size, &mut partitions);

    let mut unallocated = compute_unallocated(&partitions, usable_start, usable_end);
    if let Some(ext) = partitions.iter().find(|p| p.role == PartitionRole::Extended && !p.logical) {
        let region = Region { start_bytes: ext.start_bytes, size_bytes: ext.size_bytes, logical: false };
        unallocated.extend(compute_logical_unallocated(&partitions, &region));
        unallocated.sort_by_key(|r| r.start_bytes);
    }

    Some(Disk {
        number: Some(number),
        is_system_disk: partitions.iter().any(|p| p.is_system),
        path,
        model,
        bus_type,
        removable,
        size_bytes,
        sector_size,
        style,
        disk_id,
        partitions,
        unallocated,
    })
}

pub fn enumerate_disks() -> Result<Vec<Disk>, String> {
    let _quiet = ErrorModeGuard::new();
    let volumes = enumerate_volumes();
    let root = system_root();
    let disks: Vec<Disk> =
        (0..MAX_PHYSICAL_DRIVES).filter_map(|n| read_physical_drive(n, &volumes, root.as_deref())).collect();
    if disks.is_empty() {
        return Err("no disks found – is the process allowed to open \\\\.\\PhysicalDriveN?".into());
    }
    Ok(disks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{guid_from_str, GPT_BASIC_DATA, GPT_EFI_SYSTEM};

    /// Builds a DRIVE_LAYOUT_INFORMATION_EX buffer like the kernel returns it.
    fn gpt_layout(parts: &[(&str, u64, u64, u32, &str)]) -> Vec<u8> {
        let mut b = vec![0u8; LAYOUT_ENTRIES + parts.len() * PART_SIZE];
        b[LAYOUT_STYLE..4].copy_from_slice(&STYLE_GPT.to_le_bytes());
        b[LAYOUT_COUNT..8].copy_from_slice(&(parts.len() as u32).to_le_bytes());
        b[LAYOUT_GPT_DISK_ID..24].copy_from_slice(&guid_from_str("11111111-2222-3333-4444-555555555555").unwrap());
        b[LAYOUT_GPT_USABLE_OFFSET..32].copy_from_slice(&17408u64.to_le_bytes());
        b[LAYOUT_GPT_USABLE_LENGTH..40].copy_from_slice(&(100u64 << 20).to_le_bytes());
        for (i, (ty, start, len, num, name)) in parts.iter().enumerate() {
            let o = LAYOUT_ENTRIES + i * PART_SIZE;
            b[o..o + 4].copy_from_slice(&STYLE_GPT.to_le_bytes());
            b[o + PART_START..o + PART_START + 8].copy_from_slice(&start.to_le_bytes());
            b[o + PART_LENGTH..o + PART_LENGTH + 8].copy_from_slice(&len.to_le_bytes());
            b[o + PART_NUMBER..o + PART_NUMBER + 4].copy_from_slice(&num.to_le_bytes());
            b[o + PART_GPT_TYPE..o + PART_GPT_TYPE + 16].copy_from_slice(&guid_from_str(ty).unwrap());
            for (j, u) in name.encode_utf16().enumerate() {
                let p = o + PART_GPT_NAME + j * 2;
                b[p..p + 2].copy_from_slice(&u.to_le_bytes());
            }
        }
        b
    }

    #[test]
    fn empty_mbr_without_signature_is_raw() {
        let mut b = vec![0u8; LAYOUT_ENTRIES + 4 * PART_SIZE];
        b[LAYOUT_COUNT..8].copy_from_slice(&4u32.to_le_bytes());
        let (style, id, parts, _) = decode_layout(&b, 1 << 30);
        assert_eq!(style, PartitionStyle::Raw);
        assert!(id.is_none() && parts.is_empty());
    }

    #[test]
    fn struct_offsets_match_windows_sdk() {
        // sizeof(PARTITION_INFORMATION_EX) == 144, offsetof(DRIVE_LAYOUT_INFORMATION_EX, PartitionEntry) == 48
        assert_eq!(PART_SIZE, 144);
        assert_eq!(LAYOUT_ENTRIES, 48);
        assert_eq!(PART_GPT_NAME + PART_GPT_NAME_LEN, PART_SIZE);
    }

    #[test]
    fn decodes_gpt_layout() {
        let mib = 1u64 << 20;
        let b = gpt_layout(&[(GPT_EFI_SYSTEM, mib, 100 * mib, 1, "EFI"), (GPT_BASIC_DATA, 101 * mib, 0, 2, "")]);
        let (style, id, parts, (start, end)) = decode_layout(&b, 0);
        assert_eq!(style, PartitionStyle::Gpt);
        assert_eq!(id.as_deref(), Some("11111111-2222-3333-4444-555555555555"));
        assert_eq!(parts.len(), 1, "zero-length entries are skipped");
        assert_eq!(parts[0].role, PartitionRole::EfiSystem);
        assert_eq!(parts[0].name.as_deref(), Some("EFI"));
        assert_eq!((start, end), (17408, 17408 + 100 * mib));
    }
}
