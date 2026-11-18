use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

pub const SCHEMA_VERSION: u32 = 3;
pub const CONFIG_FILE: &str = "config.toml";
pub const APP_DIR: &str = "discodex";

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    pub schema_version: u32,
    pub default_project_root: String,
    #[serde(default)]
    pub discord: DiscordConfig,
    pub app_server: AppServerConfig,
    #[serde(default)]
    pub behavior: BehaviorConfig,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DiscordConfig {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub allowed_channel_ids: Vec<String>,
    #[serde(default)]
    pub allowed_dm_user_ids: Vec<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AppServerConfig {
    #[serde(default)]
    pub codex_executable: String,
    #[serde(default)]
    pub codex_home: String,
    #[serde(default)]
    pub socket_path: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub reasoning_effort: String,
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout_seconds: u64,
    #[serde(default = "default_request_timeout")]
    pub request_timeout_seconds: u64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BehaviorConfig {
    #[serde(default = "default_progress_interval")]
    pub progress_interval_seconds: u64,
    #[serde(default = "default_shutdown_drain")]
    pub shutdown_drain_seconds: u64,
}

impl Default for BehaviorConfig {
    fn default() -> Self {
        Self {
            progress_interval_seconds: default_progress_interval(),
            shutdown_drain_seconds: default_shutdown_drain(),
        }
    }
}

impl AppConfig {
    pub fn load() -> Result<Self> {
        Self::load_from(&config_path()?)
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("could not read settings file {}", path.display()))?;
        let config: Self = toml::from_str(&text).context("settings file is not valid TOML")?;
        if config.schema_version != SCHEMA_VERSION {
            bail!(
                "unsupported settings schema version {}; expected {SCHEMA_VERSION}",
                config.schema_version
            );
        }
        let default_root = PathBuf::from(config.default_project_root.trim());
        if config.default_project_root.trim().is_empty() || !default_root.is_absolute() {
            bail!("default_project_root must be a non-empty absolute path");
        }
        if config.app_server.connect_timeout_seconds == 0
            || config.app_server.request_timeout_seconds == 0
        {
            bail!("App Server timeouts must be greater than zero");
        }
        if config.behavior.shutdown_drain_seconds == 0 {
            bail!("behavior intervals must be greater than zero");
        }
        for (kind, ids) in [
            ("channel", &config.discord.allowed_channel_ids),
            ("DM user", &config.discord.allowed_dm_user_ids),
        ] {
            for id in ids {
                id.parse::<u64>().with_context(|| {
                    format!("configured Discord {kind} ID is not an unsigned integer")
                })?;
            }
        }
        Ok(config)
    }

    pub fn resolved(&self) -> Result<ResolvedConfig> {
        self.resolved_with_data_dir(&data_dir()?)
    }

    pub fn resolved_with_data_dir(&self, data_dir: &Path) -> Result<ResolvedConfig> {
        let root = normalize_project_root(Path::new(&self.default_project_root))?;
        let app_server = &self.app_server;
        Ok(ResolvedConfig {
            project_root: root,
            data_dir: data_dir.to_path_buf(),
            codex_executable: resolve_config_path(data_dir, &app_server.codex_executable),
            codex_home: if app_server.codex_home.trim().is_empty() {
                default_codex_home()
            } else {
                resolve_config_path(data_dir, &app_server.codex_home)
            },
            socket_path: (!app_server.socket_path.trim().is_empty())
                .then(|| resolve_config_path(data_dir, &app_server.socket_path)),
            model: (!app_server.model.trim().is_empty())
                .then(|| app_server.model.trim().to_owned()),
        })
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    /// The configured default project. Conversations may override this in SQLite.
    pub project_root: PathBuf,
    /// Central %LOCALAPPDATA%/discodex (or the platform data directory).
    pub data_dir: PathBuf,
    pub codex_executable: PathBuf,
    pub codex_home: PathBuf,
    pub socket_path: Option<PathBuf>,
    pub model: Option<String>,
}

pub fn data_dir() -> Result<PathBuf> {
    let local_app_data = std::env::var_os("LOCALAPPDATA");
    let xdg_data_home = std::env::var_os("XDG_DATA_HOME");
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    data_dir_from(
        local_app_data.as_deref(),
        xdg_data_home.as_deref(),
        home.as_deref(),
        cfg!(windows),
    )
}

fn data_dir_from(
    local_app_data: Option<&OsStr>,
    xdg_data_home: Option<&OsStr>,
    home: Option<&OsStr>,
    is_windows: bool,
) -> Result<PathBuf> {
    if let Some(path) = local_app_data.filter(|path| !path.is_empty()) {
        return Ok(PathBuf::from(path).join(APP_DIR));
    }
    if is_windows {
        bail!("LOCALAPPDATA is not set; cannot locate central discodex data");
    }
    if let Some(path) = xdg_data_home.filter(|path| !path.is_empty()) {
        return Ok(PathBuf::from(path).join(APP_DIR));
    }
    let home = home.context("could not locate the user data directory")?;
    Ok(PathBuf::from(home)
        .join(".local")
        .join("share")
        .join(APP_DIR))
}

pub fn config_path() -> Result<PathBuf> {
    Ok(data_dir()?.join(CONFIG_FILE))
}

pub fn normalize_project_root(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        bail!("project root must be an absolute path: {}", path.display());
    }
    let root = path
        .canonicalize()
        .with_context(|| format!("project root does not exist: {}", path.display()))?;
    if !root.is_dir() {
        bail!("project root is not a directory: {}", root.display());
    }
    Ok(root)
}

/// Normalize an absolute path even when some or all of its tail does not exist.
pub fn normalize_project_path(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute() {
        bail!("project path must be absolute: {}", path.display());
    }
    if path.exists() {
        return normalize_project_root(path);
    }
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() || !normalized.is_absolute() {
                    bail!("project path escapes its filesystem root");
                }
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        bail!("project path is empty");
    }
    Ok(normalized)
}

pub fn create_operational_directories(data_dir: &Path) -> Result<()> {
    for directory in ["logs", "attachments", "tmp", "evidence", "protocol"] {
        let path = data_dir.join(directory);
        fs::create_dir_all(&path).with_context(|| {
            format!("could not create operational directory {}", path.display())
        })?;
    }
    Ok(())
}

pub async fn initialize(default_project_root: &Path) -> Result<()> {
    if !default_project_root.is_absolute() {
        bail!("default project path must be absolute");
    }
    let root = normalize_project_root(default_project_root)?;
    let data_dir = data_dir()?;
    fs::create_dir_all(&data_dir).with_context(|| {
        format!(
            "could not create central data directory {}",
            data_dir.display()
        )
    })?;
    create_operational_directories(&data_dir)?;
    let path = data_dir.join(CONFIG_FILE);
    let codex_executable = discover_native_codex().unwrap_or_default();
    let codex_home = default_codex_home();

    let mut socket_path = String::new();
    let mut daemon = None;
    if !codex_executable.as_os_str().is_empty()
        && codex_home.is_dir()
        && let Ok(discovered) = crate::app_server::discovery::discover_paths(
            &codex_executable,
            &codex_home,
            None,
            default_connect_timeout(),
        )
        .await
    {
        socket_path = discovered.socket_path.to_string_lossy().into_owned();
        daemon = Some(discovered);
    }

    let text = format!(
        "schema_version = 3\ndefault_project_root = {}\n\n[discord]\ntoken = \"\"\nallowed_channel_ids = []\nallowed_dm_user_ids = []\n\n[app_server]\ncodex_executable = {}\ncodex_home = {}\nsocket_path = {}\nmodel = \"\"\nreasoning_effort = \"\"\nconnect_timeout_seconds = 10\nrequest_timeout_seconds = 30\n\n[behavior]\nshutdown_drain_seconds = 20\n",
        toml_quote(&root.to_string_lossy()),
        toml_quote(&codex_executable.to_string_lossy()),
        toml_quote(&codex_home.to_string_lossy()),
        toml_quote(&socket_path),
    );
    atomic_create_new(&path, text.as_bytes())?;
    println!("Created {}", path.display());
    if let Some(daemon) = daemon {
        match crate::app_server::discovery::generate_protocol_schema(
            &daemon.executable,
            &data_dir.join("protocol"),
            &daemon.server_version,
            default_connect_timeout(),
        )
        .await
        {
            Ok(schema) => println!("Generated App Server schema: {}", schema.display()),
            Err(_) => {
                println!("Could not generate the local App Server schema; doctor will report this.")
            }
        }
    }
    if codex_executable.as_os_str().is_empty() {
        println!("Set app_server.codex_executable to an absolute native codex.exe path.");
    }
    println!(
        "Set the Discord token and allowed IDs in {}.",
        path.display()
    );
    Ok(())
}

pub fn prompt_default_project_root() -> Result<PathBuf> {
    print!("기본 프로젝트의 절대 경로를 입력하세요: ");
    io::stdout()
        .flush()
        .context("could not flush init prompt")?;
    let mut input = String::new();
    io::stdin()
        .read_line(&mut input)
        .context("could not read default project path")?;
    let input = input.trim();
    if input.is_empty() {
        bail!("default project path is required");
    }
    let path = PathBuf::from(input);
    if !path.is_absolute() {
        bail!("default project path must be absolute");
    }
    Ok(path)
}

pub fn discover_native_codex() -> Option<PathBuf> {
    let executable_name = if cfg!(windows) { "codex.exe" } else { "codex" };
    for directory in std::env::split_paths(&std::env::var_os("PATH")?) {
        let candidate = directory.join(executable_name);
        if candidate.is_file()
            && let Ok(path) = candidate.canonicalize()
            && (path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
                || !cfg!(windows))
        {
            return Some(path);
        }
    }
    let candidate = default_codex_home()
        .join("packages")
        .join("app-server-daemon")
        .join("current")
        .join("bin")
        .join(executable_name);
    candidate.canonicalize().ok().filter(|path| path.is_file())
}

pub fn default_codex_home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".codex")
}

fn resolve_config_path(data_dir: &Path, value: &str) -> PathBuf {
    let path = PathBuf::from(value.trim());
    if path.is_absolute() {
        path
    } else {
        data_dir.join(path)
    }
}

fn atomic_create_new(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path.parent().context("configuration path has no parent")?;
    let temporary = parent.join(format!(".config-{}.tmp", Uuid::new_v4()));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .with_context(|| format!("could not create temporary config {}", temporary.display()))?;
    if let Err(error) = file.write_all(contents).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&temporary);
        return Err(error).context("could not write the configuration template");
    }
    drop(file);
    if let Err(error) = fs::hard_link(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            bail!("settings file already exists: {}", path.display());
        }
        return Err(error).with_context(|| format!("could not publish config {}", path.display()));
    }
    let _ = fs::remove_file(temporary);
    Ok(())
}

fn toml_quote(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
}

const fn default_connect_timeout() -> u64 {
    10
}
const fn default_request_timeout() -> u64 {
    30
}
const fn default_progress_interval() -> u64 {
    15
}
const fn default_shutdown_drain() -> u64 {
    20
}

#[cfg(test)]
mod tests {
    use super::{
        AppConfig, AppServerConfig, BehaviorConfig, DiscordConfig, atomic_create_new, data_dir_from,
    };
    use std::ffi::OsStr;
    use std::fs;
    use std::path::PathBuf;
    use uuid::Uuid;

    #[test]
    fn configuration_template_never_overwrites_existing_settings() {
        let root = std::env::temp_dir().join(format!("discodex-config-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create temporary central data directory");
        let path = root.join("config.toml");

        atomic_create_new(&path, b"token = 'existing'\n").expect("create first config");
        assert!(atomic_create_new(&path, b"token = 'replacement'\n").is_err());
        assert_eq!(
            fs::read(&path).expect("read config after duplicate init"),
            b"token = 'existing'\n"
        );

        fs::remove_dir_all(root).expect("remove temporary data directory");
    }

    #[test]
    fn windows_data_uses_local_app_data_and_never_the_current_directory() {
        assert_eq!(
            data_dir_from(
                Some(OsStr::new("C:\\Users\\tester\\AppData\\Local")),
                None,
                None,
                true
            )
            .expect("resolve Windows data directory"),
            PathBuf::from("C:\\Users\\tester\\AppData\\Local\\discodex")
        );
        assert!(data_dir_from(None, None, None, true).is_err());
    }

    #[test]
    fn schema_three_requires_an_absolute_default_project_root() {
        let root = std::env::temp_dir().join(format!("discodex-schema-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create test directory");
        let path = root.join("config.toml");
        let base = format!(
            "schema_version=3\ndefault_project_root={}\n[app_server]\n",
            super::toml_quote(&root.to_string_lossy())
        );
        fs::write(&path, &base).expect("write valid config");
        let config = AppConfig::load_from(&path).expect("load schema 3 config");
        assert!(config.resolved_with_data_dir(&root.join("central")).is_ok());

        fs::write(
            &path,
            "schema_version=3\ndefault_project_root='relative'\n[app_server]\n",
        )
        .expect("write invalid config");
        assert!(AppConfig::load_from(&path).is_err());
        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn constructors_remain_explicit_for_serialization_tests() {
        let config = AppConfig {
            schema_version: super::SCHEMA_VERSION,
            default_project_root: "C:\\synthetic-project".into(),
            discord: DiscordConfig::default(),
            app_server: AppServerConfig {
                codex_executable: String::new(),
                codex_home: String::new(),
                socket_path: String::new(),
                model: String::new(),
                reasoning_effort: String::new(),
                connect_timeout_seconds: 10,
                request_timeout_seconds: 30,
            },
            behavior: BehaviorConfig::default(),
        };
        assert!(toml::to_string(&config).is_ok());
    }
}
