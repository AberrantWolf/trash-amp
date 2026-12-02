use super::*;

pub(crate) struct TestServices {
    playback: PlaybackService,
    catalog: CatalogService,
}
impl TestServices {
    pub(crate) fn new(path: &std::path::Path) -> Self {
        let playback = PlaybackService::new(Arc::new(|| Ok(()))).unwrap();
        let catalog = CatalogService::open(path, playback.playback()).unwrap();
        Self { playback, catalog }
    }
    pub(crate) fn playback(&self) -> Playback {
        self.playback.playback()
    }
    pub(crate) fn catalog(&self) -> Catalog {
        self.catalog.catalog()
    }
}

#[test]
fn playback_dock_fills_phone_width_and_wraps_status_without_losing_tracks() {
    use i_slint_backend_testing::ElementHandle;
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.set_show_library(false);
    ui.show().unwrap();
    for (width, height, wide, scale) in [
        (390., 844., false, 1.),
        (375., 812., false, 1.5),
        (980., 680., true, 1.),
    ] {
        ui.set_wide(wide);
        ui.set_text_scale(scale);
        ui.window().set_size(slint::LogicalSize::new(width, height));
        ui.set_status("Playing".into());
        let status = || {
            ElementHandle::find_by_accessible_label(&ui, "Playback status")
                .next()
                .unwrap()
        };
        let single_line_height = status().size().height;
        ui.set_status("Playing downloaded audio. The server is unavailable; reconnect to refresh your library.".into());
        let dock = ElementHandle::find_by_accessible_label(&ui, "Playback dock")
            .next()
            .unwrap();
        let frame = if wide { 12. } else { 0. };
        assert!((dock.absolute_position().x - frame).abs() < 1.);
        assert!((dock.size().width - (width - frame * 2.)).abs() < 1.);
        assert!((dock.absolute_position().y + dock.size().height - (height - frame)).abs() < 1.);
        if !wide {
            assert!(
                status().size().height > single_line_height,
                "Phone status wraps"
            );
            assert!(
                (status().absolute_position().x + status().size().width / 2. - width / 2.).abs()
                    < 1.,
                "Phone status is centered"
            );
        }
        let tracks = ElementHandle::find_by_accessible_label(&ui, "Album tracks")
            .next()
            .unwrap();
        assert!(
            tracks.size().height > 200.,
            "The dock leaves a useful track viewport"
        );
        assert!(status().absolute_position().y + status().size().height <= height - 8.);
    }
}
#[test]
fn library_progress_advances_with_responses_and_hides_when_loading_ends() {
    use amp_app::sources::SourceProgress;
    use i_slint_backend_testing::ElementHandle;
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.window().set_size(slint::LogicalSize::new(390., 740.));
    ui.set_home(true);
    render_source_progress(&ui, true, None);
    ui.show().unwrap();
    assert!(ui.get_source_progress_indeterminate());
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Library loading progress")
            .next()
            .is_some()
    );
    let mut progress = SourceProgress {
        completed: 1,
        total: Some(4),
        message: "Loading albums · page 2 · 20 albums loaded".into(),
    };
    render_source_progress(&ui, true, Some(&progress));
    assert_eq!(ui.get_source_progress(), 0.25);
    assert!(!ui.get_source_progress_indeterminate());
    progress.completed = 3;
    render_source_progress(&ui, true, Some(&progress));
    assert_eq!(ui.get_source_progress(), 0.75);
    assert_eq!(ui.get_source_progress_message(), progress.message);
    render_source_progress(&ui, false, None);
    assert!(!ui.get_source_loading());
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Library loading progress")
            .next()
            .is_none()
    );
}
#[test]
fn incomplete_scan_banner_keeps_details_and_retry_separate_from_playback_notices() {
    use i_slint_backend_testing::ElementHandle;
    use std::cell::Cell;
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.set_wide(false);
    ui.set_home(true);
    ui.window().set_size(slint::LogicalSize::new(390., 740.));
    let summary = amp_core::ScanSummary {
        incomplete: true,
        source_disconnected: true,
        added: 12,
        unverified: 42,
        issues: vec![amp_core::ScanIssue {
            path: "/Volumes/Music/Album".into(),
            reason: "Connection lost".into(),
        }],
        ..Default::default()
    };
    render_scan_status(&ui, Some(&summary));
    ui.set_status("Playing album".into());
    assert!(ui.get_scan_summary().contains("no tracks removed"));
    assert!(ui.get_scan_details().contains("/Volumes/Music/Album"));
    assert!(ui.get_scan_details().contains("Connection lost"));
    assert!(!ui.get_scan_details().contains("retained"));
    let retries = Rc::new(Cell::new(0));
    let count = retries.clone();
    ui.on_refresh_folder(move || count.set(count.get() + 1));
    ui.show().unwrap();
    ElementHandle::find_by_accessible_label(&ui, "View details")
        .next()
        .unwrap()
        .invoke_accessible_default_action();
    assert!(ui.get_scan_details_open());
    ElementHandle::find_by_accessible_label(&ui, "Retry refresh")
        .next()
        .unwrap()
        .invoke_accessible_default_action();
    assert_eq!(retries.get(), 1);
    assert_eq!(ui.get_error_message(), "");
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Play")
            .next()
            .unwrap()
            .accessible_enabled()
            .unwrap()
    );
    for width in [330., 390.] {
        for scale in [1., 1.6] {
            ui.window().set_size(slint::LogicalSize::new(width, 740.));
            ui.set_text_scale(scale);
            slint::platform::update_timers_and_animations();
            for label in ["Hide details", "Retry refresh", "Play"] {
                let action = ElementHandle::find_by_accessible_label(&ui, label)
                    .next()
                    .unwrap();
                let position = action.absolute_position();
                let size = action.size();
                assert!(
                    position.x >= 0. && position.x + size.width <= width,
                    "{label} fits the window width"
                );
                assert!(
                    position.y >= 0. && position.y + size.height <= 740.,
                    "{label} fits the window height"
                );
            }
        }
    }
    render_scan_status(&ui, None);
    assert_eq!(ui.get_scan_summary(), "");
    assert!(!ui.get_scan_details_open());
}
slint::slint! {
    #[edition = "1.19"]
    import { TransportSeek } from "ui/transport-seek.slint";
    export component SeekHarness inherits Window {
        in-out property <float> position <=> seek.position;
        out property <float> displayed-position: seek.displayed-position;
        out property <bool> scrubbing: seek.scrubbing;
        seek := TransportSeek { width: 100%; height: 100%; }
    }
}
slint::slint! {
    #[edition = "1.19"]
    import { TrackItem } from "ui/track-item.slint";
    export component TrackHarness inherits Window {
        in property <bool> tap-to-play;
        callback play(); callback select(); callback enqueue();
        TrackItem { width: 100%; height: 48px; tap-to-play: root.tap-to-play; track: {title: "A track", number: "01", duration: "3:00"};
            play => { root.play(); } select => { root.select(); } enqueue => { root.enqueue(); }
        }
    }
}
slint::slint! {
    #[edition = "1.19"]
    import { ConnectionIndicator, ConnectionKind } from "ui/connection-indicator.slint";
    export component ConnectionHarness inherits Window {
        in property <ConnectionKind> kind;
        out property <string> description: indicator.description;
        out property <bool> expanded: indicator.expanded;
        indicator := ConnectionIndicator { x: parent.width - self.width; y: parent.height - self.height; kind: root.kind; available-width: parent.width; }
    }
}
slint::slint! {
    #[edition = "1.19"]
    import { Theme } from "ui/theme.slint";
    import { Palette } from "std-widgets.slint";
    export component AppearanceHarness inherits Window {
        in-out property <bool> dark <=> Theme.dark;
        in-out property <bool> oled <=> Theme.oled;
        out property <[color]> surfaces: [Theme.canvas, Theme.surface, Theme.raised, Theme.transport];
        out property <color> text: Theme.text;
        out property <color> selection: Theme.selection;
    }
}
#[test]
fn local_album_review_controls_reopen_cancel_and_accept_only_applicable_rows() {
    use i_slint_backend_testing::ElementHandle;
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.window().set_size(slint::LogicalSize::new(390., 844.));
    ui.set_selected_album(0);
    ui.set_album_matching_available(true);
    ui.set_album_title("Untagged folder".into());
    ui.set_album_matching_busy(true);
    ui.show().unwrap();
    let requested = Rc::new(RefCell::new(0));
    let count = requested.clone();
    ui.on_find_album_matches(move || *count.borrow_mut() += 1);
    let activate = |label| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .next()
            .unwrap()
            .invoke_accessible_default_action();
        slint::platform::update_timers_and_animations();
    };
    activate("Find matching albums");
    assert!(ui.get_album_matching_open());
    activate("Close");
    assert!(!ui.get_album_matching_open());
    activate("Find matching albums");
    assert_eq!(*requested.borrow(), 2, "pending work remains reopenable");
    let cancelled = Rc::new(RefCell::new(false));
    let value = cancelled.clone();
    ui.on_cancel_album_matching(move || *value.borrow_mut() = true);
    activate("Cancel matching");
    assert!(*cancelled.borrow());
    ui.set_album_matching_busy(false);
    ui.set_album_matching_rows(ModelRc::new(VecModel::from(vec![
        AlbumMatchRow {
            title: "Complete release".into(),
            release: "chosen".into(),
            tracks: "01.flac → disc 1, track 1".into(),
            applicable: true,
            ..Default::default()
        },
        AlbumMatchRow {
            title: "Partial release".into(),
            applicable: false,
            ..Default::default()
        },
    ])));
    slint::platform::update_timers_and_animations();
    let partial = ElementHandle::find_by_accessible_label(&ui, "Needs manual mapping")
        .next()
        .unwrap();
    assert_eq!(partial.accessible_enabled(), Some(false));
    let chosen = Rc::new(RefCell::new(String::new()));
    let value = chosen.clone();
    ui.on_apply_album_match(move |release| *value.borrow_mut() = release.to_string());
    activate("Use this album");
    assert_eq!(*chosen.borrow(), "chosen");
    ui.set_album_matching_busy(true);
    slint::platform::update_timers_and_animations();
    assert_eq!(
        ElementHandle::find_by_accessible_label(&ui, "Use this album")
            .next()
            .unwrap()
            .accessible_enabled(),
        Some(false)
    );
    for (width, scale) in [(390., 1.), (390., 1.5), (980., 1.)] {
        ui.window().set_size(slint::LogicalSize::new(width, 844.));
        ui.set_text_scale(scale);
        slint::platform::update_timers_and_animations();
        let button = ElementHandle::find_by_accessible_label(&ui, "Use this album")
            .next()
            .unwrap();
        assert!(
            button.absolute_position().x >= 0.
                && button.absolute_position().x + button.size().width
                    <= ui.window().size().width as f32,
            "matching action overflows the window"
        );
    }
}
#[test]
fn catalog_metadata_refresh_keeps_up_next_open() {
    struct MetadataBackend;
    impl amp_app::catalog::Backend for MetadataBackend {
        fn scan(
            &self,
            _: PathBuf,
            _: Preferences,
            _: &dyn Fn() -> bool,
            _: &mut dyn FnMut(amp_library::ScanProgress),
        ) -> anyhow::Result<Library> {
            unreachable!("This test only requests metadata enrichment")
        }
        fn enrich(
            &self,
            library: &mut Library,
            _: &Store,
            _: &dyn Fn() -> bool,
            _: &dyn Fn() -> bool,
            update: &mut dyn FnMut(&amp_core::Album),
        ) -> anyhow::Result<()> {
            library.albums[0].title = "Enriched title".into();
            library.albums[0].tracks[0].title = "Enriched track".into();
            update(&library.albums[0]);
            Ok(())
        }
    }
    i_slint_backend_testing::init_no_event_loop();
    let data = std::env::temp_dir().join(format!("trash-queue-metadata-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&data).unwrap();
    let cache = data.join("library.sqlite3");
    let mut library = amp_library::demo_library();
    library.albums.truncate(1);
    library.id = "review-queue".into();
    library.root = "/offline/review-queue".into();
    Store::open(&cache).unwrap().save_library(&library).unwrap();
    let playback = PlaybackService::new(Arc::new(|| Ok(()))).unwrap();
    let service =
        CatalogService::with_backend(&cache, playback.playback(), Arc::new(MetadataBackend))
            .unwrap();
    let catalog = service.catalog();
    let snapshot = catalog.bootstrap_snapshot().unwrap();
    let mut state = State {
        playback: playback.playback(),
        catalog: catalog.clone(),
        library: snapshot.library.clone(),
        artwork: Default::default(),
        browser: browse::Browser::default(),
        selected: None,
        selected_sources: Default::default(),
        folders: snapshot.folders,
        catalog_revision: snapshot.library_revision,
        catalog_replacement: snapshot.replacement_revision,
        preferences: snapshot.preferences,
    };
    let ui = PlayerWindow::new().unwrap();
    browse::rebuild(&ui, &mut state, true);
    select(&ui, &mut state, 0);
    browse::show_playback_queue(&ui, &mut state);
    assert!(ui.get_show_queue());
    catalog.enrich_current();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut notice = 0;
    while state.library.albums[0].title != "Enriched title" {
        render_catalog(&ui, &mut state, &mut notice);
        assert!(std::time::Instant::now() < deadline, "Metadata completes");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        ui.get_show_queue(),
        "Updating the selected album must not leave Up next"
    );
    assert!(!ui.get_show_library());
    assert_eq!(ui.get_album_title(), "Enriched title");
    drop(state);
    drop(service);
    drop(playback);
    std::fs::remove_dir_all(data).unwrap();
}
#[test]
fn icon_button_preserves_input_accessibility_and_suppresses_touch_hints() {
    use i_slint_backend_testing::ElementHandle;
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    use std::cell::Cell;
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.set_wide(false);
    ui.set_home(true);
    ui.set_library_browsable(true);

    ui.set_collector_active(true);
    ui.window().set_size(slint::LogicalSize::new(390., 740.));
    let clicks = Rc::new(Cell::new(0));
    let count = clicks.clone();
    ui.on_refresh_server(move || count.set(count.get() + 1));
    ui.show().unwrap();
    let button = ElementHandle::find_by_accessible_label(&ui, "Refresh")
        .next()
        .unwrap();
    assert_eq!(button.accessible_enabled(), Some(true));
    let has_hint = || {
        ElementHandle::find_by_element_id(&ui, "IconButton::hint")
            .next()
            .is_some()
    };
    let position = slint::LogicalPosition::new(
        button.absolute_position().x + 22.,
        button.absolute_position().y + 22.,
    );
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    assert!(
        !has_hint(),
        "Hints wait for hover rather than flashing immediately"
    );
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(600));
    assert!(has_hint());
    ui.window().dispatch_event(WindowEvent::PointerMoved {
        position: slint::LogicalPosition::new(300., 140.),
    });
    assert!(!has_hint(), "Leaving the button dismisses its hint");
    ui.global::<ButtonHints>().set_hover_tooltips(false);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(600));
    assert!(!has_hint(), "Touch hosts must never create hover popups");
    assert_eq!(clicks.get(), 1);
    for text in [slint::SharedString::from(Key::Return), " ".into()] {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    }
    button.invoke_accessible_default_action();
    assert_eq!(clicks.get(), 4);
    ui.set_collector_busy(true);
    assert_eq!(button.accessible_enabled(), Some(false));
    button.invoke_accessible_default_action();
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    assert_eq!(clicks.get(), 4, "Disabled actions ignore activation");
}

#[test]
fn narrow_settings_wrap_checkbox_labels_and_touch_transport_has_full_hit_targets() {
    use i_slint_backend_testing::ElementHandle;

    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.set_touch_input(true);
    ui.set_text_scale(1.6);
    ui.set_settings(true);
    ui.window().set_size(slint::LogicalSize::new(980., 840.));
    ui.show().unwrap();
    let checkbox = || {
        ElementHandle::find_by_accessible_label(&ui, "Automatic metadata from MusicBrainz")
            .next()
            .unwrap()
    };
    let single_line = checkbox().size().height;
    ui.set_wide(false);
    ui.window().set_size(slint::LogicalSize::new(390., 840.));
    let wrapped = checkbox();
    assert!(wrapped.size().height > single_line);
    assert!(wrapped.absolute_position().x + wrapped.size().width <= 390.);
    for label in ["Previous track", "Play", "Next track", "Playback position"] {
        let item = ElementHandle::find_by_accessible_label(&ui, label)
            .next()
            .unwrap();
        assert!(
            item.size().width >= 44. && item.size().height >= 44.,
            "{label}"
        );
    }
    let indicator = ElementHandle::find_by_element_type_name(&ui, "ConnectionIndicator")
        .next()
        .unwrap();
    assert!(indicator.size().width >= 44. && indicator.size().height >= 44.);
    ui.window().set_size(slint::LogicalSize::new(330., 840.));
    let sections = ElementHandle::find_by_accessible_label(&ui, "Settings section")
        .next()
        .unwrap();
    assert!(sections.absolute_position().x + sections.size().width <= 330.);
}

#[test]
fn short_windows_keep_library_search_tracks_and_queue_reachable() {
    use i_slint_backend_testing::ElementHandle;
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::cell::Cell;

    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.set_short(true);
    ui.set_album_title("Evening Sessions".into());
    ui.set_tracks(ModelRc::new(VecModel::from(vec![super::TrackRow {
        title: "First track".into(),
        ..Default::default()
    }])));
    let plays = Rc::new(Cell::new(0));
    let count = plays.clone();
    ui.on_play_track(move |_| count.set(count.get() + 1));
    ui.show().unwrap();

    let find = |label| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .next()
            .unwrap()
    };
    for (width, height, wide, scale) in [(740., 350., true, 1.), (500., 420., false, 1.6)] {
        ui.set_wide(wide);
        ui.set_text_scale(scale);
        ui.window().set_size(slint::LogicalSize::new(width, height));
        ui.set_show_library(true);
        assert!(find("Album browser").size().height > 0.);
        let dock = find("Playback dock").absolute_position().y;
        let search = find("Search library");
        assert!(search.absolute_position().y + search.size().height <= dock);

        ui.set_show_library(false);
        let tracks = find("Album tracks");
        let top = tracks.absolute_position().y;
        assert!(tracks.size().height > 0. && top < dock);

        let position = slint::LogicalPosition::new(tracks.absolute_position().x + 80., top + 20.);
        ui.window().dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        ui.window().dispatch_event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
        assert_eq!(ui.get_selected_track(), 0);
        assert_eq!(plays.get(), 0, "A desktop click selects at any width");

        find("Up next (0)").invoke_accessible_default_action();
        assert!(ui.get_show_queue());
        assert!(find("Clear up next").absolute_position().y < dock);
        ui.set_show_queue(false);
    }
}

#[test]
fn phone_actions_fit_and_leave_space_for_tracks_at_large_text_sizes() {
    use i_slint_backend_testing::ElementHandle;
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.set_wide(false);
    ui.set_can_open_folder(false);
    ui.set_collector_active(true);
    ui.set_collector_online(true);
    ui.set_show_library(false);
    ui.set_sources(ModelRc::new(VecModel::from(vec![
        "A long Collector server name".into(),
    ])));
    ui.set_collections(ModelRc::new(VecModel::from(vec![
        "Music collection".into(),
    ])));
    ui.set_album_title("Evening Sessions".into());
    ui.set_album_artist("The Late Hours".into());
    ui.set_tracks(ModelRc::new(VecModel::from(vec![super::TrackRow {
        title: "First track".into(),
        number: "01".into(),
        duration: "3:00".into(),
        ..Default::default()
    }])));
    ui.show().unwrap();
    for width in [330., 390.] {
        for scale in [1., 1.6] {
            ui.window().set_size(slint::LogicalSize::new(width, 740.));
            ui.set_text_scale(scale);
            slint::platform::update_timers_and_animations();
            for label in [
                "Home",
                "Back",
                "Play album",
                "Download album",
                "Download track",
                "Remove download",
            ] {
                let button = ElementHandle::find_by_accessible_label(&ui, label)
                    .next()
                    .unwrap();
                let position = button.absolute_position();
                let size = button.size();
                assert!(
                    size.width >= 44. && size.height >= 44.,
                    "{label} keeps a touch target"
                );
                assert!(
                    position.x >= 0. && position.x + size.width <= width,
                    "{label} fits {width}px at {scale}x text"
                );
            }
            for label in ["Music source", "Music collection", "Settings"] {
                assert!(
                    ElementHandle::find_by_accessible_label(&ui, label)
                        .next()
                        .is_none(),
                    "{label} belongs on Home"
                );
            }
            let tracks = ElementHandle::find_by_accessible_label(&ui, "Album tracks")
                .next()
                .unwrap();
            assert!(
                tracks.size().height >= 220.,
                "Track space at {width}px/{scale}x: {}",
                tracks.size().height
            );
        }
    }
}

#[test]
fn oled_only_blacks_dark_surfaces_and_preserves_content_states() {
    use slint::Model;
    i_slint_backend_testing::init_no_event_loop();
    let ui = AppearanceHarness::new().unwrap();
    let black = slint::Color::from_rgb_u8(0, 0, 0);
    let dark_text = ui.get_text();
    let dark_selection = ui.get_selection();
    assert!(ui.get_surfaces().iter().all(|c| c != black));
    ui.set_oled(true);
    assert!(ui.get_surfaces().iter().all(|c| c == black));
    assert_eq!(ui.get_text(), dark_text);
    assert_eq!(ui.get_selection(), dark_selection);
    ui.set_dark(false);
    let light = ui.get_surfaces().iter().collect::<Vec<_>>();
    assert!(light.iter().all(|c| *c != black));
    ui.set_oled(false);
    assert_eq!(light, ui.get_surfaces().iter().collect::<Vec<_>>());
    ui.set_dark(true);
    assert!(ui.get_surfaces().iter().all(|c| c != black));
}
#[test]
fn appearance_selection_saves_light_and_dark_in_both_directions() {
    use i_slint_backend_testing::ElementHandle;
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.window().set_size(slint::LogicalSize::new(390., 844.));
    ui.set_settings(true);
    let saved = Rc::new(RefCell::new(Vec::new()));
    let values = saved.clone();
    let weak = ui.as_weak();
    ui.on_preferences_changed(move || {
        values
            .borrow_mut()
            .push(weak.upgrade().unwrap().get_dark_mode());
    });
    ui.show().unwrap();
    let combo = ElementHandle::find_by_accessible_label(&ui, "Color mode")
        .next()
        .unwrap();
    for (key, expected) in [
        (Key::UpArrow, false),
        (Key::DownArrow, true),
        (Key::UpArrow, false),
        (Key::DownArrow, true),
    ] {
        let position = slint::LogicalPosition::new(
            combo.absolute_position().x + combo.size().width / 2.,
            combo.absolute_position().y + combo.size().height / 2.,
        );
        ui.window().dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        ui.window().dispatch_event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
        for text in [slint::SharedString::from(key), Key::Return.into()] {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
        }
        assert_eq!(ui.get_dark_mode(), expected);
        assert_eq!(saved.borrow().last(), Some(&expected));
    }
    assert_eq!(*saved.borrow(), vec![false, true, false, true]);
}
#[test]
fn crossfeed_real_preset_and_slider_inputs_update_settings_and_preset_label() {
    use i_slint_backend_testing::ElementHandle;
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.window().set_size(slint::LogicalSize::new(980., 1000.));
    ui.set_settings(true);
    ui.set_crossfeed_enabled(true);
    ui.show().unwrap();
    let saved = Rc::new(RefCell::new(Vec::new()));
    let values = saved.clone();
    let weak = ui.as_weak();
    ui.on_preferences_changed(move || {
        values
            .borrow_mut()
            .push(processing_settings(&weak.unwrap()));
    });
    let combo = ElementHandle::find_by_accessible_label(&ui, "Crossfeed preset")
        .next()
        .unwrap();
    for (key, expected) in [
        (Key::DownArrow, 60),
        (Key::DownArrow, 95),
        (Key::UpArrow, 60),
    ] {
        let position = slint::LogicalPosition::new(
            combo.absolute_position().x + combo.size().width / 2.,
            combo.absolute_position().y + combo.size().height / 2.,
        );
        ui.window().dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        ui.window().dispatch_event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
        for text in [slint::SharedString::from(key), Key::Return.into()] {
            ui.window()
                .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            ui.window()
                .dispatch_event(WindowEvent::KeyReleased { text });
        }
        assert_eq!(ui.get_crossfeed_feed(), expected);
        assert_eq!(
            saved.borrow().last().unwrap().crossfeed.feed_db_tenths,
            expected as u32
        );
    }
    assert_eq!(combo.accessible_value().as_deref(), Some("Chu Moy"));
    let cutoff = ElementHandle::find_by_accessible_label(&ui, "Crossfeed cutoff in Hz")
        .next()
        .unwrap();
    cutoff.invoke_accessible_increment_action();
    slint::platform::update_timers_and_animations();
    assert_eq!(ui.get_crossfeed_cutoff(), 701);
    assert_eq!(saved.borrow().last().unwrap().crossfeed.cutoff_hz, 701);
    assert_eq!(combo.accessible_value().as_deref(), Some("Custom"));
    cutoff.invoke_accessible_decrement_action();
    slint::platform::update_timers_and_animations();
    assert_eq!(ui.get_crossfeed_cutoff(), 700);
    assert_eq!(combo.accessible_value().as_deref(), Some("Chu Moy"));
    let feed =
        ElementHandle::find_by_accessible_label(&ui, "Crossfeed attenuation in tenths of a dB")
            .next()
            .unwrap();
    feed.invoke_accessible_increment_action();
    slint::platform::update_timers_and_animations();
    assert_eq!(ui.get_crossfeed_feed(), 61);
    assert_eq!(saved.borrow().last().unwrap().crossfeed.feed_db_tenths, 61);
    assert_eq!(combo.accessible_value().as_deref(), Some("Custom"));
    ui.invoke_select_crossfeed_preset(2);
    slint::platform::update_timers_and_animations();
    assert_eq!(ui.get_crossfeed_cutoff(), 650);
    assert_eq!(ui.get_crossfeed_feed(), 95);
    assert_eq!(cutoff.accessible_value().as_deref(), Some("650"));
    assert_eq!(feed.accessible_value().as_deref(), Some("95"));
    assert_eq!(combo.accessible_value().as_deref(), Some("Jan Meier"));
    feed.invoke_accessible_increment_action();
    slint::platform::update_timers_and_animations();
    assert_eq!(ui.get_crossfeed_feed(), 96);
    assert_eq!(combo.accessible_value().as_deref(), Some("Custom"));
    ui.set_crossfeed_enabled(false);
    assert_eq!(cutoff.accessible_enabled(), Some(false));
    assert_eq!(feed.accessible_enabled(), Some(false));
}

#[test]
fn crossfeed_presets_tuning_and_toggle_preserve_saved_values() {
    use i_slint_backend_testing::ElementHandle;
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.window().set_size(slint::LogicalSize::new(390., 844.));
    ui.set_settings(true);
    ui.show().unwrap();
    let saved = Rc::new(RefCell::new(Vec::new()));
    let captured = saved.clone();
    let weak = ui.as_weak();
    ui.on_preferences_changed(move || {
        captured
            .borrow_mut()
            .push(processing_settings(&weak.unwrap()));
    });
    assert_eq!(processing_settings(&ui), AudioProcessingSettings::default());
    assert_eq!(ui.get_crossfeed_preset(), 0);
    let toggle = ElementHandle::find_by_accessible_label(&ui, "Binaural crossfeed")
        .next()
        .unwrap();
    toggle.invoke_accessible_default_action();
    assert!(saved.borrow().last().unwrap().crossfeed.enabled);
    for (preset, cutoff, feed) in [(0, 700, 45), (1, 700, 60), (2, 650, 95)] {
        ui.invoke_select_crossfeed_preset(preset);
        assert_eq!(ui.get_crossfeed_preset(), preset);
        assert_eq!(ui.get_crossfeed_cutoff(), cutoff);
        assert_eq!(ui.get_crossfeed_feed(), feed);
        assert_eq!(
            saved.borrow().last().unwrap().crossfeed.feed_db_tenths,
            feed as u32
        );
    }
    ui.set_crossfeed_cutoff(1234);
    ui.set_crossfeed_feed(78);
    ui.invoke_preferences_changed();
    assert_eq!(ui.get_crossfeed_preset(), 3);
    ui.invoke_select_crossfeed_preset(3);
    toggle.invoke_accessible_default_action();
    assert!(!ui.get_crossfeed_enabled());
    assert_eq!(ui.get_crossfeed_cutoff(), 1234);
    assert_eq!(ui.get_crossfeed_feed(), 78);
    let combo = ElementHandle::find_by_accessible_label(&ui, "Crossfeed preset")
        .next()
        .unwrap();
    assert_eq!(combo.accessible_enabled(), Some(false));
    toggle.invoke_accessible_default_action();
    assert_eq!(combo.accessible_enabled(), Some(true));
    assert_eq!(ui.get_crossfeed_preset(), 3);
    assert_eq!(
        saved.borrow().last().unwrap().crossfeed,
        CrossfeedSettings {
            enabled: true,
            cutoff_hz: 1234,
            feed_db_tenths: 78,
        }
    );
}

#[test]
fn appearance_checkbox_keeps_pointer_and_accessibility_behavior() {
    use i_slint_backend_testing::ElementHandle;
    use slint::platform::{PointerEventButton, WindowEvent};
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.window().set_size(slint::LogicalSize::new(390., 844.));
    ui.set_settings(true);
    ui.show().unwrap();
    let checkbox = ElementHandle::find_by_accessible_label(&ui, "OLED black backgrounds")
        .next()
        .unwrap();
    let position = slint::LogicalPosition::new(
        checkbox.absolute_position().x + 9.,
        checkbox.absolute_position().y + checkbox.size().height / 2.,
    );
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    assert!(ui.get_oled_mode());
    checkbox.invoke_accessible_default_action();
    assert!(!ui.get_oled_mode());
}
#[test]
fn error_modal_blocks_transport_and_dismisses_with_keyboard() {
    use i_slint_backend_testing::ElementHandle;
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    use std::cell::Cell;
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.window().set_size(slint::LogicalSize::new(390.0, 844.0));
    let toggled = Rc::new(Cell::new(0));
    let count = toggled.clone();
    ui.on_toggle_play(move || count.set(count.get() + 1));
    ui.show().unwrap();
    let play = ElementHandle::find_by_accessible_label(&ui, "Play")
        .next()
        .unwrap();
    let position = slint::LogicalPosition::new(
        play.absolute_position().x + play.size().width / 2.0,
        play.absolute_position().y + play.size().height / 2.0,
    );
    ui.set_error_message("The server could not be reached. Retry your connection.".into());
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Dismiss error")
            .next()
            .is_some()
    );
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: " ".into() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: " ".into() });
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    assert_eq!(toggled.get(), 0);
    assert!(
        !ui.get_error_message().is_empty(),
        "outside clicks do not dismiss the error"
    );
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Escape.into(),
    });
    assert!(ui.get_error_message().is_empty());
    ui.window()
        .dispatch_event(WindowEvent::KeyPressed { text: " ".into() });
    ui.window()
        .dispatch_event(WindowEvent::KeyReleased { text: " ".into() });
    assert_eq!(toggled.get(), 1);
}

#[test]
fn connection_indicator_hover_click_keyboard_and_states() {
    use slint::{
        LogicalPosition, LogicalSize,
        platform::{Key, PointerEventButton, WindowEvent},
    };
    i_slint_backend_testing::init_no_event_loop();
    let ui = ConnectionHarness::new().unwrap();
    ui.window().set_size(LogicalSize::new(300., 100.));
    ui.show().unwrap();
    assert!(ui.get_description().contains("Not connected"));
    for (kind, label) in [
        (ConnectionKind::Public, "Public streaming"),
        (ConnectionKind::Lan, "LAN streaming"),
        (ConnectionKind::Direct, "Direct internet streaming"),
        (ConnectionKind::Unavailable, "Streaming unavailable"),
        (ConnectionKind::Checking, "Streaming route unconfirmed"),
    ] {
        ui.set_kind(kind);
        assert!(ui.get_description().contains(label));
    }
    let position = LogicalPosition::new(288., 91.);
    ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    assert!(ui.get_expanded());
    ui.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(5., 5.),
    });
    assert!(!ui.get_expanded());
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    ui.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(5., 5.),
    });
    assert!(
        ui.get_expanded(),
        "Click keeps the explanation open after the pointer leaves"
    );
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Escape.into(),
    });
    assert!(!ui.get_expanded());
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Return.into(),
    });
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Return.into(),
    });
    assert!(ui.get_expanded());
}
#[test]
fn saved_folder_selector_reopens_offline_and_cancels_pending_scans() {
    use i_slint_backend_testing::ElementHandle;
    i_slint_backend_testing::init_no_event_loop();
    let data = std::env::temp_dir().join(format!("trash-amp-folders-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&data).unwrap();
    let store = Store::open(&data.join("library.sqlite3")).unwrap();
    for id in ["a", "b"] {
        store
            .save_library(&Library {
                id: id.into(),
                root: format!("/offline/{id}"),
                ..Library::default()
            })
            .unwrap();
    }
    let service = TestServices::new(&data.join("library.sqlite3"));
    let state = Rc::new(RefCell::new(State {
        library: Arc::new(store.library().unwrap().unwrap()),
        catalog: service.catalog(),
        folders: service.catalog().snapshot().folders,
        catalog_revision: 0,
        catalog_replacement: 0,
        playback: service.playback(),
        artwork: Default::default(),
        browser: browse::Browser::default(),
        selected: None,
        selected_sources: Default::default(),
        preferences: Preferences::default(),
    }));
    let ui = PlayerWindow::new().unwrap();
    let generation = service.catalog().generation();
    let controller = collector::Controller::new(
        &ui,
        &state,
        amp_collector::Adapter::open(&data.join("collector")).unwrap(),
        generation.clone(),
        |_, done| done(Ok(())),
    )
    .unwrap();
    folder_choices(&ui, &state.borrow());
    wire_folder_selection(&ui, &state);
    ui.set_home(true);

    ui.show().unwrap();
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Saved folder library")
            .next()
            .is_some()
    );
    assert_eq!(ui.get_folder_index(), 1);
    ui.set_scanning(true);
    ui.invoke_folder_selected(0);
    let wait_catalog = |id: &str| {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut notice = 0;
        while state.borrow().library.id != id {
            render_catalog(&ui, &mut state.borrow_mut(), &mut notice);
            assert!(
                std::time::Instant::now() < deadline,
                "catalog selection completes"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    wait_catalog("a");
    assert!(!ui.get_scanning());
    assert!(generation.current() > 0);
    assert_eq!(state.borrow().library.root, "/offline/a");
    assert_eq!(store.library().unwrap().unwrap().id, "a");
    assert_eq!(ui.get_folder_index(), 0);
    ui.invoke_folder_selected(1);
    wait_catalog("b");
    assert_eq!(state.borrow().library.root, "/offline/b");
    assert_eq!(store.saved_folders().unwrap().len(), 2);
    ui.invoke_folder_selected(-1);
    assert_eq!(state.borrow().library.id, "b");
    assert!(ui.get_status().starts_with("Cannot reopen folder"));
    drop(controller);
    drop(ui);
    drop(state);
    std::fs::remove_dir_all(data).unwrap();
}
#[test]
fn settings_and_lists_replace_library_and_preserve_selection() {
    use i_slint_backend_testing::ElementHandle;
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.window().set_size(slint::LogicalSize::new(980.0, 680.0));
    ui.set_selected_album(7);
    ui.set_selected_track(3);
    ui.set_search_text("Miles".into());
    ui.show().unwrap();
    let has_browser = || {
        ElementHandle::find_by_accessible_label(&ui, "Album browser")
            .next()
            .is_some()
    };
    assert!(has_browser());
    ui.set_lists_open(true);
    slint::platform::update_timers_and_animations();
    assert!(!has_browser());
    ui.set_settings(true);
    slint::platform::update_timers_and_animations();
    assert!(!ui.get_lists_open());
    assert!(!has_browser());
    ui.set_settings_tab(1);
    slint::platform::update_timers_and_animations();
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Collector server URL")
            .next()
            .is_some()
    );
    ui.set_settings_tab(2);
    slint::platform::update_timers_and_animations();
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Download budget in GiB")
            .next()
            .is_some()
    );
    ui.set_lists_open(true);
    slint::platform::update_timers_and_animations();
    assert!(!ui.get_settings());
    ui.set_lists_open(false);
    slint::platform::update_timers_and_animations();
    assert!(has_browser());
    assert_eq!(ui.get_selected_album(), 7);
    assert_eq!(ui.get_selected_track(), 3);
    assert_eq!(ui.get_search_text(), "Miles");
}
#[test]
fn empty_home_offers_setup_actions_that_open_the_right_flow() {
    use i_slint_backend_testing::ElementHandle;
    use std::cell::Cell;

    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.set_home(true);
    let picked = Rc::new(Cell::new(false));
    let opened = picked.clone();
    ui.on_open_folder(move || opened.set(true));
    ui.show().unwrap();

    let find = |label| ElementHandle::find_by_accessible_label(&ui, label).next();
    assert!(find("Browse library").is_none());
    find("Open folder")
        .unwrap()
        .invoke_accessible_default_action();
    assert!(picked.get());
    ui.set_can_open_folder(false);
    find("Add a server")
        .unwrap()
        .invoke_accessible_default_action();
    assert!(ui.get_settings());
    assert_eq!(ui.get_settings_tab(), 1);
}

#[test]
fn home_owns_source_controls_and_restores_the_current_library() {
    use i_slint_backend_testing::ElementHandle;
    use slint::platform::{Key, WindowEvent};
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.set_wide(false);
    ui.set_can_open_folder(false);
    ui.set_collector_active(true);
    ui.set_library_browsable(true);
    ui.set_sources(ModelRc::new(VecModel::from(vec![
        "Local folder".into(),
        "Collector".into(),
    ])));
    ui.set_collections(ModelRc::new(VecModel::from(vec![
        "All collections".into(),
        "Music".into(),
    ])));
    ui.set_tracks(ModelRc::new(VecModel::from(
        (0..32)
            .map(|i| super::TrackRow {
                title: format!("Track {i}").into(),
                number: format!("{i:02}").into(),
                duration: "3:00".into(),
                ..Default::default()
            })
            .collect::<Vec<_>>(),
    )));
    ui.set_track_y(-240.);
    ui.set_selected_album(7);
    ui.set_selected_track(3);
    ui.set_search_text("Miles".into());
    ui.set_show_library(false);
    ui.set_home(true);

    ui.window().set_size(slint::LogicalSize::new(390., 844.));
    ui.show().unwrap();
    let activate = |label| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .next()
            .unwrap()
            .invoke_accessible_default_action();
        slint::platform::update_timers_and_animations();
    };
    let has = |label| {
        ElementHandle::find_by_accessible_label(&ui, label)
            .next()
            .is_some()
    };
    assert!(has("Home page"));
    assert!(has("Music source") && has("Music collection"));
    assert!(!has("Album tracks") && !has("Album browser"));
    activate("Settings");
    assert!(ui.get_settings() && !ui.get_home());
    ui.window().dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    ui.window().dispatch_event(WindowEvent::KeyReleased {
        text: Key::Escape.into(),
    });
    assert!(ui.get_home() && !ui.get_settings());
    activate("Manage servers");
    assert_eq!(ui.get_settings_tab(), 1);
    assert!(has("Collector server URL"));
    activate("Home");
    activate("Lists");
    assert!(ui.get_lists_open() && !ui.get_home());
    activate("Home");
    activate("Browse library");
    assert!(!ui.get_home());
    assert!(has("Album tracks"));
    assert!(!has("Music source") && !has("Music collection"));
    assert_eq!(ui.get_selected_album(), 7);
    assert_eq!(ui.get_selected_track(), 3);
    assert_eq!(ui.get_search_text(), "Miles");
    assert!(!ui.get_show_library(), "Home returns to the existing album");
    assert!(
        (ui.get_track_y() + 240.).abs() < 1.,
        "Home preserves the track scroll position"
    );
    activate("Home");
    activate("Browse library");
    assert!(has("Album tracks"));
    assert_eq!(ui.get_selected_track(), 3);
    assert!((ui.get_track_y() + 240.).abs() < 1.);
    ui.set_show_library(true);
    let browser = ElementHandle::find_by_accessible_label(&ui, "Album browser")
        .next()
        .unwrap();
    assert!(
        (browser.absolute_position().y - 4.).abs() < 1.,
        "No toolbar above browsing"
    );
    assert!(
        browser.size().height > 650.,
        "Browsing uses the former source-picker space"
    );
}

#[test]
fn album_pane_restores_desktop_width_and_remembers_drag_across_phone_mode() {
    use i_slint_backend_testing::ElementHandle;
    use slint::platform::PointerEventButton;
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.set_album_title(
        "A long album title that should wrap instead of squeezing the album browser".into(),
    );
    ui.window().set_size(slint::LogicalSize::new(980.0, 680.0));
    ui.show().unwrap();
    let pane_width = || {
        ElementHandle::find_by_accessible_label(&ui, "Album browser")
            .next()
            .unwrap()
            .size()
            .width
    };
    assert!((pane_width() - 280.0).abs() < 1.0);
    let roundtrip = |expected: f32| {
        for show_library in [true, false] {
            ui.set_show_library(show_library);
            ui.set_wide(false);
            ui.window().set_size(slint::LogicalSize::new(390.0, 760.0));
            slint::platform::update_timers_and_animations();
            if show_library {
                assert!((pane_width() - 390.0).abs() < 1.0);
            }
            ui.window().set_size(slint::LogicalSize::new(980.0, 680.0));
            ui.set_wide(true);
            slint::platform::update_timers_and_animations();
            assert!(
                (pane_width() - expected).abs() < 1.0,
                "actual {} expected {expected}",
                pane_width()
            );
        }
    };
    roundtrip(280.0);
    let divider = ElementHandle::find_by_accessible_label(&ui, "Resize album browser")
        .next()
        .unwrap();
    let position = divider.absolute_position();
    divider.mock_drag(
        slint::LogicalPosition::new(position.x + 88.0, position.y + divider.size().height / 2.0),
        PointerEventButton::Left,
    );
    assert!(
        (pane_width() - 360.0).abs() < 2.0,
        "drag width {}",
        pane_width()
    );
    roundtrip(360.0);
    // A smaller desktop temporarily clamps the pane without erasing its saved width.
    ui.set_library_width(420.0);
    ui.window().set_size(slint::LogicalSize::new(740.0, 680.0));
    slint::platform::update_timers_and_animations();
    assert!(
        (pane_width() - 333.0).abs() < 1.0,
        "clamped width {}",
        pane_width()
    );
    ui.window().set_size(slint::LogicalSize::new(980.0, 680.0));
    slint::platform::update_timers_and_animations();
    assert!((pane_width() - 420.0).abs() < 1.0);
}
#[test]
fn desktop_row_selects_double_click_plays_and_hover_button_plays() {
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::cell::Cell;
    i_slint_backend_testing::init_no_event_loop();
    let ui = TrackHarness::new().unwrap();
    ui.window().set_size(slint::LogicalSize::new(500.0, 48.0));
    let played = Rc::new(Cell::new(0));
    let selected = Rc::new(Cell::new(0));
    let p = played.clone();
    ui.on_play(move || p.set(p.get() + 1));
    let s = selected.clone();
    ui.on_select(move || s.set(s.get() + 1));
    ui.show().unwrap();
    let click = |x| {
        let position = slint::LogicalPosition::new(x, 24.0);
        ui.window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        ui.window().dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(30));
        ui.window().dispatch_event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
    };
    click(150.0);
    assert_eq!(selected.get(), 1);
    assert_eq!(played.get(), 0);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(50));
    click(150.0);
    assert_eq!(played.get(), 1);
    i_slint_backend_testing::mock_elapsed_time(Duration::from_secs(1));
    click(18.0);
    assert_eq!(played.get(), 2);
}
#[test]
fn mobile_row_plays_on_release_without_a_double_tap() {
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::cell::Cell;
    i_slint_backend_testing::init_no_event_loop();
    let ui = TrackHarness::new().unwrap();
    ui.set_tap_to_play(true);
    ui.window().set_size(slint::LogicalSize::new(390.0, 48.0));
    let played = Rc::new(Cell::new(0));
    let count = played.clone();
    ui.on_play(move || count.set(count.get() + 1));
    ui.show().unwrap();
    let position = slint::LogicalPosition::new(150.0, 24.0);
    for expected in 1..=2 {
        ui.window().dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        assert_eq!(played.get(), expected - 1, "pressing alone must not play");
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(30));
        ui.window().dispatch_event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
        assert_eq!(
            played.get(),
            expected,
            "one play command per tap, including a double tap"
        );
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(50));
    }
}
#[test]
fn mobile_playlist_tap_uses_the_displayed_entry_position() {
    use i_slint_backend_testing::ElementHandle;
    use slint::platform::{PointerEventButton, WindowEvent};
    use std::cell::Cell;
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.window().set_size(slint::LogicalSize::new(390.0, 740.0));
    ui.set_wide(false);
    ui.set_touch_input(true);
    ui.set_lists_open(true);
    ui.set_open_list(0);
    ui.set_list_rows(ModelRc::new(VecModel::from(vec![
        BrowserRow {
            kind: BrowserRowKind::Album,
            title: "Unavailable track".into(),
            status: "Unavailable".into(),
            ..Default::default()
        },
        BrowserRow {
            kind: BrowserRowKind::Album,
            title: "Play from here".into(),
            ..Default::default()
        },
    ])));
    let start = Rc::new(Cell::new(-1));
    let selected = start.clone();
    ui.on_play_list_from(move |index| selected.set(index));
    ui.show().unwrap();
    let row = ElementHandle::find_by_accessible_label(&ui, "Play from here")
        .next()
        .unwrap();
    let position = slint::LogicalPosition::new(
        row.absolute_position().x + 80.,
        row.absolute_position().y + 20.,
    );
    ui.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(30));
    ui.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    assert_eq!(start.get(), 1);
    assert_eq!(ui.get_list_entry(), 1);
}
#[test]
fn desktop_track_rows_take_left_clicks_under_their_context_menu() {
    use i_slint_backend_testing::ElementHandle;
    use slint::platform::{PointerEventButton, WindowEvent};
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.window().set_size(slint::LogicalSize::new(980., 680.));
    ui.set_show_library(false);
    ui.set_can_add_to_list(true);
    ui.set_recent_lists(ModelRc::new(VecModel::from(vec![SharedString::from(
        "Road music",
    )])));
    ui.set_tracks(ModelRc::new(VecModel::from(
        ["First", "Second"]
            .map(|title| super::TrackRow {
                title: title.into(),
                ..Default::default()
            })
            .to_vec(),
    )));
    ui.show().unwrap();
    let row = ElementHandle::find_by_accessible_label(&ui, "Second")
        .next()
        .unwrap();
    let position = slint::LogicalPosition::new(
        row.absolute_position().x + 120.,
        row.absolute_position().y + 20.,
    );
    let click = |button| {
        ui.window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        ui.window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
    };
    click(PointerEventButton::Left);
    assert_eq!(ui.get_selected_track(), 1);
    let menu_item = |label: &str| ElementHandle::find_by_accessible_label(&ui, label).count();
    assert_eq!(menu_item("Add to up next"), 0);
    click(PointerEventButton::Right);
    assert_eq!(
        menu_item("Add to up next"),
        1,
        "right-click opens the row's menu"
    );
}
#[test]
fn right_clicking_a_library_album_opens_its_menu() {
    use i_slint_backend_testing::ElementHandle;
    use slint::platform::{PointerEventButton, WindowEvent};
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.window().set_size(slint::LogicalSize::new(980., 680.));
    ui.set_can_add_to_list(true);
    ui.set_browser_rows(ModelRc::new(VecModel::from(vec![BrowserRow {
        kind: BrowserRowKind::Album,
        title: "First Album".into(),
        subtitle: "The Example Band".into(),
        ..Default::default()
    }])));
    ui.show().unwrap();
    let menu_item = |label: &str| ElementHandle::find_by_accessible_label(&ui, label).count();
    let album = ElementHandle::find_by_accessible_label(&ui, "First Album The Example Band")
        .next()
        .unwrap();
    let position = slint::LogicalPosition::new(
        album.absolute_position().x + 80.,
        album.absolute_position().y + 20.,
    );
    let button = PointerEventButton::Left;
    ui.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    ui.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    assert_eq!(menu_item("Open"), 0);
    let button = PointerEventButton::Right;
    ui.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    ui.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    assert_eq!(menu_item("Open"), 1);
    assert_eq!(
        menu_item("Choose a list…"),
        0,
        "the list choices stay in a submenu"
    );
}
#[test]
fn keyboard_can_select_reveal_and_play_an_album_track() {
    use i_slint_backend_testing::ElementHandle;
    use slint::platform::{Key, WindowEvent};
    use std::cell::Cell;

    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.set_wide(false);
    ui.set_show_library(false);
    ui.set_short(true);
    ui.window().set_size(slint::LogicalSize::new(500., 390.));
    ui.set_tracks(ModelRc::new(VecModel::from(
        (1..=20)
            .map(|index| super::TrackRow {
                title: format!("Track {index}").into(),
                status: if index == 3 {
                    "Unavailable".into()
                } else {
                    "".into()
                },
                scan_status: if index == 3 {
                    "Not verified".into()
                } else {
                    "".into()
                },
                ..Default::default()
            })
            .collect::<Vec<_>>(),
    )));
    wire_album_track_keyboard(&ui);
    let played = Rc::new(Cell::new(None));
    let input = played.clone();
    ui.on_play_track(move |index| input.set(Some(index)));
    ui.show().unwrap();

    let press = |text: SharedString| {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    };
    for _ in 0..14 {
        if ui.get_selected_track() >= 0 {
            break;
        }
        press(Key::Tab.into());
    }
    assert_eq!(ui.get_selected_track(), 0, "Tab reaches the track list");
    for _ in 0..12 {
        press(Key::DownArrow.into());
    }
    press(Key::UpArrow.into());
    assert_eq!(ui.get_selected_track(), 11);
    assert_eq!(played.get(), None);
    let view = ElementHandle::find_by_accessible_label(&ui, "Album tracks")
        .next()
        .unwrap();
    let row = ElementHandle::find_by_accessible_label(&ui, "Track 12")
        .next()
        .unwrap();
    let row_top = row.absolute_position().y;
    let view_top = view.absolute_position().y;
    assert!(row_top >= view_top);
    assert!(row_top + row.size().height <= view_top + view.size().height + 1.);
    press(Key::Return.into());
    assert_eq!(played.get(), Some(11));
}

#[test]
fn space_controls_active_playback_after_clicking_play_album() {
    use i_slint_backend_testing::ElementHandle;
    use slint::platform::{Key, PointerEventButton, WindowEvent};
    use std::cell::Cell;

    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.window().set_size(slint::LogicalSize::new(980., 680.));
    ui.set_tracks(ModelRc::new(VecModel::from(vec![
        super::TrackRow::default(),
    ])));
    let album_plays = Rc::new(Cell::new(0));
    let plays = album_plays.clone();
    ui.on_play_album(move || plays.set(plays.get() + 1));
    let toggles = Rc::new(Cell::new(0));
    let count = toggles.clone();
    ui.on_toggle_play(move || count.set(count.get() + 1));
    ui.show().unwrap();

    let play_album = ElementHandle::find_by_accessible_label(&ui, "Play album")
        .next()
        .unwrap();
    play_album.mock_single_click(PointerEventButton::Left);
    assert_eq!(album_plays.get(), 1);
    ui.set_playing(true);
    ui.set_has_current_track(true);
    let press = |text: SharedString| {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    };
    press(" ".into());
    assert_eq!(album_plays.get(), 1);
    assert_eq!(toggles.get(), 1);
    ui.set_playing(false);
    ui.window()
        .dispatch_event(WindowEvent::KeyPressRepeated { text: " ".into() });
    assert_eq!(toggles.get(), 1);
    press(" ".into());
    assert_eq!(toggles.get(), 2);
    press(Key::Return.into());
    assert_eq!(album_plays.get(), 2);

    let search = ElementHandle::find_by_accessible_label(&ui, "Search library")
        .next()
        .unwrap();
    search.mock_single_click(PointerEventButton::Left);
    press("a".into());
    press(" ".into());
    assert_eq!(ui.get_search_text(), "a ");
    assert_eq!(toggles.get(), 2);

    ui.set_settings(true);
    ui.set_settings_tab(1);
    let trust = ElementHandle::find_by_accessible_label(&ui, "Owner-provided trust file")
        .next()
        .unwrap();
    trust.mock_single_click(PointerEventButton::Left);
    press("a".into());
    press(" ".into());
    assert_eq!(ui.get_certificate_path(), "a ");
    assert_eq!(toggles.get(), 2);
}

#[test]
fn keyboard_transport_and_sort_preserve_album_selection() {
    use slint::platform::WindowEvent;
    use std::cell::Cell;
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.show().unwrap();
    let toggled = Rc::new(Cell::new(0));
    let next = Rc::new(Cell::new(0));
    let previous = Rc::new(Cell::new(0));
    let t = toggled.clone();
    ui.on_toggle_play(move || t.set(t.get() + 1));
    let n = next.clone();
    ui.on_next(move || n.set(n.get() + 1));
    let p = previous.clone();
    ui.on_previous(move || p.set(p.get() + 1));
    for text in [
        SharedString::from(" "),
        slint::platform::Key::RightArrow.into(),
        slint::platform::Key::LeftArrow.into(),
    ] {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    }
    assert_eq!((toggled.get(), next.get(), previous.get()), (1, 1, 1));
    let dir = std::env::temp_dir().join(format!("trash-amp-sort-test-{}.db", std::process::id()));
    let service = TestServices::new(&dir);
    let mut state = State {
        playback: service.playback(),
        artwork: Default::default(),
        browser: browse::Browser::default(),
        library: Arc::new(amp_library::demo_library()),
        selected: Some(0),
        selected_sources: Default::default(),
        catalog: service.catalog(),
        folders: service.catalog().snapshot().folders,
        catalog_revision: 0,
        catalog_replacement: 0,
        preferences: Preferences::default(),
    };
    let id = state.library.albums[0].id.clone();
    sort_albums(&ui, &mut state);
    assert_eq!(state.library.albums[state.selected.unwrap()].id, id);
    assert!(
        state
            .library
            .albums
            .windows(2)
            .all(|w| w[0].title.to_lowercase() <= w[1].title.to_lowercase())
    );
    state.preferences.browse_artists = true;
    sort_albums(&ui, &mut state);
    assert_eq!(state.library.albums[state.selected.unwrap()].id, id);
    assert!(
        state
            .library
            .albums
            .windows(2)
            .all(|w| w[0].title.to_lowercase() <= w[1].title.to_lowercase())
    );
    drop(state);
    let _ = std::fs::remove_file(dir);
}
#[test]
fn playhead_follows_clock_after_user_scrubs_and_restarts() {
    use slint::platform::{PointerEventButton, WindowEvent};
    i_slint_backend_testing::init_no_event_loop();
    let seek = SeekHarness::new().unwrap();
    seek.window().set_size(slint::LogicalSize::new(400.0, 40.0));
    seek.show().unwrap();
    seek.set_position(0.1);
    for target in [0.5, 0.75] {
        let position = slint::LogicalPosition::new(400.0 * target, 20.0);
        seek.window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        seek.window().dispatch_event(WindowEvent::PointerPressed {
            position,
            button: PointerEventButton::Left,
        });
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(50));
        seek.window().dispatch_event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
        });
        assert!(
            (seek.get_position() - target).abs() < 0.1,
            "pointer must change the real slider: value={}, target={target}, size={:?}",
            seek.get_position(),
            seek.window().size()
        );
        assert!(!seek.get_scrubbing());
        seek.set_position(0.0);
        assert_eq!(seek.get_displayed_position(), 0.0);
        seek.set_position(0.2);
        assert_eq!(seek.get_displayed_position(), 0.2);
        seek.set_position(0.3);
        assert_eq!(seek.get_displayed_position(), 0.3);
    }
}
#[test]
fn server_picker_filters_sources_and_local_library_action_selects_the_registered_source() {
    use amp_app::sources::{SourceDescriptor, SourceProvider};
    use i_slint_backend_testing::ElementHandle;
    use slint::platform::{Key, WindowEvent};
    struct Provider;
    impl SourceProvider for Provider {
        fn descriptors(&self) -> anyhow::Result<Vec<SourceDescriptor>> {
            Ok(vec![
                SourceDescriptor {
                    id: "apple-library:device".into(),
                    name: "Device Music Library".into(),
                    provider: "apple-library".into(),
                },
                SourceDescriptor {
                    id: "collector:test".into(),
                    name: "Collector".into(),
                    provider: "collector".into(),
                },
            ])
        }
        fn load(
            &self,
            id: &str,
            _: bool,
            _: &dyn Fn() -> bool,
        ) -> anyhow::Result<amp_app::catalog::ExternalCatalog> {
            let mut library = if id == "apple-library:device" {
                Library::default()
            } else {
                amp_library::demo_library()
            };
            library.id = id.into();
            Ok(amp_app::catalog::ExternalCatalog {
                source: id.into(),
                online: None,
                library,
                artwork: Default::default(),
            })
        }
    }
    i_slint_backend_testing::init_no_event_loop();
    let directory = tempfile_test_directory();
    let services = TestServices::new(&directory.join("library.sqlite3"));
    let catalog = services.catalog();
    catalog.register_sources(vec![Arc::new(Provider)], false);
    let initial = catalog.bootstrap_snapshot().unwrap();
    let state = Rc::new(RefCell::new(State {
        catalog: catalog.clone(),
        playback: services.playback(),
        folders: initial.folders,
        catalog_revision: 0,
        catalog_replacement: 0,
        library: Arc::default(),
        artwork: Default::default(),
        browser: Default::default(),
        selected: None,
        selected_sources: Default::default(),
        preferences: initial.preferences,
    }));
    let ui = PlayerWindow::new().unwrap();
    ui.window().set_size(slint::LogicalSize::new(390., 844.));
    ui.set_settings(true);
    ui.set_settings_tab(1);
    wire_source_selection(&ui, &state);
    render_catalog(&ui, &mut state.borrow_mut(), &mut 0);
    ui.show().unwrap();
    assert_eq!(ui.get_sources().row_count(), 2);
    assert_eq!(
        ui.get_servers().iter().collect::<Vec<_>>(),
        vec![SharedString::from("Collector")]
    );
    let combo = ElementHandle::find_by_accessible_label(&ui, "Server to manage")
        .next()
        .unwrap();
    combo.invoke_accessible_expand_action();
    slint::platform::update_timers_and_animations();
    for _ in 0..3 {
        render_catalog(&ui, &mut state.borrow_mut(), &mut 0);
        slint::platform::update_timers_and_animations();
    }
    assert_eq!(combo.accessible_expanded(), Some(true));
    let key = |key: Key| {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        slint::platform::update_timers_and_animations();
    };
    key(Key::DownArrow);
    key(Key::Return);
    let wait_for = |id: &str| {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while catalog.snapshot().source != CatalogSource::External(id.into())
            || catalog.snapshot().scanning
        {
            assert!(
                std::time::Instant::now() < deadline,
                "source selection did not settle: {:?}",
                catalog.snapshot().source_message
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    wait_for("collector:test");
    render_catalog(&ui, &mut state.borrow_mut(), &mut 0);
    assert_eq!(ui.get_server_index(), 0);
    assert_eq!(ui.get_source_index(), 1);
    ElementHandle::find_by_accessible_label(&ui, "Open Device Music Library")
        .next()
        .unwrap()
        .invoke_accessible_default_action();
    wait_for("apple-library:device");
    render_catalog(&ui, &mut state.borrow_mut(), &mut 0);
    assert!(ui.get_home() && !ui.get_settings());
    assert!(ui.get_device_library_active() && !ui.get_collector_active());
    assert_eq!(ui.get_source_index(), 0);
    assert_eq!(ui.get_server_index(), -1);
    assert_eq!(state.borrow().library.id, "apple-library:device");
    for (label, id) in [
        ("Collector", "collector:test"),
        ("Device Music Library", "apple-library:device"),
    ] {
        let source = ElementHandle::find_by_accessible_label(&ui, "Music source")
            .next()
            .unwrap();
        source.mock_single_click(slint::platform::PointerEventButton::Left);
        slint::platform::update_timers_and_animations();
        for _ in 0..3 {
            render_catalog(&ui, &mut state.borrow_mut(), &mut 0);
            slint::platform::update_timers_and_animations();
        }
        assert_eq!(source.accessible_expanded(), Some(true));
        ElementHandle::find_by_accessible_label(&ui, label)
            .next()
            .unwrap()
            .mock_single_click(slint::platform::PointerEventButton::Left);
        slint::platform::update_timers_and_animations();
        wait_for(id);
        render_catalog(&ui, &mut state.borrow_mut(), &mut 0);
    }
    assert!(ui.get_device_library_active() && !ui.get_collector_active());
    assert_eq!(state.borrow().library.id, "apple-library:device");
    assert!(state.borrow().library.albums.is_empty());
    assert!(!ui.get_source_status().is_empty());
    for _ in 0..3 {
        render_catalog(&ui, &mut state.borrow_mut(), &mut 0);
    }
    assert_eq!(ui.get_source_index(), 0);
    assert!(ui.get_device_library_active());
    ui.hide().unwrap();
}

#[test]
fn device_source_uses_registered_identity_and_exposes_permission_status() {
    use amp_app::sources::{SourceDescriptor, SourceProvider};
    struct Provider;
    impl SourceProvider for Provider {
        fn descriptors(&self) -> anyhow::Result<Vec<SourceDescriptor>> {
            Ok(vec![
                SourceDescriptor {
                    id: "test:other".into(),
                    name: "Other music".into(),
                    provider: "test".into(),
                },
                SourceDescriptor {
                    id: "apple-library:device".into(),
                    name: "Device Music Library".into(),
                    provider: "apple-library".into(),
                },
            ])
        }
        fn load(
            &self,
            id: &str,
            _: bool,
            _: &dyn Fn() -> bool,
        ) -> anyhow::Result<amp_app::catalog::ExternalCatalog> {
            anyhow::bail!("{id}: Music library access denied")
        }
    }
    i_slint_backend_testing::init_no_event_loop();
    let directory = tempfile_test_directory();
    let service = TestServices::new(&directory.join("library.sqlite3"));
    let catalog = service.catalog();
    catalog.register_sources(vec![Arc::new(Provider)], false);
    let initial = catalog.bootstrap_snapshot().unwrap();
    assert_eq!(
        initial.sources.len(),
        2,
        "No implicit folder row on a host without folder access"
    );
    let state = Rc::new(RefCell::new(State {
        catalog: catalog.clone(),
        playback: service.playback(),
        folders: initial.folders,
        catalog_revision: 0,
        catalog_replacement: 0,
        library: Arc::default(),
        artwork: Default::default(),
        browser: Default::default(),
        selected: None,
        selected_sources: Default::default(),
        preferences: initial.preferences,
    }));
    let ui = PlayerWindow::new().unwrap();
    ui.set_home(true);
    ui.window().set_size(slint::LogicalSize::new(390., 844.));
    wire_source_selection(&ui, &state);
    ui.invoke_source_changed(1);
    assert!(ui.get_device_library_active());
    assert!(!ui.get_collector_active());
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while catalog
        .bootstrap_snapshot()
        .unwrap()
        .source_message
        .as_ref()
        .is_none_or(|m| !m.contains("access denied"))
    {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    render_catalog(&ui, &mut state.borrow_mut(), &mut 0);
    assert!(
        ui.get_source_status()
            .contains("apple-library:device: Music library access denied")
    );
    assert!(ui.get_device_library_available());
    assert!(ui.get_device_library_active());
    assert_eq!(ui.get_source_index(), 1);
    assert_eq!(
        catalog.snapshot().source,
        CatalogSource::External("apple-library:device".into()),
        "Denied access keeps the chosen source selected and exposes the error"
    );
    ui.show().unwrap();
    assert!(
        i_slint_backend_testing::ElementHandle::find_by_accessible_label(
            &ui,
            "Music source status"
        )
        .next()
        .is_some()
    );
    drop(state);
    drop(service);
    std::fs::remove_dir_all(directory).unwrap();
}
fn tempfile_test_directory() -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("trash-amp-source-ui-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    directory
}
#[test]
fn native_catalog_refresh_preserves_track_identity_and_clears_a_removed_album() {
    use slint::Model;
    i_slint_backend_testing::init_no_event_loop();
    let directory = tempfile_test_directory();
    let services = TestServices::new(&directory.join("library.sqlite3"));
    let catalog = services.catalog();
    let initial = catalog.snapshot();
    let state = Rc::new(RefCell::new(State {
        catalog: catalog.clone(),
        playback: services.playback(),
        folders: initial.folders,
        catalog_revision: initial.library_revision,
        catalog_replacement: initial.replacement_revision,
        library: Arc::default(),
        artwork: Default::default(),
        browser: Default::default(),
        selected: None,
        selected_sources: Default::default(),
        preferences: initial.preferences,
    }));
    let ui = PlayerWindow::new().unwrap();
    let mut notice = 0;
    let publish = |library: Library| {
        let version = catalog.generation().advance();
        assert!(
            catalog
                .complete_external(
                    version,
                    amp_app::catalog::ExternalCatalog {
                        online: None,
                        source: "native:test".into(),
                        library,
                        artwork: Default::default()
                    },
                    Arc::new(|| Ok(Box::new(|| Ok(()))))
                )
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap()
        );
    };
    let mut library = amp_library::demo_library();
    library.albums.truncate(1);
    library.albums[0].tracks.truncate(3);
    publish(library.clone());
    render_catalog(&ui, &mut state.borrow_mut(), &mut notice);
    select(&ui, &mut state.borrow_mut(), 0);
    ui.set_selected_track(1);
    let selected = library.albums[0].tracks[1].id.clone();
    library.albums[0].tracks.remove(0);
    publish(library.clone());
    render_catalog(&ui, &mut state.borrow_mut(), &mut notice);
    assert_eq!(ui.get_selected_track(), 0);
    assert_eq!(state.borrow().library.albums[0].tracks[0].id, selected);
    library.albums.clear();
    publish(library);
    render_catalog(&ui, &mut state.borrow_mut(), &mut notice);
    assert!(state.borrow().selected.is_none());
    assert_eq!(ui.get_tracks().row_count(), 0);
    drop(state);
    drop(services);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn home_auth_required_shows_sign_in_again_and_hides_refresh() {
    use i_slint_backend_testing::ElementHandle;
    use std::cell::Cell;
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    ui.set_wide(false);
    ui.set_home(true);
    ui.set_library_browsable(true);
    ui.set_collector_active(true);
    ui.set_collector_auth_required(true);
    ui.set_collector_auth_message(
        "Your sign-in expired. Sign in again to refresh and stream from this server.".into(),
    );
    ui.window().set_size(slint::LogicalSize::new(390., 740.));
    let reconnects = Rc::new(Cell::new(0));
    let count = reconnects.clone();
    ui.on_reconnect_server(move || count.set(count.get() + 1));
    ui.show().unwrap();
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Refresh")
            .next()
            .is_none(),
        "Dead-end Refresh icon should hide when sign-in is required"
    );
    let sign_in = ElementHandle::find_by_accessible_label(&ui, "Sign in again")
        .next()
        .expect("Sign in again button");
    sign_in.invoke_accessible_default_action();
    assert_eq!(reconnects.get(), 1);
    // A non-sign-in busy state (e.g. background refresh) must not show Cancel sign-in.
    ui.set_collector_busy(true);
    ui.set_collector_signing_in(false);
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Cancel sign-in")
            .next()
            .is_none()
    );
    ui.set_collector_signing_in(true);
    assert!(
        ElementHandle::find_by_accessible_label(&ui, "Cancel sign-in")
            .next()
            .is_some()
    );
}
#[test]
fn off_device_apple_track_shows_download_guidance_dialog() {
    use amp_core::{Availability, ItemId, MediaAccess, PlaybackBlockReason};
    i_slint_backend_testing::init_no_event_loop();
    let ui = PlayerWindow::new().unwrap();
    let mut track = Track {
        scan_status: None,
        id: ItemId {
            library: "apple-library:device".into(),
            provider: "apple-library".into(),
            item: "1".into(),
        },
        title: "Cloud Song".into(),
        artist: "Artist".into(),
        number: 1,
        disc: 1,
        duration_seconds: 180.0,
        availability: Availability::Unavailable,
        blocked_reason: Some(PlaybackBlockReason::NotLocal),
        source: None,
        access: MediaAccess::Managed {
            provider: "apple-library".into(),
            item: "1".into(),
        },
    };
    assert!(show_blocked_track(&ui, &track));
    assert_eq!(ui.get_status(), "Not on this device");
    assert_eq!(ui.get_error_title(), "Not on this device");
    assert!(ui.get_error_message().contains("Music app"));
    assert!(ui.get_error_message().contains("computer"));

    ui.set_error_message("".into());
    track.blocked_reason = Some(PlaybackBlockReason::Protected);
    assert!(show_blocked_track(&ui, &track));
    assert_eq!(ui.get_status(), "Protected music unsupported");
    assert!(ui.get_error_message().is_empty());
}
