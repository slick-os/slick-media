use std::cell::{Cell, RefCell};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::Duration;

use gtk4::gdk::{self, Key, MemoryFormat, MemoryTexture, Texture};
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, ContentFit, CssProvider,
    EventControllerKey, EventControllerScroll, EventControllerScrollFlags, GestureDrag, Label,
    Orientation, Overlay, Picture, PolicyType, ScrolledWindow, Video,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum MediaKind {
    Image,
    Gif,
    Video,
}

fn media_kind(path: &Path) -> Option<MediaKind> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "svg" | "ico" => Some(MediaKind::Image),
        "gif" => Some(MediaKind::Gif),
        "mp4" | "webm" | "mkv" | "mov" | "avi" | "m4v" => Some(MediaKind::Video),
        _ => None,
    }
}

fn collect_siblings(path: &Path) -> (Vec<PathBuf>, usize) {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let mut items: Vec<PathBuf> = fs::read_dir(parent)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok().map(|x| x.path()))
        .filter(|p| p.is_file() && media_kind(p).is_some())
        .collect();
    items.sort_by(|a, b| {
        a.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase()
            .cmp(&b.file_name().unwrap_or_default().to_string_lossy().to_lowercase())
    });

    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let idx = items
        .iter()
        .position(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()) == canon)
        .unwrap_or(0);
    if items.is_empty() {
        items.push(path.to_path_buf());
    }
    (items, idx)
}

struct ViewerState {
    items: Vec<PathBuf>,
    index: usize,
    zoom: f64,
    fit: bool,
    base_size: Option<(i32, i32)>,
    gif_timer: Option<glib::SourceId>,
    stage: GtkBox,
    title_lbl: Label,
    meta_lbl: Label,
    zoom_lbl: Label,
    prev_btn: Button,
    next_btn: Button,
    zoom_out_btn: Button,
    fit_btn: Button,
    zoom_in_btn: Button,
    wall_btn: Button,
    active_pic: Option<Picture>,
}

impl ViewerState {
    fn stop_gif(&mut self) {
        if let Some(src) = self.gif_timer.take() {
            src.remove();
        }
    }

    fn current_path(&self) -> &PathBuf {
        &self.items[self.index]
    }
}

fn load_current(st_rc: &Rc<RefCell<ViewerState>>) {
    let (path, idx, total) = {
        let mut st = st_rc.borrow_mut();
        st.stop_gif();
        st.active_pic = None;
        st.fit = true;
        st.zoom = 1.0;
        st.base_size = None;
        while let Some(c) = st.stage.first_child() {
            st.stage.remove(&c);
        }
        (st.current_path().clone(), st.index, st.items.len())
    };

    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("Media")
        .to_string();

    let kind = media_kind(&path).unwrap_or(MediaKind::Image);

    {
        let st = st_rc.borrow();
        st.title_lbl.set_text(&name);
        st.prev_btn.set_sensitive(idx > 0);
        st.next_btn.set_sensitive(idx + 1 < total);
        let is_img = kind != MediaKind::Video;
        st.zoom_out_btn.set_sensitive(is_img);
        st.fit_btn.set_sensitive(is_img);
        st.zoom_in_btn.set_sensitive(is_img);
        st.wall_btn.set_visible(kind == MediaKind::Image);
        st.zoom_lbl.set_text(if is_img { "Fit" } else { "Video" });
    }

    match kind {
        MediaKind::Image => match Texture::from_file(&gio::File::for_path(&path)) {
            Ok(tex) => {
                let w = tex.width();
                let h = tex.height();
                let pic = Picture::for_paintable(&tex);
                pic.set_can_shrink(true);
                pic.set_content_fit(ContentFit::Contain);
                pic.set_hexpand(true);
                pic.set_vexpand(true);

                let scroll = make_scroller(&pic);
                let st = st_rc.borrow_mut();
                st.meta_lbl.set_text(&format!("{} / {}  •  {}×{}", idx + 1, total, w, h));
                st.stage.append(&scroll);
                drop(st);
                let mut st = st_rc.borrow_mut();
                st.base_size = Some((w, h));
                st.active_pic = Some(pic);
            }
            Err(e) => {
                show_error(st_rc, &format!("Cannot open image:\n{e}"));
            }
        },
        MediaKind::Gif => match load_gif_frames(&path) {
            Ok((frames, w, h)) => {
                let pic = Picture::for_paintable(&frames[0].0);
                pic.set_can_shrink(true);
                pic.set_content_fit(ContentFit::Contain);
                pic.set_hexpand(true);
                pic.set_vexpand(true);

                let scroll = make_scroller(&pic);
                {
                    let mut st = st_rc.borrow_mut();
                    st.meta_lbl
                        .set_text(&format!("{} / {}  •  {}×{} GIF", idx + 1, total, w, h));
                    st.stage.append(&scroll);
                    st.base_size = Some((w as i32, h as i32));
                    st.active_pic = Some(pic.clone());
                }

                if frames.len() > 1 {
                    let frame_idx = Rc::new(Cell::new(0usize));
                    let frames_rc = Rc::new(frames);
                    let delay = frames_rc[0].1;
                    schedule_gif_tick(st_rc, &pic, &frames_rc, &frame_idx, delay);
                }
            }
            Err(e) => {
                show_error(st_rc, &format!("Cannot open GIF:\n{e}"));
            }
        },
        MediaKind::Video => {
            let file = gio::File::for_path(&path);
            let video = Video::for_file(Some(&file));
            video.set_autoplay(true);
            video.set_loop(true);
            video.set_hexpand(true);
            video.set_vexpand(true);

            let st = st_rc.borrow();
            st.meta_lbl.set_text(&format!("{} / {}  •  Video", idx + 1, total));
            st.stage.append(&video);
        }
    }
}

fn schedule_gif_tick(
    st_rc: &Rc<RefCell<ViewerState>>,
    pic: &Picture,
    frames: &Rc<Vec<(MemoryTexture, u64)>>,
    frame_idx: &Rc<Cell<usize>>,
    ms: u64,
) {
    let st_weak = Rc::downgrade(st_rc);
    let pic_c = pic.clone();
    let frames_c = Rc::clone(frames);
    let fi_c = Rc::clone(frame_idx);
    let src = glib::timeout_add_local_once(Duration::from_millis(ms), move || {
        let next = (fi_c.get() + 1) % frames_c.len();
        fi_c.set(next);
        pic_c.set_paintable(Some(&frames_c[next].0));
        if let Some(st_r) = st_weak.upgrade() {
            schedule_gif_tick(&st_r, &pic_c, &frames_c, &fi_c, frames_c[next].1);
        }
    });
    st_rc.borrow_mut().gif_timer = Some(src);
}

fn make_scroller(pic: &Picture) -> ScrolledWindow {
    let scroll = ScrolledWindow::new();
    scroll.set_policy(PolicyType::Automatic, PolicyType::Automatic);
    scroll.set_hexpand(true);
    scroll.set_vexpand(true);
    scroll.set_child(Some(pic));

    let drag = GestureDrag::new();
    drag.set_button(1);
    let start_pos = Rc::new(Cell::new((0.0_f64, 0.0_f64)));

    let sc_b = scroll.clone();
    let sp_b = Rc::clone(&start_pos);
    drag.connect_drag_begin(move |_, _, _| {
        let h = sc_b.hadjustment().value();
        let v = sc_b.vadjustment().value();
        sp_b.set((h, v));
        sc_b.set_cursor_from_name(Some("grabbing"));
    });

    let sc_u = scroll.clone();
    let sp_u = Rc::clone(&start_pos);
    drag.connect_drag_update(move |_, dx, dy| {
        let (sh, sv) = sp_u.get();
        sc_u.hadjustment().set_value(sh - dx);
        sc_u.vadjustment().set_value(sv - dy);
    });

    let sc_e = scroll.clone();
    drag.connect_drag_end(move |_, _, _| {
        sc_e.set_cursor_from_name(None);
    });

    scroll.add_controller(drag);
    scroll
}

fn show_error(st_rc: &Rc<RefCell<ViewerState>>, msg: &str) {
    let lbl = Label::new(Some(msg));
    lbl.add_css_class("media-error");
    lbl.set_halign(Align::Center);
    lbl.set_valign(Align::Center);
    st_rc.borrow().stage.append(&lbl);
}

fn apply_zoom(st_rc: &Rc<RefCell<ViewerState>>, fit: bool, zoom: f64) {
    let mut st = st_rc.borrow_mut();
    st.fit = fit;
    st.zoom = zoom.clamp(0.2, 4.0);
    let Some(pic) = st.active_pic.clone() else {
        return;
    };
    if st.fit {
        pic.set_size_request(-1, -1);
        pic.set_can_shrink(true);
        pic.set_content_fit(ContentFit::Contain);
        st.zoom_lbl.set_text("Fit");
    } else if let Some((w, h)) = st.base_size {
        let zw = ((w as f64) * st.zoom).round().max(1.0) as i32;
        let zh = ((h as f64) * st.zoom).round().max(1.0) as i32;
        pic.set_can_shrink(false);
        pic.set_content_fit(ContentFit::Fill);
        pic.set_size_request(zw, zh);
        st.zoom_lbl.set_text(&format!("{}%", (st.zoom * 100.0).round() as i32));
    }
}

fn load_gif_frames(path: &Path) -> Result<(Vec<(MemoryTexture, u64)>, u16, u16), String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut opts = gif::DecodeOptions::new();
    opts.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = opts.read_info(file).map_err(|e| e.to_string())?;
    let w = decoder.width();
    let h = decoder.height();
    let mut canvas = vec![0u8; (w as usize) * (h as usize) * 4];
    let mut frames = Vec::new();

    while let Some(frame) = decoder.read_next_frame().map_err(|e| e.to_string())? {
        let fw = frame.width as usize;
        let fh = frame.height as usize;
        let fx = frame.left as usize;
        let fy = frame.top as usize;
        for row in 0..fh {
            if fy + row >= h as usize {
                break;
            }
            for col in 0..fw {
                if fx + col >= w as usize {
                    break;
                }
                let si = (row * fw + col) * 4;
                let di = ((fy + row) * (w as usize) + (fx + col)) * 4;
                let a = frame.buffer[si + 3];
                if a > 0 {
                    canvas[di..di + 4].copy_from_slice(&frame.buffer[si..si + 4]);
                }
            }
        }
        let bytes = glib::Bytes::from(&canvas);
        let tex = MemoryTexture::new(
            w as i32,
            h as i32,
            MemoryFormat::R8g8b8a8,
            &bytes,
            (w as usize) * 4,
        );
        let delay_ms = (frame.delay as u64 * 10).max(40);
        frames.push((tex, delay_ms));
    }

    if frames.is_empty() {
        return Err("GIF contains no frames".to_string());
    }
    Ok((frames, w, h))
}

fn apply_wallpaper(path: &Path) {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(".config")
        });
    let dir = base.join("slickos");
    let _ = fs::create_dir_all(&dir);
    let p_str = path.to_string_lossy();
    let _ = fs::write(dir.join("wallpaper"), format!("{p_str}\n"));
    let escaped = p_str.replace('\'', "'\\''");
    let cmd = format!(
        "pkill -x swaybg 2>/dev/null || true; nohup swaybg -i '{escaped}' -m fill >/dev/null 2>&1 &"
    );
    let _ = Command::new("sh").args(["-c", &cmd]).spawn();
}

fn load_theme() {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(".config")
        });
    let is_light = fs::read_to_string(base.join("slickos/theme"))
        .unwrap_or_default()
        .trim()
        == "light";
    if let Some(settings) = gtk4::Settings::default() {
        settings.set_gtk_application_prefer_dark_theme(!is_light);
    }
    let provider = CssProvider::new();
    provider.load_from_string(if is_light {
        include_str!("style_light.css")
    } else {
        include_str!("style.css")
    });
    if let Some(display) = gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

fn build_ui(app: &Application, start_path: PathBuf) {
    load_theme();

    let (items, index) = collect_siblings(&start_path);

    let win = ApplicationWindow::builder()
        .application(app)
        .title("SlickMedia")
        .default_width(920)
        .default_height(640)
        .build();
    win.add_css_class("media-win");

    let root = GtkBox::new(Orientation::Vertical, 0);

    let topbar = GtkBox::new(Orientation::Horizontal, 12);
    topbar.add_css_class("media-topbar");
    let title_lbl = Label::new(Some("SlickMedia"));
    title_lbl.add_css_class("media-title");
    title_lbl.set_halign(Align::Start);
    title_lbl.set_hexpand(true);
    title_lbl.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    let meta_lbl = Label::new(None);
    meta_lbl.add_css_class("media-meta");
    topbar.append(&title_lbl);
    topbar.append(&meta_lbl);
    root.append(&topbar);

    let stage = GtkBox::new(Orientation::Vertical, 0);
    stage.set_hexpand(true);
    stage.set_vexpand(true);

    let pill = GtkBox::new(Orientation::Horizontal, 6);
    pill.add_css_class("media-pill-bar");
    pill.set_halign(Align::Center);
    pill.set_valign(Align::End);
    pill.set_margin_bottom(18);

    let prev_btn = Button::with_label("◀");
    prev_btn.add_css_class("media-btn");
    let zoom_out_btn = Button::with_label("−");
    zoom_out_btn.add_css_class("media-btn");
    let zoom_lbl = Label::new(Some("Fit"));
    zoom_lbl.add_css_class("media-zoom-lbl");
    zoom_lbl.set_justify(gtk4::Justification::Center);
    let fit_btn = Button::with_label("Fit");
    fit_btn.add_css_class("media-btn");
    let zoom_in_btn = Button::with_label("+");
    zoom_in_btn.add_css_class("media-btn");
    let next_btn = Button::with_label("▶");
    next_btn.add_css_class("media-btn");
    let wall_btn = Button::with_label("Set Wallpaper");
    wall_btn.add_css_class("media-btn");

    pill.append(&prev_btn);
    pill.append(&zoom_out_btn);
    pill.append(&zoom_lbl);
    pill.append(&fit_btn);
    pill.append(&zoom_in_btn);
    pill.append(&next_btn);
    pill.append(&wall_btn);

    let overlay = Overlay::new();
    overlay.set_hexpand(true);
    overlay.set_vexpand(true);
    overlay.set_child(Some(&stage));
    overlay.add_overlay(&pill);
    root.append(&overlay);
    win.set_child(Some(&root));

    let state = Rc::new(RefCell::new(ViewerState {
        items,
        index,
        zoom: 1.0,
        fit: true,
        base_size: None,
        gif_timer: None,
        stage,
        title_lbl,
        meta_lbl,
        zoom_lbl,
        prev_btn: prev_btn.clone(),
        next_btn: next_btn.clone(),
        zoom_out_btn: zoom_out_btn.clone(),
        fit_btn: fit_btn.clone(),
        zoom_in_btn: zoom_in_btn.clone(),
        wall_btn: wall_btn.clone(),
        active_pic: None,
    }));

    load_current(&state);

    let st_prev = Rc::clone(&state);
    prev_btn.connect_clicked(move |_| {
        {
            let mut st = st_prev.borrow_mut();
            if st.index > 0 {
                st.index -= 1;
            } else {
                return;
            }
        }
        load_current(&st_prev);
    });

    let st_next = Rc::clone(&state);
    next_btn.connect_clicked(move |_| {
        {
            let mut st = st_next.borrow_mut();
            if st.index + 1 < st.items.len() {
                st.index += 1;
            } else {
                return;
            }
        }
        load_current(&st_next);
    });

    let st_zin = Rc::clone(&state);
    zoom_in_btn.connect_clicked(move |_| {
        let cur = if st_zin.borrow().fit {
            1.0
        } else {
            st_zin.borrow().zoom
        };
        apply_zoom(&st_zin, false, cur + 0.25);
    });

    let st_zout = Rc::clone(&state);
    zoom_out_btn.connect_clicked(move |_| {
        let cur = if st_zout.borrow().fit {
            1.0
        } else {
            st_zout.borrow().zoom
        };
        apply_zoom(&st_zout, false, cur - 0.25);
    });

    let st_fit = Rc::clone(&state);
    fit_btn.connect_clicked(move |_| {
        apply_zoom(&st_fit, true, 1.0);
    });

    let st_wall = Rc::clone(&state);
    wall_btn.connect_clicked(move |_| {
        let p = st_wall.borrow().current_path().clone();
        apply_wallpaper(&p);
    });

    let scroll_ctrl = EventControllerScroll::new(EventControllerScrollFlags::VERTICAL);
    let st_scr = Rc::clone(&state);
    scroll_ctrl.connect_scroll(move |_, _, dy| {
        if st_scr.borrow().active_pic.is_none() {
            return glib::Propagation::Proceed;
        }
        let cur = if st_scr.borrow().fit {
            1.0
        } else {
            st_scr.borrow().zoom
        };
        let delta = if dy < 0.0 { 0.15 } else { -0.15 };
        apply_zoom(&st_scr, false, cur + delta);
        glib::Propagation::Stop
    });
    win.add_controller(scroll_ctrl);

    let keys = EventControllerKey::new();
    let st_k = Rc::clone(&state);
    let win_k = win.clone();
    keys.connect_key_pressed(move |_, key, _, _| match key {
        Key::Escape => {
            win_k.close();
            glib::Propagation::Stop
        }
        Key::Left => {
            {
                let mut st = st_k.borrow_mut();
                if st.index > 0 {
                    st.index -= 1;
                } else {
                    return glib::Propagation::Stop;
                }
            }
            load_current(&st_k);
            glib::Propagation::Stop
        }
        Key::Right => {
            {
                let mut st = st_k.borrow_mut();
                if st.index + 1 < st.items.len() {
                    st.index += 1;
                } else {
                    return glib::Propagation::Stop;
                }
            }
            load_current(&st_k);
            glib::Propagation::Stop
        }
        Key::plus | Key::equal | Key::KP_Add => {
            let cur = if st_k.borrow().fit {
                1.0
            } else {
                st_k.borrow().zoom
            };
            apply_zoom(&st_k, false, cur + 0.25);
            glib::Propagation::Stop
        }
        Key::minus | Key::KP_Subtract => {
            let cur = if st_k.borrow().fit {
                1.0
            } else {
                st_k.borrow().zoom
            };
            apply_zoom(&st_k, false, cur - 0.25);
            glib::Propagation::Stop
        }
        Key::_0 | Key::KP_0 => {
            apply_zoom(&st_k, true, 1.0);
            glib::Propagation::Stop
        }
        _ => glib::Propagation::Proceed,
    });
    win.add_controller(keys);

    win.present();
}

fn main() -> glib::ExitCode {
    let path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    let app = Application::builder()
        .application_id("org.slickos.Media")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();

    let p_rc = Rc::new(RefCell::new(Some(path)));
    let p_act = Rc::clone(&p_rc);
    app.connect_activate(move |app| {
        if let Some(p) = p_act.borrow_mut().take() {
            build_ui(app, p);
        }
    });

    app.run_with_args::<&str>(&[])
}
