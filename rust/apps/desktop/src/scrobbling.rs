use aira_core::scrobble::{ScrobbleManager, ScrobbleTrack};
use aira_core::settings::ScrobblingSettings;
use aira_core::{LikeStatus, Track};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};

fn bundled_credentials() -> (String, String) {
    let blob = include_bytes!(concat!(env!("OUT_DIR"), "/lastfm.bin"));
    let decoded: Vec<u8> = std::hint::black_box(blob.as_slice())
        .chunks_exact(2)
        .map(|pair| pair[0] ^ pair[1])
        .collect();
    let text = String::from_utf8(decoded).unwrap_or_default();
    text.split_once('\0')
        .map(|(key, secret)| (key.to_owned(), secret.to_owned()))
        .unwrap_or_default()
}

pub fn credentials() -> (String, String) {
    let get = |name| {
        std::env::var(name)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    match (get("LASTFM_API_KEY"), get("LASTFM_API_SECRET")) {
        (Some(key), Some(secret)) => (key, secret),
        _ => bundled_credentials(),
    }
}

pub struct Feedback {
    track: ScrobbleTrack,
    rating: LikeStatus,
    session: Option<String>,
    token: Option<String>,
}

impl Feedback {
    pub fn new(
        settings: &ScrobblingSettings,
        track: &Track,
        previous: LikeStatus,
        rating: LikeStatus,
    ) -> Option<Self> {
        // Last.fm only supports changing the loved flag.
        let session = (settings.last_fm.is_configured()
            && (previous == LikeStatus::Like || rating == LikeStatus::Like))
            .then(|| settings.last_fm.session_key.clone());
        let token = settings
            .listen_brainz
            .is_configured()
            .then(|| settings.listen_brainz.token.clone());
        if previous == rating || (session.is_none() && token.is_none()) {
            return None;
        }
        let track = ScrobbleTrack::from_track(track);
        track.is_valid().then_some(Self {
            track,
            rating,
            session,
            token,
        })
    }

    // Serialize clicks so an older like cannot overtake a later undo.
    pub async fn run(manager: Arc<Mutex<ScrobbleManager>>, mut rx: mpsc::UnboundedReceiver<Self>) {
        while let Some(event) = rx.recv().await {
            let (lastfm, brainz) = {
                let guard = manager.lock().await;
                let current = guard.settings();
                let lastfm = event
                    .session
                    .filter(|s| current.lastfm_enabled && s == &current.lastfm_session_key)
                    .map(|s| (guard.lastfm().clone(), s));
                let brainz = event
                    .token
                    .filter(|s| current.listenbrainz_enabled && s == &current.listenbrainz_token)
                    .map(|s| (guard.listenbrainz().clone(), s));
                (lastfm, brainz)
            };
            tokio::join!(
                async {
                    if let Some((client, session)) = lastfm {
                        if let Err(e) = client
                            .set_loved(&session, &event.track, event.rating == LikeStatus::Like)
                            .await
                        {
                            eprintln!("Last.fm feedback failed: {:?}", e.kind());
                        }
                    }
                },
                async {
                    if let Some((client, token)) = brainz {
                        if let Err(e) = client
                            .submit_feedback(&token, &event.track, event.rating)
                            .await
                        {
                            eprintln!("ListenBrainz feedback failed: {:?}", e.kind());
                        }
                    }
                }
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use LikeStatus::{Dislike, Like, None as Neutral};

    #[test]
    fn only_loved_flag_changes_go_to_lastfm() {
        let track = Track {
            artists: "Artist".into(),
            title: "Title".into(),
            ..Default::default()
        };
        let mut settings = ScrobblingSettings::default();
        settings.last_fm.session_key = "session".into();
        settings.listen_brainz.token = "token".into();
        assert!(Feedback::new(&settings, &track, Neutral, Like).is_none());
        settings.last_fm.enabled = true;
        settings.listen_brainz.enabled = true;
        assert!(Feedback::new(&settings, &track, Like, Like).is_none());
        for (old, new, lastfm) in [
            (Neutral, Like, true),
            (Like, Neutral, true),
            (Like, Dislike, true),
            (Dislike, Like, true),
            (Neutral, Dislike, false),
            (Dislike, Neutral, false),
        ] {
            let event = Feedback::new(&settings, &track, old, new).unwrap();
            assert_eq!(event.session.is_some(), lastfm);
            assert!(event.token.is_some());
        }
    }
}
