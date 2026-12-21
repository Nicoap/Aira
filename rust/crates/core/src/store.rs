use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::models::{
    DownloadRecord, FollowedArtist, GoogleAccount, LikeStatus, LocalPlaylistSummary, TopAlbum,
    TopArtist, Track,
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
            CREATE INDEX IF NOT EXISTS idx_play_history_played_at
                ON play_history(played_at);
            CREATE INDEX IF NOT EXISTS idx_play_history_video_id
                ON play_history(video_id);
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
        match rating.as_storage_str() {
            Some(stored) => {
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
                        now()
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
        Ok(out)
    }

    pub fn add_recent(&self, track: &Track) -> Result<()> {
        self.add_recent_at(track, now())
    }

    /// Insert/update a recent track with an explicit timestamp (history sync
    /// preserves the remote newest-first order).
    pub fn add_recent_at(&self, track: &Track, played_at: i64) -> Result<()> {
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
        let mut stmt = self.conn.prepare(
            "SELECT video_id, title, artists, album, duration_secs, thumbnail
             FROM recent ORDER BY played_at DESC, rowid DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], row_to_track)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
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
        Ok(out)
    }

    pub fn add_track_to_playlist(&self, playlist_id: i64, track: &Track) -> Result<bool> {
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
        if followed {
            self.conn.execute(
                "INSERT INTO followed_artists (artist_id, name, thumbnail, followed_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(artist_id) DO UPDATE SET
                    name = excluded.name,
                    thumbnail = excluded.thumbnail,
                    followed_at = excluded.followed_at",
                params![artist.id, artist.name, artist.thumbnail, now()],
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
        Ok(row)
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
        Ok(out)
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
        Ok(out)
    }

    pub fn insert_play_history_entry(
        &self,
        track: &Track,
        played_at: i64,
        played_ms: i64,
    ) -> Result<()> {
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

fn row_to_track(r: &rusqlite::Row<'_>) -> rusqlite::Result<Track> {
    Ok(Track {
        id: r.get(0)?,
        title: r.get(1)?,
        artists: r.get(2)?,
        album: r.get(3)?,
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
            duration_secs: Some(180),
            thumbnail: None,
        }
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
}
