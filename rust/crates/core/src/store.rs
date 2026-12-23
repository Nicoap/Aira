use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::models::{
    offline_retry_backoff_secs, outbox_backoff_secs, Card, CardKind, DownloadRecord,
    FollowedArtist, GoogleAccount, LikeStatus, LocalPlaylistRemoteLink, LocalPlaylistSummary,
    LocalPlaylistSyncState, OfflinePlaylistProgress, OfflinePlaylistTrack, PlaylistSyncTask,
    RemoteAction, RemoteOutboxEntry, RemoteTargetKind, TopAlbum, TopArtist, Track,
};

pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Не удалось создать каталог {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("Не удалось открыть базу {}", path.display()))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA temp_store = MEMORY;
            PRAGMA cache_size = -4000;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS liked (
                video_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                artists TEXT NOT NULL,
                album TEXT,
                duration_secs INTEGER,
                thumbnail TEXT,
                rating TEXT NOT NULL DEFAULT 'LIKE',
                liked_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS recent (
                video_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                artists TEXT NOT NULL,
                album TEXT,
                duration_secs INTEGER,
                thumbnail TEXT,
                played_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS local_playlists (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS local_playlist_tracks (
                playlist_id INTEGER NOT NULL,
                video_id TEXT NOT NULL,
                title TEXT NOT NULL,
                artists TEXT NOT NULL,
                album TEXT,
                duration_secs INTEGER,
                thumbnail TEXT,
                position INTEGER NOT NULL,
                added_at INTEGER NOT NULL,
                PRIMARY KEY (playlist_id, video_id),
                FOREIGN KEY (playlist_id) REFERENCES local_playlists(id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS search_history (
                query TEXT PRIMARY KEY,
                searched_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS followed_artists (
                artist_id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                thumbnail TEXT,
                followed_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS play_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                video_id TEXT NOT NULL,
                title TEXT NOT NULL,
                artists TEXT NOT NULL,
                album TEXT,
                duration_secs INTEGER,
                thumbnail TEXT,
                played_at INTEGER NOT NULL,
                played_ms INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS downloads (
                video_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                artists TEXT NOT NULL,
                album TEXT,
                duration_secs INTEGER,
                thumbnail TEXT,
                file_path TEXT NOT NULL,
                quality TEXT NOT NULL,
                downloaded_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS lyrics_cache (
                track_id TEXT NOT NULL,
                provider TEXT NOT NULL,
                body TEXT NOT NULL,
                synced TEXT,
                footer TEXT,
                fetched_at INTEGER NOT NULL,
                PRIMARY KEY (track_id, provider)
            );
            CREATE TABLE IF NOT EXISTS google_accounts (
                email TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                thumbnail_url TEXT NOT NULL DEFAULT '',
                cookie TEXT NOT NULL,
                page_id TEXT NOT NULL DEFAULT '',
                is_used INTEGER NOT NULL DEFAULT 0,
                added_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS rating_outbox (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                target_kind TEXT NOT NULL,
                target_id TEXT NOT NULL,
                action TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                next_attempt_at INTEGER NOT NULL DEFAULT 0,
                last_error TEXT,
                UNIQUE(target_kind, target_id)
            );
            CREATE TABLE IF NOT EXISTS saved_albums (
                album_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                subtitle TEXT NOT NULL DEFAULT '',
                thumbnail TEXT,
                playlist_id TEXT,
                position INTEGER NOT NULL DEFAULT 0,
                saved_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS album_playlist_ids (
                album_id TEXT PRIMARY KEY,
                playlist_id TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS track_albums (
                video_id TEXT PRIMARY KEY,
                album TEXT,
                album_id TEXT,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS saved_playlists (
                playlist_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                subtitle TEXT NOT NULL DEFAULT '',
                thumbnail TEXT,
                position INTEGER NOT NULL DEFAULT 0,
                saved_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS saved_tracks (
                video_id TEXT PRIMARY KEY,
                title TEXT NOT NULL,
                artists TEXT NOT NULL DEFAULT '',
                album TEXT,
                duration_secs INTEGER,
                thumbnail TEXT,
                position INTEGER NOT NULL DEFAULT 0,
                saved_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS offline_playlist_tracks (
                playlist_id TEXT NOT NULL,
                playlist_title TEXT NOT NULL DEFAULT '',
                video_id TEXT NOT NULL,
                title TEXT NOT NULL,
                artists TEXT NOT NULL DEFAULT '',
                album TEXT,
                album_id TEXT,
                duration_secs INTEGER,
                thumbnail TEXT,
                state TEXT NOT NULL DEFAULT 'pending',
                attempts INTEGER NOT NULL DEFAULT 0,
                next_attempt_at INTEGER NOT NULL DEFAULT 0,
                last_error TEXT,
                added_at INTEGER NOT NULL,
                PRIMARY KEY (playlist_id, video_id)
            );
            CREATE INDEX IF NOT EXISTS idx_offline_playlist_due
                ON offline_playlist_tracks(state, next_attempt_at);
            CREATE INDEX IF NOT EXISTS idx_play_history_played_at
                ON play_history(played_at);
            CREATE INDEX IF NOT EXISTS idx_play_history_video_id
                ON play_history(video_id);
            CREATE INDEX IF NOT EXISTS idx_rating_outbox_due
                ON rating_outbox(next_attempt_at);
            CREATE TABLE IF NOT EXISTS local_playlist_remote (
                local_playlist_id INTEGER PRIMARY KEY,
                remote_playlist_id TEXT NOT NULL,
                synced_name TEXT NOT NULL DEFAULT '',
                synced_description TEXT NOT NULL DEFAULT '',
                linked_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS playlist_sync_outbox (
                local_playlist_id INTEGER PRIMARY KEY,
                task_kind TEXT NOT NULL,
                remote_playlist_id TEXT,
                title TEXT NOT NULL DEFAULT '',
                description TEXT NOT NULL DEFAULT '',
                track_ids TEXT NOT NULL DEFAULT '[]',
                revision INTEGER NOT NULL DEFAULT 1,
                created_at INTEGER NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                next_attempt_at INTEGER NOT NULL DEFAULT 0,
                last_error TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_playlist_sync_due
                ON playlist_sync_outbox(next_attempt_at);
            ",
        )?;
        // Older databases only had the boolean `liked` table. Add the rating
        // column in place so LIKE/DISLIKE share one row per track.
        let has_rating = {
            let mut stmt = conn.prepare("PRAGMA table_info(liked)")?;
            let mut found = false;
            let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
            for col in rows {
                if col?.eq_ignore_ascii_case("rating") {
                    found = true;
                    break;
                }
            }
            found
        };
        if !has_rating {
            conn.execute_batch(
                "ALTER TABLE liked ADD COLUMN rating TEXT NOT NULL DEFAULT 'LIKE';",
            )?;
        }
        Ok(Self { conn })
    }

    /// Remember the album name/id discovered for a track (from catalog parsing or
    /// YouTube Music watch-next enrichment). Existing non-empty values are kept when
    /// the new value is empty, so partial updates never erase a known album.
    pub fn remember_track_album(&self, track: &Track) -> Result<()> {
        self.remember_track_album_parts(
            &track.id,
            track.album.as_deref(),
            track.album_id.as_deref(),
        )
    }

    pub fn remember_track_album_parts(
        &self,
        video_id: &str,
        album: Option<&str>,
        album_id: Option<&str>,
    ) -> Result<()> {
        let video_id = video_id.trim();
        if video_id.is_empty() {
            return Ok(());
        }
        let album = album.map(str::trim).filter(|s| !s.is_empty());
        let album_id = album_id.map(str::trim).filter(|s| !s.is_empty());
        if album.is_none() && album_id.is_none() {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO track_albums (video_id, album, album_id, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(video_id) DO UPDATE SET
                album = COALESCE(NULLIF(TRIM(excluded.album), ''), track_albums.album),
                album_id = COALESCE(NULLIF(TRIM(excluded.album_id), ''), track_albums.album_id),
                updated_at = excluded.updated_at",
            params![video_id, album, album_id, now()],
        )?;
        Ok(())
    }

    /// Persist the album names/ids for a whole queue in one transaction.
    /// Calling `remember_track_album` per row from the UI tick issued hundreds of
    /// individual autocommit writes every queue autosave; one prepared batch keeps
    /// the UI thread responsive while preserving the same upsert semantics.
    pub fn remember_track_albums(&self, tracks: &[Track]) -> Result<()> {
        if tracks.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO track_albums (video_id, album, album_id, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(video_id) DO UPDATE SET
                    album = COALESCE(NULLIF(TRIM(excluded.album), ''), track_albums.album),
                    album_id = COALESCE(NULLIF(TRIM(excluded.album_id), ''), track_albums.album_id),
                    updated_at = excluded.updated_at",
            )?;
            let now = now();
            for track in tracks {
                let video_id = track.id.trim();
                if video_id.is_empty() {
                    continue;
                }
                let album = track
                    .album
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let album_id = track
                    .album_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if album.is_none() && album_id.is_none() {
                    continue;
                }
                stmt.execute(params![video_id, album, album_id, now])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Snapshot every stored rating keyed by video id. List/shelf rebuilds use this
    /// instead of issuing two SQLite point queries per row on the UI thread.
    pub fn all_ratings(&self) -> Result<HashMap<String, LikeStatus>> {
        let mut stmt = self
            .conn
            .prepare("SELECT video_id, rating FROM liked WHERE rating != 'NONE'")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                LikeStatus::from_storage_str(&row.get::<_, String>(1)?),
            ))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (id, rating) = row?;
            if rating != LikeStatus::None {
                out.insert(id, rating);
            }
        }
        Ok(out)
    }

    /// Fill missing `album` / `album_id` fields of a track from the local album map.
    /// Returns true when at least one field changed.
    pub fn hydrate_track_album(&self, track: &mut Track) -> bool {
        let album_missing = track
            .album
            .as_deref()
            .map(str::trim)
            .map(str::is_empty)
            .unwrap_or(true);
        let album_id_missing = track
            .album_id
            .as_deref()
            .map(str::trim)
            .map(str::is_empty)
            .unwrap_or(true);
        if !album_missing && !album_id_missing {
            return false;
        }
        let Ok(Some((album, album_id))) = self.track_album_lookup(&track.id) else {
            return false;
        };
        let mut changed = false;
        if album_missing {
            if let Some(album) = album {
                track.album = Some(album);
                changed = true;
            }
        }
        if album_id_missing {
            if let Some(album_id) = album_id {
                track.album_id = Some(album_id);
                changed = true;
            }
        }
        changed
    }

    fn hydrate_tracks(&self, tracks: &mut [Track]) {
        for track in tracks {
            self.hydrate_track_album(track);
        }
    }

    fn track_album_lookup(
        &self,
        video_id: &str,
    ) -> Result<Option<(Option<String>, Option<String>)>> {
        let video_id = video_id.trim();
        if video_id.is_empty() {
            return Ok(None);
        }
        self.conn
            .query_row(
                "SELECT NULLIF(TRIM(album), ''), NULLIF(TRIM(album_id), '') FROM track_albums WHERE video_id = ?1",
                params![video_id],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn is_liked(&self, video_id: &str) -> bool {
        self.rating_of(video_id) == LikeStatus::Like
    }

    pub fn is_disliked(&self, video_id: &str) -> bool {
        self.rating_of(video_id) == LikeStatus::Dislike
    }

    /// Current local rating for a track (`None` = unrated).
    pub fn rating_of(&self, video_id: &str) -> LikeStatus {
        self.conn
            .query_row(
                "SELECT rating FROM liked WHERE video_id = ?1",
                params![video_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .map(|value| LikeStatus::from_storage_str(&value))
            .unwrap_or(LikeStatus::None)
    }

    pub fn set_rating(&self, track: &Track, rating: LikeStatus) -> Result<()> {
        self.set_rating_at(track, rating, now())
    }

    /// Set a rating with an explicit timestamp (used by tests and timestamp-preserving restores).
    pub fn set_rating_at(&self, track: &Track, rating: LikeStatus, updated_at: i64) -> Result<()> {
        match rating.as_storage_str() {
            Some(stored) => {
                let _ = self.remember_track_album(track);
                self.conn.execute(
                    "INSERT INTO liked (video_id, title, artists, album, duration_secs, thumbnail, rating, liked_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(video_id) DO UPDATE SET
                        title = excluded.title,
                        artists = excluded.artists,
                        album = excluded.album,
                        duration_secs = excluded.duration_secs,
                        thumbnail = excluded.thumbnail,
                        rating = excluded.rating,
                        liked_at = excluded.liked_at",
                    params![
                        track.id,
                        track.title,
                        track.artists,
                        track.album,
                        track.duration_secs,
                        track.thumbnail,
                        stored,
                        updated_at
                    ],
                )?;
            }
            None => {
                self.conn
                    .execute("DELETE FROM liked WHERE video_id = ?1", params![track.id])?;
            }
        }
        Ok(())
    }

    /// Compatibility helper for the existing backup/liked-only paths.
    pub fn set_liked(&self, track: &Track, liked: bool) -> Result<()> {
        if liked {
            self.set_rating(track, LikeStatus::Like)
        } else {
            self.conn.execute(
                "DELETE FROM liked WHERE video_id = ?1 AND rating = 'LIKE'",
                params![track.id],
            )?;
            Ok(())
        }
    }

    pub fn liked_tracks(&self, limit: i64) -> Result<Vec<Track>> {
        let mut stmt = self.conn.prepare(
            "SELECT video_id, title, artists, album, duration_secs, thumbnail
             FROM liked WHERE rating = 'LIKE' ORDER BY liked_at DESC, rowid DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], row_to_track)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        self.hydrate_tracks(&mut out);
        Ok(out)
    }

    /// Timestamp of the local liked row (used to avoid dropping a like that was
    /// made while a remote library sync was already in flight).
    pub fn liked_at(&self, video_id: &str) -> Option<i64> {
        self.conn
            .query_row(
                "SELECT liked_at FROM liked WHERE video_id = ?1 AND rating = 'LIKE'",
                params![video_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    /// Timestamp of the local rating row regardless of LIKE/DISLIKE (used to
    /// protect local changes made while a remote sync was in flight).
    pub fn rating_at(&self, video_id: &str) -> Option<i64> {
        self.conn
            .query_row(
                "SELECT liked_at FROM liked WHERE video_id = ?1",
                params![video_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn disliked_tracks(&self, limit: i64) -> Result<Vec<Track>> {
        let mut stmt = self.conn.prepare(
            "SELECT video_id, title, artists, album, duration_secs, thumbnail
             FROM liked WHERE rating = 'DISLIKE' ORDER BY liked_at DESC, rowid DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], row_to_track)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        self.hydrate_tracks(&mut out);
        Ok(out)
    }

    // ---- Saved YouTube Music library items (albums / playlists / tracks) ----

    pub fn set_saved_playlist(&self, card: &Card, saved: bool) -> Result<()> {
        if saved {
            self.conn.execute(
                "INSERT INTO saved_playlists (playlist_id, title, subtitle, thumbnail, position, saved_at)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5)
                 ON CONFLICT(playlist_id) DO UPDATE SET
                    title = excluded.title,
                    subtitle = excluded.subtitle,
                    thumbnail = excluded.thumbnail",
                params![card.id, card.title, card.subtitle, card.thumbnail, now()],
            )?;
        } else {
            self.conn.execute(
                "DELETE FROM saved_playlists WHERE playlist_id = ?1",
                params![card.id],
            )?;
        }
        Ok(())
    }

    pub fn upsert_saved_playlist_remote(
        &self,
        card: &Card,
        position: i64,
        saved_at: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO saved_playlists (playlist_id, title, subtitle, thumbnail, position, saved_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(playlist_id) DO UPDATE SET
                title = excluded.title,
                subtitle = excluded.subtitle,
                thumbnail = excluded.thumbnail,
                position = excluded.position",
            params![
                card.id,
                card.title,
                card.subtitle,
                card.thumbnail,
                position,
                saved_at
            ],
        )?;
        Ok(())
    }

    pub fn is_saved_playlist(&self, playlist_id: &str) -> bool {
        self.conn
            .query_row(
                "SELECT 1 FROM saved_playlists WHERE playlist_id = ?1",
                params![playlist_id],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    pub fn saved_playlist_saved_at(&self, playlist_id: &str) -> Option<i64> {
        self.conn
            .query_row(
                "SELECT saved_at FROM saved_playlists WHERE playlist_id = ?1",
                params![playlist_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn saved_playlists(&self, limit: i64) -> Result<Vec<Card>> {
        let mut stmt = self.conn.prepare(
            "SELECT playlist_id, title, subtitle, thumbnail FROM saved_playlists
             ORDER BY position ASC, saved_at DESC, playlist_id ASC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |row| {
            let id: String = row.get(0)?;
            Ok(Card {
                key: format!("playlist:{id}"),
                kind: CardKind::Playlist,
                id,
                title: row.get(1)?,
                subtitle: row.get(2)?,
                thumbnail: row.get(3)?,
                round: false,
                track: None,
                playlist_id: None,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn set_saved_album(
        &self,
        card: &Card,
        playlist_id: Option<&str>,
        saved: bool,
    ) -> Result<()> {
        if saved {
            let playlist_id = playlist_id
                .map(normalize_playlist_target_id)
                .filter(|s| !s.is_empty());
            if let Some(pid) = playlist_id.as_deref() {
                self.remember_album_playlist_id(&card.id, pid)?;
            }
            self.conn.execute(
                "INSERT INTO saved_albums (album_id, title, subtitle, thumbnail, playlist_id, position, saved_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6)
                 ON CONFLICT(album_id) DO UPDATE SET
                    title = excluded.title,
                    subtitle = excluded.subtitle,
                    thumbnail = excluded.thumbnail,
                    playlist_id = COALESCE(excluded.playlist_id, saved_albums.playlist_id)",
                params![
                    card.id,
                    card.title,
                    card.subtitle,
                    card.thumbnail,
                    playlist_id,
                    now()
                ],
            )?;
        } else {
            self.conn.execute(
                "DELETE FROM saved_albums WHERE album_id = ?1",
                params![card.id],
            )?;
        }
        Ok(())
    }

    pub fn upsert_saved_album_remote(
        &self,
        card: &Card,
        playlist_id: Option<&str>,
        position: i64,
        saved_at: i64,
    ) -> Result<()> {
        let playlist_id = playlist_id
            .map(normalize_playlist_target_id)
            .filter(|s| !s.is_empty());
        if let Some(pid) = playlist_id.as_deref() {
            self.remember_album_playlist_id(&card.id, pid)?;
        }
        self.conn.execute(
            "INSERT INTO saved_albums (album_id, title, subtitle, thumbnail, playlist_id, position, saved_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(album_id) DO UPDATE SET
                title = excluded.title,
                subtitle = excluded.subtitle,
                thumbnail = excluded.thumbnail,
                playlist_id = COALESCE(excluded.playlist_id, saved_albums.playlist_id),
                position = excluded.position",
            params![
                card.id,
                card.title,
                card.subtitle,
                card.thumbnail,
                playlist_id,
                position,
                saved_at
            ],
        )?;
        Ok(())
    }

    pub fn is_saved_album(&self, album_id: &str) -> bool {
        self.conn
            .query_row(
                "SELECT 1 FROM saved_albums WHERE album_id = ?1",
                params![album_id],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    pub fn saved_album_saved_at(&self, album_id: &str) -> Option<i64> {
        self.conn
            .query_row(
                "SELECT saved_at FROM saved_albums WHERE album_id = ?1",
                params![album_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn saved_album_playlist_id(&self, album_id: &str) -> Option<String> {
        self.conn
            .query_row(
                "SELECT playlist_id FROM saved_albums WHERE album_id = ?1",
                params![album_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// Remember the album's remote `audioPlaylistId` once album details are
    /// loaded so save/un-save writes and reconciliation can address the correct
    /// playlist target even after the local saved-album row is removed.
    pub fn remember_album_playlist_id(&self, album_id: &str, playlist_id: &str) -> Result<()> {
        let album_id = album_id.trim();
        let playlist_id = normalize_playlist_target_id(playlist_id);
        if album_id.is_empty() || playlist_id.is_empty() {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO album_playlist_ids (album_id, playlist_id, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(album_id) DO UPDATE SET
                playlist_id = excluded.playlist_id,
                updated_at = excluded.updated_at",
            params![album_id, playlist_id, now()],
        )?;
        Ok(())
    }

    pub fn album_playlist_id(&self, album_id: &str) -> Option<String> {
        self.conn
            .query_row(
                "SELECT playlist_id FROM album_playlist_ids WHERE album_id = ?1",
                params![album_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    /// Remember the album's remote `audioPlaylistId` once album details are
    /// loaded so a later save/un-save can address the correct playlist target.
    pub fn update_saved_album_playlist_id(&self, album_id: &str, playlist_id: &str) -> Result<()> {
        let playlist_id = normalize_playlist_target_id(playlist_id);
        if playlist_id.is_empty() {
            return Ok(());
        }
        self.remember_album_playlist_id(album_id, &playlist_id)?;
        self.conn.execute(
            "UPDATE saved_albums SET playlist_id = ?1 WHERE album_id = ?2",
            params![playlist_id, album_id],
        )?;
        Ok(())
    }

    pub fn saved_albums(&self, limit: i64) -> Result<Vec<Card>> {
        let mut stmt = self.conn.prepare(
            "SELECT album_id, title, subtitle, thumbnail, playlist_id FROM saved_albums
             ORDER BY position ASC, saved_at DESC, album_id ASC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |row| {
            let id: String = row.get(0)?;
            Ok(Card {
                key: format!("album:{id}"),
                kind: CardKind::Album,
                id,
                title: row.get(1)?,
                subtitle: row.get(2)?,
                thumbnail: row.get(3)?,
                round: false,
                track: None,
                playlist_id: row.get(4)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn set_saved_track(&self, track: &Track, saved: bool) -> Result<()> {
        if saved {
            let _ = self.remember_track_album(track);
            self.conn.execute(
                "INSERT INTO saved_tracks
                    (video_id, title, artists, album, duration_secs, thumbnail, position, saved_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)
                 ON CONFLICT(video_id) DO UPDATE SET
                    title = excluded.title,
                    artists = excluded.artists,
                    album = excluded.album,
                    duration_secs = excluded.duration_secs,
                    thumbnail = excluded.thumbnail",
                params![
                    track.id,
                    track.title,
                    track.artists,
                    track.album,
                    track.duration_secs,
                    track.thumbnail,
                    now()
                ],
            )?;
        } else {
            self.conn.execute(
                "DELETE FROM saved_tracks WHERE video_id = ?1",
                params![track.id],
            )?;
        }
        Ok(())
    }

    pub fn upsert_saved_track_remote(
        &self,
        track: &Track,
        position: i64,
        saved_at: i64,
    ) -> Result<()> {
        let _ = self.remember_track_album(track);
        self.conn.execute(
            "INSERT INTO saved_tracks
                (video_id, title, artists, album, duration_secs, thumbnail, position, saved_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(video_id) DO UPDATE SET
                title = excluded.title,
                artists = excluded.artists,
                album = excluded.album,
                duration_secs = excluded.duration_secs,
                thumbnail = excluded.thumbnail,
                position = excluded.position",
            params![
                track.id,
                track.title,
                track.artists,
                track.album,
                track.duration_secs,
                track.thumbnail,
                position,
                saved_at
            ],
        )?;
        Ok(())
    }

    pub fn is_saved_track(&self, video_id: &str) -> bool {
        self.conn
            .query_row(
                "SELECT 1 FROM saved_tracks WHERE video_id = ?1",
                params![video_id],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    pub fn saved_track_saved_at(&self, video_id: &str) -> Option<i64> {
        self.conn
            .query_row(
                "SELECT saved_at FROM saved_tracks WHERE video_id = ?1",
                params![video_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn saved_tracks(&self, limit: i64) -> Result<Vec<Track>> {
        let mut stmt = self.conn.prepare(
            "SELECT video_id, title, artists, album, duration_secs, thumbnail
             FROM saved_tracks
             ORDER BY position ASC, saved_at DESC, video_id ASC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], row_to_track)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        self.hydrate_tracks(&mut out);
        Ok(out)
    }

    // ---- Durable local -> YouTube Music write outbox ----

    fn normalize_outbox_target(kind: RemoteTargetKind, target_id: &str) -> String {
        let trimmed = target_id.trim();
        match kind {
            RemoteTargetKind::Playlist => normalize_playlist_target_id(trimmed),
            _ => trimmed.to_string(),
        }
    }

    pub fn enqueue_remote_write(
        &self,
        kind: RemoteTargetKind,
        target_id: &str,
        action: RemoteAction,
    ) -> Result<()> {
        self.enqueue_remote_write_at(kind, target_id, action, now())
    }

    /// Enqueue (or replace) the pending action for a target with an explicit timestamp.
    /// Re-queuing resets attempts/backoff so a fresh user change is attempted immediately.
    pub fn enqueue_remote_write_at(
        &self,
        kind: RemoteTargetKind,
        target_id: &str,
        action: RemoteAction,
        created_at: i64,
    ) -> Result<()> {
        let target_id = Self::normalize_outbox_target(kind, target_id);
        if target_id.is_empty() {
            return Err(anyhow!("Cannot queue a remote write for an empty id"));
        }
        self.conn.execute(
            "INSERT INTO rating_outbox
                (target_kind, target_id, action, created_at, attempts, next_attempt_at, last_error)
             VALUES (?1, ?2, ?3, ?4, 0, ?4, NULL)
             ON CONFLICT(target_kind, target_id) DO UPDATE SET
                action = excluded.action,
                created_at = excluded.created_at,
                attempts = 0,
                next_attempt_at = excluded.next_attempt_at,
                last_error = NULL",
            params![kind.as_str(), target_id, action.as_str(), created_at],
        )?;
        Ok(())
    }

    fn row_to_outbox_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<RemoteOutboxEntry> {
        let kind_raw: String = row.get(1)?;
        let action_raw: String = row.get(3)?;
        Ok(RemoteOutboxEntry {
            id: row.get(0)?,
            kind: RemoteTargetKind::parse(&kind_raw).unwrap_or(RemoteTargetKind::Video),
            target_id: row.get(2)?,
            action: RemoteAction::parse(&action_raw).unwrap_or(RemoteAction::None),
            created_at: row.get(4)?,
            attempts: row.get(5)?,
            next_attempt_at: row.get(6)?,
            last_error: row.get(7)?,
        })
    }

    pub fn pending_remote_writes(&self) -> Result<Vec<RemoteOutboxEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, target_kind, target_id, action, created_at, attempts, next_attempt_at, last_error
             FROM rating_outbox ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([], Self::row_to_outbox_entry)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn due_remote_writes(&self, now_ts: i64, limit: i64) -> Result<Vec<RemoteOutboxEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, target_kind, target_id, action, created_at, attempts, next_attempt_at, last_error
             FROM rating_outbox
             WHERE next_attempt_at <= ?1
             ORDER BY created_at ASC, id ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now_ts, limit], Self::row_to_outbox_entry)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn next_remote_write_due_at(&self) -> Option<i64> {
        self.conn
            .query_row(
                "SELECT MIN(next_attempt_at) FROM rating_outbox",
                [],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten()
    }

    pub fn pending_remote_targets(&self, kind: RemoteTargetKind) -> Result<HashSet<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT target_id FROM rating_outbox WHERE target_kind = ?1")?;
        let rows = stmt.query_map(params![kind.as_str()], |row| row.get::<_, String>(0))?;
        let mut out = HashSet::new();
        for row in rows {
            out.insert(row?);
        }
        Ok(out)
    }

    pub fn has_pending_remote_write(&self, kind: RemoteTargetKind, target_id: &str) -> bool {
        let target_id = Self::normalize_outbox_target(kind, target_id);
        self.conn
            .query_row(
                "SELECT 1 FROM rating_outbox WHERE target_kind = ?1 AND target_id = ?2",
                params![kind.as_str(), target_id],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    pub fn pending_remote_action(
        &self,
        kind: RemoteTargetKind,
        target_id: &str,
    ) -> Option<RemoteAction> {
        let target_id = Self::normalize_outbox_target(kind, target_id);
        self.conn
            .query_row(
                "SELECT action FROM rating_outbox WHERE target_kind = ?1 AND target_id = ?2",
                params![kind.as_str(), target_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|raw| RemoteAction::parse(&raw))
    }

    /// Remove an acknowledged outbox entry only when its action still matches
    /// (a newer click while the request was in flight must not be discarded).
    pub fn ack_remote_write(&self, id: i64, action: RemoteAction) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM rating_outbox WHERE id = ?1 AND action = ?2",
            params![id, action.as_str()],
        )?;
        Ok(changed > 0)
    }

    /// Record a failed write and schedule an exponential backoff retry.
    pub fn fail_remote_write(
        &self,
        id: i64,
        action: RemoteAction,
        error: &str,
        now_ts: i64,
    ) -> Result<bool> {
        let attempts: Option<i64> = self
            .conn
            .query_row(
                "SELECT attempts FROM rating_outbox WHERE id = ?1 AND action = ?2",
                params![id, action.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        let Some(attempts) = attempts else {
            return Ok(false);
        };
        let next_attempts = attempts.saturating_add(1);
        let next_attempt_at = now_ts.saturating_add(outbox_backoff_secs(next_attempts));
        let message: String = error.chars().take(300).collect();
        let changed = self.conn.execute(
            "UPDATE rating_outbox
             SET attempts = ?1, next_attempt_at = ?2, last_error = ?3
             WHERE id = ?4 AND action = ?5",
            params![next_attempts, next_attempt_at, message, id, action.as_str()],
        )?;
        Ok(changed > 0)
    }

    pub fn clear_remote_writes(&self, kind: Option<RemoteTargetKind>) -> Result<()> {
        match kind {
            Some(kind) => {
                self.conn.execute(
                    "DELETE FROM rating_outbox WHERE target_kind = ?1",
                    params![kind.as_str()],
                )?;
            }
            None => {
                self.conn.execute("DELETE FROM rating_outbox", [])?;
            }
        }
        Ok(())
    }

    // ---- Durable local playlist -> YouTube Music remote mapping/outbox ----

    pub fn local_playlist_remote_link(&self, local_id: i64) -> Option<LocalPlaylistRemoteLink> {
        self.conn
            .query_row(
                "SELECT local_playlist_id, remote_playlist_id, synced_name, synced_description
                 FROM local_playlist_remote WHERE local_playlist_id = ?1",
                params![local_id],
                |row| {
                    Ok(LocalPlaylistRemoteLink {
                        local_playlist_id: row.get(0)?,
                        remote_playlist_id: row.get(1)?,
                        synced_name: row.get(2)?,
                        synced_description: row.get(3)?,
                    })
                },
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn local_playlist_remote_id(&self, local_id: i64) -> Option<String> {
        self.local_playlist_remote_link(local_id)
            .map(|link| link.remote_playlist_id)
    }

    pub fn local_playlist_exists(&self, local_id: i64) -> bool {
        self.conn
            .query_row(
                "SELECT 1 FROM local_playlists WHERE id = ?1",
                params![local_id],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    /// Persist the local -> remote playlist mapping immediately after the remote
    /// playlist exists. Idempotent: never overwrites an existing different remote id
    /// unless `replace` semantics are intended; callers check the link first.
    pub fn link_local_playlist_remote(
        &self,
        local_id: i64,
        remote_id: &str,
        synced_name: &str,
        synced_description: Option<&str>,
    ) -> Result<()> {
        let remote_id = normalize_playlist_target_id(remote_id);
        if remote_id.is_empty() {
            return Err(anyhow!("Cannot link an empty remote playlist id"));
        }
        self.conn.execute(
            "INSERT INTO local_playlist_remote
                (local_playlist_id, remote_playlist_id, synced_name, synced_description, linked_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(local_playlist_id) DO UPDATE SET
                remote_playlist_id = excluded.remote_playlist_id,
                synced_name = excluded.synced_name,
                synced_description = excluded.synced_description,
                linked_at = excluded.linked_at",
            params![
                local_id,
                remote_id,
                synced_name,
                synced_description.unwrap_or(""),
                now()
            ],
        )?;
        Ok(())
    }

    /// Remove the mapping and cancel any pending sync task without touching the
    /// remote playlist (local playlist stays and can be saved again later).
    pub fn unlink_local_playlist_remote(&self, local_id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM local_playlist_remote WHERE local_playlist_id = ?1",
            params![local_id],
        )?;
        self.conn.execute(
            "DELETE FROM playlist_sync_outbox WHERE local_playlist_id = ?1",
            params![local_id],
        )?;
        Ok(())
    }

    /// Clear every mapping and pending playlist task (logout / account switch).
    pub fn clear_playlist_sync_data(&self) -> Result<()> {
        self.conn.execute("DELETE FROM playlist_sync_outbox", [])?;
        self.conn.execute("DELETE FROM local_playlist_remote", [])?;
        Ok(())
    }

    fn row_to_playlist_sync_task(row: &rusqlite::Row<'_>) -> rusqlite::Result<PlaylistSyncTask> {
        let track_ids_raw: String = row.get(5)?;
        let track_ids: Vec<String> = serde_json::from_str(&track_ids_raw).unwrap_or_default();
        Ok(PlaylistSyncTask {
            local_playlist_id: row.get(0)?,
            kind: row.get(1)?,
            remote_playlist_id: row.get(2)?,
            title: row.get(3)?,
            description: row.get(4)?,
            track_ids,
            revision: row.get(6)?,
            created_at: row.get(7)?,
            attempts: row.get(8)?,
            next_attempt_at: row.get(9)?,
            last_error: row.get(10)?,
        })
    }

    fn enqueue_playlist_sync_task(
        &self,
        local_id: i64,
        kind: &str,
        remote_id: Option<&str>,
        title: &str,
        description: &str,
        track_ids: &[String],
        created_at: i64,
    ) -> Result<i64> {
        let existing: Option<i64> = self
            .conn
            .query_row(
                "SELECT revision FROM playlist_sync_outbox WHERE local_playlist_id = ?1",
                params![local_id],
                |row| row.get(0),
            )
            .optional()?;
        let revision = existing.unwrap_or(0).saturating_add(1);
        let track_ids_json = serde_json::to_string(track_ids).unwrap_or_else(|_| "[]".into());
        self.conn.execute(
            "INSERT INTO playlist_sync_outbox
                (local_playlist_id, task_kind, remote_playlist_id, title, description,
                 track_ids, revision, created_at, attempts, next_attempt_at, last_error)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?8, NULL)
             ON CONFLICT(local_playlist_id) DO UPDATE SET
                task_kind = excluded.task_kind,
                remote_playlist_id = excluded.remote_playlist_id,
                title = excluded.title,
                description = excluded.description,
                track_ids = excluded.track_ids,
                revision = excluded.revision,
                created_at = excluded.created_at,
                attempts = 0,
                next_attempt_at = excluded.next_attempt_at,
                last_error = NULL",
            params![
                local_id,
                kind,
                remote_id,
                title,
                description,
                track_ids_json,
                revision,
                created_at
            ],
        )?;
        Ok(revision)
    }

    /// Snapshot a local playlist (name + ordered track ids) into the durable sync
    /// outbox. Creates a `create` task when not linked to YouTube yet and a `sync`
    /// task when linked. Returns the new task revision, or `None` if the local
    /// playlist no longer exists.
    pub fn enqueue_local_playlist_sync(&self, local_id: i64) -> Result<Option<i64>> {
        let title: Option<String> = self
            .conn
            .query_row(
                "SELECT name FROM local_playlists WHERE id = ?1",
                params![local_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(title) = title else {
            return Ok(None);
        };
        let track_ids: Vec<String> = self
            .local_playlist_tracks(local_id)?
            .into_iter()
            .map(|track| track.id)
            .collect();
        let link = self.local_playlist_remote_link(local_id);
        let (kind, remote_id) = match link {
            Some(link) => ("sync", Some(link.remote_playlist_id)),
            None => ("create", None),
        };
        let description = String::new();
        let revision = self.enqueue_playlist_sync_task(
            local_id,
            kind,
            remote_id.as_deref(),
            &title,
            &description,
            &track_ids,
            now(),
        )?;
        Ok(Some(revision))
    }

    /// Auto-sync hook for a mutation of a local playlist: only enqueues when the
    /// playlist is already linked or a create/sync task is pending. Plain local
    /// playlists are never uploaded implicitly.
    pub fn mark_local_playlist_dirty(&self, local_id: i64) -> Result<Option<i64>> {
        let link = self.local_playlist_remote_link(local_id);
        let pending_kind: Option<String> = self
            .conn
            .query_row(
                "SELECT task_kind FROM playlist_sync_outbox WHERE local_playlist_id = ?1",
                params![local_id],
                |row| row.get(0),
            )
            .optional()?;
        let tracked =
            link.is_some() || matches!(pending_kind.as_deref(), Some("create") | Some("sync"));
        if !tracked {
            return Ok(None);
        }
        self.enqueue_local_playlist_sync(local_id)
    }

    /// Delete a local playlist while keeping remote sync consistent: a linked
    /// playlist queues a remote `delete` task; an unlinked playlist with a pending
    /// `create` task cancels that task. Returns the delete task revision, if any.
    pub fn delete_local_playlist_with_sync_cleanup(&self, local_id: i64) -> Result<Option<i64>> {
        let link = self.local_playlist_remote_link(local_id);
        let revision = match link {
            Some(link) => {
                self.conn.execute(
                    "DELETE FROM local_playlist_remote WHERE local_playlist_id = ?1",
                    params![local_id],
                )?;
                Some(self.enqueue_playlist_sync_task(
                    local_id,
                    "delete",
                    Some(&link.remote_playlist_id),
                    "",
                    "",
                    &[],
                    now(),
                )?)
            }
            None => {
                self.conn.execute(
                    "DELETE FROM playlist_sync_outbox WHERE local_playlist_id = ?1",
                    params![local_id],
                )?;
                None
            }
        };
        self.delete_playlist(local_id)?;
        Ok(revision)
    }

    pub fn local_playlist_sync_task(&self, local_id: i64) -> Option<PlaylistSyncTask> {
        self.conn
            .query_row(
                "SELECT local_playlist_id, task_kind, remote_playlist_id, title, description,
                        track_ids, revision, created_at, attempts, next_attempt_at, last_error
                 FROM playlist_sync_outbox WHERE local_playlist_id = ?1",
                params![local_id],
                Self::row_to_playlist_sync_task,
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn local_playlist_sync_state(&self, local_id: i64) -> LocalPlaylistSyncState {
        let link = self.local_playlist_remote_link(local_id);
        let task = self.local_playlist_sync_task(local_id);
        LocalPlaylistSyncState {
            remote_playlist_id: link
                .as_ref()
                .map(|l| l.remote_playlist_id.clone())
                .or_else(|| {
                    task.as_ref().and_then(|t| {
                        if t.kind == "create" {
                            None
                        } else {
                            t.remote_playlist_id.clone()
                        }
                    })
                }),
            pending: task.is_some(),
            pending_kind: task.as_ref().map(|t| t.kind.clone()),
            last_error: task.as_ref().and_then(|t| t.last_error.clone()),
            attempts: task.as_ref().map(|t| t.attempts).unwrap_or(0),
        }
    }

    pub fn due_playlist_sync_tasks(
        &self,
        now_ts: i64,
        limit: i64,
    ) -> Result<Vec<PlaylistSyncTask>> {
        let mut stmt = self.conn.prepare(
            "SELECT local_playlist_id, task_kind, remote_playlist_id, title, description,
                    track_ids, revision, created_at, attempts, next_attempt_at, last_error
             FROM playlist_sync_outbox
             WHERE next_attempt_at <= ?1
             ORDER BY created_at ASC, local_playlist_id ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now_ts, limit], Self::row_to_playlist_sync_task)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn next_playlist_sync_due_at(&self) -> Option<i64> {
        self.conn
            .query_row(
                "SELECT MIN(next_attempt_at) FROM playlist_sync_outbox",
                [],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten()
    }

    /// Delete an acknowledged playlist sync task only when its revision still
    /// matches (newer local edits bump the revision and must stay queued).
    pub fn ack_playlist_sync(&self, local_id: i64, revision: i64) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM playlist_sync_outbox WHERE local_playlist_id = ?1 AND revision = ?2",
            params![local_id, revision],
        )?;
        Ok(changed > 0)
    }

    /// Acknowledge a successful create/sync: record the remote title (and optional
    /// description) that is now in sync and drop the matching task revision.
    pub fn complete_local_playlist_sync(
        &self,
        local_id: i64,
        revision: i64,
        synced_title: &str,
        synced_description: Option<&str>,
    ) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let changed = self.conn.execute(
            "DELETE FROM playlist_sync_outbox WHERE local_playlist_id = ?1 AND revision = ?2",
            params![local_id, revision],
        )?;
        if changed > 0 {
            if let Some(description) = synced_description {
                self.conn.execute(
                    "UPDATE local_playlist_remote
                     SET synced_name = ?1, synced_description = ?2
                     WHERE local_playlist_id = ?3",
                    params![synced_title, description, local_id],
                )?;
            } else {
                self.conn.execute(
                    "UPDATE local_playlist_remote SET synced_name = ?1
                     WHERE local_playlist_id = ?2",
                    params![synced_title, local_id],
                )?;
            }
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Record a failed playlist sync attempt and schedule exponential backoff.
    /// A stale revision (newer edit already queued) is left untouched.
    pub fn fail_playlist_sync(
        &self,
        local_id: i64,
        revision: i64,
        error: &str,
        now_ts: i64,
    ) -> Result<bool> {
        let attempts: Option<i64> = self
            .conn
            .query_row(
                "SELECT attempts FROM playlist_sync_outbox WHERE local_playlist_id = ?1 AND revision = ?2",
                params![local_id, revision],
                |row| row.get(0),
            )
            .optional()?;
        let Some(attempts) = attempts else {
            return Ok(false);
        };
        let next_attempts = attempts.saturating_add(1);
        let next_attempt_at = now_ts.saturating_add(outbox_backoff_secs(next_attempts));
        let message: String = error.chars().take(300).collect();
        let changed = self.conn.execute(
            "UPDATE playlist_sync_outbox
             SET attempts = ?1, next_attempt_at = ?2, last_error = ?3
             WHERE local_playlist_id = ?4 AND revision = ?5",
            params![next_attempts, next_attempt_at, message, local_id, revision],
        )?;
        Ok(changed > 0)
    }

    pub fn add_recent(&self, track: &Track) -> Result<()> {
        self.add_recent_at(track, now())
    }

    /// Insert/update a recent track with an explicit timestamp (history sync
    /// preserves the remote newest-first order).
    pub fn add_recent_at(&self, track: &Track, played_at: i64) -> Result<()> {
        let _ = self.remember_track_album(track);
        self.conn.execute(
            "INSERT INTO recent (video_id, title, artists, album, duration_secs, thumbnail, played_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(video_id) DO UPDATE SET
                title = excluded.title,
                artists = excluded.artists,
                album = excluded.album,
                duration_secs = excluded.duration_secs,
                thumbnail = excluded.thumbnail,
                played_at = excluded.played_at",
            params![
                track.id,
                track.title,
                track.artists,
                track.album,
                track.duration_secs,
                track.thumbnail,
                played_at
            ],
        )?;
        Ok(())
    }

    pub fn recent_tracks(&self, limit: i64) -> Result<Vec<Track>> {
        self.recent_tracks_page(limit, 0)
    }

    /// Page through locally played tracks newest first (old RecentlySongsScreen paging).
    pub fn recent_tracks_page(&self, limit: i64, offset: i64) -> Result<Vec<Track>> {
        let mut stmt = self.conn.prepare(
            "SELECT video_id, title, artists, album, duration_secs, thumbnail
             FROM recent ORDER BY played_at DESC, rowid DESC LIMIT ?1 OFFSET ?2",
        )?;
        let rows = stmt.query_map(params![limit.max(0), offset.max(0)], row_to_track)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        self.hydrate_tracks(&mut out);
        Ok(out)
    }

    pub fn recent_played_at(&self, video_id: &str) -> Option<i64> {
        self.conn
            .query_row(
                "SELECT played_at FROM recent WHERE video_id = ?1",
                params![video_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn clear_recent(&self) -> Result<()> {
        self.conn.execute("DELETE FROM recent", [])?;
        Ok(())
    }

    pub fn get_setting(&self, key: &str) -> Option<String> {
        self.conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Preserves a corrupt setting's exact raw value in a durable sibling row
    /// (`<key>.corrupt.<timestamp>`) before it can be rewritten. Reuses an existing backup row
    /// with identical content so repeated loads do not multiply copies. Returns the backup key.
    pub fn backup_corrupt_setting(&self, key: &str, raw: &str) -> Result<String> {
        let prefix = format!("{key}.corrupt.");
        for existing in self.setting_keys()? {
            if existing.starts_with(&prefix) && self.get_setting(&existing).as_deref() == Some(raw)
            {
                return Ok(existing);
            }
        }
        let ts = now();
        let mut candidate = format!("{prefix}{ts}");
        let mut suffix = 0u32;
        while self.get_setting(&candidate).is_some() {
            suffix += 1;
            candidate = format!("{prefix}{ts}.{suffix}");
        }
        self.set_setting(&candidate, raw)?;
        Ok(candidate)
    }

    pub fn create_playlist(&self, name: &str) -> Result<i64> {
        let name = name.trim();
        if name.is_empty() {
            return Err(anyhow!("Название плейлиста пустое"));
        }
        self.conn.execute(
            "INSERT INTO local_playlists (name, created_at) VALUES (?1, ?2)",
            params![name, now()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn rename_playlist(&self, id: i64, name: &str) -> Result<()> {
        let name = name.trim();
        if name.is_empty() {
            return Err(anyhow!("Название плейлиста пустое"));
        }
        let n = self.conn.execute(
            "UPDATE local_playlists SET name = ?1 WHERE id = ?2",
            params![name, id],
        )?;
        if n == 0 {
            return Err(anyhow!("Плейлист не найден"));
        }
        Ok(())
    }

    pub fn delete_playlist(&self, id: i64) -> Result<()> {
        self.conn.execute(
            "DELETE FROM local_playlist_tracks WHERE playlist_id = ?1",
            params![id],
        )?;
        self.conn
            .execute("DELETE FROM local_playlists WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn local_playlists(&self) -> Result<Vec<LocalPlaylistSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT p.id, p.name, COUNT(t.video_id),
                    (SELECT t2.thumbnail FROM local_playlist_tracks t2
                     WHERE t2.playlist_id = p.id AND t2.thumbnail IS NOT NULL AND t2.thumbnail != ''
                     ORDER BY t2.position ASC, t2.added_at ASC LIMIT 1)
             FROM local_playlists p
             LEFT JOIN local_playlist_tracks t ON t.playlist_id = p.id
             GROUP BY p.id
             ORDER BY p.created_at DESC, p.id DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(LocalPlaylistSummary {
                id: row.get(0)?,
                name: row.get(1)?,
                track_count: row.get(2)?,
                thumbnail: row.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn local_playlist_tracks(&self, id: i64) -> Result<Vec<Track>> {
        let mut stmt = self.conn.prepare(
            "SELECT video_id, title, artists, album, duration_secs, thumbnail
             FROM local_playlist_tracks
             WHERE playlist_id = ?1
             ORDER BY position ASC, added_at ASC",
        )?;
        let rows = stmt.query_map(params![id], row_to_track)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        self.hydrate_tracks(&mut out);
        Ok(out)
    }

    pub fn add_track_to_playlist(&self, playlist_id: i64, track: &Track) -> Result<bool> {
        let _ = self.remember_track_album(track);
        let exists: Option<i64> = self
            .conn
            .query_row(
                "SELECT position FROM local_playlist_tracks WHERE playlist_id = ?1 AND video_id = ?2",
                params![playlist_id, track.id],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_some() {
            return Ok(false);
        }
        let position: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM local_playlist_tracks WHERE playlist_id = ?1",
            params![playlist_id],
            |r| r.get(0),
        )?;
        self.conn.execute(
            "INSERT INTO local_playlist_tracks
                (playlist_id, video_id, title, artists, album, duration_secs, thumbnail, position, added_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                playlist_id,
                track.id,
                track.title,
                track.artists,
                track.album,
                track.duration_secs,
                track.thumbnail,
                position,
                now()
            ],
        )?;
        Ok(true)
    }

    pub fn remove_track_from_playlist(&self, playlist_id: i64, video_id: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM local_playlist_tracks WHERE playlist_id = ?1 AND video_id = ?2",
            params![playlist_id, video_id],
        )?;
        Ok(())
    }

    pub fn playlist_track_count(&self, playlist_id: i64) -> Result<i64> {
        let count = self.conn.query_row(
            "SELECT COUNT(*) FROM local_playlist_tracks WHERE playlist_id = ?1",
            params![playlist_id],
            |r| r.get(0),
        )?;
        Ok(count)
    }

    pub fn add_search_history(&self, query: &str) -> Result<()> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(());
        }
        self.conn.execute(
            "INSERT INTO search_history (query, searched_at) VALUES (?1, ?2)
             ON CONFLICT(query) DO UPDATE SET searched_at = excluded.searched_at",
            params![query, now()],
        )?;
        Ok(())
    }

    pub fn search_history(&self, limit: i64) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT query FROM search_history ORDER BY searched_at DESC LIMIT ?1")?;
        let rows = stmt.query_map(params![limit], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn clear_search_history(&self) -> Result<()> {
        self.conn.execute("DELETE FROM search_history", [])?;
        Ok(())
    }

    pub fn set_followed_artist(&self, artist: &FollowedArtist, followed: bool) -> Result<()> {
        self.set_followed_artist_at(artist, followed, now())
    }

    /// Set followed-artist state with an explicit timestamp (used by tests and timestamp-preserving restores).
    pub fn set_followed_artist_at(
        &self,
        artist: &FollowedArtist,
        followed: bool,
        followed_at: i64,
    ) -> Result<()> {
        if followed {
            self.conn.execute(
                "INSERT INTO followed_artists (artist_id, name, thumbnail, followed_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(artist_id) DO UPDATE SET
                    name = excluded.name,
                    thumbnail = excluded.thumbnail",
                params![artist.id, artist.name, artist.thumbnail, followed_at],
            )?;
        } else {
            self.conn.execute(
                "DELETE FROM followed_artists WHERE artist_id = ?1",
                params![artist.id],
            )?;
        }
        Ok(())
    }

    pub fn is_followed_artist(&self, artist_id: &str) -> bool {
        self.conn
            .query_row(
                "SELECT 1 FROM followed_artists WHERE artist_id = ?1",
                params![artist_id],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    pub fn followed_at(&self, artist_id: &str) -> Option<i64> {
        self.conn
            .query_row(
                "SELECT followed_at FROM followed_artists WHERE artist_id = ?1",
                params![artist_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    pub fn followed_artists(&self, limit: i64) -> Result<Vec<FollowedArtist>> {
        let mut stmt = self.conn.prepare(
            "SELECT artist_id, name, thumbnail FROM followed_artists
             ORDER BY followed_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |r| {
            Ok(FollowedArtist {
                id: r.get(0)?,
                name: r.get(1)?,
                thumbnail: r.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn record_play(&self, track: &Track, played_ms: i64) -> Result<()> {
        let _ = self.remember_track_album(track);
        self.conn.execute(
            "INSERT INTO play_history
                (video_id, title, artists, album, duration_secs, thumbnail, played_at, played_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                track.id,
                track.title,
                track.artists,
                track.album,
                track.duration_secs,
                track.thumbnail,
                now(),
                played_ms.max(0)
            ],
        )?;
        self.add_recent(track)?;
        Ok(())
    }

    pub fn top_tracks(&self, limit: i64, days: Option<i64>) -> Result<Vec<(Track, i64)>> {
        let mut out = Vec::new();
        if let Some(days) = days {
            let since = now() - days * 86_400;
            let mut stmt = self.conn.prepare(
                "SELECT video_id, title, artists, album, duration_secs, thumbnail, COUNT(*) AS plays
                 FROM play_history WHERE played_at >= ?1
                 GROUP BY video_id ORDER BY plays DESC, MAX(played_at) DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![since, limit], |r| {
                Ok((row_to_track(r)?, r.get::<_, i64>(6)?))
            })?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT video_id, title, artists, album, duration_secs, thumbnail, COUNT(*) AS plays
                 FROM play_history GROUP BY video_id
                 ORDER BY plays DESC, MAX(played_at) DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit], |r| {
                Ok((row_to_track(r)?, r.get::<_, i64>(6)?))
            })?;
            for row in rows {
                out.push(row?);
            }
        }
        for (track, _) in &mut out {
            self.hydrate_track_album(track);
        }
        Ok(out)
    }

    pub fn top_artists(&self, limit: i64, days: Option<i64>) -> Result<Vec<TopArtist>> {
        let mut out = Vec::new();
        if let Some(days) = days {
            let since = now() - days * 86_400;
            let mut stmt = self.conn.prepare(
                "SELECT artists, COUNT(*) AS plays FROM play_history
                 WHERE played_at >= ?1 GROUP BY artists
                 ORDER BY plays DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![since, limit], |r| {
                Ok(TopArtist {
                    name: r.get(0)?,
                    plays: r.get(1)?,
                })
            })?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT artists, COUNT(*) AS plays FROM play_history
                 GROUP BY artists ORDER BY plays DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit], |r| {
                Ok(TopArtist {
                    name: r.get(0)?,
                    plays: r.get(1)?,
                })
            })?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    pub fn top_albums(&self, limit: i64, days: Option<i64>) -> Result<Vec<TopAlbum>> {
        let mut out = Vec::new();
        if let Some(days) = days {
            let since = now() - days * 86_400;
            let mut stmt = self.conn.prepare(
                "SELECT COALESCE(album, ''), artists, COUNT(*) AS plays,
                        (SELECT thumbnail FROM play_history p2
                         WHERE COALESCE(p2.album, '') = COALESCE(play_history.album, '')
                         AND p2.thumbnail IS NOT NULL LIMIT 1)
                 FROM play_history WHERE played_at >= ?1 AND album IS NOT NULL AND album != ''
                 GROUP BY album, artists ORDER BY plays DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![since, limit], |r| {
                Ok(TopAlbum {
                    title: r.get(0)?,
                    artists: r.get(1)?,
                    plays: r.get(2)?,
                    thumbnail: r.get(3)?,
                })
            })?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT COALESCE(album, ''), artists, COUNT(*) AS plays,
                        (SELECT thumbnail FROM play_history p2
                         WHERE COALESCE(p2.album, '') = COALESCE(play_history.album, '')
                         AND p2.thumbnail IS NOT NULL LIMIT 1)
                 FROM play_history WHERE album IS NOT NULL AND album != ''
                 GROUP BY album, artists ORDER BY plays DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit], |r| {
                Ok(TopAlbum {
                    title: r.get(0)?,
                    artists: r.get(1)?,
                    plays: r.get(2)?,
                    thumbnail: r.get(3)?,
                })
            })?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    pub fn clear_play_history(&self) -> Result<()> {
        self.conn.execute("DELETE FROM play_history", [])?;
        self.conn.execute("DELETE FROM recent", [])?;
        Ok(())
    }

    pub fn save_download(&self, record: &DownloadRecord) -> Result<()> {
        let _ = self.remember_track_album(&record.track);
        self.conn.execute(
            "INSERT INTO downloads
                (video_id, title, artists, album, duration_secs, thumbnail, file_path, quality, downloaded_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(video_id) DO UPDATE SET
                title = excluded.title,
                artists = excluded.artists,
                album = excluded.album,
                duration_secs = excluded.duration_secs,
                thumbnail = excluded.thumbnail,
                file_path = excluded.file_path,
                quality = excluded.quality,
                downloaded_at = excluded.downloaded_at",
            params![
                record.track.id,
                record.track.title,
                record.track.artists,
                record.track.album,
                record.track.duration_secs,
                record.track.thumbnail,
                record.file_path,
                record.quality,
                record.downloaded_at
            ],
        )?;
        Ok(())
    }

    pub fn remove_download(&self, video_id: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM downloads WHERE video_id = ?1",
            params![video_id],
        )?;
        Ok(())
    }

    pub fn is_downloaded(&self, video_id: &str) -> bool {
        self.conn
            .query_row(
                "SELECT 1 FROM downloads WHERE video_id = ?1",
                params![video_id],
                |_| Ok(()),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    pub fn download_record(&self, video_id: &str) -> Result<Option<DownloadRecord>> {
        let row = self
            .conn
            .query_row(
                "SELECT video_id, title, artists, album, duration_secs, thumbnail,
                        file_path, quality, downloaded_at
                 FROM downloads WHERE video_id = ?1",
                params![video_id],
                |r| {
                    Ok(DownloadRecord {
                        track: Track {
                            id: r.get(0)?,
                            title: r.get(1)?,
                            artists: r.get(2)?,
                            album: r.get(3)?,
                            album_id: None,
                            duration_secs: r.get(4)?,
                            thumbnail: r.get(5)?,
                        },
                        file_path: r.get(6)?,
                        quality: r.get(7)?,
                        downloaded_at: r.get(8)?,
                    })
                },
            )
            .optional()?;
        Ok(row.map(|mut record| {
            self.hydrate_track_album(&mut record.track);
            record
        }))
    }

    pub fn downloaded_tracks(&self, limit: i64) -> Result<Vec<DownloadRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT video_id, title, artists, album, duration_secs, thumbnail,
                    file_path, quality, downloaded_at
             FROM downloads ORDER BY downloaded_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |r| {
            Ok(DownloadRecord {
                track: Track {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    artists: r.get(2)?,
                    album: r.get(3)?,
                    album_id: None,
                    duration_secs: r.get(4)?,
                    thumbnail: r.get(5)?,
                },
                file_path: r.get(6)?,
                quality: r.get(7)?,
                downloaded_at: r.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        for record in &mut out {
            self.hydrate_track_album(&mut record.track);
        }
        Ok(out)
    }

    // ---- Automatic offline sync of saved YouTube playlists ----

    /// Replace the known track list of one saved YouTube playlist with a fresh
    /// remote snapshot. Tracks already in `downloads` are marked done; existing
    /// pending/failed retry state is preserved; removed tracks are deleted.
    pub fn sync_offline_playlist(
        &self,
        playlist_id: &str,
        playlist_title: &str,
        tracks: &[Track],
        now_ts: i64,
    ) -> Result<()> {
        let playlist_id = playlist_id.trim();
        if playlist_id.is_empty() {
            return Ok(());
        }
        let mut existing: std::collections::HashMap<String, (String, i64, i64, Option<String>)> =
            std::collections::HashMap::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT video_id, state, attempts, next_attempt_at, last_error
                 FROM offline_playlist_tracks WHERE playlist_id = ?1",
            )?;
            let rows = stmt.query_map(params![playlist_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ),
                ))
            })?;
            for row in rows {
                let (id, state) = row?;
                existing.insert(id, state);
            }
        }
        self.conn.execute(
            "DELETE FROM offline_playlist_tracks WHERE playlist_id = ?1",
            params![playlist_id],
        )?;
        let mut insert = self.conn.prepare(
            "INSERT OR REPLACE INTO offline_playlist_tracks
                (playlist_id, playlist_title, video_id, title, artists, album, album_id,
                 duration_secs, thumbnail, state, attempts, next_attempt_at, last_error, added_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        )?;
        let mut seen = HashSet::new();
        for track in tracks {
            let id = track.id.trim();
            if id.is_empty() || !seen.insert(id.to_string()) {
                continue;
            }
            let (state, attempts, next_attempt_at, last_error) = if self.is_downloaded(id) {
                ("done".to_string(), 0i64, 0i64, None)
            } else if let Some((prev_state, prev_attempts, prev_next, prev_error)) =
                existing.get(id)
            {
                if prev_state == "done" {
                    // Download record/file disappeared: re-download.
                    ("pending".to_string(), 0i64, 0i64, None)
                } else {
                    (
                        prev_state.clone(),
                        *prev_attempts,
                        *prev_next,
                        prev_error.clone(),
                    )
                }
            } else {
                ("pending".to_string(), 0i64, 0i64, None)
            };
            insert.execute(params![
                playlist_id,
                playlist_title.trim(),
                id,
                track.title,
                track.artists,
                track.album,
                track.album_id,
                track.duration_secs,
                track.thumbnail,
                state,
                attempts,
                next_attempt_at,
                last_error,
                now_ts
            ])?;
        }
        Ok(())
    }

    /// Drop offline queue rows for playlists that are no longer saved.
    pub fn prune_offline_playlists(&self, keep_playlist_ids: &HashSet<String>) -> Result<usize> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT playlist_id FROM offline_playlist_tracks")?;
        let ids: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut removed = 0usize;
        for id in ids {
            if !keep_playlist_ids.contains(&id) {
                removed += self.conn.execute(
                    "DELETE FROM offline_playlist_tracks WHERE playlist_id = ?1",
                    params![id],
                )?;
            }
        }
        Ok(removed)
    }

    pub fn due_offline_playlist_tracks(
        &self,
        now_ts: i64,
        limit: i64,
    ) -> Result<Vec<OfflinePlaylistTrack>> {
        let mut stmt = self.conn.prepare(
            "SELECT playlist_id, playlist_title, video_id, title, artists, album, album_id,
                    duration_secs, thumbnail, state, attempts, next_attempt_at, last_error
             FROM offline_playlist_tracks
             WHERE state IN ('pending', 'failed') AND next_attempt_at <= ?1
             ORDER BY CASE state WHEN 'pending' THEN 0 ELSE 1 END, rowid ASC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![now_ts, limit], |row| {
            Ok(OfflinePlaylistTrack {
                playlist_id: row.get(0)?,
                playlist_title: row.get(1)?,
                track: Track {
                    id: row.get(2)?,
                    title: row.get(3)?,
                    artists: row.get(4)?,
                    album: row.get(5)?,
                    album_id: row.get(6)?,
                    duration_secs: row.get(7)?,
                    thumbnail: row.get(8)?,
                },
                state: row.get(9)?,
                attempts: row.get(10)?,
                next_attempt_at: row.get(11)?,
                last_error: row.get(12)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn mark_offline_track_done(&self, video_id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE offline_playlist_tracks
             SET state = 'done', attempts = 0, next_attempt_at = 0, last_error = NULL
             WHERE video_id = ?1",
            params![video_id],
        )?;
        Ok(())
    }

    pub fn fail_offline_track(&self, video_id: &str, error: &str, now_ts: i64) -> Result<bool> {
        let attempts: Option<i64> = self
            .conn
            .query_row(
                "SELECT MAX(attempts) FROM offline_playlist_tracks WHERE video_id = ?1",
                params![video_id],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten();
        let Some(attempts) = attempts else {
            return Ok(false);
        };
        let next_attempts = attempts.saturating_add(1);
        let next_attempt_at = now_ts.saturating_add(offline_retry_backoff_secs(next_attempts));
        let message: String = error.chars().take(300).collect();
        self.conn.execute(
            "UPDATE offline_playlist_tracks
             SET state = 'failed', attempts = ?1, next_attempt_at = ?2, last_error = ?3
             WHERE video_id = ?4 AND state != 'done'",
            params![next_attempts, next_attempt_at, message, video_id],
        )?;
        Ok(true)
    }

    /// Pause/cancel a queued download: put its rows back to pending without
    /// counting the cancellation as a failure, so enabling the setting resumes.
    pub fn reset_offline_track_pending(&self, video_id: &str, now_ts: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE offline_playlist_tracks
             SET state = 'pending', attempts = 0, next_attempt_at = ?1, last_error = NULL
             WHERE video_id = ?2 AND state != 'done'",
            params![now_ts, video_id],
        )?;
        Ok(())
    }

    /// Manual retry (toggle on / library refresh): make failed tracks due now.
    pub fn retry_failed_offline_tracks(&self, now_ts: i64) -> Result<usize> {
        let changed = self.conn.execute(
            "UPDATE offline_playlist_tracks
             SET state = 'pending', attempts = 0, next_attempt_at = ?1, last_error = NULL
             WHERE state = 'failed'",
            params![now_ts],
        )?;
        Ok(changed)
    }

    pub fn offline_playlist_progress(&self) -> Result<OfflinePlaylistProgress> {
        let (total, done, failed, pending): (i64, i64, i64, i64) = self.conn.query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(CASE WHEN state = 'done' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN state = 'failed' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN state = 'pending' THEN 1 ELSE 0 END), 0)
             FROM offline_playlist_tracks",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        let active_playlist = self
            .conn
            .query_row(
                "SELECT playlist_title FROM offline_playlist_tracks
                 WHERE state != 'done' AND playlist_title != ''
                 ORDER BY CASE state WHEN 'pending' THEN 0 ELSE 1 END, rowid ASC LIMIT 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(OfflinePlaylistProgress {
            total,
            done,
            pending,
            failed,
            active_playlist,
        })
    }

    pub fn cache_lyrics(
        &self,
        track_id: &str,
        provider: &str,
        body: &str,
        synced: Option<&str>,
        footer: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO lyrics_cache (track_id, provider, body, synced, footer, fetched_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(track_id, provider) DO UPDATE SET
                body = excluded.body,
                synced = excluded.synced,
                footer = excluded.footer,
                fetched_at = excluded.fetched_at",
            params![track_id, provider, body, synced, footer, now()],
        )?;
        Ok(())
    }

    pub fn cached_lyrics(
        &self,
        track_id: &str,
        provider: &str,
    ) -> Result<Option<(String, Option<String>, String)>> {
        let row = self
            .conn
            .query_row(
                "SELECT body, synced, footer FROM lyrics_cache
                 WHERE track_id = ?1 AND provider = ?2",
                params![track_id, provider],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        Ok(row)
    }

    pub fn clear_lyrics_cache(&self) -> Result<()> {
        self.conn.execute("DELETE FROM lyrics_cache", [])?;
        Ok(())
    }

    /// All saved Google accounts in insertion order (old `getAllGoogleAccount`).
    pub fn google_accounts(&self) -> Result<Vec<GoogleAccount>> {
        let mut stmt = self.conn.prepare(
            "SELECT email, name, thumbnail_url, cookie, page_id, is_used, added_at
             FROM google_accounts ORDER BY added_at ASC, email ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(GoogleAccount {
                email: row.get(0)?,
                name: row.get(1)?,
                thumbnail_url: row.get(2)?,
                cookie: row.get(3)?,
                page_id: row.get(4)?,
                is_used: row.get::<_, i64>(5)? != 0,
                added_at: row.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Insert or update a saved account. Marking `is_used` clears the marker on every other
    /// account so there is at most one active account (old `updateGoogleAccountUsed`).
    pub fn save_google_account(&self, account: &GoogleAccount) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        if account.is_used {
            self.conn
                .execute("UPDATE google_accounts SET is_used = 0", [])?;
        }
        self.conn.execute(
            "INSERT INTO google_accounts
                (email, name, thumbnail_url, cookie, page_id, is_used, added_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(email) DO UPDATE SET
                name = excluded.name,
                thumbnail_url = excluded.thumbnail_url,
                cookie = excluded.cookie,
                page_id = excluded.page_id,
                is_used = excluded.is_used",
            params![
                account.email,
                account.name,
                account.thumbnail_url,
                account.cookie,
                account.page_id,
                if account.is_used { 1 } else { 0 },
                account.added_at,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Mark one account active (`Some(email)`) or switch to guest (`None`, keeping saved rows).
    pub fn set_used_google_account(&self, email: Option<&str>) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        self.conn
            .execute("UPDATE google_accounts SET is_used = 0", [])?;
        if let Some(email) = email {
            self.conn.execute(
                "UPDATE google_accounts SET is_used = 1 WHERE email = ?1",
                params![email],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn remove_google_account(&self, email: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM google_accounts WHERE email = ?1",
            params![email],
        )?;
        Ok(())
    }

    pub fn clear_google_accounts(&self) -> Result<()> {
        self.conn.execute("DELETE FROM google_accounts", [])?;
        Ok(())
    }

    /// `(rows, approximate UTF-8 bytes)` currently stored in the local lyrics cache.
    pub fn lyrics_cache_stats(&self) -> Result<(i64, i64)> {
        let stats = self.conn.query_row(
            "SELECT COUNT(*),
                    COALESCE(SUM(LENGTH(body) + LENGTH(COALESCE(synced, '')) + LENGTH(COALESCE(footer, ''))), 0)
             FROM lyrics_cache",
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )?;
        Ok(stats)
    }

    pub fn reorder_playlist(&self, playlist_id: i64, video_ids: &[String]) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for (pos, video_id) in video_ids.iter().enumerate() {
            self.conn.execute(
                "UPDATE local_playlist_tracks SET position = ?1
                 WHERE playlist_id = ?2 AND video_id = ?3",
                params![pos as i64, playlist_id, video_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn clear_downloads(&self) -> Result<()> {
        self.conn.execute("DELETE FROM downloads", [])?;
        Ok(())
    }

    pub fn play_history_entries(&self, limit: i64) -> Result<Vec<(Track, i64, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT video_id, title, artists, album, duration_secs, thumbnail, played_at, played_ms
             FROM play_history ORDER BY played_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |r| {
            Ok((row_to_track(r)?, r.get::<_, i64>(6)?, r.get::<_, i64>(7)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        for (track, _, _) in &mut out {
            self.hydrate_track_album(track);
        }
        Ok(out)
    }

    pub fn insert_play_history_entry(
        &self,
        track: &Track,
        played_at: i64,
        played_ms: i64,
    ) -> Result<()> {
        let _ = self.remember_track_album(track);
        self.conn.execute(
            "INSERT INTO play_history
                (video_id, title, artists, album, duration_secs, thumbnail, played_at, played_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                track.id,
                track.title,
                track.artists,
                track.album,
                track.duration_secs,
                track.thumbnail,
                played_at,
                played_ms.max(0)
            ],
        )?;
        Ok(())
    }

    pub fn setting_keys(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT key FROM settings ORDER BY key")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn delete_setting(&self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM settings WHERE key = ?1", params![key])?;
        Ok(())
    }
}

fn normalize_playlist_target_id(playlist_id: &str) -> String {
    let trimmed = playlist_id.trim();
    trimmed
        .strip_prefix("VL")
        .unwrap_or(trimmed)
        .trim()
        .to_string()
}

fn row_to_track(r: &rusqlite::Row<'_>) -> rusqlite::Result<Track> {
    Ok(Track {
        id: r.get(0)?,
        title: r.get(1)?,
        artists: r.get(2)?,
        album: r.get(3)?,
        album_id: None,
        duration_secs: r.get(4)?,
        thumbnail: r.get(5)?,
    })
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::LikeStatus;

    fn temp_db_path(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!("aira-store-{name}-{nanos}.db"))
    }

    fn track(id: &str) -> Track {
        Track {
            id: id.into(),
            title: format!("Title {id}"),
            artists: "Artist".into(),
            album: None,
            album_id: None,
            duration_secs: Some(180),
            thumbnail: None,
        }
    }

    #[test]
    fn track_album_map_hydrates_legacy_rows_and_survives_partial_updates() {
        let path = temp_db_path("track-albums");
        let store = Store::open(&path).unwrap();
        // A track saved by an old build has album name only / no album_id column value.
        let mut legacy = track("v1");
        legacy.album = Some("Old Album".into());
        store.set_rating(&legacy, LikeStatus::Like).unwrap();
        // A later enriched track with only album_id keeps the existing album name.
        assert!(store
            .remember_track_album_parts("v1", None, Some("MPREb_NEW"))
            .is_ok());
        let loaded = store.liked_tracks(10).unwrap();
        assert_eq!(loaded[0].album.as_deref(), Some("Old Album"));
        assert_eq!(loaded[0].album_id.as_deref(), Some("MPREb_NEW"));

        // Track with album but no id gets the id from the map even through old tables.
        let mut recent = track("v2"); // no album in the `recent` row
        recent.album = None;
        store.add_recent(&recent).unwrap();
        store
            .remember_track_album_parts("v2", Some("Map Album"), Some("MPREb_MAP"))
            .unwrap();
        let recent_loaded = store.recent_tracks(10).unwrap();
        assert_eq!(recent_loaded[0].album.as_deref(), Some("Map Album"));
        assert_eq!(recent_loaded[0].album_id.as_deref(), Some("MPREb_MAP"));

        // Empty updates never erase known values.
        store
            .remember_track_album_parts("v2", Some("  "), None)
            .unwrap();
        let again = store.recent_tracks(10).unwrap();
        assert_eq!(again[0].album.as_deref(), Some("Map Album"));
        assert_eq!(again[0].album_id.as_deref(), Some("MPREb_MAP"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn legacy_track_json_without_album_id_deserializes() {
        let old = r#"{"id":"v1","title":"Song","artists":"Artist","album":"Album","duration_secs":200,"thumbnail":null}"#;
        let track: Track = serde_json::from_str(old).unwrap();
        assert_eq!(track.album.as_deref(), Some("Album"));
        assert_eq!(track.album_id, None);
        let roundtrip = serde_json::to_string(&track).unwrap();
        let back: Track = serde_json::from_str(&roundtrip).unwrap();
        assert_eq!(back, track);
    }

    #[test]
    fn rating_roundtrip_like_dislike_and_remove() {
        let path = temp_db_path("rating");
        let store = Store::open(&path).unwrap();
        let t = track("v1");
        assert_eq!(store.rating_of("v1"), LikeStatus::None);
        store.set_rating(&t, LikeStatus::Like).unwrap();
        assert!(store.is_liked("v1"));
        assert!(!store.is_disliked("v1"));
        assert_eq!(store.liked_tracks(10).unwrap().len(), 1);
        assert!(store.disliked_tracks(10).unwrap().is_empty());

        // Switching like -> dislike replaces the single row.
        store.set_rating(&t, LikeStatus::Dislike).unwrap();
        assert!(!store.is_liked("v1"));
        assert!(store.is_disliked("v1"));
        assert_eq!(store.rating_of("v1"), LikeStatus::Dislike);
        assert!(store.liked_tracks(10).unwrap().is_empty());
        assert_eq!(store.disliked_tracks(10).unwrap().len(), 1);

        store.set_rating(&t, LikeStatus::None).unwrap();
        assert_eq!(store.rating_of("v1"), LikeStatus::None);
        assert!(store.disliked_tracks(10).unwrap().is_empty());

        drop(store);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn legacy_liked_table_is_migrated_without_losing_rows() {
        let path = temp_db_path("migrate");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE liked (
                    video_id TEXT PRIMARY KEY,
                    title TEXT NOT NULL,
                    artists TEXT NOT NULL,
                    album TEXT,
                    duration_secs INTEGER,
                    thumbnail TEXT,
                    liked_at INTEGER NOT NULL
                );
                INSERT INTO liked (video_id, title, artists, liked_at)
                VALUES ('legacy', 'Legacy', 'Artist', 1);",
            )
            .unwrap();
        }
        let store = Store::open(&path).unwrap();
        assert!(store.is_liked("legacy"));
        assert_eq!(store.liked_tracks(10).unwrap().len(), 1);

        let t = track("new");
        store.set_rating(&t, LikeStatus::Dislike).unwrap();
        assert!(store.is_disliked("new"));
        assert!(store.is_liked("legacy"));

        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn recent_history_sync_preserves_newest_first_order() {
        let path = temp_db_path("recent");
        let store = Store::open(&path).unwrap();
        let newest = track("newest");
        let middle = track("middle");
        let oldest = track("oldest");
        let base = 1_700_000_000;
        store.add_recent_at(&newest, base).unwrap();
        store.add_recent_at(&middle, base - 1).unwrap();
        store.add_recent_at(&oldest, base - 2).unwrap();
        let ids: Vec<String> = store
            .recent_tracks(10)
            .unwrap()
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(ids, vec!["newest", "middle", "oldest"]);
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn recent_tracks_page_slices_newest_first() {
        let path = temp_db_path("recent-page");
        let store = Store::open(&path).unwrap();
        let base = 1_700_000_000;
        for (i, id) in ["t1", "t2", "t3", "t4", "t5"].iter().enumerate() {
            store.add_recent_at(&track(id), base + i as i64).unwrap();
        }
        let ids =
            |tracks: Vec<Track>| -> Vec<String> { tracks.into_iter().map(|t| t.id).collect() };
        assert_eq!(
            ids(store.recent_tracks_page(2, 0).unwrap()),
            vec!["t5", "t4"]
        );
        assert_eq!(
            ids(store.recent_tracks_page(2, 2).unwrap()),
            vec!["t3", "t2"]
        );
        assert_eq!(ids(store.recent_tracks_page(2, 4).unwrap()), vec!["t1"]);
        assert!(store.recent_tracks_page(2, 5).unwrap().is_empty());
        assert!(store.recent_tracks_page(0, 0).unwrap().is_empty());
        assert_eq!(ids(store.recent_tracks(3).unwrap()), vec!["t5", "t4", "t3"]);
        drop(store);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn google_accounts_roundtrip_switching_and_cleanup() {
        let path = temp_db_path("google-accounts");
        let store = Store::open(&path).unwrap();
        assert!(store.google_accounts().unwrap().is_empty());
        let alice = GoogleAccount {
            email: "alice@example.com".into(),
            name: "Alice".into(),
            thumbnail_url: "https://example/a.jpg".into(),
            cookie: "SAPISID=alice".into(),
            page_id: "page-a".into(),
            is_used: true,
            added_at: 10,
        };
        let bob = GoogleAccount {
            email: "bob@example.com".into(),
            name: "Bob".into(),
            thumbnail_url: "https://example/b.jpg".into(),
            cookie: "SAPISID=bob".into(),
            page_id: "page-b".into(),
            is_used: false,
            added_at: 20,
        };
        store.save_google_account(&alice).unwrap();
        store.save_google_account(&bob).unwrap();
        let accounts = store.google_accounts().unwrap();
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[0].email, "alice@example.com");
        assert!(accounts[0].is_used);
        assert!(!accounts[1].is_used);
        // Switching active account clears the previous used flag.
        store
            .set_used_google_account(Some("bob@example.com"))
            .unwrap();
        let accounts = store.google_accounts().unwrap();
        assert!(!accounts[0].is_used);
        assert!(accounts[1].is_used);
        // Guest keeps rows, marks none used.
        store.set_used_google_account(None).unwrap();
        assert!(store.google_accounts().unwrap().iter().all(|a| !a.is_used));
        // Updating an existing row preserves its position and updates profile data.
        let mut bob_updated = bob.clone();
        bob_updated.name = "Bob Updated".into();
        bob_updated.is_used = true;
        store.save_google_account(&bob_updated).unwrap();
        let accounts = store.google_accounts().unwrap();
        assert_eq!(accounts.len(), 2);
        assert_eq!(accounts[1].name, "Bob Updated");
        assert!(accounts[1].is_used);
        store.remove_google_account("alice@example.com").unwrap();
        assert_eq!(store.google_accounts().unwrap().len(), 1);
        store.clear_google_accounts().unwrap();
        assert!(store.google_accounts().unwrap().is_empty());
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn remote_write_outbox_persists_retries_backoff_and_latest_action() {
        let path = temp_db_path("outbox");
        let store = Store::open(&path).unwrap();
        store
            .enqueue_remote_write_at(RemoteTargetKind::Video, "v1", RemoteAction::Like, 100)
            .unwrap();
        store
            .enqueue_remote_write_at(
                RemoteTargetKind::Playlist,
                "VLPLabc",
                RemoteAction::None,
                100,
            )
            .unwrap();
        store
            .enqueue_remote_write_at(
                RemoteTargetKind::Artist,
                "UC1",
                RemoteAction::Subscribe,
                100,
            )
            .unwrap();
        assert!(store
            .enqueue_remote_write_at(RemoteTargetKind::Video, "  ", RemoteAction::Like, 100)
            .is_err());

        let pending = store.pending_remote_writes().unwrap();
        assert_eq!(pending.len(), 3);
        let playlist = pending
            .iter()
            .find(|entry| entry.kind == RemoteTargetKind::Playlist)
            .unwrap();
        assert_eq!(playlist.target_id, "PLabc");
        assert_eq!(playlist.action, RemoteAction::None);
        assert!(store.has_pending_remote_write(RemoteTargetKind::Playlist, "VLPLabc"));
        assert_eq!(
            store.pending_remote_action(RemoteTargetKind::Video, "v1"),
            Some(RemoteAction::Like)
        );
        assert_eq!(store.due_remote_writes(100, 10).unwrap().len(), 3);
        assert!(store.due_remote_writes(99, 10).unwrap().is_empty());

        // A newer click replaces the pending action and resets retry state.
        store
            .enqueue_remote_write_at(RemoteTargetKind::Video, "v1", RemoteAction::Dislike, 101)
            .unwrap();
        let pending = store.pending_remote_writes().unwrap();
        assert_eq!(
            pending
                .iter()
                .filter(|entry| entry.kind == RemoteTargetKind::Video)
                .count(),
            1
        );
        let video = pending
            .iter()
            .find(|entry| entry.kind == RemoteTargetKind::Video)
            .unwrap();
        assert_eq!(video.action, RemoteAction::Dislike);
        assert_eq!(video.attempts, 0);

        // Failures schedule exponential backoff: 5s then 10s.
        assert!(store
            .fail_remote_write(video.id, RemoteAction::Dislike, "network down", 101)
            .unwrap());
        let after = store
            .pending_remote_writes()
            .unwrap()
            .into_iter()
            .find(|entry| entry.kind == RemoteTargetKind::Video)
            .unwrap();
        assert_eq!(after.attempts, 1);
        assert_eq!(after.next_attempt_at, 106);
        assert_eq!(after.last_error.as_deref(), Some("network down"));
        assert!(store
            .due_remote_writes(105, 10)
            .unwrap()
            .iter()
            .all(|entry| entry.kind != RemoteTargetKind::Video));
        assert!(store
            .fail_remote_write(video.id, RemoteAction::Dislike, "still down", 106)
            .unwrap());
        let after = store
            .pending_remote_writes()
            .unwrap()
            .into_iter()
            .find(|entry| entry.kind == RemoteTargetKind::Video)
            .unwrap();
        assert_eq!(after.attempts, 2);
        assert_eq!(after.next_attempt_at, 116);

        // Stale acknowledgement for an older action must not drop the newer click.
        assert!(!store
            .ack_remote_write(video.id, RemoteAction::Like)
            .unwrap());
        assert!(store.has_pending_remote_write(RemoteTargetKind::Video, "v1"));
        assert!(store
            .ack_remote_write(video.id, RemoteAction::Dislike)
            .unwrap());
        assert!(!store.has_pending_remote_write(RemoteTargetKind::Video, "v1"));

        store
            .clear_remote_writes(Some(RemoteTargetKind::Playlist))
            .unwrap();
        assert!(!store.has_pending_remote_write(RemoteTargetKind::Playlist, "PLabc"));
        assert!(store.has_pending_remote_write(RemoteTargetKind::Artist, "UC1"));
        store.clear_remote_writes(None).unwrap();
        assert!(store.pending_remote_writes().unwrap().is_empty());
        assert_eq!(store.next_remote_write_due_at(), None);

        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn saved_library_tables_roundtrip_and_preserve_local_timestamps() {
        let path = temp_db_path("saved-library");
        let store = Store::open(&path).unwrap();
        let card = |kind: CardKind, id: &str, title: &str| Card {
            key: format!("{id}"),
            kind,
            id: id.into(),
            title: title.into(),
            subtitle: "Artist".into(),
            thumbnail: Some(format!("https://example/{id}.jpg")),
            round: false,
            track: None,
            playlist_id: None,
        };
        let album = card(CardKind::Album, "MPREb_album", "Album");
        let playlist = card(CardKind::Playlist, "PLplaylist", "Playlist");
        let track = track("v1");

        store
            .set_saved_album(&album, Some("OLAK5uy_album"), true)
            .unwrap();
        assert!(store.is_saved_album("MPREb_album"));
        assert_eq!(
            store.saved_album_playlist_id("MPREb_album").as_deref(),
            Some("OLAK5uy_album")
        );
        store
            .update_saved_album_playlist_id("MPREb_album", "OLAK5uy_updated")
            .unwrap();
        assert_eq!(
            store.saved_album_playlist_id("MPREb_album").as_deref(),
            Some("OLAK5uy_updated")
        );
        assert_eq!(store.saved_albums(10).unwrap()[0].title, "Album");

        // Remote upsert updates metadata/position but keeps an existing saved_at.
        let local_saved_at = store.saved_album_saved_at("MPREb_album").unwrap();
        let mut renamed = album.clone();
        renamed.title = "Album Remote".into();
        store
            .upsert_saved_album_remote(&renamed, Some("OLAK5uy_updated"), 3, 900)
            .unwrap();
        assert_eq!(
            store.saved_album_saved_at("MPREb_album"),
            Some(local_saved_at)
        );
        assert_eq!(store.saved_albums(10).unwrap()[0].title, "Album Remote");
        assert_eq!(
            store.saved_album_playlist_id("MPREb_album").as_deref(),
            Some("OLAK5uy_updated")
        );
        store.set_saved_album(&album, None, false).unwrap();
        assert!(!store.is_saved_album("MPREb_album"));

        // A fresh remote row uses the supplied remote saved_at and preserves it.
        let remote_album = card(CardKind::Album, "MPREb_remote", "Remote Album");
        store
            .upsert_saved_album_remote(&remote_album, None, 1, 500)
            .unwrap();
        store
            .upsert_saved_album_remote(&remote_album, None, 2, 800)
            .unwrap();
        assert_eq!(store.saved_album_saved_at("MPREb_remote"), Some(500));
        store.set_saved_album(&remote_album, None, false).unwrap();

        store.set_saved_playlist(&playlist, true).unwrap();
        assert!(store.is_saved_playlist("PLplaylist"));
        assert_eq!(store.saved_playlists(10).unwrap()[0].id, "PLplaylist");
        let local_playlist_saved_at = store.saved_playlist_saved_at("PLplaylist").unwrap();
        store
            .upsert_saved_playlist_remote(&playlist, 1, 600)
            .unwrap();
        assert_eq!(
            store.saved_playlist_saved_at("PLplaylist"),
            Some(local_playlist_saved_at)
        );
        store.set_saved_playlist(&playlist, false).unwrap();
        assert!(!store.is_saved_playlist("PLplaylist"));

        store.set_saved_track(&track, true).unwrap();
        assert!(store.is_saved_track("v1"));
        assert_eq!(store.saved_tracks(10).unwrap()[0].id, "v1");
        let local_track_saved_at = store.saved_track_saved_at("v1").unwrap();
        store.upsert_saved_track_remote(&track, 2, 700).unwrap();
        assert_eq!(store.saved_track_saved_at("v1"), Some(local_track_saved_at));
        store.set_saved_track(&track, false).unwrap();
        assert!(!store.is_saved_track("v1"));

        store.set_rating(&track, LikeStatus::Dislike).unwrap();
        assert!(store.rating_at("v1").is_some());
        assert!(store.liked_at("v1").is_none());
        store.set_rating(&track, LikeStatus::Like).unwrap();
        assert!(store.liked_at("v1").is_some());

        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn lyrics_cache_stats_reports_rows_and_bytes_and_clear_resets() {
        let path = temp_db_path("cache-stats");
        let store = Store::open(&path).unwrap();
        assert_eq!(store.lyrics_cache_stats().unwrap(), (0, 0));
        store
            .cache_lyrics("t1", "lrclib", "hello world", Some("LINE_SYNCED"), "footer")
            .unwrap();
        store
            .cache_lyrics("t2", "youtube", "second body", None, "")
            .unwrap();
        let (rows, bytes) = store.lyrics_cache_stats().unwrap();
        assert_eq!(rows, 2);
        assert!(bytes >= 22);
        store.clear_lyrics_cache().unwrap();
        assert_eq!(store.lyrics_cache_stats().unwrap(), (0, 0));
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn all_ratings_snapshot_and_batch_album_remembering() {
        let path = temp_db_path("batch-ratings-albums");
        let store = Store::open(&path).unwrap();
        let mut like = track("like-1");
        like.album = Some("Album One".into());
        like.album_id = Some("MPREb_ONE".into());
        let mut dislike = track("dislike-1");
        dislike.album_id = Some("MPREb_TWO".into());
        let plain = track("plain-1");
        store.set_rating(&like, LikeStatus::Like).unwrap();
        store.set_rating(&dislike, LikeStatus::Dislike).unwrap();

        let ratings = store.all_ratings().unwrap();
        assert_eq!(ratings.len(), 2);
        assert_eq!(ratings.get("like-1"), Some(&LikeStatus::Like));
        assert_eq!(ratings.get("dislike-1"), Some(&LikeStatus::Dislike));
        assert_eq!(ratings.get("plain-1"), None);

        store
            .remember_track_albums(&[like.clone(), dislike.clone(), plain])
            .unwrap();
        let mut hydrated = track("like-1");
        hydrated.album = None;
        hydrated.album_id = None;
        assert!(store.hydrate_track_album(&mut hydrated));
        assert_eq!(hydrated.album.as_deref(), Some("Album One"));
        assert_eq!(hydrated.album_id.as_deref(), Some("MPREb_ONE"));
        let mut hydrated2 = track("dislike-1");
        hydrated2.album = None;
        hydrated2.album_id = None;
        assert!(store.hydrate_track_album(&mut hydrated2));
        assert_eq!(hydrated2.album_id.as_deref(), Some("MPREb_TWO"));

        store.set_rating(&like, LikeStatus::None).unwrap();
        let ratings = store.all_ratings().unwrap();
        assert!(!ratings.contains_key("like-1"));
        assert_eq!(ratings.get("dislike-1"), Some(&LikeStatus::Dislike));
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn offline_playlist_sync_tracks_progress_retries_and_pruning() {
        let path = temp_db_path("offline-playlist");
        let store = Store::open(&path).unwrap();
        let now = 1_700_000_000;
        // v1 is already downloaded; v2/v3 need downloading.
        store
            .save_download(&DownloadRecord {
                track: track("v1"),
                file_path: "/tmp/v1.m4a".into(),
                quality: "high".into(),
                downloaded_at: now - 10,
            })
            .unwrap();
        store
            .sync_offline_playlist(
                "PLmix",
                "Road trip",
                &[track("v1"), track("v2"), track("v3")],
                now,
            )
            .unwrap();
        let progress = store.offline_playlist_progress().unwrap();
        assert_eq!(progress.total, 3);
        assert_eq!(progress.done, 1);
        assert_eq!(progress.pending, 2);
        assert_eq!(progress.failed, 0);
        assert_eq!(progress.active_playlist.as_deref(), Some("Road trip"));

        let due = store.due_offline_playlist_tracks(now, 10).unwrap();
        assert_eq!(due.len(), 2);
        assert_eq!(due[0].track.id, "v2");
        assert_eq!(due[1].track.id, "v3");
        assert_eq!(due[0].playlist_title, "Road trip");

        // Failure backs off and persists; not due again immediately.
        assert!(store.fail_offline_track("v2", "network down", now).unwrap());
        assert!(!store.fail_offline_track("missing", "x", now).unwrap());
        let due_now = store.due_offline_playlist_tracks(now, 10).unwrap();
        assert_eq!(due_now.len(), 1);
        assert_eq!(due_now[0].track.id, "v3");
        let later = now + offline_retry_backoff_secs(1);
        let due_later = store.due_offline_playlist_tracks(later, 10).unwrap();
        assert!(due_later.iter().any(|t| t.track.id == "v2"));
        let progress = store.offline_playlist_progress().unwrap();
        assert_eq!(progress.failed, 1);

        // Cancellation resets the active track to pending without a failure count.
        store.reset_offline_track_pending("v3", now).unwrap();
        assert_eq!(
            store
                .due_offline_playlist_tracks(now, 10)
                .unwrap()
                .iter()
                .filter(|t| t.track.id == "v3")
                .count(),
            1
        );
        // Manual retry makes failed rows due immediately.
        assert_eq!(store.retry_failed_offline_tracks(now).unwrap(), 1);
        assert_eq!(store.due_offline_playlist_tracks(now, 10).unwrap().len(), 2);

        // Download success marks the track done across every playlist row.
        store
            .sync_offline_playlist("PLother", "Other", &[track("v2")], now)
            .unwrap();
        store
            .save_download(&DownloadRecord {
                track: track("v2"),
                file_path: "/tmp/v2.m4a".into(),
                quality: "high".into(),
                downloaded_at: now,
            })
            .unwrap();
        store.mark_offline_track_done("v2").unwrap();
        let progress = store.offline_playlist_progress().unwrap();
        assert_eq!(progress.total, 4);
        assert_eq!(progress.done, 3);
        assert!(store
            .due_offline_playlist_tracks(now, 10)
            .unwrap()
            .iter()
            .all(|t| t.track.id != "v2"));

        // Re-syncing a playlist drops removed tracks but preserves failed state.
        store
            .sync_offline_playlist(
                "PLmix",
                "Road trip",
                &[track("v1"), track("v2"), track("v4")],
                now + 1,
            )
            .unwrap();
        let due = store.due_offline_playlist_tracks(now + 1, 10).unwrap();
        assert!(due.iter().any(|t| t.track.id == "v4"));
        assert!(!due.iter().any(|t| t.track.id == "v3"));

        // Pruning removes playlists that are no longer saved.
        let keep: HashSet<String> = ["PLmix".to_string()].into_iter().collect();
        assert_eq!(store.prune_offline_playlists(&keep).unwrap(), 1);
        let progress = store.offline_playlist_progress().unwrap();
        assert_eq!(progress.total, 3);

        // A downloaded track removed from disk gets queued again on re-sync.
        store.remove_download("v1").unwrap();
        store
            .sync_offline_playlist(
                "PLmix",
                "Road trip",
                &[track("v1"), track("v2"), track("v4")],
                now + 2,
            )
            .unwrap();
        assert!(store
            .due_offline_playlist_tracks(now + 2, 10)
            .unwrap()
            .iter()
            .any(|t| t.track.id == "v1"));
        drop(store);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn playlist_sync_outbox_persists_snapshot_mapping_retries_and_revisions() {
        let path = temp_db_path("playlist-sync");
        let store = Store::open(&path).unwrap();
        let id = store.create_playlist("Road trip").unwrap();
        store.add_track_to_playlist(id, &track("a")).unwrap();
        store.add_track_to_playlist(id, &track("b")).unwrap();

        // Unlinked local mutations do not enqueue anything.
        assert_eq!(store.mark_local_playlist_dirty(id).unwrap(), None);
        assert!(store.local_playlist_sync_task(id).is_none());

        // Explicit save snapshots the local playlist as a create task.
        let rev1 = store.enqueue_local_playlist_sync(id).unwrap().unwrap();
        assert_eq!(rev1, 1);
        let task = store.local_playlist_sync_task(id).unwrap();
        assert_eq!(task.kind, "create");
        assert_eq!(task.title, "Road trip");
        assert_eq!(task.track_ids, vec!["a".to_string(), "b".to_string()]);
        assert!(store.local_playlist_sync_state(id).pending);
        assert!(store
            .local_playlist_sync_state(id)
            .remote_playlist_id
            .is_none());

        // Local edits before the flush bump revision and refresh the snapshot.
        store.remove_track_from_playlist(id, "a").unwrap();
        store.rename_playlist(id, "Renamed").unwrap();
        let rev2 = store.mark_local_playlist_dirty(id).unwrap().unwrap();
        assert_eq!(rev2, 2);
        let task = store.local_playlist_sync_task(id).unwrap();
        assert_eq!(task.kind, "create");
        assert_eq!(task.title, "Renamed");
        assert_eq!(task.track_ids, vec!["b".to_string()]);

        // Stale revision failure/ack must not touch the newer task.
        store
            .fail_playlist_sync(id, rev1, "old failure", 100)
            .unwrap();
        assert!(store
            .local_playlist_sync_task(id)
            .unwrap()
            .last_error
            .is_none());
        assert!(!store.ack_playlist_sync(id, rev1).unwrap());

        // Create succeeds: persist mapping immediately, then finish the task.
        store
            .link_local_playlist_remote(id, "VLPLremote", "Renamed", Some(""))
            .unwrap();
        assert_eq!(
            store.local_playlist_remote_id(id).as_deref(),
            Some("PLremote")
        );
        assert!(store
            .complete_local_playlist_sync(id, rev2, "Renamed", None)
            .unwrap());
        assert!(store.local_playlist_sync_task(id).is_none());
        let state = store.local_playlist_sync_state(id);
        assert_eq!(state.remote_playlist_id.as_deref(), Some("PLremote"));
        assert!(!state.pending);

        // Linked mutations auto-enqueue a sync task carrying the remote id.
        store.add_track_to_playlist(id, &track("c")).unwrap();
        let rev3 = store.mark_local_playlist_dirty(id).unwrap().unwrap();
        let task = store.local_playlist_sync_task(id).unwrap();
        assert_eq!(task.kind, "sync");
        assert_eq!(task.remote_playlist_id.as_deref(), Some("PLremote"));
        assert_eq!(task.track_ids, vec!["b".to_string(), "c".to_string()]);
        assert_eq!(
            store.next_playlist_sync_due_at(),
            Some(task.next_attempt_at)
        );
        let due = store.due_playlist_sync_tasks(i64::MAX, 10).unwrap();
        assert_eq!(due.len(), 1);

        // Failure increments attempts, records error and backs off.
        store.fail_playlist_sync(id, rev3, "offline", 1000).unwrap();
        let failed = store.local_playlist_sync_task(id).unwrap();
        assert_eq!(failed.attempts, 1);
        assert_eq!(failed.last_error.as_deref(), Some("offline"));
        assert!(failed.next_attempt_at > 1000);
        assert!(store.due_playlist_sync_tasks(1000, 10).unwrap().is_empty());
        // A fresh local edit resets attempts/backoff so it retries immediately.
        let _rev4 = store.mark_local_playlist_dirty(id).unwrap().unwrap();
        let fresh = store.local_playlist_sync_task(id).unwrap();
        assert_eq!(fresh.attempts, 0);
        assert!(fresh.last_error.is_none());
        assert!(fresh.next_attempt_at <= now());

        // Unlink cancels pending work and keeps the local playlist.
        store.unlink_local_playlist_remote(id).unwrap();
        assert!(store.local_playlist_remote_id(id).is_none());
        assert!(store.local_playlist_sync_task(id).is_none());
        assert!(store.local_playlist_exists(id));

        // Re-link and delete: local row is removed immediately, a remote delete
        // task keeps the remote id until acknowledged.
        store
            .link_local_playlist_remote(id, "PLremote", "Renamed", None)
            .unwrap();
        store.add_track_to_playlist(id, &track("d")).unwrap();
        store.mark_local_playlist_dirty(id).unwrap();
        let del_rev = store
            .delete_local_playlist_with_sync_cleanup(id)
            .unwrap()
            .unwrap();
        assert!(!store.local_playlist_exists(id));
        assert!(store.local_playlist_remote_id(id).is_none());
        let task = store.local_playlist_sync_task(id).unwrap();
        assert_eq!(task.kind, "delete");
        assert_eq!(task.remote_playlist_id.as_deref(), Some("PLremote"));
        assert!(task.track_ids.is_empty());
        assert_eq!(task.revision, del_rev);
        assert!(store.ack_playlist_sync(id, del_rev).unwrap());
        assert!(store.local_playlist_sync_task(id).is_none());

        // Deleting an unlinked playlist with a pending create cancels the task.
        let id2 = store.create_playlist("Local only").unwrap();
        store.enqueue_local_playlist_sync(id2).unwrap();
        assert!(store.local_playlist_sync_task(id2).is_some());
        assert!(store
            .delete_local_playlist_with_sync_cleanup(id2)
            .unwrap()
            .is_none());
        assert!(store.local_playlist_sync_task(id2).is_none());

        // Logout/account switch clears mappings and pending tasks.
        store.link_local_playlist_remote(id2, "PLx", "x", None).ok();
        store.clear_playlist_sync_data().unwrap();
        assert!(store.local_playlist_remote_link(id2).is_none());
        assert!(store
            .due_playlist_sync_tasks(i64::MAX, 10)
            .unwrap()
            .is_empty());

        drop(store);
        let _ = std::fs::remove_file(&path);
    }
}
