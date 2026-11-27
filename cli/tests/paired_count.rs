use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct ConfigDirectory(PathBuf);

impl Drop for ConfigDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn count(config_home: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_localsend-cli"))
        .arg("paired-count")
        .env("XDG_CONFIG_HOME", config_home)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("LOCALSEND_ALIAS")
        .env_remove("LOCALSEND_PORT")
        .env_remove("LOCALSEND_DESTINATION")
        .output()
        .unwrap()
}

#[test]
fn paired_count_is_read_only_and_distinguishes_empty_valid_and_invalid_profiles() {
    let directory = ConfigDirectory(
        std::env::temp_dir().join(format!("localsend-paired-count-{}", uuid::Uuid::new_v4())),
    );

    let missing = count(&directory.0);
    assert!(missing.status.success());
    assert_eq!(missing.stdout, b"0\n");
    assert!(
        !directory.0.exists(),
        "Counting must not initialize a profile"
    );

    let profile = directory.0.join("localsend-cli");
    std::fs::create_dir_all(&profile).unwrap();
    let trust_file = profile.join("paired-v2.json");
    let empty = r#"{"version":1,"devices":{}}"#;
    std::fs::write(&trust_file, empty).unwrap();
    let result = count(&directory.0);
    assert!(result.status.success());
    assert_eq!(result.stdout, b"0\n");
    assert_eq!(std::fs::read_to_string(&trust_file).unwrap(), empty);
    assert!(!profile.join("identity.pem").exists());
    assert!(!profile.join("config.toml").exists());

    let populated = serde_json::json!({
        "version": 1,
        "devices": {
            "A".repeat(64): { "alias": "Phone", "channels": [] }
        }
    });
    std::fs::write(&trust_file, populated.to_string()).unwrap();
    let result = count(&directory.0);
    assert!(result.status.success());
    assert_eq!(result.stdout, b"1\n");

    std::fs::write(&trust_file, "invalid JSON").unwrap();
    let invalid = count(&directory.0);
    assert!(!invalid.status.success());
    assert!(invalid.stdout.is_empty());
    assert_eq!(
        std::fs::read_to_string(&trust_file).unwrap(),
        "invalid JSON"
    );
    assert!(!profile.join("identity.pem").exists());
}
