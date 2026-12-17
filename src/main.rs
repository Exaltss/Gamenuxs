mod catalog;
mod downloads;
mod library;
mod live_catalog;

use catalog::{Game, load_catalog, persist_cover_url};
use downloads::{DownloadEvent, DownloadItem};
use gtk::{gdk, gio, glib, pango, prelude::*};
use library::{AppPaths, AppPreferences, DownloadEngine, InstalledGame};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::Path,
    rc::Rc,
    sync::{Arc, Mutex, OnceLock, mpsc},
    thread,
    time::{Duration, Instant},
};

const CSS: &str = r#"
* { font-family: "Google Sans Text", Roboto, "Noto Sans", sans-serif; }
window { background: #131416; color: #e6e7e9; }
.sidebar { background: #131416; padding: 16px 8px; }
.brand-mark { border-radius: 12px; margin-bottom: 14px; }
button.nav { background: transparent; color: #a6aab0; border: 0; box-shadow: none; border-radius: 16px; padding: 10px 4px; font-size: 11px; font-weight: 600; }
button.nav:hover { background: #222427; color: #fff; }
button.nav-active { background: #1f3a32; color: #9cf0d0; }
.topbar { padding: 12px 24px; }
entry.search { background: #232528; border: 2px solid transparent; border-radius: 999px; color: #e6e7e9; padding: 4px 18px; min-height: 40px; }
entry.search:focus-within { border-color: #7fe0bc; }
.page-content { padding: 4px 24px 28px; }
.hero, .poster { border-radius: 16px; background: #222427; }
.hero-shade { background: linear-gradient(to top, rgba(0,0,0,0.9), rgba(0,0,0,0)); padding: 60px 28px 22px; }
.hero-title { font-size: 26px; font-weight: 700; color: #fff; }
.hero-copy { color: #c9ccd1; font-size: 13px; }
.eyebrow, .muted, .section-subtitle { color: #969ba2; font-size: 12px; }
.page-title { font-size: 24px; font-weight: 700; }
.section-title { font-size: 19px; font-weight: 700; }
button.chip, button.secondary, button.carousel-control, button.menu-toggle { background: #232528; color: #e6e7e9; border: 0; box-shadow: none; border-radius: 999px; padding: 8px 16px; font-weight: 600; }
button.chip:hover, button.secondary:hover, button.carousel-control:hover { background: #33363a; }
button.chip-active { background: #1f3a32; color: #9cf0d0; }
button.primary { background: #7fe0bc; color: #052418; border: 0; box-shadow: none; border-radius: 999px; padding: 10px 24px; font-weight: 700; }
button.game-card { background: transparent; border: 0; box-shadow: none; border-radius: 18px; padding: 6px; color: #e6e7e9; }
button.game-card:hover { background: #222427; }
.game-title { font-weight: 600; font-size: 14px; }
.badge { color: #9cf0d0; font-size: 11px; font-weight: 700; }
.detail-panel, .queue-card, .library-row, .empty-state { background: #1c1e21; border-radius: 16px; padding: 16px; }
.poster-fallback { background: #26292d; padding: 10px; }
.fallback-mark { color: #7fe0bc; font-size: 32px; font-weight: 800; }
.fallback-title { font-size: 12px; }
.preview-card { border-radius: 12px; }
progressbar trough { background: #2b2e32; min-height: 6px; }
progressbar progress { background: #7fe0bc; min-height: 6px; }
"#;

thread_local! {
    static MAIN_WINDOW: RefCell<Option<gtk::ApplicationWindow>> = const { RefCell::new(None) };
}

struct DiscoverPage {
    widget: gtk::Widget,
    grid: gtk::FlowBox,
    filter_state: Rc<RefCell<String>>,
    query: Rc<RefCell<String>>,
    page_index: Rc<RefCell<usize>>,
    page_label: gtk::Label,
    prev_page: gtk::Button,
    next_page: gtk::Button,
    catalog_status: gtk::Label,
    genre_picker: gtk::DropDown,
    genre_filter: Rc<RefCell<String>>,
    genre_picker_updating: Rc<Cell<bool>>,
}

fn main() {
    live_catalog::load_dotenv();
    if std::env::args().any(|argument| argument == "--backfill-tags") {
        match catalog::backfill_summary_genres() {
            Ok(count) => println!("Tag dari deskripsi tersimpan ke SQLite: {count} game."),
            Err(error) => eprintln!("Gagal memetakan tag ke SQLite: {error}"),
        }
        return;
    }
    if std::env::args().any(|argument| argument == "--repair-tags") {
        match catalog::repair_polluted_tags() {
            Ok(report) => {
                println!(
                    "Audit tag selesai: {} baris bermasalah diperiksa, {} tag diperbaiki, {} tag deskripsi dibersihkan.",
                    report.inspected, report.repaired, report.cleared
                );
                if report.repaired + report.cleared > 0 {
                    println!(
                        "Cadangan database: {}",
                        catalog::configured_catalog_path()
                            .with_file_name("catalog.sqlite.before-tag-repair.bak")
                            .display()
                    );
                }
            }
            Err(error) => eprintln!("Audit/perbaikan tag gagal: {error}"),
        }
        return;
    }
    let app = gtk::Application::builder()
        .application_id("com.gamenuxs.desktop")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();

    app.connect_activate(|app| {
        gtk::Window::set_default_icon_name("gamenuxs");
        install_css();
        let games = match load_catalog() {
            Ok(games) => games,
            Err(error) => {
                show_startup_error(app, &error);
                return;
            }
        };
        let paths = library::app_paths();
        let installed = library::load_library(&paths.library_csv);
        build_window(app, games, installed, paths);
    });
    app.run();
}

fn install_css() {
    let provider = gtk::CssProvider::new();
    provider.load_from_data(CSS);
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

fn show_startup_error(app: &gtk::Application, message: &str) {
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("Gamenuxs — katalog tidak tersedia")
        .default_width(680)
        .default_height(260)
        .build();
    MAIN_WINDOW.with(|main_window| *main_window.borrow_mut() = Some(window.clone()));
    let content = gtk::Box::new(gtk::Orientation::Vertical, 14);
    content.set_margin_top(30);
    content.set_margin_bottom(30);
    content.set_margin_start(30);
    content.set_margin_end(30);
    content.append(&title_label(
        "Katalog Gamenuxs belum bisa dibuka",
        "page-title",
    ));
    let label = gtk::Label::new(Some(message));
    label.set_wrap(true);
    label.set_xalign(0.0);
    label.add_css_class("muted");
    content.append(&label);
    window.set_child(Some(&content));
    window.present();
}

fn build_window(
    app: &gtk::Application,
    games: Vec<Game>,
    installed: Vec<InstalledGame>,
    paths: AppPaths,
) {
    let games = Rc::new(RefCell::new(games));
    let (catalog_update_tx, catalog_update_rx) = mpsc::channel();
    live_catalog::start_refresh_if_due(catalog_update_tx.clone());
    let installed = Rc::new(RefCell::new(installed));
    let initial_preferences = AppPreferences::load(paths.download_dir.clone());
    downloads::configure_qbittorrent(
        &initial_preferences.qbittorrent_username,
        &initial_preferences.qbittorrent_password,
    );
    let preferences = Rc::new(RefCell::new(initial_preferences));
    let (download_tx, download_rx) = mpsc::channel::<DownloadEvent>();
    let (detail_update_tx, detail_update_rx) = mpsc::channel::<Game>();
    let download_dir = preferences.borrow().download_dir.clone();
    let restored_downloads = downloads::restore_interrupted_downloads(
        &games.borrow(),
        &download_dir,
        &paths.library_csv,
        download_tx.clone(),
    );
    let downloads: Rc<RefCell<Vec<DownloadItem>>> = Rc::new(RefCell::new(restored_downloads));

    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("Gamenuxs")
        .icon_name("gamenuxs")
        .default_width(1024)
        .default_height(620)
        .build();
    window.set_resizable(true);
    window.set_decorated(true);
    window.set_default_size(1024, 620);
    window.set_size_request(420, 320);

    let root = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    let sidebar = build_sidebar();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let stack = gtk::Stack::new();
    stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    stack.set_transition_duration(180);

    let detail_host = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let downloads_host = gtk::Box::new(gtk::Orientation::Vertical, 14);
    let DiscoverPage {
        widget: discover_page,
        grid: game_grid,
        filter_state,
        query,
        page_index,
        page_label,
        prev_page,
        next_page,
        catalog_status,
        genre_picker,
        genre_filter,
        genre_picker_updating,
    } = build_discover_page(
        &games,
        &installed,
        &detail_host,
        &stack,
        &download_dir,
        &preferences,
        &downloads,
        &download_tx,
        &downloads_host,
        &detail_update_tx,
    );
    let (library_page, library_host, library_count) =
        build_library_page(&window, &installed, &games, &paths.library_csv);
    let downloads_page = build_downloads_page(
        &downloads_host,
        &downloads,
        &download_dir,
        &paths.library_csv,
        &download_tx,
    );
    let settings_page = build_settings_page(&window, &preferences);
    let error_page = build_detail_placeholder(&detail_host);

    stack.add_named(&discover_page, Some("discover"));
    stack.add_named(&library_page, Some("library"));
    stack.add_named(&downloads_page, Some("downloads"));
    stack.add_named(&settings_page, Some("settings"));
    stack.add_named(&error_page, Some("detail"));
    stack.set_visible_child_name("discover");

    let search = gtk::Entry::new();
    search.set_placeholder_text(Some("Cari judul game di katalog Gamenuxs…"));
    search.add_css_class("search");
    search.set_hexpand(true);
    search.set_max_width_chars(48);

    let header = gtk::Box::new(gtk::Orientation::Horizontal, 18);
    header.add_css_class("topbar");
    let sidebar_collapsed = Rc::new(Cell::new(false));
    let menu_button = gtk::Button::from_icon_name("open-menu-symbolic");
    menu_button.add_css_class("menu-toggle");
    menu_button.set_size_request(38, 38);
    menu_button.set_tooltip_text(Some("Tampilkan atau sembunyikan menu"));
    let sidebar_for_menu = sidebar.clone();
    let sidebar_collapsed_for_menu = sidebar_collapsed.clone();
    menu_button.connect_clicked(move |_| {
        let collapsed = !sidebar_collapsed_for_menu.get();
        sidebar_collapsed_for_menu.set(collapsed);
        sidebar_for_menu.set_visible(!collapsed);
    });
    header.append(&menu_button);
    let header_spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    header_spacer.set_hexpand(true);
    search.set_halign(gtk::Align::Center);
    header.append(&search);

    content.append(&header);
    content.append(&stack);
    content.set_hexpand(true);
    content.set_vexpand(true);

    let root = root;
    root.append(&sidebar);
    root.append(&content);
    window.set_child(Some(&root));

    let stack_for_nav = stack.clone();
    bind_nav(&sidebar, &stack_for_nav);
    if !downloads.borrow().is_empty() {
        stack.set_visible_child_name("downloads");
        let mut child = sidebar.first_child();
        while let Some(widget) = child {
            let next = widget.next_sibling();
            if let Ok(button) = widget.clone().downcast::<gtk::Button>() {
                button.remove_css_class("nav-active");
                if button.widget_name() == "downloads" {
                    button.add_css_class("nav-active");
                }
            }
            child = next;
        }
    }

    let query_for_search = query.clone();
    let games_for_search = games.clone();
    let installed_for_search = installed.clone();
    let detail_for_search = detail_host.clone();
    let stack_for_search = stack.clone();
    let download_dir_for_search = paths.download_dir.clone();
    let preferences_for_search = preferences.clone();
    let downloads_for_search = downloads.clone();
    let tx_for_search = download_tx.clone();
    let downloads_host_for_search = downloads_host.clone();
    let detail_updates_for_search = detail_update_tx.clone();
    let filter_for_search = filter_state.clone();
    let page_for_search = page_index.clone();
    let page_label_for_search = page_label.clone();
    let prev_for_search = prev_page.clone();
    let next_for_search = next_page.clone();
    let game_grid_for_search = game_grid.clone();
    search.connect_changed(move |entry| {
        *query_for_search.borrow_mut() = entry.text().to_string();
        *page_for_search.borrow_mut() = 0;
        rebuild_grid(
            &game_grid_for_search,
            &games_for_search,
            &installed_for_search,
            &detail_for_search,
            &stack_for_search,
            &download_dir_for_search,
            &preferences_for_search,
            &downloads_for_search,
            &tx_for_search,
            &downloads_host_for_search,
            &detail_updates_for_search,
            &query_for_search.borrow(),
            &filter_for_search.borrow(),
            &page_for_search,
            &page_label_for_search,
            &prev_for_search,
            &next_for_search,
        );
    });

    let downloads_host_for_timer = downloads_host.clone();
    let downloads_for_timer = downloads.clone();
    let installed_for_timer = installed.clone();
    let library_host_for_timer = library_host.clone();
    let library_count_for_timer = library_count.clone();
    let parent_for_library_timer = window.clone();
    let games_for_timer = games.clone();
    let game_grid_for_catalog = game_grid.clone();
    let query_for_catalog = query.clone();
    let filter_for_catalog = filter_state.clone();
    let page_for_catalog = page_index.clone();
    let page_label_for_catalog = page_label.clone();
    let prev_for_catalog = prev_page.clone();
    let next_for_catalog = next_page.clone();
    let detail_for_catalog = detail_host.clone();
    let stack_for_catalog = stack.clone();
    let preferences_for_catalog = preferences.clone();
    let downloads_for_catalog = downloads.clone();
    let download_tx_for_catalog = download_tx.clone();
    let downloads_host_for_catalog = downloads_host.clone();
    let detail_updates_for_catalog = detail_update_tx.clone();
    let catalog_status_for_timer = catalog_status.clone();
    let genre_picker_for_timer = genre_picker.clone();
    let genre_filter_for_timer = genre_filter.clone();
    let genre_picker_updating_for_timer = genre_picker_updating.clone();
    let catalog_update_rx = catalog_update_rx;
    let detail_update_rx = detail_update_rx;
    let periodic_refresh_tx = catalog_update_tx.clone();
    let download_dir_for_timer = download_dir.clone();
    let library_csv_for_timer = paths.library_csv.clone();
    let download_tx_for_timer = download_tx.clone();
    let mut last_refresh_check = Instant::now();
    let mut last_metadata_ui_refresh = Instant::now();
    let mut metadata_ui_dirty = false;
    glib::timeout_add_local(Duration::from_millis(350), move || {
        if last_refresh_check.elapsed() >= Duration::from_secs(3600) {
            live_catalog::start_refresh_if_due(periodic_refresh_tx.clone());
            last_refresh_check = Instant::now();
        }
        let mut changed = false;
        let mut details_changed = false;
        while let Ok(updated) = detail_update_rx.try_recv() {
            if let Some(game) = games_for_timer
                .borrow_mut()
                .iter_mut()
                .find(|game| game.id == updated.id)
            {
                game.magnet = updated.magnet;
                game.tags = updated.tags;
                game.previews = updated.previews;
                game.summary = updated.summary;
                if !updated.cover.is_empty() {
                    game.cover = updated.cover;
                }
                details_changed = true;
            }
        }
        if details_changed {
            metadata_ui_dirty = true;
        }
        if metadata_ui_dirty && last_metadata_ui_refresh.elapsed() >= Duration::from_secs(1) {
            let games_snapshot = games_for_timer.borrow().clone();
            let selected_genre = genre_filter_for_timer.borrow().clone();
            refresh_genre_filter(
                &genre_picker_for_timer,
                &games_snapshot,
                &selected_genre,
                &genre_picker_updating_for_timer,
            );
            rebuild_grid(
                &game_grid_for_catalog,
                &games_for_timer,
                &installed_for_timer,
                &detail_for_catalog,
                &stack_for_catalog,
                &download_dir_for_timer,
                &preferences_for_catalog,
                &downloads_for_catalog,
                &download_tx_for_catalog,
                &downloads_host_for_catalog,
                &detail_updates_for_catalog,
                &query_for_catalog.borrow(),
                &filter_for_catalog.borrow(),
                &page_for_catalog,
                &page_label_for_catalog,
                &prev_for_catalog,
                &next_for_catalog,
            );
            metadata_ui_dirty = false;
            last_metadata_ui_refresh = Instant::now();
        }
        while let Ok(result) = catalog_update_rx.try_recv() {
            catalog_status_for_timer.set_text(&result.message);
            if !result.added.is_empty() {
                let mut all_games = games_for_timer.borrow_mut();
                for refreshed in result.added {
                    if let Some(existing) =
                        all_games.iter_mut().find(|game| game.id == refreshed.id)
                    {
                        *existing = refreshed;
                    } else {
                        all_games.push(refreshed);
                    }
                }
                all_games.sort_by(|left, right| {
                    right
                        .seeders
                        .cmp(&left.seeders)
                        .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
                });
                drop(all_games);
                rebuild_grid(
                    &game_grid_for_catalog,
                    &games_for_timer,
                    &installed_for_timer,
                    &detail_for_catalog,
                    &stack_for_catalog,
                    &download_dir_for_timer,
                    &preferences_for_catalog,
                    &downloads_for_catalog,
                    &download_tx_for_catalog,
                    &downloads_host_for_catalog,
                    &detail_updates_for_catalog,
                    &query_for_catalog.borrow(),
                    &filter_for_catalog.borrow(),
                    &page_for_catalog,
                    &page_label_for_catalog,
                    &prev_for_catalog,
                    &next_for_catalog,
                );
            }
        }
        while let Ok(event) = download_rx.try_recv() {
            match event {
                DownloadEvent::Progress {
                    id,
                    gid,
                    status,
                    percent,
                    detail,
                } => {
                    if let Some(item) = downloads.borrow_mut().iter_mut().find(|item| item.id == id)
                    {
                        item.gid = gid;
                        item.status = status;
                        item.percent = percent;
                        item.detail = detail;
                        changed = true;
                    }
                }
                DownloadEvent::Finished {
                    id,
                    success,
                    cancelled,
                    detail,
                    installed: new_game,
                } => {
                    if let Some(item) = downloads.borrow_mut().iter_mut().find(|item| item.id == id)
                    {
                        item.percent = if success { 100.0 } else { item.percent };
                        item.status = if cancelled {
                            "Dibatalkan"
                        } else if success {
                            "Selesai"
                        } else {
                            "Gagal"
                        }
                        .to_owned();
                        item.detail = detail;
                        changed = true;
                    }
                    if let Some(new_game) = new_game {
                        let mut library = installed_for_timer.borrow_mut();
                        if !library
                            .iter()
                            .any(|entry| entry.name.eq_ignore_ascii_case(&new_game.name))
                        {
                            library.push(new_game);
                        }
                        drop(library);
                        rebuild_library_shelf(
                            &library_host_for_timer,
                            &installed_for_timer,
                            &games_for_timer,
                            &parent_for_library_timer,
                            &library_csv_for_timer,
                            &library_count_for_timer,
                        );
                        library_count_for_timer.set_text(&format!(
                            "{} game terpasang",
                            installed_for_timer.borrow().len()
                        ));
                    }
                }
            }
        }
        if changed {
            rebuild_download_rows(
                &downloads_host_for_timer,
                &downloads_for_timer,
                &download_dir_for_timer,
                &library_csv_for_timer,
                &download_tx_for_timer,
            );
        }
        glib::ControlFlow::Continue
    });

    let window_for_layout = window.clone();
    let header_for_layout = header.clone();
    let header_spacer_for_layout = header_spacer.clone();
    let sidebar_for_layout = sidebar.clone();
    let search_for_layout = search.clone();
    let grid_for_layout = game_grid.clone();
    let library_host_for_layout = library_host.clone();
    let last_compact_layout = Rc::new(Cell::new(None::<bool>));
    let last_compact_layout_for_timer = last_compact_layout.clone();
    let last_sidebar_breakpoint = Rc::new(Cell::new(None::<bool>));
    let last_sidebar_breakpoint_for_timer = last_sidebar_breakpoint.clone();
    let sidebar_collapsed_for_timer = sidebar_collapsed.clone();
    glib::timeout_add_local(Duration::from_millis(250), move || {
        let width = window_for_layout.width();
        if width > 0 {
            let compact = width < 960;
            if last_compact_layout_for_timer.get() != Some(compact) {
                header_for_layout.set_orientation(if compact {
                    gtk::Orientation::Vertical
                } else {
                    gtk::Orientation::Horizontal
                });
                header_spacer_for_layout.set_visible(!compact);
                sidebar_for_layout.set_width_request(92);
                search_for_layout.set_max_width_chars(if compact { 80 } else { 48 });
                last_compact_layout_for_timer.set(Some(compact));
            }
            let columns = if width >= 1180 {
                4
            } else if width >= 820 {
                3
            } else {
                2
            };
            grid_for_layout.set_min_children_per_line(columns);
            grid_for_layout.set_max_children_per_line(columns);
            if let Some(child) = library_host_for_layout.first_child()
                && let Ok(grid) = child.downcast::<gtk::FlowBox>()
            {
                grid.set_min_children_per_line(columns);
                grid.set_max_children_per_line(columns);
            }
            let narrow = width < 820;
            if last_sidebar_breakpoint_for_timer.get() != Some(narrow) {
                sidebar_collapsed_for_timer.set(narrow);
                sidebar_for_layout.set_visible(!narrow);
                last_sidebar_breakpoint_for_timer.set(Some(narrow));
            }
        }
        glib::ControlFlow::Continue
    });

    window.maximize();
    window.present();
}

fn build_sidebar() -> gtk::Box {
    let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 8);
    sidebar.set_width_request(92);
    sidebar.add_css_class("sidebar");
    let mark = gtk::Image::from_icon_name("gamenuxs");
    let mark_bytes = glib::Bytes::from_static(include_bytes!("../assets/gamenuxs-mark.png"));
    if let Ok(texture) = gtk::gdk::Texture::from_bytes(&mark_bytes) {
        mark.set_paintable(Some(&texture));
    }
    mark.set_pixel_size(40);
    mark.add_css_class("brand-mark");
    sidebar.append(&mark);
    for (page, icon, label) in [
        ("discover", "go-home-symbolic", "Beranda"),
        ("library", "view-grid-symbolic", "Library"),
        ("downloads", "folder-download-symbolic", "Unduhan"),
        ("settings", "emblem-system-symbolic", "Setelan"),
    ] {
        if page == "settings" {
            let spacer = gtk::Box::new(gtk::Orientation::Vertical, 0);
            spacer.set_vexpand(true);
            sidebar.append(&spacer);
        }
        let button = nav_button(icon, label, page == "discover");
        button.set_widget_name(page);
        sidebar.append(&button);
    }
    sidebar
}

fn bind_nav(sidebar: &gtk::Box, stack: &gtk::Stack) {
    let mut child = sidebar.first_child();
    while let Some(widget) = child {
        let next = widget.next_sibling();
        if let Ok(button) = widget.clone().downcast::<gtk::Button>() {
            let page = button.widget_name().to_string();
            if ["discover", "library", "downloads", "settings"].contains(&page.as_str()) {
                let stack = stack.clone();
                let sidebar = sidebar.clone();
                let active_button = button.clone();
                button.connect_clicked(move |_| {
                    stack.set_visible_child_name(&page);
                    let mut child = sidebar.first_child();
                    while let Some(widget) = child {
                        let next = widget.next_sibling();
                        if let Ok(nav) = widget.clone().downcast::<gtk::Button>() {
                            nav.remove_css_class("nav-active");
                        }
                        child = next;
                    }
                    active_button.add_css_class("nav-active");
                });
            }
        }
        child = next;
    }
}

#[allow(clippy::too_many_arguments)] // The GTK page is wired to shared application state.
fn build_discover_page(
    games: &Rc<RefCell<Vec<Game>>>,
    installed: &Rc<RefCell<Vec<InstalledGame>>>,
    detail_host: &gtk::Box,
    stack: &gtk::Stack,
    download_dir: &Path,
    preferences: &Rc<RefCell<AppPreferences>>,
    downloads: &Rc<RefCell<Vec<DownloadItem>>>,
    download_tx: &mpsc::Sender<DownloadEvent>,
    downloads_host: &gtk::Box,
    detail_updates: &mpsc::Sender<Game>,
) -> DiscoverPage {
    let page = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_vexpand(true);
    scroll.set_max_content_height(520);
    scroll.set_propagate_natural_height(true);

    let body = gtk::Box::new(gtk::Orientation::Vertical, 22);
    body.add_css_class("page-content");

    if !games.borrow().is_empty() {
        body.append(&build_hero_carousel(games));
    }

    let intro = gtk::Box::new(gtk::Orientation::Vertical, 3);
    intro.append(&title_label("Jelajahi game", "section-title"));
    let catalog_status = title_label(
        &format!("{} game tersedia", games.borrow().len()),
        "section-subtitle",
    );
    intro.append(&catalog_status);
    body.append(&intro);

    let filter_row = gtk::Box::new(gtk::Orientation::Horizontal, 9);
    let filter_state = Rc::new(RefCell::new("all".to_owned()));
    let genre_filter = Rc::new(RefCell::new(String::new()));
    let tags = available_tags(&games.borrow());
    let mut genre_choices = vec!["Semua genre/tag".to_owned()];
    genre_choices.extend(tags);
    let genre_choice_refs = genre_choices.iter().map(String::as_str).collect::<Vec<_>>();
    let genre_model = gtk::StringList::new(&genre_choice_refs);
    let genre_picker = gtk::DropDown::new(Some(genre_model.clone()), None::<gtk::Expression>);
    genre_picker.add_css_class("tag-picker");
    genre_picker.set_size_request(200, -1);
    genre_picker.set_hexpand(false);
    genre_picker.set_halign(gtk::Align::Start);
    genre_picker.set_factory(Some(&tag_dropdown_factory()));
    genre_picker.set_list_factory(Some(&tag_dropdown_factory()));
    genre_picker.set_selected(0);
    let genre_picker_updating = Rc::new(Cell::new(false));
    let grid = gtk::FlowBox::new();
    grid.set_selection_mode(gtk::SelectionMode::None);
    grid.set_min_children_per_line(1);
    grid.set_max_children_per_line(4);
    grid.set_row_spacing(20);
    grid.set_column_spacing(8);
    grid.set_homogeneous(false);
    grid.set_valign(gtk::Align::Start);

    let query = Rc::new(RefCell::new(String::new()));
    let page_index = Rc::new(RefCell::new(0_usize));
    let page_label = gtk::Label::new(Some("Halaman 1"));
    page_label.add_css_class("muted");
    let prev_page = gtk::Button::with_label("← Sebelumnya");
    prev_page.add_css_class("secondary");
    let next_page = gtk::Button::with_label("Berikutnya →");
    next_page.add_css_class("secondary");

    for (key, label) in [
        ("all", "Semua"),
        ("native", "Native Linux"),
        ("wine", "Wine / Proton"),
    ] {
        let chip = gtk::Button::with_label(label);
        chip.add_css_class("chip");
        if key == "all" {
            chip.add_css_class("chip-active");
        }
        let filter = filter_state.clone();
        let games = games.clone();
        let installed = installed.clone();
        let detail_host = detail_host.clone();
        let stack = stack.clone();
        let download_dir = download_dir.to_path_buf();
        let preferences = preferences.clone();
        let downloads = downloads.clone();
        let sender = download_tx.clone();
        let downloads_host = downloads_host.clone();
        let detail_updates = detail_updates.clone();
        let grid_for_chip = grid.clone();
        let query_for_chip = query.clone();
        let page_for_chip = page_index.clone();
        let label_for_chip = page_label.clone();
        let prev_for_chip = prev_page.clone();
        let next_for_chip = next_page.clone();
        chip.connect_clicked(move |button| {
            let selected_tag = filter
                .borrow()
                .split('|')
                .nth(1)
                .unwrap_or_default()
                .to_owned();
            *filter.borrow_mut() = if selected_tag.is_empty() {
                key.to_owned()
            } else {
                format!("{key}|{selected_tag}")
            };
            *page_for_chip.borrow_mut() = 0;
            let mut sib = filter_row_child(button);
            while let Some(widget) = sib {
                if let Ok(other) = widget.clone().downcast::<gtk::Button>() {
                    other.remove_css_class("chip-active");
                }
                sib = widget.next_sibling();
            }
            button.add_css_class("chip-active");
            rebuild_grid(
                &grid_for_chip,
                &games,
                &installed,
                &detail_host,
                &stack,
                &download_dir,
                &preferences,
                &downloads,
                &sender,
                &downloads_host,
                &detail_updates,
                &query_for_chip.borrow(),
                &filter.borrow(),
                &page_for_chip,
                &label_for_chip,
                &prev_for_chip,
                &next_for_chip,
            );
        });
        filter_row.append(&chip);
    }
    filter_row.append(&genre_picker);
    let tag_state_for_picker = genre_filter.clone();
    let platform_for_picker = filter_state.clone();
    let games_for_picker = games.clone();
    let installed_for_picker = installed.clone();
    let detail_for_picker = detail_host.clone();
    let stack_for_picker = stack.clone();
    let dir_for_picker = download_dir.to_path_buf();
    let preferences_for_picker = preferences.clone();
    let downloads_for_picker = downloads.clone();
    let sender_for_picker = download_tx.clone();
    let host_for_picker = downloads_host.clone();
    let updates_for_picker = detail_updates.clone();
    let grid_for_picker = grid.clone();
    let query_for_picker = query.clone();
    let page_for_picker = page_index.clone();
    let label_for_picker = page_label.clone();
    let prev_for_picker = prev_page.clone();
    let next_for_picker = next_page.clone();
    let picker_updating_for_picker = genre_picker_updating.clone();
    genre_picker.connect_selected_notify(move |picker| {
        if picker_updating_for_picker.get() {
            return;
        }
        let selected = picker
            .selected_item()
            .and_then(|item| item.downcast::<gtk::StringObject>().ok())
            .map(|item| item.string().to_string())
            .unwrap_or_default();
        let tag = if selected == "Semua genre/tag" {
            String::new()
        } else {
            selected
        };
        *tag_state_for_picker.borrow_mut() = tag.clone();
        let platform = platform_for_picker
            .borrow()
            .split('|')
            .next()
            .unwrap_or("all")
            .to_owned();
        *platform_for_picker.borrow_mut() = if tag.is_empty() {
            platform
        } else {
            format!("{platform}|{tag}")
        };
        *page_for_picker.borrow_mut() = 0;
        rebuild_grid(
            &grid_for_picker,
            &games_for_picker,
            &installed_for_picker,
            &detail_for_picker,
            &stack_for_picker,
            &dir_for_picker,
            &preferences_for_picker,
            &downloads_for_picker,
            &sender_for_picker,
            &host_for_picker,
            &updates_for_picker,
            &query_for_picker.borrow(),
            &platform_for_picker.borrow(),
            &page_for_picker,
            &label_for_picker,
            &prev_for_picker,
            &next_for_picker,
        );
    });
    body.append(&filter_row);
    body.append(&grid);

    let pagination = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    pagination.set_halign(gtk::Align::Center);
    pagination.append(&prev_page);
    pagination.append(&page_label);
    pagination.append(&next_page);
    body.append(&pagination);

    let page_for_prev = page_index.clone();
    let grid_for_prev = grid.clone();
    let games_for_prev = games.clone();
    let installed_for_prev = installed.clone();
    let detail_for_prev = detail_host.clone();
    let stack_for_prev = stack.clone();
    let dir_for_prev = download_dir.to_path_buf();
    let preferences_for_prev = preferences.clone();
    let downloads_for_prev = downloads.clone();
    let tx_for_prev = download_tx.clone();
    let host_for_prev = downloads_host.clone();
    let updates_for_prev = detail_updates.clone();
    let query_for_prev = query.clone();
    let filter_for_prev = filter_state.clone();
    let label_for_prev = page_label.clone();
    let prev_for_prev = prev_page.clone();
    let next_for_prev = next_page.clone();
    prev_page.connect_clicked(move |_| {
        let mut index = page_for_prev.borrow_mut();
        if *index > 0 {
            *index -= 1;
        }
        drop(index);
        rebuild_grid(
            &grid_for_prev,
            &games_for_prev,
            &installed_for_prev,
            &detail_for_prev,
            &stack_for_prev,
            &dir_for_prev,
            &preferences_for_prev,
            &downloads_for_prev,
            &tx_for_prev,
            &host_for_prev,
            &updates_for_prev,
            &query_for_prev.borrow(),
            &filter_for_prev.borrow(),
            &page_for_prev,
            &label_for_prev,
            &prev_for_prev,
            &next_for_prev,
        );
    });

    let page_for_next = page_index.clone();
    let grid_for_next = grid.clone();
    let games_for_next = games.clone();
    let installed_for_next = installed.clone();
    let detail_for_next = detail_host.clone();
    let stack_for_next = stack.clone();
    let dir_for_next = download_dir.to_path_buf();
    let preferences_for_next = preferences.clone();
    let downloads_for_next = downloads.clone();
    let tx_for_next = download_tx.clone();
    let host_for_next = downloads_host.clone();
    let updates_for_next = detail_updates.clone();
    let query_for_next = query.clone();
    let filter_for_next = filter_state.clone();
    let label_for_next = page_label.clone();
    let prev_for_next = prev_page.clone();
    let next_for_next = next_page.clone();
    next_page.connect_clicked(move |_| {
        *page_for_next.borrow_mut() += 1;
        rebuild_grid(
            &grid_for_next,
            &games_for_next,
            &installed_for_next,
            &detail_for_next,
            &stack_for_next,
            &dir_for_next,
            &preferences_for_next,
            &downloads_for_next,
            &tx_for_next,
            &host_for_next,
            &updates_for_next,
            &query_for_next.borrow(),
            &filter_for_next.borrow(),
            &page_for_next,
            &label_for_next,
            &prev_for_next,
            &next_for_next,
        );
    });

    scroll.set_child(Some(&body));
    page.append(&scroll);
    rebuild_grid(
        &grid,
        games,
        installed,
        detail_host,
        stack,
        download_dir,
        preferences,
        downloads,
        download_tx,
        downloads_host,
        detail_updates,
        "",
        "all",
        &page_index,
        &page_label,
        &prev_page,
        &next_page,
    );
    DiscoverPage {
        widget: page.upcast(),
        grid,
        filter_state,
        query,
        page_index,
        page_label,
        prev_page,
        next_page,
        catalog_status,
        genre_picker,
        genre_filter,
        genre_picker_updating,
    }
}

fn filter_row_child(button: &gtk::Button) -> Option<gtk::Widget> {
    button.parent().and_then(|parent| parent.first_child())
}

fn available_tags(games: &[Game]) -> Vec<String> {
    let mut tags = games
        .iter()
        .flat_map(|game| game.tags.split([',', ';', '|']))
        .map(str::trim)
        .filter(|tag| catalog::is_display_safe_tag(tag))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    tags.sort_by_key(|tag| tag.to_lowercase());
    tags.dedup_by(|left, right| left.eq_ignore_ascii_case(right));
    tags
}

fn tag_dropdown_factory() -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let label = gtk::Label::new(None);
        label.set_xalign(0.0);
        label.set_width_chars(24);
        label.set_max_width_chars(24);
        label.set_single_line_mode(true);
        label.set_wrap(false);
        label.set_ellipsize(pango::EllipsizeMode::End);
        item.set_child(Some(&label));
    });
    factory.connect_bind(|_, object| {
        let Some(item) = object.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let Some(model_item) = item
            .item()
            .and_then(|item| item.downcast::<gtk::StringObject>().ok())
        else {
            return;
        };
        let Some(label) = item
            .child()
            .and_then(|child| child.downcast::<gtk::Label>().ok())
        else {
            return;
        };
        let value = model_item.string();
        label.set_text(value.as_str());
        label.set_tooltip_text(Some(value.as_str()));
    });
    factory
}

fn refresh_genre_filter(
    picker: &gtk::DropDown,
    games: &[Game],
    selected: &str,
    updating: &Rc<Cell<bool>>,
) {
    let tags = available_tags(games);
    let mut choices = vec!["Semua genre/tag".to_owned()];
    choices.extend(tags.iter().cloned());
    let references = choices.iter().map(String::as_str).collect::<Vec<_>>();
    let model = gtk::StringList::new(&references);
    updating.set(true);
    picker.set_model(Some(&model));
    let index = tags
        .iter()
        .position(|tag| tag.eq_ignore_ascii_case(selected))
        .map(|index| index + 1)
        .unwrap_or(0);
    picker.set_selected(index as u32);
    updating.set(false);
}

#[allow(clippy::too_many_arguments)] // GTK callbacks pass the current page's shared state.
fn rebuild_grid(
    grid: &gtk::FlowBox,
    games: &Rc<RefCell<Vec<Game>>>,
    installed: &Rc<RefCell<Vec<InstalledGame>>>,
    detail_host: &gtk::Box,
    stack: &gtk::Stack,
    download_dir: &Path,
    preferences: &Rc<RefCell<AppPreferences>>,
    downloads: &Rc<RefCell<Vec<DownloadItem>>>,
    sender: &mpsc::Sender<DownloadEvent>,
    downloads_host: &gtk::Box,
    detail_updates: &mpsc::Sender<Game>,
    query: &str,
    filter: &str,
    page_index: &Rc<RefCell<usize>>,
    page_label: &gtk::Label,
    prev_page: &gtk::Button,
    next_page: &gtk::Button,
) {
    while let Some(child) = grid.first_child() {
        grid.remove(&child);
    }

    let q = query.trim().to_lowercase();
    let mut filter_parts = filter.splitn(2, '|');
    let platform_filter = filter_parts.next().unwrap_or("all");
    let genre_filter = filter_parts.next().unwrap_or_default();
    let game_snapshot = games.borrow().clone();
    let filtered: Vec<&Game> = game_snapshot
        .iter()
        .filter(|game| {
            let text_match = q.is_empty()
                || game.name.to_lowercase().contains(&q)
                || game.summary.to_lowercase().contains(&q)
                || game.tags.to_lowercase().contains(&q);
            let platform_match = match platform_filter {
                "native" => game.platform.eq_ignore_ascii_case("native"),
                "wine" => game.platform.eq_ignore_ascii_case("wine"),
                _ => true,
            };
            let genre_match = genre_filter.is_empty()
                || game
                    .tags
                    .split([',', ';', '|'])
                    .any(|tag| tag.trim().eq_ignore_ascii_case(genre_filter));
            text_match && platform_match && genre_match
        })
        .collect();

    if filtered.is_empty() {
        let empty = gtk::Box::new(gtk::Orientation::Vertical, 7);
        empty.add_css_class("empty-state");
        empty.append(&title_label("Tidak ada game yang cocok", "section-title"));
        empty.append(&title_label(
            "Coba kata kunci lain atau ubah filter platform.",
            "section-subtitle",
        ));
        grid.insert(&empty, -1);
        page_label.set_text("");
        prev_page.set_sensitive(false);
        next_page.set_sensitive(false);
        return;
    }

    const PAGE_SIZE: usize = 36;
    let pages = filtered.len().div_ceil(PAGE_SIZE);
    if *page_index.borrow() >= pages {
        *page_index.borrow_mut() = pages.saturating_sub(1);
    }
    let current = *page_index.borrow();
    let start = current * PAGE_SIZE;
    let end = (start + PAGE_SIZE).min(filtered.len());
    page_label.set_text(&format!("Halaman {} dari {}", current + 1, pages));
    prev_page.set_sensitive(current > 0);
    next_page.set_sensitive(current + 1 < pages);

    let visible_games = filtered
        .into_iter()
        .skip(start)
        .take(end - start)
        .cloned()
        .collect::<Vec<_>>();
    live_catalog::prefetch_metadata(visible_games.clone(), detail_updates.clone());
    for game in visible_games {
        let card = game_card(&game);
        let game = game.clone();
        let detail_host = detail_host.clone();
        let stack = stack.clone();
        let installed = installed.clone();
        let download_dir = download_dir.to_path_buf();
        let preferences = preferences.clone();
        let downloads = downloads.clone();
        let sender = sender.clone();
        let downloads_host = downloads_host.clone();
        let detail_updates = detail_updates.clone();
        card.connect_clicked(move |_| {
            show_game_detail(
                &game,
                &detail_host,
                &stack,
                &installed,
                &download_dir,
                &preferences,
                &downloads,
                &sender,
                &downloads_host,
                &detail_updates,
            );
        });
        grid.insert(&card, -1);
    }
}

fn build_hero_carousel(games: &Rc<RefCell<Vec<Game>>>) -> gtk::Widget {
    let games = Rc::new(games.borrow().iter().take(20).cloned().collect::<Vec<_>>());
    let carousel = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let hero_host = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let start = if games.is_empty() {
        0
    } else {
        (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos() as usize)
            % games.len()
    };
    let current_index = Rc::new(Cell::new(start));
    render_hero_carousel(&hero_host, &games, current_index.get());
    carousel.append(&hero_host);

    let controls = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    controls.set_halign(gtk::Align::End);
    let previous = gtk::Button::with_label("‹");
    previous.add_css_class("carousel-control");
    previous.set_tooltip_text(Some("Pilihan sebelumnya"));
    let next = gtk::Button::with_label("›");
    next.add_css_class("carousel-control");
    next.set_tooltip_text(Some("Pilihan berikutnya"));

    let previous_host = hero_host.clone();
    let previous_games = games.clone();
    let previous_index = current_index.clone();
    previous.connect_clicked(move |_| {
        let len = previous_games.len();
        if len == 0 {
            return;
        }
        let index = (previous_index.get() + len - 1) % len;
        previous_index.set(index);
        render_hero_carousel(&previous_host, &previous_games, index);
    });

    let next_host = hero_host.clone();
    let next_games = games.clone();
    let next_index = current_index;
    next.connect_clicked(move |_| {
        let len = next_games.len();
        if len == 0 {
            return;
        }
        let index = (next_index.get() + 1) % len;
        next_index.set(index);
        render_hero_carousel(&next_host, &next_games, index);
    });

    controls.append(&previous);
    controls.append(&next);
    carousel.append(&controls);
    carousel.upcast()
}

fn render_hero_carousel(host: &gtk::Box, games: &[Game], index: usize) {
    while let Some(child) = host.first_child() {
        host.remove(&child);
    }
    if let Some(game) = games.get(index) {
        host.append(&build_hero(game));
    }
}

fn stretch(widget: &gtk::Widget) {
    widget.set_halign(gtk::Align::Fill);
    widget.set_valign(gtk::Align::Fill);
    widget.set_hexpand(true);
    let mut child = widget.first_child();
    while let Some(next) = child {
        stretch(&next);
        child = next.next_sibling();
    }
}

/// Gambar selebar wadah dengan tinggi tetap (dipotong, bukan digepengkan).
fn banner(art: gtk::Widget, height: i32) -> gtk::Overlay {
    let overlay = gtk::Overlay::new();
    let base = gtk::Box::new(gtk::Orientation::Vertical, 0);
    base.set_size_request(-1, height);
    overlay.set_child(Some(&base));
    stretch(&art);
    overlay.add_overlay(&art);
    overlay.set_overflow(gtk::Overflow::Hidden);
    overlay.set_hexpand(true);
    overlay
}

fn build_hero(game: &Game) -> gtk::Widget {
    let hero = banner(landscape_picture(game, 320, 300), 300);
    hero.add_css_class("hero");
    let text = gtk::Box::new(gtk::Orientation::Vertical, 6);
    text.add_css_class("hero-shade");
    text.set_valign(gtk::Align::End);
    let name = title_label(&game.name, "hero-title");
    name.set_wrap(true);
    name.set_wrap_mode(pango::WrapMode::WordChar);
    name.set_lines(2);
    name.set_ellipsize(pango::EllipsizeMode::End);
    text.append(&name);
    text.append(&title_label(game.platform_label(), "hero-copy"));
    hero.add_overlay(&text);
    hero.upcast()
}

fn game_card(game: &Game) -> gtk::Button {
    let button = gtk::Button::new();
    button.add_css_class("game-card");
    button.set_widget_name(&format!("game-{}", game.id));
    button.set_hexpand(true);
    button.set_valign(gtk::Align::Start);
    let card = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let picture = banner(landscape_picture(game, 168, 124), 124);
    picture.add_css_class("poster");
    card.append(&picture);
    let title = title_label(&game.name, "game-title");
    title.set_ellipsize(pango::EllipsizeMode::End);
    title.set_max_width_chars(20);
    card.append(&title);
    card.append(&title_label(game.platform_label(), "muted"));
    button.set_child(Some(&card));
    button
}

fn landscape_picture(game: &Game, width: i32, height: i32) -> gtk::Widget {
    if let Some(preview) = game.previews.first() {
        return remote_poster_picture(game.id, &game.name, preview, width, height);
    }
    let cover = game
        .cover
        .replace("library_600x900.jpg", "library_hero.jpg");
    if cover != game.cover && cover.starts_with("https://") {
        return remote_poster_picture(game.id, &game.name, &cover, width, height);
    }
    poster_picture(game, width, height)
}

fn poster_picture(game: &Game, width: i32, height: i32) -> gtk::Widget {
    let path = if !game.cover_local.is_empty() && Path::new(&game.cover_local).is_file() {
        Some(game.cover_local.as_str())
    } else if game.cover.starts_with("file://") {
        Some(game.cover.trim_start_matches("file://"))
    } else {
        None
    };

    if let Some(path) = path {
        return fixed_poster_picture(path, width, height);
    }
    if game.cover.trim().is_empty() || is_placeholder_cover_url(&game.cover) {
        return remote_poster_picture(
            game.id,
            &game.name,
            &game_art_lookup_key(&game.name),
            width,
            height,
        );
    }
    if game.cover.starts_with("https://") || game.cover.starts_with("http://") {
        return remote_poster_picture(game.id, &game.name, &game.cover, width, height);
    }
    poster_fallback(&game.name, width, height)
}

fn is_placeholder_cover_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("fitgirl-repacks.site")
        && ["/fakes.jpg", "/fakes2.jpg"].iter().any(|suffix| {
            lower
                .split(['?', '#'])
                .next()
                .unwrap_or_default()
                .ends_with(suffix)
        })
}

fn game_art_lookup_key(name: &str) -> String {
    format!("game-art://{}|{}", poster_search_title(name), name)
}

fn poster_search_title(name: &str) -> String {
    let without_repack = name.split("[FitGirl").next().unwrap_or(name).trim();
    without_repack
        .find(" (")
        .map(|end| without_repack[..end].trim().to_owned())
        .unwrap_or_else(|| without_repack.to_owned())
}

type PosterResult = Result<(std::path::PathBuf, String), String>;
type PosterWaiters = HashMap<std::path::PathBuf, Vec<mpsc::Sender<PosterResult>>>;

struct PosterJob {
    url: String,
    cache_key_url: String,
    path: std::path::PathBuf,
    game_name: String,
}

static POSTER_QUEUE: OnceLock<mpsc::SyncSender<PosterJob>> = OnceLock::new();
static POSTER_WAITERS: OnceLock<Mutex<PosterWaiters>> = OnceLock::new();
static GAME_ART_LAST_REQUEST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

fn remote_poster_picture(
    game_id: i64,
    name: &str,
    url: &str,
    width: i32,
    height: i32,
) -> gtk::Widget {
    let stack = gtk::Stack::new();
    stack.set_size_request(width, height);
    stack.set_halign(gtk::Align::Start);
    stack.set_valign(gtk::Align::Start);
    stack.set_hexpand(false);
    stack.set_vexpand(false);

    let fallback = poster_fallback(name, width, height);
    stack.add_named(&fallback, Some("fallback"));

    let picture = gtk::Picture::new();
    picture.add_css_class("poster");
    picture.set_size_request(width, height);
    picture.set_content_fit(gtk::ContentFit::Cover);
    picture.set_can_shrink(true);
    picture.set_halign(gtk::Align::Start);
    picture.set_valign(gtk::Align::Start);
    picture.set_hexpand(false);
    picture.set_vexpand(false);
    stack.add_named(&picture, Some("image"));
    stack.set_visible_child_name("fallback");

    let image_url = optimized_art_url(url);
    let Some(path) = poster_cache_path(url) else {
        return stack.upcast();
    };
    if cached_poster_is_usable(&path) {
        if set_cached_poster(&picture, &stack, &path) {
            if let Ok(source_url) = std::fs::read_to_string(poster_source_path(&path)) {
                let _ = persist_cover_url(game_id, source_url.trim());
            }
            return stack.upcast();
        }
        let _ = std::fs::remove_file(&path);
    }
    if poster_failure_is_recent(&path) {
        return stack.upcast();
    }

    let receiver = request_poster(&image_url, path, name, url);
    let weak_picture = picture.downgrade();
    let weak_stack = stack.downgrade();
    glib::timeout_add_local(Duration::from_millis(180), move || {
        match receiver.try_recv() {
            Ok(Ok((path, source_url))) => {
                if let (Some(picture), Some(stack)) = (weak_picture.upgrade(), weak_stack.upgrade())
                {
                    set_cached_poster(&picture, &stack, &path);
                }
                let _ = persist_cover_url(game_id, &source_url);
                glib::ControlFlow::Break
            }
            Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
            Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
        }
    });
    stack.upcast()
}

fn set_cached_poster(picture: &gtk::Picture, stack: &gtk::Stack, path: &std::path::Path) -> bool {
    let Ok(texture) = gtk::gdk::Texture::from_file(&gio::File::for_path(path)) else {
        return false;
    };
    picture.set_paintable(Some(&texture));
    stack.set_visible_child_name("image");
    true
}

fn poster_cache_path(url: &str) -> Option<std::path::PathBuf> {
    let data_root = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/share")))?;
    Some(poster_path_for_root(
        &data_root.join("gamenuxs/images"),
        url,
    ))
}

fn legacy_poster_cache_path(url: &str) -> Option<std::path::PathBuf> {
    let cache_root = std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".cache")))?;
    Some(poster_path_for_root(
        &cache_root.join("gamenuxs/posters"),
        url,
    ))
}

fn poster_path_for_root(root: &Path, url: &str) -> std::path::PathBuf {
    let hash = url
        .as_bytes()
        .iter()
        .fold(0xcbf29ce484222325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        });
    root.join(format!("{hash:016x}.img"))
}

fn cached_poster_is_usable(path: &std::path::Path) -> bool {
    std::fs::metadata(path)
        .map(|metadata| {
            metadata.is_file() && metadata.len() > 0 && metadata.len() <= 10 * 1024 * 1024
        })
        .unwrap_or(false)
}

fn request_poster(
    url: &str,
    path: std::path::PathBuf,
    game_name: &str,
    cache_key_url: &str,
) -> mpsc::Receiver<PosterResult> {
    let (sender, receiver) = mpsc::channel();
    let waiters = POSTER_WAITERS.get_or_init(|| Mutex::new(HashMap::new()));
    let should_enqueue = {
        let mut waiters = waiters
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(list) = waiters.get_mut(&path) {
            list.push(sender);
            false
        } else {
            waiters.insert(path.clone(), vec![sender]);
            true
        }
    };

    if should_enqueue {
        let queue = poster_download_queue();
        if queue
            .try_send(PosterJob {
                url: url.to_owned(),
                cache_key_url: cache_key_url.to_owned(),
                path: path.clone(),
                game_name: game_name.to_owned(),
            })
            .is_err()
        {
            finish_poster_job(&path, Err("Antrean gambar sampul penuh.".to_owned()));
        }
    }
    receiver
}

fn poster_download_queue() -> &'static mpsc::SyncSender<PosterJob> {
    POSTER_QUEUE.get_or_init(|| {
        let (sender, receiver) = mpsc::sync_channel::<PosterJob>(48);
        let receiver = Arc::new(Mutex::new(receiver));
        for _ in 0..3 {
            let receiver = Arc::clone(&receiver);
            thread::spawn(move || {
                let client = reqwest::blocking::Client::builder()
                    .timeout(Duration::from_secs(18))
                    .user_agent("Gamenuxs/0.1 poster-cache")
                    .build()
                    .ok();
                loop {
                    let job = {
                        let receiver = receiver
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        receiver.recv()
                    };
                    let Ok(job) = job else { break };
                    let result = client
                        .as_ref()
                        .ok_or_else(|| "Tidak bisa menyiapkan pemuat gambar.".to_owned())
                        .and_then(|client| fetch_poster(client, &job));
                    if result.is_ok() {
                        let _ = std::fs::remove_file(poster_failure_path(&job.path));
                    } else {
                        let _ = std::fs::write(poster_failure_path(&job.path), b"failed");
                    }
                    finish_poster_job(&job.path, result);
                }
            });
        }
        sender
    })
}

fn fetch_poster(client: &reqwest::blocking::Client, job: &PosterJob) -> PosterResult {
    if !cached_poster_is_usable(&job.path)
        && let Some(legacy_path) = legacy_poster_cache_path(&job.cache_key_url)
        && cached_poster_is_usable(&legacy_path)
    {
        if let Some(parent) = job.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::copy(&legacy_path, &job.path).is_ok() {
            let legacy_source = poster_source_path(&legacy_path);
            let source_url = std::fs::read_to_string(&legacy_source)
                .unwrap_or_else(|_| job.cache_key_url.clone());
            let _ = std::fs::write(poster_source_path(&job.path), &source_url);
            let _ = catalog::persist_local_image(&job.cache_key_url, &job.path);
            return Ok((job.path.clone(), source_url));
        }
    }

    let image_url = if let Some(query) = job.url.strip_prefix("game-art://") {
        let (title, source_name) = query.split_once('|').unwrap_or((query, query));
        resolve_game_art(client, title, source_name)?
    } else {
        job.url.clone()
    };
    let (bytes, stored_url) = match download_image(client, &image_url) {
        Ok(bytes) => (bytes, image_url),
        Err(primary_error) if !job.url.starts_with("game-art://") => {
            let title = poster_search_title(&job.game_name);
            let fallback = resolve_game_art(client, &title, &job.game_name)
                .map_err(|error| format!("{primary_error}; sampul alternatif: {error}"))?;
            if fallback == image_url {
                return Err(primary_error);
            }
            let bytes = download_image(client, &fallback)
                .map_err(|error| format!("{primary_error}; sampul alternatif gagal: {error}"))?;
            (bytes, fallback)
        }
        Err(error) => return Err(error),
    };
    let parent = job
        .path
        .parent()
        .ok_or_else(|| "Folder cache gambar tidak valid.".to_owned())?;
    std::fs::create_dir_all(parent)
        .map_err(|error| format!("Tidak bisa menyiapkan cache gambar: {error}"))?;
    let temporary = job
        .path
        .with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&temporary, &bytes)
        .map_err(|error| format!("Tidak bisa menyimpan cache gambar: {error}"))?;
    std::fs::rename(&temporary, &job.path)
        .map_err(|error| format!("Tidak bisa memasang gambar ke cache: {error}"))?;
    std::fs::write(poster_source_path(&job.path), &stored_url)
        .map_err(|error| format!("Tidak bisa menyimpan alamat sumber gambar: {error}"))?;
    let _ = catalog::persist_local_image(&job.cache_key_url, &job.path);
    Ok((job.path.clone(), stored_url))
}

fn optimized_art_url(url: &str) -> String {
    url.replace(".1920x1080.jpg", ".600x338.jpg")
        .replace(".1920x1080.jpeg", ".600x338.jpeg")
        .replace(".1920x1080.png", ".600x338.png")
}

fn download_image(client: &reqwest::blocking::Client, url: &str) -> Result<Vec<u8>, String> {
    let response = client
        .get(url)
        .header(
            reqwest::header::ACCEPT,
            "image/jpeg,image/png,image/webp,image/*;q=0.8,*/*;q=0.5",
        )
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|error| format!("Gagal mengambil gambar: {error}"))?;
    if response
        .content_length()
        .is_some_and(|length| length > 10 * 1024 * 1024)
    {
        return Err("Ukuran gambar terlalu besar.".to_owned());
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if !content_type.starts_with("image/") && !content_type.is_empty() {
        return Err("Sumber tidak mengirim berkas gambar.".to_owned());
    }
    let bytes = response
        .bytes()
        .map_err(|error| format!("Gambar tidak lengkap: {error}"))?;
    if bytes.is_empty() || bytes.len() > 10 * 1024 * 1024 {
        return Err("Ukuran gambar tidak valid.".to_owned());
    }
    Ok(bytes.to_vec())
}

fn resolve_game_art(
    client: &reqwest::blocking::Client,
    title: &str,
    source_name: &str,
) -> Result<String, String> {
    if is_nintendo_emulated_title(source_name) {
        match resolve_nintendo_cover(client, title) {
            Ok(url) => return Ok(url),
            Err(nintendo_error) => {
                return resolve_cheapshark_cover(client, title).map_err(|cheapshark_error| {
                    format!("{nintendo_error}; pencarian Steam: {cheapshark_error}")
                });
            }
        }
    }
    if let Some(app_id) = steam_app_id_from_title(source_name) {
        return Ok(format!(
            "https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/{app_id}/library_hero.jpg"
        ));
    }
    resolve_cheapshark_cover(client, title)
}

fn steam_app_id_from_title(title: &str) -> Option<&str> {
    let lower = title.to_ascii_lowercase();
    let start = lower.find("appid=")? + "appid=".len();
    title[start..]
        .split(|character: char| !character.is_ascii_digit())
        .next()
        .filter(|id| !id.is_empty())
}

fn poster_source_path(path: &std::path::Path) -> std::path::PathBuf {
    path.with_extension("url")
}

fn poster_failure_path(path: &std::path::Path) -> std::path::PathBuf {
    path.with_extension("failed")
}

fn poster_failure_is_recent(path: &std::path::Path) -> bool {
    std::fs::metadata(poster_failure_path(path))
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| std::time::SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age < Duration::from_secs(6 * 60 * 60))
}

fn resolve_cheapshark_cover(
    client: &reqwest::blocking::Client,
    title: &str,
) -> Result<String, String> {
    wait_for_game_art_slot();
    let mut api_url = reqwest::Url::parse("https://www.cheapshark.com/api/1.0/games")
        .map_err(|error| format!("Alamat pencarian sampul tidak valid: {error}"))?;
    api_url
        .query_pairs_mut()
        .append_pair("title", title)
        .append_pair("limit", "10");
    let response = client
        .get(api_url)
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|error| format!("Pencarian sampul game gagal: {error}"))?;
    if response
        .content_length()
        .is_some_and(|length| length > 1024 * 1024)
    {
        return Err("Respons pencarian sampul terlalu besar.".to_owned());
    }
    let bytes = response
        .bytes()
        .map_err(|error| format!("Respons pencarian sampul tidak lengkap: {error}"))?;
    if bytes.len() > 1024 * 1024 {
        return Err("Respons pencarian sampul terlalu besar.".to_owned());
    }
    let entries: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("Respons pencarian sampul tidak valid: {error}"))?;
    let Some(entries) = entries.as_array() else {
        return Err("Penyedia sampul tidak mengembalikan daftar game.".to_owned());
    };
    let wanted_title = normalize_poster_title(title);
    let steam_app_id = entries
        .iter()
        .find(|entry| {
            entry
                .get("external")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|candidate| normalize_poster_title(candidate) == wanted_title)
        })
        .and_then(|entry| entry.get("steamAppID"))
        .and_then(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .or_else(|| value.as_u64().map(|id| id.to_string()))
        })
        .filter(|id| id != "0" && id.chars().all(|character| character.is_ascii_digit()))
        .ok_or_else(|| "Tidak ada sampul Steam yang cocok persis dengan judul ini.".to_owned())?;
    Ok(format!(
        "https://cdn.cloudflare.steamstatic.com/steam/apps/{steam_app_id}/library_600x900.jpg"
    ))
}

fn is_nintendo_emulated_title(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["yuzu", "ryujinx", "suyu", "switch emulator"]
        .iter()
        .any(|marker| lower.contains(marker))
}

fn resolve_nintendo_cover(
    client: &reqwest::blocking::Client,
    title: &str,
) -> Result<String, String> {
    wait_for_game_art_slot();
    let mut search_url =
        reqwest::Url::parse("https://search.nintendo.jp/nintendo_soft_sg/search.json")
            .map_err(|error| format!("Alamat pencarian Nintendo tidak valid: {error}"))?;
    search_url
        .query_pairs_mut()
        .append_pair("q", title)
        .append_pair("limit", "10");
    let response = client
        .get(search_url)
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|error| format!("Pencarian Nintendo gagal: {error}"))?;
    if response
        .content_length()
        .is_some_and(|length| length > 1024 * 1024)
    {
        return Err("Respons pencarian Nintendo terlalu besar.".to_owned());
    }
    let bytes = response
        .bytes()
        .map_err(|error| format!("Respons pencarian Nintendo tidak lengkap: {error}"))?;
    if bytes.len() > 1024 * 1024 {
        return Err("Respons pencarian Nintendo terlalu besar.".to_owned());
    }
    let results: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("Respons pencarian Nintendo tidak valid: {error}"))?;
    let items = results
        .pointer("/result/items")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "Penyedia Nintendo tidak mengembalikan daftar game.".to_owned())?;
    let wanted_title = normalize_poster_title(title);
    let product_url = items
        .iter()
        .find(|entry| {
            entry
                .get("title")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|candidate| normalize_poster_title(candidate) == wanted_title)
        })
        .and_then(|entry| entry.get("url"))
        .and_then(serde_json::Value::as_str)
        .filter(|url| url.starts_with("https://www.nintendo.com/sg/"))
        .ok_or_else(|| "Tidak ada judul Nintendo yang cocok persis.".to_owned())?;

    let response = client
        .get(product_url)
        .header(reqwest::header::ACCEPT, "text/html,application/xhtml+xml")
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|error| format!("Halaman game Nintendo gagal dibuka: {error}"))?;
    if response
        .content_length()
        .is_some_and(|length| length > 4 * 1024 * 1024)
    {
        return Err("Halaman game Nintendo terlalu besar.".to_owned());
    }
    let bytes = response
        .bytes()
        .map_err(|error| format!("Halaman game Nintendo tidak lengkap: {error}"))?;
    if bytes.len() > 4 * 1024 * 1024 {
        return Err("Halaman game Nintendo terlalu besar.".to_owned());
    }
    let html = String::from_utf8_lossy(&bytes);
    open_graph_image_url(&html)
        .filter(|url| url.starts_with("https://www.nintendo.com/"))
        .ok_or_else(|| "Halaman game Nintendo tidak menyediakan gambar sampul.".to_owned())
}

fn open_graph_image_url(html: &str) -> Option<String> {
    for part in html.split('<').skip(1) {
        let tag = part.split('>').next()?;
        let lower_tag = tag.to_ascii_lowercase();
        if !lower_tag.trim_start().starts_with("meta") {
            continue;
        }
        let property = html_attribute(tag, "property");
        if !property.is_some_and(|value| value.eq_ignore_ascii_case("og:image")) {
            continue;
        }
        return html_attribute(tag, "content").map(|value| value.replace("&amp;", "&"));
    }
    None
}

fn html_attribute(tag: &str, attribute: &str) -> Option<String> {
    let lower_tag = tag.to_ascii_lowercase();
    let needle = format!("{attribute}=");
    let value_start = lower_tag.find(&needle)? + needle.len();
    let value = tag[value_start..].trim_start();
    let quote = value.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let end = value[1..].find(quote)? + 1;
    Some(value[1..end].to_owned())
}

fn wait_for_game_art_slot() {
    let last_request = GAME_ART_LAST_REQUEST.get_or_init(|| Mutex::new(None));
    let mut last_request = last_request
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(previous) = *last_request {
        let interval = Duration::from_millis(125);
        let elapsed = previous.elapsed();
        if elapsed < interval {
            thread::sleep(interval - elapsed);
        }
    }
    *last_request = Some(Instant::now());
}

fn normalize_poster_title(title: &str) -> String {
    let mut normalized = String::new();
    for character in title.chars().flat_map(char::to_lowercase) {
        if character == '&' || character == '+' {
            normalized.push_str("and");
        } else if character.is_alphanumeric() {
            normalized.push(character);
        }
    }
    normalized
}

fn finish_poster_job(path: &std::path::Path, result: PosterResult) {
    let Some(waiters) = POSTER_WAITERS.get() else {
        return;
    };
    let listeners = waiters
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(path)
        .unwrap_or_default();
    for listener in listeners {
        let _ = listener.send(result.clone());
    }
}

fn fixed_poster_picture(path: &str, width: i32, height: i32) -> gtk::Widget {
    let picture = gtk::Picture::for_filename(path);
    picture.set_size_request(width, height);
    picture.set_content_fit(gtk::ContentFit::Cover);
    picture.set_can_shrink(true);
    picture.set_halign(gtk::Align::Start);
    picture.set_valign(gtk::Align::Start);
    picture.set_hexpand(false);
    picture.set_vexpand(false);
    picture.upcast()
}

fn poster_fallback(name: &str, width: i32, height: i32) -> gtk::Widget {
    let fallback = gtk::Box::new(gtk::Orientation::Vertical, 12);
    fallback.add_css_class("poster-fallback");
    fallback.set_size_request(width, height);
    fallback.set_valign(gtk::Align::Start);
    fallback.set_halign(gtk::Align::Start);
    fallback.set_hexpand(false);
    fallback.set_vexpand(false);
    let mark = gtk::Label::new(Some("G"));
    mark.add_css_class("fallback-mark");
    mark.set_vexpand(false);
    mark.set_valign(gtk::Align::Center);
    fallback.append(&mark);
    let title = gtk::Label::new(Some(name));
    title.add_css_class("fallback-title");
    title.set_wrap(true);
    title.set_wrap_mode(pango::WrapMode::WordChar);
    title.set_lines(3);
    title.set_xalign(0.0);
    fallback.append(&title);
    fallback.upcast()
}

fn build_library_page(
    parent: &gtk::ApplicationWindow,
    installed: &Rc<RefCell<Vec<InstalledGame>>>,
    games: &Rc<RefCell<Vec<Game>>>,
    library_csv: &Path,
) -> (gtk::Widget, gtk::Box, gtk::Label) {
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_vexpand(true);
    scroll.set_max_content_height(520);
    scroll.set_propagate_natural_height(true);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 14);
    body.add_css_class("page-content");
    body.append(&title_label("Library Anda", "section-title"));
    let count = title_label("", "section-subtitle");
    body.append(&count);
    let proton_actions = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let install_proton = gtk::Button::with_label("Unduh GE-Proton terbaru");
    install_proton.add_css_class("secondary");
    let proton_status = gtk::Label::new(Some(""));
    proton_status.add_css_class("muted");
    proton_status.set_xalign(0.0);
    proton_actions.append(&install_proton);
    proton_actions.append(&proton_status);
    body.append(&proton_actions);
    let library_host = gtk::Box::new(gtk::Orientation::Vertical, 14);
    body.append(&library_host);
    rebuild_library_shelf(&library_host, installed, games, parent, library_csv, &count);
    count.set_text(&format!("{} game terpasang", installed.borrow().len()));
    let proton_parent = parent.clone();
    let proton_status_for_click = proton_status.clone();
    let proton_button_for_click = install_proton.clone();
    let proton_host = library_host.clone();
    let proton_installed = installed.clone();
    let proton_games = games.clone();
    let proton_csv = library_csv.to_path_buf();
    let proton_count = count.clone();
    install_proton.connect_clicked(move |button| {
        button.set_sensitive(false);
        proton_status_for_click.set_text("Mengunduh dan memasang GE-Proton…");
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send(library::install_latest_proton_ge());
        });
        let status = proton_status_for_click.clone();
        let install_button = proton_button_for_click.clone();
        let host = proton_host.clone();
        let installed = proton_installed.clone();
        let games = proton_games.clone();
        let csv = proton_csv.clone();
        let count = proton_count.clone();
        let parent = proton_parent.clone();
        glib::timeout_add_local(Duration::from_millis(500), move || {
            match receiver.try_recv() {
                Ok(Ok(path)) => {
                    status.set_text(&format!("GE-Proton siap: {}", path.display()));
                    install_button.set_sensitive(true);
                    rebuild_library_shelf(&host, &installed, &games, &parent, &csv, &count);
                    glib::ControlFlow::Break
                }
                Ok(Err(error)) => {
                    status.set_text("GE-Proton belum berhasil dipasang.");
                    install_button.set_sensitive(true);
                    show_info_dialog("GE-Proton belum terpasang", &error);
                    glib::ControlFlow::Break
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    status.set_text("Pengunduh GE-Proton berhenti.");
                    install_button.set_sensitive(true);
                    glib::ControlFlow::Break
                }
                Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            }
        });
    });
    scroll.set_child(Some(&body));
    (scroll.upcast(), library_host, count)
}

fn rebuild_library_shelf(
    host: &gtk::Box,
    installed: &Rc<RefCell<Vec<InstalledGame>>>,
    games: &Rc<RefCell<Vec<Game>>>,
    parent: &gtk::ApplicationWindow,
    library_csv: &Path,
    library_count: &gtk::Label,
) {
    while let Some(child) = host.first_child() {
        host.remove(&child);
    }
    let entries = installed.borrow();
    if entries.is_empty() {
        let empty = gtk::Box::new(gtk::Orientation::Vertical, 8);
        empty.add_css_class("empty-state");
        empty.append(&title_label("Library masih kosong", "section-title"));
        empty.append(&title_label(
            "Game yang selesai dipasang melalui Gamenuxs akan muncul di sini.",
            "section-subtitle",
        ));
        host.append(&empty);
        return;
    }
    let proton_paths = library::discover_protons();
    let grid = gtk::FlowBox::new();
    grid.set_selection_mode(gtk::SelectionMode::None);
    grid.set_min_children_per_line(1);
    grid.set_max_children_per_line(4);
    grid.set_row_spacing(12);
    grid.set_column_spacing(10);
    grid.set_homogeneous(false);
    grid.set_valign(gtk::Align::Start);
    host.append(&grid);
    for installed_game in entries.iter() {
        let catalog_game = games
            .borrow()
            .iter()
            .find(|game| game.name == installed_game.name)
            .cloned();
        let card = gtk::Box::new(gtk::Orientation::Vertical, 9);
        card.add_css_class("library-row");
        card.set_size_request(212, 1);
        card.set_halign(gtk::Align::Start);
        let picture = if let Some(game) = catalog_game.clone() {
            landscape_picture(&game, 212, 119)
        } else if !installed_game.cover_local.is_empty()
            && Path::new(&installed_game.cover_local).is_file()
        {
            fixed_poster_picture(&installed_game.cover_local, 212, 119)
        } else if installed_game.cover.starts_with("file://")
            && Path::new(installed_game.cover.trim_start_matches("file://")).is_file()
        {
            fixed_poster_picture(installed_game.cover.trim_start_matches("file://"), 212, 119)
        } else {
            poster_fallback(&installed_game.name, 212, 119)
        };
        card.append(&picture);
        let name = title_label(&installed_game.name, "game-title");
        name.set_wrap(true);
        name.set_lines(2);
        card.append(&name);
        let status = title_label("TERPASANG", "badge");
        card.append(&status);
        let mut choices = vec!["Otomatis (skrip game)".to_owned()];
        choices.extend(proton_paths.iter().map(|(name, _)| name.clone()));
        let choice_refs = choices.iter().map(String::as_str).collect::<Vec<_>>();
        let picker = gtk::DropDown::from_strings(&choice_refs);
        picker.add_css_class("tag-picker");
        let selected_proton = library::validate_proton_path(&installed_game.proton_path).ok();
        let initial = proton_paths
            .iter()
            .position(|(_, path)| selected_proton.as_ref() == Some(path))
            .map(|index| index + 1)
            .unwrap_or(0);
        picker.set_selected(initial as u32);
        let runner_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        runner_row.append(&picker);
        let choose_proton = gtk::Button::with_label("Folder Proton…");
        choose_proton.add_css_class("secondary");
        runner_row.append(&choose_proton);
        card.append(&runner_row);

        let runner_name = installed_game.name.clone();
        let runner_csv = library_csv.to_path_buf();
        let runner_list = installed.clone();
        let runner_paths = proton_paths.clone();
        picker.connect_selected_notify(move |picker| {
            let selected = picker.selected() as usize;
            let path = runner_paths
                .get(selected.saturating_sub(1))
                .map(|(_, path)| path.clone())
                .unwrap_or_default();
            match library::set_game_proton(&runner_csv, &runner_name, &path) {
                Ok(()) => {
                    if let Some(entry) = runner_list
                        .borrow_mut()
                        .iter_mut()
                        .find(|entry| entry.name.eq_ignore_ascii_case(&runner_name))
                    {
                        entry.proton_path = path;
                    }
                }
                Err(error) => show_info_dialog("Pengaturan Proton gagal disimpan", &error),
            }
        });

        let folder_parent = parent.clone();
        let folder_game_name = installed_game.name.clone();
        let folder_csv = library_csv.to_path_buf();
        let folder_list = installed.clone();
        let folder_host = host.clone();
        let folder_games = games.clone();
        let folder_count = library_count.clone();
        let choose_proton = choose_proton.clone();
        choose_proton.connect_clicked(move |_| {
            let chooser = gtk::FileChooserNative::new(
                Some("Pilih folder Proton"),
                Some(&folder_parent),
                gtk::FileChooserAction::SelectFolder,
                Some("Pilih folder"),
                Some("Batal"),
            );
            let response_game = folder_game_name.clone();
            let response_csv = folder_csv.clone();
            let response_list = folder_list.clone();
            let response_host = folder_host.clone();
            let response_games = folder_games.clone();
            let response_count = folder_count.clone();
            let response_parent = folder_parent.clone();
            chooser.connect_response(move |dialog, response| {
                if response == gtk::ResponseType::Accept
                    && let Some(path) = dialog.file().and_then(|file| file.path())
                {
                    match library::set_game_proton(&response_csv, &response_game, &path) {
                        Ok(()) => {
                            if let Some(entry) = response_list
                                .borrow_mut()
                                .iter_mut()
                                .find(|entry| entry.name.eq_ignore_ascii_case(&response_game))
                            {
                                entry.proton_path = path;
                            }
                            rebuild_library_shelf(
                                &response_host,
                                &response_list,
                                &response_games,
                                &response_parent,
                                &response_csv,
                                &response_count,
                            );
                        }
                        Err(error) => show_info_dialog("Folder Proton tidak bisa dipakai", &error),
                    }
                }
                dialog.destroy();
            });
            chooser.show();
        });

        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 7);
        let play = gtk::Button::with_label("Mainkan");
        play.add_css_class("primary");
        let launch_game = installed_game.clone();
        play.connect_clicked(move |_| match library::launch(&launch_game) {
            Ok(()) => {}
            Err(message) => show_info_dialog("Game tidak bisa dibuka", &message),
        });
        let delete = gtk::Button::with_label("Hapus game");
        delete.add_css_class("secondary");
        let delete_parent = parent.clone();
        let delete_game = installed_game.clone();
        let delete_csv = library_csv.to_path_buf();
        let delete_list = installed.clone();
        let delete_host = host.clone();
        let delete_games = games.clone();
        let delete_count = library_count.clone();
        delete.connect_clicked(move |_| {
            let dialog = gtk::MessageDialog::builder()
                .transient_for(&delete_parent)
                .modal(true)
                .message_type(gtk::MessageType::Warning)
                .buttons(gtk::ButtonsType::YesNo)
                .text("Hapus game dari komputer?")
                .secondary_text(format!(
                    "Gamenuxs akan menghapus folder game ini: {}",
                    delete_game
                        .script
                        .parent()
                        .unwrap_or_else(|| Path::new("."))
                        .display()
                ))
                .build();
            let response_game = delete_game.clone();
            let response_csv = delete_csv.clone();
            let response_list = delete_list.clone();
            let response_host = delete_host.clone();
            let response_games = delete_games.clone();
            let response_count = delete_count.clone();
            let response_parent = delete_parent.clone();
            dialog.connect_response(move |dialog, response| {
                if response == gtk::ResponseType::Yes {
                    match library::delete_game_files(&response_game).and_then(|()| {
                        library::remove_library_game(&response_csv, &response_game.name)
                    }) {
                        Ok(()) => {
                            response_list.borrow_mut().retain(|entry| {
                                !entry.name.eq_ignore_ascii_case(&response_game.name)
                            });
                            response_count.set_text(&format!(
                                "{} game terpasang",
                                response_list.borrow().len()
                            ));
                            rebuild_library_shelf(
                                &response_host,
                                &response_list,
                                &response_games,
                                &response_parent,
                                &response_csv,
                                &response_count,
                            );
                        }
                        Err(error) => show_info_dialog("Game belum dihapus", &error),
                    }
                }
                dialog.close();
            });
            dialog.present();
        });
        actions.append(&play);
        actions.append(&delete);
        card.append(&actions);
        grid.insert(&card, -1);
    }
}

fn build_downloads_page(
    host: &gtk::Box,
    downloads: &Rc<RefCell<Vec<DownloadItem>>>,
    download_dir: &Path,
    library_csv: &Path,
    sender: &mpsc::Sender<DownloadEvent>,
) -> gtk::Widget {
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_vexpand(true);
    scroll.set_max_content_height(520);
    scroll.set_propagate_natural_height(true);
    let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
    body.add_css_class("page-content");
    body.append(&title_label("Unduhan", "section-title"));
    body.append(&title_label(
        "Kelola unduhan: jeda, lanjutkan, coba lagi, atau batalkan.",
        "section-subtitle",
    ));
    body.append(host);
    rebuild_download_rows(host, downloads, download_dir, library_csv, sender);
    scroll.set_child(Some(&body));
    scroll.upcast()
}

fn rebuild_download_rows(
    host: &gtk::Box,
    downloads: &Rc<RefCell<Vec<DownloadItem>>>,
    download_dir: &Path,
    library_csv: &Path,
    sender: &mpsc::Sender<DownloadEvent>,
) {
    while let Some(child) = host.first_child() {
        host.remove(&child);
    }
    let items = downloads.borrow();
    if items.is_empty() {
        let empty = gtk::Box::new(gtk::Orientation::Vertical, 8);
        empty.add_css_class("empty-state");
        empty.append(&title_label("Belum ada unduhan", "section-title"));
        empty.append(&title_label(
            "Pilih game dari Jelajahi untuk menambahkannya ke antrean.",
            "section-subtitle",
        ));
        host.append(&empty);
        return;
    }
    for item in items.iter() {
        let row = gtk::Box::new(gtk::Orientation::Vertical, 9);
        row.add_css_class("queue-card");
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        let name = title_label(&item.name, "game-title");
        name.set_hexpand(true);
        top.append(&name);
        let status = gtk::Label::new(Some(&item.status));
        status.add_css_class("badge");
        top.append(&status);
        row.append(&top);
        let progress = gtk::ProgressBar::new();
        progress.set_fraction(item.percent / 100.0);
        row.append(&progress);
        row.append(&title_label(&item.detail, "muted"));
        row.append(&title_label(
            &format!("{} · {}", item.engine.label(), item.download_dir.display()),
            "muted",
        ));
        let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        if item.status == "Gagal" {
            append_download_action(
                &actions,
                "Lanjutkan",
                DownloadControl::Retry,
                item,
                host,
                downloads,
                &item.download_dir,
                library_csv,
                sender,
            );
        } else if item.status == "Dijeda" {
            append_download_action(
                &actions,
                "Lanjutkan",
                DownloadControl::Resume,
                item,
                host,
                downloads,
                &item.download_dir,
                library_csv,
                sender,
            );
        } else if matches!(
            item.status.as_str(),
            "Mengunduh" | "Menunggu" | "Melanjutkan"
        ) {
            append_download_action(
                &actions,
                "Jeda",
                DownloadControl::Pause,
                item,
                host,
                downloads,
                &item.download_dir,
                library_csv,
                sender,
            );
        }
        if matches!(
            item.status.as_str(),
            "Mengunduh" | "Menunggu" | "Menunggu peer" | "Dijeda" | "Gagal" | "Melanjutkan"
        ) {
            append_download_action(
                &actions,
                "Batalkan",
                DownloadControl::Cancel,
                item,
                host,
                downloads,
                &item.download_dir,
                library_csv,
                sender,
            );
        } else if matches!(item.status.as_str(), "Selesai" | "Dibatalkan") {
            append_download_action(
                &actions,
                "Hapus dari daftar",
                DownloadControl::Remove,
                item,
                host,
                downloads,
                download_dir,
                library_csv,
                sender,
            );
        }
        if actions.first_child().is_some() {
            row.append(&actions);
        }
        host.append(&row);
    }
}

#[derive(Clone, Copy)]
enum DownloadControl {
    Pause,
    Resume,
    Retry,
    Cancel,
    Remove,
}

#[allow(clippy::too_many_arguments)] // Each action needs the queue and GTK callback context.
fn append_download_action(
    actions: &gtk::Box,
    label: &str,
    control: DownloadControl,
    item: &DownloadItem,
    host: &gtk::Box,
    downloads: &Rc<RefCell<Vec<DownloadItem>>>,
    download_dir: &Path,
    library_csv: &Path,
    sender: &mpsc::Sender<DownloadEvent>,
) {
    let button = gtk::Button::with_label(label);
    button.add_css_class("secondary");
    let item_for_action = item.clone();
    let downloads_for_action = downloads.clone();
    let host_for_action = host.clone();
    let directory_for_action = download_dir.to_path_buf();
    let library_csv_for_action = library_csv.to_path_buf();
    let sender_for_action = sender.clone();
    button.connect_clicked(move |_| {
        handle_download_control(
            control,
            &item_for_action,
            &downloads_for_action,
            &host_for_action,
            &directory_for_action,
            &library_csv_for_action,
            &sender_for_action,
        );
    });
    actions.append(&button);
}

fn handle_download_control(
    control: DownloadControl,
    item: &DownloadItem,
    downloads: &Rc<RefCell<Vec<DownloadItem>>>,
    host: &gtk::Box,
    download_dir: &Path,
    library_csv: &Path,
    sender: &mpsc::Sender<DownloadEvent>,
) {
    match control {
        DownloadControl::Pause | DownloadControl::Resume => {
            let result = match control {
                DownloadControl::Pause => downloads::pause(item),
                DownloadControl::Resume => downloads::resume(item),
                _ => unreachable!(),
            };
            match result {
                Ok(()) => {
                    if let Some(entry) = downloads
                        .borrow_mut()
                        .iter_mut()
                        .find(|entry| entry.id == item.id)
                    {
                        match control {
                            DownloadControl::Pause => {
                                entry.status = "Dijeda".to_owned();
                                entry.detail =
                                    "Unduhan dijeda; data parsial tetap disimpan.".to_owned();
                            }
                            DownloadControl::Resume => {
                                entry.status = "Mengunduh".to_owned();
                                entry.detail = "Unduhan dilanjutkan.".to_owned();
                            }
                            _ => unreachable!(),
                        }
                    }
                    rebuild_download_rows(host, downloads, download_dir, library_csv, sender);
                }
                Err(error) => show_info_dialog("Kontrol unduhan gagal", &error),
            }
        }
        DownloadControl::Cancel => match downloads::cancel(item) {
            Ok(()) => {
                downloads.borrow_mut().retain(|entry| entry.id != item.id);
                rebuild_download_rows(host, downloads, download_dir, library_csv, sender);
            }
            Err(error) => show_info_dialog("Pembatalan unduhan gagal", &error),
        },
        DownloadControl::Retry => {
            match downloads::retry(
                item,
                download_dir.to_path_buf(),
                library_csv.to_path_buf(),
                sender.clone(),
            ) {
                Ok(retried_item) => {
                    if let Some(entry) = downloads
                        .borrow_mut()
                        .iter_mut()
                        .find(|entry| entry.id == item.id)
                    {
                        *entry = retried_item;
                    }
                    rebuild_download_rows(host, downloads, download_dir, library_csv, sender);
                }
                Err(error) => {
                    show_info_dialog("Unduhan belum bisa dilanjutkan", &error);
                }
            }
        }
        DownloadControl::Remove => {
            downloads.borrow_mut().retain(|entry| entry.id != item.id);
            rebuild_download_rows(host, downloads, download_dir, library_csv, sender);
        }
    }
}

fn build_settings_page(
    parent: &gtk::ApplicationWindow,
    preferences: &Rc<RefCell<AppPreferences>>,
) -> gtk::Widget {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 18);
    body.add_css_class("page-content");
    body.append(&title_label("Pengaturan unduhan", "section-title"));
    body.append(&title_label(
        "Pilih folder penyimpanan dan mesin unduh untuk game baru.",
        "section-subtitle",
    ));

    let directory_card = gtk::Box::new(gtk::Orientation::Vertical, 10);
    directory_card.add_css_class("queue-card");
    directory_card.append(&title_label("Folder penyimpanan game", "game-title"));
    let directory_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let directory_label = gtk::Label::new(Some(
        &preferences.borrow().download_dir.display().to_string(),
    ));
    directory_label.set_xalign(0.0);
    directory_label.set_wrap(true);
    directory_label.set_hexpand(true);
    directory_label.add_css_class("muted");
    directory_row.append(&directory_label);
    let choose_directory = gtk::Button::with_label("Pilih folder…");
    choose_directory.add_css_class("secondary");
    let directory_preferences = preferences.clone();
    let directory_label_for_response = directory_label.clone();
    let parent_for_response = parent.clone();
    choose_directory.connect_clicked(move |_| {
        let chooser = gtk::FileChooserNative::new(
            Some("Pilih folder penyimpanan game"),
            Some(&parent_for_response),
            gtk::FileChooserAction::SelectFolder,
            Some("Pilih"),
            Some("Batal"),
        );
        let current_folder = gio::File::for_path(&directory_preferences.borrow().download_dir);
        let _ = chooser.set_current_folder(Some(&current_folder));
        let preferences_for_response = directory_preferences.clone();
        let label_for_response = directory_label_for_response.clone();
        chooser.connect_response(move |dialog, response| {
            if response == gtk::ResponseType::Accept {
                if let Some(path) = dialog.file().and_then(|file| file.path()) {
                    let mut saved_preferences = preferences_for_response.borrow_mut();
                    saved_preferences.download_dir = path.clone();
                    match saved_preferences.save() {
                        Ok(()) => label_for_response.set_text(&path.display().to_string()),
                        Err(error) => show_info_dialog("Pengaturan belum tersimpan", &error),
                    }
                }
            }
            dialog.destroy();
        });
        chooser.show();
    });
    directory_row.append(&choose_directory);
    directory_card.append(&directory_row);
    body.append(&directory_card);

    let engine_card = gtk::Box::new(gtk::Orientation::Vertical, 9);
    engine_card.add_css_class("queue-card");
    engine_card.append(&title_label("Mesin unduhan", "game-title"));
    let engine_picker = gtk::DropDown::from_strings(&["aria2", "qBittorrent"]);
    engine_picker.set_selected(match preferences.borrow().download_engine {
        DownloadEngine::Aria2 => 0,
        DownloadEngine::Qbittorrent => 1,
    });
    let engine_preferences = preferences.clone();
    engine_picker.connect_selected_notify(move |picker| {
        let engine = if picker.selected() == 1 {
            DownloadEngine::Qbittorrent
        } else {
            DownloadEngine::Aria2
        };
        let mut saved_preferences = engine_preferences.borrow_mut();
        saved_preferences.download_engine = engine;
        if let Err(error) = saved_preferences.save() {
            show_info_dialog("Pengaturan belum tersimpan", &error);
        }
    });
    engine_card.append(&engine_picker);
    engine_card.append(&title_label(
        "Gamenuxs masuk ke WebUI qBittorrent lokal memakai akun di bawah ini. Unduhan tetap dikendalikan dari Gamenuxs.",
        "muted",
    ));

    let username_label = gtk::Label::new(Some("Nama pengguna WebUI"));
    username_label.set_xalign(0.0);
    let username_entry = gtk::Entry::new();
    username_entry.set_text(&preferences.borrow().qbittorrent_username);
    username_entry.set_placeholder_text(Some("gamenuxs"));
    username_entry.set_hexpand(true);
    engine_card.append(&username_label);
    engine_card.append(&username_entry);

    let password_label = gtk::Label::new(Some("Kata sandi WebUI"));
    password_label.set_xalign(0.0);
    let password_entry = gtk::Entry::new();
    password_entry.set_visibility(false);
    password_entry.set_input_purpose(gtk::InputPurpose::Password);
    password_entry.set_text(&preferences.borrow().qbittorrent_password);
    password_entry.set_placeholder_text(Some("Kata sandi qBittorrent"));
    password_entry.set_hexpand(true);
    engine_card.append(&password_label);
    engine_card.append(&password_entry);

    let reveal_password = gtk::CheckButton::with_label("Tampilkan kata sandi");
    let password_entry_for_reveal = password_entry.clone();
    reveal_password.connect_toggled(move |button| {
        password_entry_for_reveal.set_visibility(button.is_active());
    });
    engine_card.append(&reveal_password);

    let credentials_row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let save_credentials = gtk::Button::with_label("Simpan akses qBittorrent");
    save_credentials.add_css_class("secondary");
    let credentials_preferences = preferences.clone();
    let username_entry_for_save = username_entry.clone();
    let password_entry_for_save = password_entry.clone();
    save_credentials.connect_clicked(move |_| {
        let username = username_entry_for_save.text().trim().to_owned();
        let password = password_entry_for_save.text().to_string();
        if username.is_empty() || password.is_empty() {
            show_info_dialog(
                "Akun WebUI belum lengkap",
                "Masukkan nama pengguna dan kata sandi qBittorrent terlebih dahulu.",
            );
            return;
        }
        let mut saved_preferences = credentials_preferences.borrow_mut();
        saved_preferences.qbittorrent_username = username.clone();
        saved_preferences.qbittorrent_password = password.clone();
        match saved_preferences.save() {
            Ok(()) => {
                downloads::configure_qbittorrent(&username, &password);
                show_info_dialog(
                    "Akses qBittorrent tersimpan",
                    "Gamenuxs akan memakai akun WebUI ini. Berkas pengaturan hanya dapat dibaca oleh akun Linux Anda.",
                );
            }
            Err(error) => show_info_dialog("Akses qBittorrent belum tersimpan", &error),
        }
    });
    credentials_row.append(&save_credentials);
    engine_card.append(&credentials_row);

    let check_qb = gtk::Button::with_label("Periksa koneksi qBittorrent");
    check_qb.add_css_class("secondary");
    check_qb.connect_clicked(|_| match downloads::check_qbittorrent() {
        Ok(version) => show_info_dialog(
            "qBittorrent siap",
            &format!("Terhubung ke qBittorrent {version} melalui WebUI lokal."),
        ),
        Err(error) => show_info_dialog("qBittorrent belum terhubung", &error),
    });
    engine_card.append(&check_qb);
    body.append(&engine_card);

    let scroll = gtk::ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_vexpand(true);
    scroll.set_max_content_height(520);
    scroll.set_propagate_natural_height(true);
    scroll.set_child(Some(&body));
    scroll.upcast()
}

fn build_detail_placeholder(host: &gtk::Box) -> gtk::Widget {
    let scroll = gtk::ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_vexpand(true);
    scroll.set_max_content_height(520);
    scroll.set_propagate_natural_height(true);
    scroll.set_child(Some(host));
    scroll.upcast()
}

#[allow(clippy::too_many_arguments)] // The detail view wires download, library, and navigation state.
fn show_game_detail(
    game: &Game,
    host: &gtk::Box,
    stack: &gtk::Stack,
    installed: &Rc<RefCell<Vec<InstalledGame>>>,
    _download_dir: &Path,
    preferences: &Rc<RefCell<AppPreferences>>,
    downloads: &Rc<RefCell<Vec<DownloadItem>>>,
    sender: &mpsc::Sender<DownloadEvent>,
    downloads_host: &gtk::Box,
    detail_updates: &mpsc::Sender<Game>,
) {
    while let Some(child) = host.first_child() {
        host.remove(&child);
    }
    let body = gtk::Box::new(gtk::Orientation::Vertical, 18);
    body.add_css_class("page-content");
    let back = gtk::Button::with_label("←  Kembali ke katalog");
    back.add_css_class("secondary");
    let stack_for_back = stack.clone();
    back.connect_clicked(move |_| stack_for_back.set_visible_child_name("discover"));
    body.append(&back);

    let panel = gtk::Box::new(gtk::Orientation::Horizontal, 26);
    panel.add_css_class("detail-panel");
    let picture = poster_picture(game, 230, 310);
    picture.add_css_class("poster");
    panel.append(&picture);

    let info = gtk::Box::new(gtk::Orientation::Vertical, 13);
    info.set_valign(gtk::Align::Center);
    info.set_hexpand(true);
    info.append(&title_label(&game.category.to_uppercase(), "eyebrow"));
    let name = title_label(&game.name, "hero-title");
    name.set_wrap(true);
    name.set_wrap_mode(pango::WrapMode::WordChar);
    info.append(&name);
    let runtime = if game.runtime.trim().is_empty() {
        game.platform_label().to_owned()
    } else {
        format!("{} · {}", game.platform_label(), game.runtime)
    };
    let compatibility = if game.playable() {
        "Linux runtime tersedia"
    } else {
        "Runtime perlu diperiksa"
    };
    info.append(&title_label(
        &format!(
            "{}  •  {}  •  {}  •  {}",
            runtime, game.size, game.date, compatibility
        ),
        "section-subtitle",
    ));
    info.append(&title_label(
        &format!("{} seeders   •   {} leechers", game.seeders, game.leechers),
        "muted",
    ));

    let summary = if game.summary.trim().is_empty() {
        "Deskripsi belum tersedia.".to_owned()
    } else {
        game.summary.clone()
    };
    let summary_label = title_label(&summary, "hero-copy");
    summary_label.set_wrap(true);
    summary_label.set_wrap_mode(pango::WrapMode::WordChar);
    summary_label.set_max_width_chars(70);
    info.append(&summary_label);

    let gallery_title = title_label("Preview game", "section-title");
    let preview_status = title_label("", "section-subtitle");
    let gallery = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let gallery_scroll = gtk::ScrolledWindow::new();
    gallery_scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Never);
    gallery_scroll.set_min_content_height(164);
    gallery_scroll.set_max_content_height(164);
    gallery_scroll.set_child(Some(&gallery));
    render_preview_gallery(&gallery, &game.name, &game.previews);
    if game.previews.is_empty() {
        preview_status.set_text("Mengambil screenshot dari halaman sumber…");
    } else {
        preview_status.set_text(&format!(
            "{} screenshot tersimpan · {}",
            game.previews.len(),
            if game.tags.is_empty() {
                "genre belum dimuat"
            } else {
                game.tags.as_str()
            }
        ));
    }

    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    let matching_installed = installed
        .borrow()
        .iter()
        .find(|item| item.name == game.name)
        .cloned();
    if let Some(installed_game) = matching_installed {
        let launch = gtk::Button::with_label("Mainkan");
        launch.add_css_class("primary");
        launch.connect_clicked(move |_| {
            if let Err(message) = library::launch(&installed_game) {
                show_info_dialog("Game tidak bisa dibuka", &message);
            }
        });
        actions.append(&launch);
    } else if game.magnet.trim().is_empty() {
        let unavailable = gtk::Button::with_label("Tautan torrent belum tersedia");
        unavailable.set_sensitive(false);
        actions.append(&unavailable);
    } else {
        let download = gtk::Button::with_label("Unduh game");
        download.add_css_class("primary");
        let game = game.clone();
        let preferences_for_download = preferences.clone();
        let library_csv = library::app_paths().library_csv;
        let downloads = downloads.clone();
        let sender = sender.clone();
        let host = downloads_host.clone();
        let queue = downloads.clone();
        let library_csv_for_queue = library_csv.clone();
        let sender_for_queue = sender.clone();
        download.connect_clicked(move |button| {
            let already_queued = downloads.borrow().iter().any(|item| {
                item.name == game.name
                    && !matches!(item.status.as_str(), "Selesai" | "Gagal" | "Dibatalkan")
            });
            if already_queued {
                show_info_dialog(
                    "Game sudah ada di antrean",
                    "Lanjutkan atau batalkan unduhan yang sedang berjalan dari tab Unduhan.",
                );
                return;
            }
            let selected = preferences_for_download.borrow().clone();
            let dir = selected.download_dir;
            let engine = selected.download_engine;
            let (start_tx, start_rx) = mpsc::channel();
            let start_game = game.clone();
            let start_library = library_csv.clone();
            let start_sender = sender.clone();
            let start_dir = dir.clone();
            thread::spawn(move || {
                let result =
                    downloads::start(start_game, start_dir, start_library, engine, start_sender);
                let _ = start_tx.send(result);
            });

            button.set_sensitive(false);
            button.set_label("Menghubungkan…");
            let button_for_result = button.clone();
            let host_for_result = host.clone();
            let queue_for_result = queue.clone();
            let library_for_result = library_csv_for_queue.clone();
            let sender_for_result = sender_for_queue.clone();
            let downloads_for_result = downloads.clone();
            glib::timeout_add_local(Duration::from_millis(120), move || {
                match start_rx.try_recv() {
                    Ok(Ok(item)) => {
                        downloads_for_result.borrow_mut().push(item);
                        rebuild_download_rows(
                            &host_for_result,
                            &queue_for_result,
                            &dir,
                            &library_for_result,
                            &sender_for_result,
                        );
                        button_for_result.set_label("Unduh game");
                        button_for_result.set_sensitive(true);
                        show_info_dialog(
                            "Unduhan dimulai",
                            &format!(
                                "{} sedang menangani unduhan. Lihat progresnya di halaman Unduhan.",
                                engine.label()
                            ),
                        );
                        glib::ControlFlow::Break
                    }
                    Ok(Err(message)) => {
                        button_for_result.set_label("Unduh game");
                        button_for_result.set_sensitive(true);
                        show_info_dialog("Unduhan tidak bisa dimulai", &message);
                        glib::ControlFlow::Break
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        button_for_result.set_label("Unduh game");
                        button_for_result.set_sensitive(true);
                        show_info_dialog(
                            "Unduhan tidak bisa dimulai",
                            "Proses penghubung ke mesin unduh berhenti sebelum memberi hasil.",
                        );
                        glib::ControlFlow::Break
                    }
                    Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
                }
            });
        });
        actions.append(&download);
    }
    if !game.url.is_empty() {
        let page_button = gtk::Button::with_label("Buka halaman sumber");
        page_button.add_css_class("secondary");
        let url = game.url.clone();
        page_button.connect_clicked(move |_| {
            if let Err(error) =
                gio::AppInfo::launch_default_for_uri(&url, None::<&gio::AppLaunchContext>)
            {
                show_info_dialog("Tautan tidak bisa dibuka", &error.to_string());
            }
        });
        actions.append(&page_button);
    }
    info.append(&actions);
    panel.append(&info);
    body.append(&panel);
    body.append(&gallery_title);
    body.append(&preview_status);
    body.append(&gallery_scroll);
    host.append(&body);
    stack.set_visible_child_name("detail");

    if game.previews.is_empty() || game.tags.is_empty() || game.magnet.trim().is_empty() {
        let (details_tx, details_rx) = mpsc::channel();
        let catalog_tx = detail_updates.clone();
        let game_for_fetch = game.clone();
        thread::spawn(move || {
            let result = live_catalog::fetch_game_details(game_for_fetch);
            if result.error.is_none() {
                let _ = catalog_tx.send(result.game.clone());
            }
            let _ = details_tx.send(result);
        });
        let gallery_for_result = gallery.clone();
        let status_for_result = preview_status.clone();
        let summary_for_result = summary_label.clone();
        glib::timeout_add_local(Duration::from_millis(150), move || {
            match details_rx.try_recv() {
                Ok(result) => {
                    if !result.game.previews.is_empty() {
                        render_preview_gallery(
                            &gallery_for_result,
                            &result.game.name,
                            &result.game.previews,
                        );
                    }
                    let mut status_parts = Vec::new();
                    if result.game.previews.is_empty() {
                        status_parts.push(
                            result
                                .error
                                .as_deref()
                                .map(|error| format!("Preview belum bisa dimuat: {error}"))
                                .unwrap_or_else(|| {
                                    "Halaman sumber belum memiliki screenshot.".to_owned()
                                }),
                        );
                    } else {
                        status_parts.push(format!(
                            "{} screenshot tersimpan",
                            result.game.previews.len()
                        ));
                    }
                    if result.game.tags.is_empty() {
                        status_parts.push("genre belum tersedia".to_owned());
                    } else {
                        status_parts.push(result.game.tags.clone());
                    }
                    if result.game.magnet.trim().is_empty() {
                        status_parts.push("tautan torrent belum tersedia".to_owned());
                    }
                    status_for_result.set_text(&status_parts.join(" · "));
                    if !result.game.summary.is_empty() {
                        summary_for_result.set_text(&result.game.summary);
                    }
                    glib::ControlFlow::Break
                }
                Err(mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
                Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            }
        });
    }
}

fn render_preview_gallery(host: &gtk::Box, game_name: &str, previews: &[String]) {
    while let Some(child) = host.first_child() {
        host.remove(&child);
    }
    for preview in previews.iter().take(12) {
        let picture = remote_poster_picture(0, game_name, preview, 276, 155);
        picture.add_css_class("preview-card");
        host.append(&picture);
    }
}

fn nav_button(icon: &str, label: &str, active: bool) -> gtk::Button {
    let button = gtk::Button::new();
    button.add_css_class("nav");
    if active {
        button.add_css_class("nav-active");
    }
    let column = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let symbol = gtk::Image::from_icon_name(icon);
    symbol.set_pixel_size(22);
    column.append(&symbol);
    column.append(&gtk::Label::new(Some(label)));
    button.set_child(Some(&column));
    button
}

fn title_label(text: &str, class: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class(class);
    label.set_xalign(0.0);
    label
}

fn show_info_dialog(title: &str, message: &str) {
    let dialog = gtk::MessageDialog::builder()
        .modal(true)
        .message_type(gtk::MessageType::Info)
        .buttons(gtk::ButtonsType::Ok)
        .text(title)
        .secondary_text(message)
        .build();
    MAIN_WINDOW.with(|main_window| {
        if let Some(parent) = main_window.borrow().as_ref() {
            dialog.set_transient_for(Some(parent));
        }
    });
    dialog.connect_response(|dialog, _| dialog.close());
    dialog.present();
}
