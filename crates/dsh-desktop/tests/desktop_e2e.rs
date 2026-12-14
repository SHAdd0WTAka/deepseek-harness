use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};

#[tokio::test]
async fn desktop_binary_serves_embedded_web_ui() {
    let home = std::env::temp_dir().join(format!("dsh-desktop-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_dsh-desktop"))
        .args(["--port", "0", "--no-window"])
        .env("DSH_HOME", &home)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn dsh-desktop");
    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    let mut url = None;
    for _ in 0..20 {
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("desktop startup timed out")
            .unwrap()
            .unwrap_or_default();
        if let Some(pos) = line.find("http://") {
            url = Some(line[pos..].trim().to_string());
            break;
        }
    }
    let url = url.expect("desktop did not print URL");
    let client = reqwest::Client::new();
    let health: serde_json::Value = client
        .get(format!("{url}api/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["ok"], true);
    assert_eq!(health["profile"], "desktop");
    let html = client.get(&url).send().await.unwrap().text().await.unwrap();
    assert!(html.contains("DeepSeek Harness"));
    let _ = child.start_kill();
    let _ = std::fs::remove_dir_all(&home);
}
