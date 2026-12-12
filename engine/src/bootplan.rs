//! Boot mode (experimental): operations that cannot run while Windows is
//! running from the partition – moving the Windows partition itself – are
//! executed by `pfboot.exe` inside a copy of the local WinRE, started once
//! from a RAM disk. The elevated worker prepares everything and writes a
//! [`BootPlan`]; `pfboot` executes it and writes a [`BootResult`].
//!
//! Both files live in `<Windows volume>\ProgramData\Partferry\boot\`.
//! The move journal lives on the EFI system partition, which is never moved.

use serde::{Deserialize, Serialize};

use crate::plan::Operation;

pub const BOOT_DIR: &str = r"ProgramData\Partferry\boot";
pub const PLAN_FILE: &str = "plan.json";
pub const RESULT_FILE: &str = "result.json";
pub const ESP_JOURNAL: &str = r"EFI\Partferry\move-journal.json";

/// Disk numbers may differ between Windows and WinPE, so disks are matched by ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskRef {
    pub number: u32,
    /// GPT disk GUID.
    pub disk_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootPlan {
    pub version: u32,
    /// Operations to run in the boot environment (only `move` for now).
    pub operations: Vec<Operation>,
    pub disks: Vec<DiskRef>,
    /// BCD identifiers to restore / remove afterwards.
    pub windows_loader: String,
    pub boot_entry: String,
    pub ramdisk_options: String,
    /// Online operations queued after the boot steps; shown again after the restart.
    #[serde(default)]
    pub remaining: Vec<Operation>,
}

impl BootPlan {
    pub const VERSION: u32 = 1;

    /// Disk ID for a Windows disk number from the plan.
    pub fn disk_id(&self, number: u32) -> Option<&str> {
        self.disks.iter().find(|d| d.number == number).map(|d| d.disk_id.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootStepResult {
    pub description: String,
    pub ok: bool,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BootResult {
    pub ok: bool,
    pub error: Option<String>,
    pub steps: Vec<BootStepResult>,
    /// Online operations to offer again after the restart.
    #[serde(default)]
    pub remaining: Vec<Operation>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_json_roundtrip() {
        let json = r#"{"version":1,
            "operations":[{"op":"move","disk":0,"startBytes":1171259392,"newStartBytes":122683392}],
            "disks":[{"number":0,"diskId":"11111111-2222-3333-4444-555555555555"}],
            "windowsLoader":"{aaaaaaaa-0000-0000-0000-000000000001}",
            "bootEntry":"{aaaaaaaa-0000-0000-0000-000000000002}",
            "ramdiskOptions":"{aaaaaaaa-0000-0000-0000-000000000003}",
            "remaining":[{"op":"resize","disk":0,"startBytes":122683392,"newSizeBytes":53687091200}]}"#;
        let plan: BootPlan = serde_json::from_str(json).unwrap();
        assert_eq!(plan.disk_id(0), Some("11111111-2222-3333-4444-555555555555"));
        assert_eq!(plan.remaining.len(), 1);
        let back: BootPlan = serde_json::from_str(&serde_json::to_string(&plan).unwrap()).unwrap();
        assert_eq!(back, plan);
    }
}
