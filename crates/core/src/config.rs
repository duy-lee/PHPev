//! `config.toml` model and atomic persistence.
//!
//! Only the daemon writes this file at runtime; `phpev setup`
//! writes the initial file once, before any daemon exists.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Allowed range and default of `php_workers`.
pub const PHP_WORKERS_MIN: u16 = 1;
pub const PHP_WORKERS_MAX: u16 = 128;
pub const PHP_WORKERS_DEFAULT: u16 = 16;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Default PHP version (e.g. `"8.4"`) when no project-specific one applies.
    pub php: Option<String>,
    /// Default Composer version (e.g. `"2.8"`) for sites that do not pick one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub composer: Option<String>,
    /// Active MariaDB major version (e.g. `"11.4"`).
    pub mariadb: Option<String>,
    /// TLD of the sites.
    pub tld: String,
    /// Most php-cgi workers of one PHP version, i.e. PHP requests that run at
    /// the same time; read it through [`Config::php_workers`]. Any integer, so
    /// a hand-edited `-1` or `100000` is brought into range instead of making
    /// the whole file unreadable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub php_workers: Option<i64>,
    pub ports: Ports,
    /// Linked sites.
    pub sites: Vec<Site>,
    /// Set once `phpev doctor --defender-exclude` succeeded. Non-admin users
    /// cannot read Defender's exclusion list, so PHPev remembers it here.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub defender_excluded: bool,
    /// Show the notification-area icon (on unless turned off).
    #[serde(skip_serializing_if = "is_true")]
    pub tray: bool,
    /// Project folders PHPev excluded from Defender scanning that are not
    /// linked sites (those carry `Site::defender_excluded`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub defender_excluded_dirs: Vec<PathBuf>,
    /// Dashboard choices.
    #[serde(skip_serializing_if = "Ui::is_default")]
    pub ui: Ui,
}

fn is_true(b: &bool) -> bool {
    *b
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ui {
    /// The code editor "Open in editor" uses (`vscode`, `phpstorm`, …), once chosen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub editor: Option<String>,
    /// `light` or `dark`; the Windows setting when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    /// Look for a newer PHPev release once a day (on unless turned off).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_updates: Option<bool>,
    /// `en` or `vi`; the Windows display language when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

impl Ui {
    pub fn check_updates(&self) -> bool {
        self.check_updates != Some(false)
    }

    fn is_default(&self) -> bool {
        *self == Ui::default()
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy()
        .trim_end_matches('\\')
        .eq_ignore_ascii_case(b.to_string_lossy().trim_end_matches('\\'))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ports {
    pub http: u16,
    pub https: u16,
    pub mariadb: u16,
    /// Dashboard on 127.0.0.1.
    pub dashboard: u16,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Site {
    pub name: String,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub php: Option<String>,
    /// Composer version the `composer` shim runs for this site (`2.8` or
    /// `2.8.12`); the default Composer when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composer: Option<String>,
    #[serde(default)]
    pub secure: bool,
    /// Databases of PHPev's MariaDB added to the site by hand, besides the ones
    /// its `.env` names (the dashboard's Database tab). Lower case, no repeats.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<String>,
    /// Databases its `.env` names that were taken off the Database tab (the file
    /// itself is not touched). Lower case, no repeats.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden_databases: Vec<String>,
    /// Folder of the project that is served, relative to it (`public`, `.` for the project
    /// folder itself); picked by PHPev when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docroot: Option<String>,
    /// A Microsoft Defender exclusion was added for this folder by
    /// `phpev import` (non-admin users cannot read the exclusion list).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub defender_excluded: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            php: None,
            composer: None,
            mariadb: None,
            tld: "localhost".into(),
            php_workers: None,
            ports: Ports::default(),
            sites: Vec::new(),
            defender_excluded: false,
            tray: true,
            defender_excluded_dirs: Vec::new(),
            ui: Ui::default(),
        }
    }
}

impl Default for Ports {
    fn default() -> Self {
        Self {
            http: 80,
            https: 443,
            mariadb: 3306,
            dashboard: 7600,
        }
    }
}

impl Config {
    /// The most php-cgi workers per PHP version: `php_workers` (the default
    /// when unset), a hand-edited value outside the allowed range brought into it.
    pub fn php_workers(&self) -> u16 {
        self.php_workers.map_or(PHP_WORKERS_DEFAULT, |n| {
            // In range after the clamp, so the cast cannot truncate.
            n.clamp(PHP_WORKERS_MIN.into(), PHP_WORKERS_MAX.into()) as u16
        })
    }

    /// True if PHPev added a Defender exclusion for project folder `dir`.
    pub fn is_defender_excluded(&self, dir: &Path) -> bool {
        self.sites
            .iter()
            .any(|s| s.defender_excluded && same_path(&s.path, dir))
            || self.defender_excluded_dirs.iter().any(|d| same_path(d, dir))
    }

    /// Remembers a Defender exclusion added for project folder `dir`.
    pub fn mark_defender_excluded(&mut self, dir: &Path) {
        match self.sites.iter_mut().find(|s| same_path(&s.path, dir)) {
            Some(site) => site.defender_excluded = true,
            None if !self.defender_excluded_dirs.iter().any(|d| same_path(d, dir)) => {
                self.defender_excluded_dirs.push(dir.to_owned())
            }
            None => {}
        }
    }

    /// Loads the config; a missing file yields the defaults.
    pub fn load(path: &Path) -> io::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", path.display()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    /// Writes the config atomically (write `<file>.tmp`, then rename over the
    /// original) and refreshes the shims' cache next to it.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let text = toml::to_string_pretty(self).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        write_atomic(path, text.as_bytes())?;
        crate::shim::write_cache(path, self)
    }
}

/// Name of the cross-process lock every config.toml writer holds.
const LOCK_NAME: &str = "PHPev.Config";

/// Load → modify → save under the cross-process config lock, so the daemon and
/// a CLI running while the daemon is down never overwrite each other (§10).
pub fn update<T>(path: &Path, f: impl FnOnce(&mut Config) -> T) -> io::Result<T> {
    let _guard = crate::winsync::lock(LOCK_NAME, std::time::Duration::from_secs(10))?;
    let mut config = Config::load(path)?;
    let out = f(&mut config);
    config.save(path)?;
    Ok(out)
}

/// Replaces `path` with `data` so readers never observe a half-written file.
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, data)?;
    // std::fs::rename uses MoveFileExW(MOVEFILE_REPLACE_EXISTING) on Windows.
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_gives_defaults() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn partial_ports_keep_other_defaults() {
        let cfg: Config = toml::from_str("[ports]\nhttp = 8080\n").unwrap();
        assert_eq!(
            cfg.ports,
            Ports {
                http: 8080,
                ..Ports::default()
            }
        );
    }

    #[test]
    fn round_trip() {
        let cfg = Config {
            php: Some("8.4".into()),
            sites: vec![Site {
                name: "blog".into(),
                path: r"C:\code\blog".into(),
                php: None,
                composer: Some("2.8".into()),
                secure: true,
                databases: Vec::new(),
                hidden_databases: Vec::new(),
                docroot: None,
                defender_excluded: false,
            }],
            ..Config::default()
        };
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), cfg);
    }

    #[test]
    fn php_workers_default_when_unset() {
        let cfg: Config = toml::from_str("php = \"7.4\"\n").unwrap();
        assert_eq!(cfg.php_workers, None);
        assert_eq!(cfg.php_workers(), PHP_WORKERS_DEFAULT);
    }

    #[test]
    fn php_workers_out_of_range_is_clamped() {
        let at = |n| Config {
            php_workers: Some(n),
            ..Config::default()
        };
        assert_eq!(at(-1).php_workers(), PHP_WORKERS_MIN);
        assert_eq!(at(0).php_workers(), PHP_WORKERS_MIN);
        assert_eq!(at(1).php_workers(), 1);
        assert_eq!(at(40).php_workers(), 40);
        assert_eq!(at(PHP_WORKERS_MAX.into()).php_workers(), PHP_WORKERS_MAX);
        assert_eq!(at(5000).php_workers(), PHP_WORKERS_MAX);
        assert_eq!(at(100_000).php_workers(), PHP_WORKERS_MAX);
    }

    #[test]
    fn php_workers_out_of_range_still_loads() {
        for text in ["php_workers = -1\n", "php_workers = 100000\n"] {
            let cfg: Config = toml::from_str(text).unwrap();
            assert!(cfg.php_workers.is_some(), "{text}");
        }
    }

    #[test]
    fn php_workers_omitted_when_unset() {
        let text = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(!text.contains("php_workers"), "{text}");
    }

    #[test]
    fn php_workers_round_trip() {
        let cfg = Config {
            php: Some("7.4".into()),
            php_workers: Some(32),
            ..Config::default()
        };
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(text.contains("php_workers = 32"), "{text}");
        assert_eq!(toml::from_str::<Config>(&text).unwrap(), cfg);
    }

    #[test]
    fn save_then_load() {
        let dir = std::env::temp_dir().join(format!("phpev-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("config.toml");
        let cfg = Config {
            mariadb: Some("11.4".into()),
            ..Config::default()
        };
        cfg.save(&file).unwrap();
        cfg.save(&file).unwrap(); // overwriting an existing file must work too
        assert_eq!(Config::load(&file).unwrap(), cfg);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
