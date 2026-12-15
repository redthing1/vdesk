use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

pub mod cli;
pub mod client;
pub mod desktop;
pub mod engine;
pub mod pipe_input;
pub mod service;
pub mod state;
pub mod supervisor;
pub mod viewer;

pub(crate) fn find_in_path(command: &str) -> Option<PathBuf> {
    let search = std::env::var_os("PATH")?;
    std::env::split_paths(&search).map(|directory| directory.join(command)).find(|candidate| {
        candidate
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    })
}
