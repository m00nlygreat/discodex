use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Deserialize, Serialize)]
pub struct AppConfig {
    pub schema_version: u32,
    pub project_root: PathBuf,
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    #[serde(default)]
    pub discord: DiscordConfig,
    pub desktop: DesktopConfig,
}

#[derive(Clone, Default, Deserialize, Serialize)]
pub struct DiscordConfig {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub allowed_channel_ids: Vec<String>,
    #[serde(default)]
    pub allowed_dm_user_ids: Vec<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct DesktopConfig {
    pub codex_home: PathBuf,
    #[serde(default)]
    pub app_tools_pipe_path: String,
    #[serde(default)]
    pub caller_thread_id: String,
    #[serde(default)]
    pub caller_host_id: Option<String>,
}

impl AppConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("could not read settings file {}", path.display()))?;
        let config: Self = toml::from_str(&text).context("settings file is not valid TOML")?;
        if config.schema_version != SCHEMA_VERSION {
            bail!(
                "unsupported settings schema version {}; expected {SCHEMA_VERSION}",
                config.schema_version
            );
        }
        Ok(config)
    }

    pub fn resolved(&self, config_file: &Path) -> Result<ResolvedPaths> {
        let base = config_file
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        Ok(ResolvedPaths {
            project_root: resolve_path(base, &self.project_root)?,
            data_dir: resolve_path(base, &self.data_dir)?,
            codex_home: resolve_path(base, &self.desktop.codex_home)?,
        })
    }

    pub fn validate_app_context(&self) -> Result<()> {
        if self.desktop.app_tools_pipe_path.trim().is_empty() {
            bail!(
                "desktop.app_tools_pipe_path is empty; ask Codex in the current ChatGPT Desktop session to record the app-provided connection value"
            );
        }
        if self.desktop.caller_thread_id.trim().is_empty() {
            bail!(
                "desktop.caller_thread_id is empty; ask Codex in the current ChatGPT Desktop session to record the app-provided caller value"
            );
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct ResolvedPaths {
    pub project_root: PathBuf,
    pub data_dir: PathBuf,
    pub codex_home: PathBuf,
}

pub fn initialize(path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .filter(|value| !value.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("could not create settings directory {}", parent.display()))?;

    let text = r"schema_version = 1
project_root = 'C:\path\to\project'
data_dir = 'data'

[discord]
token = ''
allowed_channel_ids = []
allowed_dm_user_ids = []

[desktop]
codex_home = 'C:\Users\user\.codex'
# 비워 둔 뒤 현재 ChatGPT Desktop 세션의 Codex에게 앱 제공 연결 문맥을 기록해 달라고 요청합니다.
app_tools_pipe_path = ''
caller_thread_id = ''
# caller_host_id = '앱이 실제로 제공한 경우에만 지정'
";

    let temporary_path = parent.join(format!(".discodex-init-{}.tmp", Uuid::new_v4()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary_path)
        .with_context(|| {
            format!(
                "could not create temporary settings file in {}",
                parent.display()
            )
        })?;
    if let Err(error) = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = fs::remove_file(&temporary_path);
        return Err(error)
            .with_context(|| format!("could not write settings template for {}", path.display()));
    }
    drop(file);

    if let Err(error) = fs::hard_link(&temporary_path, path) {
        let _ = fs::remove_file(&temporary_path);
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            bail!("settings file already exists: {}", path.display());
        }
        return Err(error)
            .with_context(|| format!("could not publish settings file {}", path.display()));
    }
    let _ = fs::remove_file(&temporary_path);
    println!("Created settings template at {}", path.display());
    println!(
        "Fill in the project and Discord settings. Leave the Desktop connection fields empty; ask Codex in the target ChatGPT Desktop session to populate them from the app-provided context."
    );
    Ok(())
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("data")
}

fn resolve_path(base: &Path, value: &Path) -> Result<PathBuf> {
    let resolved = if value.is_absolute() {
        value.to_path_buf()
    } else {
        base.join(value)
    };
    if let Ok(canonical) = resolved.canonicalize() {
        return Ok(canonical);
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::{AppConfig, SCHEMA_VERSION, initialize};
    use std::fs;
    use std::path::PathBuf;
    use uuid::Uuid;

    fn temporary_directory() -> PathBuf {
        let path = std::env::temp_dir().join(format!("discodex-config-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).expect("temporary directory");
        path
    }

    #[test]
    fn relative_paths_and_default_data_directory_use_config_parent() {
        let root = temporary_directory();
        let settings_dir = root.join("settings");
        fs::create_dir_all(&settings_dir).expect("settings directory");
        let config_path = settings_dir.join("discodex.toml");
        fs::write(
            &config_path,
            "schema_version = 1\nproject_root = 'workspace'\n\n[desktop]\ncodex_home = '.codex'\napp_tools_pipe_path = ''\ncaller_thread_id = ''\n",
        )
        .expect("settings file");

        let config = AppConfig::load(&config_path).expect("valid settings");
        let paths = config.resolved(&config_path).expect("resolved paths");
        assert_eq!(paths.project_root, settings_dir.join("workspace"));
        assert_eq!(paths.data_dir, settings_dir.join("data"));
        assert_eq!(paths.codex_home, settings_dir.join(".codex"));

        fs::remove_dir_all(root).expect("remove temporary directory");
    }

    #[test]
    fn initialize_writes_valid_toml_and_never_overwrites_existing_settings() {
        let root = temporary_directory();
        let config_path = root.join("discodex.toml");
        initialize(&config_path).expect("initialize settings");
        let initial_contents = fs::read_to_string(&config_path).expect("read settings");
        let config = AppConfig::load(&config_path).expect("generated TOML parses");
        assert_eq!(config.schema_version, SCHEMA_VERSION);
        assert!(initialize(&config_path).is_err());
        assert_eq!(
            fs::read_to_string(&config_path).expect("read settings after retry"),
            initial_contents
        );

        fs::remove_dir_all(root).expect("remove temporary directory");
    }

    #[test]
    fn app_context_requires_both_real_pipe_and_caller_values() {
        let root = temporary_directory();
        let config_path = root.join("discodex.toml");
        initialize(&config_path).expect("initialize settings");
        let mut config = AppConfig::load(&config_path).expect("generated TOML parses");
        assert!(config.validate_app_context().is_err());

        config.desktop.app_tools_pipe_path = r"\\.\pipe\actual".to_owned();
        assert!(config.validate_app_context().is_err());

        config.desktop.caller_thread_id = "actual-caller-thread".to_owned();
        assert!(config.validate_app_context().is_ok());
        fs::remove_dir_all(root).expect("remove temporary directory");
    }
}
