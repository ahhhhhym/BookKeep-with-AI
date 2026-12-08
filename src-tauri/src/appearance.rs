use crate::envelope::AppError;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use uuid::Uuid;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeSource {
    #[default]
    System,
    Light,
    Dark,
}

pub fn load_appearance(shell_dir: &Path) -> ThemeSource {
    fs::read(shell_dir.join("appearance.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn save_appearance(shell_dir: &Path, source: ThemeSource) -> Result<ThemeSource, AppError> {
    let storage_unavailable = |_| AppError::new("STORAGE_UNAVAILABLE");
    fs::create_dir_all(shell_dir).map_err(storage_unavailable)?;

    let target = shell_dir.join("appearance.json");
    let temp = shell_dir.join(format!("appearance.json.{}.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(storage_unavailable)?;
    let result = (|| -> io::Result<()> {
        serde_json::to_writer(&mut file, &source)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, target)
    })();

    if let Err(error) = result {
        let _ = fs::remove_file(temp);
        return Err(storage_unavailable(error));
    }
    Ok(source)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    pub(crate) struct TestDir(pub PathBuf);

    impl TestDir {
        pub(crate) fn new() -> Self {
            let path = std::env::temp_dir().join(format!("bookkeepai-test-{}", Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn absent_or_invalid_preference_defaults_to_system() {
        let dir = TestDir::new();
        assert_eq!(load_appearance(&dir.0), ThemeSource::System);
        for invalid in ["invalid JSON", r#""DARK""#, "{}"] {
            fs::write(dir.0.join("appearance.json"), invalid).unwrap();
            assert_eq!(load_appearance(&dir.0), ThemeSource::System);
        }
    }

    #[test]
    fn saves_and_replaces_the_file_without_leaving_temporary_files() {
        let dir = TestDir::new();
        let shell = dir.0.join("shell");
        for source in [ThemeSource::Dark, ThemeSource::Light, ThemeSource::System] {
            assert_eq!(save_appearance(&shell, source).unwrap(), source);
            assert_eq!(load_appearance(&shell), source);
            assert_eq!(fs::read_dir(&shell).unwrap().count(), 1);
        }
        assert_eq!(
            fs::read_to_string(shell.join("appearance.json")).unwrap(),
            r#""system""#
        );
    }

    #[test]
    fn failed_rename_cleans_up_and_returns_only_safe_error() {
        let dir = TestDir::new();
        fs::create_dir(dir.0.join("appearance.json")).unwrap();
        let error = save_appearance(&dir.0, ThemeSource::Dark)
            .unwrap_err()
            .to_payload();
        assert_eq!(error.code, "STORAGE_UNAVAILABLE");
        assert!(error.details.is_empty());
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }
}
