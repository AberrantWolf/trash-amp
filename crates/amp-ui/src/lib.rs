#[cfg(test)]
use amp_app::PlaybackService;
#[cfg(test)]
use amp_app::catalog::CatalogService;
use amp_app::catalog::{Catalog, Source as CatalogSource};
use amp_app::{Playback, Transport};
use amp_core::{
    AudioProcessingSettings, ColorMode, CrossfeedSettings, DumpPreference, Library, Preferences,
    Track,
};
#[cfg(test)]
use amp_library::Store;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, mpsc},
    time::Duration,
};
slint::include_modules!();

fn processing_settings(ui: &PlayerWindow) -> AudioProcessingSettings {
    AudioProcessingSettings {
        crossfeed: CrossfeedSettings {
            enabled: ui.get_crossfeed_enabled(),
            cutoff_hz: ui.get_crossfeed_cutoff().clamp(300, 2000) as u32,
            feed_db_tenths: ui.get_crossfeed_feed().clamp(10, 150) as u32,
        },
    }
}

/// A launcher supplies sandbox storage and the native capabilities it implements.
/// Absence of a picker hides folder selection without identifying an OS in the UI.
/// Desktop application ID. Linux desktop entries, icons and AppStream metadata
/// use the same name so the window is matched to its launcher.
pub const APP_ID: &str = "org.aberrantwolf.TrashAmp";

pub struct AppConfig {
    pub collector: Arc<amp_collector::Adapter>,
    pub args: Vec<String>,
    pub folder_picker: Option<FolderPicker>,
    pub file_drop: Option<FileDropInstaller>,
    pub media_controls: MediaControlsFactory,
    pub open_url: UrlOpener,
    pub music_access_settings_url: &'static str,
    pub playback: Playback,
    pub catalog: Catalog,
}

/// The host may complete selection asynchronously. Invoke the completion on the UI thread.
/// The host must retain any native access grant for as long as the library uses it.
pub type FolderPicker = Rc<dyn Fn(Box<dyn FnOnce(PathBuf)>)>;

/// The launcher owns the native implementation; the UI only retains its lifetime guard.
pub type MediaSessionGuard = Box<dyn std::any::Any>;
pub type MediaControlsFactory = fn(&slint::Window, Playback) -> Result<MediaSessionGuard, String>;
/// Hosts open external URLs and report failures without blocking the UI loop.
pub type UrlOpened = Box<dyn FnOnce(Result<(), String>) + Send>;
pub type UrlOpener = fn(&str, UrlOpened);

/// File drops are supplied by a desktop host; shared UI stays backend-independent.
pub enum FileDropEvent {
    Hover(bool),
    Files(Vec<PathBuf>),
}
/// Return whether the window is currently accepting drops, including on hover events.
pub type FileDropCallback = Rc<dyn Fn(FileDropEvent) -> bool>;
pub type FileDropInstaller = fn(&slint::Window, FileDropCallback);

mod artwork;
mod bookmark;
mod browse;
mod cli;
mod collector;
mod files;
struct State {
    playback: Playback,
    artwork: Arc<std::collections::BTreeMap<String, String>>,
    browser: browse::Browser,
    library: Arc<Library>,
    selected: Option<usize>,
    selected_sources: std::collections::BTreeMap<String, String>,
    catalog: Catalog,
    folders: Arc<[amp_library::SavedFolder]>,
    catalog_revision: u64,
    catalog_replacement: u64,
    preferences: Preferences,
}
fn time(seconds: f64) -> SharedString {
    let s = seconds.max(0.0) as u64;
    format!("{}:{:02}", s / 60, s % 60).into()
}
fn sort_albums(ui: &PlayerWindow, state: &mut State) {
    ui.set_library_browsable(!state.library.albums.is_empty());
    let selected = state
        .selected
        .and_then(|i| state.library.albums.get(i))
        .map(|a| a.id.clone());
    Arc::make_mut(&mut state.library)
        .albums
        .sort_by_cached_key(|a| {
            let title = a.title.to_lowercase();
            let artist = a.artist.to_lowercase();
            (title, artist, a.id.item.clone())
        });
    state.selected = selected.and_then(|id| state.library.albums.iter().position(|a| a.id == id));
    ui.set_selected_album(state.selected.map(|i| i as i32).unwrap_or(-1));
}
fn albums(ui: &PlayerWindow, state: &State) {
    ui.set_library_browsable(!state.library.albums.is_empty());
    state.playback.set_default_album(None);
    ui.set_selected_album(-1);
    ui.set_tracks(ModelRc::default());
    ui.set_album_title("Select an album".into());
    ui.set_album_artist(state.library.root.clone().into());
}
fn folder_choices(ui: &PlayerWindow, state: &State) {
    ui.set_folder_index(
        state
            .folders
            .iter()
            .position(|folder| folder.id == state.library.id)
            .map_or(-1, |i| i as i32),
    );
    ui.set_folder_libraries(ModelRc::new(VecModel::from(
        state
            .folders
            .iter()
            .map(|folder| SharedString::from(folder.root.as_str()))
            .collect::<Vec<_>>(),
    )));
}
fn wire_folder_selection(ui: &PlayerWindow, state: &Rc<RefCell<State>>) {
    let weak = ui.as_weak();
    let state = state.clone();
    ui.on_folder_selected(move |index| {
        let Some(ui) = weak.upgrade() else { return };
        let id = usize::try_from(index).ok().and_then(|i| {
            state
                .borrow()
                .folders
                .get(i)
                .map(|folder| folder.id.clone())
        });
        if let Some(id) = id {
            ui.set_collector_active(false);
            ui.set_device_library_active(false);
            state.borrow().catalog.open_saved_folder(id);
        } else {
            ui.set_status("Cannot reopen folder: Choose a saved folder".into());
        }
    });
}
fn activate_music_source(
    ui: &PlayerWindow,
    catalog: &Catalog,
    source: &amp_app::sources::SourceDescriptor,
) {
    let current = catalog.snapshot();
    let accepted = match &current.source {
        CatalogSource::External(id) => id.as_str(),
        _ => "folders",
    };
    if accepted != source.id {
        ui.set_library_browsable(false);
    }
    ui.set_collector_active(source.provider == "collector");
    ui.set_collector_online(false);
    ui.set_collector_signing_in(false);
    ui.set_collector_auth_required(false);
    ui.set_collector_auth_message("".into());
    ui.set_connection_kind(ConnectionKind::Disconnected);
    ui.set_device_library_active(source.provider == "apple-library");
    ui.set_list_cards(ModelRc::default());
    ui.set_list_rows(ModelRc::default());
    ui.set_add_to_list_open(false);
    ui.set_can_add_to_list(false);
    ui.set_collection_index(0);
    catalog.select_source(source.id.clone());
}
fn wire_source_selection(ui: &PlayerWindow, state: &Rc<RefCell<State>>) {
    let catalog = state.borrow().catalog.clone();
    let weak = ui.as_weak();
    let sources = catalog.clone();
    ui.on_source_changed(move |index| {
        let snapshot = sources.snapshot();
        if let Some(source) = usize::try_from(index)
            .ok()
            .and_then(|i| snapshot.sources.get(i))
            && let Some(ui) = weak.upgrade()
        {
            activate_music_source(&ui, &sources, source);
        }
    });
    let weak = ui.as_weak();
    let servers = catalog.clone();
    ui.on_server_changed(move |index| {
        let snapshot = servers.snapshot();
        if let Some(source) = usize::try_from(index).ok().and_then(|i| {
            snapshot
                .sources
                .iter()
                .filter(|source| source.provider == "collector")
                .nth(i)
        }) && let Some(ui) = weak.upgrade()
        {
            activate_music_source(&ui, &servers, source);
        }
    });
    let weak = ui.as_weak();
    ui.on_open_device_library(move || {
        let snapshot = catalog.snapshot();
        if let Some(source) = snapshot
            .sources
            .iter()
            .find(|source| source.provider == "apple-library")
            && let Some(ui) = weak.upgrade()
        {
            ui.set_settings(false);
            ui.set_home(true);
            activate_music_source(&ui, &catalog, source);
        }
    });
}
fn render_source_progress(
    ui: &PlayerWindow,
    loading: bool,
    progress: Option<&amp_app::sources::SourceProgress>,
) {
    ui.set_source_loading(loading);
    ui.set_source_progress_message(
        progress
            .map(|progress| progress.message.clone())
            .unwrap_or_else(|| "Loading music library…".into())
            .into(),
    );
    let fraction = progress.and_then(|progress| {
        progress
            .total
            .filter(|total| *total > 0)
            .map(|total| (progress.completed as f32 / total as f32).clamp(0.0, 1.0))
    });
    ui.set_source_progress(fraction.unwrap_or(0.0));
    ui.set_source_progress_indeterminate(fraction.is_none());
}

fn render_catalog(ui: &PlayerWindow, state: &mut State, last_notice: &mut u64) {
    let snapshot = state.catalog.snapshot();
    if snapshot.generation != state.catalog.generation().current() {
        return;
    }
    let version = snapshot.matching_version.min(i32::MAX as u64) as i32;
    if ui.get_album_matching_version() != version
        || ui.get_album_matching_busy() != snapshot.matching_busy
    {
        ui.set_album_matching_version(version);
        ui.set_album_matching_busy(snapshot.matching_busy);
        let mut rows = Vec::new();
        let mut status = if snapshot.matching_busy {
            "Reading audio and searching providers…".to_owned()
        } else {
            snapshot
                .notice
                .as_ref()
                .map(|n| n.message.clone())
                .unwrap_or_else(|| "Choose an album, then find matching releases.".to_owned())
        };
        if let Some(review) = &snapshot.matching_review {
            status = format!(
                "{}: {} possible releases{}{}",
                review.album.title,
                review.matches.len(),
                if review.truncated {
                    " · incomplete search (candidate budget reached)"
                } else {
                    ""
                },
                review
                    .artwork_error
                    .as_ref()
                    .map(|e| format!(" · artwork: {e}"))
                    .unwrap_or_default()
            );
            for candidate in &review.matches {
                let mut mappings: Vec<_> = candidate.mappings.iter().collect();
                mappings.sort_by_key(|mapping| (mapping.medium, mapping.position));
                let tracks = mappings
                    .iter()
                    .map(|m| {
                        let file = review
                            .album
                            .tracks
                            .iter()
                            .find(|t| t.id.item == m.key)
                            .map(|t| t.title.as_str())
                            .unwrap_or("File");
                        let title = candidate
                            .release
                            .media
                            .iter()
                            .find(|d| d.position == Some(m.medium))
                            .and_then(|d| d.tracks.iter().find(|t| t.position == m.position))
                            .map(|t| t.title.as_str())
                            .unwrap_or("Untitled");
                        format!("{file} → disc {}, track {}: {title}", m.medium, m.position)
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let applicable = candidate.complete_tracklist
                    && !candidate.ambiguous_mapping
                    && candidate.duration_conflicts == 0
                    && candidate.mappings.len() == review.album.tracks.len()
                    && candidate.release_tracks == review.album.tracks.len();
                rows.push(AlbumMatchRow {
                    artwork: review
                        .covers
                        .get(&candidate.release.id)
                        .and_then(|p| slint::Image::load_from_path(std::path::Path::new(p)).ok())
                        .unwrap_or_default(),
                    title: candidate.release.title.clone().into(),
                    artist: candidate.release.artist.clone().into(),
                    detail: format!(
                        "{} / {} files matched · {} release tracks{}{}",
                        candidate.mappings.len(),
                        candidate.local_tracks,
                        candidate.release_tracks,
                        if candidate.ambiguous_mapping {
                            " · ambiguous assignment"
                        } else {
                            ""
                        },
                        if candidate.duration_conflicts > 0 {
                            " · duration conflicts"
                        } else {
                            ""
                        }
                    )
                    .into(),
                    tracks: tracks.into(),
                    release: candidate.release.id.clone().into(),
                    applicable,
                });
            }
        }
        if let Some(error) = &snapshot.matching_error {
            status = error.clone();
        }
        ui.set_album_matching_status(status.into());
        ui.set_album_matching_rows(ModelRc::new(VecModel::from(rows)));
    }
    {
        let names = snapshot
            .sources
            .iter()
            .map(|s| SharedString::from(&s.name))
            .collect::<Vec<_>>();
        if !ui.get_sources().iter().eq(names.iter().cloned()) {
            ui.set_sources(ModelRc::new(VecModel::from(names)));
        }
        let servers = snapshot
            .sources
            .iter()
            .filter(|source| source.provider == "collector")
            .collect::<Vec<_>>();
        let names = servers
            .iter()
            .map(|s| SharedString::from(&s.name))
            .collect::<Vec<_>>();
        if !ui.get_servers().iter().eq(names.iter().cloned()) {
            ui.set_servers(ModelRc::new(VecModel::from(names)));
        }
        let accepted = match &snapshot.source {
            CatalogSource::External(id) => id.as_str(),
            _ => "folders",
        };
        let id = snapshot.requested_source.as_deref().unwrap_or(accepted);
        let index = snapshot
            .sources
            .iter()
            .position(|s| s.id == id)
            .map_or(-1, |i| i as i32);
        if ui.get_source_index() != index {
            ui.set_source_index(index);
        }
        let index = servers
            .iter()
            .position(|s| s.id == id)
            .map_or(-1, |i| i as i32);
        if ui.get_server_index() != index {
            ui.set_server_index(index);
        }
        ui.set_device_library_active(
            snapshot
                .sources
                .iter()
                .any(|s| s.id == id && s.provider == "apple-library"),
        );
        ui.set_device_library_available(
            snapshot
                .sources
                .iter()
                .any(|s| s.provider == "apple-library"),
        );
    }
    if state.folders != snapshot.folders {
        state.folders = snapshot.folders.clone();
        folder_choices(ui, state);
    }
    ui.set_source_status(snapshot.source_message.clone().unwrap_or_default().into());
    render_source_progress(
        ui,
        snapshot.scanning && snapshot.requested_source.is_some(),
        snapshot.source_progress.as_ref(),
    );
    if state.catalog_revision != snapshot.library_revision || ui.get_scan_summary().is_empty() {
        render_scan_status(
            ui,
            if snapshot.source == CatalogSource::Local {
                snapshot.library.scan.as_ref()
            } else {
                None
            },
        );
    }
    ui.set_scanning(snapshot.scanning);
    ui.set_scan_progress(
        snapshot
            .progress
            .and_then(|n| {
                n.total
                    .filter(|total| *total > 0)
                    .map(|total| n.completed as f32 / total as f32)
            })
            .unwrap_or(0.0),
    );
    let collector_catalog = matches!(&snapshot.source, CatalogSource::External(id) if snapshot.sources.iter().any(|s| &s.id == id && s.provider == "collector"));
    if !collector_catalog && state.catalog_revision != snapshot.library_revision {
        let replacement = state.catalog_replacement != snapshot.replacement_revision;
        let selected_id = state
            .selected
            .and_then(|i| state.library.albums.get(i))
            .map(|a| a.id.clone());
        let changed_selected = selected_id
            .as_ref()
            .and_then(|id| {
                state
                    .library
                    .albums
                    .iter()
                    .find(|a| &a.id == id)
                    .zip(snapshot.library.albums.iter().find(|a| &a.id == id))
            })
            .is_some_and(|(old, new)| {
                old.title != new.title
                    || old.artist != new.artist
                    || old.source_label != new.source_label
                    || old.tracks.len() != new.tracks.len()
                    || old.tracks.iter().zip(&new.tracks).any(|(a, b)| {
                        a.title != b.title
                            || a.artist != b.artist
                            || a.availability != b.availability
                            || a.blocked_reason != b.blocked_reason
                            || a.scan_status != b.scan_status
                    })
            });
        let selected_track_id = state.selected.and_then(|index| {
            usize::try_from(ui.get_selected_track())
                .ok()
                .and_then(|row| {
                    displayed_tracks(state, index)
                        .get(row)
                        .map(|track| track.id.clone())
                })
        });
        let had_selection = selected_id.is_some();
        let library_changed = !Arc::ptr_eq(&state.library, &snapshot.library);
        let artwork_changed = state.artwork != snapshot.artwork;
        state.library = snapshot.library.clone();
        let album_keys = state
            .library
            .albums
            .iter()
            .map(album_key)
            .collect::<std::collections::BTreeSet<_>>();
        state
            .selected_sources
            .retain(|key, _| album_keys.contains(key));
        state.artwork = snapshot.artwork.clone();
        state.selected = if replacement {
            None
        } else {
            selected_id.and_then(|id| state.library.albums.iter().position(|a| a.id == id))
        };
        ui.set_library_browsable(!state.library.albums.is_empty());
        ui.set_selected_album(state.selected.map_or(-1, |i| i as i32));
        folder_choices(ui, state);
        if replacement || (had_selection && state.selected.is_none()) {
            albums(ui, state);
        } else if changed_selected && let Some(index) = state.selected {
            let showing_library = ui.get_show_library();
            let showing_queue = ui.get_show_queue();
            let showing_artist = ui.get_artist_view();
            select(ui, state, index);
            ui.set_show_library(showing_library);
            ui.set_show_queue(showing_queue);
            ui.set_artist_view(showing_artist);
            let track = selected_track_id
                .and_then(|id| {
                    displayed_tracks(state, index)
                        .iter()
                        .position(|t| t.id == id)
                })
                .map_or(-1, |i| i as i32);
            ui.set_selected_track(track);
        } else if artwork_changed
            && let Some(album) = state
                .selected
                .and_then(|index| state.library.albums.get(index))
            && !ui.get_artist_view()
            && !(ui.get_show_queue() && ui.get_adhoc_queue())
        {
            ui.set_album_art(
                state
                    .artwork
                    .get(&album.id.item)
                    .and_then(|path| artwork::load(std::path::Path::new(path)))
                    .unwrap_or_default(),
            );
        }
        if library_changed || replacement {
            browse::set_search_scope(ui, state, None);
            browse::request_rebuild(ui, state, replacement);
        } else if artwork_changed {
            browse::refresh_artwork(ui, state);
        }
    }
    state.catalog_revision = snapshot.library_revision;
    state.catalog_replacement = snapshot.replacement_revision;
    if let Some(notice) = snapshot.notice
        && notice.revision != *last_notice
    {
        *last_notice = notice.revision;
        ui.set_status(notice.message.into());
    }
}
fn render_scan_status(ui: &PlayerWindow, summary: Option<&amp_core::ScanSummary>) {
    let Some(summary) = summary.filter(|summary| summary.incomplete) else {
        ui.set_scan_summary(SharedString::default());
        ui.set_scan_details(SharedString::default());
        ui.set_scan_details_open(false);
        return;
    };
    ui.set_scan_summary(summary.message().into());
    let mut details = format!(
        "{} tracks added · {} tracks removed · {} tracks not verified\nYou can still try playing tracks that weren’t verified.",
        summary.added, summary.removed, summary.unverified,
    );
    for issue in summary.issues.iter().take(200) {
        details.push_str(&format!("\n\n{}\n{}", issue.path, issue.reason));
    }
    if summary.issues.len() > 200 {
        details.push_str(&format!(
            "\n\n{} more locations couldn’t be checked.",
            summary.issues.len() - 200
        ));
    }
    ui.set_scan_details(details.into());
}
fn album_key(album: &amp_core::Album) -> String {
    serde_json::to_string(&album.id).expect("album identity is serializable")
}
fn disc_sources(album: &amp_core::Album) -> Vec<(String, u32, bool)> {
    let mut sources = std::collections::BTreeMap::<String, (u32, bool)>::new();
    for track in &album.tracks {
        if let Some(source) = &track.source {
            let entry = sources
                .entry(source.representation.clone())
                .or_insert((track.disc, false));
            entry.1 |= track.playback_block().is_none();
        }
    }
    let mut sources: Vec<_> = sources
        .into_iter()
        .map(|(id, (disc, playable))| (id, disc, playable))
        .collect();
    sources.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
    sources
}
fn displayed_tracks(state: &State, index: usize) -> Vec<Track> {
    let Some(album) = state.library.albums.get(index) else {
        return vec![];
    };
    let source = state.selected_sources.get(&album_key(album));
    album
        .tracks
        .iter()
        .filter(|track| {
            source.is_none_or(|id| {
                track
                    .source
                    .as_ref()
                    .is_some_and(|source| &source.representation == id)
            })
        })
        .cloned()
        .collect()
}
fn select(ui: &PlayerWindow, state: &mut State, index: usize) {
    let Some(album) = state.library.albums.get(index) else {
        return;
    };
    ui.set_album_matching_available(
        album.id.provider != "collector"
            && state.catalog.snapshot().source == CatalogSource::Local
            && album
                .tracks
                .iter()
                .all(|track| matches!(track.access, amp_core::MediaAccess::File { .. })),
    );
    let sources = disc_sources(album);
    let key = album_key(album);
    if let Some(selected) = state.selected_sources.get(&key)
        && !sources.iter().any(|(id, _, _)| id == selected)
    {
        state.selected_sources.remove(&key);
    }
    // A single source disc needs no selector; alternatives stay explicit.
    let disc_count = sources
        .iter()
        .map(|(_, disc, _)| disc)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    if sources.len() == 1
        && !state.selected_sources.contains_key(&key)
        && let Some((id, _, _)) = sources
            .iter()
            .find(|(_, _, playable)| *playable)
            .or(sources.first())
    {
        state.selected_sources.insert(key.clone(), id.clone());
    }
    let selected_source = state.selected_sources.get(&key);
    let ambiguous = selected_source.is_none() && disc_count < sources.len();
    let tracks = displayed_tracks(state, index);
    ui.set_album_ambiguous(ambiguous);
    state
        .playback
        .set_default_album(Some((tracks.clone(), ambiguous)));
    ui.set_album_source_index(
        selected_source
            .and_then(|id| sources.iter().position(|(source, _, _)| source == id))
            .map_or(0, |i| i as i32 + 1),
    );
    ui.set_album_sources(ModelRc::new(VecModel::from(
        std::iter::once(SharedString::from(if ambiguous {
            "Choose a disc"
        } else {
            "All discs"
        }))
        .chain(sources.iter().map(|(id, disc, _)| {
            let alternatives: Vec<_> = sources
                .iter()
                .filter(|(_, number, _)| number == disc)
                .collect();
            if alternatives.len() > 1 {
                let version = alternatives
                    .iter()
                    .position(|(source, _, _)| source == id)
                    .unwrap()
                    + 1;
                SharedString::from(format!("Disc {disc} · Version {version}"))
            } else {
                SharedString::from(format!("Disc {disc}"))
            }
        }))
        .collect::<Vec<_>>(),
    )));
    ui.set_show_disc_selector(sources.len() > 1);
    state.selected = Some(index);
    ui.set_artist_view(false);
    ui.set_show_queue(false);
    ui.set_active_track(-1);
    ui.set_selected_track(-1);
    ui.set_show_library(false);
    ui.set_selected_album(index as i32);
    ui.set_album_art(
        state
            .artwork
            .get(&album.id.item)
            .and_then(|p| artwork::load(std::path::Path::new(p)))
            .unwrap_or_default(),
    );
    ui.set_album_title(album.title.clone().into());
    ui.set_album_artist(album.artist.clone().into());
    ui.set_tracks(ModelRc::new(VecModel::from(
        tracks
            .iter()
            .map(|t| TrackRow {
                title: t.title.clone().into(),
                scan_status: t
                    .scan_status
                    .as_ref()
                    .map(|s| s.label())
                    .unwrap_or_default()
                    .into(),
                status: t
                    .blocked_reason
                    .map(|reason| reason.message())
                    .unwrap_or(match t.availability {
                        amp_core::Availability::Available | amp_core::Availability::Downloaded => {
                            ""
                        }
                        amp_core::Availability::Preparing => "Preparing",
                        amp_core::Availability::Unavailable => "Unavailable",
                        amp_core::Availability::Unsupported => "Unsupported",
                    })
                    .into(),
                duration: time(t.duration_seconds),
                number: format!("{:02}", t.number).into(),
            })
            .collect::<Vec<_>>(),
    )));
    ui.set_status(album.source_label.clone().into());
}
fn wire_album_track_keyboard(ui: &PlayerWindow) {
    let weak = ui.as_weak();
    ui.on_move_album_track_selection(move |direction, viewport| {
        let Some(ui) = weak.upgrade() else { return };
        use slint::Model;
        let tracks = ui.get_tracks();
        if tracks.row_count() == 0 {
            return;
        }
        let previous = ui.get_selected_track();
        let last = tracks.row_count().saturating_sub(1) as i32;
        let selected = if previous < 0 {
            0
        } else {
            (previous + direction).clamp(0, last)
        };
        if selected != previous {
            ui.set_selected_track(selected);
            ui.invoke_album_track_selected();
        }
        let top = tracks
            .iter()
            .take(selected as usize)
            .map(|track| ui.invoke_album_track_height(track))
            .sum::<f32>();
        let Some(track) = tracks.row_data(selected as usize) else {
            return;
        };
        let height = ui.invoke_album_track_height(track);
        let y = ui.get_track_y();
        ui.set_track_y(y.clamp(-top, (viewport - height).max(0.) - top).min(0.));
    });
}

pub(crate) fn show_blocked_track(ui: &PlayerWindow, track: &Track) -> bool {
    let Some(reason) = track.playback_block() else {
        return false;
    };
    ui.set_status(reason.into());
    if track.blocked_reason == Some(amp_core::PlaybackBlockReason::NotLocal)
        && track.id.provider == "apple-library"
    {
        ui.set_error_title("Not on this device".into());
        ui.set_error_message(
            "This track is in your Device Music Library, but its audio file is not downloaded on this device. Apple does not allow other apps to download music for you.\n\nTo play it in Trash Amp, open the Music app and download the album or song (for iTunes Store purchases or synced cloud music), or sync DRM-free music onto this device from a computer."
                .into(),
        );
    }
    true
}

fn start(ui: &PlayerWindow, state: &mut State, index: usize) {
    let Some(selected) = state.selected else {
        return;
    };
    let tracks = displayed_tracks(state, selected);
    if index >= tracks.len() {
        return;
    }
    if index == 0 && ui.get_album_ambiguous() {
        ui.set_status("Choose a source disc before playing this album".into());
        return;
    }
    if show_blocked_track(ui, &tracks[index]) {
        return;
    }
    state.playback.play_album(tracks, index);
    ui.set_status("Playing album".into());
}

/// Read the latest presentation snapshot. This never drives engine events,
/// transport commands, queue progression or native media metadata publication.
fn render_playback(ui: &PlayerWindow, state: &State, last_notice: &mut u64) {
    let snapshot = state.playback.snapshot();
    ui.set_adhoc_queue(
        snapshot
            .current
            .as_ref()
            .is_some_and(|t| t.id.library.starts_with("drop:")),
    );
    let upcoming = snapshot
        .up_next
        .iter()
        .filter(|track| {
            !snapshot
                .unplayable
                .iter()
                .any(|failed| failed.track.id == track.id)
        })
        .map(|track| SharedString::from(collector::queue_label(track)))
        .chain(snapshot.unplayable.iter().map(|failed| {
            SharedString::from(format!(
                "{} · Currently unplayable: {}",
                collector::queue_label(&failed.track),
                failed.reason
            ))
        }))
        .collect::<Vec<_>>();
    use slint::Model;
    if ui.get_queued().iter().collect::<Vec<_>>() != upcoming {
        ui.set_queued(ModelRc::new(VecModel::from(upcoming)));
    }
    ui.set_active_track(
        state
            .selected
            .and_then(|i| state.library.albums.get(i))
            .and_then(|_album| {
                snapshot.current.as_ref().and_then(|current| {
                    displayed_tracks(state, state.selected.unwrap())
                        .iter()
                        .position(|track| track.id == current.id)
                })
            })
            .map_or(-1, |i| i as i32),
    );
    ui.set_playing(snapshot.playing);
    ui.set_has_current_track(snapshot.current.is_some());
    ui.set_level(snapshot.level);
    if let Some(track) = &snapshot.current {
        ui.set_now_title(track.title.clone().into());
        ui.set_now_artist(track.artist.clone().into());
        ui.set_elapsed(time(snapshot.seconds));
        ui.set_duration(time(track.duration_seconds));
        if !ui.get_scrubbing() {
            ui.set_progress(if track.duration_seconds > 0.0 {
                (snapshot.seconds / track.duration_seconds).clamp(0.0, 1.0) as f32
            } else {
                0.0
            });
        }
    }
    if let Some(notice) = snapshot.notice
        && notice.revision != *last_notice
    {
        *last_notice = notice.revision;
        ui.set_status(notice.message.into());
    }
}

/// Shared Slint presentation. Platform services are supplied by the launcher.
/// The application service owns playback independently of this presentation loop.
pub fn run(config: AppConfig) -> anyhow::Result<()> {
    let AppConfig {
        args,
        collector,
        folder_picker,
        file_drop,
        media_controls,
        open_url,
        music_access_settings_url,
        playback,
        catalog,
    } = config;
    if args.iter().any(|a| a == "--help") {
        println!(
            "trash-amp [--demo] [--library PATH] [--server HTTPS_URL] [--trust PEM_OR_PAIRING_JSON]\n--demo loads a generated 2,000-album layout fixture (no audio).\nTRASH_AMP_DATA_DIR overrides the local cache directory."
        );
        return Ok(());
    }
    let initial = catalog.bootstrap_snapshot()?;
    let mut library = if args.iter().any(|a| a == "--demo") {
        amp_library::demo_library()
    } else {
        (*initial.library).clone()
    };
    if args.iter().any(|a| a == "--demo-appearances") && library.id == "demo" {
        library.albums.truncate(32);
        for album in &mut library.albums {
            album.tracks[0].artist = "The Late Hours".into();
        }
    }
    if library.id == "demo" {
        catalog.show_transient(library);
    }
    let initial = catalog.bootstrap_snapshot()?;
    let library = initial.library.clone();
    let preferences = initial.preferences.clone();
    let ui = PlayerWindow::new()?;
    // Must follow platform creation and precede the first show.
    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
    slint::set_xdg_app_id(APP_ID)?;
    ui.set_home(true);
    {
        let weak = ui.as_weak();
        ui.on_music_access_settings(move || {
            let weak = weak.clone();
            open_url(
                music_access_settings_url,
                Box::new(move |result| {
                    if let Err(error) = result {
                        let _ = weak.upgrade_in_event_loop(move |ui| {
                            ui.set_error_title("Unable to open settings".into());
                            ui.set_error_message(error.into());
                        });
                    }
                }),
            );
        });
    }

    ui.set_can_open_folder(folder_picker.is_some());
    ui.set_touch_input(cfg!(any(target_os = "ios", target_os = "android")));
    ui.global::<ButtonHints>()
        .set_hover_tooltips(!cfg!(any(target_os = "ios", target_os = "android")));
    if folder_picker.is_none() {
        ui.set_status(
            "Choose Device Music Library or connect a Collector server in Settings.".into(),
        );
    }
    ui.set_application_version(env!("CARGO_PKG_VERSION").into());
    ui.set_sort_order(i32::from(preferences.browse_artists));
    ui.set_dark_mode(preferences.color_mode == ColorMode::Dark);
    ui.set_oled_mode(preferences.oled_mode);
    ui.set_reduced_motion(preferences.reduced_motion);
    ui.set_prefer_raw(preferences.dump_preference == DumpPreference::Redumper);
    ui.set_automatic_metadata(preferences.automatic_metadata);
    ui.set_acoustid_api_key(preferences.acoustid_api_key.clone().into());
    ui.set_text_scale(preferences.text_scale);
    ui.set_audio_buffer_seconds(preferences.audio_buffer_seconds.clamp(3, 60) as i32);
    playback.set_buffer_seconds(preferences.audio_buffer_seconds);
    let processing = preferences.audio_processing.normalized();
    ui.set_crossfeed_enabled(processing.crossfeed.enabled);
    ui.set_crossfeed_cutoff(processing.crossfeed.cutoff_hz as i32);
    ui.set_crossfeed_feed(processing.crossfeed.feed_db_tenths as i32);
    playback.set_processing(processing);
    let state = Rc::new(RefCell::new(State {
        playback: playback.clone(),
        artwork: Default::default(),
        browser: browse::Browser::default(),
        library,
        selected: None,
        selected_sources: Default::default(),
        catalog: catalog.clone(),
        folders: initial.folders,
        catalog_revision: initial.library_revision,
        catalog_replacement: initial.replacement_revision,
        preferences,
    }));
    sort_albums(&ui, &mut state.borrow_mut());
    albums(&ui, &state.borrow());
    if folder_picker.is_none() && state.borrow().library.albums.is_empty() {
        ui.set_album_artist("Choose a music source on Home.".into());
    }
    browse::request_rebuild(&ui, &mut state.borrow_mut(), true);
    browse::wire(&ui, &state);
    wire_album_track_keyboard(&ui);
    let generation = catalog.generation();
    let mut collector =
        collector::Controller::new(&ui, &state, collector, generation.clone(), open_url)?;
    folder_choices(&ui, &state.borrow());
    let scan: Rc<dyn Fn(PathBuf)> = {
        let catalog = catalog.clone();
        Rc::new(move |root| catalog.scan_folder(root))
    };
    wire_folder_selection(&ui, &state);
    {
        let state = state.clone();
        ui.on_refresh_folder(move || {
            state.borrow().catalog.refresh_source();
        });
    }
    {
        let scan = scan.clone();
        let weak = ui.as_weak();
        ui.on_open_folder(move || {
            if let Some(pick) = &folder_picker {
                let weak = weak.clone();
                let scan = scan.clone();
                pick(Box::new(move |path| {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_collector_active(false);
                        ui.set_device_library_active(false);
                        ui.set_home(false);
                        scan(path);
                    }
                }));
            }
        });
    }
    {
        let weak = ui.as_weak();
        let catalog = catalog.clone();
        ui.on_demo(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_collector_active(false);
                ui.set_device_library_active(false);
            }
            catalog.show_transient(amp_library::demo_library());
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_play_track(move |i| {
            if let Some(ui) = weak.upgrade() {
                let mut s = state.borrow_mut();
                browse::clear_track_context(&mut s);
                start(&ui, &mut s, i as usize)
            }
        });
    }
    {
        let find_state = state.clone();
        ui.on_find_album_matches(move || {
            let s = find_state.borrow();
            if let Some(album) = s.selected.and_then(|i| s.library.albums.get(i)) {
                s.catalog.find_album_matches(album.id.clone());
            }
        });
        let catalog = catalog.clone();
        ui.on_cancel_album_matching(move || catalog.cancel_album_matching());
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_apply_album_match(move |release| {
            if let Some(ui) = weak.upgrade() {
                let s = state.borrow();
                s.catalog.apply_album_match(
                    ui.get_album_matching_version().max(0) as u64,
                    release.to_string(),
                );
            }
        });
    }
    {
        let weak = ui.as_weak();
        let state = state.clone();
        ui.on_play_album(move || {
            let s = state.borrow();
            if let Some(index) = s.selected {
                let tracks = displayed_tracks(&s, index);
                if tracks.iter().all(|t| t.playback_block().is_some()) {
                    if let (Some(ui), Some(first)) = (weak.upgrade(), tracks.first()) {
                        show_blocked_track(&ui, first);
                    }
                    return;
                }
                s.playback.play_album_start(tracks);
            }
        });
    }
    {
        let playback = playback.clone();
        ui.on_toggle_play(move || playback.transport(Transport::Toggle));
    }
    {
        let playback = playback.clone();
        ui.on_next(move || playback.transport(Transport::Next));
    }
    {
        let playback = playback.clone();
        ui.on_previous(move || playback.transport(Transport::Previous));
    }
    {
        let playback = playback.clone();
        ui.on_seek(move |fraction| {
            playback.transport(Transport::SeekFraction(f64::from(fraction)))
        });
    }
    {
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_enqueue(move |i| {
            let mut s = state.borrow_mut();
            let t = s
                .selected
                .and_then(|a| s.library.albums.get(a))
                .and_then(|_| {
                    displayed_tracks(&s, s.selected.unwrap())
                        .get(i as usize)
                        .cloned()
                });
            if let Some(t) = t
                && let Some(ui) = weak.upgrade()
            {
                browse::enqueue_track(&ui, &mut s, t);
            }
        });
    }
    {
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_clear_queue(move || {
            let s = state.borrow();
            s.playback.clear_queue();
            if let Some(ui) = weak.upgrade() {
                ui.set_queued(ModelRc::default())
            }
        });
    }
    {
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_preferences_changed(move || {
            if let Some(ui) = weak.upgrade() {
                let mut s = state.borrow_mut();
                s.preferences.color_mode = if ui.get_dark_mode() {
                    ColorMode::Dark
                } else {
                    ColorMode::Light
                };
                s.preferences.oled_mode = ui.get_oled_mode();
                s.preferences.text_scale = ui.get_text_scale();
                s.preferences.audio_buffer_seconds =
                    ui.get_audio_buffer_seconds().clamp(3, 60) as u32;
                s.preferences.reduced_motion = ui.get_reduced_motion();
                s.preferences.automatic_metadata = ui.get_automatic_metadata();
                s.preferences.acoustid_api_key = ui.get_acoustid_api_key().trim().to_owned();
                s.preferences.dump_preference = if ui.get_prefer_raw() {
                    DumpPreference::Redumper
                } else {
                    DumpPreference::BinCue
                };
                let processing = processing_settings(&ui);
                if s.preferences.audio_processing != processing {
                    s.preferences.audio_processing = processing;
                    s.playback.set_processing(processing);
                }
                s.catalog.save_preferences(s.preferences.clone());
            }
        });
    }
    {
        let state = state.clone();
        let weak = ui.as_weak();
        ui.on_sort_changed(move || {
            if let Some(ui) = weak.upgrade() {
                let mut s = state.borrow_mut();
                s.preferences.browse_artists = ui.get_sort_order() == 1;
                browse::mode_changed(&ui, &mut s);
                s.catalog.save_preferences(s.preferences.clone());
            }
        });
    }
    let file_load = files::Controller::new(&ui, state.clone(), file_drop);
    let bookmarks = Rc::new(RefCell::new(bookmark::Tracker::new(&args)));
    let mut last_notice = 0;
    let mut last_catalog_notice = 0;
    const ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(50);
    const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(250);
    let timer = Rc::new(slint::Timer::default());
    {
        let state = state.clone();
        let bookmarks = bookmarks.clone();
        let weak = ui.as_weak();
        let timer_ref = Rc::downgrade(&timer);
        let mut last_layout: Option<(f32, f32, f32)> = None;
        let mut fast_polling = true;
        timer.start(
            slint::TimerMode::Repeated,
            ACTIVE_POLL_INTERVAL,
            move || {
                let Some(ui) = weak.upgrade() else { return };
                let size = ui.window().size().to_logical(ui.window().scale_factor());
                let scale = ui.get_text_scale();
                let layout = (size.width, size.height, scale);
                let layout_changed = last_layout != Some(layout);
                if layout_changed {
                    last_layout = Some(layout);
                    ui.set_wide(size.width > 720.0 * scale);
                    ui.set_short(size.height < 420.0 * scale);
                }
                let artwork_changed = artwork::poll();
                file_load.poll();
                collector.poll();
                let mut s = state.borrow_mut();
                browse::poll(&ui, &mut s);
                render_catalog(&ui, &mut s, &mut last_catalog_notice);
                render_playback(&ui, &s, &mut last_notice);
                bookmarks.borrow_mut().poll(&ui, &mut s);
                if artwork_changed
                    && let Some(album) = s.selected.and_then(|index| s.library.albums.get(index))
                {
                    ui.set_album_art(
                        s.artwork
                            .get(&album.id.item)
                            .and_then(|path| artwork::load(std::path::Path::new(path)))
                            .unwrap_or_default(),
                    );
                }
                let catalog_snap = s.catalog.snapshot();
                let active = ui.get_playing()
                    || ui.get_scrubbing()
                    || layout_changed
                    || artwork_changed
                    || artwork::is_pending()
                    || file_load.is_active()
                    || collector.is_active(&ui)
                    || browse::is_active(&s)
                    || catalog_snap.scanning
                    || catalog_snap.enriching
                    || catalog_snap.matching_busy
                    || catalog_snap.source_progress.is_some();
                if active != fast_polling {
                    fast_polling = active;
                    if let Some(timer) = timer_ref.upgrade() {
                        timer.set_interval(if active {
                            ACTIVE_POLL_INTERVAL
                        } else {
                            IDLE_POLL_INTERVAL
                        });
                    }
                }
            },
        );
    }
    if !args.iter().any(|a| a == "--library" || a == "--demo")
        && state
            .borrow()
            .library
            .albums
            .first()
            .is_none_or(|a| a.id.provider != "collector")
    {
        catalog.enrich_current();
    }
    cli::apply_launch_args(&ui, &state, &args, &*scan)?;
    bookmarks.borrow_mut().restore_initial(
        &ui,
        &mut state.borrow_mut(),
        catalog.snapshot().session_bookmark,
    );
    // Create the native session after the window handle exists. The session
    // calls the service directly and publishes via its host dispatcher.
    ui.show()?;
    let _media_session = match media_controls(ui.window(), playback) {
        Ok(session) => Some(session),
        Err(error) => {
            eprintln!("Media keys unavailable: {error}");
            ui.set_status(format!("Media keys unavailable: {error}").into());
            None
        }
    };
    ui.run()?;
    bookmarks.borrow_mut().flush(&ui, &state.borrow());
    Ok(())
}

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::TestServices;
