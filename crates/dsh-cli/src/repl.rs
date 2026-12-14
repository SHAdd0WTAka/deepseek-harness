//! Interactive terminal session (`dsh tui` / custom profiles).

use std::io::{BufRead, Write};

use dsh_agent::HarnessRuntime;
use dsh_config::RuntimeConfig;

pub async fn run_repl(config: RuntimeConfig) -> i32 {
    if let Err(e) = config.validate_api_key() {
        eprintln!("dsh: {}: {}", e.code, e.message);
        return 1;
    }
    let runtime = match HarnessRuntime::new(config).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("dsh: {}: {}", e.code, e.message);
            return 1;
        }
    };
    let agent = match runtime
        .ensure_agent(None, Some(std::env::current_dir().unwrap_or_default()), None, None, None, None)
        .await
    {
        Ok(a) => a,
        Err(e) => {
            eprintln!("dsh: {}: {}", e.code, e.message);
            return 1;
        }
    };
    println!("dsh (rust) — session {}", agent.session_id);
    println!("Type a task, a slash command (/goal, /plan, /compact, /permission), or /exit.");
    let stdin = std::io::stdin();
    let mut line = String::new();
    loop {
        print!("> ");
        let _ = std::io::stdout().flush();
        line.clear();
        match stdin.lock().read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                eprintln!("dsh: input error: {e}");
                break;
            }
        }
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        if input == "/exit" || input == "/quit" {
            break;
        }
        if let Ok(Some(result)) = agent.execute_command(input).await {
            println!("[{}] {}", result.kind, result.text);
            continue;
        }
        match agent.prompt(input, None).await {
            Ok(outcome) => {
                let _ = agent.drain_descendants().await;
                if let Some(err) = &outcome.error {
                    eprintln!("dsh: {}: {}", err.code, err.message);
                } else {
                    let text = agent.last_result().unwrap_or(outcome.final_response);
                    if !text.is_empty() {
                        println!("{text}");
                    }
                }
            }
            Err(e) => eprintln!("dsh: {}: {}", e.code, e.message),
        }
    }
    0
}
