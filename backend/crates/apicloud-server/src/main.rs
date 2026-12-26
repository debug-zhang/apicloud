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

#[cfg(test)]
mod allocator_tests {
    #[test]
    fn jemalloc_global_allocator_alignment_and_multithreaded_stress() {
        // Exercises the real #[global_allocator] (tikv-jemallocator) across small, large,
        // over-aligned, and concurrent multi-threaded allocations.
        #[cfg(not(target_env = "msvc"))]
        {
            use std::alloc::{GlobalAlloc, Layout};

            for align in [8usize, 64, 4096] {
                let layout = Layout::from_size_align(align * 4, align).expect("valid layout");
                // SAFETY: layout has non-zero size and valid power-of-two alignment;
                // ptr is checked non-null, written within bounds, and deallocated with the same layout.
                unsafe {
                    let ptr = super::GLOBAL.alloc_zeroed(layout);
                    assert!(!ptr.is_null(), "alloc_zeroed failed for align={align}");
                    assert_eq!(
                        (ptr as usize) % align,
                        0,
                        "allocation must satisfy align={align}"
                    );
                    let slice = std::slice::from_raw_parts_mut(ptr, layout.size());
                    assert!(slice.iter().all(|&b| b == 0));
                    slice[0] = 0xAB;
                    slice[layout.size() - 1] = 0xCD;
                    assert_eq!(slice[0], 0xAB);
                    assert_eq!(slice[layout.size() - 1], 0xCD);
                    super::GLOBAL.dealloc(ptr, layout);
                }
            }
        }

        let handles: Vec<_> = (0..8)
            .map(|tid| {
                std::thread::spawn(move || {
                    let mut bufs = Vec::with_capacity(64);
                    for i in 0..64usize {
                        let size = if i % 8 == 0 { 256 * 1024 } else { (i + 1) * 137 };
                        let mut v = vec![(tid as u8).wrapping_add(i as u8); size];
                        v[size - 1] ^= 0x55;
                        bufs.push(v);
                    }
                    let checksum: usize = bufs.iter().map(|b| b.len()).sum();
                    assert!(checksum > 2_000_000);
                })
            })
            .collect();
        for h in handles {
            h.join().expect("allocator worker thread panicked");
        }
    }
}
