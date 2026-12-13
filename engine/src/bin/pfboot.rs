//! pfboot – Partferry boot environment (experimental).
//!
//! Runs inside a copy of the local WinRE (started once from a RAM disk via
//! `bcdedit /bootsequence`), where the Windows partition is not in use and can
//! be moved with the regular, crash-safe mover. While a move is in flight
//! pfboot makes itself the BCD default, so an interrupted move is resumed on
//! the next start; afterwards Windows is the default again and Partferry's
//! BCD entries are removed.
//!
//!   pfboot.exe                       production: find plan, run, fix BCD, reboot
//!   pfboot.exe --test <plan.json> --journal <path>
//!                                    CI/test: run a plan without BCD changes or reboot

#[cfg(not(any(windows, pf_check)))]
fn main() {
    eprintln!("pfboot runs only on Windows (WinPE/WinRE).");
    std::process::exit(2);
}

#[cfg(any(windows, pf_check))]
fn main() {
    std::process::exit(boot::run());
}

#[cfg(any(windows, pf_check))]
mod boot {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::Duration;

    use partferry_engine::bootplan::*;
    use partferry_engine::mover::Journal;
    use partferry_engine::plan::Operation;
    use partferry_engine::{Disk, PartitionRole};

    use std::io::Write;
    use std::sync::Mutex;

    /// Everything printed is also kept for `pfboot.log` next to the plan, so a
    /// failed run can be diagnosed from Windows afterwards.
    static LOG: Mutex<(Vec<String>, Option<PathBuf>)> = Mutex::new((Vec::new(), None));

    macro_rules! say {
        () => { say!("") };
        ($($arg:tt)*) => {{
            let line = format!($($arg)*);
            std::println!("{line}");
            log_line(line);
        }};
    }

    fn log_line(line: String) {
        let Ok(mut log) = LOG.lock() else { return };
        log.0.push(line.clone());
        if let Some(path) = log.1.clone() {
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{line}");
            }
        }
    }

    /// Start writing the log file (including everything printed so far).
    fn log_to(dir: &Path) {
        let Ok(mut log) = LOG.lock() else { return };
        let path = dir.join("pfboot.log");
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            for line in &log.0 {
                let _ = writeln!(f, "{line}");
            }
            log.1 = Some(path);
        }
    }

    struct Context {
        plan: BootPlan,
        plan_path: PathBuf,
        journal: PathBuf,
        test_mode: bool,
    }

    fn banner() {
        say!("==============================================================");
        say!(" Partferry Boot-Modus (experimentell) {}", partferry_engine::VERSION);
        say!(" Bitte den Rechner NICHT ausschalten, bis Windows neu startet.");
        say!("==============================================================");
        say!();
    }

    pub fn run() -> i32 {
        std::panic::set_hook(Box::new(|info| {
            say!("INTERNER FEHLER: {info}");
            std::thread::sleep(Duration::from_secs(60));
        }));
        banner();
        let args: Vec<String> = std::env::args().collect();
        let ctx = match context(&args) {
            Ok(c) => c,
            Err(e) => {
                // No plan found: nothing was changed, just go back to Windows.
                say!("Kein Boot-Plan gefunden: {e}");
                say!("Gefundene Volumes:");
                for v in partferry_engine::windows::volume_paths() {
                    say!("  {v}");
                }
                say!("Es wurde nichts verändert. Windows startet gleich wieder normal.");
                restore_bcd(None);
                reboot(false, 60);
                return 1;
            }
        };

        if let Some(dir) = ctx.plan_path.parent() {
            log_to(dir);
        }
        say!("Boot-Plan: {}", ctx.plan_path.display());
        say!("Journal: {}", ctx.journal.display());
        let mut result = BootResult { remaining: ctx.plan.remaining.clone(), ..Default::default() };
        let outcome = execute(&ctx, &mut result);
        let journal_left = Journal::load(&ctx.journal).ok().flatten().is_some();
        match &outcome {
            Ok(()) => {
                result.ok = true;
                say!("\nAlle Schritte erfolgreich.");
            }
            Err(e) => {
                result.error = Some(e.clone());
                say!("\nFEHLER: {e}");
            }
        }
        write_result(&ctx, &result);

        if outcome.is_ok() || !journal_left {
            // Done, or failed before anything was changed: back to Windows.
            if !ctx.test_mode {
                restore_bcd(Some(&ctx.plan));
                let _ = std::fs::remove_file(&ctx.plan_path);
            }
        } else {
            // A move is half done: Windows cannot start from a hidden partition.
            // Keep booting into pfboot so the move is resumed.
            say!("Die Verschiebung ist unterbrochen und wird beim nächsten Start fortgesetzt.");
        }
        reboot(ctx.test_mode, if outcome.is_ok() { 10 } else { 60 });
        i32::from(outcome.is_err())
    }

    fn context(args: &[String]) -> Result<Context, String> {
        if let Some(i) = args.iter().position(|a| a == "--test") {
            let plan_path = PathBuf::from(args.get(i + 1).ok_or("--test <plan.json> fehlt")?);
            let journal = args
                .iter()
                .position(|a| a == "--journal")
                .and_then(|j| args.get(j + 1))
                .map(PathBuf::from)
                .ok_or("--journal <path> fehlt")?;
            return Ok(Context { plan: read_plan(&plan_path)?, plan_path, journal, test_mode: true });
        }

        let volumes = partferry_engine::windows::volume_paths();
        let plan_path = volumes
            .iter()
            .map(|v| Path::new(v).join(BOOT_DIR).join(PLAN_FILE))
            .find(|p| p.exists())
            .ok_or("plan.json auf keinem Volume gefunden")?;
        let plan = read_plan(&plan_path)?;
        let journal = esp_journal_path(&plan)?;
        Ok(Context { plan, plan_path, journal, test_mode: false })
    }

    /// Progress bar on one console line (redrawn with `\r`, at most every 300 ms).
    struct ProgressBar {
        start: std::time::Instant,
        last: Option<std::time::Instant>,
        line: String,
        resumed_from: Option<u64>,
    }

    impl ProgressBar {
        fn new() -> Self {
            Self { start: std::time::Instant::now(), last: None, line: String::new(), resumed_from: None }
        }

        fn update(&mut self, done: u64, total: u64) {
            // Speed and remaining time refer to what this run copied (a resumed move starts later).
            let now = std::time::Instant::now();
            if self.resumed_from.is_none() {
                self.start = now; // measure from the first copied chunk, not from locking etc.
            }
            let base = *self.resumed_from.get_or_insert(done);
            if done < total && self.last.is_some_and(|l| now.duration_since(l).as_millis() < 300) {
                return;
            }
            self.last = Some(now);
            let elapsed = now.duration_since(self.start).as_secs_f64();
            let shown = partferry_engine::mover::progress_line(done, total, done - base, elapsed);
            // Pad so a shorter line fully overwrites the previous one.
            print!("\r  {shown:<w$}", w = self.line.len());
            let _ = std::io::stdout().flush();
            self.line = shown;
        }

        fn finish(&mut self) {
            if !self.line.is_empty() {
                println!();
                log_line(format!("  {}", self.line));
            }
        }
    }

    fn read_plan(path: &Path) -> Result<BootPlan, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let plan: BootPlan = serde_json::from_str(&text).map_err(|e| format!("Boot-Plan ungültig: {e}"))?;
        if plan.version != BootPlan::VERSION {
            return Err(format!("Boot-Plan-Version {} wird nicht unterstützt", plan.version));
        }
        Ok(plan)
    }

    /// The journal goes to the EFI system partition of the disk being changed.
    fn esp_journal_path(plan: &BootPlan) -> Result<PathBuf, String> {
        let disk_id = plan.disks.first().map(|d| d.disk_id.clone()).ok_or("Boot-Plan ohne Datenträger")?;
        let disks = partferry_engine::enumerate_disks()?;
        let disk = disks
            .iter()
            .find(|d| d.disk_id.as_deref() == Some(disk_id.as_str()))
            .ok_or("Datenträger nicht gefunden")?;
        let esp = disk
            .partitions
            .iter()
            .find(|p| p.role == PartitionRole::EfiSystem)
            .ok_or("Keine EFI-Systempartition gefunden")?;
        let number = disk.number.ok_or("Datenträgernummer fehlt")?;
        let volume =
            partferry_engine::windows::volume_path_of(number, esp.number).ok_or("EFI-Volume nicht gefunden")?;
        Ok(Path::new(&volume).join(ESP_JOURNAL))
    }

    /// Current disk number for a plan disk (numbers can differ in WinPE).
    fn current_disk(disks: &[Disk], plan: &BootPlan, plan_number: u32) -> Result<u32, String> {
        let id = plan.disk_id(plan_number).ok_or("Datenträger-ID fehlt im Plan")?;
        disks
            .iter()
            .find(|d| d.disk_id.as_deref() == Some(id))
            .and_then(|d| d.number)
            .ok_or_else(|| format!("Datenträger {id} nicht gefunden"))
    }

    fn execute(ctx: &Context, result: &mut BootResult) -> Result<(), String> {
        let journal = ctx.journal.to_string_lossy().to_string();

        if Journal::load(&ctx.journal).map_err(|e| e.to_string())?.is_some() {
            say!("Unterbrochene Verschiebung gefunden, wird fortgesetzt …");
            let mut bar = ProgressBar::new();
            let outcome = partferry_engine::windows_move::resume_with_progress(&journal, &mut |d, t| bar.update(d, t))?;
            bar.finish();
            let msg = outcome.map(|o| o.notes.join("; ")).unwrap_or_default();
            result.steps.push(BootStepResult {
                description: "Unterbrochene Verschiebung fortsetzen".into(),
                ok: true,
                message: msg,
            });
        }

        for op in &ctx.plan.operations {
            let Operation::Move { disk, start_bytes, new_start_bytes } = op else {
                return Err("Im Boot-Modus wird nur „Verschieben“ unterstützt".into());
            };
            let disks = partferry_engine::enumerate_disks()?;
            let number = current_disk(&disks, &ctx.plan, *disk)?;
            let current = disks.iter().find(|d| d.number == Some(number)).unwrap();
            let description =
                format!("Partition bei {} MB nach {} MB verschieben", start_bytes >> 20, new_start_bytes >> 20);
            say!("{description} …");

            let at_old = current.partitions.iter().any(|p| p.start_bytes == *start_bytes);
            let at_new = current.partitions.iter().any(|p| p.start_bytes == *new_start_bytes);
            if !at_old && at_new {
                result.steps.push(BootStepResult { description, ok: true, message: "bereits erledigt".into() });
                continue;
            }
            // While a move is in flight Windows cannot start (its partition is
            // hidden), so pfboot stays the default until the move is finished.
            if !ctx.test_mode {
                bcdedit(&["/default", &ctx.plan.boot_entry]);
            }
            let req = serde_json::from_value(serde_json::json!({
                "disk": number, "startBytes": start_bytes, "newStartBytes": new_start_bytes,
                "journalPath": journal, "reenableWinre": false
            }))
            .map_err(|e| e.to_string())?;
            let mut bar = ProgressBar::new();
            let moved = partferry_engine::windows_move::move_partition_with_progress(req, &mut |d, t| bar.update(d, t));
            bar.finish();
            match moved {
                Ok(o) => {
                    say!("  fertig: {}", o.notes.join("; "));
                    result.steps.push(BootStepResult { description, ok: true, message: o.notes.join("; ") });
                }
                Err(e) => {
                    result.steps.push(BootStepResult { description, ok: false, message: e.clone() });
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Write the result next to the plan (the Windows volume is found again,
    /// because the move may have changed nothing about its path but Windows
    /// re-reads the volume list).
    fn write_result(ctx: &Context, result: &BootResult) {
        let target = if ctx.test_mode {
            ctx.plan_path.with_file_name(RESULT_FILE)
        } else {
            partferry_engine::windows::volume_paths()
                .iter()
                .map(|v| Path::new(v).join(BOOT_DIR))
                .find(|p| p.exists())
                .unwrap_or_else(|| ctx.plan_path.parent().unwrap().to_path_buf())
                .join(RESULT_FILE)
        };
        match std::fs::write(&target, serde_json::to_string_pretty(result).unwrap()) {
            Ok(()) => say!("Ergebnis gespeichert: {}", target.display()),
            Err(e) => say!("Ergebnis konnte nicht gespeichert werden ({e})"),
        }
    }

    fn bcdedit(args: &[&str]) {
        match Command::new("bcdedit").args(args).output() {
            Ok(o) if o.status.success() => {}
            Ok(o) => say!("bcdedit {}: {}", args.join(" "), String::from_utf8_lossy(&o.stdout).trim()),
            Err(e) => say!("bcdedit nicht ausführbar: {e}"),
        }
    }

    /// Make Windows the default again and remove Partferry's BCD entries.
    fn restore_bcd(plan: Option<&BootPlan>) {
        let Some(plan) = plan else { return };
        bcdedit(&["/default", &plan.windows_loader]);
        bcdedit(&["/delete", &plan.boot_entry]);
        bcdedit(&["/delete", &plan.ramdisk_options]);
    }

    fn reboot(test_mode: bool, seconds: u64) {
        if test_mode {
            return;
        }
        say!("Neustart in {seconds} Sekunden …");
        std::thread::sleep(Duration::from_secs(seconds));
        let _ = Command::new("wpeutil").arg("reboot").status();
    }
}
