use super::{ResponseExt, radarr_client::{History, HistoryRecord, Tag}};
use anyhow::Ok;
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Client, ClientBuilder, Url};
use serde::Deserialize;
use std::collections::HashSet;
use std::fmt::Debug;

/// A client for interacting with the Whisparr v3 API. Whisparr v3 exposes a
/// Radarr-like `/api/v3` API (movies, moviefiles, history, tags), but its
/// movies are not identified by TMDB/TVDB ids, so matching with Jellyfin items
/// is done by path instead of provider ids.
pub struct WhisparrClient {
    client: Client,
    base_url: Url,
}

impl WhisparrClient {
    pub fn new(base_url: &str, api_key: &str) -> anyhow::Result<Self> {
        let mut base_url = Url::parse(base_url)?;
        base_url.set_path("/api/v3/");

        let default_headers = auth_headers(api_key)?;
        let client = ClientBuilder::new()
            .default_headers(default_headers)
            .build()?;

        Ok(Self { client, base_url })
    }

    /// Get all movie files tracked by Whisparr (i.e. movies that have a file on
    /// disk).
    /// https://whisparr.com/docs/api/#v3/tag/moviefile/GET/api/v3/moviefile
    pub async fn moviefiles(&self) -> anyhow::Result<Vec<MovieFile>> {
        let url = self.base_url.join("moviefile")?;
        let response = self
            .client
            .get(url)
            .send()
            .await?
            .handle_error()
            .await?
            .json()
            .await?;
        Ok(response)
    }

    /// Get a movie by its ID.
    pub async fn movie_by_id(&self, movie_id: u64) -> anyhow::Result<WhisparrMovie> {
        let url = self.base_url.join("movie/")?.join(&movie_id.to_string())?;
        let response = self
            .client
            .get(url)
            .send()
            .await?
            .handle_error()
            .await?
            .json()
            .await?;
        Ok(response)
    }

    /// Set the `monitored` flag of a movie. The full movie payload is fetched
    /// and sent back because Whisparr (like Radarr) expects the complete
    /// resource on PUT.
    pub async fn set_monitored(&self, movie_id: u64, monitored: bool) -> anyhow::Result<()> {
        let url = self.base_url.join("movie/")?.join(&movie_id.to_string())?;
        let mut movie: serde_json::Value = self
            .client
            .get(url.clone())
            .send()
            .await?
            .handle_error()
            .await?
            .json()
            .await?;
        movie["monitored"] = serde_json::Value::Bool(monitored);
        self.client
            .put(url)
            .json(&movie)
            .send()
            .await?
            .handle_error()
            .await?;
        Ok(())
    }

    /// Get the history records for a list of movie IDs.
    /// https://whisparr.com/docs/api/#v3/tag/history/GET/api/v3/history
    pub async fn history_records(
        &self,
        movie_ids: &HashSet<u64>,
    ) -> anyhow::Result<HashSet<HistoryRecord>> {
        let url = self.base_url.join("history")?;
        let mut query: Vec<_> = movie_ids.iter().map(|id| ("movieIds", *id)).collect();
        // event type 1 = "grabbed"
        query.push(("eventType", 1));
        query.push(("pageSize", 100));

        let mut records = HashSet::new();
        let mut page = 1;

        loop {
            let history = self
                .client
                .get(url.clone())
                .query(&query)
                .query(&[("page", page)])
                .send()
                .await?
                .handle_error()
                .await?
                .json::<History>()
                .await?;

            if history.records.is_empty() {
                break;
            }
            records.extend(history.records);
            page += 1;
        }
        Ok(records)
    }

    /// Delete a movie by its ID and all associated files.
    pub async fn delete_movie(&self, movie_id: u64) -> anyhow::Result<()> {
        let url = self.base_url.join("movie/")?.join(&movie_id.to_string())?;
        self.client
            .delete(url)
            .query(&[("deleteFiles", "true")])
            .send()
            .await?
            .handle_error()
            .await?;
        Ok(())
    }

    /// Get all tags.
    pub async fn tags(&self) -> anyhow::Result<Vec<Tag>> {
        let url = self.base_url.join("tag")?;
        let response = self
            .client
            .get(url)
            .send()
            .await?
            .handle_error()
            .await?
            .json()
            .await?;
        Ok(response)
    }
}

fn auth_headers(api_key: &str) -> Result<HeaderMap, anyhow::Error> {
    let mut default_headers = HeaderMap::new();
    let mut header_value = HeaderValue::from_str(api_key)?;
    header_value.set_sensitive(true);
    default_headers.insert("x-api-key", header_value);
    Ok(default_headers)
}

// Responses

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct MovieFile {
    pub movie_id: u64,
    pub path: String,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct WhisparrMovie {
    pub id: u64,
    pub monitored: bool,
    pub tags: Option<Vec<u64>>,
    pub title: String,
    #[serde(default)]
    pub has_file: bool,
}

impl Debug for WhisparrMovie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}({})", self.title, self.id)
    }
}

impl std::fmt::Display for WhisparrMovie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.title)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_auth_headers() {
        let headers = super::auth_headers("abc-key").unwrap();
        assert_eq!(headers.len(), 1);
        assert_eq!(headers.get("x-api-key").unwrap(), "abc-key");
    }
}
