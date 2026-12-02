//! Presentation/navigation adapter. Row positions never serve as catalog identities.
use super::*;
use amp_core::browse::{CatalogIndex, Entry, Results, Target};
use std::time::Instant;

#[derive(Clone, Default)]
struct Location {
    query: String,
    section: Option<usize>,
    detail: Option<Target>,
    browser_y: f32,
    detail_y: f32,
    track_y: f32,
    selected_track: i32,
    show_library: bool,
    selected_result: Option<Target>,
}
#[derive(Clone)]
enum Action {
    Open(Target),
    More(usize),
    None,
}
struct SearchReply {
    query_version: u64,
    catalog_version: u64,
    update: SearchUpdate,
}
enum SearchUpdate {
    Cached {
        results: Results,
        awaiting_server: bool,
    },
    Online(anyhow::Result<Option<(Vec<Entry>, Library)>>),
}

#[derive(Default)]
struct SearchResults {
    artists: Arc<Vec<Entry>>,
    albums: Arc<Vec<Entry>>,
    tracks: Arc<Vec<Entry>>,
}

impl From<Results> for SearchResults {
    fn from(results: Results) -> Self {
        Self {
            artists: Arc::new(results.artists),
            albums: Arc::new(results.albums),
            tracks: Arc::new(results.tracks),
        }
    }
}

enum Entries {
    CatalogAlbums(Arc<CatalogIndex>),
    Matches(Arc<Vec<Entry>>),
}

impl Entries {
    fn entries(&self) -> &[Entry] {
        match self {
            Self::CatalogAlbums(index) => &index.albums,
            Self::Matches(entries) => entries,
        }
    }
}

enum RowGroup {
    Entries(Entries, usize),
    Label {
        title: SharedString,
        kind: BrowserRowKind,
        action: Action,
    },
}

impl RowGroup {
    fn len(&self) -> usize {
        match self {
            Self::Entries(_, count) => *count,
            Self::Label { .. } => 1,
        }
    }
}

#[derive(Default)]
struct BrowserRows(Vec<RowGroup>);

impl BrowserRows {
    fn push_label(&mut self, text: String, kind: BrowserRowKind, action: Action) {
        self.0.push(RowGroup::Label {
            title: text.into(),
            kind,
            action,
        });
    }

    fn push_entries(&mut self, entries: Entries, limit: usize) {
        let count = entries.entries().len().min(limit);
        if count > 0 {
            self.0.push(RowGroup::Entries(entries, count));
        }
    }

    fn len(&self) -> usize {
        self.0.iter().map(RowGroup::len).sum()
    }

    fn get(&self, mut index: usize) -> Option<(&RowGroup, usize)> {
        for group in &self.0 {
            if index < group.len() {
                return Some((group, index));
            }
            index -= group.len();
        }
        None
    }

    fn action(&self, index: usize) -> Option<Action> {
        let (group, index) = self.get(index)?;
        Some(match group {
            RowGroup::Entries(entries, _) => Action::Open(entries.entries()[index].target.clone()),
            RowGroup::Label { action, .. } => action.clone(),
        })
    }

    fn target(&self, index: usize) -> Option<&Target> {
        let (group, index) = self.get(index)?;
        match group {
            RowGroup::Entries(entries, _) => Some(&entries.entries()[index].target),
            RowGroup::Label {
                action: Action::Open(target),
                ..
            } => Some(target),
            RowGroup::Label { .. } => None,
        }
    }

    fn position(&self, target: &Target) -> Option<usize> {
        let mut offset = 0;
        for group in &self.0 {
            let found = match group {
                RowGroup::Entries(entries, count) => entries.entries()[..*count]
                    .iter()
                    .position(|entry| entry.target == *target),
                RowGroup::Label {
                    action: Action::Open(entry),
                    ..
                } if entry == target => Some(0),
                RowGroup::Label { .. } => None,
            };
            if let Some(index) = found {
                return Some(offset + index);
            }
            offset += group.len();
        }
        None
    }

    fn row_data(
        &self,
        index: usize,
        artwork: &std::collections::BTreeMap<String, String>,
    ) -> Option<(BrowserRow, Option<PathBuf>)> {
        let (group, index) = self.get(index)?;
        Some(match group {
            RowGroup::Entries(entries, _) => {
                let entry = &entries.entries()[index];
                (row(entry, false), artwork_path(&entry.target, artwork))
            }
            RowGroup::Label { title, kind, .. } => (
                BrowserRow {
                    title: title.clone(),
                    kind: *kind,
                    ..Default::default()
                },
                None,
            ),
        })
    }

    #[cfg(test)]
    fn iter(&self) -> impl Iterator<Item = Action> + '_ {
        (0..self.len()).filter_map(|index| self.action(index))
    }
}

pub(super) struct Browser {
    index: Arc<CatalogIndex>,
    index_builder: amp_app::browse::IndexBuilder,
    index_version: u64,
    first_valid_index_version: u64,
    query: String,
    section: Option<usize>,
    detail: Option<Target>,
    selected_result: Option<Target>,
    history: Vec<Location>,
    rows: Rc<BrowserRows>,
    detail_rows: Vec<Action>,
    results: SearchResults,
    searching: bool,
    search_scope: Option<String>,
    search_error: Option<String>,
    search_library: Library,
    search_cancel: Arc<std::sync::atomic::AtomicBool>,
    query_version: u64,
    catalog_version: u64,
    due: Option<Instant>,
    pending_open: Option<(Instant, Target)>,
    pending_track: Option<Target>,
    tx: mpsc::Sender<SearchReply>,
    rx: mpsc::Receiver<SearchReply>,
}
impl Default for Browser {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            index: Arc::default(),
            index_builder: Default::default(),
            index_version: 0,
            first_valid_index_version: 0,
            query: String::new(),
            section: None,
            detail: None,
            selected_result: None,
            history: vec![],
            rows: Rc::default(),
            detail_rows: vec![],
            results: SearchResults::default(),
            searching: false,
            search_scope: None,
            search_error: None,
            search_library: Library::default(),
            search_cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            query_version: 0,
            catalog_version: 0,
            due: None,
            pending_open: None,
            pending_track: None,
            tx,
            rx,
        }
    }
}
fn artwork_path(
    target: &Target,
    artwork: &std::collections::BTreeMap<String, String>,
) -> Option<PathBuf> {
    match target {
        Target::Album(id) | Target::Track { album: id, .. } => {
            artwork.get(&id.item).map(PathBuf::from)
        }
        Target::Artist(_) => None,
    }
}
fn artwork_paths(
    actions: &[Action],
    artwork: &std::collections::BTreeMap<String, String>,
) -> Vec<Option<PathBuf>> {
    actions
        .iter()
        .map(|action| match action {
            Action::Open(target) => artwork_path(target, artwork),
            _ => None,
        })
        .collect()
}
fn row(entry: &Entry, compact: bool) -> BrowserRow {
    let kind = match &entry.target {
        Target::Album(_) => {
            if compact {
                BrowserRowKind::CompactAlbum
            } else {
                BrowserRowKind::Album
            }
        }
        Target::Artist(_) => BrowserRowKind::Artist,
        Target::Track { .. } => BrowserRowKind::Track,
    };
    BrowserRow {
        artwork: Default::default(),
        kind,
        title: entry.title.clone().into(),
        artist: entry.artist.clone().into(),
        subtitle: match kind {
            BrowserRowKind::Artist => format!(
                "{} album{}",
                entry.album_count,
                if entry.album_count == 1 { "" } else { "s" }
            )
            .into(),
            BrowserRowKind::Track => entry.album.clone().into(),
            _ => entry.artist.clone().into(),
        },
        status: entry.playback_block.unwrap_or_default().into(),
        scan_status: entry.scan_status.clone().unwrap_or_default().into(),
        duration: if kind == BrowserRowKind::Track {
            time(entry.seconds)
        } else {
            SharedString::default()
        },
    }
}
fn label(title: String, kind: BrowserRowKind) -> BrowserRow {
    BrowserRow {
        title: title.into(),
        kind,
        ..Default::default()
    }
}
fn append_entries(
    rows: &mut Vec<BrowserRow>,
    actions: &mut Vec<Action>,
    entries: &[Entry],
    limit: usize,
) {
    for entry in entries.iter().take(limit) {
        rows.push(row(entry, false));
        actions.push(Action::Open(entry.target.clone()));
    }
}
fn render_browser(ui: &PlayerWindow, s: &mut State) {
    let b = &mut s.browser;
    let mut rows = BrowserRows::default();
    if b.query.trim().is_empty() {
        if b.index_version >= b.first_valid_index_version {
            let entries = if s.preferences.browse_artists {
                Entries::Matches(Arc::new(b.index.album_artists()))
            } else {
                Entries::CatalogAlbums(b.index.clone())
            };
            rows.push_entries(entries, usize::MAX);
        }
        if rows.0.is_empty() {
            let text = if b.catalog_version == b.index_version {
                "Open a library to begin"
            } else {
                "Updating library…"
            };
            rows.push_label(text.into(), BrowserRowKind::StatusNote, Action::None);
        }
    } else {
        for (i, (title, entries)) in [
            ("Artists", &b.results.artists),
            ("Albums", &b.results.albums),
            ("Tracks", &b.results.tracks),
        ]
        .into_iter()
        .enumerate()
        {
            if b.section.is_some_and(|section| section != i) || entries.is_empty() {
                continue;
            }
            rows.push_label(
                format!("{title} ({})", entries.len()),
                BrowserRowKind::SectionHeader,
                Action::None,
            );
            rows.push_entries(
                Entries::Matches(entries.clone()),
                if b.section.is_some() { usize::MAX } else { 5 },
            );
            if b.section.is_none() && entries.len() > 5 {
                rows.push_label(
                    format!("Show all {} {title}", entries.len()),
                    BrowserRowKind::More,
                    Action::More(i),
                );
            }
        }
        if rows.0.is_empty() {
            rows.push_label(
                if b.due.is_some() || b.searching {
                    "Searching…"
                } else {
                    "No results"
                }
                .into(),
                BrowserRowKind::StatusNote,
                Action::None,
            );
        }
    }
    if !b.query.trim().is_empty() && ui.get_collector_active() && !ui.get_collector_online() {
        rows.push_label(
            "Offline track results cover cached albums".into(),
            BrowserRowKind::StatusNote,
            Action::None,
        );
    }
    if let Some(error) = &b.search_error {
        rows.push_label(error.clone(), BrowserRowKind::StatusNote, Action::None);
    }
    let rows = Rc::new(rows);
    let artwork = s.artwork.clone();
    b.rows = rows.clone();
    ui.set_browser_rows(artwork::lazy_model(rows.len(), move |index| {
        rows.row_data(index, &artwork)
    }));
    ui.set_browser_selected(
        b.selected_result
            .as_ref()
            .and_then(|target| b.rows.position(target))
            .map_or(-1, |i| i as i32),
    );
    ui.set_section_open(b.section.is_some());
    ui.set_can_back(!b.history.is_empty());
}
fn render_artist(ui: &PlayerWindow, s: &mut State, name: &str) {
    ui.set_show_queue(false);
    ui.set_artist_view(true);
    ui.set_album_title(name.into());
    if s.browser.index_version < s.browser.first_valid_index_version {
        ui.set_album_artist("Updating library…".into());
        ui.set_artist_rows(ModelRc::default());
        s.browser.detail_rows.clear();
        return;
    }
    let page = s.browser.index.artist(name);
    ui.set_album_artist(
        format!(
            "{} albums · {} appearances",
            page.albums.len(),
            page.appearances.iter().map(|(_, t)| t.len()).sum::<usize>()
        )
        .into(),
    );
    let mut rows = vec![label("Albums".into(), BrowserRowKind::SectionHeader)];
    let mut actions = vec![Action::None];
    append_entries(&mut rows, &mut actions, &page.albums, usize::MAX);
    if page.albums.is_empty() {
        rows.push(label(
            "No albums as album artist".into(),
            BrowserRowKind::StatusNote,
        ));
        actions.push(Action::None);
    }
    if !page.appearances.is_empty() {
        rows.push(label("Appears on".into(), BrowserRowKind::SectionHeader));
        actions.push(Action::None);
        for (album, tracks) in page.appearances {
            rows.push(row(&album, true));
            actions.push(Action::Open(album.target));
            append_entries(&mut rows, &mut actions, &tracks, usize::MAX);
        }
    }
    let paths = artwork_paths(&actions, &s.artwork);
    s.browser.detail_rows = actions;
    ui.set_artist_rows(artwork::model(rows, paths));
}
fn location(ui: &PlayerWindow, s: &State) -> Location {
    Location {
        query: s.browser.query.clone(),
        section: s.browser.section,
        detail: s.browser.detail.clone(),
        browser_y: ui.get_browser_y(),
        detail_y: ui.get_detail_y(),
        track_y: ui.get_track_y(),
        selected_track: ui.get_selected_track(),
        show_library: ui.get_show_library(),
        selected_result: s.browser.selected_result.clone(),
    }
}
fn push(ui: &PlayerWindow, s: &mut State) {
    s.browser.history.push(location(ui, s));
    ui.set_can_back(true);
}
/// Queue navigation records the complete detail context, including artist pages.
pub(super) fn show_playback_queue(ui: &PlayerWindow, s: &mut State) {
    push(ui, s);
    s.browser.detail = None;
    if let Some(index) = s.selected {
        select(ui, s, index);
    } else {
        albums(ui, s);
    }
    ui.set_home(false);
    ui.set_settings(false);
    ui.set_lists_open(false);
    ui.set_artist_view(false);
    ui.set_show_library(false);
    ui.set_show_queue(true);
    ui.set_adhoc_queue(true);
    render_browser(ui, s);
}
fn show_target(ui: &PlayerWindow, s: &mut State, target: &Target) {
    s.browser.pending_track = None;
    if matches!(target, Target::Track { .. }) {
        s.browser.pending_track = Some(target.clone());
    }
    match target {
        Target::Artist(name) => {
            render_artist(ui, s, name);
            ui.set_show_library(false);
        }
        Target::Album(id) | Target::Track { album: id, .. } => {
            if let Some(index) = s.library.albums.iter().position(|a| &a.id == id) {
                if let Target::Track { track, .. } = target
                    && let Some(source) = s.library.albums[index]
                        .tracks
                        .iter()
                        .find(|t| &t.id == track)
                        .and_then(|t| t.source.as_ref())
                {
                    s.selected_sources.insert(
                        album_key(&s.library.albums[index]),
                        source.representation.clone(),
                    );
                }
                select(ui, s, index);
                if let Target::Track { track, .. } = target {
                    if let Some(i) = displayed_tracks(s, index)
                        .iter()
                        .position(|t| &t.id == track)
                    {
                        ui.set_selected_track(i as i32);
                        ui.set_track_y(-(i as f32 * 48.0 * ui.get_text_scale()));
                        s.browser.pending_track = None;
                    }
                } else {
                    ui.set_track_y(0.0);
                }
            }
        }
    }
}
// A search result can arrive before its album's tracks. Apply its source and
// row only once the album is hydrated, and only while that navigation is current.
fn restore_pending_track(ui: &PlayerWindow, s: &mut State) {
    let Some(target @ Target::Track { .. }) = s.browser.pending_track.clone() else {
        return;
    };
    if s.browser.detail.as_ref() != Some(&target) {
        s.browser.pending_track = None;
        return;
    }
    let Target::Track { album, track } = &target else {
        unreachable!()
    };
    if !s
        .library
        .albums
        .iter()
        .any(|a| &a.id == album && a.tracks.iter().any(|t| &t.id == track))
    {
        return;
    }
    let showing_library = ui.get_show_library();
    let showing_queue = ui.get_show_queue();
    show_target(ui, s, &target);
    ui.set_show_library(showing_library);
    ui.set_show_queue(showing_queue);
}

fn merge_track_results(local: Vec<Entry>, online: Vec<Entry>) -> Vec<Entry> {
    fn id_key(id: &amp_core::ItemId) -> (String, String, String) {
        (id.library.clone(), id.provider.clone(), id.item.clone())
    }
    let mut matches = std::collections::BTreeMap::new();
    for entry in local.into_iter().chain(online) {
        if let Target::Track { album, track } = &entry.target {
            // Prefer current online metadata for overlapping identities.
            matches.insert((id_key(album), id_key(track)), entry);
        }
    }
    let mut tracks = matches.into_values().collect::<Vec<_>>();
    tracks.sort_by_cached_key(|entry| {
        (
            amp_core::browse::normalized(&entry.title),
            amp_core::browse::normalized(&entry.artist),
            amp_core::browse::normalized(&entry.album),
        )
    });
    tracks
}
fn open(ui: &PlayerWindow, s: &mut State, target: Target) {
    s.browser.pending_open = None;
    if s.browser.detail.as_ref() == Some(&target) && !ui.get_show_library() {
        return;
    }
    ui.set_home(false);
    ui.set_search_editing(false);
    push(ui, s);
    s.browser.selected_result = Some(target.clone());
    s.browser.detail = Some(target.clone());
    ui.set_detail_y(0.0);
    show_target(ui, s, &target);
    ui.set_browser_selected(s.browser.rows.position(&target).map_or(-1, |i| i as i32));
}
fn schedule(s: &mut State) {
    s.browser
        .search_cancel
        .store(true, std::sync::atomic::Ordering::Release);
    s.browser.search_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    s.browser.query_version += 1;
    s.browser.searching = false;
    s.browser.search_error = None;
    s.browser.due =
        (!s.browser.query.trim().is_empty()).then(|| Instant::now() + Duration::from_millis(100));
}
pub(super) fn set_search_scope(ui: &PlayerWindow, s: &mut State, scope: Option<String>) {
    if s.browser.search_scope != scope {
        s.browser.search_scope = scope;
        s.browser.first_valid_index_version = s.browser.catalog_version + 1;
        schedule(s);
        s.browser.results = SearchResults::default();
        s.browser.search_library = Library::default();
        s.browser.pending_open = None;
        s.browser.pending_track = None;
        s.browser.section = None;
        s.browser.detail = None;
        s.browser.detail_rows.clear();
        s.browser.selected_result = None;
        s.browser.history.clear();
        ui.set_artist_view(false);
        ui.set_show_library(true);
        ui.set_browser_y(0.);
        ui.set_detail_y(0.);
    }
}
fn prepare_rebuild(ui: &PlayerWindow, s: &mut State, reset: bool) {
    s.browser.catalog_version += 1;
    if reset {
        s.browser.first_valid_index_version = s.browser.catalog_version;
        s.browser.pending_open = None;
        s.browser.pending_track = None;
        s.browser.query.clear();
        s.browser.results = SearchResults::default();
        s.browser.search_library = Library::default();
        s.browser.section = None;
        s.browser.detail = None;
        s.browser.history.clear();
        s.browser.selected_result = None;
        ui.set_search_text("".into());
        ui.set_artist_view(false);
        ui.set_show_library(true);
        ui.set_browser_y(0.0);
        ui.set_detail_y(0.0);
        ui.set_track_y(0.0);
        schedule(s);
    }
    restore_pending_track(ui, s);
}

pub(super) fn request_rebuild(ui: &PlayerWindow, s: &mut State, reset: bool) {
    prepare_rebuild(ui, s, reset);
    s.browser
        .index_builder
        .request(s.browser.catalog_version, s.library.clone());
    if s.browser.index.albums.is_empty()
        || s.browser.index_version < s.browser.first_valid_index_version
    {
        render_browser(ui, s);
    }
}

fn apply_index(ui: &PlayerWindow, s: &mut State, revision: u64, index: CatalogIndex) {
    let previous = std::mem::replace(&mut s.browser.index, Arc::new(index));
    s.browser.index_version = revision;
    let due = s.browser.due;
    schedule(s);
    if due.is_some() {
        s.browser.due = due;
    }
    if let Some(Target::Artist(name)) = s.browser.detail.clone() {
        render_artist(ui, s, &name);
    }
    render_browser(ui, s);
    s.browser.index_builder.release(previous);
}

#[cfg(test)]
pub(super) fn rebuild(ui: &PlayerWindow, s: &mut State, reset: bool) {
    prepare_rebuild(ui, s, reset);
    apply_index(
        ui,
        s,
        s.browser.catalog_version,
        CatalogIndex::new(&s.library),
    );
}

pub(super) fn is_active(s: &State) -> bool {
    let b = &s.browser;
    b.due.is_some()
        || b.searching
        || b.pending_open.is_some()
        || b.index_version < b.first_valid_index_version
        || b.catalog_version != b.index_version
}
pub(super) fn poll(ui: &PlayerWindow, s: &mut State) {
    if let Some((revision, index)) = s.browser.index_builder.poll() {
        if revision >= s.browser.first_valid_index_version && revision > s.browser.index_version {
            apply_index(ui, s, revision, index);
        } else {
            s.browser.index_builder.release(Arc::new(index));
        }
    }
    if ui.get_home() || ui.get_settings() || ui.get_lists_open() {
        s.browser.pending_open = None;
    }
    if s.browser
        .pending_open
        .as_ref()
        .is_some_and(|(due, _)| Instant::now() >= *due)
    {
        let (_, target) = s.browser.pending_open.take().unwrap();
        open(ui, s, target);
    }
    if s.browser.index_version >= s.browser.first_valid_index_version
        && s.browser.due.is_some_and(|due| Instant::now() >= due)
    {
        s.browser.due = None;
        s.browser.searching = true;
        let index = s.browser.index.clone();
        let query = s.browser.query.clone();
        let query_version = s.browser.query_version;
        let catalog_version = s.browser.index_version;
        let tx = s.browser.tx.clone();
        let catalog = s.catalog.clone();
        let scope = s.browser.search_scope.clone();
        let generation = catalog.generation();
        let source_generation = generation.current();
        let cancelled = s.browser.search_cancel.clone();
        std::thread::spawn(move || {
            let results = index.search(&query);
            let cancelled = || cancelled.load(std::sync::atomic::Ordering::Acquire);
            let obsolete = || cancelled() || generation.current() != source_generation;
            let cached_tracks =
                (catalog.snapshot().source_online == Some(true)).then(|| results.tracks.clone());
            let send = |update| {
                tx.send(SearchReply {
                    query_version,
                    catalog_version,
                    update,
                })
                .is_ok()
            };
            if cancelled()
                || !send(SearchUpdate::Cached {
                    results,
                    awaiting_server: cached_tracks.is_some(),
                })
            {
                return;
            }
            if let Some(cached_tracks) = cached_tracks {
                let reply = catalog
                    .search_source(&query, scope.as_deref(), &obsolete)
                    .map(|online| {
                        online.map(|library| {
                            let tracks = merge_track_results(
                                cached_tracks,
                                CatalogIndex::new(&library).search(&query).tracks,
                            );
                            (tracks, library)
                        })
                    });
                if !cancelled() {
                    let _ = send(SearchUpdate::Online(if obsolete() {
                        Ok(None)
                    } else {
                        reply
                    }));
                }
            }
        });
    }
    while let Ok(reply) = s.browser.rx.try_recv() {
        if reply.query_version == s.browser.query_version
            && reply.catalog_version == s.browser.index_version
        {
            match reply.update {
                SearchUpdate::Cached {
                    results,
                    awaiting_server,
                } => {
                    s.browser.searching = awaiting_server;
                    s.browser.results = results.into();
                    s.browser.search_library = Library::default();
                }
                SearchUpdate::Online(result) => {
                    s.browser.searching = false;
                    match result {
                        Ok(Some((tracks, library))) => {
                            s.browser.results.tracks = Arc::new(tracks);
                            s.browser.search_library = library;
                        }
                        Ok(None) => {}
                        Err(error) => {
                            s.browser.search_error =
                                Some("Server search unavailable. Showing cached results.".into());
                            ui.set_status(format!("Online track search failed: {error}").into());
                        }
                    }
                }
            }
            render_browser(ui, s);
        }
    }
}
pub(super) fn resolve_track(s: &State, target: &Target) -> Option<Track> {
    if let Target::Track { album, track } = target {
        s.browser
            .search_library
            .albums
            .iter()
            .chain(s.library.albums.iter())
            .filter(|a| &a.id == album)
            .flat_map(|a| a.tracks.iter())
            .find(|t| &t.id == track)
            .cloned()
    } else {
        None
    }
}
fn play_one(ui: &PlayerWindow, s: &mut State, target: &Target) {
    let Some(track) = resolve_track(s, target) else {
        return;
    };
    if show_blocked_track(ui, &track) {
        return;
    }
    s.playback.play_track(track);
    ui.set_status("Playing track".into());
}
fn context_tracks(s: &State, detail: bool, index: usize) -> Vec<Track> {
    // Resolve a whole result list in one pass over the catalog rather than
    // searching every album again for every row in a large result set.
    fn key(id: &amp_core::ItemId) -> (&str, &str, &str) {
        (&id.library, &id.provider, &id.item)
    }
    let tracks = s
        .library
        .albums
        .iter()
        .chain(s.browser.search_library.albums.iter())
        .flat_map(|album| {
            album
                .tracks
                .iter()
                .map(move |track| ((key(&album.id), key(&track.id)), track))
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    let end = if detail {
        s.browser.detail_rows.len()
    } else {
        s.browser.rows.len()
    };
    (index..end)
        .filter_map(|index| {
            let target = if detail {
                match s.browser.detail_rows.get(index)? {
                    Action::Open(target) => Some(target),
                    _ => None,
                }
            } else {
                s.browser.rows.target(index)
            };
            let Target::Track { album, track } = target? else {
                return None;
            };
            tracks.get(&(key(album), key(track))).map(|t| (*t).clone())
        })
        .collect()
}
pub(super) fn enqueue_track(ui: &PlayerWindow, s: &mut State, track: Track) {
    if show_blocked_track(ui, &track) {
        return;
    }
    s.playback.enqueue(track);
    ui.set_status("Added to up next".into());
}
/// The album or track a browser or artist-page row shows.
pub(super) fn row_target(s: &State, detail: bool, index: usize) -> Option<Target> {
    match row_action(s, detail, index)? {
        Action::Open(target) => Some(target),
        Action::More(_) | Action::None => None,
    }
}
fn row_action(s: &State, detail: bool, index: usize) -> Option<Action> {
    if detail {
        s.browser.detail_rows.get(index).cloned()
    } else {
        s.browser.rows.action(index)
    }
}
fn action(ui: &PlayerWindow, s: &mut State, detail: bool, i: i32, verb: BrowseAction) {
    let action = row_action(s, detail, i as usize);
    match action {
        Some(Action::Open(target)) => match verb {
            BrowseAction::PointerActivate
                if matches!(target, Target::Track { .. }) && ui.get_tap_to_play() =>
            {
                s.browser.pending_open = None;
                s.browser.selected_result = Some(target);
                if !detail {
                    ui.set_browser_selected(i);
                }
                let tracks = context_tracks(s, detail, i as usize);
                if let Some(first) = tracks.first()
                    && show_blocked_track(ui, first)
                {
                    return;
                }
                if !tracks.is_empty() {
                    s.playback.play_list_from(tracks);
                    ui.set_status("Playing from track".into());
                }
            }
            BrowseAction::Play => {
                if s.browser.pending_open.is_some() {
                    open(ui, s, target.clone());
                }
                play_one(ui, s, &target);
            }
            BrowseAction::PointerActivate
                if matches!(target, Target::Track { .. }) && (detail || !ui.get_wide()) =>
            {
                // Keep a disappearing row alive during the double-click interval. Sidebar
                // rows on desktop do not disappear and can navigate immediately.
                s.browser.selected_result = Some(target.clone());
                s.browser.pending_open =
                    Some((Instant::now() + Duration::from_millis(500), target));
                if !detail {
                    ui.set_browser_selected(i);
                }
            }
            BrowseAction::Enqueue => {
                s.browser.pending_open = None;
                if let Some(track) = resolve_track(s, &target) {
                    enqueue_track(ui, s, track);
                }
            }
            BrowseAction::Activate | BrowseAction::PointerActivate => open(ui, s, target),
        },
        Some(Action::More(section)) => {
            push(ui, s);
            s.browser.section = Some(section);
            ui.set_browser_y(0.0);
            render_browser(ui, s);
        }
        _ => {}
    }
}
pub(super) fn wire(ui: &PlayerWindow, state: &Rc<RefCell<State>>) {
    let weak = ui.as_weak();
    let state1 = state.clone();
    ui.on_focus_search_requested(move || {
        if let Some(ui) = weak.upgrade() {
            state1.borrow_mut().browser.pending_open = None;
            ui.set_home(false);
            ui.set_settings(false);
            ui.set_lists_open(false);
            ui.set_show_library(true);
            // Conditional phone content must be instantiated before requesting focus.
            let weak = ui.as_weak();
            slint::Timer::single_shot(Duration::from_millis(50), move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_focus_search(true);
                }
            });
        }
    });
    let weak = ui.as_weak();
    let state1 = state.clone();
    ui.on_search_changed(move || {
        if let Some(ui) = weak.upgrade() {
            let mut s = state1.borrow_mut();
            s.browser.pending_open = None;
            s.browser.query = ui.get_search_text().to_string();
            s.browser.section = None;
            s.browser.results = SearchResults::default();
            s.browser.search_library = Library::default();
            s.browser.selected_result = None;
            // A cleared/edited query must not be resurrected by an older navigation entry.
            let query = s.browser.query.clone();
            for entry in &mut s.browser.history {
                entry.query = query.clone();
                entry.section = None;
                entry.browser_y = 0.0;
                entry.selected_result = None;
            }
            ui.set_browser_y(0.0);
            schedule(&mut s);
            render_browser(&ui, &mut s);
        }
    });
    let weak = ui.as_weak();
    let state1 = state.clone();
    ui.on_browse_action(move |detail, i, verb| {
        if let Some(ui) = weak.upgrade() {
            action(&ui, &mut state1.borrow_mut(), detail, i, verb);
        }
    });
    let weak = ui.as_weak();
    let state1 = state.clone();
    ui.on_open_artist(move |name| {
        if let Some(ui) = weak.upgrade() {
            open(
                &ui,
                &mut state1.borrow_mut(),
                Target::Artist(name.to_string()),
            );
        }
    });
    let weak = ui.as_weak();
    let state1 = state.clone();
    ui.on_back(move || {
        if let Some(ui) = weak.upgrade() {
            let mut s = state1.borrow_mut();
            s.browser.pending_open = None;
            if let Some(loc) = s.browser.history.pop() {
                s.browser.query = loc.query;
                s.browser.section = loc.section;
                s.browser.detail = loc.detail;
                s.browser.selected_result = loc.selected_result;
                ui.set_search_text(s.browser.query.clone().into());
                if let Some(target) = s.browser.detail.clone() {
                    show_target(&ui, &mut s, &target);
                } else {
                    s.selected = None;
                    albums(&ui, &s);
                    ui.set_artist_view(false);
                }
                ui.set_show_library(loc.show_library);
                ui.set_selected_track(loc.selected_track);
                render_browser(&ui, &mut s);
                ui.set_browser_y(loc.browser_y);
                ui.set_detail_y(loc.detail_y);
                ui.set_track_y(loc.track_y);
            } else {
                ui.set_show_library(true);
            }
        }
    });
    let weak = ui.as_weak();
    let state1 = state.clone();
    ui.on_activate_selection(move || {
        if let Some(ui) = weak.upgrade() {
            let mut s = state1.borrow_mut();
            if let Some(target @ Target::Track { .. }) = s.browser.selected_result.clone() {
                if s.browser.pending_open.is_some() {
                    open(&ui, &mut s, target.clone());
                }
                play_one(&ui, &mut s, &target);
            } else if ui.get_selected_track() >= 0 && !ui.get_artist_view() {
                start(&ui, &mut s, ui.get_selected_track() as usize);
            }
        }
    });
    let state1 = state.clone();
    ui.on_album_track_selected(move || clear_track_context(&mut state1.borrow_mut()));
}
pub(super) fn clear_track_context(s: &mut State) {
    s.browser.selected_result = None;
    s.browser.pending_open = None;
    s.browser.pending_track = None;
}
pub(super) fn refresh_artwork(ui: &PlayerWindow, s: &mut State) {
    render_browser(ui, s);
    if ui.get_artist_view()
        && let Some(target) = s.browser.detail.clone()
    {
        show_target(ui, s, &target);
    }
}

pub(super) fn mode_changed(ui: &PlayerWindow, s: &mut State) {
    s.browser.pending_open = None;
    ui.set_browser_y(0.0);
    render_browser(ui, s);
}

fn target_to_view(target: &Target) -> amp_core::ViewTarget {
    match target {
        Target::Album(id) => amp_core::ViewTarget::Album(id.clone()),
        Target::Artist(name) => amp_core::ViewTarget::Artist(name.clone()),
        Target::Track { album, track } => amp_core::ViewTarget::Track {
            album: album.clone(),
            track: track.clone(),
        },
    }
}

fn view_to_target(target: &amp_core::ViewTarget) -> Target {
    match target {
        amp_core::ViewTarget::Album(id) => Target::Album(id.clone()),
        amp_core::ViewTarget::Artist(name) => Target::Artist(name.clone()),
        amp_core::ViewTarget::Track { album, track } => Target::Track {
            album: album.clone(),
            track: track.clone(),
        },
    }
}

const MAX_TRAIL_ENTRIES: usize = 16;

pub(super) fn export_view(ui: &PlayerWindow, s: &State) -> amp_core::ViewBookmark {
    let mode = if ui.get_settings() {
        amp_core::ViewMode::Settings
    } else if ui.get_lists_open() {
        amp_core::ViewMode::Lists
    } else if ui.get_home() {
        amp_core::ViewMode::Home
    } else {
        amp_core::ViewMode::Library
    };
    let selected_album = s
        .selected
        .and_then(|i| s.library.albums.get(i))
        .map(|a| a.id.clone());
    let start = s.browser.history.len().saturating_sub(MAX_TRAIL_ENTRIES);
    let trail = s.browser.history[start..]
        .iter()
        .map(|loc| amp_core::ViewTrailEntry {
            query: loc.query.clone(),
            section: loc.section,
            detail: loc.detail.as_ref().map(target_to_view),
            selected_track: loc.selected_track,
            show_library: loc.show_library,
            selected_result: loc.selected_result.as_ref().map(target_to_view),
        })
        .collect();
    amp_core::ViewBookmark {
        mode,
        selected_album,
        selected_track: ui.get_selected_track(),
        show_library: ui.get_show_library(),
        show_queue: ui.get_show_queue(),
        query: s.browser.query.clone(),
        detail: s.browser.detail.as_ref().map(target_to_view),
        trail,
    }
}

pub(super) fn restore_view(ui: &PlayerWindow, s: &mut State, view: &amp_core::ViewBookmark) {
    let start = view.trail.len().saturating_sub(MAX_TRAIL_ENTRIES);
    s.browser.history = view.trail[start..]
        .iter()
        .map(|entry| Location {
            query: entry.query.clone(),
            section: entry.section,
            detail: entry.detail.as_ref().map(view_to_target),
            browser_y: 0.0,
            detail_y: 0.0,
            track_y: 0.0,
            selected_track: entry.selected_track,
            show_library: entry.show_library,
            selected_result: entry.selected_result.as_ref().map(view_to_target),
        })
        .collect();
    ui.set_can_back(!s.browser.history.is_empty());

    s.browser.query = view.query.clone();
    ui.set_search_text(view.query.as_str().into());
    if !s.browser.query.trim().is_empty() {
        schedule(s);
    }
    if let Some(detail) = &view.detail {
        let target = view_to_target(detail);
        s.browser.detail = Some(target.clone());
        show_target(ui, s, &target);
    } else if let Some(album_id) = &view.selected_album
        && let Some(index) = s.library.albums.iter().position(|a| &a.id == album_id)
    {
        select(ui, s, index);
    }
    if s.selected.is_some() && !ui.get_artist_view() {
        let track_count = ui.get_tracks().row_count() as i32;
        if view.selected_track >= 0 && view.selected_track < track_count {
            ui.set_selected_track(view.selected_track);
        }
    }
    render_browser(ui, s);

    match view.mode {
        amp_core::ViewMode::Home => {
            ui.set_home(true);
            ui.set_lists_open(false);
            ui.set_settings(false);
        }
        amp_core::ViewMode::Library => {
            ui.set_home(false);
            ui.set_lists_open(false);
            ui.set_settings(false);
            let show_library = view.show_library
                || (s.selected.is_none() && !ui.get_artist_view() && !view.show_queue);
            ui.set_show_library(show_library);
            ui.set_show_queue(view.show_queue);
        }
        amp_core::ViewMode::Lists => {
            ui.set_home(false);
            ui.set_lists_open(true);
            ui.set_settings(false);
        }
        amp_core::ViewMode::Settings => {
            ui.set_home(false);
            ui.set_lists_open(false);
            ui.set_settings(true);
        }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.search_cancel
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn setup(name: &str) -> (PlayerWindow, Rc<RefCell<State>>, PathBuf, TestServices) {
        i_slint_backend_testing::init_no_event_loop();
        let ui = PlayerWindow::new().unwrap();
        ui.window().set_size(slint::LogicalSize::new(980.0, 760.0));
        ui.show().unwrap();
        let path =
            std::env::temp_dir().join(format!("trash-browse-{name}-{}.sqlite", std::process::id()));
        let service = TestServices::new(&path);
        let state = Rc::new(RefCell::new(State {
            playback: service.playback(),
            artwork: Default::default(),
            browser: Browser::default(),
            library: Arc::new(amp_library::demo_library()),
            selected: None,
            selected_sources: Default::default(),
            catalog: service.catalog(),
            folders: service.catalog().snapshot().folders,
            catalog_revision: 0,
            catalog_replacement: 0,
            preferences: Preferences::default(),
        }));
        rebuild(&ui, &mut state.borrow_mut(), true);
        wire(&ui, &state);
        (ui, state, path, service)
    }
    fn results(ui: &PlayerWindow, s: &mut State, query: &str) {
        s.browser.query = query.into();
        ui.set_search_text(query.into());
        s.browser.results = s.browser.index.search(query).into();
        render_browser(ui, s);
    }
    #[test]
    fn background_index_from_a_replaced_source_cannot_reappear() {
        use slint::Model;
        let (ui, state, path, _service) = setup("index-source-fence");
        let mut s = state.borrow_mut();
        let make_library = |title: &str| {
            let mut library = amp_library::demo_library();
            library.albums.truncate(1);
            library.albums[0].title = title.into();
            Arc::new(library)
        };
        s.library = make_library("Previous source");
        request_rebuild(&ui, &mut s, true);
        s.library = make_library("Current source");
        request_rebuild(&ui, &mut s, true);

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            poll(&ui, &mut s);
            let rows = ui.get_browser_rows();
            assert!(rows.iter().all(|row| row.title != "Previous source"));
            if rows.iter().any(|row| row.title == "Current source") {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        drop(s);
        drop(state);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn online_search_preserves_local_token_matches_and_merges_fresh_tracks_once() {
        use amp_app::sources::{SourceDescriptor, SourceProvider};
        use amp_core::MediaAccess;
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        struct SearchSource {
            local: Library,
            remote: Arc<Mutex<Library>>,
            calls: Arc<AtomicUsize>,
            online_ready: Arc<AtomicBool>,
            observed_scope: Arc<Mutex<Option<String>>>,
        }
        impl SourceProvider for SearchSource {
            fn descriptors(&self) -> anyhow::Result<Vec<SourceDescriptor>> {
                Ok(vec![SourceDescriptor {
                    id: "search-test".into(),
                    name: "Search test".into(),
                    provider: "test".into(),
                }])
            }
            fn load(
                &self,
                _: &str,
                _: bool,
                _: &dyn Fn() -> bool,
            ) -> anyhow::Result<amp_app::catalog::ExternalCatalog> {
                Ok(amp_app::catalog::ExternalCatalog {
                    source: "search-test".into(),
                    online: Some(true),
                    library: self.local.clone(),
                    artwork: Default::default(),
                })
            }
            fn search(
                &self,
                _: &str,
                _: &str,
                scope: Option<&str>,
                cancelled: &dyn Fn() -> bool,
            ) -> anyhow::Result<Option<Library>> {
                *self.observed_scope.lock().unwrap() = scope.map(str::to_owned);
                self.calls.fetch_add(1, Ordering::Relaxed);
                while !self.online_ready.load(Ordering::Acquire) {
                    if cancelled() {
                        return Ok(None);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(Some(self.remote.lock().unwrap().clone()))
            }
        }
        let (ui, state, path, service) = setup("online-merge");
        let mut local = (*state.borrow().library).clone();
        local.albums.truncate(1);
        local.albums[0].tracks.truncate(2);
        state.borrow_mut().library = Arc::new(local.clone());
        set_search_scope(
            &ui,
            &mut state.borrow_mut(),
            Some("selected-collection".into()),
        );
        request_rebuild(&ui, &mut state.borrow_mut(), true);
        let remote = Arc::new(Mutex::new(Library::default()));
        let calls = Arc::new(AtomicUsize::new(0));
        let online_ready = Arc::new(AtomicBool::new(false));
        let observed_scope = Arc::new(Mutex::new(None));
        let catalog = service.catalog();
        catalog.register_sources(
            vec![Arc::new(SearchSource {
                local: local.clone(),
                remote: remote.clone(),
                calls: calls.clone(),
                online_ready: online_ready.clone(),
                observed_scope: observed_scope.clone(),
            })],
            false,
        );
        catalog.bootstrap_snapshot().unwrap();
        catalog.select_source("search-test".into());
        let deadline = Instant::now() + Duration::from_secs(3);
        while catalog.bootstrap_snapshot().unwrap().source_online != Some(true) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let wait_for_results = |ready: &dyn Fn(&Browser) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                poll(&ui, &mut state.borrow_mut());
                if ready(&state.borrow().browser) {
                    break;
                }
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let settled = |browser: &Browser| browser.due.is_none() && !browser.searching;
        let search = |query: &str| {
            ui.set_search_text(query.into());
            ui.invoke_search_changed();
            wait_for_results(&settled);
        };
        // Words match different fields locally; the server's phrase search can
        // successfully return no hits for exactly this query.
        ui.set_search_text("Movement fixture".into());
        ui.invoke_search_changed();
        wait_for_results(&|browser| {
            browser.results.tracks.len() == 2 && calls.load(Ordering::Relaxed) > 0
        });
        assert!(
            state.borrow().browser.searching,
            "Cached matches appear while the server is blocked"
        );
        assert_eq!(
            observed_scope.lock().unwrap().as_deref(),
            Some("selected-collection")
        );
        online_ready.store(true, Ordering::Release);
        wait_for_results(&settled);
        assert_eq!(state.borrow().browser.results.tracks.len(), 2);
        let mut online = local;
        online.albums[0].tracks.remove(0);
        online.albums[0].tracks[0].title = "Movement 2 refreshed".into();
        online.albums[0].tracks[0].access = MediaAccess::Managed {
            provider: "demo".into(),
            item: "fresh-media".into(),
        };
        let mut added = online.albums[0].tracks[0].clone();
        added.id.item = "online-only".into();
        added.title = "Movement 3".into();
        online.albums[0].tracks.push(added);
        *remote.lock().unwrap() = online;
        search("Movement fixture");
        let s = state.borrow();
        let entries = &s.browser.results.tracks;
        assert_eq!(
            entries.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(),
            ["Movement 1", "Movement 2 refreshed", "Movement 3"]
        );
        let track = resolve_track(&s, &entries[1].target).unwrap();
        assert!(matches!(track.access, MediaAccess::Managed { item, .. } if item == "fresh-media"));
        drop(s);
        let before = calls.load(Ordering::Relaxed);
        search("");
        assert_eq!(
            calls.load(Ordering::Relaxed),
            before,
            "Clearing search must not enumerate the online song catalog"
        );
        drop(state);
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn progressive_queue_navigation_restores_artist_and_allows_reopening_it() {
        let (ui, state, path, _service) = setup("stream-artist");
        ui.invoke_open_artist("Layout fixture".into());
        assert!(ui.get_artist_view());
        show_playback_queue(&ui, &mut state.borrow_mut());
        assert!(!ui.get_artist_view());
        assert!(ui.get_show_queue());
        assert!(state.borrow().browser.detail.is_none());
        rebuild(&ui, &mut state.borrow_mut(), false);
        assert!(
            !ui.get_artist_view(),
            "Metadata refresh must not hide the queue"
        );
        ui.invoke_back();
        assert!(ui.get_artist_view());
        assert!(!ui.get_show_queue());
        show_playback_queue(&ui, &mut state.borrow_mut());
        ui.invoke_open_artist("Layout fixture".into());
        assert!(ui.get_artist_view());
        assert!(!ui.get_show_queue());
        drop(state);
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn previews_show_all_and_back_restore_search() {
        let (ui, state, path, _service) = setup("preview");
        results(&ui, &mut state.borrow_mut(), "movement");
        let more = state
            .borrow()
            .browser
            .rows
            .iter()
            .position(|a| matches!(a, Action::More(2)))
            .unwrap();
        assert_eq!(
            state
                .borrow()
                .browser
                .rows
                .iter()
                .filter(|a| matches!(a, Action::Open(Target::Track { .. })))
                .count(),
            5
        );
        ui.set_browser_y(-80.0);
        ui.invoke_browse_action(false, more as i32, BrowseAction::Activate);
        assert!(ui.get_section_open());
        assert!(state.borrow().browser.rows.len() > 5);
        ui.invoke_back();
        assert!(!ui.get_section_open());
        assert_eq!(ui.get_search_text(), "movement");
        assert_eq!(ui.get_browser_y(), -80.0);
        drop(state);
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn track_selection_is_id_based_and_does_not_play_or_enqueue() {
        let (ui, state, path, _service) = setup("select");
        ui.set_wide(false);
        results(&ui, &mut state.borrow_mut(), "movement");
        let (i, target) = state
            .borrow()
            .browser
            .rows
            .iter()
            .enumerate()
            .find_map(|(i, a)| {
                if let Action::Open(t @ Target::Track { .. }) = a {
                    Some((i, t.clone()))
                } else {
                    None
                }
            })
            .unwrap();
        Arc::make_mut(&mut state.borrow_mut().library)
            .albums
            .reverse();
        ui.invoke_browse_action(false, i as i32, BrowseAction::Activate);
        assert!(!ui.get_show_library());
        assert_eq!(ui.get_selected_track(), 0);
        assert!(state.borrow().playback.snapshot().current.is_none());
        assert!(state.borrow().playback.snapshot().up_next.is_empty());
        assert_eq!(state.borrow().browser.selected_result, Some(target.clone()));
        ui.invoke_back();
        assert!(ui.get_show_library());
        assert_eq!(ui.get_search_text(), "movement");
        ui.invoke_browse_action(false, i as i32, BrowseAction::Enqueue);
        assert!(ui.get_show_library());
        let deadline = Instant::now() + Duration::from_secs(2);
        while state.borrow().playback.snapshot().up_next.is_empty() {
            assert!(
                Instant::now() < deadline,
                "enqueue reaches the application worker"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            state.borrow().playback.snapshot().up_next[0].id,
            resolve_track(&state.borrow(), &target).unwrap().id
        );
        let last = {
            let s = state.borrow();
            let album = &s.library.albums[0];
            Target::Track {
                album: album.id.clone(),
                track: album.tracks[9].id.clone(),
            }
        };
        open(&ui, &mut state.borrow_mut(), last);
        assert_eq!(ui.get_selected_track(), 9);
        slint::platform::update_timers_and_animations();
        use i_slint_backend_testing::ElementHandle;
        let list = ElementHandle::find_by_accessible_label(&ui, "Album tracks")
            .next()
            .unwrap();
        let track = ElementHandle::find_by_accessible_label(&ui, "Movement 10")
            .next()
            .unwrap();
        assert!(track.absolute_position().y >= list.absolute_position().y);
        assert!(
            track.absolute_position().y + track.size().height
                <= list.absolute_position().y + list.size().height + 1.0
        );
        drop(state);
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn artist_navigation_clear_and_metadata_rebuild_keep_details() {
        let (ui, state, path, _service) = setup("artist");
        results(&ui, &mut state.borrow_mut(), "fixture");
        ui.invoke_open_artist("Layout fixture".into());
        assert!(ui.get_artist_view());
        use i_slint_backend_testing::ElementHandle;
        let releases = ElementHandle::find_by_accessible_label(&ui, "Artist releases")
            .next()
            .unwrap();
        assert!(
            releases.size().width > 500.0,
            "Back must not constrain detail width"
        );
        ui.set_wide(false);
        ui.window().set_size(slint::LogicalSize::new(390.0, 740.0));
        slint::platform::update_timers_and_animations();
        let releases = ElementHandle::find_by_accessible_label(&ui, "Artist releases")
            .next()
            .unwrap();
        assert!(releases.size().width > 340.0);
        let title = ui.get_album_title();
        rebuild(&ui, &mut state.borrow_mut(), false);
        assert!(ui.get_artist_view());
        assert_eq!(ui.get_album_title(), title);
        ui.set_search_text("".into());
        ui.invoke_search_changed();
        assert!(ui.get_artist_view());
        ui.invoke_back();
        assert_eq!(ui.get_search_text(), "");
        assert!(ui.get_show_library());
        drop(state);
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn stale_query_and_catalog_replies_are_discarded() {
        let (ui, state, path, _service) = setup("stale");
        let mut s = state.borrow_mut();
        results(&ui, &mut s, "missing");
        let stale = s.browser.index.search("movement");
        s.browser.query_version = 2;
        s.browser
            .tx
            .send(SearchReply {
                query_version: 1,
                catalog_version: s.browser.catalog_version,
                update: SearchUpdate::Cached {
                    results: stale.clone(),
                    awaiting_server: false,
                },
            })
            .unwrap();
        s.browser
            .tx
            .send(SearchReply {
                query_version: 2,
                catalog_version: s.browser.catalog_version - 1,
                update: SearchUpdate::Cached {
                    results: stale,
                    awaiting_server: false,
                },
            })
            .unwrap();
        poll(&ui, &mut s);
        assert!(s.browser.results.tracks.is_empty());
        rebuild(&ui, &mut s, true);
        assert_eq!(ui.get_search_text(), "");
        assert!(!ui.get_can_back());
        drop(s);
        drop(state);
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn search_input_keeps_transport_keys_and_focus_shortcut_works_on_phone() {
        use slint::platform::{Key, WindowEvent};
        use std::cell::Cell;
        let (ui, state, path, _service) = setup("focus");
        let toggles = Rc::new(Cell::new(0));
        let t = toggles.clone();
        ui.on_toggle_play(move || t.set(t.get() + 1));
        let keys = |text: SharedString| {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
        };
        ui.set_focus_search(true);
        slint::platform::update_timers_and_animations();
        assert!(ui.get_search_editing());
        keys("a".into());
        keys(" ".into());
        keys("b".into());
        keys(Key::LeftArrow.into());
        keys(Key::Return.into());
        assert_eq!(ui.get_search_text(), "a b");
        assert_eq!(toggles.get(), 0);
        keys(Key::Escape.into());
        assert!(!ui.get_search_editing());
        keys(" ".into());
        assert_eq!(toggles.get(), 1);
        ui.set_wide(false);
        ui.set_show_library(false);
        ui.set_home(true);
        slint::platform::update_timers_and_animations();
        ui.window().dispatch_event(WindowEvent::KeyPressed {
            text: Key::Control.into(),
        });
        keys("f".into());
        ui.window().dispatch_event(WindowEvent::KeyReleased {
            text: Key::Control.into(),
        });
        slint::platform::update_timers_and_animations();
        assert!(ui.get_show_library());
        assert!(!ui.get_lists_open());
        assert!(!ui.get_settings());
        assert!(!ui.get_home());
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(60));
        slint::platform::update_timers_and_animations();
        assert!(ui.get_search_editing());
        drop(state);
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn desktop_detail_pointer_navigation_preserves_source_and_can_be_cancelled() {
        let (ui, state, path, _service) = setup("pointer");
        results(&ui, &mut state.borrow_mut(), "movement");
        {
            let mut s = state.borrow_mut();
            s.browser.detail_rows = s.browser.rows.iter().collect();
        }
        let i = state
            .borrow()
            .browser
            .rows
            .iter()
            .position(|a| matches!(a, Action::Open(Target::Track { .. })))
            .unwrap();
        ui.invoke_browse_action(true, i as i32, BrowseAction::PointerActivate);
        assert!(ui.get_show_library());
        assert!(state.borrow().browser.pending_open.is_some());
        let target = state
            .borrow()
            .browser
            .pending_open
            .as_ref()
            .unwrap()
            .1
            .clone();
        state.borrow_mut().browser.pending_open = Some((Instant::now(), target.clone()));
        poll(&ui, &mut state.borrow_mut());
        assert!(!ui.get_show_library());
        assert_eq!(state.borrow().browser.selected_result, Some(target));
        assert!(state.borrow().playback.snapshot().current.is_none());
        ui.invoke_back();
        ui.invoke_browse_action(true, i as i32, BrowseAction::PointerActivate);
        assert!(state.borrow().browser.pending_open.is_some());
        ui.set_home(true);
        poll(&ui, &mut state.borrow_mut());
        assert!(state.borrow().browser.pending_open.is_none());
        assert!(ui.get_home() && ui.get_show_library());
        ui.set_home(false);
        ui.invoke_browse_action(true, i as i32, BrowseAction::PointerActivate);
        ui.set_search_text("changed".into());
        ui.invoke_search_changed();
        assert!(state.borrow().browser.pending_open.is_none());
        drop(state);
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn mobile_tap_plays_the_remaining_visible_tracks_in_order() {
        let (ui, state, path, _service) = setup("mobile-play");
        ui.set_wide(false);
        ui.set_touch_input(true);
        let (targets, expected) = {
            let s = state.borrow();
            let album = &s.library.albums[0];
            let indices = [2, 0, 4];
            (
                indices.map(|i| Target::Track {
                    album: album.id.clone(),
                    track: album.tracks[i].id.clone(),
                }),
                indices.map(|i| album.tracks[i].id.clone()),
            )
        };
        {
            let mut s = state.borrow_mut();
            s.browser.rows = Rc::new(BrowserRows(
                [
                    Action::Open(targets[0].clone()),
                    Action::None,
                    Action::Open(targets[1].clone()),
                    Action::More(2),
                    Action::Open(targets[2].clone()),
                ]
                .into_iter()
                .map(|action| RowGroup::Label {
                    title: SharedString::default(),
                    kind: BrowserRowKind::SectionHeader,
                    action,
                })
                .collect(),
            ));
            s.browser.detail_rows = vec![
                Action::Open(targets[2].clone()),
                Action::Open(targets[0].clone()),
            ];
            Arc::make_mut(&mut s.library).albums.reverse();
            let tracks = context_tracks(&s, false, 2);
            assert_eq!(
                tracks.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
                expected[1..]
            );
            let tracks = context_tracks(&s, true, 0);
            assert_eq!(
                tracks.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
                [expected[2].clone(), expected[0].clone()]
            );
        }
        ui.invoke_browse_action(false, 2, BrowseAction::PointerActivate);
        assert!(state.borrow().browser.pending_open.is_none());
        assert!(
            ui.get_show_library(),
            "keep the visible playback context open"
        );
        assert_eq!(ui.get_browser_selected(), 2);
        assert_eq!(ui.get_status(), "Playing from track");
        // A mobile host retains tap behavior in landscape, independently of width.
        ui.set_wide(true);
        ui.invoke_browse_action(true, 0, BrowseAction::PointerActivate);
        assert!(state.borrow().browser.pending_open.is_none());
        drop(state);
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn track_titles_are_plain_and_only_unplayable_states_have_labels() {
        use amp_core::Availability;
        use slint::Model;
        let (ui, state, path, _service) = setup("availability");
        let cases = [
            (Availability::Available, ""),
            (Availability::Downloaded, ""),
            (Availability::Preparing, "Preparing"),
            (Availability::Unavailable, "Unavailable"),
            (Availability::Unsupported, "Unsupported"),
        ];
        let mut s = state.borrow_mut();
        for (track, (availability, _)) in Arc::make_mut(&mut s.library).albums[0]
            .tracks
            .iter_mut()
            .zip(&cases)
        {
            track.availability = availability.clone();
            track.id.provider = "collector".into();
        }
        select(&ui, &mut s, 0);
        for (i, (_, status)) in cases.iter().enumerate() {
            let row = ui.get_tracks().row_data(i).unwrap();
            assert_eq!(row.title, s.library.albums[0].tracks[i].title);
            assert_eq!(row.status, *status);
        }
        drop(s);
        drop(state);
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn scan_uncertainty_is_displayed_without_blocking_queue_actions() {
        use amp_core::{Availability, ScanStatus};
        use slint::Model;
        let (ui, state, path, _service) = setup("scan-status");
        let mut s = state.borrow_mut();
        let library = Arc::make_mut(&mut s.library);
        library.albums.truncate(1);
        let track = &mut library.albums[0].tracks[0];
        track.availability = Availability::Available;
        track.scan_status = Some(ScanStatus::Unverified {
            path: "/Volumes/Music/Album".into(),
            reason: "Permission denied".into(),
        });
        let track = track.clone();
        select(&ui, &mut s, 0);
        let displayed = ui.get_tracks().row_data(0).unwrap();
        assert_eq!(displayed.status, "");
        assert_eq!(displayed.scan_status, "Not verified");
        assert_eq!(track.playback_block(), None);
        rebuild(&ui, &mut s, false);
        results(&ui, &mut s, &track.title);
        let search_track = s
            .browser
            .results
            .tracks
            .iter()
            .find(
                |entry| matches!(&entry.target, Target::Track { track: id, .. } if id == &track.id),
            )
            .unwrap();
        let search_row = row(search_track, false);
        assert_eq!(search_row.status, "");
        assert_eq!(search_row.scan_status, "Not verified");
        enqueue_track(&ui, &mut s, track.clone());
        let deadline = Instant::now() + Duration::from_secs(2);
        while s.playback.snapshot().up_next.is_empty() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(s.playback.snapshot().up_next[0].id, track.id);
        Arc::make_mut(&mut s.library).albums[0].tracks[0].availability = Availability::Unavailable;
        select(&ui, &mut s, 0);
        let displayed = ui.get_tracks().row_data(0).unwrap();
        assert_eq!(displayed.status, "Unavailable");
        assert_eq!(displayed.scan_status, "Not verified");
        drop(s);
        drop(state);
        let _ = std::fs::remove_file(path);
    }
    #[test]
    fn hundred_thousand_results_only_instantiate_visible_rows() {
        use i_slint_backend_testing::ElementHandle;
        let (ui, state, path, _service) = setup("virtualized");
        {
            let mut s = state.borrow_mut();
            let original = s.library.albums.clone();
            for batch in 1..5 {
                for mut album in original.clone() {
                    album.id.item = format!("{batch}/{}", album.id.item);
                    for track in &mut album.tracks {
                        track.id.item = format!("{batch}/{}", track.id.item);
                    }
                    Arc::make_mut(&mut s.library).albums.push(album);
                }
            }
            rebuild(&ui, &mut s, true);
            results(&ui, &mut s, "movement");
            s.browser.section = Some(2);
            render_browser(&ui, &mut s);
            assert_eq!(s.browser.rows.len(), 100_001);
        }
        slint::platform::update_timers_and_animations();
        let count = ElementHandle::find_by_element_type_name(&ui, "BrowserItem").count();
        assert!(count > 0 && count < 100, "instantiated {count} rows");
        ui.set_browser_y(-50_000.0);
        slint::platform::update_timers_and_animations();
        let count = ElementHandle::find_by_element_type_name(&ui, "BrowserItem").count();
        assert!(
            count > 0 && count < 100,
            "instantiated {count} scrolled rows"
        );

        // A refresh arriving while Show all is open keeps the scroll position.
        // A subsequent edit can search the refreshed data while another index builds.
        let mut refreshed = state.borrow().library.as_ref().clone();
        refreshed.albums.last_mut().unwrap().tracks[0].title = "Refresh needle".into();
        let refreshed = Arc::new(refreshed);
        let queue_refresh = || {
            let mut s = state.borrow_mut();
            s.library = refreshed.clone();
            request_rebuild(&ui, &mut s, false);
            s.browser.catalog_version
        };
        let start = Instant::now();
        let revision = queue_refresh();
        let mut slowest_scroll_tick = Duration::ZERO;
        let mut scroll = -50_000.0;
        loop {
            assert!(start.elapsed() < Duration::from_secs(10));
            let tick = Instant::now();
            scroll -= 10.0;
            ui.set_browser_y(scroll);
            poll(&ui, &mut state.borrow_mut());
            slint::platform::update_timers_and_animations();
            slowest_scroll_tick = slowest_scroll_tick.max(tick.elapsed());
            let s = state.borrow();
            if s.browser.index_version == revision
                && s.browser.due.is_none()
                && !s.browser.searching
            {
                assert_eq!(s.browser.results.tracks.len(), 99_999);
                break;
            }
            drop(s);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(ui.get_browser_y(), scroll);
        assert!(ui.get_section_open());
        let refresh_elapsed = start.elapsed();

        queue_refresh();
        let typed = Instant::now();
        for query in ["Refresh", "Refresh nee", "Refresh needle"] {
            ui.set_search_text(query.into());
            ui.invoke_search_changed();
            poll(&ui, &mut state.borrow_mut());
        }
        let typing_elapsed = typed.elapsed();
        loop {
            assert!(typed.elapsed() < Duration::from_secs(10));
            poll(&ui, &mut state.borrow_mut());
            let s = state.borrow();
            if s.browser.index_version == s.browser.catalog_version
                && s.browser.due.is_none()
                && !s.browser.searching
            {
                assert_eq!(s.browser.results.tracks.len(), 1);
                assert_eq!(s.browser.results.tracks[0].title, "Refresh needle");
                break;
            }
            drop(s);
            std::thread::sleep(Duration::from_millis(5));
        }
        eprintln!(
            "100,000-track refresh {refresh_elapsed:?}, slowest scrolling UI tick {slowest_scroll_tick:?}, three edits {typing_elapsed:?}, final search {:?}",
            typed.elapsed()
        );
        drop(state);
        let _ = std::fs::remove_file(path);
    }
}
