use std::path::{Component, Path, PathBuf};

pub const STORAGE_ROOT_NAME: &str = "BookKeepAI";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageLayout {
    pub root: PathBuf,
    pub data: PathBuf,
    pub secrets: PathBuf,
    pub backups: PathBuf,
    pub logs: PathBuf,
    pub temp: PathBuf,
    pub shell: PathBuf,
}

impl StorageLayout {
    pub(crate) fn at(root: PathBuf) -> Self {
        Self {
            data: root.join("data"),
            secrets: root.join("secrets"),
            backups: root.join("backups"),
            logs: root.join("logs"),
            temp: root.join("temp"),
            shell: root.join("shell"),
            root,
        }
    }
}

pub fn is_unc_or_device_path(target: &str) -> bool {
    matches!(target.as_bytes(), [b'\\' | b'/', b'\\' | b'/', ..])
}

pub fn resolve_storage_layout_from_value(
    local_app_data: Option<&str>,
) -> Result<StorageLayout, &'static str> {
    let value = local_app_data
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or("LOCALAPPDATA_UNSET")?;
    if is_unc_or_device_path(value) {
        return Err("LOCALAPPDATA_UNC_OR_DEVICE");
    }

    let directory = Path::new(value);
    // On Windows, both the drive prefix and root are needed for is_absolute().
    if !directory.is_absolute() {
        return Err("LOCALAPPDATA_NOT_ABSOLUTE");
    }

    let mut normalized = PathBuf::new();
    for component in directory.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            part => normalized.push(part.as_os_str()),
        }
    }
    let root = normalized.join(STORAGE_ROOT_NAME);
    if !root.is_absolute() || !root.starts_with(&normalized) {
        return Err("ROOT_OUTSIDE_LOCALAPPDATA");
    }
    Ok(StorageLayout::at(root))
}

pub fn resolve_storage_layout() -> Result<StorageLayout, &'static str> {
    let value = std::env::var("LOCALAPPDATA").ok();
    resolve_storage_layout_from_value(value.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn resolves_drive_qualified_windows_paths() {
        let layout =
            resolve_storage_layout_from_value(Some(r"  C:\Users\local\..\AppData  ")).unwrap();
        assert_eq!(layout.root, Path::new(r"C:\Users\AppData\BookKeepAI"));
        for (path, subdir) in [
            (layout.data, "data"),
            (layout.secrets, "secrets"),
            (layout.backups, "backups"),
            (layout.logs, "logs"),
            (layout.temp, "temp"),
            (layout.shell, "shell"),
        ] {
            assert_eq!(path, layout.root.join(subdir));
        }
        assert_eq!(
            resolve_storage_layout_from_value(Some(r"D:/Local"))
                .unwrap()
                .root,
            Path::new(r"D:\Local\BookKeepAI")
        );
    }

    #[test]
    fn rejects_unset_relative_network_and_device_paths() {
        for unset in [None, Some(""), Some(" \t ")] {
            assert_eq!(
                resolve_storage_layout_from_value(unset),
                Err("LOCALAPPDATA_UNSET")
            );
        }
        for relative in [r"relative\path", r"\foo", r"C:foo", "C:"] {
            assert_eq!(
                resolve_storage_layout_from_value(Some(relative)),
                Err("LOCALAPPDATA_NOT_ABSOLUTE")
            );
        }
        for network in [
            r"\\server\share",
            r"\\?\C:\Local",
            r"\\.\pipe\service",
            "//server/share",
            r"\/server/share",
            r"/\server/share",
        ] {
            assert_eq!(
                resolve_storage_layout_from_value(Some(network)),
                Err("LOCALAPPDATA_UNC_OR_DEVICE")
            );
        }
    }
}
