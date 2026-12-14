//! `dsh-sdk-client`: run one prompt against a `dsh --profile sdk` runtime.

use std::path::PathBuf;
use std::time::Duration;

use dsh_sdk::SdkClient;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let code = rt.block_on(async move { run(args).await });
    std::process::exit(code);
}

async fn run(args: Vec<String>) -> i32 {
    let mut dsh_bin = std::env::var("DSH_BIN").unwrap_or_else(|_| "dsh".to_string());
    let mut dsh_home = std::env::var("DSH_HOME").unwrap_or_default();
    let mut cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut provider = "deepseek-official".to_string();
    let mut model = "deepseek-flash".to_string();
    let mut effort: Option<String> = None;
    let mut session_id = "sdk-session-1".to_string();
    let mut prompt: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dsh-bin" => {
                i += 1;
                dsh_bin = args.get(i).cloned().unwrap_or_default();
            }
            "--dsh-home" => {
                i += 1;
                dsh_home = args.get(i).cloned().unwrap_or_default();
            }
            "--cwd" => {
                i += 1;
                cwd = PathBuf::from(args.get(i).cloned().unwrap_or_default());
            }
            "--provider" => {
                i += 1;
                provider = args.get(i).cloned().unwrap_or_default();
            }
            "--model" => {
                i += 1;
                model = args.get(i).cloned().unwrap_or_default();
            }
            "--effort" => {
                i += 1;
                effort = args.get(i).cloned();
            }
            "--session-id" => {
                i += 1;
                session_id = args.get(i).cloned().unwrap_or_default();
            }
            "--prompt" => {
                i += 1;
                prompt = args.get(i).cloned();
            }
            other => {
                if prompt.is_none() {
                    prompt = Some(other.to_string());
                }
            }
        }
        i += 1;
    }
    let Some(prompt) = prompt else {
        eprintln!("usage: dsh-sdk-client [--dsh-bin PATH] [--dsh-home DIR] [--cwd DIR] [--model ID] [--prompt TEXT]");
        return 2;
    };
    if dsh_home.is_empty() {
        eprintln!("dsh-sdk-client: --dsh-home or DSH_HOME is required");
        return 2;
    }
    let mut env: Vec<(String, String)> = vec![("DSH_HOME".into(), dsh_home)];
    if let Ok(v) = std::env::var("DEEPSEEK_API_KEY") {
        env.push(("DEEPSEEK_API_KEY".into(), v));
    }
    if let Ok(v) = std::env::var("DEEPSEEK_BASE_URL") {
        env.push(("DEEPSEEK_BASE_URL".into(), v));
    }
    let dsh_args = vec!["--profile".to_string(), "sdk".to_string()];
    let mut client = match SdkClient::spawn(&dsh_bin, &dsh_args, &env, Some(&cwd)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("dsh-sdk-client: {}", e.message);
            return 1;
        }
    };
    if let Err(e) = client
        .initialize(
            &cwd.to_string_lossy(),
            &provider,
            &model,
            effort.as_deref(),
            None,
            false,
            false,
        )
        .await
    {
        eprintln!("dsh-sdk-client: initialize failed: {}", e.message);
        return 1;
    }
    let result = match client.run(&session_id, serde_json::Value::String(prompt), None).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("dsh-sdk-client: run failed: {}", e.message);
            let _ = client.shutdown().await;
            return 1;
        }
    };
    let out = serde_json::json!({
        "sessionId": result.session_id,
        "finalResponse": result.final_response,
        "finishReason": result.finish_reason,
    });
    println!("{}", out);
    let _ = client.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(2), client.wait_exit()).await;
    if result.finish_reason.as_deref() == Some("error") { 1 } else { 0 }
}
