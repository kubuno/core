//! Metadata export for catalog publishers; no instance, credentials or network.
use anyhow::{bail, Context, Result};
use kubuno_core::modules::marketplace::metadata::{read_limited, read_manifest, PublisherMetadata, MAX_CATALOG_BYTES};
use std::path::Path;

pub async fn export(sub: &clap::ArgMatches) -> Result<()> {
    let manifest = sub.get_one::<String>("manifest").context("Missing MODULE_TOML argument")?;
    let source = read_manifest(Path::new(manifest)).await?;
    let metadata = PublisherMetadata::parse(&source)?;
    let output = if let Some(path) = sub.get_one::<String>("catalog") {
        let mut catalog: serde_json::Value = serde_json::from_slice(&read_limited(Path::new(path), MAX_CATALOG_BYTES).await?)
            .context("Invalid catalog JSON")?;
        if let Some(metadata) = metadata {
            if metadata.merge_catalog(&mut catalog) == 0 {
                bail!("Catalog has no entry matching module {} version {}", metadata.id, metadata.version);
            }
        }
        catalog
    } else {
        serde_json::to_value(metadata)?
    };
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}
