//! `dsh` launcher and profile runners.

pub mod headless;
pub mod repl;

use dsh_config::{
    VERSION, compose_profile, dump_config_schema, ensure_profile, plugin_command, resolve_runtime_config,
};
use dsh_core::HarnessError;

pub const LAUNCHER_HELP: &str = r#"Usage: dsh [--profile] <name> [options] [app-args...]
       dsh plugin --profile <name> <pnpm-args...>

dsh: boot a DeepSeek Harness profile — an ordered stack of plugin-bundle patch layers under your own overrides.

Options:
  -V, --version                  output the version number
  --profile <name>               the profile under $DSH_HOME/profiles to boot
  --from-default-profile <name>  replace a custom profile with a fresh copy of a shipped profile template
  --patch <path>                 extra patch-list overlay applied after the profile layer (repeatable)
  --dump-config                  print the composed profile tree and exit
  --dump-config-schema           print JSON Schema for profile entries and patches without mounting
  --dump-default-config          print the profile tree without its user layer or --patch overlays and exit
  -h, --help                     display help for command

Examples:
  dsh web                                   boot the web profile (same as: dsh --profile web)
  dsh rescue --from-default-profile web
                                            recreate rescue from the shipped web template, then boot it
  dsh headless "run the tests"              answer one task, print the result, and exit
  dsh tui --patch ./extra.yml               boot a custom profile with one extra overlay
  dsh tui --resume <session>                arguments after the launcher flags reach the app
  dsh web --help                            the web app's own flags and help
  dsh plugin --profile tui add <package>    install a plugin into the tui profile
"#;

pub struct LauncherInvocation {
    pub mode: InvocationMode,
}

pub enum InvocationMode {
    Profile {
        profile: String,
        patches: Vec<String>,
        args: Vec<String>,
    },
    DumpConfig {
        profile: String,
        patches: Vec<String>,
        default_only: bool,
    },
    DumpConfigSchema {
        profile: String,
        patches: Vec<String>,
    },
    Plugin {
        profile: String,
        args: Vec<String>,
    },
    Account {
        args: Vec<String>,
    },
    Exit {
        code: i32,
    },
}

fn err_exit(msg: &str) -> LauncherInvocation {
    eprintln!("error: {msg}");
    LauncherInvocation {
        mode: InvocationMode::Exit { code: 1 },
    }
}

/// Parse the launcher argv (without the program name), mirroring upstream
/// launcher flag semantics: launcher flags come first and end at the first
/// token the launcher does not recognize.
pub fn parse_launcher(argv: &[String]) -> LauncherInvocation {
    if argv.is_empty() {
        if stdin_is_tty() {
            eprintln!("{LAUNCHER_HELP}");
        }
        return err_exit("--profile <name> is required");
    }
    if argv[0] == "account" {
        return LauncherInvocation {
            mode: InvocationMode::Account {
                args: argv[1..].to_vec(),
            },
        };
    }
    if argv[0] == "plugin" {
        let mut profile: Option<String> = None;
        let mut rest: Vec<String> = Vec::new();
        let mut i = 1;
        while i < argv.len() {
            if argv[i] == "--profile" {
                if profile.is_some() {
                    return err_exit("select a profile only once");
                }
                i += 1;
                if i >= argv.len() || argv[i].is_empty() {
                    return err_exit("--profile needs a name");
                }
                profile = Some(argv[i].clone());
            } else if let Some(p) = argv[i].strip_prefix("--profile=") {
                if profile.is_some() {
                    return err_exit("select a profile only once");
                }
                if p.is_empty() {
                    return err_exit("--profile needs a name");
                }
                profile = Some(p.to_string());
            } else {
                rest.push(argv[i].clone());
            }
            i += 1;
        }
        let Some(profile) = profile else {
            return err_exit("--profile <name> is required");
        };
        if profile == "desktop" {
            return err_exit("profile \"desktop\" is managed exclusively by the Electron application");
        }
        return LauncherInvocation {
            mode: InvocationMode::Plugin { profile, args: rest },
        };
    }
    let mut profile: Option<String> = None;
    let mut from_default: Option<String> = None;
    let mut patches: Vec<String> = Vec::new();
    let mut dump_config = false;
    let mut dump_default = false;
    let mut dump_schema = false;
    let mut app_args: Vec<String> = Vec::new();
    let mut i = 0;
    let mut saw_double_dash = false;
    while i < argv.len() {
        let a = &argv[i];
        if saw_double_dash {
            app_args.push(a.clone());
            i += 1;
            continue;
        }
        if a == "--" {
            saw_double_dash = true;
            i += 1;
            continue;
        }
        if profile.is_some() && !app_args.is_empty() {
            app_args.push(a.clone());
            i += 1;
            continue;
        }
        match a.as_str() {
            "-V" | "--version" => {
                println!("{VERSION}");
                return LauncherInvocation {
                    mode: InvocationMode::Exit { code: 0 },
                };
            }
            "-h" | "--help" => {
                if profile.is_some() {
                    app_args.push(a.clone());
                } else {
                    print!("{LAUNCHER_HELP}");
                    return LauncherInvocation {
                        mode: InvocationMode::Exit { code: 0 },
                    };
                }
            }
            "--profile" => {
                if profile.is_some() {
                    return err_exit("select a profile only once");
                }
                i += 1;
                if i >= argv.len() || argv[i].is_empty() {
                    return err_exit("--profile needs a name");
                }
                profile = Some(argv[i].clone());
            }
            "--from-default-profile" => {
                i += 1;
                if i >= argv.len() || argv[i].is_empty() {
                    return err_exit("--from-default-profile needs a name");
                }
                from_default = Some(argv[i].clone());
            }
            "--patch" => {
                i += 1;
                if i >= argv.len() || argv[i].is_empty() {
                    return err_exit("--patch needs a path");
                }
                patches.push(argv[i].clone());
            }
            "--dump-config" => dump_config = true,
            "--dump-default-config" => dump_default = true,
            "--dump-config-schema" => dump_schema = true,
            other => {
                if let Some(rest) = other.strip_prefix("--profile=") {
                    if profile.is_some() {
                        return err_exit("select a profile only once");
                    }
                    if rest.is_empty() {
                        return err_exit("--profile needs a name");
                    }
                    profile = Some(rest.to_string());
                } else if let Some(rest) = other.strip_prefix("--patch=") {
                    if rest.is_empty() {
                        return err_exit("--patch needs a path");
                    }
                    patches.push(rest.to_string());
                } else if let Some(rest) = other.strip_prefix("--from-default-profile=") {
                    if rest.is_empty() {
                        return err_exit("--from-default-profile needs a name");
                    }
                    from_default = Some(rest.to_string());
                } else if other.starts_with('-') {
                    if profile.is_none() {
                        return err_exit("--profile <name> is required");
                    }
                    app_args.push(other.to_string());
                    // Remaining tokens all belong to the app once an unknown
                    // option starts app arguments.
                    app_args.extend(argv[i + 1..].iter().cloned());
                    break;
                } else if profile.is_none() {
                    profile = Some(other.to_string());
                    app_args.extend(argv[i + 1..].iter().cloned());
                    break;
                } else {
                    app_args.extend(argv[i..].iter().cloned());
                    break;
                }
            }
        }
        i += 1;
    }
    let Some(profile_name) = profile else {
        if app_args.iter().any(|a| a == "-h" || a == "--help") {
            print!("{LAUNCHER_HELP}");
            return LauncherInvocation {
                mode: InvocationMode::Exit { code: 0 },
            };
        }
        return err_exit("--profile <name> is required");
    };
    if profile_name == "desktop" {
        return err_exit("profile \"desktop\" is managed exclusively by the Electron application");
    }
    if let Some(template) = from_default {
        // Reset the custom profile from shipped templates.
        let dir = dsh_config::profile_dir(&profile_name);
        let _ = std::fs::remove_dir_all(&dir);
        if let Err(e) = ensure_profile(&profile_name) {
            return err_exit(&e.message);
        }
        let _ = template;
    }
    let dumps = [dump_config, dump_default, dump_schema].iter().filter(|b| **b).count();
    if dumps > 1 {
        return err_exit("--dump-config, --dump-default-config, and --dump-config-schema are mutually exclusive");
    }
    if dumps > 0 {
        if !app_args.is_empty() {
            let joined = app_args.iter().map(|a| format!("{a:?}")).collect::<Vec<_>>().join(" ");
            return err_exit(&format!("config dumps take no app arguments, got {joined}"));
        }
        if dump_default && !patches.is_empty() {
            return err_exit("--dump-default-config prints the bundle layers and takes no --patch");
        }
        if dump_schema {
            return LauncherInvocation {
                mode: InvocationMode::DumpConfigSchema {
                    profile: profile_name,
                    patches,
                },
            };
        }
        return LauncherInvocation {
            mode: InvocationMode::DumpConfig {
                profile: profile_name,
                patches,
                default_only: dump_default,
            },
        };
    }
    LauncherInvocation {
        mode: InvocationMode::Profile {
            profile: profile_name,
            patches,
            args: app_args,
        },
    }
}

pub fn stdin_is_tty() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal()
}

/// Execute a parsed launcher invocation, returning the process exit code.
pub async fn run(argv: Vec<String>) -> i32 {
    let inv = parse_launcher(&argv);
    match inv.mode {
        InvocationMode::Exit { code } => code,
        InvocationMode::Account { args } => {
            let action = args.first().map(String::as_str).unwrap_or("status");
            match action {
                "-h" | "--help" | "help" => {
                    println!("Usage: dsh account <status|login|logout>\n\nManage the DeepSeek account OAuth device-flow sign-in stored in $DSH_HOME/account.json.");
                    0
                }
                "status" => {
                    match serde_json::to_string_pretty(&dsh_account::status()) {
                        Ok(t) => println!("{t}"),
                        Err(e) => { eprintln!("dsh: {e}"); return 1; }
                    }
                    0
                }
                "logout" => match dsh_account::clear_tokens() {
                    Ok(()) => {
                        println!("{{\"signedIn\": false}}");
                        0
                    }
                    Err(e) => {
                        eprintln!("dsh: {}: {}", e.code, e.message);
                        1
                    }
                },
                "login" => {
                    let settings = dsh_config::load_settings();
                    match dsh_account::login(settings.account, None).await {
                        Ok(tokens) => {
                            println!("Signed in{}", tokens.email.as_ref().map(|e| format!(" as {e}")).unwrap_or_default());
                            0
                        }
                        Err(e) => {
                            eprintln!("dsh: {}: {}", e.code, e.message);
                            1
                        }
                    }
                }
                other => {
                    eprintln!("error: unknown account command \"{other}\"; use status, login, or logout");
                    1
                }
            }
        }
        InvocationMode::Plugin { profile, args } => match plugin_command(&profile, &args) {
            Ok(out) => {
                print!("{out}");
                if !out.ends_with('\n') {
                    println!();
                }
                0
            }
            Err(e) => {
                eprintln!("dsh: {}: {}", e.code, e.message);
                1
            }
        },
        InvocationMode::DumpConfigSchema { profile, .. } => {
            let _ = ensure_profile(&profile);
            println!("{}", dump_config_schema());
            0
        }
        InvocationMode::DumpConfig {
            profile,
            patches,
            default_only,
        } => match dsh_config::dump_config(&profile, &patches, default_only) {
            Ok(text) => {
                print!("{text}");
                0
            }
            Err(e) => {
                eprintln!("dsh: {}: {}", e.code, e.message);
                1
            }
        },
        InvocationMode::Profile {
            profile,
            patches,
            args,
        } => {
            if let Err(e) = ensure_profile(&profile) {
                eprintln!("dsh: {}: {}", e.code, e.message);
                return 1;
            }
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            let config = match resolve_runtime_config(&profile, &cwd, &patches, false) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("dsh: {}: {}", e.code, e.message);
                    return 1;
                }
            };
            match profile.as_str() {
                "headless" => headless::run(args, config).await,
                "web" => match dsh_server::run_web(args, config).await {
                    Ok(code) => code,
                    Err(e) => {
                        eprintln!("dsh: {}: {}", e.code, e.message);
                        1
                    }
                },
                "sdk" | "sdk-minimal" | "sdk-preset" => {
                    if args.iter().any(|a| a == "--help" || a == "-h") {
                        println!("dsh --profile sdk\n\nStdio JSON-RPC harness runtime. Send initialize on stdin to begin.");
                        return 0;
                    }
                    match dsh_sdk::serve_stdio(config).await {
                        Ok(code) => code,
                        Err(e) => {
                            eprintln!("dsh: {}: {}", e.code, e.message);
                            1
                        }
                    }
                }
                "acp" => {
                    if args.iter().any(|a| a == "--help" || a == "-h") {
                        println!("dsh --profile acp\n\nAgent Client Protocol server over stdio.");
                        return 0;
                    }
                    match dsh_acp::serve_stdio(config).await {
                        Ok(code) => code,
                        Err(e) => {
                            eprintln!("dsh: {}: {}", e.code, e.message);
                            1
                        }
                    }
                }
                "tui" | "chat" | "cli" => {
                    if args.iter().any(|a| a == "--help" || a == "-h") {
                        println!("dsh {profile}\n\nInteractive terminal session. Use /compact, /permission, /plan, /goal, or /exit.");
                        return 0;
                    }
                    repl::run_repl(config).await
                }
                _ => {
                    // Custom profiles behave like interactive/one-shot agents.
                    if !args.is_empty() && !args.iter().all(|a| a.starts_with('-')) {
                        headless::run(args, config).await
                    } else if args.iter().any(|a| a == "--help" || a == "-h") {
                        println!("dsh {profile}\n\nCustom profile (base composition).");
                        0
                    } else {
                        repl::run_repl(config).await
                    }
                }
            }
        }
    }
}

pub fn compose_rows(profile: &str, patches: &[String], default_only: bool) -> dsh_core::Result<Vec<dsh_config::ConfigRow>> {
    compose_profile(profile, patches, default_only)
        .map_err(|e| HarnessError::new(e.code, e.message))
}
