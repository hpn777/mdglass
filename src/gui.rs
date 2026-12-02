// Native GNOME back end: GTK4 + libadwaita, no WebKit, no build-time C
// dependency. The system's GNOME libraries are loaded at startup with dlopen
// (only runtime `.so` files are required, never the -dev packages), so the
// binary stays a single small file. Documents render into a styled GtkTextView
// with buffer tags: an AdwToolbarView + header bar, an open dialog, in-buffer
// find, zoom, next/prev file, and live reload when the file changes.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use crate::ansi::char_width;
use crate::vector;
use crate::doc::{parse, spans_plain, spans_slice, spans_width, table_pieces, Cfg, Line, Role, Span, Style, TablePiece};

// ------------------------------------------------------------------ FFI ---

#[link(name = "dl")]
unsafe extern "C" {
    fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

const RTLD_LAZY: c_int = 1;
const RTLD_GLOBAL: c_int = 256;

type Ptr = *mut c_void;

/// Opaque stand-in for GtkTextIter. The real struct is smaller; we
/// over-allocate and force 16-byte alignment so any SIMD copies GTK makes
/// internally stay aligned.
#[derive(Clone, Copy, Default)]
#[repr(C, align(16))]
struct TextIter {
    dummy: [u64; 16],
}

// enum values from the installed GTK
const ORIENT_VERTICAL: c_int = 1;
const WRAP_NONE: c_int = 0; // GtkWrapMode NONE: the view never soft-wraps (Phase 2)
#[allow(dead_code)] // documents the enum; only AUTOMATIC is in use since Phase 2
const POLICY_NEVER: c_int = 2; // kept: documents the other policy values
const POLICY_AUTOMATIC: c_int = 1;
/// PangoWrapMode WORD_CHAR. Not GtkWrapMode's WORD_CHAR (3): the two enums
/// order their members differently, and 3 is PANGO_WRAP_NONE.
const PANGO_WRAP_WORD_CHAR: c_int = 2;
const PHASE_CAPTURED: c_int = 1;
const NON_UNIQUE: c_uint = 32; // G_APPLICATION_NON_UNIQUE = 1 << 5 (16 is HANDLES_COMMAND_LINE)
const PROVIDER_PRIORITY: c_uint = 600; // GTK_STYLE_PROVIDER_PRIORITY_APPLICATION
const WEIGHT_BOLD: c_int = 700;
const STYLE_ITALIC: c_int = 2;
const UNDERLINE_SINGLE: c_int = 1;
const SEARCH_FLAGS: c_uint = 2 | 4; // GTK_TEXT_SEARCH_TEXT_ONLY | GTK_TEXT_SEARCH_CASE_INSENSITIVE
const KEY_ESCAPE: c_uint = 0xff1b;
const BASE_FONT_PX: f64 = 15.0;
/// Heading font scales by level (index 0 unused). make_tags sets the tag
/// scale, wrap_spans_px measures the pre-wrap with the same size.
const HEAD_SCALES: [f64; 7] = [1.0, 1.5, 1.3, 1.15, 1.05, 1.0, 1.0];
const MONO_ADVANCE: f64 = 0.6; // fallback em advance, only before the first measure_mono()
/// Family pinned wherever columns must line up: DejaVu (0.6 em advance,
/// box drawing), Noto as the CJK fallback, generic monospace as the last resort.
const MONO_FAMILY: &str = "DejaVu Sans Mono, Noto Sans Mono, Monospace";

fn expect(handle: Ptr, what: &str) -> Result<Ptr, String> {
    if handle.is_null() {
        Err(format!("cannot load {what}"))
    } else {
        Ok(handle)
    }
}

unsafe fn tf<T>(handle: Ptr, name: &str) -> Result<T, String> {
    const { assert!(std::mem::size_of::<T>() == std::mem::size_of::<Ptr>()) };
    let cname = CString::new(name).unwrap();
    let p = dlsym(handle, cname.as_ptr());
    if p.is_null() {
        Err(format!("missing symbol {name}"))
    } else {
        Ok(std::mem::transmute_copy::<*mut c_void, T>(&p))
    }
}

/// All C entry points we use. `g_signal_connect_data` takes plain handlers,
/// which are then called as `handler(instance, signal-params..., user_data)`.
#[allow(dead_code)] // test-hook-only bindings are unused when gui-test-hooks is disabled
struct Lib {
    gtk_init_check: unsafe extern "C" fn() -> c_int,
    gtk_window_set_title: unsafe extern "C" fn(Ptr, *const c_char),
    gtk_window_set_default_size: unsafe extern "C" fn(Ptr, c_int, c_int),
    gtk_window_get_default_size: unsafe extern "C" fn(Ptr, *mut c_int, *mut c_int),
    gtk_window_close: unsafe extern "C" fn(Ptr),
    gtk_window_get_application: unsafe extern "C" fn(Ptr) -> Ptr,
    adw_application_window_set_content: unsafe extern "C" fn(Ptr, Ptr),
    gtk_window_present: unsafe extern "C" fn(Ptr),
    adw_header_bar_set_title_widget: unsafe extern "C" fn(Ptr, Ptr),
    adw_header_bar_pack_end: unsafe extern "C" fn(Ptr, Ptr),
    gtk_scrolled_window_new: unsafe extern "C" fn() -> Ptr,
    gtk_scrolled_window_set_child: unsafe extern "C" fn(Ptr, Ptr),
    gtk_scrolled_window_set_policy: unsafe extern "C" fn(Ptr, c_int, c_int),
    gtk_text_view_new: unsafe extern "C" fn() -> Ptr,
    gtk_text_view_get_buffer: unsafe extern "C" fn(Ptr) -> Ptr,
    gtk_text_view_set_wrap_mode: unsafe extern "C" fn(Ptr, c_int),
    gtk_text_view_set_editable: unsafe extern "C" fn(Ptr, c_int),
    gtk_text_view_set_cursor_visible: unsafe extern "C" fn(Ptr, c_int),
    gtk_text_view_set_left_margin: unsafe extern "C" fn(Ptr, c_int),
    gtk_text_view_set_right_margin: unsafe extern "C" fn(Ptr, c_int),
    gtk_text_view_set_top_margin: unsafe extern "C" fn(Ptr, c_int),
    gtk_text_view_set_bottom_margin: unsafe extern "C" fn(Ptr, c_int),
    gtk_text_buffer_create_tag: unsafe extern "C" fn(Ptr, *const c_char, *const c_char, ...) -> Ptr,
    gtk_text_buffer_set_text: unsafe extern "C" fn(Ptr, *const c_char, c_int),
    gtk_text_buffer_get_end_iter: unsafe extern "C" fn(Ptr, *mut TextIter),
    gtk_text_buffer_get_start_iter: unsafe extern "C" fn(Ptr, *mut TextIter),
    gtk_text_buffer_get_insert: unsafe extern "C" fn(Ptr) -> Ptr,
    gtk_text_buffer_get_iter_at_mark: unsafe extern "C" fn(Ptr, *mut TextIter, Ptr),
    gtk_text_buffer_get_iter_at_offset: unsafe extern "C" fn(Ptr, *mut TextIter, c_int),
    gtk_text_view_get_visible_rect: unsafe extern "C" fn(Ptr, *mut c_int),
    gtk_text_view_get_line_at_y: unsafe extern "C" fn(Ptr, *mut TextIter, c_int, *mut c_int),
    gtk_text_view_scroll_to_mark: unsafe extern "C" fn(Ptr, Ptr, f64, c_int, f64, f64),
    gtk_text_buffer_create_child_anchor: unsafe extern "C" fn(Ptr, *mut TextIter) -> Ptr,
    gtk_text_view_add_child_at_anchor: unsafe extern "C" fn(Ptr, Ptr, Ptr),
    gtk_picture_new: unsafe extern "C" fn() -> Ptr,
    gtk_picture_set_paintable: unsafe extern "C" fn(Ptr, Ptr),
    gdk_memory_texture_new: unsafe extern "C" fn(c_int, c_int, c_int, Ptr, usize) -> Ptr,
    g_bytes_new_with_free_func: unsafe extern "C" fn(Ptr, usize, Option<unsafe extern "C" fn(Ptr)>, Ptr) -> Ptr,
    // the gset: script step (test hook): schema-checked GSettings write, so
    // a host without org.gnome.desktop.interface gets a no-op, not an abort
    g_settings_schema_source_get_default: unsafe extern "C" fn() -> Ptr,
    g_settings_schema_source_lookup: unsafe extern "C" fn(Ptr, *const c_char, c_int) -> Ptr,
    g_settings_schema_unref: unsafe extern "C" fn(Ptr),
    g_settings_new_full: unsafe extern "C" fn(Ptr, Ptr, Ptr) -> Ptr,
    g_settings_set_string: unsafe extern "C" fn(Ptr, *const c_char, *const c_char) -> c_int,
    pictures: Option<PictureLib>,
    g_error_free: unsafe extern "C" fn(Ptr),
    g_bytes_unref: unsafe extern "C" fn(Ptr),
    gtk_text_view_get_iter_location: unsafe extern "C" fn(Ptr, *const TextIter, *mut c_int),
    gtk_scrolled_window_get_hadjustment: unsafe extern "C" fn(Ptr) -> Ptr,
    gtk_scrolled_window_get_vadjustment: unsafe extern "C" fn(Ptr) -> Ptr,
    gtk_adjustment_get_value: unsafe extern "C" fn(Ptr) -> f64,
    gtk_adjustment_set_value: unsafe extern "C" fn(Ptr, f64),
    gtk_adjustment_get_upper: unsafe extern "C" fn(Ptr) -> f64,
    gtk_adjustment_get_page_size: unsafe extern "C" fn(Ptr) -> f64,
    gtk_text_buffer_create_mark: unsafe extern "C" fn(Ptr, *const c_char, *const TextIter, c_int) -> Ptr,
    gtk_text_buffer_move_mark: unsafe extern "C" fn(Ptr, Ptr, *const TextIter),
    gtk_text_buffer_insert: unsafe extern "C" fn(Ptr, *mut TextIter, *const c_char, c_int),
    gtk_text_buffer_insert_with_tags_by_name:
        unsafe extern "C" fn(Ptr, *mut TextIter, *const c_char, c_int, *const c_char, ...),
    gtk_text_buffer_place_cursor: unsafe extern "C" fn(Ptr, *const TextIter),
    gtk_text_buffer_apply_tag_by_name:
        unsafe extern "C" fn(Ptr, *const c_char, *const TextIter, *const TextIter),
    gtk_text_buffer_remove_tag_by_name:
        unsafe extern "C" fn(Ptr, *const c_char, *const TextIter, *const TextIter),
    gtk_text_buffer_get_bounds: unsafe extern "C" fn(Ptr, *mut TextIter, *mut TextIter),
    gtk_text_iter_forward_search:
        unsafe extern "C" fn(*const TextIter, *const c_char, c_uint, *mut TextIter, *mut TextIter, *const TextIter) -> c_int,
    gtk_text_iter_compare: unsafe extern "C" fn(*const TextIter, *const TextIter) -> c_int,
    gtk_text_iter_get_offset: unsafe extern "C" fn(*const TextIter) -> c_int,
    gtk_box_new: unsafe extern "C" fn(c_int, c_int) -> Ptr,
    gtk_box_append: unsafe extern "C" fn(Ptr, Ptr),
    gtk_button_new_from_icon_name: unsafe extern "C" fn(*const c_char) -> Ptr,
    gtk_button_new_with_label: unsafe extern "C" fn(*const c_char) -> Ptr,
    gtk_menu_button_new: unsafe extern "C" fn() -> Ptr,
    gtk_label_new: unsafe extern "C" fn(*const c_char) -> Ptr,
    gtk_label_set_text: unsafe extern "C" fn(Ptr, *const c_char),
    gtk_label_get_text: unsafe extern "C" fn(Ptr) -> *const c_char,
    gtk_widget_add_css_class: unsafe extern "C" fn(Ptr, *const c_char),
    gtk_widget_set_visible: unsafe extern "C" fn(Ptr, c_int),
    gtk_widget_set_size_request: unsafe extern "C" fn(Ptr, c_int, c_int),
    gtk_widget_set_margin_start: unsafe extern "C" fn(Ptr, c_int),
    gtk_widget_set_margin_end: unsafe extern "C" fn(Ptr, c_int),
    gtk_widget_set_margin_top: unsafe extern "C" fn(Ptr, c_int),
    gtk_widget_set_margin_bottom: unsafe extern "C" fn(Ptr, c_int),
    gtk_widget_set_hexpand: unsafe extern "C" fn(Ptr, c_int),
    gtk_widget_set_vexpand: unsafe extern "C" fn(Ptr, c_int),
    gtk_widget_grab_focus: unsafe extern "C" fn(Ptr) -> c_int,
    gtk_widget_add_controller: unsafe extern "C" fn(Ptr, Ptr),
    gtk_widget_get_display: unsafe extern "C" fn(Ptr) -> Ptr,
    gtk_widget_set_tooltip_text: unsafe extern "C" fn(Ptr, *const c_char),
    gtk_widget_create_pango_layout: unsafe extern "C" fn(Ptr, *const c_char) -> Ptr,
    gtk_event_controller_key_new: unsafe extern "C" fn() -> Ptr,
    gtk_event_controller_set_propagation_phase: unsafe extern "C" fn(Ptr, c_int),
    gtk_css_provider_new: unsafe extern "C" fn() -> Ptr,
    gtk_css_provider_load_from_string: unsafe extern "C" fn(Ptr, *const c_char),
    gtk_style_context_add_provider_for_display: unsafe extern "C" fn(Ptr, Ptr, c_uint),
    gtk_entry_new: unsafe extern "C" fn() -> Ptr,
    gtk_editable_get_text: unsafe extern "C" fn(Ptr) -> *const c_char,
    gtk_file_dialog_new: unsafe extern "C" fn() -> Ptr,
    gtk_file_dialog_open:
        unsafe extern "C" fn(Ptr, Ptr, Ptr, Option<unsafe extern "C" fn(Ptr, Ptr, Ptr)>, Ptr),
    gtk_file_dialog_open_finish: unsafe extern "C" fn(Ptr, Ptr, *mut Ptr) -> Ptr,
    gtk_application_set_accels_for_action: unsafe extern "C" fn(Ptr, *const c_char, *const *const c_char),
    adw_application_new: unsafe extern "C" fn(*const c_char, c_uint) -> Ptr,
    adw_application_window_new: unsafe extern "C" fn(Ptr) -> Ptr,
    adw_header_bar_new: unsafe extern "C" fn() -> Ptr,
    adw_toolbar_view_new: unsafe extern "C" fn() -> Ptr,
    adw_toolbar_view_add_top_bar: unsafe extern "C" fn(Ptr, Ptr),
    adw_toolbar_view_set_content: unsafe extern "C" fn(Ptr, Ptr),
    adw_window_title_new: unsafe extern "C" fn(*const c_char, *const c_char) -> Ptr,
    adw_status_page_new: unsafe extern "C" fn() -> Ptr,
    adw_status_page_set_title: unsafe extern "C" fn(Ptr, *const c_char),
    adw_status_page_set_description: unsafe extern "C" fn(Ptr, *const c_char),
    adw_status_page_set_child: unsafe extern "C" fn(Ptr, Ptr),
    adw_style_manager_get_default: unsafe extern "C" fn() -> Ptr,
    adw_style_manager_get_dark: unsafe extern "C" fn(Ptr) -> c_int,
    pango_layout_set_text: unsafe extern "C" fn(Ptr, *const c_char, c_int),
    pango_layout_get_size: unsafe extern "C" fn(Ptr, *mut c_int, *mut c_int),
    pango_layout_set_width: unsafe extern "C" fn(Ptr, c_int),
    pango_layout_set_wrap: unsafe extern "C" fn(Ptr, c_int),
    pango_layout_set_markup: unsafe extern "C" fn(Ptr, *const c_char, c_int),
    pango_layout_get_line_count: unsafe extern "C" fn(Ptr) -> c_int,
    pango_layout_get_line_readonly: unsafe extern "C" fn(Ptr, c_int) -> Ptr,
    pango_layout_line_get_start_index: unsafe extern "C" fn(Ptr) -> c_int,
    pango_layout_get_context: unsafe extern "C" fn(Ptr) -> Ptr,
    pango_context_get_font_description: unsafe extern "C" fn(Ptr) -> Ptr,
    pango_font_description_copy: unsafe extern "C" fn(Ptr) -> Ptr,
    pango_layout_set_font_description: unsafe extern "C" fn(Ptr, Ptr),
    pango_font_description_from_string: unsafe extern "C" fn(*const c_char) -> Ptr,
    pango_font_description_set_absolute_size: unsafe extern "C" fn(Ptr, f64),
    pango_font_description_set_weight: unsafe extern "C" fn(Ptr, c_int),
    pango_font_description_free: unsafe extern "C" fn(Ptr),
    g_object_set: unsafe extern "C" fn(Ptr, *const c_char, ...),
    g_object_unref: unsafe extern "C" fn(Ptr),
    g_object_ref: unsafe extern "C" fn(Ptr) -> Ptr,
    g_object_ref_sink: unsafe extern "C" fn(Ptr) -> Ptr,
    gtk_widget_paintable_new: unsafe extern "C" fn(Ptr) -> Ptr,
    gtk_snapshot_new: unsafe extern "C" fn() -> Ptr,
    gdk_paintable_snapshot: unsafe extern "C" fn(Ptr, Ptr, f64, f64),
    gtk_snapshot_free_to_node: unsafe extern "C" fn(Ptr) -> Ptr,
    gsk_render_node_unref: unsafe extern "C" fn(Ptr),
    gtk_native_get_renderer: unsafe extern "C" fn(Ptr) -> Ptr,
    gsk_renderer_render_texture: unsafe extern "C" fn(Ptr, Ptr, Ptr) -> Ptr,
    gdk_texture_save_to_png: unsafe extern "C" fn(Ptr, *const c_char) -> c_int,
    gtk_widget_get_width: unsafe extern "C" fn(Ptr) -> c_int,
    gtk_widget_get_height: unsafe extern "C" fn(Ptr) -> c_int,
    gtk_editable_set_text: unsafe extern "C" fn(Ptr, *const c_char),
    g_action_group_activate_action: unsafe extern "C" fn(Ptr, *const c_char, Ptr),
    g_timeout_add: unsafe extern "C" fn(c_uint, Option<unsafe extern "C" fn(Ptr) -> c_int>, Ptr) -> c_uint,
    g_signal_connect_data: unsafe extern "C" fn(Ptr, *const c_char, Ptr, Ptr, Ptr, c_uint) -> c_ulong,
    g_menu_new: unsafe extern "C" fn() -> Ptr,
    g_menu_append: unsafe extern "C" fn(Ptr, *const c_char, *const c_char),
    g_menu_append_submenu: unsafe extern "C" fn(Ptr, *const c_char, Ptr),
    g_simple_action_new: unsafe extern "C" fn(*const c_char, Ptr) -> Ptr,
    g_action_map_add_action: unsafe extern "C" fn(Ptr, Ptr),
    g_application_run: unsafe extern "C" fn(Ptr, c_int, *mut *const c_char) -> c_int,
    g_file_peek_path: unsafe extern "C" fn(Ptr) -> *const c_char,
    g_timeout_add_seconds:
        unsafe extern "C" fn(c_uint, Option<unsafe extern "C" fn(Ptr) -> c_int>, Ptr) -> c_uint,
}

// All-or-nothing optional picture pipeline. Every downstream measurement,
// scaling and pixel-format function is available whenever this is Some.
struct PictureLib {
    gdk_pixbuf_loader_new_with_type: unsafe extern "C" fn(*const c_char, *mut Ptr) -> Ptr,
    gdk_pixbuf_loader_write: unsafe extern "C" fn(Ptr, *const u8, usize, *mut Ptr) -> c_int,
    gdk_pixbuf_loader_close: unsafe extern "C" fn(Ptr, *mut Ptr) -> c_int,
    gdk_pixbuf_loader_get_pixbuf: unsafe extern "C" fn(Ptr) -> Ptr,
    gdk_pixbuf_get_width: unsafe extern "C" fn(Ptr) -> c_int,
    gdk_pixbuf_get_height: unsafe extern "C" fn(Ptr) -> c_int,
    gdk_pixbuf_scale_simple: unsafe extern "C" fn(Ptr, c_int, c_int, c_int) -> Ptr,
    gdk_pixbuf_loader_set_size: unsafe extern "C" fn(Ptr, c_int, c_int),
    gdk_pixbuf_get_n_channels: unsafe extern "C" fn(Ptr) -> c_int,
    gdk_pixbuf_get_has_alpha: unsafe extern "C" fn(Ptr) -> c_int,
    gdk_pixbuf_get_bits_per_sample: unsafe extern "C" fn(Ptr) -> c_int,
    gdk_pixbuf_get_pixels: unsafe extern "C" fn(Ptr) -> Ptr,
    gdk_pixbuf_get_rowstride: unsafe extern "C" fn(Ptr) -> c_int,
}

impl PictureLib {
    unsafe fn load(h: Ptr) -> Result<Self, String> {
        Ok(Self {
            gdk_pixbuf_loader_new_with_type: tf(h, "gdk_pixbuf_loader_new_with_type")?,
            gdk_pixbuf_loader_write: tf(h, "gdk_pixbuf_loader_write")?,
            gdk_pixbuf_loader_close: tf(h, "gdk_pixbuf_loader_close")?,
            gdk_pixbuf_loader_get_pixbuf: tf(h, "gdk_pixbuf_loader_get_pixbuf")?,
            gdk_pixbuf_get_width: tf(h, "gdk_pixbuf_get_width")?,
            gdk_pixbuf_get_height: tf(h, "gdk_pixbuf_get_height")?,
            gdk_pixbuf_scale_simple: tf(h, "gdk_pixbuf_scale_simple")?,
            gdk_pixbuf_loader_set_size: tf(h, "gdk_pixbuf_loader_set_size")?,
            gdk_pixbuf_get_n_channels: tf(h, "gdk_pixbuf_get_n_channels")?,
            gdk_pixbuf_get_has_alpha: tf(h, "gdk_pixbuf_get_has_alpha")?,
            gdk_pixbuf_get_bits_per_sample: tf(h, "gdk_pixbuf_get_bits_per_sample")?,
            gdk_pixbuf_get_pixels: tf(h, "gdk_pixbuf_get_pixels")?,
            gdk_pixbuf_get_rowstride: tf(h, "gdk_pixbuf_get_rowstride")?,
        })
    }
}

#[rustfmt::skip]
fn load_lib() -> Result<Lib, String> {
    unsafe {
        let gtk = expect(dlopen(c"libgtk-4.so.1".as_ptr(), RTLD_LAZY | RTLD_GLOBAL), "libgtk-4 (GNOME 45 / GTK 4.12 or newer)")?;
        let adw = expect(dlopen(c"libadwaita-1.so.0".as_ptr(), RTLD_LAZY | RTLD_GLOBAL), "libadwaita-1 (GNOME 45 / libadwaita 1.4 or newer)")?;
        let gobject = expect(dlopen(c"libgobject-2.0.so.0".as_ptr(), RTLD_LAZY | RTLD_GLOBAL), "libgobject-2.0")?;
        let gio = expect(dlopen(c"libgio-2.0.so.0".as_ptr(), RTLD_LAZY | RTLD_GLOBAL), "libgio-2.0")?;
        let glib = expect(dlopen(c"libglib-2.0.so.0".as_ptr(), RTLD_LAZY | RTLD_GLOBAL), "libglib-2.0")?;
        let pango = expect(dlopen(c"libpango-1.0.so.0".as_ptr(), RTLD_LAZY | RTLD_GLOBAL), "libpango-1.0")?;
        // diagram pictures; gdk-pixbuf is a hard GTK4 dependency, the SVG
        // loader inside it (librsvg) is the only soft one: without it the
        // loader simply fails and blocks stay code
        let pixbuf = expect(dlopen(c"libgdk_pixbuf-2.0.so.0".as_ptr(), RTLD_LAZY | RTLD_GLOBAL), "libgdk_pixbuf-2.0")?;
        macro_rules! g {
            ($h:expr, $n:literal, $t:ty) => {
                tf::<$t>($h, $n)?
            };
        }
        macro_rules! gs {
            ($n:literal, $t:ty) => { g!(gtk, $n, $t) };
            (adw $n:literal, $t:ty) => { g!(adw, $n, $t) };
            (go $n:literal, $t:ty) => { g!(gobject, $n, $t) };
            (gio $n:literal, $t:ty) => { g!(gio, $n, $t) };
            (glib $n:literal, $t:ty) => { g!(glib, $n, $t) };
            (pango $n:literal, $t:ty) => { g!(pango, $n, $t) };
            (pixbuf $n:literal, $t:ty) => { g!(pixbuf, $n, $t) };
        }
        let lib = Lib {
            gtk_init_check: gs!("gtk_init_check", unsafe extern "C" fn() -> c_int),
            gtk_window_set_title: gs!("gtk_window_set_title", unsafe extern "C" fn(Ptr, *const c_char)),
            gtk_window_set_default_size: gs!("gtk_window_set_default_size", unsafe extern "C" fn(Ptr, c_int, c_int)),
            gtk_window_get_default_size: gs!("gtk_window_get_default_size", unsafe extern "C" fn(Ptr, *mut c_int, *mut c_int)),
            gtk_window_close: gs!("gtk_window_close", unsafe extern "C" fn(Ptr)),
            gtk_window_get_application: gs!("gtk_window_get_application", unsafe extern "C" fn(Ptr) -> Ptr),
            adw_application_window_set_content: gs!(adw "adw_application_window_set_content", unsafe extern "C" fn(Ptr, Ptr)),
            gtk_window_present: gs!("gtk_window_present", unsafe extern "C" fn(Ptr)),
            adw_header_bar_set_title_widget: gs!(adw "adw_header_bar_set_title_widget", unsafe extern "C" fn(Ptr, Ptr)),
            adw_header_bar_pack_end: gs!(adw "adw_header_bar_pack_end", unsafe extern "C" fn(Ptr, Ptr)),
            gtk_scrolled_window_new: gs!("gtk_scrolled_window_new", unsafe extern "C" fn() -> Ptr),
            gtk_scrolled_window_set_child: gs!("gtk_scrolled_window_set_child", unsafe extern "C" fn(Ptr, Ptr)),
            gtk_scrolled_window_set_policy: gs!("gtk_scrolled_window_set_policy", unsafe extern "C" fn(Ptr, c_int, c_int)),
            gtk_text_view_new: gs!("gtk_text_view_new", unsafe extern "C" fn() -> Ptr),
            gtk_text_view_get_buffer: gs!("gtk_text_view_get_buffer", unsafe extern "C" fn(Ptr) -> Ptr),
            gtk_text_view_set_wrap_mode: gs!("gtk_text_view_set_wrap_mode", unsafe extern "C" fn(Ptr, c_int)),
            gtk_text_view_set_editable: gs!("gtk_text_view_set_editable", unsafe extern "C" fn(Ptr, c_int)),
            gtk_text_view_set_cursor_visible: gs!("gtk_text_view_set_cursor_visible", unsafe extern "C" fn(Ptr, c_int)),
            gtk_text_view_set_left_margin: gs!("gtk_text_view_set_left_margin", unsafe extern "C" fn(Ptr, c_int)),
            gtk_text_view_set_right_margin: gs!("gtk_text_view_set_right_margin", unsafe extern "C" fn(Ptr, c_int)),
            gtk_text_view_set_top_margin: gs!("gtk_text_view_set_top_margin", unsafe extern "C" fn(Ptr, c_int)),
            gtk_text_view_set_bottom_margin: gs!("gtk_text_view_set_bottom_margin", unsafe extern "C" fn(Ptr, c_int)),
            gtk_text_buffer_create_tag: gs!("gtk_text_buffer_create_tag", unsafe extern "C" fn(Ptr, *const c_char, *const c_char, ...) -> Ptr),
            gtk_text_buffer_set_text: gs!("gtk_text_buffer_set_text", unsafe extern "C" fn(Ptr, *const c_char, c_int)),
            gtk_text_buffer_get_end_iter: gs!("gtk_text_buffer_get_end_iter", unsafe extern "C" fn(Ptr, *mut TextIter)),
            gtk_text_buffer_get_start_iter: gs!("gtk_text_buffer_get_start_iter", unsafe extern "C" fn(Ptr, *mut TextIter)),
            gtk_text_buffer_get_insert: gs!("gtk_text_buffer_get_insert", unsafe extern "C" fn(Ptr) -> Ptr),
            gtk_text_buffer_get_iter_at_mark: gs!("gtk_text_buffer_get_iter_at_mark", unsafe extern "C" fn(Ptr, *mut TextIter, Ptr)),
            gtk_text_buffer_get_iter_at_offset: gs!("gtk_text_buffer_get_iter_at_offset", unsafe extern "C" fn(Ptr, *mut TextIter, c_int)),
            gtk_text_view_get_visible_rect: gs!("gtk_text_view_get_visible_rect", unsafe extern "C" fn(Ptr, *mut c_int)),
            gtk_text_view_get_line_at_y: gs!("gtk_text_view_get_line_at_y", unsafe extern "C" fn(Ptr, *mut TextIter, c_int, *mut c_int)),
            gtk_text_view_scroll_to_mark: gs!("gtk_text_view_scroll_to_mark", unsafe extern "C" fn(Ptr, Ptr, f64, c_int, f64, f64)),
            gtk_text_buffer_create_child_anchor: gs!("gtk_text_buffer_create_child_anchor", unsafe extern "C" fn(Ptr, *mut TextIter) -> Ptr),
            gtk_text_view_add_child_at_anchor: gs!("gtk_text_view_add_child_at_anchor", unsafe extern "C" fn(Ptr, Ptr, Ptr)),
            gtk_picture_new: gs!("gtk_picture_new", unsafe extern "C" fn() -> Ptr),
            gtk_picture_set_paintable: gs!("gtk_picture_set_paintable", unsafe extern "C" fn(Ptr, Ptr)),
            gdk_memory_texture_new: gs!("gdk_memory_texture_new", unsafe extern "C" fn(c_int, c_int, c_int, Ptr, usize) -> Ptr),
            g_bytes_new_with_free_func: gs!(glib "g_bytes_new_with_free_func", unsafe extern "C" fn(Ptr, usize, Option<unsafe extern "C" fn(Ptr)>, Ptr) -> Ptr),
            g_settings_schema_source_get_default: gs!(gio "g_settings_schema_source_get_default", unsafe extern "C" fn() -> Ptr),
            g_settings_schema_source_lookup: gs!(gio "g_settings_schema_source_lookup", unsafe extern "C" fn(Ptr, *const c_char, c_int) -> Ptr),
            g_settings_schema_unref: gs!(gio "g_settings_schema_unref", unsafe extern "C" fn(Ptr)),
            g_settings_new_full: gs!(gio "g_settings_new_full", unsafe extern "C" fn(Ptr, Ptr, Ptr) -> Ptr),
            g_settings_set_string: gs!(gio "g_settings_set_string", unsafe extern "C" fn(Ptr, *const c_char, *const c_char) -> c_int),
            pictures: PictureLib::load(pixbuf).ok(),
            g_error_free: gs!(glib "g_error_free", unsafe extern "C" fn(Ptr)),
            g_bytes_unref: gs!(glib "g_bytes_unref", unsafe extern "C" fn(Ptr)),
            gtk_text_view_get_iter_location: gs!("gtk_text_view_get_iter_location", unsafe extern "C" fn(Ptr, *const TextIter, *mut c_int)),
            gtk_scrolled_window_get_hadjustment: gs!("gtk_scrolled_window_get_hadjustment", unsafe extern "C" fn(Ptr) -> Ptr),
            gtk_scrolled_window_get_vadjustment: gs!("gtk_scrolled_window_get_vadjustment", unsafe extern "C" fn(Ptr) -> Ptr),
            gtk_adjustment_get_value: gs!("gtk_adjustment_get_value", unsafe extern "C" fn(Ptr) -> f64),
            gtk_adjustment_set_value: gs!("gtk_adjustment_set_value", unsafe extern "C" fn(Ptr, f64)),
            gtk_adjustment_get_upper: gs!("gtk_adjustment_get_upper", unsafe extern "C" fn(Ptr) -> f64),
            gtk_adjustment_get_page_size: gs!("gtk_adjustment_get_page_size", unsafe extern "C" fn(Ptr) -> f64),
            gtk_text_buffer_create_mark: gs!("gtk_text_buffer_create_mark", unsafe extern "C" fn(Ptr, *const c_char, *const TextIter, c_int) -> Ptr),
            gtk_text_buffer_move_mark: gs!("gtk_text_buffer_move_mark", unsafe extern "C" fn(Ptr, Ptr, *const TextIter)),
            gtk_text_buffer_insert: gs!("gtk_text_buffer_insert", unsafe extern "C" fn(Ptr, *mut TextIter, *const c_char, c_int)),
            gtk_text_buffer_insert_with_tags_by_name: gs!("gtk_text_buffer_insert_with_tags_by_name", unsafe extern "C" fn(Ptr, *mut TextIter, *const c_char, c_int, *const c_char, ...)),
            gtk_text_buffer_place_cursor: gs!("gtk_text_buffer_place_cursor", unsafe extern "C" fn(Ptr, *const TextIter)),
            gtk_text_buffer_apply_tag_by_name: gs!("gtk_text_buffer_apply_tag_by_name", unsafe extern "C" fn(Ptr, *const c_char, *const TextIter, *const TextIter)),
            gtk_text_buffer_remove_tag_by_name: gs!("gtk_text_buffer_remove_tag_by_name", unsafe extern "C" fn(Ptr, *const c_char, *const TextIter, *const TextIter)),
            gtk_text_buffer_get_bounds: gs!("gtk_text_buffer_get_bounds", unsafe extern "C" fn(Ptr, *mut TextIter, *mut TextIter)),
            gtk_text_iter_forward_search: gs!("gtk_text_iter_forward_search", unsafe extern "C" fn(*const TextIter, *const c_char, c_uint, *mut TextIter, *mut TextIter, *const TextIter) -> c_int),
            gtk_text_iter_compare: gs!("gtk_text_iter_compare", unsafe extern "C" fn(*const TextIter, *const TextIter) -> c_int),
            gtk_text_iter_get_offset: gs!("gtk_text_iter_get_offset", unsafe extern "C" fn(*const TextIter) -> c_int),
            gtk_box_new: gs!("gtk_box_new", unsafe extern "C" fn(c_int, c_int) -> Ptr),
            gtk_box_append: gs!("gtk_box_append", unsafe extern "C" fn(Ptr, Ptr)),
            gtk_button_new_from_icon_name: gs!("gtk_button_new_from_icon_name", unsafe extern "C" fn(*const c_char) -> Ptr),
            gtk_button_new_with_label: gs!("gtk_button_new_with_label", unsafe extern "C" fn(*const c_char) -> Ptr),
            gtk_menu_button_new: gs!("gtk_menu_button_new", unsafe extern "C" fn() -> Ptr),
            gtk_label_new: gs!("gtk_label_new", unsafe extern "C" fn(*const c_char) -> Ptr),
            gtk_label_set_text: gs!("gtk_label_set_text", unsafe extern "C" fn(Ptr, *const c_char)),
            gtk_label_get_text: gs!("gtk_label_get_text", unsafe extern "C" fn(Ptr) -> *const c_char),
            gtk_widget_add_css_class: gs!("gtk_widget_add_css_class", unsafe extern "C" fn(Ptr, *const c_char)),
            gtk_widget_set_visible: gs!("gtk_widget_set_visible", unsafe extern "C" fn(Ptr, c_int)),
            gtk_widget_set_size_request: gs!("gtk_widget_set_size_request", unsafe extern "C" fn(Ptr, c_int, c_int)),
            gtk_widget_set_margin_start: gs!("gtk_widget_set_margin_start", unsafe extern "C" fn(Ptr, c_int)),
            gtk_widget_set_margin_end: gs!("gtk_widget_set_margin_end", unsafe extern "C" fn(Ptr, c_int)),
            gtk_widget_set_margin_top: gs!("gtk_widget_set_margin_top", unsafe extern "C" fn(Ptr, c_int)),
            gtk_widget_set_margin_bottom: gs!("gtk_widget_set_margin_bottom", unsafe extern "C" fn(Ptr, c_int)),
            gtk_widget_set_hexpand: gs!("gtk_widget_set_hexpand", unsafe extern "C" fn(Ptr, c_int)),
            gtk_widget_set_vexpand: gs!("gtk_widget_set_vexpand", unsafe extern "C" fn(Ptr, c_int)),
            gtk_widget_grab_focus: gs!("gtk_widget_grab_focus", unsafe extern "C" fn(Ptr) -> c_int),
            gtk_widget_add_controller: gs!("gtk_widget_add_controller", unsafe extern "C" fn(Ptr, Ptr)),
            gtk_widget_get_display: gs!("gtk_widget_get_display", unsafe extern "C" fn(Ptr) -> Ptr),
            gtk_widget_set_tooltip_text: gs!("gtk_widget_set_tooltip_text", unsafe extern "C" fn(Ptr, *const c_char)),
            gtk_widget_create_pango_layout: gs!("gtk_widget_create_pango_layout", unsafe extern "C" fn(Ptr, *const c_char) -> Ptr),
            gtk_event_controller_key_new: gs!("gtk_event_controller_key_new", unsafe extern "C" fn() -> Ptr),
            gtk_event_controller_set_propagation_phase: gs!("gtk_event_controller_set_propagation_phase", unsafe extern "C" fn(Ptr, c_int)),
            gtk_css_provider_new: gs!("gtk_css_provider_new", unsafe extern "C" fn() -> Ptr),
            gtk_css_provider_load_from_string: gs!("gtk_css_provider_load_from_string", unsafe extern "C" fn(Ptr, *const c_char)),
            gtk_style_context_add_provider_for_display: gs!("gtk_style_context_add_provider_for_display", unsafe extern "C" fn(Ptr, Ptr, c_uint)),
            gtk_entry_new: gs!("gtk_entry_new", unsafe extern "C" fn() -> Ptr),
            gtk_editable_get_text: gs!("gtk_editable_get_text", unsafe extern "C" fn(Ptr) -> *const c_char),
            gtk_file_dialog_new: gs!("gtk_file_dialog_new", unsafe extern "C" fn() -> Ptr),
            gtk_file_dialog_open: gs!("gtk_file_dialog_open", unsafe extern "C" fn(Ptr, Ptr, Ptr, Option<unsafe extern "C" fn(Ptr, Ptr, Ptr)>, Ptr)),
            gtk_file_dialog_open_finish: gs!("gtk_file_dialog_open_finish", unsafe extern "C" fn(Ptr, Ptr, *mut Ptr) -> Ptr),
            gtk_application_set_accels_for_action: gs!("gtk_application_set_accels_for_action", unsafe extern "C" fn(Ptr, *const c_char, *const *const c_char)),
            adw_application_new: gs!(adw "adw_application_new", unsafe extern "C" fn(*const c_char, c_uint) -> Ptr),
            adw_application_window_new: gs!(adw "adw_application_window_new", unsafe extern "C" fn(Ptr) -> Ptr),
            adw_header_bar_new: gs!(adw "adw_header_bar_new", unsafe extern "C" fn() -> Ptr),
            adw_toolbar_view_new: gs!(adw "adw_toolbar_view_new", unsafe extern "C" fn() -> Ptr),
            adw_toolbar_view_add_top_bar: gs!(adw "adw_toolbar_view_add_top_bar", unsafe extern "C" fn(Ptr, Ptr)),
            adw_toolbar_view_set_content: gs!(adw "adw_toolbar_view_set_content", unsafe extern "C" fn(Ptr, Ptr)),
            adw_window_title_new: gs!(adw "adw_window_title_new", unsafe extern "C" fn(*const c_char, *const c_char) -> Ptr),
            adw_status_page_new: gs!(adw "adw_status_page_new", unsafe extern "C" fn() -> Ptr),
            adw_status_page_set_title: gs!(adw "adw_status_page_set_title", unsafe extern "C" fn(Ptr, *const c_char)),
            adw_status_page_set_description: gs!(adw "adw_status_page_set_description", unsafe extern "C" fn(Ptr, *const c_char)),
            adw_status_page_set_child: gs!(adw "adw_status_page_set_child", unsafe extern "C" fn(Ptr, Ptr)),
            adw_style_manager_get_default: gs!(adw "adw_style_manager_get_default", unsafe extern "C" fn() -> Ptr),
            adw_style_manager_get_dark: gs!(adw "adw_style_manager_get_dark", unsafe extern "C" fn(Ptr) -> c_int),
            pango_layout_set_text: gs!(pango "pango_layout_set_text", unsafe extern "C" fn(Ptr, *const c_char, c_int)),
            pango_layout_get_size: gs!(pango "pango_layout_get_size", unsafe extern "C" fn(Ptr, *mut c_int, *mut c_int)),
            pango_layout_set_width: gs!(pango "pango_layout_set_width", unsafe extern "C" fn(Ptr, c_int)),
            pango_layout_set_wrap: gs!(pango "pango_layout_set_wrap", unsafe extern "C" fn(Ptr, c_int)),
            pango_layout_set_markup: gs!(pango "pango_layout_set_markup", unsafe extern "C" fn(Ptr, *const c_char, c_int)),
            pango_layout_get_line_count: gs!(pango "pango_layout_get_line_count", unsafe extern "C" fn(Ptr) -> c_int),
            pango_layout_get_line_readonly: gs!(pango "pango_layout_get_line_readonly", unsafe extern "C" fn(Ptr, c_int) -> Ptr),
            pango_layout_line_get_start_index: gs!(pango "pango_layout_line_get_start_index", unsafe extern "C" fn(Ptr) -> c_int),
            pango_layout_get_context: gs!(pango "pango_layout_get_context", unsafe extern "C" fn(Ptr) -> Ptr),
            pango_context_get_font_description: gs!(pango "pango_context_get_font_description", unsafe extern "C" fn(Ptr) -> Ptr),
            pango_font_description_copy: gs!(pango "pango_font_description_copy", unsafe extern "C" fn(Ptr) -> Ptr),
            pango_layout_set_font_description: gs!(pango "pango_layout_set_font_description", unsafe extern "C" fn(Ptr, Ptr)),
            pango_font_description_from_string: gs!(pango "pango_font_description_from_string", unsafe extern "C" fn(*const c_char) -> Ptr),
            pango_font_description_set_absolute_size: gs!(pango "pango_font_description_set_absolute_size", unsafe extern "C" fn(Ptr, f64)),
            pango_font_description_set_weight: gs!(pango "pango_font_description_set_weight", unsafe extern "C" fn(Ptr, c_int)),
            pango_font_description_free: gs!(pango "pango_font_description_free", unsafe extern "C" fn(Ptr)),
            g_object_set: gs!(go "g_object_set", unsafe extern "C" fn(Ptr, *const c_char, ...)),
            g_object_unref: gs!(go "g_object_unref", unsafe extern "C" fn(Ptr)),
            g_object_ref: gs!(go "g_object_ref", unsafe extern "C" fn(Ptr) -> Ptr),
            g_object_ref_sink: gs!(go "g_object_ref_sink", unsafe extern "C" fn(Ptr) -> Ptr),
            gtk_widget_paintable_new: gs!("gtk_widget_paintable_new", unsafe extern "C" fn(Ptr) -> Ptr),
            gtk_snapshot_new: gs!("gtk_snapshot_new", unsafe extern "C" fn() -> Ptr),
            gdk_paintable_snapshot: gs!("gdk_paintable_snapshot", unsafe extern "C" fn(Ptr, Ptr, f64, f64)),
            gtk_snapshot_free_to_node: gs!("gtk_snapshot_free_to_node", unsafe extern "C" fn(Ptr) -> Ptr),
            gsk_render_node_unref: gs!("gsk_render_node_unref", unsafe extern "C" fn(Ptr)),
            gtk_native_get_renderer: gs!("gtk_native_get_renderer", unsafe extern "C" fn(Ptr) -> Ptr),
            gsk_renderer_render_texture: gs!("gsk_renderer_render_texture", unsafe extern "C" fn(Ptr, Ptr, Ptr) -> Ptr),
            gdk_texture_save_to_png: gs!("gdk_texture_save_to_png", unsafe extern "C" fn(Ptr, *const c_char) -> c_int),
            gtk_widget_get_width: gs!("gtk_widget_get_width", unsafe extern "C" fn(Ptr) -> c_int),
            gtk_widget_get_height: gs!("gtk_widget_get_height", unsafe extern "C" fn(Ptr) -> c_int),
            gtk_editable_set_text: gs!("gtk_editable_set_text", unsafe extern "C" fn(Ptr, *const c_char)),
            g_action_group_activate_action: gs!(gio "g_action_group_activate_action", unsafe extern "C" fn(Ptr, *const c_char, Ptr)),
            g_timeout_add: gs!(glib "g_timeout_add", unsafe extern "C" fn(c_uint, Option<unsafe extern "C" fn(Ptr) -> c_int>, Ptr) -> c_uint),
            g_signal_connect_data: gs!(go "g_signal_connect_data", unsafe extern "C" fn(Ptr, *const c_char, Ptr, Ptr, Ptr, c_uint) -> c_ulong),
            g_menu_new: gs!(gio "g_menu_new", unsafe extern "C" fn() -> Ptr),
            g_menu_append: gs!(gio "g_menu_append", unsafe extern "C" fn(Ptr, *const c_char, *const c_char)),
            g_menu_append_submenu: gs!(gio "g_menu_append_submenu", unsafe extern "C" fn(Ptr, *const c_char, Ptr)),
            g_simple_action_new: gs!(gio "g_simple_action_new", unsafe extern "C" fn(*const c_char, Ptr) -> Ptr),
            g_action_map_add_action: gs!(gio "g_action_map_add_action", unsafe extern "C" fn(Ptr, Ptr)),
            g_application_run: gs!(gio "g_application_run", unsafe extern "C" fn(Ptr, c_int, *mut *const c_char) -> c_int),
            g_file_peek_path: gs!(gio "g_file_peek_path", unsafe extern "C" fn(Ptr) -> *const c_char),
            g_timeout_add_seconds: gs!(glib "g_timeout_add_seconds", unsafe extern "C" fn(c_uint, Option<unsafe extern "C" fn(Ptr) -> c_int>, Ptr) -> c_uint),
        };
        Ok(lib)
    }
}

static LIB: OnceLock<Lib> = OnceLock::new();

#[inline]
fn l() -> &'static Lib {
    LIB.get().unwrap()
}

// Loaded only when requested: a GTK build without printing must still open
// documents (and must not affect the terminal backend).
#[derive(Clone, Copy)]
struct PrintLib {
    new: unsafe extern "C" fn() -> Ptr,
    set_unit: unsafe extern "C" fn(Ptr, c_int),
    set_full_page: unsafe extern "C" fn(Ptr, c_int),
    set_async: unsafe extern "C" fn(Ptr, c_int),
    set_pages: unsafe extern "C" fn(Ptr, c_int),
    set_setup: unsafe extern "C" fn(Ptr, Ptr),
    run: unsafe extern "C" fn(Ptr, c_int, Ptr, *mut Ptr) -> c_int,
    cancel: unsafe extern "C" fn(Ptr),
    width: unsafe extern "C" fn(Ptr) -> f64,
    height: unsafe extern "C" fn(Ptr) -> f64,
    cairo: unsafe extern "C" fn(Ptr) -> Ptr,
    setup_new: unsafe extern "C" fn() -> Ptr,
    paper_new: unsafe extern "C" fn(*const c_char) -> Ptr,
    paper_free: unsafe extern "C" fn(Ptr),
    setup_paper: unsafe extern "C" fn(Ptr, Ptr),
    setup_orientation: unsafe extern "C" fn(Ptr, c_int),
    disconnect: unsafe extern "C" fn(Ptr, c_ulong),
    hard_margins: unsafe extern "C" fn(Ptr, *mut f64, *mut f64, *mut f64, *mut f64) -> c_int,
    export_filename: unsafe extern "C" fn(Ptr, *const c_char),
}

static PRINT_LIB: OnceLock<Result<PrintLib, String>> = OnceLock::new();

impl PrintLib {
    unsafe fn load() -> Result<Self, String> {
        PRINT_LIB
            .get_or_init(|| Self::load_uncached())
            .clone()
    }
    unsafe fn load_uncached() -> Result<Self, String> {
        let h = expect(dlopen(c"libgtk-4.so.1".as_ptr(), RTLD_LAZY | RTLD_GLOBAL), "GTK printing")?;
        let go = expect(dlopen(c"libgobject-2.0.so.0".as_ptr(), RTLD_LAZY | RTLD_GLOBAL), "GObject")?;
        Ok(Self {
            new: tf(h, "gtk_print_operation_new")?,
            set_unit: tf(h, "gtk_print_operation_set_unit")?,
            set_full_page: tf(h, "gtk_print_operation_set_use_full_page")?,
            set_async: tf(h, "gtk_print_operation_set_allow_async")?,
            set_pages: tf(h, "gtk_print_operation_set_n_pages")?,
            set_setup: tf(h, "gtk_print_operation_set_default_page_setup")?,
            run: tf(h, "gtk_print_operation_run")?,
            cancel: tf(h, "gtk_print_operation_cancel")?,
            width: tf(h, "gtk_print_context_get_width")?,
            height: tf(h, "gtk_print_context_get_height")?,
            cairo: tf(h, "gtk_print_context_get_cairo_context")?,
            setup_new: tf(h, "gtk_page_setup_new")?,
            paper_new: tf(h, "gtk_paper_size_new")?,
            paper_free: tf(h, "gtk_paper_size_free")?,
            setup_paper: tf(h, "gtk_page_setup_set_paper_size")?,
            setup_orientation: tf(h, "gtk_page_setup_set_orientation")?,
            disconnect: tf(go, "g_signal_handler_disconnect")?,
            hard_margins: tf(h, "gtk_print_context_get_hard_margins")?,
            export_filename: tf(h, "gtk_print_operation_set_export_filename")?,
        })
    }
}

#[derive(Clone, Copy)]
struct SaveLib {
    save: unsafe extern "C" fn(Ptr, Ptr, Ptr, Option<unsafe extern "C" fn(Ptr, Ptr, Ptr)>, Ptr),
    finish: unsafe extern "C" fn(Ptr, Ptr, *mut Ptr) -> Ptr,
    name: unsafe extern "C" fn(Ptr, *const c_char),
    dismissed: unsafe extern "C" fn(Ptr, c_uint, c_int) -> c_int,
    dialog_domain: unsafe extern "C" fn() -> c_uint,
    io_domain: unsafe extern "C" fn() -> c_uint,
    hold: unsafe extern "C" fn(Ptr),
    release: unsafe extern "C" fn(Ptr),
}

static SAVE_LIB: OnceLock<Result<SaveLib, String>> = OnceLock::new();

impl SaveLib {
    unsafe fn load() -> Result<Self, String> {
        SAVE_LIB
            .get_or_init(|| Self::load_uncached())
            .clone()
    }
    unsafe fn load_uncached() -> Result<Self, String> {
        let gtk = expect(dlopen(c"libgtk-4.so.1".as_ptr(), RTLD_LAZY | RTLD_GLOBAL), "GTK PDF save dialog")?;
        let glib = expect(dlopen(c"libglib-2.0.so.0".as_ptr(), RTLD_LAZY | RTLD_GLOBAL), "GLib")?;
        let gio = expect(dlopen(c"libgio-2.0.so.0".as_ptr(), RTLD_LAZY | RTLD_GLOBAL), "GIO")?;
        Ok(Self {
            save: tf(gtk, "gtk_file_dialog_save")?,
            finish: tf(gtk, "gtk_file_dialog_save_finish")?,
            name: tf(gtk, "gtk_file_dialog_set_initial_name")?,
            dismissed: tf(glib, "g_error_matches")?,
            dialog_domain: tf(gtk, "gtk_dialog_error_quark")?,
            io_domain: tf(gio, "g_io_error_quark")?,
            hold: tf(gio, "g_application_hold")?,
            release: tf(gio, "g_application_release")?,
        })
    }
}

#[repr(C)]
struct OutputError { domain: c_uint, code: c_int, message: *const c_char }

unsafe fn output_error(error: Ptr) -> String {
    if error.is_null() { return "The operation failed without an error description.".into(); }
    let message = (*(error as *const OutputError)).message;
    let text = if message.is_null() { "Unknown output error".into() }
        else { CStr::from_ptr(message).to_string_lossy().into_owned() };
    (l().g_error_free)(error);
    text
}

// A separate application window also works after the originating document
// window closes. No asynchronous output callback ever dereferences APP.
unsafe fn output_message(application: Ptr, title: &str, message: &str) {
    let api = match OutputFormLib::load() {
        Ok(api) => api,
        Err(e) => { eprintln!("mdglass: {title}: {message} ({e})"); return; }
    };
    let win = (api.dialog)();
    set_o(win, "application", application);
    (l().gtk_window_set_title)(win, cstr(title).as_ptr());
    (l().gtk_window_set_default_size)(win, 520, 180);
    (api.button)(win, c"Close".as_ptr(), -7);
    let label = (l().gtk_label_new)(cstr(message).as_ptr());
    set_b(label, "wrap", true);
    set_b(label, "selectable", true);
    for f in [l().gtk_widget_set_margin_start, l().gtk_widget_set_margin_end,
              l().gtk_widget_set_margin_top, l().gtk_widget_set_margin_bottom] { f(label, 24); }
    (l().gtk_box_append)((api.content)(win), label);
    (l().g_signal_connect_data)(win, c"response".as_ptr(),
        cbptr::<unsafe extern "C" fn(Ptr, c_int, Ptr)>(output_message_response),
        std::ptr::null_mut(), std::ptr::null_mut(), 0);
    (l().gtk_window_present)(win);
}

unsafe extern "C" fn output_message_response(dialog: Ptr, _: c_int, _: Ptr) {
    let _ = output_guard(|| {
        if let Ok(api) = OutputFormLib::load() { (api.destroy)(dialog); }
    });
}

// Catch all Rust failures before returning to GTK's C signal machinery.
fn output_guard(f: impl FnOnce()) -> bool {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_ok()
}

struct NativePrint {
    api: PrintLib,
    source: String,
    settings: crate::output::Settings,
    job: Option<crate::output::PrintJob>,
    error: Option<String>,
    warnings: Vec<String>,
}

unsafe extern "C" fn output_begin(operation: Ptr, context: Ptr, data: Ptr) {
    let state = &mut *(data as *mut NativePrint);
    if !output_guard(|| {
        // GTK_UNIT_POINTS=1 also controls hard-margin units. Full-page
        // dimensions match PDF geometry; enlarge only margins that would clip.
        let (mut top, mut bottom, mut left, mut right) = (0.0, 0.0, 0.0, 0.0);
        if (state.api.hard_margins)(context, &mut top, &mut bottom, &mut left, &mut right) != 0 {
            let hardware = top.max(bottom).max(left).max(right);
            if hardware.is_finite() && hardware > state.settings.margin {
                state.warnings.push(format!("Printer margins require {:.1} pt instead of {:.1} pt.", hardware, state.settings.margin));
                state.settings.margin = hardware;
            }
        }
        match crate::output::PrintJob::for_page(&state.source, &state.settings,
            (state.api.width)(context), (state.api.height)(context)) {
            Ok(job) => {
                let count = job.page_count();
                if count == 0 || count > c_int::MAX as usize {
                    state.error = Some("Invalid print page count".into());
                    (state.api.cancel)(operation);
                } else {
                    eprintln!("mdglass-print: prepared {count} pages");
                    (state.api.set_pages)(operation, count as c_int);
                    state.job = Some(job);
                }
            }
            Err(e) => { state.error = Some(e); (state.api.cancel)(operation); }
        }
    }) {
        state.error = Some("Could not prepare the print job.".into());
        (state.api.cancel)(operation);
    }
}

unsafe extern "C" fn output_draw(operation: Ptr, context: Ptr, page: c_int, data: Ptr) {
    let state = &mut *(data as *mut NativePrint);
    if !output_guard(|| {
        let result = match state.job.as_ref() {
            Some(job) if page >= 0 => job.draw_page(page as usize, (state.api.cairo)(context)),
            _ => Err("Print job was not prepared".into()),
        };
        if let Err(e) = result { state.error = Some(e); (state.api.cancel)(operation); }
        else { eprintln!("mdglass-print: drew page {}", page + 1); }
    }) {
        state.error = Some("Could not draw the printed page.".into());
        (state.api.cancel)(operation);
    }
}

unsafe extern "C" fn act_print(_: Ptr, _: Ptr, _: Ptr) {
    let _ = output_guard(|| start_output_settings(true));
}

struct OutputOperation {
    operation: Ptr,
    disconnect: unsafe extern "C" fn(Ptr, c_ulong),
    begin: c_ulong,
    draw: c_ulong,
}

impl Drop for OutputOperation {
    fn drop(&mut self) { unsafe {
        for id in [self.begin, self.draw] {
            if id != 0 { (self.disconnect)(self.operation, id); }
        }
        (l().g_object_unref)(self.operation);
    } }
}

unsafe fn run_native_print(request: PdfSave, export: Option<&Path>) -> Result<(), String> {
        let window = if (l().gtk_window_get_application)(request.window).is_null() {
            std::ptr::null_mut()
        } else { request.window };
        let api = PrintLib::load()?;
        if let Some(path) = export { refuse_input_overwrite(&request, path)?; }
        use std::os::unix::ffi::OsStrExt;
        let export_filename = export.map(|path| CString::new(path.as_os_str().as_bytes()))
            .transpose().map_err(|_| "Invalid export filename")?;
        let mut state = NativePrint { api, source: request.source.clone(), settings: request.settings.clone(), job: None, error: None, warnings: Vec::new() };
        let op = (state.api.new)();
        // Declared after state, so even a caught Rust panic disconnects all
        // callbacks before their borrowed stack data is destroyed.
        let mut operation = OutputOperation { operation: op, disconnect: state.api.disconnect, begin: 0, draw: 0 };
        (state.api.set_unit)(op, 1);
        (state.api.set_full_page)(op, 1);
        // Synchronous run keeps stack callback data alive through cancellation
        // and nested main-loop dispatch, without borrowing App across either.
        (state.api.set_async)(op, 0);
        let setup = (state.api.setup_new)();
        let paper_name = match state.settings.paper {
            crate::output::Paper::A4 => c"iso_a4", crate::output::Paper::Letter => c"na_letter",
            crate::output::Paper::A3 => c"iso_a3", crate::output::Paper::Legal => c"na_legal",
        };
        let paper = (state.api.paper_new)(paper_name.as_ptr());
        (state.api.setup_paper)(setup, paper);
        (state.api.paper_free)(paper);
        (state.api.setup_orientation)(setup, if state.settings.landscape { 1 } else { 0 });
        (state.api.set_setup)(op, setup);
        (l().g_object_unref)(setup);
        let data = &mut state as *mut NativePrint as Ptr;
        operation.begin = (l().g_signal_connect_data)(op, c"begin-print".as_ptr(),
            cbptr::<unsafe extern "C" fn(Ptr, Ptr, Ptr)>(output_begin), data, std::ptr::null_mut(), 0);
        operation.draw = (l().g_signal_connect_data)(op, c"draw-page".as_ptr(),
            cbptr::<unsafe extern "C" fn(Ptr, Ptr, c_int, Ptr)>(output_draw), data, std::ptr::null_mut(), 0);
        let mut error = std::ptr::null_mut();
        let action = if let Some(filename) = export_filename {
            (state.api.export_filename)(op, filename.as_ptr());
            3 // GTK_PRINT_OPERATION_ACTION_EXPORT
        } else { 0 }; // PRINT_DIALOG
        let result = (state.api.run)(op, action, window, &mut error);
        if result == 3 || !(0..=3).contains(&result) {
            // allow_async=false forbids IN_PROGRESS. Stop a misbehaving
            // backend before disconnecting its borrowed callback state.
            (state.api.cancel)(op);
        }
        // Backends may retain the operation even after synchronous completion.
        // Disconnect explicitly before the stack callback state goes away.
        drop(operation);
        if !error.is_null() { state.error = Some(output_error(error)); }
        if let Some(e) = state.error { return Err(e); }
        match result {
          0 => return Err("Printing failed.".into()), // ERROR
          1 => { // APPLY
            if let Some(job) = state.job {
                state.warnings.extend_from_slice(job.warnings());
            }
            if !state.warnings.is_empty() && export.is_none() { eprintln!("mdglass: Print warnings: {}", state.warnings.join("\n")); }
            for warning in &state.warnings { eprintln!("mdglass-print: {warning}"); }
          }
          2 if export.is_none() => {} // CANCEL is a normal interactive outcome
          2 => return Err("Native PDF printing was cancelled.".into()),
          3 => return Err("Print backend unexpectedly started an asynchronous operation.".into()),
          _ => return Err(format!("Print backend returned unknown result {result}.")),
        }
        Ok(())
}

struct PdfSave {
    api: SaveLib,
    application: Ptr,
    window: Ptr,
    source: String,
    settings: crate::output::Settings,
    current_path: Option<std::path::PathBuf>,
}

impl Drop for PdfSave {
    fn drop(&mut self) { unsafe {
        (l().g_object_unref)(self.window);
        (self.api.release)(self.application);
        (l().g_object_unref)(self.application);
    } }
}

unsafe extern "C" fn output_saved(dialog: Ptr, result: Ptr, data: Ptr) {
    let _ = output_guard(|| {
        let mut state = Box::from_raw(data as *mut PdfSave);
        let application = state.application;
        if !output_guard(|| {
            let mut error = std::ptr::null_mut();
            let file = (state.api.finish)(dialog, result, &mut error);
            if file.is_null() {
                if !error.is_null() {
                    // GTK_DIALOG_ERROR_CANCELLED=1 / DISMISSED=2 and
                    // G_IO_ERROR_CANCELLED=19 are expected, silent outcomes.
                    let cancelled = (state.api.dismissed)(error, (state.api.dialog_domain)(), 1) != 0
                        || (state.api.dismissed)(error, (state.api.dialog_domain)(), 2) != 0
                        || (state.api.dismissed)(error, (state.api.io_domain)(), 19) != 0;
                    let message = output_error(error);
                    if !cancelled { output_message(state.application, "PDF export failed", &message); }
                } else { output_message(state.application, "PDF export failed", "No destination was returned."); }
                return;
            }
            if !error.is_null() { (l().g_error_free)(error); }
            let path = (l().g_file_peek_path)(file);
            let destination = if path.is_null() { Err("Choose a local file for PDF export.".to_string()) }
                else {
                    // GFile paths need not be UTF-8 on Unix.
                    use std::os::unix::ffi::OsStrExt;
                    let path = Path::new(std::ffi::OsStr::from_bytes(CStr::from_ptr(path).to_bytes()));
                    refuse_input_overwrite(&state, path).map(|_| path.to_path_buf())
                };
            (l().g_object_unref)(file);
            let outcome = destination.and_then(|path| start_pdf_worker(&mut state, path, false, false));
            match outcome {
                Ok(()) => {}
                Err(e) => output_message(state.application, "PDF export failed", &e),
            }
        }) { output_message(application, "PDF export failed", "An unexpected error interrupted PDF export."); }
        (l().g_object_unref)(dialog);
    });
}

unsafe extern "C" fn act_export_pdf(_: Ptr, _: Ptr, _: Ptr) {
    let _ = output_guard(|| start_output_settings(false));
}

fn refuse_input_overwrite(request: &PdfSave, path: &Path) -> Result<(), String> {
    if request.current_path.as_ref().is_some_and(|input| crate::same_file(input, path))
        || (request.current_path.is_none() && crate::stdin_is_file(path)) {
        Err("Refusing to overwrite the input document (including a symlink or hardlink alias).".into())
    } else { Ok(()) }
}

unsafe fn snapshot_output() -> Result<PdfSave, String> {
    if !document_open() { return Err("The document window is closed.".into()); }
    with_app(|a| {
        let source = a.src_cache.clone().ok_or("Open a document before printing or exporting.")?;
        let settings = a.output_settings.borrow().clone();
        let current_path = if a.content.is_none() { a.files.get(a.idx).cloned() } else { None };
        let api = SaveLib::load()?;
        let window = (l().g_object_ref)(a.win);
        let application = (l().g_object_ref)(a.app);
        (api.hold)(application);
        Ok(PdfSave { api, application, window, source, settings, current_path })
    })
}

unsafe fn save_pdf_dialog(state: PdfSave) {
    let dialog = (l().gtk_file_dialog_new)();
    let default_name = state
        .current_path
        .as_ref()
        .and_then(|p| p.file_stem())
        .map(|s| format!("{}.pdf", s.to_string_lossy()))
        .filter(|s| !s.is_empty() && !s.contains('/'))
        .unwrap_or_else(|| "document.pdf".to_string());
    (state.api.name)(dialog, cstr(&default_name).as_ptr());
    let window = if (l().gtk_window_get_application)(state.window).is_null() {
        std::ptr::null_mut()
    } else { state.window };
    let state = Box::new(state);
    let save = state.api.save;
    save(dialog, window, std::ptr::null_mut(), Some(output_saved), Box::into_raw(state) as Ptr);
}

type SourceCallback = Option<unsafe extern "C" fn(Ptr) -> c_int>;
type SourceDestroy = Option<unsafe extern "C" fn(Ptr)>;

#[derive(Clone, Copy)]
struct PdfWorkerLib {
    timeout: unsafe extern "C" fn(c_int, c_uint, SourceCallback, Ptr, SourceDestroy) -> c_uint,
    disconnect: unsafe extern "C" fn(Ptr, c_ulong),
    destroy: unsafe extern "C" fn(Ptr),
}

static PDF_WORKER_LIB: OnceLock<Result<PdfWorkerLib, String>> = OnceLock::new();

impl PdfWorkerLib {
    unsafe fn load() -> Result<Self, String> {
        PDF_WORKER_LIB
            .get_or_init(|| Self::load_uncached())
            .clone()
    }
    unsafe fn load_uncached() -> Result<Self, String> {
        let gtk = expect(dlopen(c"libgtk-4.so.1".as_ptr(), RTLD_LAZY | RTLD_GLOBAL), "GTK PDF progress")?;
        let glib = expect(dlopen(c"libglib-2.0.so.0".as_ptr(), RTLD_LAZY | RTLD_GLOBAL), "GLib")?;
        let go = expect(dlopen(c"libgobject-2.0.so.0".as_ptr(), RTLD_LAZY | RTLD_GLOBAL), "GObject")?;
        Ok(Self {
            timeout: tf(glib, "g_timeout_add_full")?,
            disconnect: tf(go, "g_signal_handler_disconnect")?,
            destroy: tf(gtk, "gtk_window_destroy")?,
        })
    }
}

// Exclusively main-thread state. The timeout's destroy notifier owns this
// allocation; signal handlers only borrow it until Drop disconnects them.
struct PdfWorker {
    api: PdfWorkerLib,
    application: Ptr,
    release: unsafe extern "C" fn(Ptr),
    window: Ptr,
    label: Ptr,
    button: Ptr,
    clicked: c_ulong,
    close: c_ulong,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    result: std::sync::mpsc::Receiver<Result<Vec<String>, String>>,
    scripted: bool,
    marker: &'static str,
}

impl Drop for PdfWorker {
    fn drop(&mut self) { unsafe {
        self.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        if self.clicked != 0 { (self.api.disconnect)(self.button, self.clicked); }
        if self.close != 0 { (self.api.disconnect)(self.window, self.close); }
        (self.api.destroy)(self.window);
        (l().g_object_unref)(self.button);
        (l().g_object_unref)(self.label);
        (l().g_object_unref)(self.window);
        (self.release)(self.application);
        (l().g_object_unref)(self.application);
    } }
}

unsafe fn cancel_pdf_worker(data: Ptr) {
    let state = &*(data as *const PdfWorker);
    state.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    (l().gtk_label_set_text)(state.label, c"Cancelling PDF export…".as_ptr());
    set_b(state.button, "sensitive", false);
}

unsafe extern "C" fn pdf_worker_cancel(_: Ptr, data: Ptr) {
    let _ = output_guard(|| cancel_pdf_worker(data));
}

unsafe extern "C" fn pdf_worker_close(_: Ptr, data: Ptr) -> c_int {
    let _ = output_guard(|| cancel_pdf_worker(data));
    1 // keep widgets and borrowed callback data alive until the worker finishes
}

unsafe extern "C" fn pdf_worker_free(data: Ptr) {
    let _ = output_guard(|| drop(Box::from_raw(data as *mut PdfWorker)));
}

unsafe extern "C" fn pdf_worker_poll(data: Ptr) -> c_int {
    let mut keep = 0;
    let _ = output_guard(|| {
        let state = &*(data as *const PdfWorker);
        if !output_guard(|| {
            use std::sync::mpsc::TryRecvError;
            let outcome = match state.result.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => { keep = 1; return; }
                Err(TryRecvError::Disconnected) => Err("PDF export worker stopped without a result.".into()),
            };
            match outcome {
                Ok(warnings) => {
                    if state.scripted {
                        eprintln!("mdglass-script: {} done ok", state.marker);
                        for warning in warnings { eprintln!("mdglass-script: PDF warning: {warning}"); }
                    } else {
                        for warning in warnings { eprintln!("mdglass: PDF warning: {warning}"); }
                    }
                }
                Err(e) if e == "PDF export cancelled" => {
                    if state.scripted { eprintln!("mdglass-script: {} done cancelled", state.marker); }
                }
                Err(e) => {
                    if state.scripted { eprintln!("mdglass-script: {} FAILED: {e}", state.marker); }
                    output_message(state.application, "PDF export failed", &e);
                }
            }
        }) {
            output_message(state.application, "PDF export failed", "Could not receive the PDF export result.");
        }
    });
    keep // GLib calls pdf_worker_free when this returns G_SOURCE_REMOVE (0)
}

unsafe fn start_pdf_worker(request: &mut PdfSave, path: std::path::PathBuf, immediate_cancel: bool, scripted: bool) -> Result<(), String> {
    refuse_input_overwrite(request, &path)?;
    let api = PdfWorkerLib::load()?;
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(immediate_cancel));
    let mut settings = request.settings.clone();
    settings.cancel = Some(cancel.clone());
    let source = std::mem::take(&mut request.source);
    let (sender, result) = std::sync::mpsc::channel();
    let application = (l().g_object_ref)(request.application);
    (request.api.hold)(application);
    let window = (l().adw_application_window_new)(application);
    (l().g_object_ref)(window); // survives any external attempt to close it
    (l().gtk_window_set_title)(window, c"Exporting PDF".as_ptr());
    (l().gtk_window_set_default_size)(window, 400, 150);
    let content = (l().gtk_box_new)(ORIENT_VERTICAL, 16);
    for f in [l().gtk_widget_set_margin_start, l().gtk_widget_set_margin_end,
              l().gtk_widget_set_margin_top, l().gtk_widget_set_margin_bottom] { f(content, 24); }
    let label = (l().gtk_label_new)(c"Exporting PDF…".as_ptr());
    let button = (l().gtk_button_new_with_label)(c"Cancel".as_ptr());
    // Ref child widgets too so Drop / cancel never touch freed pointers if the window is externally disposed.
    (l().g_object_ref)(label);
    (l().g_object_ref)(button);
    (l().gtk_box_append)(content, label);
    (l().gtk_box_append)(content, button);
    (l().adw_application_window_set_content)(window, content);
    // Box::into_raw FIRST so moving Box never invalidates the pointer stored in GTK signals.
    let raw = Box::into_raw(Box::new(PdfWorker {
        api, application, release: request.api.release,
        window, label, button, clicked: 0, close: 0, cancel, result, scripted,
        marker: if immediate_cancel { "pdf-cancel" } else { "pdf-async" },
    }));
    let data = raw as Ptr;
    (*raw).clicked = (l().g_signal_connect_data)(button, c"clicked".as_ptr(),
        cbptr::<unsafe extern "C" fn(Ptr, Ptr)>(pdf_worker_cancel), data, std::ptr::null_mut(), 0);
    (*raw).close = (l().g_signal_connect_data)(window, c"close-request".as_ptr(),
        cbptr::<unsafe extern "C" fn(Ptr, Ptr) -> c_int>(pdf_worker_close), data, std::ptr::null_mut(), 0);
    if immediate_cancel { cancel_pdf_worker(data); }
    // The worker owns only Rust data. Each thread creates its own private PangoFontMap.
    if let Err(e) = std::thread::Builder::new().name("mdglass-pdf".into()).spawn(move || {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::output::export_pdf(&source, &path, &settings)
        })).unwrap_or_else(|_| Err("PDF export worker panicked.".into()));
        let _ = sender.send(outcome);
    }) {
        drop(Box::from_raw(raw));
        return Err(format!("Could not start PDF export: {e}"));
    }
    (l().gtk_window_present)(window);
    (api.timeout)(0, 50, Some(pdf_worker_poll), data, Some(pdf_worker_free));
    Ok(())
}

// Keep optional settings widgets out of the core GUI symbol requirements.
#[derive(Clone, Copy)]
#[allow(dead_code)] // `response` is only invoked by the gui-test-hooks script runner
struct OutputFormLib {
    dialog: unsafe extern "C" fn() -> Ptr,
    button: unsafe extern "C" fn(Ptr, *const c_char, c_int) -> Ptr,
    content: unsafe extern "C" fn(Ptr) -> Ptr,
    destroy: unsafe extern "C" fn(Ptr),
    response: unsafe extern "C" fn(Ptr, c_int),
    dropdown: unsafe extern "C" fn(*const *const c_char) -> Ptr,
    select: unsafe extern "C" fn(Ptr, c_uint),
    selected: unsafe extern "C" fn(Ptr) -> c_uint,
    spin: unsafe extern "C" fn(f64, f64, f64) -> Ptr,
    spin_set: unsafe extern "C" fn(Ptr, f64),
    spin_get: unsafe extern "C" fn(Ptr) -> f64,
    check: unsafe extern "C" fn(*const c_char) -> Ptr,
    check_set: unsafe extern "C" fn(Ptr, c_int),
    check_get: unsafe extern "C" fn(Ptr) -> c_int,
}

static OUTPUT_FORM_LIB: OnceLock<Result<OutputFormLib, String>> = OnceLock::new();

impl OutputFormLib {
    unsafe fn load() -> Result<Self, String> {
        OUTPUT_FORM_LIB
            .get_or_init(|| Self::load_uncached())
            .clone()
    }
    unsafe fn load_uncached() -> Result<Self, String> {
        let h = expect(dlopen(c"libgtk-4.so.1".as_ptr(), RTLD_LAZY | RTLD_GLOBAL), "GTK output settings")?;
        Ok(Self {
            dialog: tf(h, "gtk_dialog_new")?, button: tf(h, "gtk_dialog_add_button")?,
            content: tf(h, "gtk_dialog_get_content_area")?, destroy: tf(h, "gtk_window_destroy")?,
            response: tf(h, "gtk_dialog_response")?,
            dropdown: tf(h, "gtk_drop_down_new_from_strings")?, select: tf(h, "gtk_drop_down_set_selected")?,
            selected: tf(h, "gtk_drop_down_get_selected")?, spin: tf(h, "gtk_spin_button_new_with_range")?,
            spin_set: tf(h, "gtk_spin_button_set_value")?, spin_get: tf(h, "gtk_spin_button_get_value")?,
            check: tf(h, "gtk_check_button_new_with_label")?, check_set: tf(h, "gtk_check_button_set_active")?,
            check_get: tf(h, "gtk_check_button_get_active")?,
        })
    }
}

struct OutputForm {
    #[allow(dead_code)]
    dialog: Ptr,
    api: OutputFormLib,
    request: Option<PdfSave>,
    preferences: std::rc::Rc<std::cell::RefCell<crate::output::Settings>>,
    print: bool,
    paper: Ptr, orientation: Ptr, margin: Ptr, font: Ptr,
    table: Ptr, diagram: Ptr, overlap: Ptr, repeat: Ptr, diagrams: Ptr,
    error: Ptr,
}

thread_local! {
    // Main-thread-only test hook. Cleared before the form allocation is freed.
    static OUTPUT_FORM: Cell<*mut OutputForm> = const { Cell::new(std::ptr::null_mut()) };
}

unsafe extern "C" fn output_form_free(data: Ptr, _: Ptr) {
    let _ = output_guard(|| {
        OUTPUT_FORM.with(|slot| {
            if slot.get() == data as *mut OutputForm {
                slot.set(std::ptr::null_mut());
            }
        });
        drop(Box::from_raw(data as *mut OutputForm));
    });
}

unsafe extern "C" fn output_form_response(dialog: Ptr, response: c_int, data: Ptr) {
    let _ = output_guard(|| {
        let ptr = data as *mut OutputForm;
        let (application, destroy) = {
            let state = &*ptr;
            let Some(request) = state.request.as_ref() else { return; };
            ((l().g_object_ref)(request.application), state.api.destroy)
        };
        let mut dialog_live = true;
        if !output_guard(|| {
            if response != -3 {
                // No `&mut OutputForm` is live across destroy(dialog), which
                // synchronously triggers output_form_free.
                dialog_live = false;
                destroy(dialog);
                return;
            } // GTK_RESPONSE_ACCEPT
            let accepted: Option<(PdfSave, bool)> = {
                let state = &mut *ptr;
                use crate::output::{Paper, FitMode};
                let mut settings = state.request.as_ref().unwrap().settings.clone();
                settings.paper = match (state.api.selected)(state.paper) { 1 => Paper::Letter, 2 => Paper::A3, 3 => Paper::Legal, _ => Paper::A4 };
                settings.landscape = (state.api.selected)(state.orientation) == 1;
                settings.margin = (state.api.spin_get)(state.margin);
                settings.font_size = (state.api.spin_get)(state.font);
                settings.overlap = (state.api.spin_get)(state.overlap);
                let mode = |widget| match (state.api.selected)(widget) { 1 => FitMode::Fit, 2 => FitMode::Tile, _ => FitMode::Auto };
                settings.table_mode = mode(state.table);
                settings.diagram_mode = mode(state.diagram);
                settings.repeat_first_column = (state.api.check_get)(state.repeat) != 0;
                settings.diagrams = (state.api.check_get)(state.diagrams) != 0;
                settings.page_size_override = None;
                if let Err(e) = settings.validate() {
                    (l().gtk_label_set_text)(state.error, cstr(&e).as_ptr());
                    None
                } else {
                    *state.preferences.borrow_mut() = settings.clone();
                    let mut request = state.request.take().unwrap();
                    request.settings = settings;
                    Some((request, state.print))
                }
            };
            let Some((request, print)) = accepted else { return; };
            // Borrow of `OutputForm` ended above; destroy may now safely free it.
            dialog_live = false;
            destroy(dialog);
            if print {
                if let Err(e) = run_native_print(request, None) { output_message(application, "Print failed", &e); }
            } else { save_pdf_dialog(request); }
        }) {
            output_message(application, "Output failed", "An unexpected error interrupted output settings.");
            if dialog_live { destroy(dialog); }
        }
        (l().g_object_unref)(application);
    });
}

unsafe fn start_output_settings(print: bool) {
    if !document_open() { return; }
    let (application, preferences) = with_app(|a| (a.app, a.output_settings.clone()));
    if !output_guard(|| {
        let request = match snapshot_output() {
            Ok(r) => r, Err(e) => { output_message(application, "Output unavailable", &e); return; }
        };
        let api = match OutputFormLib::load() {
            Ok(a) => a, Err(e) => { output_message(application, "Output unavailable", &e); return; }
        };
        let dialog = (api.dialog)();
        (l().gtk_window_set_title)(dialog, if print { c"Print settings".as_ptr() } else { c"PDF export settings".as_ptr() });
        (l().gtk_window_set_default_size)(dialog, 560, 600);
        set_o(dialog, "transient-for", request.window);
        set_b(dialog, "modal", true);
        (api.button)(dialog, c"Cancel".as_ptr(), -6);
        (api.button)(dialog, if print { c"Print…".as_ptr() } else { c"Export PDF…".as_ptr() }, -3);
        let area = (api.content)(dialog);
        let scroll = (l().gtk_scrolled_window_new)();
        (l().gtk_scrolled_window_set_policy)(scroll, 2, POLICY_AUTOMATIC);
        (l().gtk_widget_set_vexpand)(scroll, 1);
        (l().gtk_box_append)(area, scroll);
        let content = (l().gtk_box_new)(ORIENT_VERTICAL, 12);
        (l().gtk_scrolled_window_set_child)(scroll, content);
        for f in [l().gtk_widget_set_margin_start, l().gtk_widget_set_margin_end,
                  l().gtk_widget_set_margin_top, l().gtk_widget_set_margin_bottom] { f(content, 24); }
        let section = |title: &str, first: bool| {
            let label = (l().gtk_label_new)(cstr(title).as_ptr());
            set_f(label, "xalign", 0.0);
            (l().gtk_widget_add_css_class)(label, c"heading".as_ptr());
            if !first { (l().gtk_widget_set_margin_top)(label, 12); }
            (l().gtk_box_append)(content, label);
        };
        let row = |label: &str, widget: Ptr| {
            let line = (l().gtk_box_new)(0, 24);
            let label = (l().gtk_label_new)(cstr(label).as_ptr());
            set_f(label, "xalign", 0.0);
            (l().gtk_widget_set_hexpand)(label, 1);
            (l().gtk_widget_set_size_request)(widget, 210, 36);
            (l().gtk_box_append)(line, label);
            (l().gtk_box_append)(line, widget);
            (l().gtk_box_append)(content, line);
        };
        let dropdown = |label: &str, choices: &[&str], selected| {
            let strings: Vec<_> = choices.iter().map(|s| cstr(s)).collect();
            let mut pointers: Vec<_> = strings.iter().map(|s| s.as_ptr()).collect();
            pointers.push(std::ptr::null());
            let widget = (api.dropdown)(pointers.as_ptr());
            (api.select)(widget, selected);
            row(label, widget); widget
        };
        let spin = |label: &str, min, max, value| {
            let widget = (api.spin)(min, max, 0.5);
            (api.spin_set)(widget, value);
            row(label, widget); widget
        };
        let settings = &request.settings;
        use crate::output::{Paper, FitMode};
        let mode = |m| match m { FitMode::Auto => 0, FitMode::Fit => 1, FitMode::Tile => 2 };
        section("Page", true);
        let paper = dropdown("Paper", &["A4", "Letter", "A3", "Legal"], match settings.paper { Paper::A4 => 0, Paper::Letter => 1, Paper::A3 => 2, Paper::Legal => 3 });
        let orientation = dropdown("Orientation", &["Portrait", "Landscape"], u32::from(settings.landscape));
        let margin = spin("Margins (points)", 0.0, 500.0, settings.margin);
        let font = spin("Font size (points)", 4.0, 72.0, settings.font_size);
        section("Tables and diagrams", false);
        let table = dropdown("Wide tables", &["Auto", "Fit", "Tile"], mode(settings.table_mode));
        let diagram = dropdown("Wide diagrams", &["Auto", "Fit", "Tile"], mode(settings.diagram_mode));
        let overlap = spin("Tile overlap (points)", 0.0, 500.0, settings.overlap);
        section("Content", false);
        let repeat = (api.check)(c"Repeat first table column on tiles".as_ptr());
        (api.check_set)(repeat, c_int::from(settings.repeat_first_column));
        (l().gtk_box_append)(content, repeat);
        let diagrams = (api.check)(c"Render diagrams".as_ptr());
        (api.check_set)(diagrams, c_int::from(settings.diagrams));
        (l().gtk_box_append)(content, diagrams);
        let error = (l().gtk_label_new)(c"".as_ptr());
        set_b(error, "wrap", true);
        (l().gtk_widget_add_css_class)(error, c"error".as_ptr());
        (l().gtk_box_append)(content, error);
        let state = Box::new(OutputForm { dialog, api, request: Some(request), preferences, print,
            paper, orientation, margin, font, table, diagram, overlap, repeat, diagrams, error });
        let state = Box::into_raw(state);
        OUTPUT_FORM.with(|slot| slot.set(state));
        (l().g_signal_connect_data)(dialog, c"response".as_ptr(),
            cbptr::<unsafe extern "C" fn(Ptr, c_int, Ptr)>(output_form_response), state as Ptr,
            cbptr::<unsafe extern "C" fn(Ptr, Ptr)>(output_form_free), 0);
        (l().gtk_window_present)(dialog);
    }) { output_message(application, "Output failed", "Could not open output settings."); }
}

// ----------------------------------------------------------------- app ---

struct App {
    closed: bool,
    output_settings: std::rc::Rc<std::cell::RefCell<crate::output::Settings>>,
    app: Ptr,
    win: Ptr,
    view: Ptr,
    buffer: Ptr,
    wtitle: Ptr,
    status: Ptr,
    scrolled: Ptr,
    dialog: Ptr,
    findbar: Ptr,
    entry: Ptr,
    hits: Ptr,
    css: Ptr,
    zoom: f64,
    /// real pixel width of one monospace column at the current zoom, 0 until measured
    mono_px: f64,
    files: Vec<PathBuf>,
    idx: usize,
    content: Option<String>, // set when the document came from stdin
    mtime: Option<SystemTime>,
    first_load_tries: u32,
    /// last rendered source and the column budget it was rendered with, so
    /// resizes and zoom changes re-lay out without re-reading the file
    src_cache: Option<String>,
    budget: usize,
    /// margin tags by name: (tag, quote depth, indent cols, hanging cols, is code block)
    ptags: HashMap<String, (Ptr, usize, usize, usize, bool)>,
    /// colored tags with their light and dark foregrounds (apply_theme_colors)
    ctags: Vec<(Ptr, &'static str, &'static str)>,
    /// per-run letter-spacing tags by spacing value in Pango units (fit_tag)
    fit_tags: HashMap<i64, Ptr>,
    /// chars inserted so far by the current render (buffer offsets are chars)
    emit_off: i32,
    /// buffer offset where each emitted block starts, in emission order, and
    /// the (offset, len) runs that exist only because a paragraph was wrapped
    /// (newline, bars and hanging pad of continuation lines): together they
    /// map view positions to anchors that survive a re-wrap (to_anchor)
    block_starts: Vec<i32>,
    synth: Vec<(i32, i32)>,
    /// where the top visible line goes back to after a re-render
    top_mark: Ptr,
    /// reused PangoLayout for wrap_spans_px (font and width are set per call)
    wlayout: Ptr,
    /// a scroll still converging after a re-render (see scroll_settled):
    /// the mark, whether it goes to the top (else: just into view), how many
    /// more ticks, the last vadjustment upper seen, and the top anchor being
    /// restored (reused if another render comes before it settled)
    rescroll: Option<(Ptr, bool)>,
    rescroll_left: u8,
    rescroll_upper: f64,
    pending_top: Option<(usize, i32)>,
    /// raw engine SVG per diagram block, keyed by (info string, source,
    /// theme-dependent): mermaid bakes its palette, so its bit is the real
    /// dark flag; aasvg output is theme-independent and keyed with a constant
    /// false, so a style flip re-runs neither aasvg nor its gate. None =
    /// failed, also cached, so a broken block never re-runs the engine on
    /// every frame. Cleared when another document loads.
    svg_cache: HashMap<(String, String, bool), Option<String>>,
    /// decoded picture per (info string, source, dark) at the zoom it was
    /// made for; re-emits at the same zoom (scroll, resize, live reload)
    /// reuse it without touching librsvg again. Each entry holds one
    /// reference to its GdkPixbuf, dropped when the entry is pruned.
    raster_cache: HashMap<(String, String, bool), (f64, Ptr)>,
    /// keys the current emit actually used; the caches shrink to these at
    /// the end of every render, so live reloads cannot pile up revisions
    /// forever (they re-render with keep = true and would never clear)
    used_svg: HashSet<(String, String, bool)>,
    used_raster: HashSet<(String, String, bool)>,
    /// the current document shows at least one picture (a theme flip must
    /// re-emit those: palettes are baked into the SVG at render time)
    has_diagrams: bool,
    /// resize debounce: a new column budget must be seen on two ticks in a row
    seen_cols: usize,
    seen_count: u8,
    status_shown: bool,
    find_shown: bool,
}

impl App {
    fn findbar_visible(&self) -> bool {
        self.find_shown
    }
}

impl Drop for App {
    fn drop(&mut self) {
        unsafe {
            for (_, (_, pb)) in self.raster_cache.drain() {
                if !pb.is_null() {
                    (l().g_object_unref)(pb);
                }
            }
            for ptr in [self.wlayout, self.dialog, self.css, self.status, self.view] {
                if !ptr.is_null() {
                    (l().g_object_unref)(ptr);
                }
            }
        }
    }
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn with_app<R>(f: impl FnOnce(&App) -> R) -> R {
    APP.with(|cell| {
        let borrow = cell.borrow();
        f(borrow.as_ref().expect("App not initialized"))
    })
}

fn with_app_mut<R>(f: impl FnOnce(&mut App) -> R) -> R {
    APP.with(|cell| {
        let mut borrow = cell.borrow_mut();
        f(borrow.as_mut().expect("App not initialized"))
    })
}

fn document_open() -> bool {
    APP.with(|cell| {
        cell.borrow()
            .as_ref()
            .is_some_and(|a| !a.closed && !a.win.is_null())
    })
}

fn cstr(s: &str) -> CString {
    CString::new(s).unwrap_or_else(|_| CString::new("").unwrap())
}

unsafe fn set_s(o: Ptr, prop: &str, v: &str) {
    let (p, v) = (cstr(prop), cstr(v));
    (l().g_object_set)(o, p.as_ptr(), v.as_ptr(), std::ptr::null::<c_char>());
}

unsafe fn set_i(o: Ptr, prop: &str, v: c_int) {
    let p = cstr(prop);
    (l().g_object_set)(o, p.as_ptr(), v, std::ptr::null::<c_char>());
}

unsafe fn set_b(o: Ptr, prop: &str, v: bool) {
    let p = cstr(prop);
    (l().g_object_set)(o, p.as_ptr(), c_int::from(v), std::ptr::null::<c_char>());
}

unsafe fn set_f(o: Ptr, prop: &str, v: f64) {
    let p = cstr(prop);
    (l().g_object_set)(o, p.as_ptr(), v, std::ptr::null::<c_char>());
}

unsafe fn connect(o: Ptr, signal: &str, cb: Ptr) {
    let s = cstr(signal);
    (l().g_signal_connect_data)(
        o,
        s.as_ptr(),
        cb,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        0,
    );
}

/// Reinterpret a concrete `extern "C"` fn pointer as a GObject callback pointer.
///
/// # Safety
/// `T` must be a concrete `extern "C"` function pointer type matching the C signal signature.
unsafe fn cbptr<T>(f: T) -> Ptr {
    const { assert!(std::mem::size_of::<T>() == std::mem::size_of::<Ptr>()) };
    std::mem::transmute_copy(&f)
}

// ------------------------------------------------------------ text tags ---

unsafe fn tag(a: &App, name: &str) -> Ptr {
    let n = cstr(name);
    (l().gtk_text_buffer_create_tag)(a.buffer, n.as_ptr(), std::ptr::null())
}

/// Tag name `fit_tag` registers for the letter-spacing value `sp` (the same
/// string is needed by callers inserting text with tags by name).
fn fit_name(sp: i64) -> String {
    format!("fit{sp}")
}

/// Cached tag applying absolute letter-spacing of `sp` Pango units (1/1024 px)
/// to every char it covers: each glyph is pushed so the whole run occupies
/// exactly its nominal width, and everything after it lands back on the
/// column grid. Spacing is absolute px, so one tag per value stays correct
/// across zoom — a relayout recomputes `sp` and fetches or creates that tag.
unsafe fn fit_tag(a: &mut App, sp: i64) -> Ptr {
    if let Some(&t) = a.fit_tags.get(&sp) {
        return t;
    }
    let t = tag(a, &fit_name(sp));
    if !t.is_null() {
        set_i(t, "letter-spacing", sp as c_int);
        set_i(t, "letter-spacing-set", 1);
        a.fit_tags.insert(sp, t);
    }
    t
}

unsafe fn make_tags(a: &mut App) {
    let above: [c_int; 7] = [0, 14, 12, 10, 8, 8, 8];
    for lvl in 1..=6 {
        let t = tag(a, &format!("h{lvl}"));
        set_i(t, "weight", WEIGHT_BOLD);
        set_f(t, "scale", HEAD_SCALES[lvl]);
        set_i(t, "pixels-above-lines", above[lvl]);
        set_i(t, "pixels-below-lines", 2);
        // continuation lines of a pre-wrapped heading: same face, no gap above
        let t = tag(a, &format!("h{lvl}c"));
        set_i(t, "weight", WEIGHT_BOLD);
        set_f(t, "scale", HEAD_SCALES[lvl]);
        set_i(t, "pixels-below-lines", 2);
    }
    set_i(tag(a, "bold"), "weight", WEIGHT_BOLD);
    set_i(tag(a, "italic"), "style", STYLE_ITALIC);
    set_i(tag(a, "strike"), "strikethrough", 1);
    set_i(tag(a, "under"), "underline", UNDERLINE_SINGLE);

    let t = tag(a, "role-code");
    set_s(t, "family", MONO_FAMILY);
    set_s(t, "background", "rgba(127,127,127,0.18)");
    set_i(t, "background-set", 1);

    let t = tag(a, "role-link");
    set_i(t, "foreground-set", 1);
    set_i(t, "underline", UNDERLINE_SINGLE);
    a.ctags.push((t, "#1c71d8", "#78aeed"));

    // colored tags carry light and dark Adwaita palette colors, applied by
    // apply_theme_colors and updated live on the style manager's notify::dark
    for (name, light, dark) in
        [("role-frame", "#a0aaaf", "#6f6f6f"), ("role-faint", "#5e5c64", "#9a999d"),
         ("role-bullet", "#e66100", "#ffa348"), ("role-image", "#613583", "#d56199"),
         ("role-done", "#26a269", "#2ec27e"), ("role-bar", "#1c71d8", "#3584e4")]
    {
        let t = tag(a, name);
        set_i(t, "foreground-set", 1);
        a.ctags.push((t, light, dark));
    }

    // pinned family wherever columns must line up (see col_px and measure_mono)
    set_s(tag(a, "lead"), "family", MONO_FAMILY);

    let t = tag(a, "mono");
    set_s(t, "family", MONO_FAMILY);

    // rules are drawn as a line of `─` (see emit): GTK paints no paragraph
    // background on an empty line, so the old shaded-band rule never showed
    let t = tag(a, "rule");
    set_i(t, "pixels-above-lines", 8);
    set_i(t, "pixels-below-lines", 8);

    let t = tag(a, "hit");
    set_s(t, "background", "rgba(246,201,83,0.45)");
    set_i(t, "background-set", 1);

    apply_theme_colors(a);
}

/// Paint the current Adwaita light/dark palette onto the registered colored
/// tags. Tag properties are live: the notify::dark handler repaints the whole
/// buffer by just updating the tags, with no re-render.
unsafe fn apply_theme_colors(a: &App) {
    let is_dark = (l().adw_style_manager_get_dark)((l().adw_style_manager_get_default)()) != 0;
    for (t, light, dark) in a.ctags.iter().copied() {
        set_s(t, "foreground", if is_dark { dark } else { light });
    }
}

// style manager notify::dark handler: (instance, param-spec, user_data).
unsafe extern "C" fn on_dark_changed(_: Ptr, _: Ptr, _: Ptr) {
    let _ = output_guard(|| {
        if !document_open() { return; }
        with_app_mut(|a| {
            apply_theme_colors(a);
            // tags repaint live, but a picture's palette is baked in at render
            // time: re-emit the document when it shows any
            if a.has_diagrams && a.src_cache.is_some() {
                relayout_cached(a);
            }
        });
    });
}

/// Measure the real pixel width of one monospace column at the current zoom:
/// 200 `0` glyphs laid out exactly like mono text renders (mono_run_px: the
/// pinned family list, the zoom size, unrounded Pango units). Called from
/// apply_css so margins and budgets follow every zoom change; a failed
/// measurement keeps the previous value (col_px falls back before the first).
unsafe fn measure_mono(a: &mut App) {
    let w = mono_run_px(a, &"0".repeat(200), false);
    if w.is_finite() && w > 0.0 {
        a.mono_px = w / 200.0;
    }
}

/// Measure `text` as it renders: a PangoLayout from the view (same context
/// and font options), the pinned mono family list, and the absolute size the
/// CSS zoom size implies. Width in pixels, unrounded (`get_size` returns Pango
/// units, 1/1024 px; `get_pixel_size` would round). NaN on any failure —
/// callers treat NaN as "skip fitting", never panic.
unsafe fn mono_run_px(a: &App, text: &str, bold: bool) -> f64 {
    let view = a.view;
    if view.is_null() {
        return f64::NAN;
    }
    let layout = (l().gtk_widget_create_pango_layout)(view, std::ptr::null());
    if layout.is_null() {
        return f64::NAN;
    }
    let family = cstr(MONO_FAMILY);
    let desc = (l().pango_font_description_from_string)(family.as_ptr());
    if desc.is_null() {
        (l().g_object_unref)(layout);
        return f64::NAN;
    }
    (l().pango_font_description_set_absolute_size)(desc, BASE_FONT_PX * a.zoom * 1024.0);
    if bold {
        (l().pango_font_description_set_weight)(desc, WEIGHT_BOLD); // header cells render bold
    }
    (l().pango_layout_set_font_description)(layout, desc);
    (l().pango_layout_set_text)(layout, text.as_ptr() as *const c_char, text.len() as c_int);
    let (mut w, mut h) = (0 as c_int, 0 as c_int);
    (l().pango_layout_get_size)(layout, &mut w, &mut h);
    (l().pango_font_description_free)(desc);
    (l().g_object_unref)(layout);
    w as f64 / 1024.0
}

/// Width of one monospace column at the current zoom, in pixels.
fn col_px(a: &App) -> f64 {
    let m = a.mono_px;
    if m > 1.0 {
        m
    } else {
        BASE_FONT_PX * a.zoom * MONO_ADVANCE // before the first measure_mono()
    }
}

/// (Re)compute the pixel margins of one margin tag. Margins accumulate onto
/// the view's own margin; bullets and quote bars are monospace, so column
/// counts convert to pixels exactly. A negative Pango indent keeps the first
/// line at the margin and indents the wrapped lines, so quote bars and
/// bullets hang to the left of the text they introduce.
unsafe fn set_margins(a: &App, t: Ptr, depth: usize, indent: usize, hanging: usize, code: bool) {
    let px = col_px(a);
    let cols = |n: usize| (n as f64 * px).round() as c_int;
    set_i(t, "accumulative-margin", 1);
    if code {
        // quote bars and gutters are buffer text now (see bar_text), so block
        // content starts flush at the margin, exactly like the terminal
        set_i(t, "left-margin", 0);
        set_i(t, "indent", 0);
    } else {
        // top-level list markers sit in a fixed two-column gutter
        set_i(t, "left-margin", cols(indent + para_gutter(depth, hanging)));
        set_i(t, "indent", -cols(depth * 2 + hanging));
    }
}

unsafe fn ensure_margin(a: &mut App, name: String, depth: usize, indent: usize, hanging: usize, code: bool) -> String {
    if !a.ptags.contains_key(&name) {
        let t = tag(a, &name);
        if code {
            set_s(t, "family", MONO_FAMILY);
            set_s(t, "paragraph-background", "rgba(127,127,127,0.11)");
            set_i(t, "paragraph-background-set", 1);
        }
        set_margins(a, t, depth, indent, hanging, code);
        a.ptags.insert(name.clone(), (t, depth, indent, hanging, code));
    }
    name
}

/// Code-block tag per blockquote depth (one shaded block; bars sit in the
/// text at the margin, so the block itself needs no left inset).
unsafe fn ensure_cb(a: &mut App, depth: usize) -> String {
    ensure_margin(a, format!("cb{depth}"), depth, 0, 0, true)
}

/// Paragraph margins per (quote depth, indent, hanging).
unsafe fn ensure_para_tag(a: &mut App, depth: usize, indent: usize, hanging: usize) -> Option<String> {
    if depth == 0 && indent == 0 && hanging == 0 {
        return None;
    }
    Some(ensure_margin(a, format!("p{depth}-{indent}-{hanging}"), depth, indent, hanging, false))
}

// ------------------------------------------------------------- rendering ---

unsafe fn insert_text(a: &mut App, text: &str, tags: &[String]) {
    if text.is_empty() {
        return;
    }
    // a NUL cannot cross the C boundary (cstr would drop the whole text):
    // show it as U+FFFD, one char either way, so offsets stay in step
    let fixed;
    let text = if text.contains('\0') {
        fixed = text.replace('\0', "\u{FFFD}");
        fixed.as_str()
    } else {
        text
    };
    a.emit_off += text.chars().count() as c_int;
    let mut it = TextIter::default();
    (l().gtk_text_buffer_get_end_iter)(a.buffer, &mut it);
    let t = cstr(text);
    if tags.is_empty() {
        (l().gtk_text_buffer_insert)(a.buffer, &mut it, t.as_ptr(), t.as_bytes().len() as c_int);
        return;
    }
    // a fixed-arity call, NULL right after the real names: GTK stops reading
    // there, so unused slots cost nothing (padding with a dummy tag made GTK
    // apply it once per slot, measurably slowing big documents)
    debug_assert!(tags.len() <= 10);
    let names: Vec<CString> = tags.iter().take(10).map(|s| cstr(s)).collect();
    let mut p = [std::ptr::null::<c_char>(); 11];
    for (slot, n) in p.iter_mut().zip(&names) {
        *slot = n.as_ptr();
    }
    (l().gtk_text_buffer_insert_with_tags_by_name)(
        a.buffer,
        &mut it,
        t.as_ptr(),
        t.as_bytes().len() as c_int,
        p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7], p[8], p[9], p[10],
    );
}

fn style_tag_names(s: &Span) -> Vec<String> {
    let mut t: Vec<String> = Vec::new();
    if s.style.contains(Style::BOLD) {
        t.push("bold".into());
    }
    if s.style.contains(Style::ITALIC) {
        t.push("italic".into());
    }
    if s.style.contains(Style::STRIKE) {
        t.push("strike".into());
    }
    if s.style.contains(Style::UNDER) {
        t.push("under".into());
    }
    let role = match s.role {
        Role::None => None,
        Role::Code => Some("role-code"),
        Role::Link => Some("role-link"),
        Role::Image => Some("role-image"),
        Role::Faint | Role::Todo => Some("role-faint"),
        Role::Bullet => Some("role-bullet"),
        Role::Done => Some("role-done"),
    };
    if let Some(r) = role {
        t.push(r.into());
    }
    t
}

/// Quote bars as buffer text: one `┃ ` per quote depth, occupying the
/// columns where a paragraph would hang its bar (the terminal does the same).
fn bar_text(depth: usize) -> String {
    "┃ ".repeat(depth)
}

/// True when `text` can render wider or narrower than its nominal columns:
/// a double-width char (CJK, emoji: DejaVu lacks them, and the fallback's
/// advance is not 2x mono) or any char >= U+2000 outside the box-drawing
/// block U+2500..U+257F (DejaVu draws those exactly). Pure ASCII, Cyrillic or
/// box runs never drift: they are never measured and never fitted, which
/// keeps the cost at zero and the risk of touching exact text at zero.
fn suspect(text: &str) -> bool {
    text.chars()
        .any(|c| char_width(c) == 2 || (c >= '\u{2000}' && !('\u{2500}'..='\u{257F}').contains(&c)))
}

/// Letter-spacing (Pango units, 1/1024 px) that stretches `text`, measured at
/// `measured` px, onto exactly `target` px; None when the gap is under 1 px
/// (layout rounding, not drift) or nothing could be spaced. Pango adds the
/// spacing per cluster, so zero-width chars (combining marks, joiners,
/// variation selectors) do not count as slots.
fn fit_spacing(text: &str, target: f64, measured: f64) -> Option<i64> {
    let delta = target - measured;
    let slots = text.chars().filter(|&c| char_width(c) > 0).count();
    if !measured.is_finite() || delta.abs() < 1.0 || slots == 0 {
        return None;
    }
    Some((delta * 1024.0 / slots as f64).round() as i64)
}

/// The cached letter-spacing tag name that forces `text` to occupy exactly
/// `target` px, or None when no fitting happens: empty or non-suspect text,
/// a failed measurement, a sub-pixel gap, or a tag that could not be
/// created. Callers then behave exactly as before. `bold` measures the way a
/// table header renders.
unsafe fn fit_run(a: &mut App, text: &str, target: f64, bold: bool) -> Option<String> {
    if text.is_empty() || !suspect(text) {
        return None;
    }
    let sp = fit_spacing(text, target, mono_run_px(a, text, bold))?;
    let name = fit_name(sp);
    (!fit_tag(a, sp).is_null()).then_some(name)
}

/// Insert one code line, letter-spacing each wide run (CJK, emoji) to exactly
/// 2 columns per char so diagrams keep their column grid where the mono font
/// falls back. Plain segments keep the current tags and the runs stay in
/// insertion order; with nothing to fit the line is inserted in one call,
/// byte-identical to the pre-Phase-3 fast path.
unsafe fn emit_code_line(a: &mut App, line: &str, tags: &[String]) {
    let mut fixes: Vec<(usize, usize, String)> = Vec::new(); // byte range -> fit tag
    let cpx = col_px(a);
    for (a_off, b_off) in crate::ansi::wide_runs(line) {
        let run = &line[a_off..b_off];
        // a wide run is suspect by construction; fit_run re-checks and skips
        // anything it cannot measure
        if let Some(name) = fit_run(a, run, 2.0 * run.chars().count() as f64 * cpx, false) {
            fixes.push((a_off, b_off, name));
        }
    }
    if fixes.is_empty() {
        insert_text(a, line, tags);
        return;
    }
    let mut pos = 0usize;
    for (a_off, b_off, name) in fixes {
        insert_text(a, &line[pos..a_off], tags);
        let mut rt = tags.to_vec();
        rt.push(name);
        insert_text(a, &line[a_off..b_off], &rt);
        pos = b_off;
    }
    insert_text(a, &line[pos..], tags);
}

/// Insert spans; the first `lead` columns (list bullet, task box) and the
/// quote bars are set in monospace so the hanging indent lines up exactly.
unsafe fn emit_spans(a: &mut App, spans: &[Span], base: &[String], depth: usize, lead: usize) {
    if depth > 0 {
        let mut bt = base.to_vec();
        bt.push("role-bar".into());
        bt.push("lead".into());
        insert_text(a, &bar_text(depth), &bt);
    }
    let mut col = 0usize;
    for s in spans {
        let mut t = base.to_vec();
        t.extend(style_tag_names(s));
        if col < lead {
            t.push("lead".into());
        }
        col += s.text.chars().count();
        insert_text(a, &s.text, &t);
    }
}

/// Pango markup that measures `spans` the way they render: bold and italic
/// spans and inline code (pinned mono family) have their own glyph widths,
/// so wrapping the plain text would let those lines overflow. The parsed
/// text is byte-identical to `spans_plain(spans)`, so Pango's line start
/// indices map straight back onto the spans. Control chars (1 byte) and
/// XML non-characters U+FFFE/U+FFFF (3 bytes) map to same-byte-length safe chars.
fn measure_markup(spans: &[Span]) -> String {
    let mut m = String::new();
    for s in spans {
        let mut attrs = String::new();
        if s.style.contains(Style::BOLD) {
            attrs.push_str(" font_weight=\"bold\"");
        }
        if s.style.contains(Style::ITALIC) {
            attrs.push_str(" font_style=\"italic\"");
        }
        if s.role == Role::Code {
            attrs.push_str(&format!(" font_family=\"{MONO_FAMILY}\""));
        }
        if !attrs.is_empty() {
            m.push_str(&format!("<span{attrs}>"));
        }
        for c in s.text.chars() {
            match c {
                '&' => m.push_str("&amp;"),
                '<' => m.push_str("&lt;"),
                '>' => m.push_str("&gt;"),
                '\u{fffe}' | '\u{ffff}' => m.push('\u{fffd}'),
                c if (c as u32) < 0x20 || c == '\u{7f}' => m.push(' '),
                c => m.push(c),
            }
        }
        if !attrs.is_empty() {
            m.push_str("</span>");
        }
    }
    m
}

/// Cut `spans` at Pango line start byte offsets. None when the offsets are
/// not usable (not starting at 0, not increasing, past the end, or off a
/// char boundary), so the caller falls back to one unwrapped line.
fn cut_lines(spans: &[Span], starts: &[usize]) -> Option<Vec<Vec<Span>>> {
    let text = spans_plain(spans);
    if starts.first() != Some(&0) {
        return None;
    }
    let mut frags = Vec::new();
    for (k, &a) in starts.iter().enumerate() {
        let b = starts.get(k + 1).copied().unwrap_or(text.len());
        if b < a || b > text.len() || !text.is_char_boundary(a) || !text.is_char_boundary(b) {
            return None;
        }
        if b > a || k == 0 {
            frags.push(spans_slice(spans, a, b));
        }
    }
    Some(frags)
}

/// Pre-wrap a paragraph or heading into visual lines that fit `width_px`.
unsafe fn wrap_spans_px(a: &mut App, spans: &[Span], width_px: i32, font_scale: f64, bold: bool) -> Vec<Vec<Span>> {
    let unwrapped = || vec![spans.to_vec()];
    if a.view.is_null() || width_px <= 0 || spans.is_empty() {
        return unwrapped();
    }
    if a.wlayout.is_null() {
        a.wlayout = (l().gtk_widget_create_pango_layout)(a.view, std::ptr::null());
    }
    let layout = a.wlayout;
    if layout.is_null() {
        return unwrapped();
    }
    let ctx = (l().pango_layout_get_context)(layout);
    let base = if ctx.is_null() { std::ptr::null_mut() } else { (l().pango_context_get_font_description)(ctx) };
    let desc = if base.is_null() {
        (l().pango_font_description_from_string)(c"Sans".as_ptr())
    } else {
        (l().pango_font_description_copy)(base)
    };
    if desc.is_null() {
        return unwrapped();
    }
    (l().pango_font_description_set_absolute_size)(desc, BASE_FONT_PX * a.zoom * font_scale * 1024.0);
    if bold {
        (l().pango_font_description_set_weight)(desc, WEIGHT_BOLD);
    }
    (l().pango_layout_set_font_description)(layout, desc);
    (l().pango_font_description_free)(desc);

    // Clear previous text before setting markup so an unexpected markup error
    // cannot leak stale line offsets from an earlier paragraph.
    (l().pango_layout_set_text)(layout, c"".as_ptr(), 0);
    let markup = measure_markup(spans);
    (l().pango_layout_set_markup)(layout, markup.as_ptr() as *const c_char, markup.len() as c_int);
    (l().pango_layout_set_width)(layout, width_px.saturating_mul(1024)); // PANGO_SCALE
    (l().pango_layout_set_wrap)(layout, PANGO_WRAP_WORD_CHAR);
    // logical start byte of every visual line (Pango >= 1.50); the layout
    // line struct itself is not ABI-stable, so no field is read directly
    let mut starts: Vec<usize> = Vec::new();
    for k in 0..(l().pango_layout_get_line_count)(layout) {
        let line = (l().pango_layout_get_line_readonly)(layout, k);
        if line.is_null() {
            return unwrapped();
        }
        starts.push((l().pango_layout_line_get_start_index)(line).max(0) as usize);
    }
    cut_lines(spans, &starts).filter(|f| !f.is_empty()).unwrap_or_else(unwrapped)
}

/// Columns left of a paragraph's text: the margin tag's indent plus the
/// fixed two-column gutter top-level list markers sit in.
fn para_gutter(depth: usize, hanging: usize) -> usize {
    if depth == 0 && hanging > 0 {
        2
    } else {
        0
    }
}

/// Pixel width available to pre-wrapped text whose line starts `left` mono
/// columns in (list indent, gutter, bullet) at this quote depth.
fn wrap_px(a: &App, depth: usize, left: usize) -> i32 {
    let cols = a.budget.saturating_sub(1 + depth * 2 + left).max(8);
    (cols as f64 * col_px(a)) as i32
}

/// Split a list item's spans into its lead (the bullet and task box: the
/// whole spans covering the first `lead` columns, exactly the ones emit_spans
/// sets in mono) and the body text that wraps.
fn split_lead(spans: &[Span], lead: usize) -> (Vec<Span>, Vec<Span>) {
    let (mut col, mut i) = (0usize, 0usize);
    while i < spans.len() && col < lead {
        col += spans[i].text.chars().count();
        i += 1;
    }
    (spans[..i].to_vec(), spans[i..].to_vec())
}

/// Emit pre-wrapped lines.
unsafe fn emit_wrapped(
    a: &mut App,
    frags: &[Vec<Span>],
    lead: &[Span],
    first: &[String],
    cont: &[String],
    depth: usize,
    hanging: usize,
) {
    let n = frags.len();
    for (k, frag) in frags.iter().enumerate() {
        if k == 0 {
            let mut line = lead.to_vec();
            line.extend(frag.iter().cloned());
            emit_spans(a, &line, first, depth, hanging);
            continue;
        }
        if k == n - 1 && spans_plain(frag).trim().is_empty() {
            continue; // an empty trailing visual line
        }
        let s = a.emit_off;
        insert_text(a, "\n", cont);
        let pad = Span { text: " ".repeat(hanging), style: Style::empty(), role: Role::None, url: None };
        emit_spans(a, &[pad], cont, depth, hanging);
        let e = a.emit_off;
        a.synth.push((s, e - s));
        emit_spans(a, frag, cont, 0, 0);
    }
    insert_text(a, "\n", if n > 1 { cont } else { first });
}

/// Raster for a diagram code block, or null when the block stays text.
unsafe fn picture_for(a: &mut App, lang: &str, lines: &[String]) -> Ptr {
    if !(vector::is_mermaid(lang) || vector::art_lang(lang)) {
        return std::ptr::null_mut();
    }
    // no SVG pixbuf pipeline on this machine: no pictures, no problem
    if l().pictures.is_none() {
        return std::ptr::null_mut();
    }
    let src = lines.join("\n");
    let dark = (l().adw_style_manager_get_dark)((l().adw_style_manager_get_default)()) != 0;
    let key = (lang.to_string(), src.clone(), dark && vector::is_mermaid(lang));
    let raw = match a.svg_cache.get(&key) {
        Some(hit) => hit.clone(),
        None => {
            let built = vector::engine_svg(lang, &src, dark).or_else(|| {
                // built-in mmdr is 0.3.x; an installed newer CLI gets a vote
                if vector::is_mermaid(lang) { vector::mermaid_via_cli(&src, dark) } else { None }
            });
            a.svg_cache.insert(key.clone(), built.clone());
            built
        }
    };
    a.used_svg.insert(key.clone());
    let Some(raw) = raw else { return std::ptr::null_mut() };
    let Some(svg) = vector::apply_theme(lang, &raw, dark) else { return std::ptr::null_mut() };
    let zoom = a.zoom;
    let rkey = (key.0.clone(), key.1.clone(), dark); // raster always carries the real bit
    a.used_raster.insert(rkey.clone());
    if let Some((z, pb)) = a.raster_cache.get(&rkey) {
        if (z - zoom).abs() < 0.005 {
            return (l().g_object_ref)(*pb);
        }
    }
    let pb = rasterize(&svg, zoom);
    if pb.is_null() {
        return std::ptr::null_mut();
    }
    if let Some((_, old)) = a.raster_cache.insert(rkey, (zoom, pb)) {
        (l().g_object_unref)(old); // the entry owns one reference...
    }
    (l().g_object_ref)(pb) // ...the caller takes another
}

/// Decode an SVG with gdk-pixbuf's SVG loader after running `safe_svg()`.
/// Queries natural SVG dimensions via `Native::svg_size()` first so an SVG
/// with huge intrinsic dimensions is clamped to <= 4096 px *before* allocating
/// any pixel buffer (no unbounded pass-1 OOM).
unsafe fn rasterize(svg: &str, zoom: f64) -> Ptr {
    if crate::output::native::safe_svg(svg).is_err() {
        return std::ptr::null_mut();
    }
    let Some(pictures) = l().pictures.as_ref() else { return std::ptr::null_mut(); };
    let check_rgba = |pb: Ptr| -> bool {
        (pictures.gdk_pixbuf_get_n_channels)(pb) == 4
            && (pictures.gdk_pixbuf_get_has_alpha)(pb) != 0
            && (pictures.gdk_pixbuf_get_bits_per_sample)(pb) == 8
            && (pictures.gdk_pixbuf_get_width)(pb) > 0
            && (pictures.gdk_pixbuf_get_height)(pb) > 0
    };
    // Prefer metadata-only dimension query so huge SVGs never allocate an unbounded pixbuf.
    if let Ok((nw, nh)) = crate::output::native::Native::load().and_then(|n| n.svg_size(svg)) {
        let mx = nw.max(nh);
        if mx.is_finite() && mx > 0.0 {
            let scale = if mx * zoom > 4096.0 { (4096.0 / mx).max(0.02) } else { zoom };
            let tw = ((nw * scale).round() as c_int).max(1);
            let th = ((nh * scale).round() as c_int).max(1);
            if let Some(pb) = load_svg(svg, tw, th) {
                if check_rgba(pb) {
                    return pb;
                }
                (l().g_object_unref)(pb);
            }
            return std::ptr::null_mut();
        }
    }
    let base = match load_svg(svg, 0, 0) {
        Some(pb) => pb,
        None => return std::ptr::null_mut(),
    };
    if !check_rgba(base) {
        (l().g_object_unref)(base);
        return std::ptr::null_mut();
    }
    let (w, h) = ((pictures.gdk_pixbuf_get_width)(base), (pictures.gdk_pixbuf_get_height)(base));
    let mx = w.max(h) as f64;
    let scale = if mx * zoom > 4096.0 { (4096.0 / mx).max(0.02) } else { zoom };
    if (scale - 1.0).abs() < 0.005 {
        return base;
    }
    let tw = ((w as f64 * scale).round() as c_int).max(1);
    let th = ((h as f64 * scale).round() as c_int).max(1);
    let crisp = load_svg(svg, tw, th).unwrap_or(std::ptr::null_mut());
    let out = if crisp.is_null() {
        (pictures.gdk_pixbuf_scale_simple)(base, tw, th, 2 /* GDK_INTERP_BILINEAR */)
    } else {
        crisp
    };
    (l().g_object_unref)(base);
    out
}

/// GError ownership always passes to the caller, including failed loads.
unsafe fn free_err(err: Ptr) {
    if !err.is_null() {
        (l().g_error_free)(err);
    }
}

/// One gdk-pixbuf load pass; width/height 0 means the SVG's natural size.
/// Owned reference on success, null on any failure; every GError is freed.
unsafe fn load_svg(svg: &str, w: c_int, h: c_int) -> Option<Ptr> {
    let pictures = l().pictures.as_ref()?;
    let mut err = std::ptr::null_mut();
    let loader = (pictures.gdk_pixbuf_loader_new_with_type)(c"svg".as_ptr(), &mut err);
    if loader.is_null() {
        free_err(err);
        return None; // this machine has no SVG pixbuf loader
    }
    if w > 0 && h > 0 {
        (pictures.gdk_pixbuf_loader_set_size)(loader, w, h);
    }
    let wrote = (pictures.gdk_pixbuf_loader_write)(loader, svg.as_ptr(), svg.len(), &mut err) != 0;
    free_err(err);
    err = std::ptr::null_mut();
    let closed = (pictures.gdk_pixbuf_loader_close)(loader, &mut err) != 0;
    free_err(err);
    if !wrote || !closed {
        (l().g_object_unref)(loader);
        return None;
    }
    let pb = (pictures.gdk_pixbuf_loader_get_pixbuf)(loader); // borrowed from the loader
    let out = if pb.is_null() { None } else { Some((l().g_object_ref)(pb)) };
    (l().g_object_unref)(loader);
    out
}

/// Wrap a GdkPixbuf's pixels in a GdkMemoryTexture (8-bit straight-alpha RGBA).
unsafe fn texture_of_pixbuf(pb: Ptr) -> Ptr {
    let Some(pictures) = l().pictures.as_ref() else { return std::ptr::null_mut(); };
    let (w, h) = ((pictures.gdk_pixbuf_get_width)(pb), (pictures.gdk_pixbuf_get_height)(pb));
    let stride = (pictures.gdk_pixbuf_get_rowstride)(pb);
    let px = (pictures.gdk_pixbuf_get_pixels)(pb);
    if w <= 0 || h <= 0 || stride <= 0 || px.is_null() {
        return std::ptr::null_mut();
    }
    // GdkPixbuf guarantees (h - 1) * rowstride + w * 4 bytes (not h * rowstride).
    let Some(byte_len) = (h as usize - 1)
        .checked_mul(stride as usize)
        .and_then(|n| (w as usize).checked_mul(4).and_then(|row| n.checked_add(row)))
    else {
        return std::ptr::null_mut();
    };
    (l().g_object_ref)(pb); // the reference owned by the byte block below
    let bytes = (l().g_bytes_new_with_free_func)(
        px,
        byte_len,
        Some(l().g_object_unref),
        pb,
    );
    let tex = (l().gdk_memory_texture_new)(w, h, 5 /* GDK_MEMORY_R8G8B8A8 */, bytes, stride as usize);
    (l().g_bytes_unref)(bytes);
    tex
}

/// Emit a picture block: the quote bar (its line, its tags) plus the
/// raster at a child anchor; true when the block became a picture.
unsafe fn emit_picture(a: &mut App, pb: Ptr, depth: usize) -> bool {
    let Some(pictures) = l().pictures.as_ref() else {
        (l().g_object_unref)(pb);
        return false;
    };
    let tex = texture_of_pixbuf(pb);
    if tex.is_null() {
        (l().g_object_unref)(pb);
        return false; // keep the block as code after all
    }
    a.has_diagrams = true;
    let t = vec![ensure_cb(a, depth)];
    if depth > 0 {
        let mut bt = t.clone();
        bt.push("lead".into());
        bt.push("role-bar".into());
        insert_text(a, &bar_text(depth), &bt);
    }
    let mut it = TextIter::default();
    (l().gtk_text_buffer_get_end_iter)(a.buffer, &mut it);
    let anchor = (l().gtk_text_buffer_create_child_anchor)(a.buffer, &mut it);
    let img = (l().gtk_picture_new)();
    (l().gtk_picture_set_paintable)(img, tex);
    (l().g_object_unref)(tex);
    (l().gtk_widget_set_size_request)(img, (pictures.gdk_pixbuf_get_width)(pb), (pictures.gdk_pixbuf_get_height)(pb));
    (l().g_object_unref)(pb); // the texture holds what it needs in its bytes
    (l().gtk_text_view_add_child_at_anchor)(a.view, img, anchor);
    a.emit_off += 1;
    insert_text(a, "\n", &t);
    true
}

unsafe fn emit(a: &mut App, lines: &[Line], depth: usize) {
    for line in lines {
        a.block_starts.push(a.emit_off);
        match line {
            Line::Blank => {
                if depth > 0 {
                    insert_text(a, &bar_text(depth), &["lead".into(), "role-bar".into()]);
                }
                insert_text(a, "\n", &[]);
            }
            Line::Rule => {
                let base: Vec<String> = if depth > 0 { vec![] } else { vec!["rule".into()] };
                if depth > 0 {
                    insert_text(a, &bar_text(depth), &["lead".into(), "role-bar".into()]);
                }
                let n = a.budget.saturating_sub(1 + depth * 2).max(3);
                let mut t = base.clone();
                t.extend(["lead".to_string(), "role-frame".to_string()]);
                insert_text(a, &"─".repeat(n), &t);
                insert_text(a, "\n", &base);
            }
            Line::Heading { lvl, spans } => {
                let lvl = (*lvl).clamp(1, 6);
                let mut t = vec![format!("h{lvl}")];
                let mut c = vec![format!("h{lvl}c")];
                if let Some(p) = ensure_para_tag(a, depth, 0, 0) {
                    t.push(p.clone());
                    c.push(p);
                }
                let wpx = wrap_px(a, depth, 0);
                let frags = wrap_spans_px(a, spans, wpx, HEAD_SCALES[lvl], true);
                emit_wrapped(a, &frags, &[], &t, &c, depth, 0);
            }
            Line::Para { spans, indent, hanging } => {
                let mut t = Vec::new();
                if let Some(p) = ensure_para_tag(a, depth, *indent, *hanging) {
                    t.push(p);
                }
                let (lead, body) = split_lead(spans, *hanging);
                let left = indent + para_gutter(depth, *hanging) + hanging;
                let wpx = wrap_px(a, depth, left);
                let frags = wrap_spans_px(a, &body, wpx, 1.0, false);
                emit_wrapped(a, &frags, &lead, &t, &t, depth, *hanging);
            }
            Line::Code { lang, lines } => {
                let pb = picture_for(a, lang, lines);
                if !pb.is_null() && emit_picture(a, pb, depth) {
                    continue;
                }
                let t = vec![ensure_cb(a, depth)];
                for cl in lines {
                    if depth > 0 {
                        let mut bt = t.clone();
                        bt.push("lead".into());
                        bt.push("role-bar".into());
                        insert_text(a, &bar_text(depth), &bt);
                    }
                    emit_code_line(a, cl, &t);
                    insert_text(a, "\n", &t);
                }
            }
            Line::Table(t) => {
                let cpx = col_px(a);
                for row in table_pieces(t) {
                    if depth > 0 {
                        insert_text(a, &bar_text(depth), &["lead".into(), "role-bar".into()]);
                    }
                    for p in row {
                        match p {
                            TablePiece::Frame(f) => {
                                insert_text(a, &f, &["mono".into(), "role-frame".into()])
                            }
                            TablePiece::Cell { spans, pad_l, pad_r, header } => {
                                insert_text(a, &" ".repeat(pad_l), &["mono".into()]);
                                let plain = spans_plain(&spans);
                                let fit = fit_run(a, &plain, spans_width(&spans) as f64 * cpx, header);
                                for s in spans {
                                    let mut tags = vec!["mono".to_string()];
                                    if header {
                                        tags.push("bold".into());
                                    }
                                    tags.extend(style_tag_names(&s));
                                    if let Some(f) = &fit {
                                        tags.push(f.clone());
                                    }
                                    insert_text(a, &s.text, &tags);
                                }
                                insert_text(a, &" ".repeat(pad_r), &["mono".into()]);
                            }
                        }
                    }
                    insert_text(a, "\n", &["mono".into()]);
                }
            }
            Line::Quote { inner } => emit(a, inner, depth + 1),
        }
    }
}

// -------------------------------------------------------------- document ---

fn current_path(a: &App) -> Option<PathBuf> {
    a.files.get(a.idx).cloned()
}

/// A view position that survives a re-render at another width: the block it
/// lies in (blocks are emitted in the same order at any width) and the
/// offset inside that block, not counting synthetic chars (the newline, bars
/// and padding a wrap adds). Offsets are buffer chars.
fn to_anchor(p: i32, blocks: &[i32], synth: &[(i32, i32)]) -> (usize, i32) {
    if blocks.is_empty() {
        return (0, p.max(0));
    }
    let k = blocks.partition_point(|&s| s <= p).saturating_sub(1);
    let start = blocks[k];
    let mut off = p - start;
    for &(s, len) in synth.iter().filter(|r| r.0 >= start && r.0 < p) {
        off -= len.min(p - s); // inside a synthetic run: its start
    }
    (k, off.max(0))
}

/// Inverse of to_anchor against a new render's blocks and synthetic runs,
/// clamped to the block (its text may have shrunk, e.g. a narrower table).
fn from_anchor(anchor: (usize, i32), blocks: &[i32], synth: &[(i32, i32)], end: i32) -> i32 {
    let (k, off) = anchor;
    let Some(&start) = blocks.get(k) else { return end };
    let stop = blocks.get(k + 1).copied().unwrap_or(end).min(end);
    let (mut phys, mut left) = (start, off);
    for &(s, len) in synth.iter().filter(|r| r.0 >= start && r.0 < stop) {
        let real = s - phys; // real chars before this synthetic run
        if left < real {
            break;
        }
        left -= real;
        phys = s + len;
    }
    (phys + left).clamp(0, stop.max(start))
}

/// Bring `mark` to the top of the view (`top`) or just into view (find),
/// and keep at it on the next ticks until it holds.
unsafe fn scroll_settled(a: &mut App, mark: Ptr, top: bool) {
    if mark.is_null() || a.view.is_null() {
        return;
    }
    if !top {
        (l().gtk_text_view_scroll_to_mark)(a.view, mark, 0.3, 0, 0.0, 0.5);
    }
    let idle = a.rescroll.is_none();
    a.rescroll = Some((mark, top));
    a.rescroll_left = 30; // 60 ms ticks: gives up after ~1.8 s
    a.rescroll_upper = -1.0;
    if idle {
        (l().g_timeout_add)(60, Some(on_rescroll), std::ptr::null_mut());
    }
}

/// One convergence step of scroll_settled; true once the mark holds.
unsafe fn rescroll_step(a: &mut App, mark: Ptr, top: bool) -> bool {
    let mut it = TextIter::default();
    (l().gtk_text_buffer_get_iter_at_mark)(a.buffer, &mut it, mark);
    let (mut loc, mut vis) = ([0 as c_int; 4], [0 as c_int; 4]); // GdkRectangle x, y, w, h
    (l().gtk_text_view_get_iter_location)(a.view, &it, loc.as_mut_ptr());
    (l().gtk_text_view_get_visible_rect)(a.view, vis.as_mut_ptr());
    if !top {
        if loc[1] >= vis[1] && loc[1] + loc[3] <= vis[1] + vis[3] {
            return true;
        }
        (l().gtk_text_view_scroll_to_mark)(a.view, mark, 0.3, 0, 0.0, 0.5);
        return false;
    }
    let delta = (loc[1] - vis[1]) as f64;
    if delta.abs() <= 1.0 {
        return true;
    }
    let adj = (l().gtk_scrolled_window_get_vadjustment)(a.scrolled);
    if adj.is_null() {
        return true;
    }
    let (value, upper) = ((l().gtk_adjustment_get_value)(adj), (l().gtk_adjustment_get_upper)(adj));
    let max = (upper - (l().gtk_adjustment_get_page_size)(adj)).max(0.0);
    if delta > 0.0 && value >= max - 0.5 && upper == a.rescroll_upper {
        return true; // near the end: the mark cannot reach the top
    }
    a.rescroll_upper = upper;
    (l().gtk_adjustment_set_value)(adj, (value + delta).clamp(0.0, max));
    false
}

unsafe extern "C" fn on_rescroll(_data: Ptr) -> c_int {
    let mut keep = 0;
    let _ = output_guard(|| {
        if !document_open() { return; }
        with_app_mut(|a| {
            let Some((mark, top)) = a.rescroll else { return; };
            let done = a.win.is_null() || a.rescroll_left == 0 || rescroll_step(a, mark, top);
            if done {
                a.rescroll = None;
                a.pending_top = None;
                return;
            }
            a.rescroll_left -= 1;
            keep = 1;
        });
    });
    keep
}

/// Parse `src` with a `cols`-column budget and render it into the buffer.
unsafe fn render_source(a: &mut App, src: &str, cols: usize, keep: bool) {
    let cfg = Cfg::new(false, cols, true);
    let parsed = parse(src, &cfg);
    let mut saved: Option<((usize, i32), (usize, i32))> = None; // (cursor, top line)
    if keep && !a.buffer.is_null() && !a.view.is_null() && !a.block_starts.is_empty() {
        let mut it = TextIter::default();
        (l().gtk_text_buffer_get_iter_at_mark)(a.buffer, &mut it, (l().gtk_text_buffer_get_insert)(a.buffer));
        let cur = (l().gtk_text_iter_get_offset)(&it);
        let mut rect = [0 as c_int; 4]; // GdkRectangle: x, y, width, height
        (l().gtk_text_view_get_visible_rect)(a.view, rect.as_mut_ptr());
        let mut top = 0;
        if rect[3] > 0 {
            let mut line_top = 0 as c_int;
            (l().gtk_text_view_get_line_at_y)(a.view, &mut it, rect[1], &mut line_top);
            top = (l().gtk_text_iter_get_offset)(&it);
        }
        let top_anchor = match (a.rescroll, a.pending_top) {
            (Some((_, true)), Some(t)) => t,
            _ => to_anchor(top, &a.block_starts, &a.synth),
        };
        saved = Some((to_anchor(cur, &a.block_starts, &a.synth), top_anchor));
    }

    (l().gtk_text_buffer_set_text)(a.buffer, c"".as_ptr(), 0);
    a.emit_off = 0;
    a.block_starts.clear();
    a.synth.clear();
    a.has_diagrams = false;
    a.used_svg.clear();
    a.used_raster.clear();
    if !keep {
        a.svg_cache.clear(); // another document's pictures are not ours
        for (_, (_, pb)) in a.raster_cache.drain() {
            (l().g_object_unref)(pb);
        }
    }
    emit(a, &parsed, 0);
    let used = std::mem::take(&mut a.used_svg);
    a.svg_cache.retain(|k, _| used.contains(k));
    a.used_svg = used;
    let used = std::mem::take(&mut a.used_raster);
    let old = std::mem::take(&mut a.raster_cache);
    let mut fresh = HashMap::new();
    for (k, e) in old {
        if used.contains(&k) {
            fresh.insert(k, e);
        } else {
            (l().g_object_unref)(e.1);
        }
    }
    a.raster_cache = fresh;
    a.used_raster = used;

    let mut it = TextIter::default();
    (l().gtk_text_buffer_get_end_iter)(a.buffer, &mut it);
    let end = (l().gtk_text_iter_get_offset)(&it);
    let (cur, top) = match saved {
        Some((c, t)) => (
            from_anchor(c, &a.block_starts, &a.synth, end),
            from_anchor(t, &a.block_starts, &a.synth, end),
        ),
        None => (0, 0),
    };
    a.pending_top = Some(saved.map(|s| s.1).unwrap_or((0, 0)));
    if !keep && !a.scrolled.is_null() {
        let h = (l().gtk_scrolled_window_get_hadjustment)(a.scrolled);
        if !h.is_null() {
            (l().gtk_adjustment_set_value)(h, 0.0); // another document: back to the left edge
        }
    }
    (l().gtk_text_buffer_get_iter_at_offset)(a.buffer, &mut it, cur);
    (l().gtk_text_buffer_place_cursor)(a.buffer, &it);
    (l().gtk_text_buffer_get_iter_at_offset)(a.buffer, &mut it, top);
    if a.top_mark.is_null() {
        a.top_mark = (l().gtk_text_buffer_create_mark)(a.buffer, c"mdglass-top".as_ptr(), &it, 1);
    } else {
        (l().gtk_text_buffer_move_mark)(a.buffer, a.top_mark, &it);
    }
    scroll_settled(a, a.top_mark, true);
    if a.find_shown {
        do_search(a, !keep, false, keep);
    }
}

/// Width of the text area in monospace columns: what one table line may use.
unsafe fn view_cols(a: &App) -> usize {
    let mut w = (l().gtk_widget_get_width)(a.view);
    if w <= 1 {
        let (mut dw, mut dh) = (0 as c_int, 0 as c_int);
        (l().gtk_window_get_default_size)(a.win, &mut dw, &mut dh);
        w = dw;
    }
    // 56 = the two 28 px view margins, 16 = scrollbar allowance
    (((w - 56 - 16) as f64 / col_px(a)).floor() as usize).clamp(24, 400)
}

/// Re-parse and re-emit the cached source for the current zoom and window width.
unsafe fn relayout_cached(a: &mut App) {
    let cols = view_cols(a);
    let Some(src) = a.src_cache.clone() else { return };
    a.budget = cols;
    render_source(a, &src, cols, true);
}

/// Read and render the current document; `keep` preserves the view state
/// (a reload of the same file), otherwise it starts at the top.
unsafe fn load_current(a: &mut App, keep: bool) {
    // Capture mtime BEFORE reading so edits made during rendering are never missed.
    let pre_mtime = if a.content.is_none() {
        current_path(a).and_then(|p| std::fs::metadata(p).ok()?.modified().ok())
    } else {
        None
    };
    let (src, read_ok) = match &a.content {
        Some(c) => (c.clone(), true),
        None => match current_path(a) {
            Some(p) => match std::fs::read(&p) {
                Ok(b) => (String::from_utf8_lossy(&b).into_owned(), true),
                Err(e) => (format!("mdglass: cannot read {}: {e}", p.display()), false),
            },
            None => (String::new(), true),
        },
    };
    let cols = view_cols(a);
    // Do not overwrite a valid cached document with an error message on failed reload
    // (otherwise Print/Export PDF would export the error text instead of the snapshot).
    if read_ok || !keep || a.src_cache.is_none() {
        a.src_cache = Some(src.clone());
    }
    a.budget = cols;
    render_source(a, &src, cols, keep);

    let (name, dir) = if a.content.is_some() {
        ("(stdin)".to_string(), String::new())
    } else if let Some(p) = current_path(a) {
        (
            p.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string()),
            p.parent()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
        )
    } else {
        (String::new(), String::new())
    };
    set_s(a.wtitle, "title", &name);
    set_s(a.wtitle, "subtitle", &dir);
    let t = cstr(&format!("{name} - MD Glass"));
    (l().gtk_window_set_title)(a.win, t.as_ptr());
    if a.status_shown {
        a.status_shown = false;
        (l().gtk_scrolled_window_set_child)(a.scrolled, a.view);
    }
    if read_ok {
        a.mtime = pre_mtime;
    }
}

// ----------------------------------------------------------------- find ---

const MAX_HITS: usize = 5000;

unsafe fn clear_hits(a: &App) {
    let (mut s, mut e) = (TextIter::default(), TextIter::default());
    (l().gtk_text_buffer_get_bounds)(a.buffer, &mut s, &mut e);
    let n = cstr("hit");
    (l().gtk_text_buffer_remove_tag_by_name)(a.buffer, n.as_ptr(), &s, &e);
}

/// Highlight up to `MAX_HITS` matches and move to the selected match.
unsafe fn do_search(a: &mut App, from_top: bool, backward: bool, keep: bool) {
    let needle = CStr::from_ptr((l().gtk_editable_get_text)(a.entry)).to_string_lossy().into_owned();
    clear_hits(a);
    let trimmed = needle.trim();
    if trimmed.is_empty() {
        (l().gtk_label_set_text)(a.hits, c"".as_ptr());
        return;
    }
    let needle_c = cstr(trimmed);
    if needle_c.as_bytes().is_empty() {
        (l().gtk_label_set_text)(a.hits, c"".as_ptr());
        return;
    }
    let hit_tag = cstr("hit");
    let mut hits: Vec<(TextIter, TextIter)> = Vec::new();
    let mut capped = false;
    let mut it = TextIter::default();
    (l().gtk_text_buffer_get_start_iter)(a.buffer, &mut it);
    loop {
        let (mut s, mut e) = (TextIter::default(), TextIter::default());
        let found =
            (l().gtk_text_iter_forward_search)(&it, needle_c.as_ptr(), SEARCH_FLAGS, &mut s, &mut e, std::ptr::null());
        if found == 0 {
            break;
        }
        if (l().gtk_text_iter_compare)(&e, &it) <= 0 {
            break; // defensive forward-progress guard against zero-width matches
        }
        if hits.len() >= MAX_HITS {
            capped = true;
            break;
        }
        (l().gtk_text_buffer_apply_tag_by_name)(a.buffer, hit_tag.as_ptr(), &s, &e);
        hits.push((s, e));
        it = e;
    }
    let label = if hits.is_empty() {
        "no results".to_string()
    } else {
        let mut cursor = TextIter::default();
        (l().gtk_text_buffer_get_iter_at_mark)(a.buffer, &mut cursor, (l().gtk_text_buffer_get_insert)(a.buffer));
        let mut pick = if from_top { Some(0) } else { None };
        if pick.is_none() {
            if backward {
                pick = hits.iter().rposition(|h| (l().gtk_text_iter_compare)(&h.0, &cursor) < 0);
            } else if keep {
                pick = hits.iter().position(|h| (l().gtk_text_iter_compare)(&h.1, &cursor) >= 0);
            } else {
                pick = hits.iter().position(|h| (l().gtk_text_iter_compare)(&h.0, &cursor) >= 0);
            }
            if pick.is_none() {
                pick = Some(if backward { hits.len() - 1 } else { 0 });
            }
        }
        let k = pick.unwrap_or(0);
        (l().gtk_text_buffer_place_cursor)(a.buffer, &hits[k].1);
        let mark = (l().gtk_text_buffer_get_insert)(a.buffer);
        scroll_settled(a, mark, false);
        if capped {
            format!("{} of {}+", k + 1, hits.len())
        } else {
            format!("{} of {}", k + 1, hits.len())
        }
    };
    let lc = cstr(&label);
    (l().gtk_label_set_text)(a.hits, lc.as_ptr());
}

unsafe fn show_findbar(a: &mut App) {
    (l().gtk_widget_set_visible)(a.findbar, 1);
    a.find_shown = true;
    (l().gtk_widget_grab_focus)(a.entry);
}

unsafe fn hide_findbar(a: &mut App) {
    (l().gtk_widget_set_visible)(a.findbar, 0);
    a.find_shown = false;
    clear_hits(a);
    (l().gtk_widget_grab_focus)(a.view);
}

// --------------------------------------------------------------- zoom ---

unsafe fn apply_css(a: &mut App) {
    measure_mono(a); // margins below convert columns with the measured advance
    let zoom = a.zoom;
    let css = format!(
        ".mdglassview {{ font-size: {:.1}px; }}\n.mdglassfind {{ border-top: 1px solid alpha(currentColor, 0.12); }}\n",
        BASE_FONT_PX * zoom
    );
    let c = cstr(&css);
    (l().gtk_css_provider_load_from_string)(a.css, c.as_ptr());
    let tags: Vec<_> = a.ptags.values().copied().collect();
    for (t, depth, indent, hanging, code) in tags {
        set_margins(a, t, depth, indent, hanging, code);
    }
}

// --------------------------------------------------------------- actions ---

unsafe fn select_file(a: &mut App, delta: isize) {
    if a.files.len() < 2 {
        return;
    }
    let n = a.files.len() as isize;
    a.idx = (((a.idx as isize + delta) % n + n) % n) as usize;
    load_current(a, false);
}

unsafe extern "C" fn act_open(_action: Ptr, _param: Ptr, _data: Ptr) {
    let _ = output_guard(|| {
        if !document_open() { return; }
        let (dialog, window) = with_app_mut(|a| {
            if a.dialog.is_null() {
                a.dialog = (l().gtk_file_dialog_new)();
            }
            (a.dialog, a.win)
        });
        (l().gtk_file_dialog_open)(
            dialog,
            window,
            std::ptr::null_mut(),
            Some(on_dialog_done),
            std::ptr::null_mut(),
        );
    });
}

unsafe extern "C" fn on_dialog_done(source: Ptr, result: Ptr, _data: Ptr) {
    if !output_guard(|| {
        let mut err: Ptr = std::ptr::null_mut();
        let gfile = (l().gtk_file_dialog_open_finish)(source, result, &mut err);
        if !err.is_null() {
            let cancelled = SaveLib::load().is_ok_and(|api|
                (api.dismissed)(err, (api.dialog_domain)(), 1) != 0
                || (api.dismissed)(err, (api.dialog_domain)(), 2) != 0
                || (api.dismissed)(err, (api.io_domain)(), 19) != 0);
            let message = output_error(err);
            if !cancelled && document_open() {
                let application = with_app(|a| a.app);
                output_message(application, "Open failed", &message);
            }
        }
        if gfile.is_null() { return; }
        // Preserve raw Unix path bytes (matching output_saved) so non-UTF-8
        // filenames work for both loading and overwrite protection.
        let raw_path = (l().g_file_peek_path)(gfile);
        let path = if raw_path.is_null() {
            None
        } else {
            use std::os::unix::ffi::OsStrExt;
            Some(PathBuf::from(std::ffi::OsStr::from_bytes(CStr::from_ptr(raw_path).to_bytes())))
        };
        (l().g_object_unref)(gfile);
        if !document_open() { return; }
        let Some(path) = path else {
            let application = with_app(|a| a.app);
            output_message(application, "Open failed", "Choose a local Markdown file.");
            return;
        };
        with_app_mut(|a| {
            if let Some(pos) = a.files.iter().position(|f| *f == path) { a.idx = pos; }
            else { a.files.push(path); a.idx = a.files.len() - 1; }
            a.content = None;
            load_current(a, false);
        });
    }) && document_open() {
        let application = with_app(|a| a.app);
        output_message(application, "Open failed", "An unexpected error interrupted opening the document.");
    }
}

unsafe extern "C" fn act_find(_: Ptr, _: Ptr, _: Ptr) {
    let _ = output_guard(|| {
        if !document_open() { return; }
        with_app_mut(|a| show_findbar(a));
    });
}

unsafe extern "C" fn act_reload(_: Ptr, _: Ptr, _: Ptr) {
    let _ = output_guard(|| {
        if !document_open() { return; }
        with_app_mut(|a| load_current(a, true));
    });
}

unsafe extern "C" fn act_zoom_in(_: Ptr, _: Ptr, _: Ptr) {
    let _ = output_guard(|| {
        if !document_open() { return; }
        with_app_mut(|a| {
            a.zoom = (a.zoom * 1.15).min(3.0);
            apply_css(a);
            relayout_cached(a);
        });
    });
}

unsafe extern "C" fn act_zoom_out(_: Ptr, _: Ptr, _: Ptr) {
    let _ = output_guard(|| {
        if !document_open() { return; }
        with_app_mut(|a| {
            a.zoom = (a.zoom / 1.15).max(0.5);
            apply_css(a);
            relayout_cached(a);
        });
    });
}

unsafe extern "C" fn act_zoom_reset(_: Ptr, _: Ptr, _: Ptr) {
    let _ = output_guard(|| {
        if !document_open() { return; }
        with_app_mut(|a| {
            a.zoom = 1.0;
            apply_css(a);
            relayout_cached(a);
        });
    });
}

unsafe extern "C" fn act_next(_: Ptr, _: Ptr, _: Ptr) {
    let _ = output_guard(|| {
        if !document_open() { return; }
        with_app_mut(|a| select_file(a, 1));
    });
}

unsafe extern "C" fn act_prev(_: Ptr, _: Ptr, _: Ptr) {
    let _ = output_guard(|| {
        if !document_open() { return; }
        with_app_mut(|a| select_file(a, -1));
    });
}

unsafe extern "C" fn act_quit(_: Ptr, _: Ptr, _: Ptr) {
    let _ = output_guard(|| {
        if !document_open() { return; }
        let win = with_app(|a| a.win);
        (l().gtk_window_close)(win);
    });
}

// GtkWindow's destroy signal can be delayed by output jobs retaining a
// reference. Mark closure *before* the default close handler disposes widgets.
unsafe extern "C" fn on_win_close(_: Ptr, _: Ptr) -> c_int {
    let _ = output_guard(|| {
        APP.with(|cell| {
            if let Some(a) = cell.borrow_mut().as_mut() {
                a.closed = true;
                a.win = std::ptr::null_mut();
            }
        });
    });
    0 // allow GTK's default close handler
}

unsafe extern "C" fn on_win_application(window: Ptr, _: Ptr, _: Ptr) {
    let _ = output_guard(|| {
        if (l().gtk_window_get_application)(window).is_null() {
            on_win_close(window, std::ptr::null_mut());
        }
    });
}

unsafe extern "C" fn on_win_destroy(_: Ptr, _: Ptr) {
    let _ = output_guard(|| {
        on_win_close(std::ptr::null_mut(), std::ptr::null_mut());
    });
}

// small-button handlers: (widget, user_data)

unsafe extern "C" fn click_find_next(_: Ptr, _: Ptr) {
    let _ = output_guard(|| {
        if !document_open() { return; }
        with_app_mut(|a| do_search(a, false, false, false));
    });
}

unsafe extern "C" fn click_find_prev(_: Ptr, _: Ptr) {
    let _ = output_guard(|| {
        if !document_open() { return; }
        with_app_mut(|a| do_search(a, false, true, false));
    });
}

unsafe extern "C" fn click_find_close(_: Ptr, _: Ptr) {
    let _ = output_guard(|| {
        if !document_open() { return; }
        with_app_mut(|a| hide_findbar(a));
    });
}

unsafe extern "C" fn entry_changed(_: Ptr, _: Ptr) {
    let _ = output_guard(|| {
        if !document_open() { return; }
        with_app_mut(|a| do_search(a, true, false, false));
    });
}

unsafe extern "C" fn entry_activate(_: Ptr, _: Ptr) {
    let _ = output_guard(|| {
        if !document_open() { return; }
        with_app_mut(|a| do_search(a, false, false, false));
    });
}

// key-pressed handler: (controller, keyval, keycode, state, user_data).
// Returning FALSE lets the event continue to the entry's own handling.
unsafe extern "C" fn key_press(_ctrl: Ptr, keyval: c_uint, _code: c_uint, _state: c_uint, _data: Ptr) -> c_int {
    let _ = output_guard(|| {
        if !document_open() { return; }
        if keyval == KEY_ESCAPE {
            with_app_mut(|a| {
                if a.findbar_visible() {
                    hide_findbar(a);
                }
            });
        }
    });
    0
}

unsafe extern "C" fn on_relayout_tick(_data: Ptr) -> c_int {
    let mut keep = 0;
    let _ = output_guard(|| {
        if !document_open() { return; }
        keep = 1;
        with_app_mut(|a| {
            if a.status_shown || a.win.is_null() || a.src_cache.is_none() {
                return;
            }
            let c = view_cols(a);
            if c == a.budget {
                a.seen_count = 0;
                return;
            }
            if c == a.seen_cols {
                a.seen_count += 1;
            } else {
                (a.seen_cols, a.seen_count) = (c, 1);
            }
            if a.seen_count >= 2 {
                a.seen_count = 0;
                relayout_cached(a);
            }
        });
    });
    keep
}

// First document load, deferred until the view is allocated (~1.5 s at most,
// then the default-size estimate is used).
unsafe extern "C" fn on_first_load(_data: Ptr) -> c_int {
    let mut keep = 0;
    let _ = output_guard(|| {
        if !document_open() { return; }
        with_app_mut(|a| {
            if a.win.is_null() || a.src_cache.is_some() {
                // Already closed, or the user opened a document via Ctrl+O before first load.
                return;
            }
            a.first_load_tries += 1;
            if (l().gtk_widget_get_width)(a.view) <= 1 && a.first_load_tries < 50 {
                keep = 1;
                return;
            }
            load_current(a, false);
        });
    });
    keep
}

unsafe extern "C" fn on_tick(_data: Ptr) -> c_int {
    let mut keep = 0;
    let _ = output_guard(|| {
        if !document_open() { return; }
        keep = 1;
        with_app_mut(|a| {
            if !a.win.is_null() && a.content.is_none() {
                if let Some(p) = current_path(a) {
                    if let Ok(Ok(t)) = std::fs::metadata(&p).map(|m| m.modified()) {
                        if a.mtime != Some(t) {
                            load_current(a, true);
                        }
                    }
                }
            }
        });
    });
    keep
}

unsafe extern "C" fn on_activate(_app: Ptr, _data: Ptr) {
    let _ = output_guard(|| {
        let win = with_app_mut(|a| {
            if a.closed || !a.win.is_null() {
                return std::ptr::null_mut();
            }
            a.win = (l().adw_application_window_new)(a.app);
            (l().gtk_window_set_default_size)(a.win, 1100, 780);
            connect(a.win, "destroy", cbptr::<unsafe extern "C" fn(Ptr, Ptr)>(on_win_destroy));
            connect(a.win, "close-request", cbptr::<unsafe extern "C" fn(Ptr, Ptr) -> c_int>(on_win_close));
            connect(a.win, "notify::application", cbptr::<unsafe extern "C" fn(Ptr, Ptr, Ptr)>(on_win_application));

            let toolbar = (l().adw_toolbar_view_new)();
            let header = (l().adw_header_bar_new)();
            a.wtitle = (l().adw_window_title_new)(c"MD Glass".as_ptr(), c"".as_ptr());
            (l().adw_header_bar_set_title_widget)(header, a.wtitle);
            let menu_btn = (l().gtk_menu_button_new)();
            set_s(menu_btn, "icon-name", "open-menu-symbolic");
            set_b(menu_btn, "primary", true);
            build_menu(menu_btn);
            (l().adw_header_bar_pack_end)(header, menu_btn);
            (l().adw_toolbar_view_add_top_bar)(toolbar, header);

            let vbox = (l().gtk_box_new)(ORIENT_VERTICAL, 0);
            a.scrolled = (l().gtk_scrolled_window_new)();
            (l().gtk_widget_set_hexpand)(a.scrolled, 1);
            (l().gtk_widget_set_vexpand)(a.scrolled, 1);
            (l().gtk_scrolled_window_set_policy)(a.scrolled, POLICY_AUTOMATIC, POLICY_AUTOMATIC);
            a.view = (l().gtk_text_view_new)();
            (l().g_object_ref_sink)(a.view); // survives being swapped out for the status page
            (l().gtk_text_view_set_wrap_mode)(a.view, WRAP_NONE);
            (l().gtk_text_view_set_editable)(a.view, 0);
            (l().gtk_text_view_set_cursor_visible)(a.view, 1);
            (l().gtk_text_view_set_left_margin)(a.view, 28);
            (l().gtk_text_view_set_right_margin)(a.view, 28);
            (l().gtk_text_view_set_top_margin)(a.view, 12);
            (l().gtk_text_view_set_bottom_margin)(a.view, 36);
            (l().gtk_widget_add_css_class)(a.view, c"mdglassview".as_ptr());
            a.buffer = (l().gtk_text_view_get_buffer)(a.view);
            make_tags(a);
            connect(
                (l().adw_style_manager_get_default)(),
                "notify::dark",
                cbptr::<unsafe extern "C" fn(Ptr, Ptr, Ptr)>(on_dark_changed),
            );
            (l().gtk_scrolled_window_set_child)(a.scrolled, a.view);

            a.status = build_status_page();
            (l().g_object_ref_sink)(a.status);
            a.status_shown = true;

            a.findbar = build_findbar(a);
            (l().gtk_box_append)(vbox, a.scrolled);
            (l().gtk_box_append)(vbox, a.findbar);
            (l().adw_toolbar_view_set_content)(toolbar, vbox);
            (l().adw_application_window_set_content)(a.win, toolbar);

            a.css = (l().gtk_css_provider_new)();
            let display = (l().gtk_widget_get_display)(a.view);
            (l().gtk_style_context_add_provider_for_display)(display, a.css, PROVIDER_PRIORITY);
            apply_css(a);

            add_actions(a);
            add_accels(a);

            if a.files.is_empty() && a.content.is_none() {
                (l().gtk_scrolled_window_set_child)(a.scrolled, a.status);
                a.status_shown = true;
            } else {
                a.status_shown = false;
                (l().g_timeout_add)(30, Some(on_first_load), std::ptr::null_mut());
            }
            a.win
        });
        if win.is_null() {
            return;
        }
        (l().gtk_window_present)(win);
        (l().g_timeout_add_seconds)(2, Some(on_tick), std::ptr::null_mut());
        (l().g_timeout_add)(200, Some(on_relayout_tick), std::ptr::null_mut());
        #[cfg(any(debug_assertions, feature = "gui-test-hooks"))]
        if std::env::var_os("MDGLASS_GUI_SCRIPT").is_some() {
            (l().g_timeout_add)(700, Some(on_script_step), std::ptr::null_mut());
        }
    });
}

// ------------------------------------------------------------- widgets ---

unsafe fn build_status_page() -> Ptr {
    let page = (l().adw_status_page_new)();
    (l().adw_status_page_set_title)(page, c"No document".as_ptr());
    (l().adw_status_page_set_description)(page, c"Open a Markdown file (Ctrl+O), or run mdglass --gui FILE".as_ptr());
    (l().gtk_widget_set_hexpand)(page, 1);
    (l().gtk_widget_set_vexpand)(page, 1);
    let btn = (l().gtk_button_new_with_label)(c"Open…".as_ptr());
    set_s(btn, "action-name", "win.open");
    set_i(btn, "halign", 3); // GTK_ALIGN_CENTER
    (l().gtk_widget_add_css_class)(btn, c"pill".as_ptr());
    (l().gtk_widget_add_css_class)(btn, c"suggested-action".as_ptr());
    (l().adw_status_page_set_child)(page, btn);
    page
}

unsafe fn build_findbar(a: &mut App) -> Ptr {
    let bar = (l().gtk_box_new)(0 /* horizontal */, 6);
    (l().gtk_widget_add_css_class)(bar, c"mdglassfind".as_ptr());
    (l().gtk_widget_set_margin_start)(bar, 20);
    (l().gtk_widget_set_margin_end)(bar, 20);
    (l().gtk_widget_set_margin_top)(bar, 8);
    (l().gtk_widget_set_margin_bottom)(bar, 8);
    (l().gtk_widget_set_visible)(bar, 0);

    build_findbar_entry(a, &bar);

    let label = (l().gtk_label_new)(c" ".as_ptr());
    (l().gtk_widget_set_margin_end)(label, 8);
    a.hits = label;
    (l().gtk_box_append)(bar, label);
    build_findbar_close(&bar);
    bar
}

unsafe fn build_findbar_entry(a: &mut App, bar: &Ptr) {
    let entry = (l().gtk_entry_new)();
    (l().gtk_widget_set_size_request)(entry, 320, -1);
    (l().gtk_widget_set_hexpand)(entry, 1);
    set_s(entry, "placeholder-text", "Find…");
    connect(entry, "changed", cbptr::<unsafe extern "C" fn(Ptr, Ptr)>(entry_changed));
    connect(entry, "activate", cbptr::<unsafe extern "C" fn(Ptr, Ptr)>(entry_activate));
    let ctrl = (l().gtk_event_controller_key_new)();
    (l().gtk_event_controller_set_propagation_phase)(ctrl, PHASE_CAPTURED);
    (l().gtk_widget_add_controller)(entry, ctrl);
    connect(ctrl, "key-pressed", cbptr::<unsafe extern "C" fn(Ptr, c_uint, c_uint, c_uint, Ptr) -> c_int>(key_press));
    a.entry = entry;
    a.findbar = *bar;
    (l().gtk_box_append)(*bar, entry);

    let prev = (l().gtk_button_new_from_icon_name)(c"go-up-symbolic".as_ptr());
    (l().gtk_widget_set_tooltip_text)(prev, c"Previous match (Shift+Enter unused; use the button)".as_ptr());
    connect(prev, "clicked", cbptr::<unsafe extern "C" fn(Ptr, Ptr)>(click_find_prev));
    (l().gtk_box_append)(*bar, prev);
    let next = (l().gtk_button_new_from_icon_name)(c"go-down-symbolic".as_ptr());
    connect(next, "clicked", cbptr::<unsafe extern "C" fn(Ptr, Ptr)>(click_find_next));
    (l().gtk_box_append)(*bar, next);
}

unsafe fn build_findbar_close(bar: &Ptr) {
    let close = (l().gtk_button_new_from_icon_name)(c"window-close-symbolic".as_ptr());
    (l().gtk_widget_set_tooltip_text)(close, c"Close find bar (Esc)".as_ptr());
    connect(close, "clicked", cbptr::<unsafe extern "C" fn(Ptr, Ptr)>(click_find_close));
    (l().gtk_box_append)(*bar, close);
}

unsafe fn build_menu(btn: Ptr) {
    let menu = (l().g_menu_new)();
    let add = | action: &str, label: &str | {
        let (a, lb) = (cstr(action), cstr(label));
        (l().g_menu_append)(menu, lb.as_ptr(), a.as_ptr());
    };
    add("win.open", "_Open…");
    add("win.print", "_Print…");
    add("win.export-pdf", "Export _PDF…");
    add("win.find", "_Find…");
    add("win.reload", "_Reload");
    let section = (l().g_menu_new)();
    let sec_add = | menu: Ptr, action: &str, label: &str | {
        let (a, lb) = (cstr(action), cstr(label));
        (l().g_menu_append)(menu, lb.as_ptr(), a.as_ptr());
    };
    sec_add(section, "win.zoom-in", "Zoom _In");
    sec_add(section, "win.zoom-out", "Zoom _Out");
    sec_add(section, "win.zoom-reset", "_Reset Zoom");
    let s = cstr("View");
    (l().g_menu_append_submenu)(menu, s.as_ptr(), section);
    (l().g_object_unref)(section);
    add("win.next-file", "Next _File");
    add("win.prev-file", "_Previous File");
    let section2 = (l().g_menu_new)();
    sec_add(section2, "win.quit", "_Close Window");
    let s2 = cstr("Window");
    (l().g_menu_append_submenu)(menu, s2.as_ptr(), section2);
    (l().g_object_unref)(section2);
    set_o(btn, "menu-model", menu);
    (l().g_object_unref)(menu);
}

unsafe fn set_o(o: Ptr, prop: &str, v: Ptr) {
    let p = cstr(prop);
    (l().g_object_set)(o, p.as_ptr(), v, std::ptr::null::<c_char>());
}

unsafe fn add_actions(a: &App) {
    let win = a.win;
    let add = | name: &str, cb: Ptr | {
        let n = cstr(name);
        let act = (l().g_simple_action_new)(n.as_ptr(), std::ptr::null_mut());
        connect(act, "activate", cb);
        (l().g_action_map_add_action)(win, act);
        (l().g_object_unref)(act);
    };
    add("open", cbptr::<unsafe extern "C" fn(Ptr, Ptr, Ptr)>(act_open));
    add("print", cbptr::<unsafe extern "C" fn(Ptr, Ptr, Ptr)>(act_print));
    add("export-pdf", cbptr::<unsafe extern "C" fn(Ptr, Ptr, Ptr)>(act_export_pdf));
    add("find", cbptr::<unsafe extern "C" fn(Ptr, Ptr, Ptr)>(act_find));
    add("reload", cbptr::<unsafe extern "C" fn(Ptr, Ptr, Ptr)>(act_reload));
    add("zoom-in", cbptr::<unsafe extern "C" fn(Ptr, Ptr, Ptr)>(act_zoom_in));
    add("zoom-out", cbptr::<unsafe extern "C" fn(Ptr, Ptr, Ptr)>(act_zoom_out));
    add("zoom-reset", cbptr::<unsafe extern "C" fn(Ptr, Ptr, Ptr)>(act_zoom_reset));
    add("next-file", cbptr::<unsafe extern "C" fn(Ptr, Ptr, Ptr)>(act_next));
    add("prev-file", cbptr::<unsafe extern "C" fn(Ptr, Ptr, Ptr)>(act_prev));
    add("quit", cbptr::<unsafe extern "C" fn(Ptr, Ptr, Ptr)>(act_quit));
}

unsafe fn add_accels(a: &App) {
    let app = a.app;
    let accel = | action: &str, keys: &[&str] | {
        let a = cstr(action);
        let ks: Vec<CString> = keys.iter().map(|k| cstr(k)).collect();
        let mut ptrs: Vec<*const c_char> = ks.iter().map(|k| k.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        (l().gtk_application_set_accels_for_action)(app, a.as_ptr(), ptrs.as_ptr());
    };
    accel("win.open", &["<Control>o"]);
    accel("win.print", &["<Control>p"]);
    accel("win.find", &["<Control>f"]);
    accel("win.reload", &["F5", "<Control>r"]);
    accel("win.zoom-in", &["<Control>plus", "<Control>equal"]);
    accel("win.zoom-out", &["<Control>minus"]);
    accel("win.zoom-reset", &["<Control>0"]);
    accel("win.next-file", &["<Alt>Right"]);
    accel("win.prev-file", &["<Alt>Left"]);
    accel("win.quit", &["<Control>w", "<Control>q"]);
}


// ----------------------------------------------------------- test hook ---
// MDGLASS_GUI_SCRIPT="action:find;find:text;esc;shot:/tmp/a.png;quit" drives the
// real window for end-to-end tests (e.g. under GDK_BACKEND=broadway), one
// step every 700 ms. Compiled only in debug builds or with `--features gui-test-hooks`.

#[cfg(any(debug_assertions, feature = "gui-test-hooks"))]
thread_local! {
    static SCRIPT_POS: Cell<usize> = const { Cell::new(0) };
    static SHOT_RETRIES: Cell<u32> = const { Cell::new(0) };
}

#[cfg(any(debug_assertions, feature = "gui-test-hooks"))]
unsafe fn snapshot_png(path: &str) -> bool {
    if !document_open() { return false; }
    let win = with_app(|a| a.win);
    let (w, h) = ((l().gtk_widget_get_width)(win), (l().gtk_widget_get_height)(win));
    let paintable = (l().gtk_widget_paintable_new)(win);
    let snap = (l().gtk_snapshot_new)();
    (l().gdk_paintable_snapshot)(paintable, snap, w as f64, h as f64);
    let node = (l().gtk_snapshot_free_to_node)(snap);
    let renderer = (l().gtk_native_get_renderer)(win);
    let tex = if node.is_null() || renderer.is_null() {
        std::ptr::null_mut()
    } else {
        (l().gsk_renderer_render_texture)(renderer, node, std::ptr::null_mut())
    };
    let p = cstr(path);
    let ok = !tex.is_null() && (l().gdk_texture_save_to_png)(tex, p.as_ptr()) != 0;
    eprintln!(
        "mdglass-script: shot {path} {w}x{h} node={} renderer={} texture={} {}",
        !node.is_null(), !renderer.is_null(), !tex.is_null(), if ok { "ok" } else { "FAILED" }
    );
    if !tex.is_null() {
        (l().g_object_unref)(tex);
    }
    if !node.is_null() {
        (l().gsk_render_node_unref)(node);
    }
    (l().g_object_unref)(paintable);
    ok
}

#[cfg(any(debug_assertions, feature = "gui-test-hooks"))]
unsafe extern "C" fn on_script_step(_data: Ptr) -> c_int {
    let mut keep = 1;
    let _ = output_guard(|| {
        let script = std::env::var("MDGLASS_GUI_SCRIPT").unwrap_or_default();
        let steps: Vec<&str> = script.split(';').filter(|s| !s.is_empty()).collect();
        let pos = SCRIPT_POS.with(|c| {
            let v = c.get();
            c.set(v + 1);
            v
        });
        let Some(step) = steps.get(pos) else { keep = 0; return; };
        let (kind, arg) = step.split_once(':').unwrap_or((step, ""));
        eprintln!("mdglass-script: {step}");
        if !document_open() && !matches!(kind, "output-response" | "gset" | "quit") {
            eprintln!("mdglass-script: ignored {kind}: document window closed");
            return;
        }
        let (application, win, entry, hits) = with_app(|a| (a.app, a.win, a.entry, a.hits));
        match kind {
            "action" => {
                let n = cstr(arg);
                (l().g_action_group_activate_action)(win, n.as_ptr(), std::ptr::null_mut());
            }
            "find" => {
                let t = cstr(arg);
                (l().gtk_editable_set_text)(entry, t.as_ptr());
                let lbl = CStr::from_ptr((l().gtk_label_get_text)(hits)).to_string_lossy().into_owned();
                eprintln!("mdglass-script: hits label = {lbl:?}");
            }
            "next" => click_find_next(std::ptr::null_mut(), std::ptr::null_mut()),
            "gset" => {
                let src = (l().g_settings_schema_source_get_default)();
                if !src.is_null() {
                    let sch = (l().g_settings_schema_source_lookup)(src, c"org.gnome.desktop.interface".as_ptr(), 1);
                    if !sch.is_null() {
                        let st = (l().g_settings_new_full)(sch, std::ptr::null_mut(), std::ptr::null_mut());
                        (l().g_settings_schema_unref)(sch);
                        if !st.is_null() {
                            let v = cstr(arg);
                            (l().g_settings_set_string)(st, c"color-scheme".as_ptr(), v.as_ptr());
                            (l().g_object_unref)(st);
                        }
                    }
                }
            }
            "esc" => {
                key_press(std::ptr::null_mut(), KEY_ESCAPE, 0, 0, std::ptr::null_mut());
            }
            "pdf" | "print-pdf" => {
                if !output_guard(|| {
                    let outcome = snapshot_output().and_then(|request| {
                        let path = Path::new(arg);
                        refuse_input_overwrite(&request, path)?;
                        if kind == "print-pdf" { run_native_print(request, Some(path)) }
                        else {
                            crate::output::export_pdf(&request.source, path, &request.settings).map(|warnings| {
                                for warning in warnings { eprintln!("mdglass-script: PDF warning: {warning}"); }
                            })
                        }
                    });
                    match outcome {
                        Ok(()) => eprintln!("mdglass-script: {kind} {arg} ok"),
                        Err(e) => {
                            eprintln!("mdglass-script: {kind} FAILED: {e}");
                            output_message(application, "Output failed", &e);
                        }
                    }
                }) { output_message(application, "Output failed", "Unexpected scripted output failure."); }
            }
            "pdf-async" | "pdf-cancel" | "pdf-ui" => {
                if !output_guard(|| {
                    let outcome = snapshot_output().and_then(|mut request| {
                        start_pdf_worker(&mut request, Path::new(arg).to_path_buf(), kind == "pdf-cancel", kind != "pdf-ui")
                    });
                    match outcome {
                        Ok(()) => eprintln!("mdglass-script: {kind} started {arg}"),
                        Err(e) => {
                            eprintln!("mdglass-script: {kind} FAILED: {e}");
                            output_message(application, "PDF export failed", &e);
                        }
                    }
                }) { output_message(application, "PDF export failed", "Could not start scripted PDF export."); }
            }
            "output-windows" | "output-dismiss" => {
                #[repr(C)]
                struct List { data: Ptr, next: *mut List, prev: *mut List }
                let _ = output_guard(|| {
                    let gtk = dlopen(c"libgtk-4.so.1".as_ptr(), RTLD_LAZY | RTLD_GLOBAL);
                    let gobject = dlopen(c"libgobject-2.0.so.0".as_ptr(), RTLD_LAZY | RTLD_GLOBAL);
                    if gtk.is_null() || gobject.is_null() { return; }
                    let Ok(windows): Result<unsafe extern "C" fn(Ptr) -> *mut List, _> = tf(gtk, "gtk_application_get_windows") else { return; };
                    let Ok(dialog_type): Result<unsafe extern "C" fn() -> usize, _> = tf(gtk, "gtk_dialog_get_type") else { return; };
                    let Ok(is_a): Result<unsafe extern "C" fn(Ptr, usize) -> c_int, _> = tf(gobject, "g_type_check_instance_is_a") else { return; };
                    // Snapshot the GList before emitting responses that destroy windows.
                    let mut list = Vec::new();
                    let mut node = windows(application);
                    while !node.is_null() {
                        list.push((*node).data);
                        node = (*node).next;
                    }
                    let count = list.len();
                    if kind == "output-dismiss" {
                        let dt = dialog_type();
                        if let Ok(api) = OutputFormLib::load() {
                            for window in list {
                                if window != win && is_a(window, dt) != 0 {
                                    (api.response)(window, -7);
                                }
                            }
                        }
                    }
                    eprintln!("mdglass-script: output windows {count}");
                });
            }
            "output-response" => {
                let form = OUTPUT_FORM.with(Cell::get);
                if !form.is_null() {
                    let dialog = (*form).dialog;
                    let response = (*form).api.response;
                    response(dialog, if arg == "accept" { -3 } else { -6 });
                }
            }
            "shot" => {
                let retries = SHOT_RETRIES.with(Cell::get);
                if !snapshot_png(arg) && retries < 10 {
                    SHOT_RETRIES.with(|c| c.set(retries + 1));
                    SCRIPT_POS.with(|c| c.set(pos)); // no frame drawn yet: try again next tick
                } else {
                    SHOT_RETRIES.with(|c| c.set(0));
                }
            }
            "quit" => {
                if document_open() { (l().gtk_window_close)(win); }
                keep = 0;
            }
            "close" => { (l().gtk_window_close)(win); }
            _ => eprintln!("mdglass-script: unknown step {step}"),
        }
    });
    keep
}

// ----------------------------------------------------------------- run ---

/// Open the GNOME preview window. Blocks until the window is closed.
pub fn run(files: Vec<String>, content: Option<String>) -> Result<(), String> {
    let lib = load_lib()?;
    if LIB.set(lib).is_err() {
        return Err("gui::run called twice".into());
    }
    if unsafe { (l().gtk_init_check)() } == 0 {
        return Err("no GNOME display available (need a Wayland or X11 session)".into());
    }
    let app = unsafe { (l().adw_application_new)(c"io.github.hpn777.MdGlass".as_ptr(), NON_UNIQUE) };
    if app.is_null() {
        return Err("cannot create Adwaita application".into());
    }
    let state = App {
        closed: false,
        output_settings: std::rc::Rc::new(std::cell::RefCell::new(crate::output::Settings::default())),
        app,
        win: std::ptr::null_mut(),
        view: std::ptr::null_mut(),
        buffer: std::ptr::null_mut(),
        wtitle: std::ptr::null_mut(),
        status: std::ptr::null_mut(),
        scrolled: std::ptr::null_mut(),
        dialog: std::ptr::null_mut(),
        findbar: std::ptr::null_mut(),
        entry: std::ptr::null_mut(),
        hits: std::ptr::null_mut(),
        css: std::ptr::null_mut(),
        zoom: 1.0,
        mono_px: 0.0,
        files: files.into_iter().map(PathBuf::from).collect(),
        idx: 0,
        content,
        mtime: None,
        first_load_tries: 0,
        src_cache: None,
        budget: 120,
        ptags: HashMap::new(),
        ctags: Vec::new(),
        fit_tags: HashMap::new(),
        svg_cache: HashMap::new(),
        raster_cache: HashMap::new(),
        used_svg: HashSet::new(),
        used_raster: HashSet::new(),
        has_diagrams: false,
        emit_off: 0,
        block_starts: Vec::new(),
        synth: Vec::new(),
        top_mark: std::ptr::null_mut(),
        wlayout: std::ptr::null_mut(),
        rescroll: None,
        rescroll_left: 0,
        rescroll_upper: -1.0,
        pending_top: None,
        seen_cols: 0,
        seen_count: 0,
        status_shown: false,
        find_shown: false,
    };
    APP.with(|cell| *cell.borrow_mut() = Some(state));
    unsafe {
        connect(app, "activate", cbptr::<unsafe extern "C" fn(Ptr, Ptr)>(on_activate));
        let rc = (l().g_application_run)(app, 0, std::ptr::null_mut());
        // Release App GObjects and cached pixbufs cleanly on shutdown.
        APP.with(|cell| {
            let _ = cell.borrow_mut().take();
        });
        (l().g_object_unref)(app);
        if rc == 0 {
            Ok(())
        } else {
            Err(format!("GUI exited with status {rc}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sp(text: &str, style: Style, role: Role) -> Span {
        Span { text: text.to_string(), style, role, url: None }
    }

    /// markup text with the tags removed and entities decoded, as Pango parses it
    fn markup_text(m: &str) -> String {
        let mut out = String::new();
        let mut in_tag = false;
        for c in m.chars() {
            match c {
                '<' => in_tag = true,
                '>' => in_tag = false,
                c if !in_tag => out.push(c),
                _ => {}
            }
        }
        out.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
    }

    #[test]
    fn anchors_survive_a_rewrap() {
        // render A: block 0 = "aaaa bbbb" wrapped once (synthetic "\n" + 2 pad
        // chars at offset 5), block 1 = "cc\n"
        // A text: "aaaa " "\n  " "bbbb" "\n" | "cc\n"
        let (blocks_a, synth_a) = (vec![0, 13], vec![(5, 3)]);
        // render B (wider): no wrap, "aaaa bbbb\n" | "cc\n"
        let (blocks_b, synth_b) = (vec![0, 10], vec![]);
        // the 'b' at A offset 9 (logical 6 in block 0) is at B offset 6
        let an = to_anchor(9, &blocks_a, &synth_a);
        assert_eq!(an, (0, 6));
        assert_eq!(from_anchor(an, &blocks_b, &synth_b, 13), 6);
        // and back to A
        assert_eq!(from_anchor(to_anchor(6, &blocks_b, &synth_b), &blocks_a, &synth_a, 16), 9);
        // a position inside a synthetic run maps to its start
        assert_eq!(to_anchor(6, &blocks_a, &synth_a), (0, 5));
        // the second block keeps its offset whatever happened before it
        assert_eq!(from_anchor(to_anchor(14, &blocks_a, &synth_a), &blocks_b, &synth_b, 13), 11);
    }

    #[test]
    fn anchors_clamp_to_shrunken_blocks_and_the_end() {
        assert_eq!(from_anchor((0, 50), &[0, 10], &[], 20), 10);
        assert_eq!(from_anchor((5, 0), &[0, 10], &[], 20), 20);
        assert_eq!(to_anchor(7, &[], &[]), (0, 7));
    }

    #[test]
    fn fit_spacing_math() {
        // 4 wide glyphs 8 px short: 2 px = 2048 units per glyph
        assert_eq!(fit_spacing("漢字漢字", 40.0, 32.0), Some(2048));
        // too wide: negative spacing
        assert_eq!(fit_spacing("漢字", 20.0, 24.0), Some(-2048));
        // sub-pixel gaps and failed measurements are left alone
        assert_eq!(fit_spacing("漢字", 20.0, 19.5), None);
        assert_eq!(fit_spacing("漢字", 20.0, f64::NAN), None);
        // zero-width chars are not spacing slots
        assert_eq!(fit_spacing("漢\u{301}", 20.0, 18.0), Some(2048));
        assert_eq!(fit_spacing("\u{301}", 20.0, 10.0), None);
    }

    #[test]
    fn suspect_runs() {
        assert!(!suspect("plain ASCII │ ─ ┼ кириллица"));
        assert!(suspect("漢"));
        assert!(suspect("✅"));
        assert!(suspect("a → b")); // U+2192: not DejaVu-exact by assumption
    }

    #[test]
    fn markup_parses_back_to_the_plain_text() {
        let spans = vec![
            sp("a < b & c > d ", Style::empty(), Role::None),
            sp("bold", Style::BOLD, Role::None),
            sp(" x\u{7}y ", Style::ITALIC, Role::None),
            sp("code", Style::empty(), Role::Code),
        ];
        let m = measure_markup(&spans);
        assert!(m.contains("font_weight=\"bold\"") && m.contains("font_style=\"italic\""));
        assert!(m.contains(MONO_FAMILY));
        let plain = spans_plain(&spans).replace('\u{7}', " ");
        assert_eq!(markup_text(&m), plain);
        assert_eq!(markup_text(&m).len(), spans_plain(&spans).len()); // same byte offsets
    }

    #[test]
    fn cut_lines_maps_starts_onto_spans() {
        let spans = vec![sp("hello ", Style::BOLD, Role::None), sp("wide world", Style::empty(), Role::None)];
        let f = cut_lines(&spans, &[0, 11]).unwrap();
        assert_eq!(f.len(), 2);
        assert_eq!(spans_plain(&f[0]), "hello wide ");
        assert_eq!(spans_plain(&f[1]), "world");
        assert_eq!(f[0][0].style, Style::BOLD);
        // unusable offsets: not from 0, decreasing, past the end, mid-char
        assert!(cut_lines(&spans, &[3]).is_none());
        assert!(cut_lines(&spans, &[0, 8, 4]).is_none());
        assert!(cut_lines(&spans, &[0, 99]).is_none());
        assert!(cut_lines(&[sp("漢字", Style::empty(), Role::None)], &[0, 1]).is_none());
        // a repeated start yields no empty fragment
        assert_eq!(cut_lines(&spans, &[0, 11, 11]).unwrap().len(), 2);
    }

    #[test]
    fn split_lead_takes_whole_bullet_spans() {
        let spans = vec![
            sp("•", Style::empty(), Role::Bullet),
            sp(" ", Style::empty(), Role::None),
            sp("☐ ", Style::empty(), Role::Todo),
            sp("text", Style::empty(), Role::None),
        ];
        let (lead, body) = split_lead(&spans, 4);
        assert_eq!(spans_plain(&lead), "• ☐ ");
        assert_eq!(spans_plain(&body), "text");
        let (lead, body) = split_lead(&spans, 0);
        assert!(lead.is_empty() && body.len() == 4);
    }
}
