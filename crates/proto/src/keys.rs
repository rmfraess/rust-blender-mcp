//! API keys saved from Blender's MCP panel. The server reads them when no
//! environment variable or option gives one.

use serde::{Deserialize, Serialize};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedKeys {
    pub sketchfab: Option<String>,
    pub polypizza: Option<String>,
}

pub fn file() -> PathBuf {
    crate::app_dir().join("keys.json")
}

/// The keys in `path`; none when the file is missing or unreadable.
pub fn load(path: &Path) -> SavedKeys {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Writes the keys, readable by this user only.
pub fn save(path: &Path, keys: &SavedKeys) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let part = path.with_extension(format!("{}.part", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&part)?.write_all(&serde_json::to_vec(keys)?)?;
    std::fs::rename(&part, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_keys_come_back_and_a_missing_file_has_none() {
        let dir = std::env::temp_dir().join(format!("bmcp_keys_{}", std::process::id()));
        let path = dir.join("keys.json");
        assert!(load(&path).sketchfab.is_none());
        let keys = SavedKeys {
            sketchfab: Some("abc".into()),
            polypizza: None,
        };
        save(&path, &keys).unwrap();
        save(&path, &keys).unwrap();
        let back = load(&path);
        assert_eq!(back.sketchfab.as_deref(), Some("abc"));
        assert!(back.polypizza.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
