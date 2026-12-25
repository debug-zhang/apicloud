#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(arg) = args.get(1).map(String::as_str) {
        match arg {
            "healthcheck" => {
                let host = std::env::var("SERVER_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
                let port = std::env::var("SERVER_PORT").unwrap_or_else(|_| "8080".to_string());
                std::process::exit(apicloud_server::run_builtin_healthcheck(&host, &port));
            }
            "--version" | "-V" => {
                println!("apicloud {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--help" | "-h" => {
                println!(
                    "apicloud {}\n\nUsage:\n  apicloud               Start HTTP/WS gateway server\n  apicloud healthcheck   Probe local /health endpoint\n  apicloud --version     Print version\n  apicloud --help        Print this help",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(());
            }
            unknown => {
                eprintln!("Unknown argument: {unknown}\nRun `apicloud --help` for usage.");
                std::process::exit(2);
            }
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(apicloud_server::run_server())
}
