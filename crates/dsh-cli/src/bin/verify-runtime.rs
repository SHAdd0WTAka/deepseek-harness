//! `dsh-verify`: builds and tests the Rust harness, probes it in a sanitized
//! environment without Node/Python on PATH, and verifies that no non-Rust
//! source code remains in the repository working tree.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .to_path_buf();
    std::env::set_current_dir(&root).expect("chdir workspace root");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());

    step("cargo build --workspace --locked", || {
        run_status(Command::new(&cargo).args(["build", "--workspace", "--locked"]))
    });
    step("cargo test --workspace --locked", || {
        run_status(Command::new(&cargo).args(["test", "--workspace", "--locked"]))
    });

    let bin = root.join("target/debug/dsh");
    if !bin.is_file() {
        eprintln!("missing {}", bin.display());
        std::process::exit(1);
    }
    let tmp = std::env::temp_dir().join(format!("dsh-verify-{}", std::process::id()));
    let home = tmp.join("home");
    let dsh_home = tmp.join("dsh");
    let work = tmp.join("work");
    let _ = std::fs::create_dir_all(&home);
    let _ = std::fs::create_dir_all(&dsh_home);
    let _ = std::fs::create_dir_all(&work);

    println!("== rust-only runtime probe (PATH without node/python)");
    for args in [
        vec!["--version"],
        vec!["--profile", "headless", "--dump-config"],
        vec!["--profile", "sdk", "--help"],
        vec!["--profile", "acp", "--help"],
    ] {
        let out = Command::new(&bin)
            .args(&args)
            .current_dir(&work)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("DSH_HOME", &dsh_home)
            .output()
            .expect("run dsh");
        if !out.status.success() {
            eprintln!("probe failed for {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            std::process::exit(1);
        }
        if args.len() == 1 && args[0] == "--version" {
            println!("{}", String::from_utf8_lossy(&out.stdout).trim());
        }
    }

    println!("== binary linkage check (no Node/Python/V8)");
    if let Ok(out) = Command::new("ldd").arg(&bin).output() {
        let text = String::from_utf8_lossy(&out.stdout).to_lowercase();
        for needle in ["libnode", "libpython", "libv8", "libjs"] {
            if text.contains(needle) {
                eprintln!("unexpected runtime linkage: {needle}");
                std::process::exit(1);
            }
        }
    }

    println!("== repository source check (runtime code is Rust-only)");
    let mut bad = Vec::new();
    collect_non_rust(&root, &mut bad);
    if !bad.is_empty() {
        eprintln!("non-Rust source files found: {bad:?}");
        std::process::exit(1);
    }
    let _ = std::fs::remove_dir_all(&tmp);
    println!("OK: Rust harness verified");
}

fn step(name: &str, f: impl FnOnce() -> bool) {
    println!("== {name}");
    if !f() {
        eprintln!("step failed: {name}");
        std::process::exit(1);
    }
}

fn run_status(cmd: &mut Command) -> bool {
    cmd.status().map(|s| s.success()).unwrap_or(false)
}

fn collect_non_rust(dir: &Path, bad: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if path.is_dir() {
            if matches!(name.as_str(), ".git" | "target" | "node_modules") {
                continue;
            }
            collect_non_rust(&path, bad);
        } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if matches!(
                ext,
                "ts" | "tsx" | "js" | "mjs" | "cjs" | "py" | "sh" | "bash" | "c" | "cc" | "cpp" | "h" | "hpp"
            ) {
                // Cargo build-script generated files never live in the tree;
                // any remaining source file of these types is unexpected.
                bad.push(path);
            }
        }
    }
}
