//! A byline is independent of playback. Opening the sheet for a different song must
//! never change the playing song or redirect a late response to the new selection.
use super::*;
use aira_core::song_info::ArtistCredit;

#[derive(Default)]
pub(super) struct Credits {
    cache: HashMap<String, Vec<ArtistCredit>>,
    pending: HashSet<String>,
}

// Source rows use "track:<video id>", while catalog responses carry raw IDs.
fn raw_track_id(id: &str) -> &str {
    id.strip_prefix("track:").unwrap_or(id)
}

fn source_url(id: &str) -> Option<String> {
    let id = raw_track_id(id);
    (id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
    .then(|| format!("https://music.youtube.com/watch?v={id}"))
}

// Old saved rows have a comma-joined display string only. Do not split names
// containing ampersands or slashes. Structured endpoint names always win.
fn fallback_credits(line: &str) -> Vec<ArtistCredit> {
    // Home/Explore track cards may carry "Artist • Album"/"Artist • 111K views"; drop the
    // metadata suffix before splitting artist credits.
    let line = line
        .split(['•', '·'])
        .next()
        .unwrap_or(line)
        .trim()
        .to_string();
    let separated = [" featuring ", " feat. ", " feat ", " ft. ", " ft "]
        .iter()
        .fold(line, |mut line, marker| {
            while let Some(at) = line.to_ascii_lowercase().find(*marker) {
                line.replace_range(at..at + marker.len(), ", ");
            }
            line
        });
    let mut names = HashSet::new();
    separated
        .split([',', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty() && names.insert(s.to_lowercase()))
        .map(|name| ArtistCredit {
            name: name.into(),
            browse_id: String::new(),
        })
        .collect()
}

fn options(artists: &[ArtistCredit]) -> ModelRc<DialogOption> {
    model_rc(
        artists
            .iter()
            .map(|artist| DialogOption {
                label: artist.name.clone().into(),
                value: artist.browse_id.clone().into(),
            })
            .collect(),
    )
}

impl AppState {
    fn credit_list(&self, id: &str, fallback: &str) -> Vec<ArtistCredit> {
        self.credits
            .cache
            .get(id)
            .cloned()
            .unwrap_or_else(|| fallback_credits(fallback))
    }

    fn request_byline(&mut self, id: &str, missing: bool) {
        if source_url(id).is_none()
            || self.credits.cache.contains_key(id)
            || !self.credits.pending.insert(id.into())
        {
            return;
        }
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        let id = id.to_owned();
        self.runtime.spawn(async move {
            let info = catalog.menu_byline(&id, missing).await;
            let _ = tx.send(UiEvent::TrackByline(info));
        });
    }

    pub(super) fn receive_credits(&mut self, ui: &AppWindow, info: &SongInfo) {
        let id = &info.video_id;
        let mut artists = info.artists.clone();
        if artists.is_empty() && !self.credits.cache.contains_key(id) {
            if let Some(name) = info.author.as_ref().filter(|a| !a.is_empty()) {
                // A video uploader is only a fallback for an otherwise unknown artist.
                if [self.current_track.as_ref(), self.track_menu_target.as_ref()]
                    .into_iter()
                    .flatten()
                    .any(|t| t.id == *id && t.artists.trim().is_empty())
                {
                    artists.push(ArtistCredit {
                        name: name.clone(),
                        browse_id: info.author_id.clone().unwrap_or_default(),
                    });
                }
            }
        }
        if !artists.is_empty() {
            if self.credits.cache.len() >= 256 && !self.credits.cache.contains_key(id) {
                if let Some(old) = self.credits.cache.keys().next().cloned() {
                    self.credits.cache.remove(&old);
                }
            }
            self.credits.cache.insert(id.clone(), artists);
        }
        if let Some(track) = self.current_track.as_ref().filter(|t| t.id == *id) {
            self.sync_current_credits(ui, track);
        }
        if let Some(track) = self.track_menu_target.as_ref().filter(|t| t.id == *id) {
            self.sync_menu_credits(ui, track);
        }
        if ui.get_show_credit_picker() && ui.get_credit_track_id().as_str() == id.as_str() {
            if let Some(found) = self.credits.cache.get(id) {
                ui.set_credit_choices(options(found));
            }
        }
    }

    pub(super) fn handle_byline(&mut self, ui: &AppWindow, info: SongInfo) {
        self.credits.pending.remove(&info.video_id);
        self.receive_credits(ui, &info);
        if info.album_id.is_some() {
            self.apply_song_info_album(ui, &info.video_id, &info);
        }
    }

    pub(super) fn sync_current_credits(&self, ui: &AppWindow, track: &Track) {
        let artists = self.credit_list(&track.id, &track.artists);
        ui.set_now_credits(options(&artists));
        if !artists.is_empty() {
            let line = artists
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            ui.set_now_artist(line.clone().into());
            ui.set_now_subtitle(line.into());
        }
    }

    fn sync_menu_credits(&self, ui: &AppWindow, track: &Track) {
        let artists = self.credit_list(&track.id, &track.artists);
        ui.set_track_menu_subtitle(
            artists
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
                .into(),
        );
        ui.set_menu_credits(options(&artists));
    }

    pub(super) fn prepare_menu_credits(&mut self, ui: &AppWindow, track: &Track) {
        ui.set_menu_track_id(track.id.clone().into());
        ui.set_menu_duration(
            track
                .duration_secs
                .map(format_duration)
                .unwrap_or_default()
                .into(),
        );
        self.sync_menu_credits(ui, track);
        self.request_byline(&track.id, track.artists.trim().is_empty());
    }

    fn choose_credit(&mut self, ui: &AppWindow, name: &str, id: &str) {
        let seq = next_request_seq(&mut self.artist_seq);
        if !id.is_empty() {
            self.open_detail(ui, CardKind::Artist, id.into());
            return;
        }
        let name = name.to_owned();
        let catalog = self.catalog.clone();
        let tx = self.event_tx.clone();
        self.runtime.spawn(async move {
            let result = catalog
                .find_credit(&name)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiEvent::OpenArtist { seq, result });
        });
    }

    fn open_credit_line(&mut self, ui: &AppWindow, id: &str, names: &str) {
        let id = raw_track_id(id);
        let artists = self.credit_list(id, names);
        if let [artist] = artists.as_slice() {
            self.choose_credit(ui, &artist.name, &artist.browse_id);
        } else if artists.is_empty() && source_url(id).is_none() {
            ui.set_status_text(self.tr("artist_not_found").into());
        } else {
            next_request_seq(&mut self.artist_seq);
            ui.set_credit_choices(options(&artists));
            ui.set_credit_track_id(id.into());
            ui.set_show_credit_picker(true);
            self.request_byline(id, artists.is_empty());
        }
    }
}

pub(super) fn install(ui: &AppWindow, state: &Rc<RefCell<AppState>>) {
    let weak = ui.as_weak();
    let st = state.clone();
    ui.on_open_track_artists(move |id, names| {
        if let Some(ui) = weak.upgrade() {
            st.borrow_mut().open_credit_line(&ui, &id, &names);
        }
    });
    let weak = ui.as_weak();
    let st = state.clone();
    ui.on_open_artist(move |names| {
        if let Some(ui) = weak.upgrade() {
            let mut s = st.borrow_mut();
            let id = if names == ui.get_now_artist() || names == ui.get_now_subtitle() {
                ui.get_now_track_id()
            } else {
                Default::default()
            };
            s.open_credit_line(&ui, &id, &names);
        }
    });
    let weak = ui.as_weak();
    let st = state.clone();
    ui.on_choose_artist(move |name, id| {
        if let Some(ui) = weak.upgrade() {
            let mut s = st.borrow_mut();
            ui.set_show_credit_picker(false);
            ui.set_show_info_sheet(false);
            s.close_track_menu(&ui);
            s.choose_credit(&ui, &name, &id);
        }
    });
    let weak = ui.as_weak();
    let st = state.clone();
    ui.on_track_source(move |id, copy| {
        let Some(ui) = weak.upgrade() else { return };
        let Some(url) = source_url(&id) else { return };
        if copy {
            let ok = arboard::Clipboard::new()
                .and_then(|mut cb| cb.set_text(url))
                .is_ok();
            ui.set_status_text(
                st.borrow()
                    .tr(if ok { "link_copied" } else { "error_open_link" })
                    .into(),
            );
        } else {
            open_external_url(&url);
        }
    });
    ui.on_raw_track_id(|id| raw_track_id(&id).into());
    ui.on_track_url(|id| source_url(&id).unwrap_or_default().into());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_credits_support_feats_without_splitting_band_names() {
        let artists = fallback_credits("AC/DC, A & B feat. Solo; solo");
        assert_eq!(
            artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
            ["AC/DC", "A & B", "Solo"]
        );
        let suffixed = fallback_credits("Artist One • Album • 2024");
        assert_eq!(
            suffixed.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
            ["Artist One"]
        );
    }

    #[test]
    fn external_source_is_always_a_single_valid_video() {
        assert_eq!(
            source_url("a1234567-_b").unwrap(),
            "https://music.youtube.com/watch?v=a1234567-_b"
        );
        assert_eq!(source_url("a1234567&xb"), None);
        assert_eq!(source_url("local"), None);
        assert_eq!(source_url("track:a1234567-_b"), source_url("a1234567-_b"));
        assert_eq!(source_url("playlist:a1234567-_b"), None);
    }
}
