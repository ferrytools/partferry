//! C ABI for the .NET UI.
//!
//! Every function returns a heap-allocated, NUL-terminated UTF-8 JSON string
//! that must be released with [`pf_free_string`]. The envelope is always
//! `{"ok":true,"data":...}` or `{"ok":false,"error":"..."}`, so the caller
//! never has to deal with error codes or panics.

use std::ffi::{c_char, CStr, CString};
use std::panic::{catch_unwind, UnwindSafe};

use serde::Serialize;
use serde_json::json;

fn envelope<T: Serialize>(f: impl FnOnce() -> Result<T, String> + UnwindSafe) -> *mut c_char {
    let value = match catch_unwind(f) {
        Ok(Ok(data)) => json!({ "ok": true, "data": data }),
        Ok(Err(e)) => json!({ "ok": false, "error": e }),
        Err(_) => json!({ "ok": false, "error": "internal engine error (panic)" }),
    };
    // serde_json never emits interior NUL bytes (they are escaped as \u0000).
    CString::new(value.to_string()).expect("JSON without NUL").into_raw()
}

/// Engine version, e.g. `{"ok":true,"data":"0.1.0"}`.
#[no_mangle]
pub extern "C" fn pf_version() -> *mut c_char {
    envelope(|| Ok(crate::VERSION))
}

/// All disks of the running system with partitions and volumes.
#[no_mangle]
pub extern "C" fn pf_enumerate_disks() -> *mut c_char {
    envelope(crate::enumerate_disks)
}

/// Partition layout of a raw disk image.
///
/// # Safety
/// `path` must be a valid NUL-terminated UTF-8 string or null.
#[no_mangle]
pub unsafe extern "C" fn pf_inspect_image(path: *const c_char) -> *mut c_char {
    let path = if path.is_null() {
        None
    } else {
        // SAFETY: caller guarantees a valid NUL-terminated string.
        unsafe { CStr::from_ptr(path) }.to_str().ok().map(str::to_owned)
    };
    envelope(move || {
        let path = path.ok_or("path is null or not valid UTF-8")?;
        crate::inspect_image(std::path::Path::new(&path))
    })
}

/// Simulate and validate an operation queue.
/// Input: `{"disks":[...], "operations":[...]}` (disks as returned by
/// `pf_enumerate_disks`). Output: [`crate::plan::PlanOutput`].
///
/// # Safety
/// `input` must be a valid NUL-terminated UTF-8 string or null.
#[no_mangle]
pub unsafe extern "C" fn pf_plan(input: *const c_char) -> *mut c_char {
    let input = if input.is_null() {
        None
    } else {
        // SAFETY: caller guarantees a valid NUL-terminated string.
        unsafe { CStr::from_ptr(input) }.to_str().ok().map(str::to_owned)
    };
    envelope(move || {
        let input = input.ok_or("input is null or not valid UTF-8")?;
        let parsed: crate::plan::PlanInput =
            serde_json::from_str(&input).map_err(|e| format!("invalid plan input: {e}"))?;
        Ok(crate::plan::plan(parsed))
    })
}

fn c_string_arg(p: *const c_char) -> Option<String> {
    if p.is_null() {
        None
    } else {
        // SAFETY: callers guarantee a valid NUL-terminated string.
        unsafe { CStr::from_ptr(p) }.to_str().ok().map(str::to_owned)
    }
}

/// Move a partition (needs administrator rights).
/// Input: `{"disk":2,"startBytes":..,"newStartBytes":..,"journalPath":"..","reenableWinre":false}`.
///
/// # Safety
/// `input` must be a valid NUL-terminated UTF-8 string or null.
#[no_mangle]
pub unsafe extern "C" fn pf_move(input: *const c_char) -> *mut c_char {
    let input = c_string_arg(input);
    envelope(move || {
        let input = input.ok_or("input is null or not valid UTF-8")?;
        #[cfg(windows)]
        {
            let req = serde_json::from_str(&input).map_err(|e| format!("invalid move request: {e}"))?;
            crate::windows_move::move_partition(req)
        }
        #[cfg(not(windows))]
        {
            let _ = input;
            Err::<(), _>("moving partitions is only implemented on Windows".to_string())
        }
    })
}

/// Format a partition as FAT32 with Partferry's own formatter (admin rights).
/// Input: `{"disk":2,"startBytes":..,"label":"DATEN"}`.
///
/// # Safety
/// `input` must be a valid NUL-terminated UTF-8 string or null.
#[no_mangle]
pub unsafe extern "C" fn pf_format_fat32(input: *const c_char) -> *mut c_char {
    let input = c_string_arg(input);
    envelope(move || {
        let input = input.ok_or("input is null or not valid UTF-8")?;
        #[cfg(windows)]
        {
            let req = serde_json::from_str(&input).map_err(|e| format!("invalid format request: {e}"))?;
            crate::windows_ops::format_fat32(req)
        }
        #[cfg(not(windows))]
        {
            let _ = input;
            Err::<(), _>("only implemented on Windows".to_string())
        }
    })
}

/// Copy a partition's content into an existing, equally large or larger partition (admin rights).
/// Input: `{"disk":2,"startBytes":..,"targetDisk":3,"targetStartBytes":..}`.
///
/// # Safety
/// `input` must be a valid NUL-terminated UTF-8 string or null.
#[no_mangle]
pub unsafe extern "C" fn pf_copy(input: *const c_char) -> *mut c_char {
    let input = c_string_arg(input);
    envelope(move || {
        let input = input.ok_or("input is null or not valid UTF-8")?;
        #[cfg(windows)]
        {
            let req = serde_json::from_str(&input).map_err(|e| format!("invalid copy request: {e}"))?;
            crate::windows_ops::copy_partition(req)
        }
        #[cfg(not(windows))]
        {
            let _ = input;
            Err::<(), _>("only implemented on Windows".to_string())
        }
    })
}

/// Continue an interrupted move. `data` is null if there was nothing to resume.
///
/// # Safety
/// `journal_path` must be a valid NUL-terminated UTF-8 string or null.
#[no_mangle]
pub unsafe extern "C" fn pf_resume(journal_path: *const c_char) -> *mut c_char {
    let path = c_string_arg(journal_path);
    envelope(move || {
        let path = path.ok_or("path is null or not valid UTF-8")?;
        #[cfg(windows)]
        {
            crate::windows_move::resume(&path)
        }
        #[cfg(not(windows))]
        {
            let _ = path;
            Err::<(), _>("moving partitions is only implemented on Windows".to_string())
        }
    })
}

/// Read the move journal (no admin rights needed). `data` is null if none exists.
///
/// # Safety
/// `journal_path` must be a valid NUL-terminated UTF-8 string or null.
#[no_mangle]
pub unsafe extern "C" fn pf_journal(journal_path: *const c_char) -> *mut c_char {
    let path = c_string_arg(journal_path);
    envelope(move || {
        let path = path.ok_or("path is null or not valid UTF-8")?;
        crate::mover::Journal::load(std::path::Path::new(&path)).map_err(|e| e.to_string())
    })
}

/// Release a string returned by any `pf_*` function. Null is ignored.
///
/// # Safety
/// `s` must come from this library and must not be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn pf_free_string(s: *mut c_char) {
    if !s.is_null() {
        // SAFETY: the pointer was produced by CString::into_raw in `envelope`.
        drop(unsafe { CString::from_raw(s) });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take(p: *mut c_char) -> serde_json::Value {
        let s = unsafe { CStr::from_ptr(p) }.to_str().unwrap().to_owned();
        unsafe { pf_free_string(p) };
        serde_json::from_str(&s).unwrap()
    }

    #[test]
    fn version_envelope() {
        let v = take(pf_version());
        assert_eq!(v["ok"], true);
        assert_eq!(v["data"], crate::VERSION);
    }

    #[test]
    fn errors_are_reported_not_panicked() {
        let v = take(unsafe { pf_inspect_image(std::ptr::null()) });
        assert_eq!(v["ok"], false);
        let missing = CString::new("/definitely/not/here.img").unwrap();
        let v = take(unsafe { pf_inspect_image(missing.as_ptr()) });
        assert_eq!(v["ok"], false);
    }

    #[test]
    fn inspect_image_roundtrip_uses_camel_case() {
        use crate::table::builder::*;
        use crate::types::GPT_BASIC_DATA;
        let img = gpt_image(
            8 * 1024 * 1024,
            512,
            &[GptPart {
                type_guid: GPT_BASIC_DATA,
                unique_guid: "AAAAAAAA-0000-0000-0000-000000000009",
                first_lba: 2048,
                last_lba: 10239,
                name: "Daten",
            }],
        );
        let path = std::env::temp_dir().join(format!("partferry-ffi-{}.img", std::process::id()));
        std::fs::write(&path, img).unwrap();
        let c = CString::new(path.to_str().unwrap()).unwrap();
        let v = take(unsafe { pf_inspect_image(c.as_ptr()) });
        std::fs::remove_file(&path).ok();
        assert_eq!(v["ok"], true, "{v}");
        assert_eq!(v["data"]["style"], "gpt");
        assert_eq!(v["data"]["partitions"][0]["sizeBytes"], 4 * 1024 * 1024);
        assert_eq!(v["data"]["partitions"][0]["role"], "data");
        assert_eq!(v["data"]["partitions"][0]["name"], "Daten");
    }
}
