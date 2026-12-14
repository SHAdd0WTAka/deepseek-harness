//! Rust desktop launcher: starts the embedded Rust Web server and opens a
//! dedicated application window (Chromium `--app` when available, otherwise
//! the default browser). Replaces the Electron shell with a Rust-native host.

use std::path::PathBuf;
use std::process::Stdio;

const HELP: &str = r#"Usage: dsh-desktop [options]

Start the DeepSeek Harness desktop shell (Rust Web host + app window).

Options:
  --port <port>     port to bind (0 picks a free OS-assigned port)
  --host <host>     bind address (default 127.0.0.1)
  --no-window       do not open a window; only print the URL and serve
  -h, --help        show this help

Environment:
  DSH_HOME          harness home directory (default ~/.dsh)
"#;

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let c = dir.join(name);
        if c.is_file() {
            return Some(c);
        }
    }
    None
}

#[tokio::main]
async fn main() {
    let code = run().await;
    std::process::exit(code);
}

async fn run() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut port: u16 = 0;
    let mut host = "127.0.0.1".to_string();
    let mut no_window = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print!("{HELP}");
                return 0;
            }
            "--no-window" => no_window = true,
            "--port" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    eprintln!("dsh-desktop: --port requires a value");
                    return 1;
                };
                match v.parse::<u16>() {
                    Ok(p) => port = p,
                    Err(_) => {
                        eprintln!("dsh-desktop: invalid port {v}");
                        return 1;
                    }
                }
            }
            "--host" => {
                i += 1;
                host = args.get(i).cloned().unwrap_or_default();
                if host.is_empty() {
                    eprintln!("dsh-desktop: --host requires a value");
                    return 1;
                }
            }
            other => {
                if let Some(v) = other.strip_prefix("--port=") {
                    match v.parse::<u16>() {
                        Ok(p) => port = p,
                        Err(_) => {
                            eprintln!("dsh-desktop: invalid port {v}");
                            return 1;
                        }
                    }
                } else if let Some(v) = other.strip_prefix("--host=") {
                    host = v.to_string();
                } else {
                    eprintln!("dsh-desktop: unknown option {other}");
                    return 1;
                }
            }
        }
        i += 1;
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if let Err(e) = dsh_config::ensure_profile("desktop") {
        eprintln!("dsh-desktop: {}", e.message);
        return 1;
    }
    let config = match dsh_config::resolve_runtime_config("desktop", &cwd, &[], false) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("dsh-desktop: {}: {}", e.code, e.message);
            return 1;
        }
    };
    let (actual_port, server) = match dsh_server::spawn_web(config, &host, port).await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("dsh-desktop: {}: {}", e.code, e.message);
            return 1;
        }
    };
    let display_host = if host == "0.0.0.0" || host == "::" { "127.0.0.1" } else { &host };
    let url = format!("http://{display_host}:{actual_port}/");
    println!("DeepSeek Harness Desktop (Rust runtime {})", env!("CARGO_PKG_VERSION"));
    println!("  URL: {url}");
    use std::io::Write;
    let _ = std::io::stdout().flush();
    if !no_window {
        let profile_dir = dsh_config::dsh_home().join("desktop-window-profile");
        let _ = std::fs::create_dir_all(&profile_dir);
        let browser = which("chromium")
            .or_else(|| which("chromium-browser"))
            .or_else(|| which("google-chrome"));
        let spawned = if let Some(browser) = browser {
            let arg = format!("--app={url}");
            let profile_arg = format!("--user-data-dir={}", profile_dir.display());
            tokio::process::Command::new(browser)
                .args(["--no-first-run", "--no-default-browser-check", &profile_arg, &arg])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .is_ok()
        } else {
            false
        };
        if !spawned {
            if let Some(opener) = which("xdg-open") {
                let _ = tokio::process::Command::new(opener)
                    .arg(&url)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
            }
        }
    }
    tokio::select! {
        _ = tokio::signal::ctrl_c() => 0,
        res = server => match res {
            Ok(Ok(())) => 0,
            Ok(Err(e)) => { eprintln!("dsh-desktop: {}: {}", e.code, e.message); 1 }
            Err(e) => { eprintln!("dsh-desktop: server task error: {e}"); 1 }
        },
    }
}
