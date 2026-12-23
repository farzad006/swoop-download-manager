//! Standalone test server for manual testing: `cargo run -p swoop-testserver -- 127.0.0.1:8899 [folder]`
//! (the folder's files are at `/dir/…`)
#[tokio::main]
async fn main() {
    let bind = std::env::args().nth(1).unwrap_or_else(|| "127.0.0.1:8899".into());
    let s = swoop_testserver::spawn_on(&bind).await;
    if let Some(dir) = std::env::args().nth(2) {
        s.serve_dir(dir);
    }
    println!("test server on http://{}/file/<size>?ranges=0|1&rate=&drop=&name=", s.addr);
    tokio::signal::ctrl_c().await.ok();
}
