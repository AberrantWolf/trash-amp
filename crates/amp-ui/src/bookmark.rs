//! Persist and restore the user's last playback place and navigation trail.
use super::*;
use amp_core::{ItemId, PlaybackBookmark, SessionBookmark, ViewBookmark};
use std::time::Instant;

const PLAYING_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(5);
const VIEW_DEBOUNCE_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone, PartialEq)]
struct PlaybackFingerprint {
    current: Option<ItemId>,
    track_index: usize,
    sequence_len: usize,
    explicit_start: usize,
    playing: bool,
    seconds_bucket: u64,
}

pub(super) struct Tracker {
    enabled: bool,
    pending_view: Option<ViewBookmark>,
    initial_view: Option<ViewBookmark>,
    awaiting_playback_restore: bool,
    last_playback: Option<PlaybackFingerprint>,
    last_view: Option<ViewBookmark>,
    last_saved_at: Instant,
    last_playback_seconds: f64,
}

impl Tracker {
    pub(super) fn new(args: &[String]) -> Self {
        let override_launch = args.iter().any(|arg| {
            matches!(
                arg.as_str(),
                "--demo"
                    | "--library"
                    | "--settings"
                    | "--search"
                    | "--select-first"
                    | "--server"
                    | "--artist"
                    | "--browse-artists"
                    | "--snapshot"
            )
        });
        Self {
            enabled: !override_launch,
            pending_view: None,
            initial_view: None,
            awaiting_playback_restore: false,
            last_playback: None,
            last_view: None,
            last_saved_at: Instant::now(),
            last_playback_seconds: 0.0,
        }
    }

    /// Restore a saved session bookmark on startup. Playback is staged paused
    /// immediately; view restoration waits if an external catalog hasn't populated yet.
    pub(super) fn restore_initial(
        &mut self,
        ui: &PlayerWindow,
        s: &mut State,
        bookmark: Option<SessionBookmark>,
    ) {
        if !self.enabled {
            return;
        }
        let Some(bookmark) = bookmark else {
            return;
        };
        if let Some(playback) = bookmark.playback
            && !playback.tracks.is_empty()
            && !playback.tracks.iter().any(|t| t.id.library == "demo")
        {
            let index = playback.index.min(playback.tracks.len().saturating_sub(1));
            let explicit_start = playback.explicit_start.unwrap_or(playback.tracks.len());
            self.last_playback = Some(PlaybackFingerprint {
                current: playback.tracks.get(index).map(|t| t.id.clone()),
                track_index: index,
                sequence_len: playback.tracks.len(),
                explicit_start,
                playing: false,
                seconds_bucket: playback.seconds.max(0.0) as u64 / 5,
            });
            self.last_playback_seconds = playback.seconds.max(0.0);
            self.awaiting_playback_restore = true;
            s.playback.restore_bookmark(playback);
        }
        if let Some(view) = bookmark.view {
            if !s.library.albums.is_empty() || !needs_library(&view) {
                browse::restore_view(ui, s, &view);
                self.last_view = Some(browse::export_view(ui, s));
            } else {
                self.initial_view = Some(browse::export_view(ui, s));
                self.pending_view = Some(view);
            }
        }
    }

    pub(super) fn poll(&mut self, ui: &PlayerWindow, s: &mut State) {
        if !self.enabled {
            return;
        }
        if let Some(pending) = self.pending_view.clone() {
            // If the user already navigated away before the library finished loading,
            // do not yank them back to the old view.
            let current_view = browse::export_view(ui, s);
            if self.initial_view.as_ref() != Some(&current_view) {
                self.pending_view = None;
            } else if !s.library.albums.is_empty() {
                self.pending_view = None;
                browse::restore_view(ui, s, &pending);
                self.last_view = Some(browse::export_view(ui, s));
                return;
            } else {
                // Never overwrite the saved bookmark with the placeholder loading view.
                return;
            }
        }

        if s.library.id == "demo" {
            return;
        }

        let snap = s.playback.snapshot();
        if self.awaiting_playback_restore {
            if !snap.sequence.is_empty() {
                self.awaiting_playback_restore = false;
            } else {
                // Wait for PlaybackService to publish the staged bookmark before saving,
                // so tick 1 cannot clobber persisted playback with None.
                return;
            }
        }
        let view = browse::export_view(ui, s);
        let fp = fingerprint(&snap);

        let playing_stopped = self
            .last_playback
            .as_ref()
            .is_some_and(|prev| prev.playing && !fp.playing);
        let track_or_queue_changed = self.last_playback.as_ref().is_none_or(|prev| {
            prev.current != fp.current
                || prev.track_index != fp.track_index
                || prev.sequence_len != fp.sequence_len
                || prev.explicit_start != fp.explicit_start
        });
        let seeked =
            (snap.seconds - self.last_playback_seconds).abs() >= 2.0 && !track_or_queue_changed;
        let periodic_checkpoint =
            fp.playing && self.last_saved_at.elapsed() >= PLAYING_CHECKPOINT_INTERVAL;
        let view_changed = self.last_view.as_ref() != Some(&view)
            && self.last_saved_at.elapsed() >= VIEW_DEBOUNCE_INTERVAL;

        if playing_stopped
            || track_or_queue_changed
            || seeked
            || periodic_checkpoint
            || view_changed
        {
            self.save(s, &snap, view, fp);
        } else {
            self.last_playback_seconds = snap.seconds;
        }
    }

    pub(super) fn flush(&mut self, ui: &PlayerWindow, s: &State) {
        if !self.enabled || s.library.id == "demo" {
            return;
        }
        let snap = s.playback.snapshot();
        let view = browse::export_view(ui, s);
        let fp = fingerprint(&snap);
        self.save(s, &snap, view, fp);
    }

    fn save(
        &mut self,
        s: &State,
        snap: &amp_app::Snapshot,
        view: ViewBookmark,
        fp: PlaybackFingerprint,
    ) {
        let playback = (!snap.sequence.is_empty()
            && !snap.sequence.iter().any(|t| t.id.library == "demo"))
        .then(|| PlaybackBookmark {
            tracks: snap.sequence.to_vec(),
            index: snap.track_index,
            seconds: if snap.seconds.is_finite() {
                snap.seconds.max(0.0)
            } else {
                0.0
            },
            explicit_start: Some(snap.explicit_start),
        });
        s.catalog.save_session_bookmark(SessionBookmark {
            playback,
            view: Some(view.clone()),
        });
        self.last_playback = Some(fp);
        self.last_view = Some(view);
        self.last_saved_at = Instant::now();
        self.last_playback_seconds = snap.seconds;
    }
}

fn needs_library(view: &ViewBookmark) -> bool {
    view.selected_album.is_some()
        || view.detail.is_some()
        || !view.query.is_empty()
        || matches!(view.mode, amp_core::ViewMode::Library)
}

fn fingerprint(snap: &amp_app::Snapshot) -> PlaybackFingerprint {
    PlaybackFingerprint {
        current: snap.current.as_ref().map(|t| t.id.clone()),
        track_index: snap.track_index,
        sequence_len: snap.sequence.len(),
        explicit_start: snap.explicit_start,
        playing: snap.playing,
        seconds_bucket: snap.seconds.max(0.0) as u64 / 5,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use amp_core::{Album, Availability, MediaAccess, Track, ViewMode, ViewTarget, ViewTrailEntry};

    fn sample_library() -> Library {
        let album_id = ItemId {
            library: "local:test".into(),
            provider: "file".into(),
            item: "alb-1".into(),
        };
        let track = |n: u32| Track {
            scan_status: None,
            blocked_reason: None,
            availability: Availability::Available,
            source: None,
            id: ItemId {
                library: "local:test".into(),
                provider: "file".into(),
                item: format!("trk-{n}"),
            },
            title: format!("Track {n}"),
            artist: "Test Artist".into(),
            number: n,
            disc: 1,
            duration_seconds: 180.0,
            access: MediaAccess::File {
                locator: format!("/tmp/track-{n}.flac"),
            },
        };
        Library {
            scan: None,
            id: "local:test".into(),
            root: "/tmp/music".into(),
            albums: vec![Album {
                metadata: Default::default(),
                id: album_id,
                title: "Test Album".into(),
                artist: "Test Artist".into(),
                source_label: "Local".into(),
                tracks: vec![track(1), track(2)],
            }],
            warnings: Vec::new(),
        }
    }

    #[test]
    fn bookmark_round_trips_view_trail_and_defers_until_library_populates() {
        i_slint_backend_testing::init_no_event_loop();
        let ui = PlayerWindow::new().unwrap();
        let db =
            std::env::temp_dir().join(format!("amp-ui-bookmark-{}.sqlite3", uuid::Uuid::new_v4()));
        let services = TestServices::new(&db);
        let library = sample_library();
        let album_id = library.albums[0].id.clone();

        let mut state = State {
            playback: services.playback(),
            artwork: Arc::default(),
            browser: browse::Browser::default(),
            library: Arc::new(Library::default()),
            selected: None,
            selected_sources: Default::default(),
            catalog: services.catalog(),
            folders: Arc::from([]),
            catalog_revision: 0,
            catalog_replacement: 0,
            preferences: Preferences::default(),
        };
        ui.set_home(true);

        let saved = SessionBookmark {
            playback: Some(PlaybackBookmark {
                tracks: library.albums[0].tracks.clone(),
                index: 1,
                seconds: 42.0,
                explicit_start: Some(2),
            }),
            view: Some(ViewBookmark {
                mode: ViewMode::Library,
                selected_album: Some(album_id.clone()),
                selected_track: 1,
                show_library: false,
                show_queue: false,
                query: String::new(),
                detail: Some(ViewTarget::Album(album_id.clone())),
                trail: vec![ViewTrailEntry {
                    query: "Test".into(),
                    section: None,
                    detail: Some(ViewTarget::Artist("Test Artist".into())),
                    selected_track: 0,
                    show_library: true,
                    selected_result: None,
                }],
            }),
        };

        let mut tracker = Tracker::new(&[]);
        tracker.restore_initial(&ui, &mut state, Some(saved));
        // View restore waits while the catalog is still empty, and polling before
        // library population must not overwrite the saved bookmark.
        tracker.poll(&ui, &mut state);
        assert!(ui.get_home());

        // Once the library populates, poll applies the deferred view, selected track, and back trail.
        state.library = Arc::new(library);
        browse::rebuild(&ui, &mut state, true);
        tracker.poll(&ui, &mut state);
        assert!(!ui.get_home());
        assert_eq!(state.selected, Some(0));
        assert_eq!(ui.get_selected_track(), 1);
        assert!(ui.get_can_back());

        // Flushing persists the bookmark via CatalogService into SQLite.
        tracker.flush(&ui, &state);
        drop(tracker);
        drop(state);
        drop(services);
        let reopened = Store::open(&db)
            .unwrap()
            .session_bookmark()
            .unwrap()
            .unwrap();
        let view = reopened.view.unwrap();
        assert_eq!(view.mode, ViewMode::Library);
        assert_eq!(view.selected_album, Some(album_id));
        assert_eq!(view.selected_track, 1);
        assert_eq!(view.trail.len(), 1);
        assert_eq!(view.trail[0].query, "Test");
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn cli_override_flags_disable_bookmark_restore_and_save() {
        for flag in [
            "--demo",
            "--library",
            "--settings",
            "--search",
            "--select-first",
            "--server",
            "--artist",
            "--browse-artists",
            "--snapshot",
        ] {
            let tracker = Tracker::new(&["trash-amp".into(), flag.into()]);
            assert!(!tracker.enabled, "flag {flag} must disable bookmarking");
        }
    }
}
