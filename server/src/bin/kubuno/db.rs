//! Commandes `db:*` — sauvegarde, restauration, réinitialisation, migrations, état.

use anyhow::{Context, Result};
use kubuno_core::{
    config::Settings,
    database::{migrations, pool::create_pool, seed},
};
use kubuno_db::params;
use std::process::Command as Proc;

use crate::display::*;
use crate::pgconn::PgConn;

/// Drops the migration history older cores kept in `public._sqlx_migrations`
/// (they used the unqualified table name, which PostgreSQL resolved to
/// `public`). The current history lives in `<schema>._sqlx_migrations` and is
/// dropped with its schema. Left in place, the legacy copy would be adopted
/// again by `kubuno_db` on the next migration run (see
/// `adopt_legacy_pg_history`), marking migrations as applied on an empty
/// schema. PostgreSQL only: the other engines never had this legacy table.
pub(crate) async fn drop_legacy_migration_history(pool: &kubuno_db::DbPool) -> Result<()> {
    if pool.as_pg().is_some() {
        pool.execute("DROP TABLE IF EXISTS public._sqlx_migrations", params![])
            .await
            .context("Suppression de l'ancien historique public._sqlx_migrations")?;
    }
    Ok(())
}

pub async fn cmd_db_backup(args: &clap::ArgMatches) -> Result<()> {
    section("Sauvegarde de la base de données");
    println!();

    let settings = Settings::load().context("Chargement de la configuration")?;
    let backend = kubuno_db::Backend::parse(&settings.database.engine)
        .with_context(|| format!("Moteur de base inconnu : {}", settings.database.engine))?;

    // PostgreSQL keeps its `pg_dump` `.sql`; MySQL and SQLite produce the portable
    // NDJSON dump in process (no external tool, restorable by `kubuno db:restore`).
    if backend != kubuno_db::Backend::Postgres {
        let output = args.get_one::<String>("output").cloned().unwrap_or_else(|| {
            let ts = chrono::Local::now().format("%Y%m%d_%H%M%S");
            format!("kubuno_backup_{ts}.ndjson.gz")
        });
        info(&format!("Moteur  : {}", settings.database.engine));
        info(&format!("Fichier : {output}"));
        println!();

        let pool = create_pool(&settings.database)
            .await
            .context("Connexion à la base de données")?;
        let out_path = std::path::PathBuf::from(&output);
        let dir = out_path.parent().filter(|p| !p.as_os_str().is_empty()).map(|p| p.to_path_buf())
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let outcome = kubuno_core::backup::portable::write_dump(&pool, &dir)
            .await
            .context("Écriture de la sauvegarde portable")?;
        // The writer names the file itself; move it to the requested path.
        if outcome.path != out_path {
            std::fs::rename(&outcome.path, &out_path)
                .with_context(|| format!("Renommage vers {output}"))?;
        }
        ok(&format!("Sauvegarde créée : {output} ({} lignes)", outcome.rows));
        return Ok(());
    }

    let conn = PgConn::from_settings(&settings.database)?;

    let output = args.get_one::<String>("output").cloned().unwrap_or_else(|| {
        let ts = chrono::Local::now().format("%Y%m%d_%H%M%S");
        format!("kubuno_backup_{ts}.sql")
    });

    info(&format!("Base    : {}", conn.db));
    info(&format!("Hôte    : {}:{}", conn.host, conn.port));
    info(&format!("Fichier : {output}"));
    println!();

    let mut pg_args = conn.pg_args();
    if !args.get_flag("full") {
        pg_args.extend(["--schema=core".into(), "-F".into(), "p".into()]);
    }
    pg_args.extend(["-f".into(), output.clone(), conn.db.clone()]);

    let status = Proc::new("pg_dump")
        .envs(conn.pg_env())
        .args(&pg_args)
        .status()
        .context("pg_dump introuvable — installez postgresql-client")?;

    if status.success() {
        ok(&format!("Sauvegarde créée : {output}"));
    } else {
        fail("pg_dump a échoué.");
        std::process::exit(1);
    }
    Ok(())
}

pub async fn cmd_db_restore(args: &clap::ArgMatches) -> Result<()> {
    section("Restauration de la base de données");
    println!();

    let file = match args.get_one::<String>("file") {
        Some(f) => f,
        // `file` est requis par clap : ce bras est inatteignable en pratique.
        None => {
            fail("Fichier de sauvegarde manquant.");
            std::process::exit(1);
        }
    };
    let force = args.get_flag("force");

    if !std::path::Path::new(file).exists() {
        fail(&format!("Fichier introuvable : {file}"));
        std::process::exit(1);
    }

    let settings = Settings::load().context("Chargement de la configuration")?;
    let backend = kubuno_db::Backend::parse(&settings.database.engine)
        .with_context(|| format!("Moteur de base inconnu : {}", settings.database.engine))?;
    let is_copy_archive = file.ends_with(".sql.gz");
    let is_plain_sql = file.ends_with(".sql");
    let is_portable = file.ends_with(".ndjson") || file.ends_with(".ndjson.gz");

    info(&format!("Moteur  : {}", settings.database.engine));
    info(&format!("Fichier : {file}"));
    println!();

    if !force {
        warn("Cette opération va écraser les données existantes.");
        if !confirm_yes_no("Confirmer ? [y/N] ") {
            info("Opération annulée.");
            return Ok(());
        }
        println!();
    }

    // A plain `.sql` from `db:backup --full` (pg_dump) may carry DDL, so `psql`
    // loads it. A Kubuno COPY archive (`.sql.gz`) and the portable NDJSON archive
    // are loaded IN PROCESS — no external tool, the same path the sandboxed server
    // uses for the admin hot restore.
    match (backend, is_plain_sql, is_copy_archive, is_portable) {
        (kubuno_db::Backend::Postgres, true, false, false) => {
            let conn = PgConn::from_settings(&settings.database)?;
            let mut pg_args = conn.pg_args();
            pg_args.extend(["-d".into(), conn.db.clone(), "-f".into(), file.clone()]);
            let status = Proc::new("psql")
                .envs(conn.pg_env())
                .args(&pg_args)
                .status()
                .context("psql introuvable — installez postgresql-client")?;
            if status.success() {
                ok("Restauration terminée.");
            } else {
                fail("psql a échoué.");
                std::process::exit(1);
            }
        }
        (kubuno_db::Backend::Postgres, _, true, _) => {
            let pool = create_pool(&settings.database)
                .await
                .context("Connexion à la base de données")?;
            let n = kubuno_core::backup::dump::restore(&pool, std::path::Path::new(file))
                .await
                .context("Restauration de l'archive COPY")?;
            ok(&format!("Restauration terminée : {n} tables rechargées."));
        }
        (_, _, _, true) => {
            let pool = create_pool(&settings.database)
                .await
                .context("Connexion à la base de données")?;
            let n = kubuno_core::backup::portable::restore(&pool, std::path::Path::new(file))
                .await
                .context("Restauration du dump portable")?;
            ok(&format!("Restauration terminée : {n} lignes chargées."));
        }
        _ => {
            fail("Format non pris en charge pour ce moteur. \
                  PostgreSQL : .sql / .sql.gz ; MySQL/SQLite : .ndjson / .ndjson.gz.");
            std::process::exit(1);
        }
    }
    Ok(())
}

pub async fn cmd_db_reset(args: &clap::ArgMatches) -> Result<()> {
    section("Réinitialisation de la base de données");
    println!();

    let force = args.get_flag("force");

    if !force {
        warn(&format!("{RED}{BOLD}ATTENTION{RESET}{YELLOW} — Toutes les données seront SUPPRIMÉES DÉFINITIVEMENT.{RESET}"));
        if !confirm_exact(&format!("Tapez {BOLD}reset{RESET} pour confirmer : "), "reset") {
            info("Opération annulée.");
            return Ok(());
        }
        println!();
    }

    let settings = Settings::load().context("Chargement de la configuration")?;
    let pool = create_pool(&settings.database)
        .await
        .context("Connexion à la base de données")?;

    info("Suppression du schéma core…");
    pool.execute("DROP SCHEMA IF EXISTS core CASCADE", params![])
        .await
        .context("Suppression du schéma core")?;
    ok("Schéma core supprimé.");

    // The core's history (`core._sqlx_migrations`) went away with its schema;
    // the copy an older core left in `public` must go too, or the next
    // migration run would adopt it and skip every migration on an empty schema.
    drop_legacy_migration_history(&pool).await?;
    ok("Historique migrations réinitialisé.");

    info("Application des migrations…");
    migrations::run(&pool).await.context("Application des migrations")?;
    ok("Migrations appliquées.");

    info("Création du compte administrateur initial…");
    seed::ensure_default_admin(&pool).await.context("Seed compte admin")?;
    // Aucun mot de passe connu : il est engendré et déposé dans un fichier que
    // seul le service peut lire (cf. `seed::ensure_default_admin`).
    ok("Compte admin créé (username: admin).");
    info(&format!(
        "Mot de passe : aléatoire, dans {} (sauf si KUBUNO_ADMIN_PASSWORD était fourni). \
         À changer à la première connexion.",
        seed::initial_password_file().display()
    ));

    ok("Base de données réinitialisée.");

    Ok(())
}

pub async fn cmd_db_migrate() -> Result<()> {
    section("Application des migrations SQL");
    println!();

    let settings = Settings::load().context("Chargement de la configuration")?;
    let pool = create_pool(&settings.database)
        .await
        .context("Connexion à la base de données")?;

    migrations::run(&pool).await.context("Application des migrations")?;
    ok("Migrations appliquées.");
    Ok(())
}

pub async fn cmd_db_status() -> Result<()> {
    section("État de la base de données");
    println!();

    let settings = Settings::load().context("Chargement de la configuration")?;
    let conn = PgConn::from_settings(&settings.database)?;

    info(&format!("Hôte        : {}:{}", conn.host, conn.port));
    info(&format!("Base        : {}", conn.db));
    info(&format!("Utilisateur : {}", conn.user));
    println!();

    let pool = create_pool(&settings.database)
        .await
        .context("Connexion à la base de données")?;

    let (pg_version,): (String,) = pool
        .fetch_one_as("SELECT version()", params![])
        .await
        .context("Requête version PostgreSQL")?;
    ok(&format!("Connecté — {pg_version}"));

    let rows: Vec<(i64, String, bool)> = pool
        .fetch_all_as(
            "SELECT version, description, success FROM _sqlx_migrations ORDER BY version",
            params![],
        )
        .await
        .unwrap_or_default();

    println!();
    if rows.is_empty() {
        warn("Aucune migration appliquée.");
    } else {
        println!("  {BOLD}{:<8}  {:<50}  État{RESET}", "Version", "Description");
        println!("  {}", "─".repeat(70));
        for (ver, desc, applied) in &rows {
            let st = if *applied { format!("{GREEN}✓{RESET}") } else { format!("{RED}✗{RESET}") };
            println!("  {ver:<8}  {desc:<50}  {st}");
        }
    }
    Ok(())
}
