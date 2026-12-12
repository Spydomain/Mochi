//! Native settings persistence. The old WebView and the preview can both
//! run: saving never writes, copies secrets from, or renames the old file.

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use rustix::{
    fs::{FlockOperation, OFlags, flock},
    process::geteuid,
};
use serde_json::{Map, Value, json};

use crate::preferences::{Preferences, read_legacy};

const MAX_BYTES: u64 = 64 * 1024;
const KEYS: &[&str] = &[
    "openOnHover",
    "showKeepAwakeInNotch",
    "mainPill",
    "activeIntegrations",
    "language",
    "airdropName",
    "airdropDirectory",
    "islandX",
    "islandY",
];
pub const MAIN_CHOICES: [(&str, &str); 4] = [
    ("integration_claude", "VS Code"),
    ("agent_cursor", "Cursor"),
    ("agent_antigravity", "Antigravity"),
    ("agent_codex", "Codex"),
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Edit {
    Hover(bool),
    ShowKeepAwake(bool),
    Main(String),
    Language(String),
    AirDrop { name: String, directory: String },
    ResetPosition,
}

pub struct Store {
    root: PathBuf,
    legacy: PathBuf,
}

#[derive(Debug, Eq, PartialEq)]
struct FileRevision(u64, u64, u64, i64, i64);

#[derive(Debug, Eq, PartialEq)]
pub struct Revision([Option<FileRevision>; 2]);

impl Store {
    pub fn for_user() -> Option<Self> {
        Self::in_config(Preferences::config_home()?).ok()
    }

    pub fn in_config(config: PathBuf) -> io::Result<Self> {
        if !config.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected an absolute config path",
            ));
        }
        Ok(Self {
            root: config.join("mochi-native"),
            legacy: config.join("mochi/settings.json"),
        })
    }

    fn path(&self) -> PathBuf {
        self.root.join("settings.json")
    }

    pub fn revision(&self) -> Revision {
        let stat = |path: &Path| {
            path.symlink_metadata()
                .ok()
                .map(|m| FileRevision(m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec()))
        };
        Revision([stat(&self.legacy), stat(&self.path())])
    }

    pub fn load(&self) -> Preferences {
        self.overlay(&self.overrides().unwrap_or_default())
    }

    fn overlay(&self, overrides: &Map<String, Value>) -> Preferences {
        let mut value = read_legacy(&self.legacy)
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        for (key, setting) in overrides {
            if KEYS.contains(&key.as_str()) {
                value[key] = setting.clone();
            }
        }
        Preferences::from_value(&value)
    }

    fn overrides(&self) -> io::Result<Map<String, Value>> {
        let file = match open_private(&self.path(), false) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Map::new()),
            result => result?,
        };
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Native settings are too large",
            ));
        }
        serde_json::from_slice(&bytes).map_err(Into::into)
    }

    pub fn edit(&self, edit: Edit) -> Result<Preferences, String> {
        // Validate before creating any files. Inputs never start a receiver.
        let fields = match edit {
            Edit::Hover(enabled) => BTreeMap::from([("openOnHover", json!(enabled))]),
            Edit::ShowKeepAwake(visible) => {
                BTreeMap::from([("showKeepAwakeInNotch", json!(visible))])
            }
            Edit::Main(id) if MAIN_CHOICES.iter().any(|entry| entry.0 == id) => {
                BTreeMap::from([("mainPill", json!(id))])
            }
            Edit::Language(lang)
                if lang.is_empty() || mochi_i18n::LANGUAGES.contains(&lang.as_str()) =>
            {
                BTreeMap::from([("language", json!(lang))])
            }
            Edit::AirDrop { name, directory } => {
                let (name, directory) = mochi_airdrop::preferences(&name, &directory)?;
                let directory = directory
                    .as_deref()
                    .map(|p| p.to_str())
                    .unwrap_or(Some(""))
                    .ok_or("Choose a save folder with a UTF-8 name.")?;
                BTreeMap::from([
                    ("airdropName", json!(name)),
                    ("airdropDirectory", json!(directory)),
                ])
            }
            Edit::ResetPosition => {
                BTreeMap::from([("islandX", Value::Null), ("islandY", Value::Null)])
            }
            _ => return Err("That setting is not supported by this build.".into()),
        };
        self.write(fields)
            .map_err(|e| format!("Could not save settings: {e}"))
    }

    fn write(&self, fields: BTreeMap<&str, Value>) -> io::Result<Preferences> {
        let base = self.root.parent().unwrap();
        fs::create_dir_all(base)?;
        match fs::DirBuilder::new().mode(0o700).create(&self.root) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let metadata = self.root.symlink_metadata()?;
        if !metadata.is_dir()
            || metadata.uid() != geteuid().as_raw()
            || metadata.mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Unsafe native settings directory",
            ));
        }
        let lock = open_private(&self.root.join("settings.lock"), true)?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        let mut overrides = self.overrides()?;
        overrides.extend(fields.into_iter().map(|(key, value)| (key.into(), value)));
        let bytes = serde_json::to_vec_pretty(&overrides)?;
        if bytes.len() as u64 + 1 > MAX_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Native settings are too large",
            ));
        }
        let mut pending = tempfile::NamedTempFile::new_in(&self.root)?;
        pending.write_all(&bytes)?;
        pending.write_all(b"\n")?;
        pending.as_file().sync_all()?;
        pending.persist(self.path()).map_err(|e| e.error)?;
        Ok(self.overlay(&overrides))
    }
}

fn open_private(path: &Path, append: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(!append)
        .append(append)
        .create(append)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unsafe native settings file",
        ));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_only_write_overrides_and_do_not_copy_legacy_secrets() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::in_config(temp.path().into()).unwrap();
        fs::create_dir_all(store.legacy.parent().unwrap()).unwrap();
        let old =
            br#"{"islandX":134,"openOnHover":true,"key":"not-for-the-preview","language":"fr"}"#;
        fs::write(&store.legacy, old).unwrap();
        let before = store.revision();
        assert!(store.load().open_on_hover);
        assert_eq!(store.load().x, Some(134));
        store.edit(Edit::Hover(false)).unwrap();
        store.edit(Edit::Language("ru".into())).unwrap();
        store.edit(Edit::ResetPosition).unwrap();
        assert_ne!(store.revision(), before);
        assert_eq!(fs::read(&store.legacy).unwrap(), old);
        let saved = fs::read_to_string(store.path()).unwrap();
        assert!(!saved.contains("not-for-the-preview"));
        let updated = store.load();
        assert!(!updated.open_on_hover);
        assert_eq!(updated.language, "ru");
        assert_eq!((updated.x, updated.y), (None, None));
    }

    #[test]
    fn the_awake_preference_only_controls_visibility() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::in_config(temp.path().into()).unwrap();
        assert!(store.load().show_keep_awake);
        fs::create_dir_all(store.legacy.parent().unwrap()).unwrap();
        let old = br#"{"showKeepAwakeInNotch":false,"keepAwake":true}"#;
        fs::write(&store.legacy, old).unwrap();
        assert!(!store.load().show_keep_awake);
        assert!(
            store
                .edit(Edit::ShowKeepAwake(true))
                .unwrap()
                .show_keep_awake
        );
        assert_eq!(fs::read(&store.legacy).unwrap(), old);
        let overrides = fs::read(store.path()).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&overrides).unwrap(),
            json!({"showKeepAwakeInNotch":true}),
        );
    }

    #[test]
    fn bad_inputs_and_symlinked_or_corrupt_native_storage_are_never_overwritten() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::in_config(temp.path().into()).unwrap();
        assert!(
            store
                .edit(Edit::AirDrop {
                    name: "Name".into(),
                    directory: "relative".into()
                })
                .is_err()
        );
        assert!(!store.root.exists());
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&store.root)
            .unwrap();
        let other = temp.path().join("different-settings.json");
        fs::write(&other, b"old settings").unwrap();
        std::os::unix::fs::symlink(&other, store.path()).unwrap();
        assert!(store.edit(Edit::Hover(true)).is_err());
        assert_eq!(fs::read(other).unwrap(), b"old settings");
        assert!(store.path().symlink_metadata().unwrap().is_symlink());
    }
}
