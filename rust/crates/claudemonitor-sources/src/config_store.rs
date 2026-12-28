//! Single-writer TOML configuration store (`%APPDATA%\claudemonitor\config.toml`).

use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use claudemonitor_core::config::{Config, DEFAULT_TOML};
use toml_edit::{DocumentMut, Item, Table, TableLike, Value};

/// Errors returned while persisting configuration to disk.
#[derive(Debug, thiserror::Error)]
pub enum ConfigStoreError {
    #[error("failed to serialize config to TOML: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("failed to build the config document: {0}")]
    Document(#[from] toml_edit::TomlError),
    #[error("config.toml cannot be read, so it was not overwritten: {0}")]
    Unreadable(#[source] std::io::Error),
    #[error("I/O error writing config: {0}")]
    Io(#[from] std::io::Error),
}

/// Return `%APPDATA%\claudemonitor` (or a local fallback when `APPDATA` is unset).
pub fn app_data_dir() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(crate::claude::user_home_dir)
        .join("claudemonitor")
}

/// Return the default configuration path `%APPDATA%\claudemonitor\config.toml`.
pub fn default_config_path() -> PathBuf {
    app_data_dir().join("config.toml")
}

/// Return the sibling of `path` that keeps a file this app could not parse (`config.toml.bad`).
fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bad");
    path.with_file_name(name)
}

/// Return the document a save must edit: the user's own file, or the commented defaults.
///
/// A file that cannot be read is an error. A file that cannot be parsed is backed up first.
fn document_to_edit(path: &Path) -> Result<DocumentMut, ConfigStoreError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(DEFAULT_TOML.parse()?),
        Err(err) => return Err(ConfigStoreError::Unreadable(err)),
    };
    if let Ok(text) = std::str::from_utf8(&bytes)
        && let Ok(document) = text.parse()
    {
        return Ok(document);
    }

    let backup = backup_path(path);
    fs::write(&backup, &bytes)?;
    tracing::warn!(backup = %backup.display(), "config.toml is not valid TOML - saved a copy");
    Ok(DEFAULT_TOML.parse()?)
}

/// Write every setting of `config` into `document`, leaving all that it does not know.
fn apply_config(document: &mut DocumentMut, config: &Config) -> Result<(), ConfigStoreError> {
    // Taken from the serialized config, so a setting added to `Config` is never forgotten here.
    let settings: DocumentMut = toml::to_string(config)?.parse()?;
    for (section, values) in settings.iter() {
        let Some(values) = values.as_table() else {
            continue;
        };
        let table = section_table(document, section);
        for (key, item) in values.iter() {
            if let Some(value) = item.as_value() {
                set_value(table, key, simplest_number(value));
            }
        }
    }
    Ok(())
}

/// Return the table of `section`, creating it or replacing something that is not a table.
fn section_table<'a>(document: &'a mut DocumentMut, section: &str) -> &'a mut dyn TableLike {
    let item = document.entry(section).or_insert(Item::None);
    if !item.is_table_like() {
        *item = Item::Table(Table::new());
    }
    item.as_table_like_mut().expect("made a table above")
}

/// Set one value, keeping its comments, and its spelling when it did not change.
fn set_value(table: &mut dyn TableLike, key: &str, mut value: Value) {
    match table.get_mut(key).and_then(Item::as_value_mut) {
        Some(existing) if same_value(existing, &value) => {}
        Some(existing) => {
            *value.decor_mut() = existing.decor().clone();
            *existing = value;
        }
        None => {
            table.insert(key, Item::Value(value));
        }
    }
}

/// Write a whole number without a fraction (`50`, not `50.0`), as the seeded file does.
fn simplest_number(value: &Value) -> Value {
    match value.as_float() {
        Some(number) if number.fract() == 0.0 && number.abs() < 1e15 => Value::from(number as i64),
        _ => value.clone(),
    }
}

/// Return true when two values mean the same setting, however they are written.
fn same_value(left: &Value, right: &Value) -> bool {
    let number = |value: &Value| {
        value
            .as_float()
            .or_else(|| value.as_integer().map(|whole| whole as f64))
    };
    match (left, right) {
        (Value::String(a), Value::String(b)) => a.value() == b.value(),
        (Value::Boolean(a), Value::Boolean(b)) => a.value() == b.value(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b.iter()).all(|(a, b)| same_value(a, b))
        }
        _ => number(left).is_some_and(|value| Some(value) == number(right)),
    }
}

/// Write `contents` to a sibling `.tmp` file, sync it, and atomically replace `path`.
fn write_text_atomically(path: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("config.toml");
    let tmp_path = path.with_file_name(format!("{file_name}.tmp"));

    {
        let mut file = File::create(&tmp_path)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Single-writer store that seeds, loads leniently, and saves `config.toml` atomically.
pub struct ConfigStore {
    path: PathBuf,
    write_lock: Mutex<()>,
}

impl Default for ConfigStore {
    fn default() -> Self {
        Self::new(default_config_path())
    }
}

impl ConfigStore {
    /// Create a store targeting `path`.
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            write_lock: Mutex::new(()),
        }
    }

    /// Return the configured `config.toml` path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load `config.toml`, seeding `DEFAULT_TOML` on first run and falling back leniently if corrupt.
    ///
    /// Only a missing file is written. One that cannot be read is left as it is.
    pub fn load_or_seed(&self) -> Config {
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        match fs::read_to_string(&self.path) {
            Ok(text) => Config::from_toml_lenient(&text),
            Err(err) if err.kind() == ErrorKind::NotFound => self.seed(),
            Err(err) => {
                tracing::warn!(
                    path = %self.path.display(),
                    error = %err,
                    "unable to read config.toml — using defaults"
                );
                Config::default()
            }
        }
    }

    /// Write the commented default file and return the config it holds.
    fn seed(&self) -> Config {
        if let Err(err) = write_text_atomically(&self.path, DEFAULT_TOML) {
            tracing::warn!(
                path = %self.path.display(),
                error = %err,
                "unable to seed default config.toml — using in-memory defaults"
            );
        }
        Config::from_toml_lenient(DEFAULT_TOML)
    }

    /// Persist `config` into the existing file, keeping its comments and unknown keys.
    ///
    /// The write is atomic. A file that exists but cannot be read is not overwritten.
    pub fn save(&self, config: &Config) -> Result<(), ConfigStoreError> {
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut document = document_to_edit(&self.path)?;
        apply_config(&mut document, config)?;
        write_text_atomically(&self.path, &document.to_string())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use claudemonitor_core::models::EffortLevel;
    use std::sync::Arc;
    use std::thread;
    use tempfile::tempdir;

    /// Apply one value to the only key of a one-line document and return the new line.
    fn set_in(line: &str, value: Value) -> String {
        let mut document: DocumentMut = line.parse().unwrap();
        set_value(document.as_table_mut(), "key", value);
        document.to_string()
    }

    #[test]
    fn set_value_keeps_spelling_when_equal_and_comments_when_changed() {
        assert_eq!(
            set_in("key = 1_000 # c\n", 1000.into()),
            "key = 1_000 # c\n"
        );
        assert_eq!(set_in("key = 50.0\n", 50.into()), "key = 50.0\n");
        assert_eq!(set_in("key = 'a' # c\n", "a".into()), "key = 'a' # c\n");
        assert_eq!(set_in("key = 'a' # c\n", "b".into()), "key = \"b\" # c\n");
        assert_eq!(set_in("key = true\n", false.into()), "key = false\n");
        assert_eq!(set_in("key = \"soon\" # c\n", 60.into()), "key = 60 # c\n");
        assert_eq!(set_in("[key]\na = 1\n", 60.into()), "key = 60\n");
    }

    #[test]
    fn same_value_compares_meaning_and_type() {
        let value = |text: &str| -> Value { text.parse().unwrap() };
        assert!(same_value(&value("[50, 30]"), &value("[ 50,30 ]")));
        assert!(!same_value(&value("[50, 30]"), &value("[50]")));
        assert!(!same_value(&value("\"1\""), &value("1")));
        assert!(!same_value(&value("\"a\""), &value("\"b\"")));
    }

    #[test]
    fn simplest_number_drops_only_an_empty_fraction() {
        assert_eq!(simplest_number(&Value::from(50.0)).to_string(), "50");
        assert_eq!(simplest_number(&Value::from(12.5)).to_string(), "12.5");
        assert_eq!(simplest_number(&Value::from("x")).as_str(), Some("x"));
    }

    #[test]
    fn a_failed_backup_stops_the_save() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        fs::write(&path, "[broken").unwrap();
        // A folder with the backup's name makes the copy fail.
        fs::create_dir(backup_path(&path)).unwrap();

        assert!(
            ConfigStore::new(path.clone())
                .save(&Config::default())
                .is_err()
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "[broken");
    }

    #[test]
    fn load_or_seed_creates_default_config_on_first_run() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("claudemonitor").join("config.toml");
        let store = ConfigStore::new(path.clone());

        assert!(!path.exists());
        let cfg = store.load_or_seed();

        assert!(path.exists());
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# ClaudeMonitor config"));
        assert_eq!(cfg.polling.interval_seconds, 60);
        assert!(cfg.claude.enabled);
        assert!(!cfg.codex.enabled);
    }

    #[test]
    fn load_or_seed_falls_back_leniently_on_corrupt_or_partially_invalid_toml() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let store = ConfigStore::new(path.clone());

        fs::write(&path, "[polling\ninterval_seconds = ??\n").unwrap();
        let corrupt = store.load_or_seed();
        assert_eq!(corrupt, Config::default());

        fs::write(
            &path,
            "[polling]\ninterval_seconds = \"soon\"\n\n[taskbar]\nenabled = false\n",
        )
        .unwrap();
        let partial = store.load_or_seed();
        assert_eq!(partial.polling.interval_seconds, 60);
        assert!(!partial.taskbar.enabled);
    }

    #[test]
    fn save_writes_atomically_and_round_trips_all_fields() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("nested").join("config.toml");
        let store = ConfigStore::new(path.clone());

        let mut cfg = Config::default();
        cfg.polling.interval_seconds = 120;
        cfg.thresholds.amber_below = 40.0;
        cfg.thresholds.red_below = 15.0;
        cfg.taskbar.enabled = false;
        cfg.claude.model = "sonnet".to_string();
        cfg.codex.enabled = true;
        cfg.codex.effort = EffortLevel::High;

        store.save(&cfg).unwrap();

        assert!(!path.with_file_name("config.toml.tmp").exists());

        let reloaded = store.load_or_seed();
        assert_eq!(reloaded, cfg);
    }

    #[test]
    fn concurrent_saves_remain_serialized_and_produce_valid_toml() {
        let tmp = tempdir().unwrap();
        let store = Arc::new(ConfigStore::new(tmp.path().join("config.toml")));

        let mut handles = Vec::new();
        for i in 0..8u64 {
            let s = Arc::clone(&store);
            handles.push(thread::spawn(move || {
                let mut cfg = Config::default();
                cfg.polling.interval_seconds = 30 + i * 10;
                s.save(&cfg).unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let final_cfg = store.load_or_seed();
        assert!((30..=100).contains(&final_cfg.polling.interval_seconds));
    }

    #[test]
    fn load_or_seed_honors_legacy_session_refresh_defaults() {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        fs::write(
            &path,
            "[session_refresh]\nenabled = false\ncooldown_seconds = 180\n\n[codex]\nwake_session = true\n",
        )
        .unwrap();

        let cfg = ConfigStore::new(path).load_or_seed();
        assert!(!cfg.claude.renew_token);
        assert!(!cfg.claude.wake_session);
        assert_eq!(cfg.claude.cooldown_seconds, 180);
        assert!(!cfg.codex.renew_token);
        assert!(cfg.codex.wake_session);
        assert_eq!(cfg.codex.cooldown_seconds, 180);
    }
}
