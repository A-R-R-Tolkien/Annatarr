//! A named library owns media and zero or more watched roots.
use crate::{db::Database, plugin::LoadedPlugin};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, sqlx::FromRow)]
pub struct Catalog {
    pub id: i64,
    pub plugin_name: String,
    pub name: String,
    pub slug: String,
    pub is_default: bool,
    pub layout: String,
    pub monitored: bool,
    pub quality: String,
    pub metadata_enabled: bool,
}

#[derive(Serialize, Deserialize)]
pub enum Change {
    Save {
        id: Option<i64>,
        plugin: String,
        name: String,
        layout: String,
        monitored: bool,
        quality: String,
        metadata_enabled: bool,
    },
    Remove {
        id: i64,
        confirmation: String,
    },
}

fn slug(name: &str) -> String {
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase()
}

fn catalog_slug(name: &str, plugin: &str) -> String {
    let key = slug(name);
    if key.is_empty() || key.eq_ignore_ascii_case(plugin) {
        format!("library-{}", hex::encode(plugin))
    } else {
        key
    }
}

impl Database {
    pub async fn file_catalog(&self, file: &crate::db::LibraryFileRow) -> Result<Catalog> {
        if let Some(row)=sqlx::query_as("SELECT c.* FROM catalogs c JOIN libraries l ON l.catalog_id=c.id WHERE l.path=? AND l.plugin_name=?").bind(&file.library_path).bind(&file.plugin_name).fetch_optional(self.pool()).await?{return Ok(row)}
        self.default_catalog(&file.plugin_name, &file.plugin_name)
            .await
    }

    pub async fn default_catalog(&self, plugin: &str, display: &str) -> Result<Catalog> {
        if let Some(c) =
            sqlx::query_as("SELECT * FROM catalogs WHERE plugin_name=? AND is_default=1")
                .bind(plugin)
                .fetch_optional(self.pool())
                .await?
        {
            return Ok(c);
        }
        let base_name = match plugin {
            "kino" | "movie-plugin" => "Movies",
            "saga" | "show-plugin" => "TV Shows",
            _ => display,
        }
        .trim();
        let base_name = if base_name.is_empty() {
            plugin
        } else {
            base_name
        };
        let base_slug = catalog_slug(base_name, plugin);

        let mut candidates = vec![(base_name.to_owned(), base_slug.clone())];
        if !base_name.eq_ignore_ascii_case(plugin) {
            let qualified = format!("{base_name} ({plugin})");
            candidates.push((qualified.clone(), catalog_slug(&qualified, plugin)));
        }
        for n in 2..=100 {
            candidates.push((format!("{base_name} {n}"), format!("{base_slug}-{n}")));
        }
        let encoded = hex::encode(plugin);
        candidates.push((format!("Library {encoded}"), format!("library-{encoded}")));

        for (name, key) in candidates {
            sqlx::query(
                "INSERT OR IGNORE INTO catalogs(plugin_name,name,slug,is_default) VALUES(?,?,?,1)",
            )
            .bind(plugin)
            .bind(name)
            .bind(key)
            .execute(self.pool())
            .await?;
            if let Some(c) =
                sqlx::query_as("SELECT * FROM catalogs WHERE plugin_name=? AND is_default=1")
                    .bind(plugin)
                    .fetch_optional(self.pool())
                    .await?
            {
                return Ok(c);
            }
        }
        anyhow::bail!("Default library name is already taken")
    }

    pub async fn catalogs(&self, plugins: &[LoadedPlugin]) -> Result<Vec<Catalog>> {
        let mut rows: Vec<Catalog> = sqlx::query_as("SELECT * FROM catalogs ORDER BY id")
            .fetch_all(self.pool())
            .await?;
        rows.retain(|c| plugins.iter().any(|p| p.name == c.plugin_name));
        for plugin in plugins {
            if !rows
                .iter()
                .any(|c| c.plugin_name == plugin.name && c.is_default)
            {
                rows.push(
                    self.default_catalog(&plugin.name, &plugin.schema.display_name)
                        .await?,
                );
            }
        }
        Ok(rows)
    }

    pub async fn catalog(&self, key: &str) -> Result<Option<Catalog>> {
        Ok(sqlx::query_as("SELECT * FROM catalogs WHERE slug=? OR (plugin_name=? AND is_default=1) ORDER BY is_default DESC LIMIT 1")
            .bind(key).bind(key).fetch_optional(self.pool()).await?)
    }

    pub async fn change_catalog(&self, plugins: &[LoadedPlugin], change: Change) -> Result<()> {
        let rows = self.catalogs(plugins).await?;
        match change {
            Change::Remove { id, confirmation } => {
                let row = rows
                    .iter()
                    .find(|c| c.id == id)
                    .context("Unknown library")?;
                ensure!(
                    !row.is_default && confirmation == row.name,
                    "Type the library name to confirm removal"
                );
                let deleted=sqlx::query("DELETE FROM catalogs WHERE id=? AND name=? AND is_default=0 AND NOT EXISTS(SELECT 1 FROM media_items WHERE catalog_id=?) AND NOT EXISTS(SELECT 1 FROM libraries WHERE catalog_id=?)").bind(id).bind(confirmation).bind(id).bind(id).execute(self.pool()).await?;
                ensure!(
                    deleted.rows_affected() == 1,
                    "Remove tracked titles and detach folders first. Files stay on disk."
                );
            }
            Change::Save {
                id,
                plugin,
                name,
                layout,
                monitored,
                quality,
                metadata_enabled,
            } => {
                let p = plugins
                    .iter()
                    .find(|p| p.name == plugin)
                    .context("Unknown plugin")?;
                let name = name.trim();
                let key = slug(name);
                ensure!(
                    !key.is_empty()
                        && name.len() <= 80
                        && !plugins.iter().any(|p| p.name.eq_ignore_ascii_case(&key)),
                    "Choose a unique library name containing letters or digits"
                );
                ensure!(
                    matches!(
                        layout.as_str(),
                        "" | "poster_grid" | "cover_grid" | "data_table"
                    ),
                    "Invalid layout"
                );
                ensure!(
                    quality.is_empty() || p.schema.qualities.iter().any(|q| q.label == quality),
                    "Unknown quality cutoff"
                );
                if let Some(id) = id {
                    let n=sqlx::query("UPDATE catalogs SET name=?,layout=?,monitored=?,quality=?,metadata_enabled=? WHERE id=? AND plugin_name=?")
                    .bind(name).bind(layout).bind(monitored).bind(quality).bind(metadata_enabled).bind(id).bind(plugin).execute(self.pool()).await.context("Library name already in use")?;
                    ensure!(n.rows_affected() == 1, "Library not found");
                } else {
                    sqlx::query("INSERT INTO catalogs(plugin_name,name,slug,layout,monitored,quality,metadata_enabled) VALUES(?,?,?,?,?,?,?)")
                    .bind(plugin).bind(name).bind(key).bind(layout).bind(monitored).bind(quality).bind(metadata_enabled).execute(self.pool()).await.context("Library name or URL already in use")?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn isolates_same_title_roots_and_links() -> Result<()> {
        let db = Database::open_in_memory().await?;
        let movies = db.default_catalog("kino", "Movies").await?;
        sqlx::query("INSERT INTO catalogs(plugin_name,name,slug) VALUES('kino','Kids Movies','kids-movies')").execute(db.pool()).await?;
        let kids = db.catalog("kids-movies").await?.unwrap();
        let first = db
            .insert_in_catalog(&movies, "movie", "Example", true, "{}")
            .await?;
        let second = db
            .insert_in_catalog(&kids, "movie", "Example", false, "{}")
            .await?;
        assert_ne!(first.catalog_id, second.catalog_id);
        assert_eq!(db.list_media_items(Some("kids-movies")).await?.len(), 1);
        assert_eq!(db.list_media_items(Some("kino")).await?.len(), 2);
        assert!(
            db.insert_in_catalog(&kids, "movie", " example ", true, "{}")
                .await
                .is_err()
        );
        db.attach_root("/kids", &kids).await?;
        assert!(db.attach_root("/kids", &movies).await.is_err());
        db.upsert_library_file("/kids", "kino", "/kids/example.mkv", 42, None)
            .await?;
        let file = db.list_library_files(None).await?.remove(0);
        assert!(db.link_entity_file(first.id, file.id, &[]).await.is_err());
        db.link_entity_file(second.id, file.id, &[]).await?;
        assert!(
            db.catalog_evaluation_files("kino", None, Some(movies.id))
                .await?
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn default_catalog_disambiguates_taken_name_and_slug() -> Result<()> {
        let db = Database::open_in_memory().await?;

        // Legacy movie-plugin already owns "Movies" / "movies".
        let legacy_movies = db.default_catalog("movie-plugin", "Movies").await?;
        assert_eq!(legacy_movies.name, "Movies");
        assert_eq!(legacy_movies.slug, "movies");

        let kino = db.default_catalog("kino", "Movies").await?;
        assert!(kino.is_default);
        assert_eq!(kino.plugin_name, "kino");
        assert_eq!(kino.name, "Movies (kino)");
        assert_eq!(kino.slug, "movies-kino");

        // Idempotent on repeat calls.
        let kino_again = db.default_catalog("kino", "Movies").await?;
        assert_eq!(kino_again.id, kino.id);
        assert_eq!(kino_again.name, kino.name);
        assert_eq!(kino_again.slug, kino.slug);

        // Both "TV Shows" / "tv-shows" and "TV Shows (saga)" / "tv-shows-saga" are taken.
        db.default_catalog("show-plugin", "TV Shows").await?;
        sqlx::query(
            "INSERT INTO catalogs(plugin_name,name,slug) VALUES('other','TV Shows (saga)','tv-shows-saga')",
        )
        .execute(db.pool())
        .await?;
        let saga = db.default_catalog("saga", "TV Shows").await?;
        assert!(saga.is_default);
        assert_eq!(saga.plugin_name, "saga");
        assert_eq!(saga.name, "TV Shows 2");
        assert_eq!(saga.slug, "tv-shows-2");

        // Different name, same slug collision.
        sqlx::query(
            "INSERT INTO catalogs(plugin_name,name,slug) VALUES('other','Books!','books')",
        )
        .execute(db.pool())
        .await?;
        let books = db.default_catalog("books-plugin", "Books").await?;
        assert!(books.is_default);
        assert_eq!(books.plugin_name, "books-plugin");
        assert_eq!(books.name, "Books (books-plugin)");
        assert_eq!(books.slug, "books-books-plugin");

        Ok(())
    }
}
