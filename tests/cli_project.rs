use std::fs;
use std::path::Path;
use std::process::Command;
use uuid::Uuid;

#[test]
fn init_writes_only_to_central_data_dir_independent_of_working_directory() {
    let root = std::env::temp_dir().join(format!("discodex-cli-project-{}", Uuid::new_v4()));
    let data_dir = root.join("local-app-data");
    let project = root.join("selected-project");
    let other_working_directory = root.join("other-working-directory");
    fs::create_dir_all(&project).expect("create selected project");
    fs::create_dir_all(&other_working_directory).expect("create other working directory");

    let output = Command::new(env!("CARGO_BIN_EXE_discodex"))
        .args(["init", "--default-project-root"])
        .arg(&project)
        .env("LOCALAPPDATA", &data_dir)
        .current_dir(&other_working_directory)
        .output()
        .expect("run discodex from another working directory");
    assert!(
        output.status.success(),
        "discodex init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let config = data_dir.join("discodex/config.toml");
    assert!(config.is_file());
    let text = fs::read_to_string(config).expect("read central config");
    assert!(text.contains("schema_version = 3"));
    let settings: toml::Value = toml::from_str(&text).expect("parse central config");
    let configured_root = settings["default_project_root"]
        .as_str()
        .expect("absolute default project root");
    assert!(
        comparable_path(Path::new(configured_root))
            == comparable_path(&project.canonicalize().unwrap()),
        "configured project root should match the selected directory"
    );
    assert!(!project.join(".discodex").exists());
    assert!(!other_working_directory.join(".discodex").exists());

    fs::remove_dir_all(root).expect("remove temporary projects");
}

fn comparable_path(path: &Path) -> String {
    let value = path.to_string_lossy();
    value
        .strip_prefix(r"\\?\")
        .unwrap_or(&value)
        .replace('/', "\\")
        .to_ascii_lowercase()
}
