//! Changes to the user's library: playlists and the songs on them, Liked Songs, saved albums
//! and followed artists. Like the rest of the library these use the official app's endpoints.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::StatusCode;
use serde_json::{Value, json};

use super::{Library, SPCLIENT};

/// Spotify answers 503 when a change follows another too closely, and nothing is applied.
/// Waiting this long and trying again gets it through.
const SETTLE: Duration = Duration::from_millis(1500);
const ATTEMPTS: u32 = 3;
/// How much of a playlist is asked for at once, should Spotify cut a long one short.
const PAGE: usize = 1000;

impl Library {
    /// Adds a song to the end of a playlist. Returns false if it was on there already.
    pub async fn add_to_playlist(&self, playlist: &str, track: &str) -> Result<bool, String> {
        self.change(&playlist_path(playlist)?, true, |songs| {
            Ok((!songs.iter().any(|s| s == track)).then(|| add_op(track, "addLast")))
        })
        .await
    }

    /// Takes a song off a playlist. `nth` says which one, counting from 0, when it's on there
    /// more than once.
    pub async fn remove_from_playlist(&self, playlist: &str, track: &str, nth: usize) -> Result<(), String> {
        self.change(&playlist_path(playlist)?, true, |songs| {
            let index = nth_position(songs, track, nth).ok_or("that song is no longer on the playlist")?;
            // Spotify refuses this if another song has moved to that position meanwhile.
            Ok(Some(json!({ "kind": "REM", "rem": { "fromIndex": index, "length": 1, "items": [{ "uri": track }] } })))
        })
        .await
        .map(drop)
    }

    /// Makes a private playlist and puts it at the top of the user's library. Returns its URI.
    pub async fn create_playlist(&self, name: &str) -> Result<String, String> {
        let body = json!({ "ops": [name_op(name)] });
        let made = self.send(self.http.post(format!("{SPCLIENT}/playlist/v2/playlist")).json(&body)).await?;
        let uri = made["uri"].as_str().ok_or("Spotify didn't say where the new playlist is")?.to_string();
        self.change(&self.rootlist_path().await?, false, |_| Ok(Some(add_op(&uri, "addFirst")))).await?;
        Ok(uri)
    }

    pub async fn rename_playlist(&self, playlist: &str, name: &str) -> Result<(), String> {
        self.change(&playlist_path(playlist)?, false, |_| Ok(Some(name_op(name)))).await.map(drop)
    }

    /// Takes a playlist out of the user's library. That's all "delete" means on Spotify.
    pub async fn remove_playlist(&self, playlist: &str) -> Result<(), String> {
        let op = json!({ "kind": "REM", "rem": { "itemsAsKey": true, "items": [{ "uri": playlist }] } });
        self.change(&self.rootlist_path().await?, false, |_| Ok(Some(op.clone()))).await.map(drop)
    }

    /// Whether a song is liked, an album saved or an artist followed.
    pub async fn is_saved(&self, uri: &str) -> Result<bool, String> {
        let body = json!({ "username": self.username().await?, "set": collection_set(uri), "items": [{ "uri": uri }] });
        let reply = self.post("/collection/v2/contains", body).await?;
        reply["found"][0].as_bool().ok_or_else(|| "Spotify didn't say whether it's saved".into())
    }

    /// Likes or unlikes a song, saves or removes an album, follows or unfollows an artist.
    pub async fn set_saved(&self, uri: &str, saved: bool) -> Result<(), String> {
        let _turn = self.edits.lock().await;
        let body = json!({
            "username": self.username().await?,
            "set": collection_set(uri),
            "items": [{ "uri": uri, "added_at": now().as_secs(), "is_removed": !saved }],
            "client_update_id": format!("{:016x}", getrandom::u64().unwrap_or_default()),
        });
        // The reply is empty.
        self.fetch(self.http.post(format!("{SPCLIENT}/collection/v2/write")).json(&body)).await.map(drop)
    }

    async fn rootlist_path(&self) -> Result<String, String> {
        Ok(format!("/playlist/v2/user/{}/rootlist", self.username().await?))
    }

    /// Applies one operation to a playlist (or the list of playlists), one change at a time.
    /// `op` sees the current songs if `with_songs` is set, and returns `None` to leave things
    /// as they are, which makes this return false.
    async fn change(
        &self,
        path: &str,
        with_songs: bool,
        op: impl Fn(&[String]) -> Result<Option<Value>, String>,
    ) -> Result<bool, String> {
        let _turn = self.edits.lock().await;
        let mut attempt = 1;
        loop {
            // The change has to name the revision it was made against; without one Spotify
            // can apply it to an old version of the list and lose songs.
            let (revision, songs) = self.snapshot(path, with_songs).await?;
            let Some(op) = op(&songs)? else { return Ok(false) };
            let body = json!({
                "baseRevision": revision,
                "deltas": [{ "ops": [op], "info": { "source": { "client": "WEBPLAYER" } } }],
            });
            let resp = self
                .http
                .post(format!("{SPCLIENT}{path}/changes"))
                .bearer_auth(self.auth.access_token().await?)
                .header("Accept", "application/json")
                .json(&body)
                .send()
                .await
                .map_err(|e| format!("network error: {e}"))?;
            match resp.status() {
                status if status.is_success() => return Ok(true),
                StatusCode::SERVICE_UNAVAILABLE if attempt < ATTEMPTS => {
                    attempt += 1;
                    tokio::time::sleep(SETTLE).await;
                }
                status => return Err(format!("Spotify returned {status}")),
            }
        }
    }

    /// A list's revision and, if asked for, everything on it in order.
    async fn snapshot(&self, path: &str, with_songs: bool) -> Result<(String, Vec<String>), String> {
        let first = if with_songs { path.to_string() } else { format!("{path}?from=0&length=1") };
        let mut list = self.get(&first).await?;
        let revision = list["revision"].as_str().ok_or("Spotify didn't give the list's revision")?.to_string();
        let mut songs = Vec::new();
        while with_songs {
            let items = list["contents"]["items"].as_array().map(Vec::as_slice).unwrap_or_default();
            // Positions matter, so entries that aren't songs are kept too.
            songs.extend(items.iter().map(|i| i["uri"].as_str().unwrap_or("").to_string()));
            if !list["contents"]["truncated"].as_bool().unwrap_or(false) || items.is_empty() {
                break;
            }
            list = self.get(&format!("{path}?from={}&length={PAGE}", songs.len())).await?;
        }
        Ok((revision, songs))
    }
}

fn playlist_path(uri: &str) -> Result<String, String> {
    uri.strip_prefix("spotify:playlist:")
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map(|id| format!("/playlist/v2/playlist/{id}"))
        .ok_or_else(|| "not a playlist link".into())
}

/// Artists are followed in a set of their own; liked songs and saved albums share one.
fn collection_set(uri: &str) -> &'static str {
    if uri.starts_with("spotify:artist:") { "artist" } else { "collection" }
}

fn now() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
}

/// `place` is "addFirst" or "addLast".
fn add_op(uri: &str, place: &str) -> Value {
    let item = json!({ "uri": uri, "attributes": { "timestamp": now().as_millis().to_string() } });
    let mut add = json!({ "items": [item] });
    add[place] = true.into();
    json!({ "kind": "ADD", "add": add })
}

fn name_op(name: &str) -> Value {
    json!({ "kind": "UPDATE_LIST_ATTRIBUTES", "updateListAttributes": { "newAttributes": { "values": { "name": name } } } })
}

/// Where the `nth` copy (from 0) of a song is on a list.
pub fn nth_position(songs: &[String], uri: &str, nth: usize) -> Option<usize> {
    songs.iter().enumerate().filter(|(_, s)| *s == uri).nth(nth).map(|(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_right_copy_of_a_song() {
        let songs = ["a", "b", "a"].map(String::from);
        assert_eq!(nth_position(&songs, "a", 0), Some(0));
        assert_eq!(nth_position(&songs, "a", 1), Some(2));
        assert_eq!(nth_position(&songs, "a", 2), None);
        assert_eq!(nth_position(&songs, "c", 0), None);
    }

    #[test]
    fn only_playlist_links_become_paths() {
        assert_eq!(playlist_path("spotify:playlist:abc123").as_deref(), Ok("/playlist/v2/playlist/abc123"));
        assert!(playlist_path("spotify:playlist:../evil").is_err());
        assert!(playlist_path("spotify:album:abc").is_err());
    }

    #[test]
    fn songs_are_added_at_the_asked_end() {
        let op = add_op("spotify:track:x", "addLast");
        assert_eq!(op["add"]["addLast"], true);
        assert_eq!(op["add"]["items"][0]["uri"], "spotify:track:x");
        assert!(op["add"].get("addFirst").is_none());
    }
}
