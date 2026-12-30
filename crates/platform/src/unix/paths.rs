//! Local home directory discovery, expansion, and display.
use std::path::{Path, PathBuf};

pub fn home() -> PathBuf {
    directories::BaseDirs::new().unwrap().home_dir().to_owned()
}
/// Expand home paths on the machine that will run the terminal.
pub fn expand_home(path: &Path) -> PathBuf {
    if path == Path::new("~") {
        home()
    } else if let Ok(relative) = path.strip_prefix("~") {
        home().join(relative)
    } else {
        path.to_owned()
    }
}
/// The working directory. It may have been deleted, so ask only when a path depends on it.
pub fn working_directory() -> std::io::Result<PathBuf> {
    std::env::current_dir().map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!("Relative paths need a working directory, which is unavailable: {error}"),
        )
    })
}
/// Expand home paths, then resolve relative ones against the working directory.
pub fn absolute(path: &Path) -> std::io::Result<PathBuf> {
    let path = expand_home(path);
    if path.is_relative() {
        working_directory()?;
    }
    std::path::absolute(path)
}
/// Display a local path relative to this machine's home directory.
pub fn display_path(path: &Path) -> String {
    crate::paths::display_path(path, &home())
}

pub fn directory_name(path: &Path) -> String {
    crate::paths::directory_name(path, &home())
}
