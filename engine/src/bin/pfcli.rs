//! Small command line front end for the engine, handy for debugging and CI.
//!
//!   pfcli list               – all disks of this system (Windows)
//!   pfcli inspect <image>    – partition layout of a raw disk image
//!   pfcli plan <ops.json>    – validate an operation list (JSON array)
//!                              against this system's disks, print the plan
//!   add `--json` for machine readable output

use partferry_engine::{Disk, PartitionStyle};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let json = args.iter().any(|a| a == "--json");
    let pos: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();

    if pos.first().map(|s| s.as_str()) == Some("plan") {
        let Some(file) = pos.get(1) else {
            eprintln!("usage: pfcli plan <ops.json>");
            std::process::exit(2);
        };
        std::process::exit(run_plan(file));
    }

    let result = match pos.first().map(|s| s.as_str()) {
        Some("list") => partferry_engine::enumerate_disks(),
        Some("inspect") => match pos.get(1) {
            Some(p) => partferry_engine::inspect_image(std::path::Path::new(p)).map(|d| vec![d]),
            None => Err("usage: pfcli inspect <image>".into()),
        },
        _ => {
            eprintln!(
                "Partferry engine {}\nusage: pfcli list [--json] | pfcli inspect <image> [--json] | pfcli plan <ops.json>",
                partferry_engine::VERSION
            );
            std::process::exit(2);
        }
    };

    match result {
        Ok(disks) if json => println!("{}", serde_json::to_string_pretty(&disks).unwrap()),
        Ok(disks) => disks.iter().for_each(print_disk),
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(1);
        }
    }
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    format!("{v:.1} {}", UNITS[i])
}

fn print_disk(d: &Disk) {
    let style = match d.style {
        PartitionStyle::Gpt => "GPT",
        PartitionStyle::Mbr => "MBR",
        PartitionStyle::Raw => "RAW",
    };
    println!(
        "{}  {}  {}  {} B/Sektor  {}{}",
        d.path,
        d.model.as_deref().unwrap_or("-"),
        human(d.size_bytes),
        d.sector_size,
        style,
        if d.is_system_disk { "  [System]" } else { "" }
    );
    for p in &d.partitions {
        println!(
            "  #{:<3} {:>10} @ {:>10}  {:<20} {:<6} {:<12} {}",
            p.number,
            human(p.size_bytes),
            human(p.start_bytes),
            p.type_name,
            p.filesystem.as_deref().unwrap_or("-"),
            p.label.as_deref().or(p.name.as_deref()).unwrap_or(""),
            p.mount_points.join(" ")
        );
    }
    for r in &d.unallocated {
        println!("  frei {:>10} @ {:>10}", human(r.size_bytes), human(r.start_bytes));
    }
}

fn run_plan(file: &str) -> i32 {
    let ops = match std::fs::read_to_string(file)
        .map_err(|e| e.to_string())
        .and_then(|s| serde_json::from_str::<Vec<partferry_engine::plan::Operation>>(&s).map_err(|e| e.to_string()))
    {
        Ok(ops) => ops,
        Err(e) => {
            eprintln!("error: {file}: {e}");
            return 1;
        }
    };
    let disks = match partferry_engine::enumerate_disks() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let out = partferry_engine::plan::plan(partferry_engine::plan::PlanInput {
        disks,
        operations: ops,
        allow_boot_mode: false,
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap());
    i32::from(out.error.is_some())
}
