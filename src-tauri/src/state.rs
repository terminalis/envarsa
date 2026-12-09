//! Session state and boot-time resolution of the store location.
//!
//! Store path resolution order:
//!   1. `ENVARSO_STORE_PATH` env var (power users, tests)
//!   2. `store_path` in the app config file (set through Settings by
//!      earlier versions; Settings now only offers to move the store back)
//!   3. the default location: `Envarso Data/envarso.store` beside a
//!      downloaded build (the exe, or the AppImage file), otherwise
//!      `<app data dir>/envarso.store` (in the Flatpak, the sandbox's own
//!      data dir).

use crate::channel::{self, Channel};
use crate::store::{self, Opened, Snapshot, Store};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::Manager;

/// User preferences, persisted as `config.json` in the app config dir, or
/// in `Envarso Data` beside a downloaded build.
/// Regenerable (unlike the store), so reads are forgiving. Saved
/// atomically, as a whole struct — a partial write here once
/// clobbered settings that other code paths had set.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_path: Option<String>,
    /// Opt-in: Envarso never checks for updates unless this is true.
    #[serde(default)]
    pub auto_update_check: bool,
    /// Unix seconds of the last check attempt (manual or automatic),
    /// stamped before the request so failures can't retry-storm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_update_check: Option<i64>,
    /// Last successful check's result; only meaningful while it is
    /// newer than the running version (status_of re-filters it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_version: Option<String>,
    /// Keys this build doesn't know about survive load/save round-trips.
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

/// The folder a downloaded build keeps `config.json` and the store in.
const DATA_FOLDER: &str = "Envarso Data";
pub const STORE_FILE: &str = "envarso.store";

/// Envarsa's names for the data folder and the store file, which
/// `migrate_envarsa_data` moves to Envarso's.
const ENVARSA_DATA_FOLDER: &str = "Envarsa Data";
const ENVARSA_STORE_FILE: &str = "envarsa.store";

/// Where a downloaded build keeps its library: `Envarso Data` beside the
/// program, so the library travels with it. None for the Microsoft Store
/// and Flatpak builds and for dev builds, which keep the per-user folders.
pub fn portable_dir() -> Option<PathBuf> {
    let downloaded = !cfg!(debug_assertions) && channel::current() == Channel::Direct;
    portable_dir_with(
        downloaded,
        std::env::var_os("APPIMAGE").map(PathBuf::from),
        std::env::current_exe().ok(),
    )
}

/// An AppImage runs from a temporary mount, so its program is the
/// `.AppImage` file the runtime names in `APPIMAGE`, not the running exe.
fn portable_dir_with(
    downloaded: bool,
    appimage: Option<PathBuf>,
    exe: Option<PathBuf>,
) -> Option<PathBuf> {
    if !downloaded {
        return None;
    }
    let program = appimage.or(exe)?;
    Some(program.parent()?.join(DATA_FOLDER))
}

pub fn config_file_path(app: &tauri::AppHandle) -> PathBuf {
    if let Some(dir) = portable_dir() {
        return dir.join("config.json");
    }
    let path = app.path();
    // A Flatpak's config dir is already its own, so the identifier
    // subfolder app_config_dir adds would be redundant there.
    let dir = if channel::current().sandboxed() {
        path.config_dir()
    } else {
        path.app_config_dir()
    };
    dir.expect("config dir resolves").join("config.json")
}

/// A missing or unreadable config means defaults — it holds preferences,
/// never data.
pub fn load_config(config_path: &Path) -> Config {
    fs::read_to_string(config_path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub fn save_config(config_path: &Path, config: &Config) -> Result<(), String> {
    let body = serde_json::to_string_pretty(config)
        .map_err(|e| format!("could not encode config: {e}"))?;
    store::write_atomic(config_path, body.as_bytes())
        .map_err(|e| format!("could not write config: {e}"))
}

pub enum Session {
    Unlocked {
        store: Store,
        /// Present when encryption-at-rest is enabled; saves re-encrypt.
        passphrase: Option<String>,
    },
    Locked,
    Corrupt {
        error: String,
    },
}

impl Session {
    /// The store, or why there isn't one to use.
    pub fn unlocked(&self) -> Result<&Store, String> {
        match self {
            Session::Unlocked { store, .. } => Ok(store),
            Session::Locked => Err("the store is locked".into()),
            Session::Corrupt { error } => Err(format!("the store could not be loaded: {error}")),
        }
    }

    /// The store and its passphrase, for changing either.
    pub fn unlocked_mut(&mut self) -> Result<(&mut Store, &mut Option<String>), String> {
        match self {
            Session::Unlocked { store, passphrase } => Ok((store, passphrase)),
            Session::Locked => Err("the store is locked".into()),
            Session::Corrupt { error } => Err(format!("the store could not be loaded: {error}")),
        }
    }
}

/// A file the user picked: a `.env` to capture, or a store to import.
/// The picker mints the token and keeps the path here, on the Rust side;
/// later commands accept only the token, so the webview never supplies a
/// path.
///
/// Invariant: PATHS-STAY-IN-CORE (ARCHITECTURE.md).
pub struct PendingFile<P = PathBuf> {
    token: String,
    path: P,
}

impl<P> PendingFile<P> {
    /// Stage `path` in `slot`, replacing whatever was there, and return
    /// the new token.
    fn stage(slot: &mut Option<Self>, path: P) -> String {
        let token = store::new_id();
        *slot = Some(PendingFile {
            token: token.clone(),
            path,
        });
        token
    }

    fn path_for<'a>(slot: &'a Option<Self>, token: &str) -> Option<&'a P> {
        slot.as_ref().filter(|p| p.token == token).map(|p| &p.path)
    }
}

/// A `.env*.local` write target the user is about to commit to. Like
/// `PendingFile`, the path stays here on the Rust side — the write
/// command takes only the token, so the webview never supplies a path.
/// `template`, when set, is an imported `.env.example`'s text used as the
/// scaffold for the merge; the example file itself is only ever read.
pub struct PendingWrite {
    token: String,
    /// `None` only for an example staged in the sandbox, until the user
    /// picks where to write it in a save dialog.
    pub path: Option<PathBuf>,
    pub template: Option<String>,
}

pub struct Inner {
    pub store_path: PathBuf,
    pub config_path: PathBuf,
    pub config: Config,
    /// True when ENVARSO_STORE_PATH is in effect — moving the store to
    /// the default location is refused then, because the env var would
    /// win again on the next start.
    pub env_override: bool,
    pub session: Session,
    /// The store an installed copy kept, offered once on a downloaded
    /// build's first run; cleared once copied.
    pub installed_store: Option<PathBuf>,
    /// At most one import is in flight; a new pick replaces it.
    pending_import: Option<PendingFile>,
    /// The `.env` file last picked or dropped for capture, so a capture
    /// can record where it came from without the webview sending a path.
    /// It holds the file's host path, or `None` when the Documents
    /// portal couldn't give one; nothing is recorded then.
    pending_source: Option<PendingFile<Option<PathBuf>>>,
    /// The write modal's two tabs each keep one staged `.env.local`
    /// write: a plain target, and an example scaffold (`template` set).
    /// A new pick replaces only its own kind, so choosing an example
    /// never un-stages the target picked on the other tab.
    pending_target: Option<PendingWrite>,
    pending_example: Option<PendingWrite>,
}

impl Inner {
    pub fn new(
        store_path: PathBuf,
        config_path: PathBuf,
        config: Config,
        env_override: bool,
        session: Session,
    ) -> Self {
        Inner {
            store_path,
            config_path,
            config,
            env_override,
            session,
            installed_store: None,
            pending_import: None,
            pending_source: None,
            pending_target: None,
            pending_example: None,
        }
    }

    /// Stage a picked import file and return its token. A new pick
    /// replaces the previous one.
    pub fn stage_import(&mut self, path: PathBuf) -> String {
        PendingFile::stage(&mut self.pending_import, path)
    }

    pub fn pending_import(&self, token: &str) -> Option<&Path> {
        PendingFile::path_for(&self.pending_import, token).map(PathBuf::as_path)
    }

    /// Stage a picked or dropped `.env` file as a capture's source, by
    /// the host path to record for it.
    pub fn stage_source(&mut self, host: Option<PathBuf>) -> String {
        PendingFile::stage(&mut self.pending_source, host)
    }

    /// The staged source's host path to record, if the token matches.
    pub fn pending_source(&self, token: &str) -> Option<Option<&Path>> {
        PendingFile::path_for(&self.pending_source, token).map(Option::as_deref)
    }

    /// Stage a write and return its token.
    pub fn stage_write(&mut self, path: Option<PathBuf>, template: Option<String>) -> String {
        let token = store::new_id();
        let slot = if template.is_some() {
            &mut self.pending_example
        } else {
            &mut self.pending_target
        };
        *slot = Some(PendingWrite {
            token: token.clone(),
            path,
            template,
        });
        token
    }

    pub fn pending_write(&self, token: &str) -> Option<&PendingWrite> {
        [&self.pending_target, &self.pending_example]
            .into_iter()
            .flatten()
            .find(|p| p.token == token)
    }

    /// A finished write closes the modal, so nothing it staged stays valid.
    pub fn clear_pending_writes(&mut self) {
        self.pending_target = None;
        self.pending_example = None;
    }
}

#[derive(Default)]
pub struct AppState(pub Mutex<Option<Inner>>);

impl AppState {
    /// Run `f` with the app state locked.
    pub fn with<T>(&self, f: impl FnOnce(&mut Inner) -> Result<T, String>) -> Result<T, String> {
        let mut guard = self
            .0
            .lock()
            .map_err(|_| "internal: state poisoned".to_string())?;
        let inner = guard
            .as_mut()
            .ok_or_else(|| "app is still starting".to_string())?;
        f(inner)
    }
}

/// Moves Envarsa's library to Envarso's names before anything reads it:
/// beside a downloaded build, `Envarsa Data` becomes `Envarso Data`; there
/// and in the Flatpak's data dir (which Flatpak itself moves to the new
/// app ID), `envarsa.store` and its `.bak` become `envarso.store`. Nothing
/// is overwritten. An error means the library is still under its old name,
/// so the caller must not create a fresh store.
pub fn migrate_envarsa_data(app: &tauri::AppHandle) -> Result<(), String> {
    if let Some(dir) = portable_dir() {
        return migrate_portable(&dir);
    }
    if channel::current().sandboxed() {
        let dir = app.path().data_dir().map_err(|e| e.to_string())?;
        return migrate_store_files(&dir);
    }
    Ok(())
}

fn migrate_portable(dir: &Path) -> Result<(), String> {
    move_if_new(&dir.with_file_name(ENVARSA_DATA_FOLDER), dir)?;
    migrate_store_files(dir)
}

fn migrate_store_files(dir: &Path) -> Result<(), String> {
    let (from, to) = (dir.join(ENVARSA_STORE_FILE), dir.join(STORE_FILE));
    move_if_new(&from, &to)?;
    move_if_new(&store::backup_path(&from), &store::backup_path(&to))
}

fn move_if_new(from: &Path, to: &Path) -> Result<(), String> {
    if !from.exists() || to.exists() {
        return Ok(());
    }
    fs::rename(from, to).map_err(|e| {
        format!(
            "could not move {} to {}: {e}. Close any other copy of Envarsa or Envarso and start Envarso again.",
            from.display(),
            to.display()
        )
    })
}

/// Where the store lives unless something overrides it:
/// `Envarso Data/envarso.store` beside a downloaded build,
/// `<app data dir>/envarso.store`, or `<data dir>/envarso.store` in the
/// Flatpak.
pub fn default_store_path(app: &tauri::AppHandle) -> PathBuf {
    if let Some(dir) = portable_dir() {
        return dir.join(STORE_FILE);
    }
    let path = app.path();
    // A Flatpak's data dir is already its own (~/.var/app/<id>/data), so
    // the identifier subfolder app_data_dir adds would be redundant there.
    let dir = if channel::current().sandboxed() {
        path.data_dir()
    } else {
        path.app_data_dir()
    };
    dir.expect("data dir resolves").join(STORE_FILE)
}

pub fn resolve_store_path(app: &tauri::AppHandle, config: &Config) -> (PathBuf, bool) {
    resolve_store_path_with(
        std::env::var("ENVARSO_STORE_PATH").ok(),
        config.store_path.as_deref(),
        default_store_path(app),
    )
}

/// The precedence, factored out so it can be tested without a Tauri app:
/// the `ENVARSO_STORE_PATH` env var (which also locks moving the store),
/// then the path an earlier version's Settings chose, then the default
/// the caller computed. Blank values are treated as unset and fall
/// through.
fn resolve_store_path_with(
    env_path: Option<String>,
    config_path: Option<&str>,
    default: PathBuf,
) -> (PathBuf, bool) {
    if let Some(p) = env_path {
        if !p.trim().is_empty() {
            return (PathBuf::from(p), true);
        }
    }

    if let Some(p) = config_path {
        if !p.trim().is_empty() {
            return (PathBuf::from(p), false);
        }
    }

    (default, false)
}

/// The identifier installed builds used: the Windows installer, and the
/// AppImage and .deb before 2.0.
const INSTALLED_ID: &str = "com.envarsa.app";

/// The store an installed copy of Envarsa kept, if there is one, for a
/// downloaded build to offer copying on its first run.
pub fn installed_store(app: &tauri::AppHandle) -> Option<PathBuf> {
    let path = app.path();
    installed_store_in(&path.data_dir().ok()?, &path.config_dir().ok()?)
}

/// `<data dir>/com.envarsa.app/envarsa.store`, or wherever that copy's
/// `config.json` says an earlier version moved it.
fn installed_store_in(data_dir: &Path, config_dir: &Path) -> Option<PathBuf> {
    let config = load_config(&config_dir.join(INSTALLED_ID).join("config.json"));
    let (path, _) = resolve_store_path_with(
        None,
        config.store_path.as_deref(),
        data_dir.join(INSTALLED_ID).join(ENVARSA_STORE_FILE),
    );
    path.exists().then_some(path)
}

/// Load the store file into a session. A missing file means first run:
/// a fresh plaintext store is created immediately so the library is
/// durable from second zero.
pub fn init_session(store_path: &Path) -> Session {
    match fs::read(store_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut s = Store::new_empty();
            match store::save(&mut s, store_path, None) {
                Ok(()) => Session::Unlocked {
                    store: s,
                    passphrase: None,
                },
                Err(error) => Session::Corrupt { error },
            }
        }
        Err(e) => Session::Corrupt {
            error: format!("could not read store file: {e}"),
        },
        Ok(bytes) => match store::open(&bytes, None) {
            Ok(Opened::Plain(s)) => Session::Unlocked {
                store: s,
                passphrase: None,
            },
            Ok(Opened::NeedsPassphrase | Opened::Encrypted(_)) => Session::Locked,
            Err(error) => Session::Corrupt { error },
        },
    }
}

/// The sample library ENVARSO_DEMO seeds, stored as an ordinary store
/// file. Ids and timestamps are minted fresh on each load.
fn demo_projects() -> Vec<store::Project> {
    let demo = store::parse_store(include_str!("../demo.json").as_bytes())
        .expect("demo.json is a valid store");
    demo.projects
        .into_iter()
        .map(|mut p| {
            p.id = store::new_id();
            p.created_at = store::now_iso();
            for s in &mut p.snapshots {
                *s = Snapshot::new(&s.via, s.source_path.take(), std::mem::take(&mut s.raw));
            }
            p
        })
        .collect()
}

/// When ENVARSO_DEMO is set and the store is empty, seed a few sample
/// projects. Used for screenshots and trying the app out — never runs
/// against a store that already has data.
pub fn maybe_seed_demo(session: &mut Session, store_path: &Path) {
    if std::env::var("ENVARSO_DEMO").is_err() {
        return;
    }
    let Ok((store, passphrase)) = session.unlocked_mut() else {
        return;
    };
    if !store.projects.is_empty() {
        return;
    }
    store.projects = demo_projects();
    let pass = passphrase.clone();
    let _ = store::save(store, store_path, pass.as_deref());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::fixtures::{project, store_of, tmp_dir};

    #[test]
    fn missing_or_corrupt_config_means_defaults() {
        let dir = tmp_dir("cfg-missing");
        let path = dir.join("config.json");

        let c = load_config(&path);
        assert!(c.store_path.is_none());
        assert!(!c.auto_update_check, "update checks must be opt-in");
        assert!(c.last_update_check.is_none());
        assert!(c.available_version.is_none());

        fs::write(&path, "{ not json").unwrap();
        let c = load_config(&path);
        assert!(c.store_path.is_none());
        assert!(!c.auto_update_check);

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn legacy_store_path_only_config_loads() {
        let dir = tmp_dir("cfg-legacy");
        let path = dir.join("config.json");
        fs::write(&path, r#"{ "store_path": "D:\\sync\\envarso.store" }"#).unwrap();

        let c = load_config(&path);
        assert_eq!(c.store_path.as_deref(), Some("D:\\sync\\envarso.store"));
        assert!(!c.auto_update_check);

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn roundtrip_keeps_all_fields_and_unknown_keys() {
        let dir = tmp_dir("cfg-roundtrip");
        let path = dir.join("config.json");
        fs::write(
            &path,
            r#"{ "store_path": "X", "from_the_future": { "keep": true } }"#,
        )
        .unwrap();

        let mut c = load_config(&path);
        c.auto_update_check = true;
        c.last_update_check = Some(1_765_540_000);
        c.available_version = Some("0.2.0".into());
        save_config(&path, &c).unwrap();

        let back = load_config(&path);
        assert_eq!(back.store_path.as_deref(), Some("X"));
        assert!(back.auto_update_check);
        assert_eq!(back.last_update_check, Some(1_765_540_000));
        assert_eq!(back.available_version.as_deref(), Some("0.2.0"));
        assert!(
            back.rest.contains_key("from_the_future"),
            "unknown keys must survive a round-trip"
        );

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn env_var_wins_and_locks_relocation() {
        let (p, locked) = resolve_store_path_with(
            Some("D:\\sync\\envarso.store".into()),
            Some("C:\\settings\\envarso.store"),
            PathBuf::from("C:\\default\\envarso.store"),
        );
        assert_eq!(p, PathBuf::from("D:\\sync\\envarso.store"));
        assert!(locked, "ENVARSO_STORE_PATH must lock relocation");
    }

    #[test]
    fn settings_path_wins_over_default() {
        let (p, locked) = resolve_store_path_with(
            None,
            Some("C:\\settings\\envarso.store"),
            PathBuf::from("C:\\default\\envarso.store"),
        );
        assert_eq!(p, PathBuf::from("C:\\settings\\envarso.store"));
        assert!(!locked);
    }

    #[test]
    fn default_is_used_when_nothing_set() {
        let default = PathBuf::from("C:\\default\\envarso.store");
        let (p, locked) = resolve_store_path_with(None, None, default.clone());
        assert_eq!(p, default);
        assert!(!locked);
    }

    #[test]
    fn blank_env_and_settings_fall_through_to_default() {
        // A blank or whitespace value is treated as unset, so the default
        // the caller computed is used.
        let default = PathBuf::from("C:\\default\\envarso.store");
        let (p, locked) = resolve_store_path_with(Some("   ".into()), Some(" "), default.clone());
        assert_eq!(p, default);
        assert!(!locked);
    }

    #[test]
    fn downloaded_builds_keep_their_data_beside_the_program() {
        let exe = Path::new("stick").join("Envarso_2.1.0_x64.exe");
        let appimage = Path::new("apps").join("Envarso_2.1.0_amd64.AppImage");
        assert_eq!(
            portable_dir_with(true, None, Some(exe.clone())),
            Some(Path::new("stick").join("Envarso Data"))
        );
        assert_eq!(
            portable_dir_with(true, Some(appimage), Some(exe.clone())),
            Some(Path::new("apps").join("Envarso Data")),
            "an AppImage runs from a temporary mount; its data sits beside the .AppImage file"
        );
        assert_eq!(
            portable_dir_with(false, None, Some(exe)),
            None,
            "Store, Flatpak and dev builds keep the per-user folders"
        );
    }

    #[test]
    fn an_installed_copys_store_is_found_where_it_kept_it() {
        let dir = tmp_dir("installed");
        let (data, config) = (dir.join("data"), dir.join("config"));
        assert_eq!(
            installed_store_in(&data, &config),
            None,
            "nothing installed"
        );

        let default = data.join("com.envarsa.app").join("envarsa.store");
        fs::create_dir_all(default.parent().unwrap()).unwrap();
        fs::write(&default, "{}").unwrap();
        assert_eq!(installed_store_in(&data, &config), Some(default));

        // A store an earlier version's Settings moved elsewhere.
        let moved = dir.join("sync").join("envarsa.store");
        fs::create_dir_all(moved.parent().unwrap()).unwrap();
        fs::write(&moved, "{}").unwrap();
        let cfg = Config {
            store_path: Some(moved.to_string_lossy().into_owned()),
            ..Config::default()
        };
        save_config(&config.join("com.envarsa.app").join("config.json"), &cfg).unwrap();
        assert_eq!(installed_store_in(&data, &config), Some(moved));

        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_downloaded_builds_envarsa_data_moves_to_envarso_data() {
        let dir = tmp_dir("migrate-portable");
        let old = dir.join(ENVARSA_DATA_FOLDER);
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join(ENVARSA_STORE_FILE), "store").unwrap();
        fs::write(old.join("envarsa.store.bak"), "bak").unwrap();
        fs::write(old.join("config.json"), "{}").unwrap();

        let new = dir.join(DATA_FOLDER);
        migrate_portable(&new).unwrap();
        assert!(!old.exists());
        assert_eq!(fs::read_to_string(new.join(STORE_FILE)).unwrap(), "store");
        assert_eq!(
            fs::read_to_string(new.join("envarso.store.bak")).unwrap(),
            "bak"
        );
        assert!(new.join("config.json").exists());

        migrate_portable(&new).unwrap();
        assert_eq!(
            fs::read_to_string(new.join(STORE_FILE)).unwrap(),
            "store",
            "a second run changes nothing"
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn migration_never_overwrites_an_envarso_library() {
        let dir = tmp_dir("migrate-existing");
        let old = dir.join(ENVARSA_DATA_FOLDER);
        let new = dir.join(DATA_FOLDER);
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(&new).unwrap();
        fs::write(old.join(ENVARSA_STORE_FILE), "old").unwrap();
        fs::write(new.join(ENVARSA_STORE_FILE), "stray").unwrap();
        fs::write(new.join(STORE_FILE), "new").unwrap();

        migrate_portable(&new).unwrap();
        assert_eq!(
            fs::read_to_string(old.join(ENVARSA_STORE_FILE)).unwrap(),
            "old"
        );
        assert_eq!(
            fs::read_to_string(new.join(ENVARSA_STORE_FILE)).unwrap(),
            "stray"
        );
        assert_eq!(fs::read_to_string(new.join(STORE_FILE)).unwrap(), "new");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn store_files_are_renamed_in_place() {
        let dir = tmp_dir("migrate-files");
        fs::write(dir.join(ENVARSA_STORE_FILE), "store").unwrap();
        migrate_store_files(&dir).unwrap();
        assert!(!dir.join(ENVARSA_STORE_FILE).exists());
        assert_eq!(fs::read_to_string(dir.join(STORE_FILE)).unwrap(), "store");
        assert!(!dir.join("envarso.store.bak").exists(), "no .bak to move");

        migrate_store_files(&dir.join("absent")).unwrap();
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_failed_move_is_an_error_naming_both_paths() {
        let dir = tmp_dir("migrate-fail");
        let from = dir.join(ENVARSA_STORE_FILE);
        fs::write(&from, "store").unwrap();
        let to = dir.join("missing-parent").join(STORE_FILE);
        let err = move_if_new(&from, &to).unwrap_err();
        assert!(
            err.contains(&from.display().to_string()) && err.contains(&to.display().to_string()),
            "{err}"
        );
        assert!(from.exists(), "the library stays where it was");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn save_config_creates_the_folder_and_leaves_no_temp_file() {
        let dir = tmp_dir("cfg-atomic");
        let path = dir.join("nested").join("config.json");
        let c = Config {
            auto_update_check: true,
            ..Config::default()
        };
        save_config(&path, &c).unwrap();
        assert!(load_config(&path).auto_update_check);
        assert!(!dir.join("nested").join("config.json.tmp").exists());
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn session_access_maps_locked_and_corrupt_to_errors() {
        let mut s = Session::Unlocked {
            store: store_of(vec![project("alpha", "A=1\n")]),
            passphrase: None,
        };
        assert_eq!(s.unlocked().unwrap().projects.len(), 1);
        *s.unlocked_mut().unwrap().1 = Some("pass-phrase".into());
        assert!(matches!(
            &s,
            Session::Unlocked {
                passphrase: Some(_),
                ..
            }
        ));

        let mut locked = Session::Locked;
        assert_eq!(locked.unlocked().err().unwrap(), "the store is locked");
        assert!(locked.unlocked_mut().is_err());
        let corrupt = Session::Corrupt {
            error: "bad json".into(),
        };
        assert_eq!(
            corrupt.unlocked().err().unwrap(),
            "the store could not be loaded: bad json"
        );
    }

    #[test]
    fn app_state_with_reports_a_missing_inner() {
        let state = AppState::default();
        let err = state.with(|_| Ok(())).unwrap_err();
        assert_eq!(err, "app is still starting");
        *state.0.lock().unwrap() = Some(inner());
        assert!(state.with(|i| Ok(i.env_override)).is_ok_and(|o| !o));
    }

    #[test]
    fn init_session_creates_opens_and_locks() {
        let dir = tmp_dir("init");
        let path = dir.join("envarso.store");
        assert!(matches!(init_session(&path), Session::Unlocked { .. }));
        assert!(path.exists(), "first run writes a store at once");

        let mut s = store_of(vec![project("alpha", "A=1\n")]);
        store::save(&mut s, &path, Some("hunter2hunter2")).unwrap();
        assert!(matches!(init_session(&path), Session::Locked));

        fs::write(&path, "{ not json").unwrap();
        assert!(matches!(init_session(&path), Session::Corrupt { .. }));
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn demo_seed_matches_the_sample_library() {
        let projects = demo_projects();
        let names: Vec<&str> = projects.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["lumen-api", "lumen-web", "tooling-scripts"]);
        let api = &projects[0];
        assert_eq!(api.path_hint.as_deref(), Some("C:\\dev\\lumen\\api"));
        assert_eq!(api.snapshots.len(), 2);
        assert_eq!(
            api.snapshots[1].source_path.as_deref(),
            Some("C:\\dev\\lumen\\api\\.env")
        );
        assert!(api.snapshots[1].raw.contains("JWT_SECRET="));
        assert_eq!(projects[2].snapshots[0].via, "paste");
        assert_eq!(projects[2].snapshots[0].source_path, None);
        assert_ne!(
            demo_projects()[0].id,
            api.id,
            "each seeding mints fresh ids"
        );
    }

    fn inner() -> Inner {
        Inner::new(
            PathBuf::from("envarso.store"),
            PathBuf::from("config.json"),
            Config::default(),
            false,
            Session::Locked,
        )
    }

    #[test]
    fn a_new_import_pick_replaces_the_staged_one() {
        let mut i = inner();
        let first = i.stage_import(PathBuf::from("/a.store"));
        assert_eq!(i.pending_import(&first), Some(Path::new("/a.store")));
        let second = i.stage_import(PathBuf::from("/b.store"));
        assert!(i.pending_import(&first).is_none(), "old pick replaced");
        assert_eq!(i.pending_import(&second), Some(Path::new("/b.store")));
        assert!(i.pending_import("not-a-token").is_none());
    }

    #[test]
    fn capture_sources_and_imports_stage_separately() {
        let mut i = inner();
        let import = i.stage_import(PathBuf::from("/a.store"));
        let source = i.stage_source(Some(PathBuf::from("/app/.env")));
        assert_eq!(
            i.pending_source(&source),
            Some(Some(Path::new("/app/.env")))
        );
        assert!(
            i.pending_import(&import).is_some(),
            "a capture pick keeps the import"
        );
        assert!(
            i.pending_source(&import).is_none(),
            "tokens don't cross kinds"
        );
        let next = i.stage_source(None);
        assert!(i.pending_source(&source).is_none(), "old pick replaced");
        assert_eq!(
            i.pending_source(&next),
            Some(None),
            "staged, with no host path to record"
        );
    }

    /// The write modal's two tabs stage independently: picking on one
    /// tab must not invalidate the token the other tab holds.
    #[test]
    fn target_and_example_writes_stay_staged_side_by_side() {
        let mut i = inner();
        let target = i.stage_write(Some(PathBuf::from("/app/.env.local")), None);
        let example = i.stage_write(Some(PathBuf::from("/tpl/.env.local")), Some("A=\n".into()));
        assert_eq!(
            i.pending_write(&target).and_then(|p| p.path.clone()),
            Some(PathBuf::from("/app/.env.local")),
            "picking an example keeps the staged target"
        );
        let template = i
            .pending_write(&example)
            .and_then(|p| p.template.as_deref());
        assert_eq!(template, Some("A=\n"));

        // The other order: re-staging the target keeps the example, and
        // replaces only the previous target.
        let target2 = i.stage_write(Some(PathBuf::from("/other/.env.local")), None);
        assert!(i.pending_write(&example).is_some(), "example kept");
        assert!(i.pending_write(&target).is_none(), "old target replaced");
        assert!(i.pending_write(&target2).is_some());
        assert!(i.pending_write("not-a-token").is_none());
    }

    #[test]
    fn a_finished_write_clears_every_staged_write() {
        let mut i = inner();
        let target = i.stage_write(Some(PathBuf::from("/app/.env.local")), None);
        let example = i.stage_write(Some(PathBuf::from("/tpl/.env.local")), Some(String::new()));
        i.clear_pending_writes();
        assert!(i.pending_write(&target).is_none());
        assert!(i.pending_write(&example).is_none());
    }
}
