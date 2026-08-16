use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Default Azure AD client ID for ttyms
pub const DEFAULT_CLIENT_ID: &str = "ac138a64-055b-4915-b670-31200c6235e6";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub client_id: String,
    pub tenant_id: String,
    #[serde(default = "default_refresh_interval")]
    pub refresh_interval_secs: u64,
    /// Allow OAuth tokens to be persisted as plaintext when the OS keyring is unavailable.
    #[serde(default)]
    pub allow_plaintext_token_fallback: bool,
}

fn default_refresh_interval() -> u64 {
    15
}

pub fn config_dir() -> Result<PathBuf> {
    let dir = dirs::config_dir()
        .context("Could not determine config directory")?
        .join("ttyms");
    ensure_private_dir(&dir)?;
    Ok(dir)
}

fn ensure_private_dir(dir: &std::path::Path) -> Result<()> {
    if let Ok(metadata) = std::fs::symlink_metadata(dir) {
        anyhow::ensure!(
            !metadata.file_type().is_symlink(),
            "Config directory must not be a symlink"
        );
        anyhow::ensure!(metadata.is_dir(), "Config path is not a directory");
    } else {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir)?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }

    Ok(())
}

pub fn load_config() -> Result<Config> {
    let path = config_dir()?.join("config.toml");
    if !path.exists() {
        let template = format!(
            r#"# ttyms Configuration
# Tokens are stored securely in your OS credential manager.
# This file contains non-sensitive settings only.

# Azure AD Application (client) ID
# Leave empty to use the built-in default: {}
client_id = ""

# Azure AD Tenant ID
# "common" = work/school + personal accounts
# "organizations" = work/school accounts only
# "consumers" = personal Microsoft accounts only
# Or use your specific tenant ID (GUID)
tenant_id = "common"

# Auto-refresh interval in seconds (minimum: 5)
refresh_interval_secs = 15

# Plaintext token persistence is disabled by default. Enable only if your OS
# credential manager is unavailable and you accept filesystem-only protection.
allow_plaintext_token_fallback = false
"#,
            DEFAULT_CLIENT_ID
        );
        std::fs::write(&path, template)?;
    }
    let content = std::fs::read_to_string(&path)?;
    let mut config: Config = toml::from_str(&content).context("Invalid config file format")?;
    if config.client_id.is_empty() {
        config.client_id = DEFAULT_CLIENT_ID.to_string();
    }
    Ok(config)
}

pub fn save_config(config: &Config) -> Result<()> {
    let path = config_dir()?.join("config.toml");
    let content = toml::to_string_pretty(config).context("Failed to serialize config")?;
    std::fs::write(&path, content).context("Failed to write config file")?;
    Ok(())
}

pub fn print_setup_guide() {
    eprintln!("Setup Guide:");
    eprintln!("  1. Go to https://portal.azure.com → Microsoft Entra ID → App registrations");
    eprintln!("  2. Click 'New registration'");
    eprintln!("  3. Name: 'ttyms' (or any name you prefer)");
    eprintln!("  4. Supported account types: 'Accounts in any organizational directory'");
    eprintln!("  5. Redirect URI: leave blank");
    eprintln!("  6. After creation, go to 'Authentication':");
    eprintln!("     - Enable 'Allow public client flows' → Save");
    eprintln!("     - Add platform → 'Mobile and desktop applications' → add: http://localhost");
    eprintln!("  7. Go to 'API permissions' → Add permissions:");
    eprintln!("     - Microsoft Graph → Delegated:");
    eprintln!("       User.Read, User.ReadBasic.All, Chat.ReadWrite,");
    eprintln!("       ChatMessage.Read, ChatMessage.Send,");
    eprintln!("       Presence.Read, Presence.ReadWrite,");
    eprintln!("       Team.ReadBasic.All, Channel.ReadBasic.All,");
    eprintln!("       ChannelMessage.Read.All, ChannelMessage.Send");
    eprintln!("  8. Copy the 'Application (client) ID' to your config file");
}

#[cfg(test)]
mod tests {
    use super::Config;

    #[test]
    fn legacy_config_disables_plaintext_fallback_by_default() {
        let config: Config = toml::from_str(
            r#"client_id = "id"
tenant_id = "common"
refresh_interval_secs = 15
"#,
        )
        .expect("legacy config should parse");
        assert!(!config.allow_plaintext_token_fallback);
    }

    #[test]
    fn plaintext_fallback_requires_explicit_opt_in() {
        let config: Config = toml::from_str(
            r#"client_id = "id"
tenant_id = "common"
refresh_interval_secs = 15
allow_plaintext_token_fallback = true
"#,
        )
        .expect("config should parse");
        assert!(config.allow_plaintext_token_fallback);
    }

    #[cfg(unix)]
    #[test]
    fn private_directory_is_created_with_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("ttyms-config-test-{}", uuid::Uuid::new_v4()));
        let dir = root.join("ttyms");
        super::ensure_private_dir(&dir).expect("directory should be created");
        let mode = std::fs::metadata(&dir)
            .expect("directory metadata should be readable")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
        std::fs::remove_dir_all(root).expect("test directory should be removed");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_config_directory_is_rejected() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!("ttyms-config-test-{}", uuid::Uuid::new_v4()));
        let target = root.join("target");
        let link = root.join("ttyms");
        std::fs::create_dir_all(&target).expect("target should be created");
        symlink(&target, &link).expect("symlink should be created");
        assert!(super::ensure_private_dir(&link).is_err());
        std::fs::remove_dir_all(root).expect("test directory should be removed");
    }
}
