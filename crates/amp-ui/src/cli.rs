//! Launch-time CLI flags and reproducible visual QA hooks.
use super::*;

pub(crate) fn apply_launch_args(
    ui: &PlayerWindow,
    state: &Rc<RefCell<State>>,
    args: &[String],
    scan: &dyn Fn(PathBuf),
) -> anyhow::Result<()> {
    if let Some(index) = args.iter().position(|a| a == "--library")
        && let Some(path) = args.get(index + 1)
    {
        ui.set_collector_active(false);
        ui.set_device_library_active(false);
        ui.set_home(false);
        scan(PathBuf::from(path))
    }
    if let Some(url) = args
        .iter()
        .position(|a| a == "--server")
        .and_then(|i| args.get(i + 1))
    {
        ui.set_server_url(url.clone().into());
        if let Some(path) = args
            .iter()
            .position(|a| a == "--trust")
            .and_then(|i| args.get(i + 1))
        {
            ui.set_certificate_path(path.clone().into());
        }
        ui.set_settings_tab(1);
        ui.set_settings(true);
        ui.invoke_connect_server();
    }
    if let Some(mode) = args
        .iter()
        .position(|a| a == "--color-mode")
        .and_then(|i| args.get(i + 1))
    {
        ui.set_dark_mode(mode != "light");
    }
    if args.iter().any(|a| a == "--oled") {
        ui.set_oled_mode(true);
    }
    if args.iter().any(|a| a == "--settings") {
        ui.set_settings(true);
    }
    if args.iter().any(|a| a == "--browse-artists") {
        state.borrow_mut().preferences.browse_artists = true;
        ui.set_sort_order(1);
        browse::mode_changed(ui, &mut state.borrow_mut());
    }
    if let Some(query) = args
        .iter()
        .position(|a| a == "--search")
        .and_then(|i| args.get(i + 1))
    {
        ui.set_home(false);
        ui.set_search_text(query.clone().into());
        ui.invoke_search_changed();
    }
    if let Some(name) = args
        .iter()
        .position(|a| a == "--artist")
        .and_then(|i| args.get(i + 1))
    {
        ui.invoke_open_artist(name.clone().into());
    }
    // Reproducible visual QA uses the actual Slint renderer, not a separate mockup.
    if let Some(i) = args.iter().position(|a| a == "--size")
        && let Some((w, h)) = args.get(i + 1).and_then(|s| s.split_once('x'))
    {
        ui.window()
            .set_size(slint::LogicalSize::new(w.parse()?, h.parse()?));
    }
    if let Some(i) = args.iter().position(|a| a == "--text-scale")
        && let Some(value) = args.get(i + 1)
    {
        ui.set_text_scale(value.parse::<f32>()?.clamp(1.0, 2.0));
    }
    if let Some(offset) = args
        .iter()
        .position(|a| a == "--detail-scroll")
        .and_then(|i| args.get(i + 1))
    {
        ui.set_detail_y(-offset.parse::<f32>()?);
    }
    if args.iter().any(|a| a == "--select-first") {
        ui.set_home(false);
        select(ui, &mut state.borrow_mut(), 0);
    }
    // Exercise the real local matching command in reproducible native rendering QA.
    if args.iter().any(|arg| arg == "--review-matches") {
        ui.set_album_matching_open(true);
        ui.invoke_find_album_matches();
    }
    if let Some(path) = args
        .iter()
        .position(|a| a == "--snapshot")
        .and_then(|i| args.get(i + 1))
        .cloned()
    {
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_secs(1), move || {
            if let Some(ui) = weak.upgrade() {
                match ui.window().take_snapshot() {
                    Ok(pixels) => {
                        if let Err(e) = image::save_buffer(
                            &path,
                            pixels.as_bytes(),
                            pixels.width(),
                            pixels.height(),
                            image::ColorType::Rgba8,
                        ) {
                            eprintln!("Snapshot failed: {e}");
                        }
                    }
                    Err(e) => eprintln!("Snapshot failed: {e}"),
                }
            }
            let _ = slint::quit_event_loop();
        });
    }
    Ok(())
}
