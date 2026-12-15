use std::os::unix::process::CommandExt;

use clap::Parser;
use vdesk::cli::{Cli, run};
use vdesk::desktop::chromium_command;

fn main() {
    // SAFETY: This restores conventional Unix pipeline behavior before worker threads start.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    if matches!(
        std::env::args_os()
            .next()
            .as_deref()
            .and_then(|value| std::path::Path::new(value).file_name())
            .and_then(|name| name.to_str()),
        Some("chromium" | "chromium-browser" | "vdesk-chromium")
    ) {
        match chromium_command(std::env::args_os().skip(1)) {
            Ok(mut command) => {
                let error = command.exec();
                eprintln!("error: could not launch Chromium: {error}");
            }
            Err(error) => eprintln!("error: {error:#}"),
        }
        std::process::exit(127);
    }
    let runtime =
        match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                eprintln!("error: failed to start async runtime: {error}");
                std::process::exit(1);
            }
        };
    let cli = Cli::parse();
    if let Err(error) = runtime.block_on(run(cli)) {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}
