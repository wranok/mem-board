use adw::prelude::*;
use gtk::{gdk, gio, glib};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, SystemTime},
};

const APP_ID: &str = "io.github.membboard.MemBoard";
const EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp", "gif", "bmp"];
const RECENT_GROUP: &str = "Последние";
const RECENT_LIMIT: usize = 60;
const DEFAULT_COLUMNS: u32 = 6;
const DEFAULT_THUMBNAIL_SIZE: i32 = 96;
/// Decoding runs on this many low-priority threads, so a large folder never
/// takes over every CPU core.
const LOADER_THREADS: usize = 2;
/// Memory for decoded GIF/WebP frames kept for quick tab switching while the
/// window is open. They are released when it is hidden.
const ANIMATION_CACHE_BYTES: usize = 96 * 1024 * 1024;
/// Size of the floating window in compact mode, in logical pixels.
const COMPACT_SIZE: (i32, i32) = (1100, 700);
/// Size of the right-click preview, in logical pixels.
const PREVIEW_SIZE: i32 = 480;
/// Longer animations are cut here, so a huge GIF cannot exhaust memory.
const ANIMATION_MAX_FRAMES: usize = 300;
const STYLE: &str = "
gridview.stickers { background: none; }
gridview.stickers > child { padding: 6px; border-radius: 12px; }
gridview.stickers > child:hover { background: alpha(currentColor, 0.08); }
";

#[derive(Deserialize, Serialize)]
struct Settings {
    sticker_directory: Option<PathBuf>,
    #[serde(default)]
    recent_stickers: Vec<PathBuf>,
    #[serde(default)]
    close_on_copy: bool,
    #[serde(default)]
    auto_paste: bool,
    #[serde(default = "default_columns")]
    grid_columns: u32,
    #[serde(default = "default_thumbnail_size")]
    thumbnail_size: i32,
    #[serde(default)]
    centered_window: bool,
    #[serde(default)]
    active_group: Option<String>,
    #[serde(default = "default_true")]
    stay_in_background: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            sticker_directory: None,
            recent_stickers: Vec::new(),
            close_on_copy: false,
            auto_paste: false,
            grid_columns: DEFAULT_COLUMNS,
            thumbnail_size: DEFAULT_THUMBNAIL_SIZE,
            centered_window: false,
            active_group: None,
            stay_in_background: true,
        }
    }
}

fn default_columns() -> u32 {
    DEFAULT_COLUMNS
}
fn default_thumbnail_size() -> i32 {
    DEFAULT_THUMBNAIL_SIZE
}
fn default_true() -> bool {
    true
}

enum Job {
    Thumbnail(PathBuf, i32),
    /// Path, pixel size, and whether small animations are enlarged (preview).
    Animation(PathBuf, i32, bool),
}

enum Loaded {
    Thumbnail(PathBuf, i32, Option<gdk::Texture>),
    Animation(PathBuf, i32, Option<Frames>),
}

/// Frames of an animation, already scaled to the tile size on a loader thread,
/// so the GTK thread only swaps textures while animating.
struct Frames {
    frames: Vec<(gdk::Texture, Duration)>,
    bytes: usize,
}

struct Running {
    frames: Rc<Frames>,
    index: usize,
    next_change: std::time::Instant,
}

#[derive(Default)]
struct Queue {
    /// Previews of tiles on screen: always decoded first.
    urgent: VecDeque<Job>,
    /// Full GIF/WebP animations, which can take long to decode: they must
    /// never hold back a static preview.
    animations: VecDeque<Job>,
    background: VecDeque<Job>,
}

/// A small pool of decoding threads. Idle threads sleep on a condition
/// variable, so the loader costs no CPU once its queue is empty.
#[derive(Clone)]
struct Loader {
    shared: Arc<(Mutex<Queue>, Condvar)>,
}

impl Loader {
    fn start(sender: async_channel::Sender<Loaded>) -> Self {
        let shared = Arc::new((Mutex::new(Queue::default()), Condvar::new()));
        for _ in 0..LOADER_THREADS {
            let shared = shared.clone();
            let sender = sender.clone();
            let _ = std::thread::Builder::new()
                .name("mem-board-loader".into())
                .spawn(move || {
                    lower_thread_priority();
                    loop {
                        let job = {
                            let (lock, ready) = &*shared;
                            let mut queue = lock.lock().unwrap();
                            loop {
                                if let Some(job) = queue
                                    .urgent
                                    .pop_front()
                                    .or_else(|| queue.animations.pop_front())
                                    .or_else(|| queue.background.pop_front())
                                {
                                    break job;
                                }
                                queue = ready.wait(queue).unwrap();
                            }
                        };
                        if sender.send_blocking(run_job(job)).is_err() {
                            return;
                        }
                    }
                });
        }
        Self { shared }
    }

    fn push(&self, job: Job, urgent: bool) {
        let (lock, ready) = &*self.shared;
        let mut queue = lock.lock().unwrap();
        if matches!(job, Job::Animation(..)) {
            queue.animations.push_back(job);
        } else if urgent {
            queue.urgent.push_back(job);
        } else {
            queue.background.push_back(job);
        }
        ready.notify_one();
    }

    /// Runs `job` before everything else queued, e.g. the preview the user just opened.
    fn push_first(&self, job: Job) {
        let (lock, ready) = &*self.shared;
        lock.lock().unwrap().urgent.push_front(job);
        ready.notify_one();
    }

    fn clear(&self) {
        let mut queue = self.shared.0.lock().unwrap();
        queue.urgent.clear();
        queue.animations.clear();
        queue.background.clear();
    }
}

/// On Linux `setpriority(PRIO_PROCESS, 0, …)` changes only the calling thread,
/// so decoding yields to the desktop and the GTK thread whenever they need the CPU.
fn lower_thread_priority() {
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS as _, 0, 10);
    }
}

fn run_job(job: Job) -> Loaded {
    match job {
        Job::Thumbnail(path, pixels) => {
            let texture = load_thumbnail(&path, pixels);
            Loaded::Thumbnail(path, pixels, texture)
        }
        Job::Animation(path, pixels, enlarge) => {
            let frames = decode_animation(&path, pixels, enlarge);
            Loaded::Animation(path, pixels, frames)
        }
    }
}

fn load_thumbnail(source: &Path, pixels: i32) -> Option<gdk::Texture> {
    if let Some(cache_file) = thumbnail_cache_path(source, pixels) {
        if let Ok(texture) = gdk::Texture::from_filename(&cache_file) {
            return Some(texture);
        }
        let pixbuf = decode_preview(source, pixels)?;
        if let Some(parent) = cache_file.parent() {
            if fs::create_dir_all(parent).is_ok() {
                let _ = pixbuf.savev(&cache_file, "png", &[]);
            }
        }
        #[allow(deprecated)]
        return Some(gdk::Texture::for_pixbuf(&pixbuf));
    }
    let pixbuf = decode_preview(source, pixels)?;
    #[allow(deprecated)]
    Some(gdk::Texture::for_pixbuf(&pixbuf))
}

fn decode_animation(source: &Path, pixels: i32, enlarge: bool) -> Option<Frames> {
    use image::AnimationDecoder;
    let reader = std::io::BufReader::new(fs::File::open(source).ok()?);
    let extension = source.extension()?.to_str()?.to_ascii_lowercase();
    let frames = if extension == "gif" {
        image::codecs::gif::GifDecoder::new(reader).ok()?.into_frames()
    } else {
        let decoder = image::codecs::webp::WebPDecoder::new(reader).ok()?;
        if !decoder.has_animation() {
            return None;
        }
        decoder.into_frames()
    };
    let mut result = Frames {
        frames: Vec::new(),
        bytes: 0,
    };
    for frame in frames.take(ANIMATION_MAX_FRAMES) {
        let frame = frame.ok()?;
        let (numerator, denominator) = frame.delay().numer_denom_ms();
        let mut delay = Duration::from_millis(u64::from(numerator / denominator.max(1)));
        // Browsers play delays this short at 10 fps; so do Telegram and GTK.
        if delay < Duration::from_millis(20) {
            delay = Duration::from_millis(100);
        }
        let (texture, bytes) = frame_texture(frame.into_buffer(), pixels, enlarge);
        result.bytes += bytes;
        result.frames.push((texture, delay));
    }
    (result.frames.len() > 1).then_some(result)
}

/// Scales a decoded frame to fit in `pixels` with a sharp filter, so GTK
/// draws it 1:1 instead of resampling it with a cheap one. Grid frames are
/// only ever shrunk; the large preview also enlarges small stickers.
fn frame_texture(buffer: image::RgbaImage, pixels: i32, enlarge: bool) -> (gdk::Texture, usize) {
    let (width, height) = buffer.dimensions();
    let scale = (pixels as f64 / width.max(1) as f64).min(pixels as f64 / height.max(1) as f64);
    let buffer = if scale < 1.0 || (enlarge && scale > 1.0) {
        image::imageops::resize(
            &buffer,
            ((width as f64 * scale).round() as u32).max(1),
            ((height as f64 * scale).round() as u32).max(1),
            image::imageops::FilterType::CatmullRom,
        )
    } else {
        buffer
    };
    let (width, height) = buffer.dimensions();
    let texture = gdk::MemoryTexture::new(
        width as i32,
        height as i32,
        gdk::MemoryFormat::R8g8b8a8,
        &glib::Bytes::from_owned(buffer.into_raw()),
        width as usize * 4,
    );
    (texture.upcast(), width as usize * height as usize * 4)
}

/// A sticker (the first frame of a GIF/WebP) decoded for the large preview.
/// Decoding a single frame is quick, so the preview never starts from a
/// blurry, upscaled grid tile.
fn preview_still(source: &Path, pixels: i32) -> Option<gdk::Texture> {
    use image::AnimationDecoder;
    let extension = source.extension()?.to_str()?.to_ascii_lowercase();
    if extension != "gif" && extension != "webp" {
        let image = image::open(source).ok()?.into_rgba8();
        return Some(frame_texture(image, pixels, true).0);
    }
    let reader = std::io::BufReader::new(fs::File::open(source).ok()?);
    let frame = if extension == "gif" {
        image::codecs::gif::GifDecoder::new(reader).ok()?.into_frames().next()?.ok()?.into_buffer()
    } else {
        let decoder = image::codecs::webp::WebPDecoder::new(reader).ok()?;
        if decoder.has_animation() {
            decoder.into_frames().next()?.ok()?.into_buffer()
        } else {
            image::DynamicImage::from_decoder(decoder).ok()?.into_rgba8()
        }
    };
    Some(frame_texture(frame, pixels, true).0)
}

/// Decodes a preview that fits in `pixels`. For animated GIFs gdk-pixbuf's
/// scaled loader fails with "Not all frames of the GIF image were loaded", so
/// those fall back to the animation's first frame, scaled here.
fn decode_preview(source: &Path, pixels: i32) -> Option<gdk_pixbuf::Pixbuf> {
    if let Ok(pixbuf) = gdk_pixbuf::Pixbuf::from_file_at_scale(source, pixels, pixels, true) {
        return Some(pixbuf);
    }
    let frame = gdk_pixbuf::PixbufAnimation::from_file(source)
        .ok()?
        .static_image()?;
    let (width, height) = (frame.width().max(1), frame.height().max(1));
    let scale = (pixels as f64 / width as f64).min(pixels as f64 / height as f64);
    frame.scale_simple(
        ((width as f64 * scale).round() as i32).max(1),
        ((height as f64 * scale).round() as i32).max(1),
        gdk_pixbuf::InterpType::Bilinear,
    )
}

/// Previews (the first frame for GIF/WebP) are persisted as small PNG files.
/// The key contains the file's metadata, so changing a sticker invalidates its entry.
fn thumbnail_cache_path(source: &Path, pixels: i32) -> Option<PathBuf> {
    let metadata = fs::metadata(source).ok()?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|time| time.as_nanos())
        .unwrap_or_default();
    let key = format!("{}:{modified}:{}:px{pixels}", source.display(), metadata.len());
    let digest = glib::compute_checksum_for_data(glib::ChecksumType::Sha256, key.as_bytes())?;
    let cache_dir = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))?
        .join("mem-board/thumbnails");
    Some(cache_dir.join(format!("{digest}.png")))
}

struct State {
    directory: Option<PathBuf>,
    groups: BTreeMap<String, Vec<PathBuf>>,
    active: String,
    store: gio::ListStore,
    grid: gtk::GridView,
    scroller: gtk::ScrolledWindow,
    tabs: gtk::Box,
    stack: gtk::Stack,
    empty: adw::StatusPage,
    search: gtk::SearchEntry,
    count: gtk::Label,
    window: adw::ApplicationWindow,
    toasts: adw::ToastOverlay,
    clear_recent: gtk::Button,
    recent: Vec<PathBuf>,
    close_on_copy: bool,
    auto_paste: bool,
    grid_columns: u32,
    thumbnail_size: i32,
    centered_window: bool,
    stay_in_background: bool,
    hold: Option<gio::ApplicationHoldGuard>,
    clipboard_content: Option<gdk::ContentProvider>,
    loader: Loader,
    /// Pixel size of the decoded previews: tile size × display scale.
    thumbnail_pixels: i32,
    /// Decoded previews kept in memory, so tabs and a reopened window show at once.
    textures: HashMap<PathBuf, gdk::Texture>,
    thumbnails_requested: HashSet<PathBuf>,
    /// Tiles GTK has currently bound: roughly what is on screen.
    bound: HashMap<PathBuf, glib::WeakRef<gtk::Picture>>,
    animations: HashMap<PathBuf, Running>,
    animation_cache: HashMap<PathBuf, Rc<Frames>>,
    animation_bytes: usize,
    animation_order: VecDeque<PathBuf>,
    animations_requested: HashSet<PathBuf>,
    tick_scheduled: bool,
    rendered_group: String,
    reveal_generation: u64,
    preview: Option<Preview>,
}

struct Preview {
    path: PathBuf,
    pixels: i32,
    picture: glib::WeakRef<gtk::Picture>,
    running: Option<Running>,
}

fn main() -> glib::ExitCode {
    let app = adw::Application::builder().application_id(APP_ID).build();
    // A second launch only re-presents the window of the running instance,
    // which still has every preview in memory.
    app.connect_activate(|app| match app.windows().first() {
        Some(window) => window.present(),
        None => build_ui(app),
    });
    let quit = gio::SimpleAction::new("quit", None);
    {
        let app = app.clone();
        quit.connect_activate(move |_, _| app.quit());
    }
    app.add_action(&quit);
    app.set_accels_for_action("app.quit", &["<Control>q"]);
    app.run()
}

fn build_ui(app: &adw::Application) {
    let settings = load_settings();
    let css = gtk::CssProvider::new();
    css.load_from_string(STYLE);
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &css,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Mem Board")
        .build();
    window.set_size_request(460, 360);
    apply_window_mode(&window, settings.centered_window);
    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    toolbar.add_top_bar(&header);
    let choose = gtk::Button::from_icon_name("folder-open-symbolic");
    choose.set_tooltip_text(Some("Выбрать папку со стикерами"));
    header.pack_start(&choose);
    let recent = gtk::Button::with_label("Последние стикеры");
    header.pack_start(&recent);
    let preferences = gtk::Button::from_icon_name("preferences-system-symbolic");
    preferences.set_tooltip_text(Some("Настройки"));
    header.pack_start(&preferences);
    let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh.set_tooltip_text(Some("Обновить список"));
    header.pack_end(&refresh);
    let clear_recent = gtk::Button::from_icon_name("edit-clear-symbolic");
    clear_recent.set_tooltip_text(Some("Очистить последние стикеры"));
    clear_recent.set_visible(false);
    header.pack_end(&clear_recent);
    let search = gtk::SearchEntry::builder()
        .placeholder_text("Поиск по имени стикера")
        .hexpand(true)
        .build();
    header.set_title_widget(Some(&search));

    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let tab_scroller = gtk::ScrolledWindow::builder()
        // Keep browser-like horizontal overflow, but do not show a scrollbar.
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Never)
        .build();
    let tabs = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    tabs.set_margin_start(12);
    tabs.set_margin_end(12);
    tabs.set_margin_top(8);
    tabs.set_margin_bottom(2);
    tab_scroller.set_child(Some(&tabs));
    content.append(&tab_scroller);
    let count = gtk::Label::builder().xalign(0.0).build();
    count.add_css_class("dim-label");
    count.set_margin_start(18);
    count.set_margin_end(18);
    count.set_margin_top(10);
    count.set_margin_bottom(8);
    content.append(&count);
    let stack = gtk::Stack::builder().vexpand(true).build();
    let empty = adw::StatusPage::builder().icon_name("image-x-generic-symbolic").title("Выберите папку со стикерами").description("Поддерживаются PNG, JPEG, WebP, GIF и BMP. Нажмите на стикер, чтобы скопировать его в буфер обмена.").build();
    let select = gtk::Button::with_label("Выбрать папку");
    select.add_css_class("suggested-action");
    empty.set_child(Some(&select));
    stack.add_named(&empty, Some("empty"));

    // GridView creates widgets only for the tiles on screen and recycles them
    // while scrolling, so a tab of any size is laid out immediately.
    let store = gio::ListStore::new::<gtk::StringObject>();
    let factory = gtk::SignalListItemFactory::new();
    let grid = gtk::GridView::new(
        Some(gtk::NoSelection::new(Some(store.clone()))),
        Some(factory.clone()),
    );
    grid.add_css_class("stickers");
    grid.set_single_click_activate(true);
    grid.set_margin_top(6);
    grid.set_margin_bottom(12);
    grid.set_margin_start(12);
    grid.set_margin_end(12);
    let scroller = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&grid)
        .build();
    stack.add_named(&scroller, Some("stickers"));
    content.append(&stack);
    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&content));
    toolbar.set_content(Some(&toasts));
    window.set_content(Some(&toolbar));

    let (sender, receiver) = async_channel::unbounded();
    let thumbnail_size = settings.thumbnail_size.clamp(64, 256);
    let state = Rc::new(RefCell::new(State {
        directory: settings.sticker_directory.filter(|p| p.is_dir()),
        groups: BTreeMap::new(),
        active: settings.active_group.clone().unwrap_or_else(|| "Все".into()),
        store,
        grid: grid.clone(),
        scroller,
        tabs,
        stack,
        empty,
        search: search.clone(),
        count,
        window: window.clone(),
        toasts,
        clear_recent: clear_recent.clone(),
        recent: settings
            .recent_stickers
            .into_iter()
            .filter(|p| p.is_file())
            .collect(),
        close_on_copy: settings.close_on_copy,
        auto_paste: settings.auto_paste,
        grid_columns: settings.grid_columns.clamp(3, 12),
        thumbnail_size,
        centered_window: settings.centered_window,
        stay_in_background: settings.stay_in_background,
        hold: settings.stay_in_background.then(|| app.hold()),
        clipboard_content: None,
        loader: Loader::start(sender),
        thumbnail_pixels: thumbnail_size * window.scale_factor().max(1),
        textures: HashMap::new(),
        thumbnails_requested: HashSet::new(),
        bound: HashMap::new(),
        animations: HashMap::new(),
        animation_cache: HashMap::new(),
        animation_bytes: 0,
        animation_order: VecDeque::new(),
        animations_requested: HashSet::new(),
        tick_scheduled: false,
        rendered_group: String::new(),
        reveal_generation: 0,
        preview: None,
    }));
    {
        let weak = Rc::downgrade(&state);
        glib::spawn_future_local(async move {
            while let Ok(loaded) = receiver.recv().await {
                let Some(state) = weak.upgrade() else { break };
                handle_loaded(&state, loaded);
            }
        });
    }
    setup_factory(&factory, &state);
    {
        let state = state.clone();
        grid.connect_activate(move |_, position| {
            let path = state
                .borrow()
                .store
                .item(position)
                .and_downcast::<gtk::StringObject>()
                .map(|item| PathBuf::from(item.string().as_str()));
            if let Some(path) = path {
                copy(&state, &path);
            }
        });
    }
    {
        let state = state.clone();
        window.connect_close_request(move |window| {
            if state.borrow().stay_in_background {
                window.set_visible(false);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
    }
    {
        let state = state.clone();
        window.connect_visible_notify(move |window| window_visibility_changed(&state, window));
    }
    {
        let state = state.clone();
        window.connect_scale_factor_notify(move |_| reset_thumbnails(&state));
    }
    chooser(&choose, &state);
    chooser(&select, &state);
    {
        let state = state.clone();
        recent.connect_clicked(move |_| {
            state.borrow_mut().active = RECENT_GROUP.into();
            save_state(&state.borrow());
            render_tabs(&state);
            render(&state);
        });
    }
    {
        let state = state.clone();
        clear_recent.connect_clicked(move |_| {
            state.borrow_mut().recent.clear();
            save_state(&state.borrow());
            render(&state);
        });
    }
    {
        let state = state.clone();
        preferences.connect_clicked(move |_| show_preferences(&state));
    }
    {
        let state = state.clone();
        refresh.connect_clicked(move |_| scan(&state));
    }
    {
        let state = state.clone();
        search.connect_search_changed(move |_| render(&state));
    }
    scan(&state);
    apply_grid(&state);
    if settings.centered_window {
        window.unmaximize();
    }
    window.present();
}

fn setup_factory(factory: &gtk::SignalListItemFactory, state: &Rc<RefCell<State>>) {
    {
        let state = state.clone();
        factory.connect_setup(move |_, item| {
            let Some(item) = item.downcast_ref::<gtk::ListItem>() else {
                return;
            };
            let picture = gtk::Picture::new();
            picture.set_content_fit(gtk::ContentFit::Contain);
            picture.set_can_shrink(true);
            // Right click opens the sticker in a large preview.
            let right_click = gtk::GestureClick::builder()
                .button(gdk::BUTTON_SECONDARY)
                .build();
            let weak_item = item.downgrade();
            let state = state.clone();
            right_click.connect_pressed(move |gesture, _, _, _| {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                let path = weak_item
                    .upgrade()
                    .and_then(|item| item.item())
                    .and_downcast::<gtk::StringObject>()
                    .map(|item| PathBuf::from(item.string().as_str()));
                if let Some(path) = path {
                    show_preview(&state, path);
                }
            });
            picture.add_controller(right_click);
            item.set_child(Some(&picture));
        });
    }
    {
        let state = state.clone();
        factory.connect_bind(move |_, item| {
            if let Some((path, picture)) = list_item_parts(item) {
                bind_tile(&state, path, &picture);
            }
        });
    }
    {
        let state = state.clone();
        factory.connect_unbind(move |_, item| {
            if let Some((path, picture)) = list_item_parts(item) {
                unbind_tile(&state, &path, &picture);
            }
        });
    }
}

fn list_item_parts(item: &glib::Object) -> Option<(PathBuf, gtk::Picture)> {
    let item = item.downcast_ref::<gtk::ListItem>()?;
    let path = item.item().and_downcast::<gtk::StringObject>()?.string();
    let picture = item.child().and_downcast::<gtk::Picture>()?;
    Some((PathBuf::from(path.as_str()), picture))
}

fn bind_tile(state: &Rc<RefCell<State>>, path: PathBuf, picture: &gtk::Picture) {
    let mut s = state.borrow_mut();
    let size = s.thumbnail_size;
    picture.set_size_request(size, size);
    let label = path
        .file_name()
        .map_or_else(|| "стикер".into(), |n| n.to_string_lossy().into_owned());
    picture.set_tooltip_text(Some(&format!("{label}\nНажмите, чтобы скопировать")));
    match s.textures.get(&path) {
        Some(texture) => picture.set_paintable(Some(texture)),
        None => {
            // A preview already in the disk cache is a small PNG: reading it
            // here is cheaper than showing an empty tile for a frame.
            let pixels = s.thumbnail_pixels;
            if let Some(texture) = thumbnail_cache_path(&path, pixels)
                .and_then(|file| gdk::Texture::from_filename(file).ok())
            {
                picture.set_paintable(Some(&texture));
                s.textures.insert(path.clone(), texture);
            } else {
                picture.set_paintable(None::<&gdk::Paintable>);
                s.thumbnails_requested.insert(path.clone());
                s.loader.push(Job::Thumbnail(path.clone(), pixels), true);
            }
        }
    }
    s.bound.insert(path.clone(), picture.downgrade());
    if is_animated_format(&path) && s.window.is_visible() {
        drop(s);
        animate_tile(state, path);
    }
}

fn unbind_tile(state: &Rc<RefCell<State>>, path: &Path, picture: &gtk::Picture) {
    let mut s = state.borrow_mut();
    let same_tile = s
        .bound
        .get(path)
        .and_then(|weak| weak.upgrade())
        .is_some_and(|bound| &bound == picture);
    if same_tile {
        s.bound.remove(path);
        s.animations.remove(path);
    }
}

/// Starts animating a bound GIF/WebP tile, decoding it on a loader thread first
/// if needed. Its cached first frame stays on screen meanwhile.
fn animate_tile(state: &Rc<RefCell<State>>, path: PathBuf) {
    let mut s = state.borrow_mut();
    if s.animations.contains_key(&path) {
        return;
    }
    let Some(frames) = s.animation_cache.get(&path).cloned() else {
        if s.animations_requested.insert(path.clone()) {
            let pixels = s.thumbnail_pixels;
            s.loader.push(Job::Animation(path, pixels, false), true);
        }
        return;
    };
    let Some(picture) = s.bound.get(&path).and_then(|weak| weak.upgrade()) else {
        return;
    };
    picture.set_paintable(Some(&frames.frames[0].0));
    let next_change = std::time::Instant::now() + frames.frames[0].1;
    s.animations.insert(
        path,
        Running {
            frames,
            index: 0,
            next_change,
        },
    );
    drop(s);
    ensure_animation_tick(state);
}

fn handle_loaded(state: &Rc<RefCell<State>>, loaded: Loaded) {
    match loaded {
        Loaded::Thumbnail(path, pixels, texture) => {
            let mut s = state.borrow_mut();
            if pixels != s.thumbnail_pixels {
                return;
            }
            let Some(texture) = texture else { return };
            if !s.animations.contains_key(&path) {
                if let Some(picture) = s.bound.get(&path).and_then(|weak| weak.upgrade()) {
                    picture.set_paintable(Some(&texture));
                }
            }
            s.textures.insert(path, texture);
        }
        Loaded::Animation(path, pixels, frames) => {
            if let Some(frames) = &frames {
                let mut s = state.borrow_mut();
                if let Some(preview) = s
                    .preview
                    .as_mut()
                    .filter(|preview| preview.path == path && preview.pixels == pixels)
                {
                    if let Some(picture) = preview.picture.upgrade() {
                        picture.set_paintable(Some(&frames.frames[0].0));
                    }
                    preview.running = Some(Running {
                        frames: Rc::new(Frames {
                            frames: frames.frames.clone(),
                            bytes: frames.bytes,
                        }),
                        index: 0,
                        next_change: std::time::Instant::now() + frames.frames[0].1,
                    });
                    drop(s);
                    ensure_animation_tick(state);
                    return;
                }
            }
            {
                let mut s = state.borrow_mut();
                if !s.animations_requested.remove(&path)
                    || !s.window.is_visible()
                    || pixels != s.thumbnail_pixels
                {
                    return;
                }
                let Some(frames) = frames else {
                    return;
                };
                s.animation_bytes += frames.bytes;
                s.animation_cache.insert(path.clone(), Rc::new(frames));
                s.animation_order.retain(|cached| cached != &path);
                s.animation_order.push_back(path.clone());
                // Evict the oldest animations that are not on screen.
                while s.animation_bytes > ANIMATION_CACHE_BYTES {
                    let Some(position) = s
                        .animation_order
                        .iter()
                        .position(|cached| !s.animations.contains_key(cached) && cached != &path)
                    else {
                        break;
                    };
                    if let Some(oldest) = s.animation_order.remove(position) {
                        if let Some(frames) = s.animation_cache.remove(&oldest) {
                            s.animation_bytes -= frames.bytes;
                        }
                    }
                }
                if !s.bound.contains_key(&path) {
                    return;
                }
            }
            animate_tile(state, path);
        }
    }
}

/// One timer drives every visible animation. It is scheduled for the nearest
/// frame change and stops entirely when nothing animates or the window is hidden.
fn ensure_animation_tick(state: &Rc<RefCell<State>>) {
    let delay = {
        let mut s = state.borrow_mut();
        let preview_running = s
            .preview
            .as_ref()
            .is_some_and(|preview| preview.running.is_some());
        if s.tick_scheduled
            || (s.animations.is_empty() && !preview_running)
            || !s.window.is_visible()
        {
            return;
        }
        s.tick_scheduled = true;
        next_frame_delay(&s)
    };
    let weak = Rc::downgrade(state);
    glib::timeout_add_local_once(delay, move || {
        if let Some(state) = weak.upgrade() {
            state.borrow_mut().tick_scheduled = false;
            advance_animations(&state);
            ensure_animation_tick(&state);
        }
    });
}

fn next_frame_delay(state: &State) -> Duration {
    let now = std::time::Instant::now();
    state
        .animations
        .values()
        .chain(state.preview.iter().filter_map(|preview| preview.running.as_ref()))
        .map(|running| running.next_change.saturating_duration_since(now))
        .min()
        .unwrap_or(Duration::from_millis(100))
        .clamp(Duration::from_millis(10), Duration::from_secs(1))
}

/// Advancing only swaps prepared textures, so animating costs the GTK thread
/// almost nothing.
fn advance_animations(state: &Rc<RefCell<State>>) {
    let s = &mut *state.borrow_mut();
    if !s.window.is_visible() {
        return;
    }
    let now = std::time::Instant::now();
    let bound = &s.bound;
    s.animations.retain(|path, running| {
        let Some(picture) = bound.get(path).and_then(|weak| weak.upgrade()) else {
            return false;
        };
        step_animation(running, &picture, now);
        true
    });
    if let Some(preview) = &mut s.preview {
        if let (Some(running), Some(picture)) = (&mut preview.running, preview.picture.upgrade()) {
            step_animation(running, &picture, now);
        }
    }
}

fn step_animation(running: &mut Running, picture: &gtk::Picture, now: std::time::Instant) {
    let start = running.index;
    while running.next_change <= now {
        running.index = (running.index + 1) % running.frames.frames.len();
        running.next_change += running.frames.frames[running.index].1;
        // After a long stall, resynchronise instead of replaying every frame.
        if now.duration_since(running.next_change) > Duration::from_secs(1) {
            running.next_change = now;
        }
    }
    if running.index != start {
        picture.set_paintable(Some(&running.frames.frames[running.index].0));
    }
}

/// Opens a sticker large, animated if it is a GIF/WebP. Clicking it, or the
/// copy button, copies it like a click in the grid.
fn show_preview(state: &Rc<RefCell<State>>, path: PathBuf) {
    let (window, placeholder, pixels) = {
        let s = state.borrow();
        let pixels = PREVIEW_SIZE * s.window.scale_factor().max(1);
        (s.window.clone(), s.textures.get(&path).cloned(), pixels)
    };
    let name = path
        .file_name()
        .map_or_else(|| "Стикер".into(), |n| n.to_string_lossy().into_owned());
    let picture = gtk::Picture::new();
    picture.set_content_fit(gtk::ContentFit::Contain);
    picture.set_size_request(PREVIEW_SIZE, PREVIEW_SIZE);
    picture.set_margin_start(12);
    picture.set_margin_end(12);
    picture.set_margin_bottom(12);
    picture.set_tooltip_text(Some("Нажмите, чтобы скопировать"));
    // Everything is decoded at exactly the preview's pixel size, so GTK does
    // not resample it. Animations start from their first frame at full quality
    // while the remaining frames are decoded.
    let still = preview_still(&path, pixels).or_else(|| {
        #[allow(deprecated)]
        decode_preview(&path, pixels).map(|pixbuf| gdk::Texture::for_pixbuf(&pixbuf))
    });
    picture.set_paintable(still.as_ref().or(placeholder.as_ref()));

    let dialog = adw::Dialog::new();
    dialog.set_title(&name);
    let toolbar = adw::ToolbarView::new();
    let header = adw::HeaderBar::new();
    let copy_button = gtk::Button::with_label("Копировать");
    copy_button.add_css_class("suggested-action");
    header.pack_start(&copy_button);
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&picture));
    dialog.set_child(Some(&toolbar));
    {
        let state = state.clone();
        let path = path.clone();
        let dialog = dialog.downgrade();
        copy_button.connect_clicked(move |_| {
            if let Some(dialog) = dialog.upgrade() {
                dialog.close();
            }
            copy(&state, &path);
        });
    }
    {
        let click = gtk::GestureClick::new();
        let copy_button = copy_button.downgrade();
        click.connect_released(move |_, _, _, _| {
            if let Some(button) = copy_button.upgrade() {
                button.emit_clicked();
            }
        });
        picture.add_controller(click);
    }
    {
        let state = state.clone();
        dialog.connect_closed(move |_| state.borrow_mut().preview = None);
    }
    {
        let mut s = state.borrow_mut();
        s.preview = Some(Preview {
            path: path.clone(),
            pixels,
            picture: picture.downgrade(),
            running: None,
        });
        if is_animated_format(&path) {
            s.loader.push_first(Job::Animation(path, pixels, true));
        }
    }
    dialog.present(Some(&window));
}

/// A hidden window keeps only its static previews: animations are released and
/// no timer runs, so the resident app uses no CPU in the background.
fn window_visibility_changed(state: &Rc<RefCell<State>>, window: &adw::ApplicationWindow) {
    if window.is_visible() {
        let animated: Vec<PathBuf> = state
            .borrow()
            .bound
            .keys()
            .filter(|path| is_animated_format(path))
            .cloned()
            .collect();
        for path in animated {
            animate_tile(state, path);
        }
    } else {
        let mut s = state.borrow_mut();
        s.animations.clear();
        s.animation_cache.clear();
        s.animation_order.clear();
        s.animation_bytes = 0;
        s.animations_requested.clear();
        let s = &*s;
        for (path, weak) in &s.bound {
            if let (Some(picture), Some(texture)) = (weak.upgrade(), s.textures.get(path)) {
                picture.set_paintable(Some(texture));
            }
        }
    }
}

/// Keeps the grid invisible until every tile on screen has its picture, then
/// shows them all in the same frame instead of one by one. Previews already in
/// memory or the disk cache are ready at once; only a sticker never opened
/// before needs decoding, and after a short limit the grid is shown anyway.
fn reveal_when_ready(state: &Rc<RefCell<State>>) {
    let (grid, generation) = {
        let mut s = state.borrow_mut();
        s.reveal_generation += 1;
        (s.grid.clone(), s.reveal_generation)
    };
    grid.set_opacity(0.0);
    let started = std::time::Instant::now();
    let weak = Rc::downgrade(state);
    grid.add_tick_callback(move |grid, _| {
        let Some(state) = weak.upgrade() else {
            return glib::ControlFlow::Break;
        };
        if state.borrow().reveal_generation != generation {
            return glib::ControlFlow::Break;
        }
        let ready = state.borrow().bound.values().all(|weak| {
            weak.upgrade()
                .is_none_or(|picture| picture.paintable().is_some())
        });
        let has_tiles = !state.borrow().bound.is_empty();
        if (ready && has_tiles) || started.elapsed() > Duration::from_millis(1500) {
            grid.set_opacity(1.0);
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    });
}

/// Queue previews for every sticker in the folder, active tab first, so that
/// switching tabs finds them already decoded. This runs once per scan.
fn prewarm_thumbnails(state: &Rc<RefCell<State>>) {
    let s = &mut *state.borrow_mut();
    let pixels = s.thumbnail_pixels;
    let active = s.groups.get(&s.active).into_iter().flatten();
    let everything = s.groups.get("Все").into_iter().flatten();
    for path in active.chain(s.recent.iter()).chain(everything) {
        if !s.textures.contains_key(path) && s.thumbnails_requested.insert(path.clone()) {
            s.loader.push(Job::Thumbnail(path.clone(), pixels), false);
        }
    }
}

/// Drops every decoded preview after the tile size or display scale changes.
fn reset_thumbnails(state: &Rc<RefCell<State>>) {
    {
        let mut s = state.borrow_mut();
        let pixels = s.thumbnail_size * s.window.scale_factor().max(1);
        if pixels == s.thumbnail_pixels && !s.textures.is_empty() {
            return;
        }
        s.thumbnail_pixels = pixels;
        s.animations.clear();
        s.animation_cache.clear();
        s.animation_order.clear();
        s.animation_bytes = 0;
        s.animations_requested.clear();
        s.loader.clear();
        s.textures.clear();
        s.thumbnails_requested.clear();
    }
    render(state);
    prewarm_thumbnails(state);
}

fn chooser(button: &gtk::Button, state: &Rc<RefCell<State>>) {
    let state = state.clone();
    button.connect_clicked(move |_| {
        let dialog = gtk::FileDialog::builder()
            .title("Папка со стикерами")
            .build();
        let window = state.borrow().window.clone();
        let state = state.clone();
        dialog.select_folder(Some(&window), gio::Cancellable::NONE, move |result| {
            if let Ok(folder) = result {
                if let Some(path) = folder.path() {
                    state.borrow_mut().directory = Some(path);
                    save_state(&state.borrow());
                    scan(&state);
                }
            }
        });
    });
}

fn show_preferences(state: &Rc<RefCell<State>>) {
    let dialog = adw::PreferencesDialog::new();
    dialog.set_title("Настройки");
    let page = adw::PreferencesPage::new();
    let group = adw::PreferencesGroup::new();
    group.set_title("Поведение");
    let close_on_copy = adw::SwitchRow::builder()
        .title("Закрыть при копировании")
        .subtitle("Скрывать окно после помещения стикера в буфер обмена")
        .build();
    close_on_copy.set_active(state.borrow().close_on_copy);
    {
        let state = state.clone();
        close_on_copy.connect_active_notify(move |row| {
            state.borrow_mut().close_on_copy = row.is_active();
            save_state(&state.borrow());
        });
    }
    group.add(&close_on_copy);
    let auto_paste = adw::SwitchRow::builder()
        .title("Вставлять автоматически")
        .subtitle("Окно скрывается, и стикер сразу вставляется в поле ввода предыдущего окна. Нужен wtype (Wayland), ydotool или xdotool (X11)")
        .build();
    auto_paste.set_active(state.borrow().auto_paste);
    {
        let state = state.clone();
        auto_paste.connect_active_notify(move |row| {
            state.borrow_mut().auto_paste = row.is_active();
            save_state(&state.borrow());
        });
    }
    group.add(&auto_paste);
    let stay = adw::SwitchRow::builder()
        .title("Оставаться в фоне")
        .subtitle("Закрытие окна только прячет его, и повторное открытие мгновенное. Ctrl+Q завершает программу")
        .build();
    stay.set_active(state.borrow().stay_in_background);
    {
        let state = state.clone();
        stay.connect_active_notify(move |row| {
            let mut s = state.borrow_mut();
            s.stay_in_background = row.is_active();
            s.hold = if row.is_active() {
                s.window.application().map(|app| app.hold())
            } else {
                None
            };
            save_state(&s);
        });
    }
    group.add(&stay);
    let grid_group = adw::PreferencesGroup::new();
    grid_group.set_title("Сетка стикеров");
    let columns = adw::SpinRow::with_range(3.0, 12.0, 1.0);
    columns.set_title("Столбцов");
    columns.set_subtitle("Фиксированное число плиток в строке");
    columns.set_value(state.borrow().grid_columns as f64);
    {
        let state = state.clone();
        columns.connect_value_notify(move |row| {
            state.borrow_mut().grid_columns = row.value() as u32;
            apply_grid(&state);
            save_state(&state.borrow());
        });
    }
    let size = adw::SpinRow::with_range(64.0, 256.0, 8.0);
    size.set_title("Размер плитки");
    size.set_subtitle("Размер превью в пикселях");
    size.set_value(state.borrow().thumbnail_size as f64);
    {
        let state = state.clone();
        size.connect_value_notify(move |row| {
            state.borrow_mut().thumbnail_size = row.value() as i32;
            save_state(&state.borrow());
            reset_thumbnails(&state);
        });
    }
    grid_group.add(&columns);
    grid_group.add(&size);
    let centered = adw::SwitchRow::builder()
        .title("Открывать компактным окном")
        .subtitle("Окно фиксированного размера: в niri и других тайловых менеджерах открывается плавающим поверх остальных")
        .build();
    centered.set_active(state.borrow().centered_window);
    {
        let state = state.clone();
        centered.connect_active_notify(move |row| {
            state.borrow_mut().centered_window = row.is_active();
            apply_window_mode(&state.borrow().window, row.is_active());
            save_state(&state.borrow());
        });
    }
    let window_group = adw::PreferencesGroup::new();
    window_group.set_title("Окно");
    window_group.add(&centered);
    page.add(&group);
    page.add(&grid_group);
    page.add(&window_group);
    dialog.add(&page);
    dialog.present(Some(&state.borrow().window));
}

/// Compact mode makes the window fixed-size. Tiling compositors such as niri
/// open fixed-size windows (minimum size == maximum size) as floating, centred
/// on top of the other windows, like a picker; regular mode tiles normally.
/// A change applies the next time the window is shown.
fn apply_window_mode(window: &adw::ApplicationWindow, compact: bool) {
    let (width, height) = if compact { COMPACT_SIZE } else { (760, 560) };
    window.set_default_size(width, height);
    window.set_resizable(!compact);
}

fn apply_grid(state: &Rc<RefCell<State>>) {
    // Changing columns can rebind tiles synchronously, so release the borrow first.
    let (grid, columns) = {
        let s = state.borrow();
        (s.grid.clone(), s.grid_columns)
    };
    grid.set_min_columns(columns);
    grid.set_max_columns(columns);
}

fn scan(state: &Rc<RefCell<State>>) {
    let groups = state
        .borrow()
        .directory
        .as_deref()
        .map(group_stickers)
        .unwrap_or_default();
    {
        let mut s = state.borrow_mut();
        s.groups = groups;
        if s.active != RECENT_GROUP && !s.groups.contains_key(&s.active) {
            s.active = "Все".into();
        }
        // Files may have changed on disk: reload previews from the disk cache.
        s.loader.clear();
        s.textures.clear();
        s.thumbnails_requested.clear();
    }
    render_tabs(state);
    render(state);
    prewarm_thumbnails(state);
}

fn group_stickers(root: &Path) -> BTreeMap<String, Vec<PathBuf>> {
    let mut groups = BTreeMap::new();
    let root_images = images(root, false);
    if !root_images.is_empty() {
        groups.insert("Корень".into(), root_images);
    }
    if let Ok(entries) = fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let list = images(&path, true);
                if !list.is_empty() {
                    groups.insert(entry.file_name().to_string_lossy().into_owned(), list);
                }
            }
        }
    }
    let mut all: Vec<PathBuf> = groups.values().flatten().cloned().collect();
    all.sort_by_key(sort_key);
    if all.is_empty() {
        BTreeMap::new()
    } else {
        let mut result = BTreeMap::new();
        result.insert("Все".into(), all);
        result.extend(groups);
        result
    }
}

fn images(dir: &Path, recursive: bool) -> Vec<PathBuf> {
    let mut result = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() && is_image(&path) {
                result.push(path);
            } else if recursive && path.is_dir() {
                result.extend(images(&path, true));
            }
        }
    }
    result.sort_by_key(sort_key);
    result
}
fn sort_key(path: &PathBuf) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}
fn is_image(path: &Path) -> bool {
    path.extension()
        .is_some_and(|x| EXTENSIONS.iter().any(|e| x.eq_ignore_ascii_case(e)))
}

fn is_animated_format(path: &Path) -> bool {
    path.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("gif") || extension.eq_ignore_ascii_case("webp")
    })
}

fn render_tabs(state: &Rc<RefCell<State>>) {
    let (tabs, groups, active) = {
        let s = state.borrow();
        (s.tabs.clone(), s.groups.clone(), s.active.clone())
    };
    while let Some(child) = tabs.first_child() {
        tabs.remove(&child);
    }
    let mut previous: Option<gtk::ToggleButton> = None;
    for (name, list) in groups {
        let button = gtk::ToggleButton::with_label(&format!("{name} ({})", list.len()));
        if let Some(previous) = &previous {
            button.set_group(Some(previous));
        }
        button.set_active(name == active);
        let state = state.clone();
        button.connect_toggled(move |button| {
            if button.is_active() && state.borrow().active != name {
                state.borrow_mut().active = name.clone();
                save_state(&state.borrow());
                render(&state);
            }
        });
        previous = Some(button.clone());
        tabs.append(&button);
    }
}

fn render(state: &Rc<RefCell<State>>) {
    let (store, scroller, stack, empty, count, window, active, shown, total, directory) = {
        let s = state.borrow();
        let query = s.search.text().trim().to_lowercase();
        let list: &[PathBuf] = if s.active == RECENT_GROUP {
            &s.recent
        } else {
            s.groups.get(&s.active).map_or(&[], Vec::as_slice)
        };
        let shown: Vec<gtk::StringObject> = list
            .iter()
            .filter(|p| {
                p.file_stem()
                    .is_some_and(|n| n.to_string_lossy().to_lowercase().contains(&query))
            })
            .map(|p| gtk::StringObject::new(&p.to_string_lossy()))
            .collect();
        (
            s.store.clone(),
            s.scroller.clone(),
            s.stack.clone(),
            s.empty.clone(),
            s.count.clone(),
            s.window.clone(),
            s.active.clone(),
            shown,
            list.len(),
            s.directory.clone(),
        )
    };
    let visible_count = shown.len();
    // Only list items change here; GTK binds tiles for the visible rows and
    // fills them from the in-memory previews.
    // Opening the window or another tab shows the grid only once it is complete.
    // Typing a search updates it in place, so it does not blink.
    let new_view = store.n_items() == 0 || state.borrow().rendered_group != active;
    state.borrow_mut().rendered_group = active.clone();
    store.splice(0, store.n_items(), &shown);
    scroller.vadjustment().set_value(0.0);
    if new_view {
        reveal_when_ready(state);
    }
    if shown.is_empty() {
        if total > 0 {
            empty.set_title("Ничего не найдено");
            empty.set_description(Some("Попробуйте изменить поисковый запрос."));
        } else if active == RECENT_GROUP {
            empty.set_title("Нет недавних стикеров");
            empty.set_description(Some("Скопированные стикеры появятся здесь."));
        } else if directory.is_some() {
            empty.set_title("В этой папке нет стикеров");
            empty.set_description(Some("Добавьте изображения или выберите другую папку."));
        }
        stack.set_visible_child_name("empty");
    } else {
        stack.set_visible_child_name("stickers");
    }
    let location = directory
        .as_ref()
        .map_or_else(|| "папка не выбрана".into(), |p| p.display().to_string());
    count.set_text(&format!(
        "{active}: {visible_count} из {total} стикеров  ·  {location}"
    ));
    let suffix = directory
        .and_then(|p| p.file_name().map(|n| format!(" — {}", n.to_string_lossy())))
        .unwrap_or_default();
    window.set_title(Some(&format!("Mem Board{suffix}")));
    state
        .borrow()
        .clear_recent
        .set_visible(active == RECENT_GROUP);
}

fn copy(state: &Rc<RefCell<State>>, path: &Path) {
    if !path.is_file() {
        state
            .borrow()
            .toasts
            .add_toast(adw::Toast::new("Файл стикера больше недоступен"));
        return;
    }

    let Some(display) = gdk::Display::default() else {
        return;
    };

    // Telegram Desktop reads pasted files through QMimeData::urls(), which
    // consumes text/uri-list. Keeping the clipboard to this format makes it
    // receive the original path and bytes instead of a decoded image.
    let uri = gio::File::for_path(path).uri();
    let uri_list = format!("{uri}\r\n");
    let provider = gdk::ContentProvider::for_bytes(
        "text/uri-list",
        &glib::Bytes::from_owned(uri_list.into_bytes()),
    );
    if display.clipboard().set_content(Some(&provider)).is_err() {
        state
            .borrow()
            .toasts
            .add_toast(adw::Toast::new("Не удалось передать файл в буфер обмена"));
        return;
    }

    let (close_on_copy, auto_paste, window) = {
        let mut state = state.borrow_mut();
        state.clipboard_content = Some(provider);
        state.recent.retain(|sticker| sticker != path);
        state.recent.insert(0, path.to_path_buf());
        state.recent.truncate(RECENT_LIMIT);
        save_state(&state);
        (state.close_on_copy, state.auto_paste, state.window.clone())
    };
    let name = path
        .file_stem()
        .map_or_else(|| "Стикер".into(), |n| n.to_string_lossy().into_owned());
    state
        .borrow()
        .toasts
        .add_toast(adw::Toast::new(&format!("Файл «{name}» передан в буфер обмена")));
    if auto_paste {
        match paste_command() {
            Some(command) => {
                // Hiding returns focus to the previous window; the key press is
                // sent once the compositor has moved focus there.
                window.set_visible(false);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(150));
                    let _ = std::process::Command::new(command[0])
                        .args(&command[1..])
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                });
                return;
            }
            None => state.borrow().toasts.add_toast(adw::Toast::new(
                "Для автовставки установите wtype (Wayland) или xdotool (X11)",
            )),
        }
    }
    // Keep the Wayland clipboard owner alive until the target app requests data.
    if close_on_copy {
        window.set_visible(false);
    }
}

/// A command that presses Ctrl+V in the focused window. wtype uses the Wayland
/// virtual keyboard protocol (niri, Sway, Hyprland…); ydotool works through
/// uinput on any session but needs its daemon; xdotool covers X11.
fn paste_command() -> Option<&'static [&'static str]> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let candidates: &[&'static [&'static str]] = if wayland {
        &[
            &["wtype", "-M", "ctrl", "v", "-m", "ctrl"],
            &["ydotool", "key", "29:1", "47:1", "47:0", "29:0"],
        ]
    } else {
        &[&["xdotool", "key", "--clearmodifiers", "ctrl+v"]]
    };
    candidates
        .iter()
        .copied()
        .find(|command| glib::find_program_in_path(command[0]).is_some())
}

fn config_path() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|p| p.join("mem-board/settings.json"))
}
fn load_settings() -> Settings {
    config_path()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}
fn save_state(state: &State) {
    if let Some(path) = config_path() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string(&Settings {
            sticker_directory: state.directory.clone(),
            recent_stickers: state.recent.clone(),
            close_on_copy: state.close_on_copy,
            auto_paste: state.auto_paste,
            grid_columns: state.grid_columns,
            thumbnail_size: state.thumbnail_size,
            centered_window: state.centered_window,
            active_group: Some(state.active.clone()),
            stay_in_background: state.stay_in_background,
        }) {
            let _ = fs::write(path, text);
        }
    }
}
