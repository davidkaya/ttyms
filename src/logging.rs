use anyhow::{Context, Result};
use chrono::Utc;
use std::path::PathBuf;
use std::sync::OnceLock;

static LOG_FILE_PATH: OnceLock<PathBuf> = OnceLock::new();

pub fn init_logging() -> Result<PathBuf> {
    let path = log_file_path()?;
    append_entry("INFO", "logger.initialized")?;
    Ok(path)
}

pub fn log_event(event: &str) -> Result<()> {
    validate_event_label(event)?;
    append_entry("INFO", event)
}

pub fn try_log_event(event: &str) {
    let _ = log_event(event);
}

pub fn log_failure(operation: &str) -> Result<()> {
    validate_event_label(operation)?;
    append_entry("ERROR", &format!("failure.{}", operation))
}

pub fn try_log_failure(operation: &str) {
    let _ = log_failure(operation);
}

pub fn log_file_path() -> Result<PathBuf> {
    if let Some(path) = LOG_FILE_PATH.get() {
        return Ok(path.clone());
    }

    let dir = standard_log_dir()?;
    if let Ok(metadata) = std::fs::symlink_metadata(&dir) {
        anyhow::ensure!(
            !metadata.file_type().is_symlink(),
            "Log directory must not be a symlink"
        );
        anyhow::ensure!(metadata.is_dir(), "Log path is not a directory");
    } else {
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("Failed to create log directory: {}", dir.display()))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let path = dir.join("ttyms.log");
    let _ = LOG_FILE_PATH.set(path.clone());
    Ok(path)
}

pub fn is_safe_event_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 80
        && label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn validate_event_label(label: &str) -> Result<()> {
    if is_safe_event_label(label) {
        Ok(())
    } else {
        anyhow::bail!("Unsafe log label: use only ASCII letters, numbers, '.', '_' or '-'")
    }
}

fn append_entry(level: &str, event: &str) -> Result<()> {
    let path = log_file_path()?;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = options
        .open(&path)
        .with_context(|| format!("Failed to open log file: {}", path.display()))?;
    anyhow::ensure!(file.metadata()?.is_file(), "Log path is not a regular file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    use std::io::Write;
    writeln!(file, "{} [{}] {}", Utc::now().to_rfc3339(), level, event)
        .with_context(|| format!("Failed to write log file: {}", path.display()))?;
    Ok(())
}

fn standard_log_dir() -> Result<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        return dirs::data_local_dir()
            .context("Could not determine LocalAppData directory")
            .map(|d| d.join("ttyms").join("logs"));
    }

    #[cfg(target_os = "macos")]
    {
        return dirs::home_dir()
            .context("Could not determine home directory")
            .map(|h| h.join("Library").join("Logs").join("ttyms"));
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Some(state_dir) = dirs::state_dir() {
            return Ok(state_dir.join("ttyms").join("logs"));
        }

        dirs::home_dir()
            .context("Could not determine home directory")
            .map(|h| h.join(".local").join("state").join("ttyms").join("logs"))
    }
}
