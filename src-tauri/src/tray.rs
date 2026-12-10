use std::sync::{Mutex, OnceLock};
use tauri::{
    image::Image,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    App, Emitter, Manager, PhysicalPosition,
};

/// Event emitted to the webview when the popup transitions from visible to
/// hidden. The frontend listens for this to reset transient UI state (e.g.
/// the Settings panel) so reopening starts from the list view.
pub const POPUP_HIDDEN_EVENT: &str = "popup-hidden";

// macOS uses a template-mode monochrome icon so the system can tint it based
// on menubar state (dark/light/focus). Windows and Linux taskbars don't
// support template mode — they expect a normal colored icon. Shipping two
// assets and picking at build time keeps the tray recognizable on each OS.
#[cfg(target_os = "macos")]
const TRAY_ICON_BYTES: &[u8] = include_bytes!("../icons/tray-icon.png");
#[cfg(not(target_os = "macos"))]
const TRAY_ICON_BYTES: &[u8] = include_bytes!("../icons/32x32.png");

const TRAY_ID: &str = "main";

// Badge variant is synthesised once from TRAY_ICON_BYTES at startup. When
// there are unread notifications we swap to this icon and disable template
// mode so the red dot renders red — template mode would tint it to the
// menubar's foreground color and wash the badge out.
#[cfg(target_os = "macos")]
static BADGE_ICON_BYTES: OnceLock<Vec<u8>> = OnceLock::new();

// Signed-out variant: the whole silhouette recoloured to a warning amber and
// rendered with template mode off so it shows amber on both light and dark
// menubars. Surfaces "you've been signed out" at a glance — the plain template
// icon looks identical whether you have zero items or no token at all.
#[cfg(target_os = "macos")]
static SIGNED_OUT_ICON_BYTES: OnceLock<Vec<u8>> = OnceLock::new();

// Caches (count, has_unread, signed_out) as last pushed to the tray. Swapping
// the icon is visible as a small flicker, so we only touch the tray when
// something actually changed.
#[cfg(target_os = "macos")]
static PREV_TRAY: OnceLock<Mutex<Option<(u32, bool, bool)>>> = OnceLock::new();

/// Overlay a red filled circle in the upper-right corner of the base PNG
/// and re-encode. Used only on macOS: drawn via plain `set_icon` (non-template)
/// so the red renders as red regardless of menubar dark/light mode. The
/// original silhouette is preserved — the badge may overlap it slightly at
/// the edge, which reads like a mac-native notification dot.
#[cfg(target_os = "macos")]
fn render_badged_icon_png(base_bytes: &[u8]) -> image::ImageResult<Vec<u8>> {
    let mut img = image::load_from_memory(base_bytes)?.to_rgba8();
    let (w, h) = img.dimensions();
    let cx = (w * 5 / 6) as i32;
    let cy = (h / 6) as i32;
    let badge_r = (w / 6) as i32;
    let red = image::Rgba([0xE0, 0x1B, 0x24, 0xFF]);
    let y0 = (cy - badge_r).max(0);
    let y1 = (cy + badge_r + 1).min(h as i32);
    let x0 = (cx - badge_r).max(0);
    let x1 = (cx + badge_r + 1).min(w as i32);
    for y in y0..y1 {
        for x in x0..x1 {
            let dx = x - cx;
            let dy = y - cy;
            if dx * dx + dy * dy <= badge_r * badge_r {
                img.put_pixel(x as u32, y as u32, red);
            }
        }
    }
    let mut buf = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)?;
    Ok(buf)
}

/// Recolour every non-transparent pixel of the base PNG to `rgb`, preserving
/// alpha, and re-encode. Used for the signed-out icon (template mode off so the
/// colour survives the menubar's tinting).
#[cfg(target_os = "macos")]
fn render_recolored_icon_png(base_bytes: &[u8], rgb: [u8; 3]) -> image::ImageResult<Vec<u8>> {
    let mut img = image::load_from_memory(base_bytes)?.to_rgba8();
    for px in img.pixels_mut() {
        if px.0[3] > 0 {
            px.0[0] = rgb[0];
            px.0[1] = rgb[1];
            px.0[2] = rgb[2];
        }
    }
    let mut buf = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)?;
    Ok(buf)
}

/// `signed_out` takes priority over the unread/count display: when the token is
/// gone the tray shows the amber icon + "Sign in" regardless of any stale count.
#[tauri::command]
pub fn set_tray_badge(count: u32, has_unread: bool, signed_out: bool, app: tauri::AppHandle) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };

    // macOS menubar: adjacent text next to the icon, plus a dynamic icon
    // variant that carries the unread indicator as a red dot.
    #[cfg(target_os = "macos")]
    {
        let prev = PREV_TRAY.get_or_init(|| Mutex::new(None));
        let mut prev_guard = prev.lock().expect("PREV_TRAY poisoned");
        let next = (count, has_unread, signed_out);
        if *prev_guard == Some(next) {
            return;
        }
        // The icon variant only depends on (has_unread, signed_out); skip the
        // set_icon flicker when just the count changed.
        let prev_variant = prev_guard.map(|(_, u, s)| (u, s));

        let title = if signed_out {
            Some(" Sign in".to_string())
        } else if count == 0 {
            None
        } else {
            Some(format!(" {count}"))
        };
        eprintln!(
            "[eir] set_tray_badge count={count} has_unread={has_unread} signed_out={signed_out} title={title:?}"
        );
        let _ = tray.set_title(title);

        if prev_variant != Some((has_unread, signed_out)) {
            // set_icon_templated swaps the icon and the template flag in one
            // call; plain set_icon draws it as a regular (colored) image.
            // signed_out > unread > normal.
            let (icon_bytes, as_template): (Option<&[u8]>, bool) = if signed_out {
                (SIGNED_OUT_ICON_BYTES.get().map(Vec::as_slice), false)
            } else if has_unread {
                (BADGE_ICON_BYTES.get().map(Vec::as_slice), false)
            } else {
                (Some(TRAY_ICON_BYTES), true)
            };
            if let Some(bytes) = icon_bytes {
                match Image::from_bytes(bytes) {
                    Ok(image) => {
                        let _ = if as_template {
                            tray.set_icon_templated(Some(image))
                        } else {
                            tray.set_icon(Some(image))
                        };
                    }
                    Err(err) => eprintln!("[eir] tray icon decode failed: {err}"),
                }
            }
        }

        *prev_guard = Some(next);
    }

    // Windows / Linux: no adjacent-text slot on the tray icon, so surface the
    // count + unread / signed-out state through the hover tooltip instead.
    #[cfg(not(target_os = "macos"))]
    {
        let tooltip = if signed_out {
            "eir — signed out · click to sign in".to_string()
        } else if count == 0 {
            "eir".to_string()
        } else if has_unread {
            format!("eir — {count} (unread)")
        } else {
            format!("eir — {count}")
        };
        let _ = tray.set_tooltip(Some(&tooltip));
    }
}

/// Toggle the popup window. If visible, hide it. If hidden, position it
/// near the tray icon and show it.
///
/// All NSWindow-mutating work is dispatched onto the main thread. The tray
/// click path is already on the main thread so this is a no-op hop, but
/// the global-shortcut handler runs on the shortcut listener thread and
/// must cross over — calling `set_position` / `set_size` / `show` directly
/// from that thread risks each call being queued onto the main thread
/// individually, which can reorder operations. Wrapping the whole sequence
/// in a single main-thread closure makes the ordering deterministic.
pub fn toggle_popup(app: &tauri::AppHandle) {
    let app_handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        toggle_popup_on_main(&app_handle);
    });
}

/// Show the popup without the toggle behaviour. Clicking the "update
/// available" notification invokes this to land the user on the update banner;
/// [`toggle_popup`] would hide the popup whenever it happened to be open
/// already, which from a notification click reads as the click doing nothing.
#[tauri::command]
pub fn show_popup(app: tauri::AppHandle) {
    let app_handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Some(window) = app_handle.get_webview_window("main") else {
            return;
        };
        // Only re-position while hidden: moving a window the user is already
        // looking at makes it jump for no reason.
        if !window.is_visible().unwrap_or(false) {
            position_near_tray(&app_handle, &window);
        }
        let _ = window.show();
        let _ = window.set_focus();
    });
}

fn toggle_popup_on_main(app: &tauri::AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    if window.is_visible().unwrap_or(false) {
        let _ = window.hide();
        let _ = app.emit(POPUP_HIDDEN_EVENT, ());
        return;
    }
    position_near_tray(app, &window);
    let _ = window.show();
    let _ = window.set_focus();
}

/// Pick the monitor whose bounds contain the given point, falling back to
/// the window's current monitor, then primary, then the first available.
///
/// `window.current_monitor()` alone is unreliable in multi-monitor setups:
/// it returns whichever monitor the window was last shown on, so if the
/// popup was previously open on the main monitor and the user clicks the
/// tray on a secondary monitor, the returned bounds describe the *wrong*
/// screen and the popup snaps to the edge of the main monitor instead of
/// appearing under the tray icon the user actually clicked.
fn monitor_containing(window: &tauri::WebviewWindow, x: i32, y: i32) -> Option<tauri::Monitor> {
    let monitors = window.available_monitors().ok().unwrap_or_default();
    if let Some(m) = monitors.iter().find(|m| {
        let p = m.position();
        let s = m.size();
        let left = p.x;
        let right = p.x + s.width as i32;
        let top = p.y;
        let bottom = p.y + s.height as i32;
        x >= left && x < right && y >= top && y < bottom
    }) {
        return Some(m.clone());
    }
    window
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| window.primary_monitor().ok().flatten())
        .or_else(|| monitors.into_iter().next())
}

fn position_near_tray(app: &tauri::AppHandle, window: &tauri::WebviewWindow) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    let Ok(Some(rect)) = tray.rect() else {
        return;
    };

    let (tray_x, tray_y, tray_w, tray_h) = match (rect.position, rect.size) {
        (tauri::Position::Physical(p), tauri::Size::Physical(s)) => {
            (p.x, p.y, s.width as i32, s.height as i32)
        }
        (tauri::Position::Logical(p), tauri::Size::Logical(s)) => {
            (p.x as i32, p.y as i32, s.width as i32, s.height as i32)
        }
        _ => return,
    };

    let win_size = window.outer_size().unwrap_or_default();
    let popup_width = win_size.width as i32;
    let current_popup_height = win_size.height as i32;

    // Pick the monitor that physically contains the tray icon — not whichever
    // monitor the window happens to be sitting on. Matches the user's click.
    let tray_center_x = tray_x + tray_w / 2;
    let tray_center_y = tray_y + tray_h / 2;
    let monitor = monitor_containing(window, tray_center_x, tray_center_y);
    let (monitor_top, monitor_bottom, monitor_left, monitor_right) = match monitor.as_ref() {
        Some(m) => {
            let pos = m.position();
            let size = m.size();
            (
                pos.y,
                pos.y + size.height as i32,
                pos.x,
                pos.x + size.width as i32,
            )
        }
        None => (0, i32::MAX, 0, i32::MAX),
    };

    // Decide above vs below: tray closer to the top of the monitor → drop the
    // popup below it (macOS menubar). Tray closer to the bottom → raise the
    // popup above it (Windows taskbar / KDE default).
    let monitor_mid_y = monitor_top + (monitor_bottom - monitor_top) / 2;
    let open_below = tray_center_y < monitor_mid_y;

    // Compute the target size first — no side effects yet. On macOS we take
    // advantage of having the tray at the top to grow the popup to fill most
    // of the screen height. On Windows/Linux the tray isn't consistently at
    // one edge, so we stick with the current size.
    #[cfg(target_os = "macos")]
    let target_height = match monitor.as_ref() {
        Some(m) => {
            let dock_margin = (80.0 * m.scale_factor()) as i32;
            let bottom = monitor_top + m.size().height as i32;
            let top_if_below = tray_y + tray_h + 8;
            (bottom - top_if_below - dock_margin).max(400)
        }
        None => current_popup_height,
    };
    #[cfg(not(target_os = "macos"))]
    let target_height = current_popup_height;

    let popup_top = if open_below {
        tray_y + tray_h + 8
    } else {
        // Subtract the target height; fall back to tray_y - 8 if we can't
        // determine a reasonable anchor.
        (tray_y - target_height - 8).max(monitor_top + 8)
    };

    let mut x = tray_center_x - popup_width / 2;
    // Keep the window fully on the target monitor.
    let max_x = monitor_right - popup_width - 8;
    let min_x = monitor_left + 8;
    if x > max_x {
        x = max_x;
    }
    if x < min_x {
        x = min_x;
    }

    // Apply in an order that avoids a cross-monitor flash. The window is
    // still hidden here, but on macOS `set_size` resolves against whichever
    // screen the NSWindow is currently anchored to — typically the monitor
    // where it was last shown. If we size first, show() briefly renders the
    // resized window on the *old* monitor before our position update moves
    // it, which the user sees as a flicker. Setting the position first
    // anchors the window to the target monitor so the resize happens in the
    // right context; a second set_position call after set_size covers any
    // implicit origin adjustment macOS may perform when the frame grows.
    let _ = window.set_position(PhysicalPosition { x, y: popup_top });
    let _ = window.set_size(tauri::PhysicalSize {
        width: popup_width as u32,
        height: target_height as u32,
    });
    let _ = window.set_position(PhysicalPosition { x, y: popup_top });
}

pub fn setup(app: &App) -> tauri::Result<()> {
    let quit_item = MenuItem::with_id(app, "quit", "Quit eir", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&quit_item])?;

    // Synthesise the unread-badge variant once at startup. If rendering fails
    // we fall back to the plain icon — the visual cue is lost but the tray
    // still functions.
    #[cfg(target_os = "macos")]
    {
        let _ = BADGE_ICON_BYTES.set(render_badged_icon_png(TRAY_ICON_BYTES).unwrap_or_else(
            |err| {
                eprintln!("[eir] badge icon render failed: {err}");
                TRAY_ICON_BYTES.to_vec()
            },
        ));
        // Warning amber (#F58A1F) recolour for the signed-out state.
        let _ = SIGNED_OUT_ICON_BYTES.set(
            render_recolored_icon_png(TRAY_ICON_BYTES, [0xF5, 0x8A, 0x1F]).unwrap_or_else(|err| {
                eprintln!("[eir] signed-out icon render failed: {err}");
                TRAY_ICON_BYTES.to_vec()
            }),
        );
    }

    let tray_icon = Image::from_bytes(TRAY_ICON_BYTES)?;
    // Template mode is a macOS concept (NSImage tinting to match menubar
    // appearance). Other platforms render the icon as-is.
    #[cfg(target_os = "macos")]
    let builder = TrayIconBuilder::with_id(TRAY_ID).icon_templated(tray_icon);
    #[cfg(not(target_os = "macos"))]
    let builder = TrayIconBuilder::with_id(TRAY_ID).icon(tray_icon);

    builder
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| {
            if event.id.as_ref() == "quit" {
                app.exit(0);
            }
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                toggle_popup(tray.app_handle());
            }
        })
        .build(app)?;

    Ok(())
}
