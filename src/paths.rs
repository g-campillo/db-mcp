//! Keep the existing per-user audit directory on macOS and Linux.

use std::path::PathBuf;

use anyhow::{Context, Result};

pub fn user_config_dir() -> Result<PathBuf> {
    config_dir(
        cfg!(target_os = "macos"),
        std::env::home_dir(),
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
    )
}

fn config_dir(mac: bool, home: Option<PathBuf>, xdg: Option<PathBuf>) -> Result<PathBuf> {
    if !mac && let Some(dir) = xdg.filter(|p| !p.as_os_str().is_empty()) {
        return Ok(dir);
    }
    let home = home
        .filter(|p| !p.as_os_str().is_empty())
        .context("no home directory; set DB_AUDIT_PATH")?;
    Ok(home.join(if mac {
        "Library/Application Support"
    } else {
        ".config"
    }))
}

pub fn app_config_dir() -> Result<PathBuf> {
    Ok(user_config_dir()?.join("db-mcp"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_directories_are_stable() {
        let home = || Some(PathBuf::from("/home/user"));
        let xdg = || Some(PathBuf::from("/elsewhere"));
        assert_eq!(
            config_dir(true, home(), xdg()).unwrap(),
            PathBuf::from("/home/user/Library/Application Support")
        );
        assert_eq!(
            config_dir(false, home(), None).unwrap(),
            PathBuf::from("/home/user/.config")
        );
        assert_eq!(config_dir(false, None, xdg()).unwrap(), xdg().unwrap());
        assert!(config_dir(false, None, Some(PathBuf::new())).is_err());
    }
}
