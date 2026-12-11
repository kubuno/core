use crate::{config::{DbCredentials, Settings}, errors::AppError};
use chrono::Utc;
use kubuno_db::dialect::Assign;
use kubuno_db::{params, DbPool};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::watch;

use super::manifest::{load_all, ModuleManifest};

// ── Registre d'arrêt des superviseurs ────────────────────────────────────────
// Permet à la désinstallation d'ARRÊTER un module lancé (kill du process + fin de
// la boucle de supervision). Un canal `watch<bool>` par module ; `true` = arrêter.

static SUPERVISORS: OnceLock<Mutex<HashMap<String, watch::Sender<bool>>>> = OnceLock::new();
fn supervisors() -> &'static Mutex<HashMap<String, watch::Sender<bool>>> {
    SUPERVISORS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Demande l'arrêt d'un module supervisé (kill du process, fin de la supervision).
/// Retourne `true` si un superviseur écoutait ce module.
pub fn stop_module(module_id: &str) -> bool {
    if let Ok(mut map) = supervisors().lock() {
        if let Some(tx) = map.remove(module_id) {
            let _ = tx.send(true);
            return true;
        }
    }
    false
}

// ── Statut DB ────────────────────────────────────────────────────

pub async fn mark_healthy(db: &DbPool, instance_id: uuid::Uuid) -> Result<(), AppError> {
    db.execute(
        "UPDATE core.module_instances SET status = 'healthy', last_heartbeat = $1 WHERE id = $2",
        params![Utc::now(), instance_id],
    )
    .await?;
    Ok(())
}

pub async fn mark_stopped(db: &DbPool, module_id: &str) -> Result<(), AppError> {
    db.execute(
        "UPDATE core.module_instances SET status = 'stopped' WHERE module_id = $1",
        params![module_id],
    )
    .await?;
    Ok(())
}

// ── Sync DB ──────────────────────────────────────────────────────

/// Upserte le module dans core.modules d'après son manifest.
///
/// - Nouveaux modules : insérés avec is_enabled = TRUE (démarrés par défaut).
/// - Modules connus   : metadata mise à jour, is_enabled PRÉSERVÉ (choix de l'admin).
///
/// Retourne `true` si le module doit être démarré.
async fn sync_to_db(db: &DbPool, manifest: &ModuleManifest) -> bool {
    let m = &manifest.module;
    let backend = db.backend();

    // MySQL has no RETURNING, so the upsert runs first and `is_enabled` is
    // reselected by primary key: on conflict the row keeps its stored
    // `is_enabled` (it is not in the SET list), so the reselect returns the
    // admin's choice, and a freshly inserted row returns TRUE.
    //
    // NOTE (migration consolidation): `dependencies` is a PostgreSQL `TEXT[]`
    // column, bound here as a JSON array. The MySQL/SQLite schema stores it as
    // JSON; the PostgreSQL column must be migrated `TEXT[]` → `JSONB` for this
    // bind to be accepted there. Flagged for the schema-consolidation step.
    let conflict = backend.upsert(
        "core.modules",
        &["id"],
        &[
            Assign::Incoming("display_name"),
            Assign::Incoming("version"),
            Assign::Incoming("description"),
            Assign::Incoming("author"),
            Assign::Incoming("license"),
            Assign::Incoming("homepage_url"),
            Assign::Incoming("runtime"),
            Assign::Incoming("dependencies"),
            // "Sticky": once internal, stays internal (a later re-register can't unset it).
            Assign::Expr { col: "is_core_module", expr: "{cur} OR {new}" },
            Assign::Incoming("updated_at"),
        ],
    );
    let sql = format!(
        "INSERT INTO core.modules \
            (id, display_name, version, description, author, license, \
             homepage_url, runtime, dependencies, is_enabled, is_core_module, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, TRUE, $10, $11){conflict}"
    );
    let now = Utc::now();
    let write = db
        .execute(
            &sql,
            params![
                m.id.clone(),
                m.display_name.clone(),
                m.version.clone(),
                m.description.as_deref(),
                m.author.as_deref(),
                m.license.as_deref(),
                m.homepage_url.as_deref(),
                m.runtime.clone(),
                m.dependencies.clone(),
                m.internal,
                now,
            ],
        )
        .await;
    let result = match write {
        Ok(_) => db
            .fetch_scalar::<bool>(
                "SELECT is_enabled FROM core.modules WHERE id = $1",
                params![m.id.clone()],
            )
            .await,
        Err(e) => Err(e),
    };

    match result {
        Ok(enabled) => {
            if enabled {
                tracing::debug!(module_id = %m.id, version = %m.version, "Module synchronisé (activé)");
            } else {
                tracing::info!(module_id = %m.id, "Module synchronisé (désactivé par l'admin)");
            }
            enabled
        }
        Err(e) => {
            tracing::error!(module_id = %m.id, error = %e, "Erreur sync core.modules");
            // En cas d'erreur DB, on démarre quand même (fail-open)
            true
        }
    }
}

// ── Superviseur de processus ─────────────────────────────────────

/// Scans the marketplace store and the system directory and returns one entry
/// per module id. When both locations hold the same module, the copy with the
/// higher SemVer version is the one that runs (see [`prefer_store_copy`]); the
/// other stays on disk untouched.
pub fn discover(install_dir: &Path, modules_dir: &Path) -> Vec<(PathBuf, ModuleManifest)> {
    let mut manifests = load_all(install_dir);
    let mut index: HashMap<String, usize> = manifests
        .iter()
        .enumerate()
        .map(|(i, (_, m))| (m.module.id.clone(), i))
        .collect();
    for (dir, m) in load_all(modules_dir) {
        match index.get(&m.module.id).copied() {
            None => {
                index.insert(m.module.id.clone(), manifests.len());
                manifests.push((dir, m));
            }
            Some(i) => {
                let store_version = manifests[i].1.module.version.clone();
                if prefer_store_copy(&store_version, &m.module.version) {
                    tracing::info!(
                        module_id = %m.module.id,
                        store_version = %store_version,
                        system_version = %m.module.version,
                        "System module shadowed by the marketplace copy (same or newer version)"
                    );
                } else {
                    tracing::info!(
                        module_id = %m.module.id,
                        store_version = %store_version,
                        system_version = %m.module.version,
                        "Marketplace copy older than the system module, ignored"
                    );
                    manifests[i] = (dir, m);
                }
            }
        }
    }
    manifests
}

/// `true` when the marketplace (store) copy must run rather than the system
/// one. The store copy wins unless both versions parse as SemVer and the system
/// one is strictly higher. On a parse failure the historical behaviour (the
/// store shadows the system package) is kept.
pub fn prefer_store_copy(store_version: &str, system_version: &str) -> bool {
    let parse = |v: &str| semver::Version::parse(v.trim().trim_start_matches('v')).ok();
    match (parse(store_version), parse(system_version)) {
        (Some(store), Some(system)) => system <= store,
        _ => true,
    }
}

/// Which on-disk directory serves module `id` (frontend assets): the same
/// choice as [`discover`], so the UI always matches the process that runs.
pub fn resolve_module_dir(install_dir: &Path, modules_dir: &Path, id: &str) -> PathBuf {
    let store = install_dir.join(id);
    let system = modules_dir.join(id);
    if !store.is_dir() {
        return system;
    }
    if !system.is_dir() {
        return store;
    }
    let version = |dir: &Path| -> Option<String> {
        let toml = std::fs::read_to_string(dir.join("module.toml")).ok()?;
        ModuleManifest::from_toml(&toml).ok().map(|m| m.module.version)
    };
    match (version(&store), version(&system)) {
        (Some(sv), Some(yv)) if !prefer_store_copy(&sv, &yv) => system,
        _ => store,
    }
}

/// Scanne `modules_dir`, synchronise avec la DB, puis lance et supervise
/// chaque module activé.
///
/// Variables d'environnement injectées dans chaque processus :
///   KUBUNO_CORE_URL        → URL du core (pour l'auto-enregistrement)
///   KUBUNO_INTERNAL_SECRET → Secret interne du module (dérivé du secret maître
///                            si `server.derive_module_secrets` est actif, sinon
///                            le secret maître lui-même)
///   KUBUNO_MODULE_ID       → Identifiant du module
///   KUBUNO_CONFIG_DIR      → /etc/kubuno/modules/<id>/
///   KUBUNO_DATA_DIR        → /var/lib/kubuno/modules/<id>/
///   KUBUNO_DB_HOST/PORT/USER/PASSWORD/NAME → Credentials PostgreSQL
pub async fn start_all(settings: Arc<Settings>, modules_dir: &Path, db: DbPool) {
    // On scanne DEUX emplacements : les paquets système (`modules_dir`) ET les modules
    // installés à l'exécution depuis la marketplace (`modules_install_dir`, inscriptible
    // par le core). En cas de doublon d'id, l'installation marketplace a la priorité
    // (mise à jour explicite par l'admin).
    let install_dir = PathBuf::from(&settings.server.modules_install_dir);
    // Create the store here, while running as the service account, so that it
    // belongs to the server whatever installed the first module. Left to the CLI
    // under sudo it would be created as root, and the server could never write a
    // marketplace install into it again.
    if !install_dir.is_dir() {
        match std::fs::create_dir_all(&install_dir) {
            Ok(()) => tracing::info!(dir = %install_dir.display(), "Store des modules créé"),
            Err(e) => tracing::error!(dir = %install_dir.display(), error = %e,
                "Création du store des modules impossible - les installations depuis la marketplace échoueront"),
        }
    }
    let manifests = discover(&install_dir, modules_dir);

    if manifests.is_empty() {
        tracing::info!(dir = %modules_dir.display(), "Aucun module trouvé");
        return;
    }

    tracing::info!(
        dir   = %modules_dir.display(),
        store = %install_dir.display(),
        count = manifests.len(),
        "Modules découverts - synchronisation DB…"
    );

    for (module_dir, manifest) in manifests {
        spawn_module(settings.clone(), module_dir, manifest, db.clone()).await;
    }
}

/// Démarre (et supervise) UN module déjà présent sur disque, à chaud - utilisé au
/// démarrage (`start_all`) et après une installation marketplace. Synchronise les
/// métadonnées en DB puis lance la boucle de supervision dans une tâche dédiée.
/// Retourne `true` si le module a été lancé (activé), `false` s'il est désactivé.
pub async fn spawn_module(
    settings: Arc<Settings>,
    module_dir: PathBuf,
    manifest: ModuleManifest,
    db: DbPool,
) -> bool {
    let enabled = sync_to_db(&db, &manifest).await;
    if !enabled {
        tracing::info!(module_id = %manifest.module.id, "Module désactivé - non démarré");
        return false;
    }

    let core_url = format!(
        "http://{}:{}",
        if settings.server.host == "0.0.0.0" { "127.0.0.1" } else { &settings.server.host },
        settings.server.port
    );
    // Resolve the database for THIS module: an enabled override in
    // `core.module_databases` points it at another engine/server, otherwise it
    // inherits the core's own credentials.
    let resolved = match super::db_config::resolve(
        &db,
        &settings.database,
        &settings.auth.jwt_secret,
        &manifest.module.id,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, module_id = %manifest.module.id, "Credentials DB indisponibles - module non démarré");
            return false;
        }
    };
    let db_credentials = resolved.credentials;
    let db_schema_prefix = resolved.schema_prefix;
    if resolved.overridden {
        tracing::info!(
            module_id = %manifest.module.id,
            engine    = %db_credentials.engine,
            "Module démarré avec une base de données dédiée (override admin)"
        );
    }
    // Secret propre à ce module (dérivé du maître) lorsque la dérivation est
    // active - le module le lit comme n'importe quel secret partagé, il ignore
    // qu'il lui est spécifique. Voir `crate::auth::internal_secret`.
    let secret   = settings.server.module_secret(&manifest.module.id);
    tracing::debug!(
        module_id = %manifest.module.id,
        derived   = secret != settings.server.internal_secret,
        "Secret interne du module préparé"
    );
    let cfg_dir  = settings.server.modules_config_dir.clone();
    let data_dir = settings.server.modules_data_dir.clone();
    let db2      = db.clone();
    let demo_mode = settings.server.demo_mode;

    // Canal d'arrêt. Si un superviseur existait déjà pour cet id (mise à jour, ou
    // remplacement d'une version système par une version marketplace), on le prie de
    // s'arrêter (kill de son process) avant de démarrer le nouveau.
    let (stop_tx, stop_rx) = watch::channel(false);
    if let Ok(mut map) = supervisors().lock() {
        if let Some(old) = map.insert(manifest.module.id.clone(), stop_tx) {
            let _ = old.send(true);
        }
    }

    tokio::spawn(async move {
        supervise(manifest, module_dir, core_url, secret, db_credentials, db_schema_prefix, demo_mode, db2, cfg_dir, data_dir, stop_rx).await;
    });
    true
}

/// Restarts a module already present on disk, applying whatever database it now
/// resolves to (e.g. after an admin changed its override). Discovery mirrors
/// [`start_all`]: the newer of the marketplace and system copies wins. Returns
/// `true` when a supervisor was (re)started for the module.
pub async fn restart_module(settings: Arc<Settings>, db: DbPool, module_id: &str) -> bool {
    let install_dir = PathBuf::from(&settings.server.modules_install_dir);
    let system_dir = PathBuf::from(&settings.server.modules_dir);
    if let Some((mod_dir, manifest)) = discover(&install_dir, &system_dir)
        .into_iter()
        .find(|(_, m)| m.module.id == module_id)
    {
        // `spawn_module` stops any running supervisor for this id before
        // starting the new one, so this is a genuine restart.
        return spawn_module(settings, mod_dir, manifest, db).await;
    }
    tracing::warn!(module_id, "restart_module : module introuvable sur disque");
    false
}

/// Boucle de supervision : lance le module, le redémarre s'il plante.
/// S'arrête définitivement après 5 échecs consécutifs au lancement.
#[allow(clippy::too_many_arguments)]
async fn supervise(
    manifest:           ModuleManifest,
    module_dir:         PathBuf,
    core_url:           String,
    internal_secret:    String,
    db_credentials:     DbCredentials,
    db_schema_prefix:   Option<String>,
    demo_mode:          bool,
    db:                 DbPool,
    modules_config_dir: String,
    modules_data_dir:   String,
    mut stop_rx:        watch::Receiver<bool>,
) {
    let module_id  = manifest.module.id.clone();
    // Chemins par module dérivés des réglages (défauts FHS Linux, surchargeables
    // sur Windows/macOS via KV__SERVER__MODULES_{CONFIG,DATA}_DIR).
    let config_dir = format!("{}/{module_id}", modules_config_dir.trim_end_matches(['/', '\\']));
    let data_dir   = format!("{}/{module_id}", modules_data_dir.trim_end_matches(['/', '\\']));

    // Le CWD du module doit exister, sinon `spawn` échoue. On crée les deux dossiers
    // (no-op s'ils existent ; les paquets les créent déjà à l'installation).
    if let Err(e) = std::fs::create_dir_all(&config_dir) {
        tracing::warn!(module_id = %module_id, dir = %config_dir, error = %e, "Création du répertoire de config du module impossible");
    }
    if let Err(e) = std::fs::create_dir_all(&data_dir) {
        tracing::warn!(module_id = %module_id, dir = %data_dir, error = %e, "Création du répertoire de données du module impossible");
    }

    // Working directory: `spawn` reports a missing CWD as ENOENT - the very same
    // error as a missing executable - so a module whose configuration directory
    // could not be created died five times over with a message pointing at the
    // binary, which was there all along. Only a directory that EXISTS is handed
    // to the child; the module's own directory is the last resort, and it is
    // always present since that is where the binary was found.
    let work_dir = [config_dir.as_str(), data_dir.as_str()]
        .into_iter()
        .find(|d| Path::new(d).is_dir())
        .map(PathBuf::from)
        .unwrap_or_else(|| module_dir.clone());
    if work_dir.as_os_str() != config_dir.as_str() {
        tracing::warn!(
            module_id = %module_id,
            prevu     = %config_dir,
            retenu    = %work_dir.display(),
            "Répertoire de configuration du module inaccessible - le module démarre \
             depuis un répertoire de repli et n'aura pas sa configuration propre"
        );
    }

    let mut consecutive_failures: u32 = 0;

    loop {
        // Arrêt demandé (désinstallation) avant un (re)lancement.
        if *stop_rx.borrow() {
            tracing::info!(module_id = %module_id, "Supervision arrêtée (arrêt demandé)");
            let _ = mark_stopped(&db, &module_id).await;
            break;
        }

        let mut cmd = manifest.build_tokio_command(&module_dir);

        cmd
            .env("KUBUNO_CORE_URL",        &core_url)
            .env("KUBUNO_INTERNAL_SECRET", &internal_secret)
            .env("KUBUNO_MODULE_ID",       &module_id)
            .env("KUBUNO_MODULE_DIR",      module_dir.to_str().unwrap_or(""))
            .env("KUBUNO_CONFIG_DIR",      &config_dir)
            .env("KUBUNO_DATA_DIR",        &data_dir)
            // The engine (and, for SQLite, the file directory) is transported so
            // the module opens the SAME kind of database as the core.
            .env("KUBUNO_DB_ENGINE",       &db_credentials.engine)
            .env("KUBUNO_DB_HOST",         &db_credentials.host)
            .env("KUBUNO_DB_PORT",         db_credentials.port.to_string())
            .env("KUBUNO_DB_USER",         &db_credentials.user)
            .env("KUBUNO_DB_PASSWORD",     &db_credentials.password)
            .env("KUBUNO_DB_NAME",         &db_credentials.database)
            .env("KUBUNO_DB_PATH",         &db_credentials.path)
            // The instance-wide search term cap (`[search] max_terms`), applied
            // by kubuno-db when the module opens its pool.
            .env(kubuno_db::search::MAX_TERMS_ENV, kubuno_db::search::max_terms().to_string())
            .current_dir(&work_dir);

        // Optional schema prefix, carried only when set (an override with a
        // WordPress-style prefix). A module that does not read it simply ignores
        // the variable, so this stays backward-compatible.
        if let Some(prefix) = &db_schema_prefix {
            cmd.env("KUBUNO_DB_SCHEMA_PREFIX", prefix);
        }

        // Demo mode: modules must refuse any connection to a real external
        // account or service. Carried only when on, so modules that do not
        // know the variable are unaffected.
        if demo_mode {
            cmd.env(crate::middleware::demo::MODULE_ENV, "1");
        }

        cmd
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit());

        tracing::info!(
            module_id = %module_id,
            runtime   = %manifest.module.runtime,
            "Démarrage du module"
        );

        match cmd.spawn() {
            Ok(mut child) => {
                consecutive_failures = 0;
                // Attend soit la fin du process, soit une demande d'arrêt (→ kill).
                let waited = tokio::select! {
                    status = child.wait() => Some(status),
                    _ = stop_rx.changed() => {
                        if *stop_rx.borrow() {
                            tracing::info!(module_id = %module_id, "Arrêt demandé - kill du module");
                            let _ = child.start_kill();
                            let _ = child.wait().await;
                            let _ = mark_stopped(&db, &module_id).await;
                            break;
                        }
                        None
                    }
                };
                match waited {
                    Some(Ok(status)) if status.success() => {
                        tracing::info!(module_id = %module_id, "Module arrêté proprement");
                        let _ = mark_stopped(&db, &module_id).await;
                        break;
                    }
                    Some(Ok(status)) => {
                        tracing::warn!(
                            module_id = %module_id,
                            code      = ?status.code(),
                            "Module terminé avec erreur, redémarrage…"
                        );
                        let _ = mark_stopped(&db, &module_id).await;
                    }
                    Some(Err(e)) => {
                        tracing::error!(module_id = %module_id, error = %e, "Erreur wait()");
                    }
                    None => {}
                }
            }
            Err(e) => {
                consecutive_failures += 1;
                tracing::error!(
                    module_id   = %module_id,
                    error       = %e,
                    executable  = %manifest.entrypoint_path(&module_dir).display(),
                    repertoire  = %work_dir.display(),
                    attempt     = consecutive_failures,
                    "Impossible de lancer le module (vérifiez l'exécutable ET le répertoire de travail : \
                     les deux manquants donnent la même erreur « No such file or directory »)"
                );
                if consecutive_failures >= 5 {
                    tracing::error!(
                        module_id = %module_id,
                        "5 échecs de lancement consécutifs - supervision abandonnée"
                    );
                    let _ = mark_stopped(&db, &module_id).await;
                    break;
                }
            }
        }

        // Backoff exponentiel : 1s, 2s, 4s, 8s, 16s → plafonné à 30s
        let delay = std::cmp::min(2u64.pow(consecutive_failures.saturating_sub(1).min(4)), 30);
        tokio::time::sleep(tokio::time::Duration::from_secs(delay)).await;
    }
    // NB : on ne retire PAS l'entrée du registre ici - elle a pu être remplacée par un
    // nouveau superviseur (mise à jour). `stop_module` la retire explicitement ; une
    // entrée résiduelle (module arrêté seul) est inoffensive (récepteur disparu).
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_module(root: &Path, id: &str, version: &str) {
        let dir = root.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("module.toml"),
            format!(
                "[module]\nid = \"{id}\"\ndisplay_name = \"{id}\"\nversion = \"{version}\"\n\
                 runtime = \"rust\"\n[process]\nentrypoint = \"bin/{id}\"\n\
                 [server]\nhost = \"127.0.0.1\"\nport = 3999\n"
            ),
        )
        .unwrap();
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kubuno-mgr-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn newer_system_copy_beats_older_store_copy() {
        assert!(!prefer_store_copy("0.1.8", "0.1.14"));
        assert!(!prefer_store_copy("0.1.9", "0.1.11"));
        assert!(!prefer_store_copy("0.1.9", "0.2.0"));
    }

    #[test]
    fn store_copy_wins_when_newer_or_equal() {
        assert!(prefer_store_copy("0.1.14", "0.1.8"));
        assert!(prefer_store_copy("0.1.10", "0.1.10"));
        // Numeric, not lexicographic, comparison.
        assert!(prefer_store_copy("0.1.10", "0.1.9"));
    }

    #[test]
    fn store_copy_wins_on_unparsable_version() {
        assert!(prefer_store_copy("garbage", "0.1.14"));
        assert!(prefer_store_copy("0.1.8", ""));
    }

    #[test]
    fn discover_runs_the_higher_version() {
        let tmp = scratch("discover");
        let store = tmp.join("store");
        let system = tmp.join("system");
        write_module(&store, "drive", "0.1.8");
        write_module(&system, "drive", "0.1.14");
        write_module(&store, "calendar", "0.2.0");
        write_module(&system, "calendar", "0.1.11");
        write_module(&system, "notes", "0.1.0");

        let found = discover(&store, &system);
        assert_eq!(found.len(), 3);
        let by_id = |id: &str| found.iter().find(|(_, m)| m.module.id == id).unwrap();
        assert_eq!(by_id("drive").1.module.version, "0.1.14");
        assert!(by_id("drive").0.starts_with(&system));
        assert_eq!(by_id("calendar").1.module.version, "0.2.0");
        assert!(by_id("calendar").0.starts_with(&store));
        assert_eq!(by_id("notes").1.module.version, "0.1.0");
        // The shadowed store copy is left on disk.
        assert!(store.join("drive").join("module.toml").exists());

        // Asset resolution agrees with discovery.
        assert_eq!(resolve_module_dir(&store, &system, "drive"), system.join("drive"));
        assert_eq!(resolve_module_dir(&store, &system, "calendar"), store.join("calendar"));
        assert_eq!(resolve_module_dir(&store, &system, "notes"), system.join("notes"));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
