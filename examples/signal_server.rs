//! Tiny standalone WebSocket signaling relay for `web/test-headless.sh`.

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let mut port: u16 = 9000;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" | "-p" => {
                if let Some(v) = args.next() {
                    port = v.parse().unwrap_or_else(|e| {
                        eprintln!("[signal] invalid --port '{v}': {e}");
                        std::process::exit(2);
                    });
                }
            }
            other => {
                eprintln!("[signal] unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }
    if let Err(e) = riftpipe::app::signal::serve(port).await {
        eprintln!("[signal] failed: {e}");
        std::process::exit(1);
    }
}
