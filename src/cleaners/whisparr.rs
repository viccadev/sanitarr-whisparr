use crate::{
    cleaners::utils,
    config::WhisparrConfig,
    http::{
        HistoryRecord, Item as JellyfinItem, ItemsFilter, JellyfinClient, TorrentClientKind, UserId,
        WhisparrClient, WhisparrMovie,
    },
    services::DownloadService,
};
use log::{debug, info, warn};
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

/// WhisparrCleaner is responsible for cleaning up watched movies from Whisparr
/// and the Download client (e.g. qBittorrent). It mirrors [`MoviesCleaner`]
/// (Radarr), but matches Jellyfin items to Whisparr movies by file path, since
/// Whisparr movies have no TMDB/TVDB ids.
pub struct WhisparrCleaner {
    client: WhisparrClient,
    jellyfin: JellyfinClient,
    download_service: DownloadService,
    tags_to_keep: Vec<String>,
    retention_period: Option<Duration>,
    user_id: UserId,
    unmonitor_watched: bool,
}

impl WhisparrCleaner {
    pub fn new(
        config: WhisparrConfig,
        jellyfin: JellyfinClient,
        download_service: DownloadService,
        user_id: &UserId,
    ) -> anyhow::Result<Self> {
        let WhisparrConfig {
            base_url,
            api_key,
            tags_to_keep,
            retention_period,
            unmonitor_watched,
        } = config;
        let client = WhisparrClient::new(&base_url, &api_key)?;

        Ok(Self {
            client,
            jellyfin,
            download_service,
            tags_to_keep,
            retention_period,
            unmonitor_watched,
            user_id: user_id.clone(),
        })
    }

    /// unmonitor watched movies (if configured) and cleanup movies from
    /// Whisparr and Download client that are fully watched in Jellyfin
    pub async fn cleanup(&self, force_delete: bool) -> anyhow::Result<()> {
        let watched_movies = self.watched_movies(&self.user_id).await?;
        if watched_movies.is_empty() {
            info!("no watched movies found for deletion in Whisparr!");
            return Ok(());
        }

        if self.unmonitor_watched {
            self.unmonitor(&watched_movies).await?;
        }

        let forbidden_tags = self.forbidden_tags().await?;
        let movies_for_deletion =
            watched_movies.filter_for_deletion(self.retention_period, &forbidden_tags)?;

        if movies_for_deletion.is_empty() {
            info!("no movies found for deletion in Whisparr!");
            return Ok(());
        }

        let movie_ids: HashSet<u64> = movies_for_deletion.iter().map(|m| m.id).collect();
        let download_ids = self.download_ids(&movie_ids).await?;

        if force_delete {
            debug!("trying to delete items in Whisparr: {movies_for_deletion:?}");
            self.delete_movies(&movie_ids).await?;
            info!("successfully deleted items from Whisparr: {movies_for_deletion:?}");
            self.download_service.delete(&download_ids).await?;
        } else {
            info!(
                "no items will be deleted as no `--force-delete` flag is provided. Listing them instead: {movies_for_deletion:?}"
            );
            self.download_service.list(&download_ids).await?;
        }

        Ok(())
    }

    /// queries Jellyfin and returns all watched movies for the given user
    async fn watched_jellyfin_items(&self, user_id: &UserId) -> anyhow::Result<Vec<JellyfinItem>> {
        self.jellyfin
            .items(
                ItemsFilter::watched()
                    .user_id(user_id.as_ref())
                    .include_item_types(&["Movie", "Video"]),
            )
            .await
    }

    /// delete movies with given ids
    async fn delete_movies(&self, movie_ids: &HashSet<u64>) -> anyhow::Result<()> {
        let delete_futs = movie_ids.iter().map(|id| self.client.delete_movie(*id));
        let _ = futures::future::try_join_all(delete_futs).await?;
        Ok(())
    }

    /// unmonitor watched movies that are still monitored
    async fn unmonitor(&self, watched: &WatchedMovies) -> anyhow::Result<()> {
        let ids = watched.monitored_movie_ids();
        if ids.is_empty() {
            debug!("no monitored movies found for unmonitoring");
            return Ok(());
        }
        let mut log_lines = Vec::new();
        for id in ids {
            self.client.set_monitored(id, false).await?;
            if let Some(movie) = watched.movies().into_iter().find(|m| m.id == id) {
                log_lines.push(format!("  - {movie}"));
            }
        }
        info!("unmonitored movies in Whisparr: \n{}", log_lines.join("\n"));
        Ok(())
    }

    /// queries Whisparr history for given movie ids and gets corresponding
    /// download_id's per torrent client for each
    async fn download_ids(
        &self,
        ids: &HashSet<u64>,
    ) -> anyhow::Result<HashMap<TorrentClientKind, HashSet<String>>> {
        let mut per_client_hashes = HashMap::new();
        let records: HashSet<HistoryRecord> = self.client.history_records(ids).await?;
        for record in records {
            if let Some((kind, hash)) = record.download_id_per_client() {
                per_client_hashes
                    .entry(kind)
                    .or_insert_with(HashSet::new)
                    .insert(hash);
            }
        }
        Ok(per_client_hashes)
    }

    /// gets IDs of the tags that are configured to be kept
    async fn forbidden_tags(&self) -> anyhow::Result<Vec<u64>> {
        debug!("forbidden whisparr tags configured: {:?}", self.tags_to_keep);

        let tags = self.client.tags().await?;
        let forbidden_tags = tags
            .iter()
            .filter(|t| self.tags_to_keep.contains(&t.label))
            .map(|t| t.id)
            .collect();

        debug!("forbidden tag ids: {forbidden_tags:?}");

        Ok(forbidden_tags)
    }

    /// queries movies per Jellyfin items and returns a [`WatchedMovies`] object
    async fn watched_movies(&self, user_id: &UserId) -> anyhow::Result<WatchedMovies> {
        let items = self.watched_jellyfin_items(user_id).await?;
        if items.is_empty() {
            return Ok(WatchedMovies(Vec::new()));
        }

        let movie_files = self.client.moviefiles().await?;

        // lookup maps: by the last two path components (parent folder + file
        // name) and by any UUID found in the file path
        let mut by_tail: HashMap<String, Vec<u64>> = HashMap::new();
        let mut by_uuid: HashMap<String, u64> = HashMap::new();
        for mf in &movie_files {
            by_tail
                .entry(tail_key(&mf.path))
                .or_default()
                .push(mf.movie_id);
            for uuid in extract_uuids(&mf.path) {
                by_uuid.entry(uuid).or_insert(mf.movie_id);
            }
        }

        let mut movie_cache: HashMap<u64, WhisparrMovie> = HashMap::new();
        let mut watched = Vec::new();

        for item in items {
            let Some(path) = item.path() else {
                warn!("movie \"{}\" has no path, skipping", item.name);
                continue;
            };

            let mut ids: HashSet<u64> = HashSet::new();
            if let Some(found) = by_tail.get(&tail_key(path)) {
                ids.extend(found);
            }
            if ids.is_empty() {
                for uuid in extract_uuids(path) {
                    if let Some(id) = by_uuid.get(&uuid) {
                        ids.insert(*id);
                    }
                }
            }
            if ids.is_empty() {
                debug!(
                    "no movie in Whisparr matches \"{}\" ({path}), skipping",
                    item.name
                );
                continue;
            }

            let mut movies = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(movie) = movie_cache.get(&id) {
                    movies.push(movie.clone());
                } else {
                    let movie = self.client.movie_by_id(id).await?;
                    movie_cache.insert(id, movie.clone());
                    movies.push(movie);
                }
            }
            watched.push(WatchedMovie {
                jellyfin_item: item,
                movies,
            });
        }

        Ok(WatchedMovies(watched))
    }
}

/// build a lookup key from the last two components of a path (parent folder and
/// file name), lowercased for case-insensitive matching
fn tail_key(path: &str) -> String {
    let parts: Vec<&str> = path
        .split(['/', '\\'])
        .filter(|p| !p.is_empty())
        .collect();
    let key = if parts.len() >= 2 {
        format!("{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
    } else {
        path.to_string()
    };
    key.to_lowercase()
}

/// extract all UUID-looking substrings from a path
fn extract_uuids(s: &str) -> Vec<String> {
    let bytes = s.as_bytes();
    let is_hex = |b: u8| b.is_ascii_hexdigit();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 36 <= bytes.len() {
        let slice = &bytes[i..i + 36];
        let is_uuid = slice[8] == b'-'
            && slice[13] == b'-'
            && slice[18] == b'-'
            && slice[23] == b'-'
            && [0..8, 9..13, 14..18, 19..23, 24..36]
                .iter()
                .all(|r| r.clone().all(|j| is_hex(slice[j])));
        if is_uuid {
            out.push(String::from_utf8_lossy(slice).to_ascii_lowercase());
            i += 36;
        } else {
            i += 1;
        }
    }
    out
}

/// check if it's safe to delete a movie.
fn safe_to_delete(movie: &WhisparrMovie, forbidden_tags: &[u64]) -> bool {
    let has_forbidden_tags = movie
        .tags
        .as_ref()
        .is_some_and(|tags| tags.iter().any(|tag| forbidden_tags.contains(tag)));

    if has_forbidden_tags {
        debug!("movie '{}' has forbidden tags, skipping", movie.title);
        return false;
    }
    if !movie.has_file {
        debug!("movie '{}' not present on disk, skipping", movie.title);
        return false;
    }
    true
}

struct WatchedMovie {
    jellyfin_item: JellyfinItem,
    movies: Vec<WhisparrMovie>,
}

struct WatchedMovies(Vec<WatchedMovie>);

impl WatchedMovies {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn movies(&self) -> Vec<&WhisparrMovie> {
        self.0.iter().flat_map(|wm| wm.movies.iter()).collect()
    }

    fn monitored_movie_ids(&self) -> HashSet<u64> {
        self.0
            .iter()
            .flat_map(|wm| wm.movies.iter())
            .filter_map(|m| m.monitored.then_some(m.id))
            .collect()
    }

    fn filter_for_deletion(
        &self,
        retention_period: Option<Duration>,
        forbidden_tags: &[u64],
    ) -> anyhow::Result<Vec<&WhisparrMovie>> {
        let movies = match retention_period {
            Some(retention_period) => {
                let retention_date = chrono::Utc::now() - retention_period;
                let mut safe_to_delete_items = vec![];

                for item in &self.0 {
                    if let Some(last_played) = item.jellyfin_item.last_played_date() {
                        if retention_date > last_played {
                            safe_to_delete_items.extend(&item.movies);
                        } else {
                            debug!(
                                "retention period for \"{}\" is not yet passed ({} left), skipping",
                                item.jellyfin_item.name,
                                utils::retention_str(&last_played, &retention_date)
                            );
                        }
                    };
                }
                safe_to_delete_items
            }
            None => {
                if !self.0.is_empty() {
                    warn!(
                        "no retention period is set for Whisparr, will delete all movies immediately"
                    );
                }
                self.movies()
            }
        };

        let movies = movies
            .into_iter()
            .filter(|movie| safe_to_delete(movie, forbidden_tags))
            .collect();

        Ok(movies)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tail_key() {
        assert_eq!(
            tail_key("/porn/scenes/Brazzers Exxtra/Foo [uuid]/File Name.mp4"),
            "foo [uuid]/file name.mp4"
        );
        assert_eq!(tail_key("file.mp4"), "file.mp4");
    }

    #[test]
    fn test_extract_uuids() {
        let path = "/porn/scenes/Bellesa House/Ep 128 - 2023-08-10 - d9671fcf-6d82-40c4-bc6d-99eb185da3d2[bellesahouse] 2023.mp4";
        assert_eq!(
            extract_uuids(path),
            vec!["d9671fcf-6d82-40c4-bc6d-99eb185da3d2".to_string()]
        );
        assert!(extract_uuids("/no/uuid/here.mp4").is_empty());
    }

    #[test]
    fn test_safe_to_delete_forbidden_tags() {
        let movie = WhisparrMovie {
            id: 1,
            monitored: false,
            tags: Some(vec![5]),
            title: "movie".to_string(),
            has_file: true,
        };
        assert!(!safe_to_delete(&movie, &[4, 5, 6]));
        assert!(safe_to_delete(&movie, &[]));
    }
}
