// src/lib.rs
// Smooth slide-up / slide-down animator for Waybar on Hyprland (GTK3 + gtk-layer-shell).
// Intercepts only stable C ABI functions in libgtk-layer-shell and libgtk-3 when Waybar
// runs in non-exclusive autohide overlay mode, animating margin + opacity smoothly at ~120fps
// without ever reserving exclusive space or resizing/flashing application windows.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_char, c_double, c_int, c_uint, c_void, CStr, CString};
use std::time::Instant;

// GtkLayerShellLayer enum values (libgtk-layer-shell 0.x C ABI)
const LAYER_BOTTOM: c_int = 1;
const LAYER_TOP: c_int = 2;

// GtkLayerShellEdge enum values (libgtk-layer-shell 0.x C ABI)
const EDGE_TOP: c_int = 2;
const EDGE_BOTTOM: c_int = 3;

const SLIDE_IN_MS: f64 = 220.0;
const SLIDE_OUT_MS: f64 = 180.0;
const FRAME_INTERVAL_MS: c_uint = 8; // ~120fps
const DEFAULT_BAR_HEIGHT: c_int = 48;
const EXTRA_OFFSCREEN_PX: c_int = 10;

type GtkWindow = c_void;
type GtkWidget = c_void;
type GBoolean = c_int;
type GSourceFunc = unsafe extern "C" fn(*mut c_void) -> GBoolean;

type FnInitForWindow = unsafe extern "C" fn(*mut GtkWindow);
type FnSetAnchor = unsafe extern "C" fn(*mut GtkWindow, c_int, GBoolean);
type FnSetMargin = unsafe extern "C" fn(*mut GtkWindow, c_int, c_int);
type FnSetLayer = unsafe extern "C" fn(*mut GtkWindow, c_int);
type FnSetExclusiveZone = unsafe extern "C" fn(*mut GtkWindow, c_int);
type FnAutoExclusiveZone = unsafe extern "C" fn(*mut GtkWindow);
type FnTryForceCommit = unsafe extern "C" fn(*mut GtkWindow);
type FnWindowSetOpacity = unsafe extern "C" fn(*mut GtkWindow, c_double);
type FnWidgetSetOpacity = unsafe extern "C" fn(*mut GtkWidget, c_double);
type FnWidgetGetAllocatedHeight = unsafe extern "C" fn(*mut GtkWidget) -> c_int;
type FnWidgetQueueDraw = unsafe extern "C" fn(*mut GtkWidget);
type FnTimeoutAdd = unsafe extern "C" fn(c_uint, GSourceFunc, *mut c_void) -> c_uint;
type FnSourceRemove = unsafe extern "C" fn(c_uint) -> GBoolean;

struct Symbols {
    init_for_window: Option<FnInitForWindow>,
    set_anchor: Option<FnSetAnchor>,
    set_margin: Option<FnSetMargin>,
    set_layer: Option<FnSetLayer>,
    set_exclusive_zone: Option<FnSetExclusiveZone>,
    auto_exclusive_zone: Option<FnAutoExclusiveZone>,
    try_force_commit: Option<FnTryForceCommit>,
    window_set_opacity: Option<FnWindowSetOpacity>,
    widget_set_opacity: Option<FnWidgetSetOpacity>,
    widget_get_allocated_height: Option<FnWidgetGetAllocatedHeight>,
    widget_queue_draw: Option<FnWidgetQueueDraw>,
    timeout_add: Option<FnTimeoutAdd>,
    source_remove: Option<FnSourceRemove>,
}

unsafe fn resolve<T>(name: &[u8]) -> Option<T> {
    let ptr = libc::dlsym(libc::RTLD_NEXT, name.as_ptr() as *const c_char);
    if ptr.is_null() {
        None
    } else {
        Some(std::mem::transmute_copy(&ptr))
    }
}

impl Symbols {
    fn load() -> Self {
        unsafe {
            Self {
                init_for_window: resolve(b"gtk_layer_init_for_window\0"),
                set_anchor: resolve(b"gtk_layer_set_anchor\0"),
                set_margin: resolve(b"gtk_layer_set_margin\0"),
                set_layer: resolve(b"gtk_layer_set_layer\0"),
                set_exclusive_zone: resolve(b"gtk_layer_set_exclusive_zone\0"),
                auto_exclusive_zone: resolve(b"gtk_layer_auto_exclusive_zone_enable\0"),
                try_force_commit: resolve(b"gtk_layer_try_force_commit\0"),
                window_set_opacity: resolve(b"gtk_window_set_opacity\0"),
                widget_set_opacity: resolve(b"gtk_widget_set_opacity\0"),
                widget_get_allocated_height: resolve(b"gtk_widget_get_allocated_height\0"),
                widget_queue_draw: resolve(b"gtk_widget_queue_draw\0"),
                timeout_add: resolve(b"g_timeout_add\0"),
                source_remove: resolve(b"g_source_remove\0"),
            }
        }
    }
}

struct BarState {
    win: usize,
    created_at: Instant,
    anchor_top: bool,
    anchor_bottom: bool,
    base_margin_top: c_int,
    base_margin_bottom: c_int,
    is_exclusive: bool,
    has_ever_shown: bool,
    target_visible: bool,
    target_layer: c_int,
    // 0.0 = fully hidden off-screen, 1.0 = fully visible at base margin
    progress: f64,
    start_progress: f64,
    anim_start: Instant,
    anim_duration_ms: f64,
    timer_id: c_uint,
}

impl BarState {
    fn new(win: usize) -> Self {
        Self {
            win,
            created_at: Instant::now(),
            anchor_top: false,
            anchor_bottom: true,
            base_margin_top: 0,
            base_margin_bottom: 0,
            is_exclusive: false,
            has_ever_shown: false,
            target_visible: false,
            target_layer: LAYER_TOP,
            progress: 0.0,
            start_progress: 0.0,
            anim_start: Instant::now(),
            anim_duration_ms: SLIDE_IN_MS,
            timer_id: 0,
        }
    }

    fn slide_edge(&self) -> c_int {
        if self.anchor_top && !self.anchor_bottom {
            EDGE_TOP
        } else {
            EDGE_BOTTOM
        }
    }

    fn base_margin(&self) -> c_int {
        if self.slide_edge() == EDGE_TOP {
            self.base_margin_top
        } else {
            self.base_margin_bottom
        }
    }

    fn slide_distance(&self, syms: &Symbols) -> c_int {
        let h = if let Some(f) = syms.widget_get_allocated_height {
            unsafe { f(self.win as *mut GtkWidget) }
        } else {
            0
        };
        let effective_h = if h > 10 && h < 300 {
            h
        } else {
            DEFAULT_BAR_HEIGHT
        };
        effective_h + EXTRA_OFFSCREEN_PX
    }
}

struct GlobalState {
    syms: Symbols,
    bars: HashMap<usize, BarState>,
    in_internal_call: bool,
    env_cleaned: bool,
}

thread_local! {
    static STATE: RefCell<Option<GlobalState>> = const { RefCell::new(None) };
}

/// Remove libwaybar_slide.so from LD_PRELOAD so child processes spawned by Waybar
/// (terminals, wlogout, audio popup, browsers, etc.) never inherit this preload library.
fn clean_ld_preload() {
    unsafe {
        let key = b"LD_PRELOAD\0".as_ptr() as *const c_char;
        let val_ptr = libc::getenv(key);
        if val_ptr.is_null() {
            return;
        }
        let Ok(val_str) = CStr::from_ptr(val_ptr).to_str() else {
            return;
        };
        let remaining: Vec<&str> = val_str
            .split(|c| c == ':' || c == ' ')
            .filter(|entry| !entry.is_empty() && !entry.contains("libwaybar_slide.so"))
            .collect();
        if remaining.is_empty() {
            libc::unsetenv(key);
        } else if let Ok(new_val) = CString::new(remaining.join(":")) {
            libc::setenv(key, new_val.as_ptr(), 1);
        }
    }
}

fn with_state<R>(f: impl FnOnce(&mut GlobalState) -> R) -> R {
    STATE.with(|cell| {
        let mut opt = cell.borrow_mut();
        if opt.is_none() {
            clean_ld_preload();
            *opt = Some(GlobalState {
                syms: Symbols::load(),
                bars: HashMap::new(),
                in_internal_call: false,
                env_cleaned: true,
            });
        }
        let st = opt.as_mut().unwrap();
        if !st.env_cleaned {
            clean_ld_preload();
            st.env_cleaned = true;
        }
        f(st)
    })
}

fn ease_out_cubic(t: f64) -> f64 {
    let inv = 1.0 - t.clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}

fn ease_in_out_cubic(t: f64) -> f64 {
    let x = t.clamp(0.0, 1.0);
    if x < 0.5 {
        4.0 * x * x * x
    } else {
        1.0 - (-2.0 * x + 2.0).powi(3) / 2.0
    }
}

fn apply_frame(syms: &Symbols, bar: &BarState) {
    let win = bar.win as *mut GtkWindow;
    let edge = bar.slide_edge();
    let base = bar.base_margin() as f64;
    let dist = bar.slide_distance(syms) as f64;
    let margin = (base - dist * (1.0 - bar.progress)).round() as c_int;
    let opacity = bar.progress.clamp(0.0, 1.0);

    unsafe {
        if let Some(f) = syms.set_exclusive_zone {
            f(win, 0);
        }
        if let Some(f) = syms.set_margin {
            f(win, edge, margin);
        }
        if let Some(f) = syms.window_set_opacity {
            f(win, opacity);
        }
        if let Some(f) = syms.try_force_commit {
            f(win);
        }
        if let Some(f) = syms.widget_queue_draw {
            f(win as *mut GtkWidget);
        }
    }
}

unsafe extern "C" fn anim_tick(user_data: *mut c_void) -> GBoolean {
    let win_key = user_data as usize;
    with_state(|st| {
        st.in_internal_call = true;
        let keep_running = if let Some(bar) = st.bars.get_mut(&win_key) {
            let elapsed_ms = bar.anim_start.elapsed().as_secs_f64() * 1000.0;
            let raw_t = if bar.anim_duration_ms <= 0.0 {
                1.0
            } else {
                (elapsed_ms / bar.anim_duration_ms).clamp(0.0, 1.0)
            };

            let target = if bar.target_visible { 1.0 } else { 0.0 };
            let eased = if bar.target_visible {
                ease_out_cubic(raw_t)
            } else {
                ease_in_out_cubic(raw_t)
            };
            bar.progress = bar.start_progress + (target - bar.start_progress) * eased;

            apply_frame(&st.syms, bar);

            if raw_t >= 1.0 {
                bar.progress = target;
                bar.timer_id = 0;
                if !bar.target_visible {
                    // Animation finished sliding off-screen: park cleanly on BOTTOM layer
                    let win = bar.win as *mut GtkWindow;
                    if let Some(f) = st.syms.set_layer {
                        f(win, LAYER_BOTTOM);
                    }
                    if let Some(f) = st.syms.window_set_opacity {
                        f(win, 0.0);
                    }
                    if let Some(f) = st.syms.try_force_commit {
                        f(win);
                    }
                }
                false
            } else {
                true
            }
        } else {
            false
        };
        st.in_internal_call = false;
        if keep_running {
            1
        } else {
            0
        }
    })
}

fn start_animation(st: &mut GlobalState, win_key: usize, show: bool) {
    let Some(bar) = st.bars.get_mut(&win_key) else {
        return;
    };

    if bar.timer_id != 0 {
        if let Some(remove) = st.syms.source_remove {
            unsafe {
                remove(bar.timer_id);
            }
        }
        bar.timer_id = 0;
    }

    bar.target_visible = show;
    bar.start_progress = bar.progress;
    bar.anim_start = Instant::now();

    let remaining = if show {
        (1.0 - bar.progress).max(0.05)
    } else {
        bar.progress.max(0.05)
    };
    let full_dur = if show { SLIDE_IN_MS } else { SLIDE_OUT_MS };
    bar.anim_duration_ms = (full_dur * remaining).max(40.0);

    // Ensure surface is on the visible overlay layer during both slide-in and slide-out
    let win = bar.win as *mut GtkWindow;
    let visible_layer = bar.target_layer;
    st.in_internal_call = true;
    unsafe {
        if let Some(f) = st.syms.set_exclusive_zone {
            f(win, 0);
        }
        if let Some(f) = st.syms.set_layer {
            f(win, visible_layer);
        }
    }
    apply_frame(&st.syms, bar);
    st.in_internal_call = false;

    if let Some(timeout_add) = st.syms.timeout_add {
        let tid = unsafe { timeout_add(FRAME_INTERVAL_MS, anim_tick, win_key as *mut c_void) };
        if let Some(b) = st.bars.get_mut(&win_key) {
            b.timer_id = tid;
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn gtk_layer_init_for_window(window: *mut GtkWindow) {
    with_state(|st| {
        if let Some(f) = st.syms.init_for_window {
            f(window);
        }
        st.bars
            .entry(window as usize)
            .or_insert_with(|| BarState::new(window as usize));
    });
}

#[no_mangle]
pub unsafe extern "C" fn gtk_layer_set_anchor(
    window: *mut GtkWindow,
    edge: c_int,
    anchor_to_edge: GBoolean,
) {
    with_state(|st| {
        if let Some(f) = st.syms.set_anchor {
            f(window, edge, anchor_to_edge);
        }
        if let Some(bar) = st.bars.get_mut(&(window as usize)) {
            if edge == EDGE_TOP {
                bar.anchor_top = anchor_to_edge != 0;
            } else if edge == EDGE_BOTTOM {
                bar.anchor_bottom = anchor_to_edge != 0;
            }
        }
    });
}

#[no_mangle]
pub unsafe extern "C" fn gtk_layer_set_margin(
    window: *mut GtkWindow,
    edge: c_int,
    margin_size: c_int,
) {
    with_state(|st| {
        if st.in_internal_call {
            if let Some(f) = st.syms.set_margin {
                f(window, edge, margin_size);
            }
            return;
        }
        let win_key = window as usize;
        let suppress = if let Some(bar) = st.bars.get_mut(&win_key) {
            if edge == EDGE_TOP {
                bar.base_margin_top = margin_size;
            } else if edge == EDGE_BOTTOM {
                bar.base_margin_bottom = margin_size;
            }
            !bar.is_exclusive && edge == bar.slide_edge() && (bar.timer_id != 0 || !bar.target_visible)
        } else {
            false
        };
        if !suppress {
            if let Some(f) = st.syms.set_margin {
                f(window, edge, margin_size);
            }
        }
    });
}

#[no_mangle]
pub unsafe extern "C" fn gtk_layer_auto_exclusive_zone_enable(window: *mut GtkWindow) {
    with_state(|st| {
        let win_key = window as usize;
        if let Some(bar) = st.bars.get_mut(&win_key) {
            bar.is_exclusive = true;
            if bar.timer_id != 0 {
                if let Some(remove) = st.syms.source_remove {
                    remove(bar.timer_id);
                }
                bar.timer_id = 0;
            }
            bar.progress = 1.0;
            bar.target_visible = true;
            let edge = bar.slide_edge();
            let base = bar.base_margin();
            st.in_internal_call = true;
            if let Some(f) = st.syms.set_margin {
                f(window, edge, base);
            }
            if let Some(f) = st.syms.window_set_opacity {
                f(window, 1.0);
            }
            st.in_internal_call = false;
        }
        if let Some(f) = st.syms.auto_exclusive_zone {
            f(window);
        }
    });
}

#[no_mangle]
pub unsafe extern "C" fn gtk_layer_set_exclusive_zone(
    window: *mut GtkWindow,
    exclusive_zone: c_int,
) {
    with_state(|st| {
        if !st.in_internal_call {
            let win_key = window as usize;
            if let Some(bar) = st.bars.get_mut(&win_key) {
                bar.is_exclusive = exclusive_zone > 0;
                if bar.is_exclusive && bar.timer_id != 0 {
                    if let Some(remove) = st.syms.source_remove {
                        remove(bar.timer_id);
                    }
                    bar.timer_id = 0;
                    bar.progress = 1.0;
                    bar.target_visible = true;
                    let edge = bar.slide_edge();
                    let base = bar.base_margin();
                    st.in_internal_call = true;
                    if let Some(f) = st.syms.set_margin {
                        f(window, edge, base);
                    }
                    if let Some(f) = st.syms.window_set_opacity {
                        f(window, 1.0);
                    }
                    st.in_internal_call = false;
                }
            }
        }
        if let Some(f) = st.syms.set_exclusive_zone {
            f(window, exclusive_zone);
        }
    });
}

#[no_mangle]
pub unsafe extern "C" fn gtk_layer_set_layer(window: *mut GtkWindow, layer: c_int) {
    with_state(|st| {
        if st.in_internal_call {
            if let Some(f) = st.syms.set_layer {
                f(window, layer);
            }
            return;
        }

        let win_key = window as usize;
        let action = if let Some(bar) = st.bars.get_mut(&win_key) {
            let in_startup = bar.created_at.elapsed().as_millis() < 150;
            if bar.is_exclusive {
                // Pinned exclusive bar — pass directly through
                0
            } else if layer >= LAYER_TOP {
                bar.target_layer = layer;
                if !bar.has_ever_shown || !bar.target_visible || bar.progress < 1.0 {
                    bar.has_ever_shown = true;
                    1 // animate in
                } else {
                    0 // already fully shown
                }
            } else if layer == LAYER_BOTTOM {
                if !bar.has_ever_shown || in_startup {
                    // Initial start_hidden state — cancel any startup timer and park off-screen
                    if bar.timer_id != 0 {
                        if let Some(remove) = st.syms.source_remove {
                            remove(bar.timer_id);
                        }
                        bar.timer_id = 0;
                    }
                    bar.has_ever_shown = false;
                    bar.target_visible = false;
                    bar.progress = 0.0;
                    2 // park hidden immediately
                } else if bar.target_visible || bar.progress > 0.0 {
                    3 // animate out
                } else {
                    0 // already hidden
                }
            } else {
                0
            }
        } else {
            0
        };

        match action {
            0 => {
                if let Some(f) = st.syms.set_layer {
                    f(window, layer);
                }
            }
            1 => {
                start_animation(st, win_key, true);
            }
            2 => {
                st.in_internal_call = true;
                if let Some(bar) = st.bars.get(&win_key) {
                    apply_frame(&st.syms, bar);
                }
                if let Some(f) = st.syms.set_layer {
                    f(window, LAYER_BOTTOM);
                }
                if let Some(f) = st.syms.try_force_commit {
                    f(window);
                }
                st.in_internal_call = false;
            }
            3 => {
                start_animation(st, win_key, false);
            }
            _ => {}
        }
    });
}

#[no_mangle]
pub unsafe extern "C" fn gtk_window_set_opacity(window: *mut GtkWindow, opacity: c_double) {
    with_state(|st| {
        if st.in_internal_call {
            if let Some(f) = st.syms.window_set_opacity {
                f(window, opacity);
            }
            return;
        }
        let win_key = window as usize;
        let suppress = st
            .bars
            .get(&win_key)
            .map(|bar| !bar.is_exclusive && (bar.timer_id != 0 || !bar.target_visible))
            .unwrap_or(false);
        if !suppress {
            if let Some(f) = st.syms.window_set_opacity {
                f(window, opacity);
            }
        }
    });
}

#[no_mangle]
pub unsafe extern "C" fn gtk_widget_set_opacity(widget: *mut GtkWidget, opacity: c_double) {
    with_state(|st| {
        if st.in_internal_call {
            if let Some(f) = st.syms.widget_set_opacity {
                f(widget, opacity);
            }
            return;
        }
        let win_key = widget as usize;
        let suppress = st
            .bars
            .get(&win_key)
            .map(|bar| !bar.is_exclusive && (bar.timer_id != 0 || !bar.target_visible))
            .unwrap_or(false);
        if !suppress {
            if let Some(f) = st.syms.widget_set_opacity {
                f(widget, opacity);
            }
        }
    });
}
