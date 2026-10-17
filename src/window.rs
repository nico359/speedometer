/* window.rs
 *
 * Copyright 2026 Unknown
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU General Public License as published by
 * the Free Software Foundation, either version 3 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * GNU General Public License for more details.
 *
 * You should have received a copy of the GNU General Public License
 * along with this program.  If not, see <https://www.gnu.org/licenses/>.
 *
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

use std::cell::Cell;
use std::f64::consts::PI;

use gtk::prelude::*;
use adw::subclass::prelude::*;
use gtk::{gio, glib};
use glib::prelude::ToVariant;

// ── Drawing constants ────────────────────────────────────────────────────────

/// Cairo angle (radians) at which the 0 km/h position sits.
/// Cairo angles: 0 = right, increase clockwise on screen.
/// 150° places the start at the lower-left (~8 o'clock).
const START_DEG: f64 = 150.0;

/// Total angular sweep of the dial (240° covers 8-o'clock → top → 4-o'clock).
const SWEEP_DEG: f64 = 240.0;

/// Spring stiffness: controls how fast the needle accelerates toward the target.
/// ω₀ = sqrt(SPRING_K) ≈ 8.9 rad/s → natural period ≈ 0.7 s.
const SPRING_K: f64 = 80.0;

/// Spring damping: 2·√K·0.75 ≈ slightly underdamped — fast response with a
/// barely-perceptible settle, like a real analogue pointer.
const SPRING_D: f64 = 13.4;

// ── Subclass ─────────────────────────────────────────────────────────────────

mod imp {
    use super::*;

    #[derive(Debug, Default, gtk::CompositeTemplate)]
    #[template(resource = "/io/github/nico359/speedometer/window.ui")]
    pub struct SpeedometerWindow {
        #[template_child]
        pub speedometer_area: TemplateChild<gtk::DrawingArea>,
        #[template_child]
        pub toast_overlay: TemplateChild<adw::ToastOverlay>,

        pub altitude: Cell<f64>,
        pub accuracy: Cell<f64>,
        pub has_fix: Cell<bool>,
        pub latitude: Cell<f64>,
        pub longitude: Cell<f64>,

        // Trip meter. Starts on first good fix; distance accumulates from
        // speed × dt while moving (≥ 3 km/h) so GPS jitter at standstill
        // doesn't inflate it. Tap the trip row to reset.
        pub trip_start_us:  Cell<i64>,  // monotonic time at trip start; 0 = not started
        pub trip_last_us:   Cell<i64>,  // monotonic time of last counted sample
        pub trip_dist_km:   Cell<f64>,
        pub trip_max_kmh:   Cell<f64>,

        // Speed needle animation state (exponential moving average)
        pub speed_displayed: Cell<f64>,  // current smoothed value drawn on screen
        pub speed_target:    Cell<f64>,  // latest value from GPS
        pub needle_velocity: Cell<f64>,  // spring velocity (km/h per second)

        // Time-to-fix tracking
        pub search_start_us: Cell<i64>,  // glib::monotonic_time() when search began
        pub time_to_fix_s:   Cell<i64>,  // seconds until fix was acquired; -1 = not yet
        pub prev_has_fix:    Cell<bool>, // last known fix state for transition detection

        // Unit preference
        pub use_mph: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for SpeedometerWindow {
        const NAME: &'static str = "SpeedometerWindow";
        type Type = super::SpeedometerWindow;
        type ParentType = adw::ApplicationWindow;

        fn class_init(klass: &mut Self::Class) {
            klass.bind_template();
        }

        fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
            obj.init_template();
        }
    }

    impl ObjectImpl for SpeedometerWindow {
        fn constructed(&self) {
            self.parent_constructed();

            let obj = self.obj();

            // Stateful action for speed unit (kmh / mph).
            let action_unit = gio::SimpleAction::new_stateful(
                "speed-unit",
                Some(glib::VariantTy::STRING),
                &"kmh".to_variant(),
            );
            let win_weak_u = obj.downgrade();
            action_unit.connect_activate(move |action, param| {
                if let Some(win) = win_weak_u.upgrade() {
                    let unit = param.and_then(|v| v.str()).unwrap_or("kmh");
                    action.set_state(&unit.to_variant());
                    win.imp().use_mph.set(unit == "mph");
                }
            });
            obj.add_action(&action_unit);

            // Start the search timer immediately on construction.
            self.search_start_us.set(glib::monotonic_time());
            self.time_to_fix_s.set(-1);

            // Tap on the canvas: coordinates row copies to clipboard,
            // trip row resets the trip meter.
            let gesture = gtk::GestureClick::new();
            let win_weak_g = obj.downgrade();
            gesture.connect_released(move |_, _, x, y| {
                let Some(win) = win_weak_g.upgrade() else { return };
                let imp = win.imp();
                let area = &imp.speedometer_area;
                let w = area.width() as f64;
                let h = area.height() as f64;
                if let Some(row) = info_row_at(w, h, x, y) {
                    match row {
                        InfoRow::Coordinates => {
                            let text = format!("{:.5}, {:.5}", imp.latitude.get(), imp.longitude.get());
                            area.clipboard().set_text(&text);
                            imp.toast_overlay.add_toast(adw::Toast::new("Coordinates copied"));
                        }
                        InfoRow::Trip => {
                            imp.trip_start_us.set(0);
                            imp.trip_dist_km.set(0.0);
                            imp.trip_max_kmh.set(0.0);
                            imp.trip_last_us.set(0);
                            imp.toast_overlay.add_toast(adw::Toast::new("Trip reset"));
                        }
                    }
                }
            });
            self.speedometer_area.add_controller(gesture);

            // Wire up the DrawingArea draw callback.
            let win_weak = obj.downgrade();
            self.speedometer_area.set_draw_func(move |_, cr, width, height| {
                if let Some(win) = win_weak.upgrade() {
                    let imp = win.imp();
                    // Compute elapsed seconds using the same "good fix" threshold.
                    let good_fix = imp.has_fix.get() && imp.accuracy.get() < 10.0;
                    let elapsed_s = if !good_fix {
                        (glib::monotonic_time() - imp.search_start_us.get()) / 1_000_000
                    } else {
                        imp.time_to_fix_s.get()
                    };
                    draw_speedometer(
                        imp.speed_displayed.get(),
                        imp.altitude.get(),
                        imp.accuracy.get(),
                        imp.has_fix.get(),
                        imp.latitude.get(),
                        imp.longitude.get(),
                        elapsed_s,
                        imp.use_mph.get(),
                        if imp.trip_start_us.get() != 0 {
                            (glib::monotonic_time() - imp.trip_start_us.get()) / 1_000_000
                        } else {
                            -1
                        },
                        imp.trip_dist_km.get(),
                        imp.trip_max_kmh.get(),
                        cr,
                        width,
                        height,
                    );
                }
            });

            // Create a glib channel so the GPS background thread can push
            // updates into the GTK main loop safely.
            let (sender, receiver) =
                async_channel::bounded::<crate::location::LocationData>(1);

            crate::location::start_location_watching(sender);

            let win_weak2 = obj.downgrade();
            glib::MainContext::default().spawn_local(async move {
                while let Ok(data) = receiver.recv().await {
                    if let Some(win) = win_weak2.upgrade() {
                        let imp = win.imp();
                        // "Good fix" means signal acquired AND accuracy within 10 m
                        // (same threshold that turns the dot green).
                        let good_fix = data.has_fix && data.accuracy_m < 10.0;
                        let prev = imp.prev_has_fix.get();
                        // Detect fix transitions.
                        if prev && !good_fix {
                            // Lost good fix — restart the search timer.
                            imp.search_start_us.set(glib::monotonic_time());
                            imp.time_to_fix_s.set(-1);
                        } else if !prev && good_fix {
                            // Acquired good fix — record how long it took.
                            let elapsed = (glib::monotonic_time() - imp.search_start_us.get()) / 1_000_000;
                            imp.time_to_fix_s.set(elapsed);
                        }
                        imp.prev_has_fix.set(good_fix);

                        // Trip meter: starts on first good fix.
                        if good_fix {
                            let now_us = glib::monotonic_time();
                            if imp.trip_start_us.get() == 0 {
                                imp.trip_start_us.set(now_us);
                                imp.trip_last_us.set(now_us);
                            }
                            let last = imp.trip_last_us.get();
                            imp.trip_last_us.set(now_us);
                            // µs → hours: 3600 s × 1e6 µs.
                            let dt_h = (now_us - last).max(0) as f64 / 3.6e9;
                            // Below 3 km/h GPS jitter reads as phantom motion,
                            // so count those samples as 0; also discard long
                            // gaps (signal loss) instead of integrating across.
                            let moving_speed = if data.speed_kmh >= 3.0 { data.speed_kmh } else { 0.0 };
                            if dt_h < 0.01 {
                                imp.trip_dist_km.set(imp.trip_dist_km.get() + moving_speed * dt_h);
                            }
                            if data.speed_kmh > imp.trip_max_kmh.get() {
                                imp.trip_max_kmh.set(data.speed_kmh);
                            }
                        }

                        set_speed_target(imp, data.speed_kmh);
                        imp.altitude.set(data.altitude_m);
                        imp.accuracy.set(data.accuracy_m);
                        imp.has_fix.set(data.has_fix);
                        imp.latitude.set(data.latitude);
                        imp.longitude.set(data.longitude);
                        // The ticker drives redraws; no queue_draw() needed here.
                    }
                }
            });

            // 60 fps ticker: advance the spring and redraw.
            let win_weak3 = obj.downgrade();
            glib::timeout_add_local(std::time::Duration::from_millis(16), move || {
                if let Some(win) = win_weak3.upgrade() {
                    let imp = win.imp();
                    // Spring-damped needle: acceleration = K·error − D·velocity.
                    // Slightly underdamped (ratio ≈ 0.75) so the needle swings in
                    // fast and settles with a barely-perceptible analogue overshoot.
                    const DT: f64 = 0.016;
                    let displayed = imp.speed_displayed.get();
                    let target    = imp.speed_target.get();
                    let vel       = imp.needle_velocity.get();
                    let accel     = SPRING_K * (target - displayed) - SPRING_D * vel;
                    let new_vel   = vel + accel * DT;
                    imp.needle_velocity.set(new_vel);
                    imp.speed_displayed.set((displayed + new_vel * DT).max(0.0));

                    imp.speedometer_area.queue_draw();
                    glib::ControlFlow::Continue
                } else {
                    glib::ControlFlow::Break
                }
            });
        }
    }

    impl WidgetImpl for SpeedometerWindow {}
    impl WindowImpl for SpeedometerWindow {}
    impl ApplicationWindowImpl for SpeedometerWindow {}
    impl AdwApplicationWindowImpl for SpeedometerWindow {}
}

glib::wrapper! {
    pub struct SpeedometerWindow(ObjectSubclass<imp::SpeedometerWindow>)
        @extends gtk::Widget, gtk::Window, gtk::ApplicationWindow, adw::ApplicationWindow,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Native,
            gtk::Root, gtk::ShortcutManager, gio::ActionGroup, gio::ActionMap;
}

impl SpeedometerWindow {
    pub fn new<P: IsA<gtk::Application>>(application: &P) -> Self {
        glib::Object::builder()
            .property("application", application)
            .build()
    }
}

// ── Speed animation helper ────────────────────────────────────────────────────

/// Update the needle animation target. The EMA ticker will smoothly
/// drive `speed_displayed` toward this value on every frame.
fn set_speed_target(imp: &imp::SpeedometerWindow, new_target: f64) {
    imp.speed_target.set(new_target);
}

// ── Tap targets ──────────────────────────────────────────────────────────────

/// Rows in the info panel that react to taps.
enum InfoRow {
    Coordinates,
    Trip,
}

/// Scale text to window width rather than dial size. On wide-but-short
/// landscape windows the dial is capped by height, which would shrink the
/// text below readability even though there's plenty of horizontal room.
fn text_scale(size: f64, w: f64) -> f64 {
    size.max(w * 0.45)
}

/// Map a tap position to an info row. Mirrors the layout math of
/// draw_portrait/draw_landscape; returns None outside both rows.
fn info_row_at(w: f64, h: f64, _x: f64, y: f64) -> Option<InfoRow> {
    let (top, row_gap) = if w > h {
        let size = (w / 2.0 * 0.90).min(h * 0.90);
        (h * 0.40, text_scale(size, w) * 0.075)
    } else {
        let top_margin = h * 0.12;
        let bot_margin = h * 0.26;
        let usable_h   = h - top_margin - bot_margin;
        let size = w.min(usable_h / 0.84);
        let cy = top_margin + usable_h / 2.0;
        let panel_top = cy + size * 0.42 + size * 0.038 * 1.2 + size * 0.06;
        let band_center_y = (panel_top + h) / 2.0;
        (band_center_y - text_scale(size, w) * 0.075 * 2.5, text_scale(size, w) * 0.075)
    };

    // Coordinates occupy rows 1–2, trip rows 3–4. Half a row of slack on top.
    let rel = y - (top + row_gap * 0.5);
    if rel < 0.0 {
        return None;
    }
    match (rel / row_gap) as u32 {
        0 | 1 => Some(InfoRow::Coordinates),
        2 | 3 => Some(InfoRow::Trip),
        _ => None,
    }
}

// ── Cairo drawing ─────────────────────────────────────────────────────────────

/// Top-level draw function called on every frame.
/// Dispatches to portrait or landscape layout based on aspect ratio.
fn draw_speedometer(
    speed: f64,
    altitude: f64,
    accuracy: f64,
    has_fix: bool,
    latitude: f64,
    longitude: f64,
    elapsed_s: i64,
    use_mph: bool,
    trip_s: i64,
    trip_km: f64,
    trip_max: f64,
    cr: &gtk::cairo::Context,
    width: i32,
    height: i32,
) {
    let w = width as f64;
    let h = height as f64;

    cr.set_source_rgb(0.10, 0.10, 0.12);
    cr.paint().ok();

    if w > h {
        draw_landscape(speed, altitude, accuracy, has_fix, latitude, longitude, elapsed_s, use_mph, trip_s, trip_km, trip_max, cr, w, h);
    } else {
        draw_portrait(speed, altitude, accuracy, has_fix, latitude, longitude, elapsed_s, use_mph, trip_s, trip_km, trip_max, cr, w, h);
    }
}

/// Portrait layout: GPS indicator above the dial, info panel below.
#[allow(clippy::too_many_arguments)]
fn draw_portrait(
    speed: f64,
    altitude: f64,
    accuracy: f64,
    has_fix: bool,
    latitude: f64,
    longitude: f64,
    elapsed_s: i64,
    use_mph: bool,
    trip_s: i64,
    trip_km: f64,
    trip_max: f64,
    cr: &gtk::cairo::Context,
    w: f64,
    h: f64,
) {
    // top_margin covers the GPS block (dot + up to three text lines);
    // bot_margin hosts the info rows + two trip rows.
    let top_margin = h * 0.12;
    let bot_margin = h * 0.26;
    let usable_h   = h - top_margin - bot_margin;

    // size drives every dial dimension; cap it so the dial never overflows
    // into either margin, regardless of how wide the window gets.
    let size = w.min(usable_h / 0.84);   // 0.84 ≈ dial diameter / size

    let cx = w / 2.0;
    // Centre the dial in the usable vertical band.
    let cy = top_margin + usable_h / 2.0;

    draw_dial(speed, has_fix, use_mph, cr, cx, cy, size);

    // GPS status indicator sits in the top margin band, anchored to top_margin
    // so it scales correctly instead of being fixed at h*0.05.
    let dot_cy = top_margin * 0.38;
    draw_gps_status(accuracy, has_fix, elapsed_s, cr, cx, dot_cy, text_scale(size, w));

    // Info panel starts just below the dial background circle.
    let r           = size * 0.42;
    let track_width = size * 0.038;
    let panel_top = cy + r + track_width * 1.2 + size * 0.06;
    let row_gap   = text_scale(size, w) * 0.075;

    let band_center_y = (panel_top + h) / 2.0;

    // Info labels fill the bottom band (3 info rows + 2 trip rows).
    let text_top = band_center_y - row_gap * 2.5;
    draw_info_labels(altitude, latitude, longitude, has_fix, accuracy, use_mph, trip_s, trip_km, trip_max, cr, cx, text_top, row_gap, text_scale(size, w));
}

/// Landscape layout: dial on the left half, GPS / altitude / coordinates on the right.
#[allow(clippy::too_many_arguments)]
fn draw_landscape(
    speed: f64,
    altitude: f64,
    accuracy: f64,
    has_fix: bool,
    latitude: f64,
    longitude: f64,
    elapsed_s: i64,
    use_mph: bool,
    trip_s: i64,
    trip_km: f64,
    trip_max: f64,
    cr: &gtk::cairo::Context,
    w: f64,
    h: f64,
) {
    let half_w = w / 2.0;

    // Dial fills the left half, vertically centred.
    let cx_dial = half_w / 2.0;
    let cy_dial = h / 2.0;
    let size = (half_w * 0.90).min(h * 0.90);

    draw_dial(speed, has_fix, use_mph, cr, cx_dial, cy_dial, size);

    // Subtle vertical divider between the two halves.
    cr.set_source_rgba(0.25, 0.25, 0.28, 0.5);
    cr.set_line_width(1.0);
    cr.move_to(half_w, h * 0.08);
    cr.line_to(half_w, h * 0.92);
    cr.stroke().ok();

    // Info column centred in the right half.
    let cx_info = half_w + half_w / 2.0;
    let dot_cy  = h * 0.15;
    let ts = text_scale(size, w);
    draw_gps_status(accuracy, has_fix, elapsed_s, cr, cx_info, dot_cy, ts);

    let row_gap  = ts * 0.075;
    let info_top = h * 0.40;
    draw_info_labels(altitude, latitude, longitude, has_fix, accuracy, use_mph, trip_s, trip_km, trip_max, cr, cx_info, info_top, row_gap, ts);
}

// ── Shared drawing helpers ────────────────────────────────────────────────────

/// Draws the full speedometer dial (arc, ticks, needle, digital readout)
/// centred at (cx, cy) with the given size parameter.
fn draw_dial(
    speed: f64,
    has_fix: bool,
    use_mph: bool,
    cr: &gtk::cairo::Context,
    cx: f64,
    cy: f64,
    size: f64,
) {
    let r           = size * 0.42;
    let track_width = size * 0.038;

    // Unit-specific scale: km/h uses 0–200, mph uses 0–120.
    let (max_speed, display_speed, tick_majors, tick_minor_step, unit_label): (f64, f64, &[u32], u32, &str) =
        if use_mph {
            (120.0, speed * 0.621_371, &[0, 20, 40, 60, 80, 100, 120], 10, "mph")
        } else {
            (200.0, speed, &[0, 40, 80, 120, 160, 200], 10, "km/h")
        };

    let speed_clamped = display_speed.clamp(0.0, max_speed);
    let needle_rad = (START_DEG + (speed_clamped / max_speed) * SWEEP_DEG).to_radians();
    let start_rad  = START_DEG.to_radians();
    let end_rad    = (START_DEG + SWEEP_DEG).to_radians();

    // ── Dial background circle ─────────────────────────────────────────────
    cr.arc(cx, cy, r + track_width * 1.2, 0.0, 2.0 * PI);
    cr.set_source_rgb(0.07, 0.07, 0.09);
    cr.fill().ok();

    // ── Gray track (full 240° sweep) ───────────────────────────────────────
    cr.set_source_rgba(0.28, 0.28, 0.30, 0.7);
    cr.set_line_width(track_width);
    cr.arc(cx, cy, r, start_rad, end_rad);
    cr.stroke().ok();

    // ── Coloured speed arc (green → yellow → red) ─────────────────────────
    if speed_clamped > 0.1 {
        let ratio = speed_clamped / max_speed;
        let (red, green) = if ratio <= 0.5 {
            (ratio * 2.0, 1.0)
        } else {
            (1.0, 1.0 - (ratio - 0.5) * 2.0)
        };
        cr.set_source_rgba(red, green, 0.0, 0.9);
        cr.set_line_width(track_width);
        cr.arc(cx, cy, r, start_rad, needle_rad);
        cr.stroke().ok();
    }

    // ── Tick marks ────────────────────────────────────────────────────────
    cr.set_line_cap(gtk::cairo::LineCap::Round);
    let r_major_inner = r - size * 0.065;
    let r_minor_inner = r - size * 0.038;
    let r_label       = r - size * 0.14;

    // Minor ticks at every tick_minor_step across the full scale.
    let tick_count = (max_speed / tick_minor_step as f64) as u32;
    for i in 0..=tick_count {
        let v = i * tick_minor_step;
        let t_rad  = (START_DEG + (v as f64 / max_speed) * SWEEP_DEG).to_radians();
        let cos_t  = t_rad.cos();
        let sin_t  = t_rad.sin();
        let is_major = tick_majors.contains(&v);
        let r_inner  = if is_major { r_major_inner } else { r_minor_inner };

        cr.set_source_rgb(0.80, 0.80, 0.82);
        cr.set_line_width(if is_major { size * 0.013 } else { size * 0.007 });
        cr.move_to(cx + r_inner * cos_t, cy + r_inner * sin_t);
        cr.line_to(cx + r       * cos_t, cy + r       * sin_t);
        cr.stroke().ok();
    }

    // ── Speed labels at major tick positions ──────────────────────────────
    cr.set_source_rgb(0.88, 0.88, 0.90);
    cr.set_font_size(size * 0.055);
    cr.select_font_face("Sans", gtk::cairo::FontSlant::Normal, gtk::cairo::FontWeight::Normal);

    for &v in tick_majors {
        let t_rad = (START_DEG + (v as f64 / max_speed) * SWEEP_DEG).to_radians();
        let lx = cx + r_label * t_rad.cos();
        let ly = cy + r_label * t_rad.sin();
        let label = v.to_string();
        if let Ok(ext) = cr.text_extents(&label) {
            cr.move_to(lx - ext.width() / 2.0 - ext.x_bearing(), ly + ext.height() / 2.0);
            cr.show_text(&label).ok();
        }
    }

    // ── Needle ────────────────────────────────────────────────────────────
    let needle_cos = needle_rad.cos();
    let needle_sin = needle_rad.sin();

    // Shadow for depth.
    cr.set_source_rgba(0.0, 0.0, 0.0, 0.4);
    cr.set_line_width(size * 0.018);
    cr.set_line_cap(gtk::cairo::LineCap::Round);
    cr.move_to(cx - r * 0.18 * needle_cos + 2.0, cy - r * 0.18 * needle_sin + 2.0);
    cr.line_to(cx + r * 0.88 * needle_cos + 2.0, cy + r * 0.88 * needle_sin + 2.0);
    cr.stroke().ok();

    let (nr, ng, nb) = if has_fix { (0.92, 0.22, 0.22) } else { (0.55, 0.55, 0.55) };
    cr.set_source_rgb(nr, ng, nb);
    cr.set_line_width(size * 0.014);
    cr.move_to(cx - r * 0.18 * needle_cos, cy - r * 0.18 * needle_sin);
    cr.line_to(cx + r * 0.88 * needle_cos, cy + r * 0.88 * needle_sin);
    cr.stroke().ok();

    // Centre hub.
    cr.arc(cx, cy, size * 0.028, 0.0, 2.0 * PI);
    cr.set_source_rgb(0.75, 0.75, 0.77);
    cr.fill().ok();
    cr.arc(cx, cy, size * 0.012, 0.0, 2.0 * PI);
    cr.set_source_rgb(0.30, 0.30, 0.32);
    cr.fill().ok();

    // ── Digital speed readout (inside the dial, below centre) ─────────────
    // Show true speed even when needle is pinned at max.
    let speed_str = if has_fix { format!("{:.0}", display_speed.max(0.0)) } else { "--".to_string() };
    cr.set_source_rgb(1.0, 1.0, 1.0);
    cr.set_font_size(size * 0.16);
    cr.select_font_face("Sans", gtk::cairo::FontSlant::Normal, gtk::cairo::FontWeight::Bold);
    let speed_y = cy + size * 0.22;
    if let Ok(ext) = cr.text_extents(&speed_str) {
        cr.move_to(cx - ext.width() / 2.0 - ext.x_bearing(), speed_y);
        cr.show_text(&speed_str).ok();
    }

    // Unit label just below the number.
    cr.set_source_rgb(0.55, 0.57, 0.60);
    cr.set_font_size(size * 0.055);
    cr.select_font_face("Sans", gtk::cairo::FontSlant::Normal, gtk::cairo::FontWeight::Normal);
    if let Ok(ext) = cr.text_extents(unit_label) {
        cr.move_to(cx - ext.width() / 2.0 - ext.x_bearing(), speed_y + size * 0.075);
        cr.show_text(unit_label).ok();
    }
}

/// Draws the GPS status dot, accuracy label, and optional hint text,
/// centred horizontally at dot_cx with the dot's centre at dot_cy.
fn draw_gps_status(
    accuracy: f64,
    has_fix: bool,
    elapsed_s: i64,
    cr: &gtk::cairo::Context,
    dot_cx: f64,
    dot_cy: f64,
    size: f64,
) {
    let dot_r    = size * 0.022;
    let line_gap = size * 0.052;

    cr.arc(dot_cx, dot_cy, dot_r, 0.0, 2.0 * PI);
    if !has_fix {
        cr.set_source_rgb(0.90, 0.20, 0.20);
    } else if accuracy < 10.0 {
        cr.set_source_rgb(0.18, 0.85, 0.30);
    } else {
        cr.set_source_rgb(0.95, 0.78, 0.10);
    }
    cr.fill().ok();

    cr.set_source_rgb(0.55, 0.57, 0.60);
    cr.set_font_size(size * 0.042);
    cr.select_font_face("Sans", gtk::cairo::FontSlant::Normal, gtk::cairo::FontWeight::Normal);
    let gps_label = if has_fix {
        if accuracy >= 1000.0 {
            format!("±{:.1} km", accuracy / 1000.0)
        } else {
            format!("±{:.0} m", accuracy)
        }
    } else {
        "No signal".to_string()
    };
    let label_y = dot_cy + dot_r + line_gap;
    if let Ok(ext) = cr.text_extents(&gps_label) {
        cr.move_to(dot_cx - ext.width() / 2.0 - ext.x_bearing(), label_y);
        cr.show_text(&gps_label).ok();
    }

    let hint: Option<&str> = if !has_fix {
        Some("Is GPS enabled?")
    } else if accuracy >= 10.0 {
        Some("Speed cannot be determined at this accuracy")
    } else {
        None
    };
    if let Some(hint_str) = hint {
        cr.set_font_size(size * 0.034);
        cr.set_source_rgb(0.45, 0.47, 0.50);
        if let Ok(ext) = cr.text_extents(hint_str) {
            cr.move_to(dot_cx - ext.width() / 2.0 - ext.x_bearing(), label_y + line_gap);
            cr.show_text(hint_str).ok();
        }
    }

    // Time-to-fix line: counts up while searching, freezes when fix is acquired.
    let timer_str = if !has_fix {
        format!("Searching… {}s", elapsed_s)
    } else if elapsed_s >= 0 {
        format!("Fixed in {}s", elapsed_s)
    } else {
        return;
    };
    let timer_y = label_y + line_gap * (if hint.is_some() { 2.0 } else { 1.0 });
    cr.set_font_size(size * 0.034);
    cr.set_source_rgb(0.38, 0.40, 0.44);
    if let Ok(ext) = cr.text_extents(&timer_str) {
        cr.move_to(dot_cx - ext.width() / 2.0 - ext.x_bearing(), timer_y);
        cr.show_text(&timer_str).ok();
    }
}

/// Draws the altitude and coordinate rows, starting at panel_top,
/// horizontally centred at cx.  No-ops when has_fix is false.
#[allow(clippy::too_many_arguments)]
fn draw_info_labels(
    altitude: f64,
    latitude: f64,
    longitude: f64,
    has_fix: bool,
    accuracy: f64,
    use_mph: bool,
    trip_s: i64,
    trip_km: f64,
    trip_max: f64,
    cr: &gtk::cairo::Context,
    cx: f64,
    panel_top: f64,
    row_gap: f64,
    size: f64,
) {
    // Hide until the fix is actually good — otherwise the rows sit on stale
    // data and collide with the 3-line "searching" GPS status block.
    if !has_fix || accuracy >= 10.0 {
        return;
    }

    cr.select_font_face("Sans", gtk::cairo::FontSlant::Normal, gtk::cairo::FontWeight::Normal);

    // ── Altitude ──────────────────────────────────────────────────────────
    let alt_str = format!("Altitude: {:.0} m", altitude);
    cr.set_font_size(size * 0.052);
    cr.set_source_rgb(0.62, 0.64, 0.68);
    if let Ok(ext) = cr.text_extents(&alt_str) {
        cr.move_to(cx - ext.width() / 2.0 - ext.x_bearing(), panel_top);
        cr.show_text(&alt_str).ok();
    }

    // ── Latitude ──────────────────────────────────────────────────────────
    let lat_hem = if latitude >= 0.0 { "N" } else { "S" };
    let lat_str = format!("Lat: {:.5}° {}", latitude.abs(), lat_hem);
    cr.set_font_size(size * 0.046);
    cr.set_source_rgb(0.50, 0.52, 0.56);
    if let Ok(ext) = cr.text_extents(&lat_str) {
        cr.move_to(cx - ext.width() / 2.0 - ext.x_bearing(), panel_top + row_gap);
        cr.show_text(&lat_str).ok();
    }

    // ── Longitude ─────────────────────────────────────────────────────────
    let lon_hem = if longitude >= 0.0 { "E" } else { "W" };
    let lon_str = format!("Lon: {:.5}° {}", longitude.abs(), lon_hem);
    cr.set_font_size(size * 0.046);
    cr.set_source_rgb(0.50, 0.52, 0.56);
    if let Ok(ext) = cr.text_extents(&lon_str) {
        cr.move_to(cx - ext.width() / 2.0 - ext.x_bearing(), panel_top + row_gap * 2.0);
        cr.show_text(&lon_str).ok();
    }

    // ── Trip (tap to reset) — two rows so long values can't clip ────────
    if trip_s >= 0 {
        let (dist, avg, max, unit) = if use_mph {
            let d = trip_km * 0.621_371;
            let a = if trip_s > 0 { d / (trip_s as f64 / 3600.0) } else { 0.0 };
            (d, a, trip_max * 0.621_371, "mph")
        } else {
            let a = if trip_s > 0 { trip_km / (trip_s as f64 / 3600.0) } else { 0.0 };
            (trip_km, a, trip_max, "km/h")
        };
        let row1 = format!(
            "Trip {:02}:{:02}:{:02}   {:.1} {}",
            trip_s / 3600, (trip_s % 3600) / 60, trip_s % 60,
            dist, if use_mph { "mi" } else { "km" },
        );
        let row2 = format!("Ø {:.0}   max {:.0} {}", avg, max, unit);
        cr.set_font_size(size * 0.046);
        for (i, row) in [&row1, &row2].iter().enumerate() {
            cr.set_source_rgb(0.50, 0.52, 0.56);
            if let Ok(ext) = cr.text_extents(*row) {
                let ty = panel_top + row_gap * (3.0 + i as f64);
                let tx = cx - ext.width() / 2.0 - ext.x_bearing();
                cr.move_to(tx, ty);
                cr.show_text(row).ok();
                // Reset affordance after the second row.
                if i == 1 {
                    cr.set_source_rgb(0.42, 0.44, 0.48);
                    cr.move_to(tx + ext.x_bearing() + ext.width() + row_gap * 0.4, ty);
                    cr.show_text("↺").ok();
                }            }
        }
    }
}

