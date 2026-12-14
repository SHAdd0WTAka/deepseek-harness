//! `dsh` binary entry point.

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let code = rt.block_on(async move {
        dsh_cli::run(argv).await
    });
    std::process::exit(code);
}
