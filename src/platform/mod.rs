use std::path::PathBuf;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(not(target_os = "macos"))]
compile_error!("sdctl only supports macOS so far; see Porting in README.md");

pub struct App {
    pub pid: i32,
    pub path: PathBuf,
    pub version: Option<String>,
}
