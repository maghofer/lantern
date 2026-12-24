//! Where the panels go: a narrow rail of buttons at the right edge, the dock beside it (scopes and
//! markers, stacked when both are open), and one panel at a time over the picture's edge (check,
//! info, playlist, disc). Those are out of the way while playing unless pinned, and back on pause.
//! The scopes can also have a window of their own.
//!
//! This module decides what shows and draws the rail; `app.rs` draws the panels themselves.

use egui::{Align2, Color32, FontId, Painter, Pos2, Rect, Response, Sense, Stroke, StrokeKind, Ui, pos2, vec2};

use crate::theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Panel {
    Scopes,
    Markers,
    Check,
    Info,
    Playlist,
    Disc,
}

impl Panel {
    /// As on the rail, top to bottom.
    pub const ALL: [Panel; 6] = [Panel::Scopes, Panel::Markers, Panel::Check, Panel::Info, Panel::Playlist, Panel::Disc];
    /// Those drawn over the picture, one at a time.
    pub const OVER: [Panel; 4] = [Panel::Check, Panel::Info, Panel::Playlist, Panel::Disc];

    pub fn name(self) -> &'static str {
        match self {
            Panel::Scopes => "Scopes",
            Panel::Markers => "Markers",
            Panel::Check => "Check",
            Panel::Info => "Info",
            Panel::Playlist => "Playlist",
            Panel::Disc => "Disc",
        }
    }

    pub fn is_over(self) -> bool {
        Self::OVER.contains(&self)
    }
}

/// The rail's width.
pub const RAIL: f32 = 58.0;

#[derive(Default)]
pub struct Dock {
    /// The panel over the picture stays while playing.
    pub pinned: bool,
    /// The scopes have a window of their own.
    pub scopes_undocked: bool,
    /// That window: outer position and inner size, in points (`None`: not placed yet).
    pub scopes_window: Option<[f32; 4]>,
    /// Bars and panels are hidden, the picture alone is left. Not remembered between runs.
    pub hidden: bool,
    /// Which panel is over the picture.
    over: Option<Panel>,
    /// It was asked for while playing: it shows until playback starts again.
    peek: bool,
    was_playing: bool,
}

impl Dock {
    /// Once per UI pass, with what is open now ([`Panel::OVER`]'s order; anything in the app may
    /// open a panel): at most one stays, the one opened last. Returns what stays open.
    pub fn settle(&mut self, open: [bool; 4], playing: bool) -> [bool; 4] {
        if playing && !self.was_playing {
            self.peek = false;
        }
        self.was_playing = playing;
        let of = |p: Panel| Panel::OVER.iter().position(|o| *o == p).is_some_and(|i| open[i]);
        let newly = Panel::OVER.into_iter().find(|p| of(*p) && self.over != Some(*p));
        let next = newly.or(self.over.filter(|p| of(*p)));
        if next != self.over {
            self.over = next;
            // Opened by something other than its button (a disc opening): not over a running picture.
            self.peek = false;
        }
        Panel::OVER.map(|p| next == Some(p))
    }

    /// The panel over the picture, if one shows now.
    pub fn over(&self, playing: bool) -> Option<Panel> {
        self.over.filter(|_| !self.hidden && (!playing || self.pinned || self.peek))
    }

    /// The button or key of `panel`, which is `open` or not: whether it is open afterwards. One
    /// that playback has put away comes back instead of closing.
    pub fn toggle(&mut self, panel: Panel, open: bool, playing: bool) -> bool {
        let away = self.hidden || (panel.is_over() && playing && self.over(playing) != Some(panel));
        let show = !open || away;
        // Asked for by name: the bars and panels come back with it.
        if show && !(panel == Panel::Scopes && self.scopes_undocked) {
            self.hidden = false;
        }
        if panel.is_over() && show {
            self.over = Some(panel);
            self.peek = true;
        }
        show
    }
}

/// One button of the rail: an icon over its name. `lit`: open and showing; `open` alone: put away
/// while playing. `badge`: a number (or "…") at the corner.
pub fn rail_button(ui: &mut Ui, panel: Panel, open: bool, lit: bool, badge: Option<&str>) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 46.0), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, open, panel.name()));
    let v = ui.visuals();
    let color = if lit {
        v.selection.stroke.color
    } else if open {
        v.selection.stroke.color.gamma_multiply(0.6)
    } else {
        ui.style().interact(&resp).fg_stroke.color
    };
    let p = ui.painter();
    if lit {
        p.rect(rect, 3.0, v.selection.bg_fill, Stroke::NONE, StrokeKind::Inside);
        p.rect_filled(Rect::from_min_max(rect.min, pos2(rect.min.x + 2.0, rect.max.y)), 0.0, color);
    } else if resp.hovered() {
        p.rect_filled(rect, 3.0, v.widgets.inactive.weak_bg_fill);
    }
    let c = pos2(rect.center().x, rect.min.y + 16.0);
    icon(p, panel, c, color);
    p.text(pos2(rect.center().x, rect.max.y - 5.0), Align2::CENTER_BOTTOM, panel.name(), FontId::proportional(11.0), color);
    if let Some(b) = badge {
        let g = p.layout_no_wrap(b.to_string(), FontId::proportional(10.0), Color32::BLACK);
        let w = (g.size().x + 6.0).max(14.0);
        let pill = Rect::from_center_size(c + vec2(13.0, -7.0), vec2(w, 13.0));
        p.rect_filled(pill, 6.5, theme::WARN_TEXT);
        p.galley(pill.center() - g.size() * 0.5, g, Color32::BLACK);
    }
    resp
}

/// The rail's icons, about 18 points wide around `c`.
fn icon(p: &Painter, panel: Panel, c: Pos2, color: Color32) {
    let s = Stroke::new(1.4, color);
    let at = |x: f32, y: f32| c + vec2(x, y);
    let line = |a: Pos2, b: Pos2| {
        p.line_segment([a, b], s);
    };
    match panel {
        Panel::Scopes => {
            line(at(-9.0, 7.0), at(9.0, 7.0));
            let pts = [(-8.0, 5.0), (-5.0, 2.0), (-2.5, -6.0), (0.5, 0.0), (3.0, -3.5), (5.5, 3.0), (8.0, 5.0)];
            p.add(egui::Shape::line(pts.iter().map(|(x, y)| at(*x, *y)).collect(), s));
        }
        Panel::Markers => {
            let pts = vec![at(-5.0, -7.0), at(5.0, -7.0), at(5.0, 1.5), at(0.0, 7.0), at(-5.0, 1.5)];
            p.add(egui::Shape::closed_line(pts, s));
        }
        Panel::Check => {
            p.rect_stroke(Rect::from_center_size(c, vec2(15.0, 15.0)), 2.5, s, StrokeKind::Middle);
            p.add(egui::Shape::line(vec![at(-3.8, 0.2), at(-1.0, 3.0), at(4.0, -3.2)], s));
        }
        Panel::Info => {
            p.circle_stroke(c, 7.5, s);
            line(at(0.0, -0.8), at(0.0, 4.0));
            p.circle_filled(at(0.0, -3.6), 1.1, color);
        }
        Panel::Playlist => {
            for y in [-5.0, 0.0, 5.0] {
                p.circle_filled(at(-7.0, y), 1.3, color);
                line(at(-3.5, y), at(8.0, y));
            }
        }
        Panel::Disc => {
            p.circle_stroke(c, 7.5, s);
            p.circle_stroke(c, 2.2, s);
        }
    }
}

/// A place for the scopes' window that is on a screen: `None` when its title bar would be out of
/// reach (a monitor that is gone). `ppp`: pixels per point.
pub fn reachable(w: Option<[f32; 4]>, ppp: f32) -> Option<[f32; 4]> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint};
    let [x, y, width, height] = w?;
    if ![x, y, width, height].iter().all(|v| v.is_finite()) || width < 100.0 || height < 100.0 {
        return None;
    }
    let bar = POINT { x: ((x + width * 0.5) * ppp) as i32, y: ((y + 12.0) * ppp) as i32 };
    // SAFETY: plain values in, a handle (only compared with null) out.
    (!unsafe { MonitorFromPoint(bar, MONITOR_DEFAULTTONULL) }.is_null()).then_some([x, y, width, height])
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHECK: [bool; 4] = [true, false, false, false];
    const INFO: [bool; 4] = [false, true, false, false];
    const NONE: [bool; 4] = [false; 4];

    #[test]
    fn one_panel_over_the_picture_the_one_opened_last() {
        let mut d = Dock::default();
        assert_eq!(d.settle(CHECK, false), CHECK);
        // Info opened as well: it takes the place of the check.
        assert_eq!(d.settle([true, true, false, false], false), INFO);
        assert_eq!(d.over(false), Some(Panel::Info));
        assert_eq!(d.settle(NONE, false), NONE);
        assert_eq!(d.over(false), None);
        // Several open in an older layout: one stays.
        assert_eq!(d.settle([true; 4], false), CHECK);
    }

    #[test]
    fn out_of_the_way_while_playing_and_back_on_pause() {
        let mut d = Dock::default();
        d.settle(INFO, false);
        d.settle(INFO, true);
        assert_eq!(d.over(true), None);
        d.settle(INFO, false);
        assert_eq!(d.over(false), Some(Panel::Info));
        d.pinned = true;
        d.settle(INFO, true);
        assert_eq!(d.over(true), Some(Panel::Info));
    }

    #[test]
    fn its_button_brings_it_back_while_playing() {
        let mut d = Dock::default();
        d.settle(INFO, false);
        d.settle(INFO, true);
        assert!(d.toggle(Panel::Info, true, true), "put away: shown, not closed");
        assert_eq!((d.settle(INFO, true), d.over(true)), (INFO, Some(Panel::Info)));
        assert!(!d.toggle(Panel::Info, true, true), "showing: closed");
        // Playback started anew puts it away again.
        d.settle(INFO, false);
        d.settle(INFO, true);
        assert_eq!(d.over(true), None);
        // Opened by something else while playing (a disc): waits for the pause.
        assert_eq!(d.settle([false, false, false, true], true), [false, false, false, true]);
        assert_eq!((d.over(true), d.over(false)), (None, Some(Panel::Disc)));
    }

    #[test]
    fn a_panel_asked_for_brings_the_hidden_bars_back() {
        let mut d = Dock { hidden: true, ..Dock::default() };
        assert!(d.toggle(Panel::Markers, true, false), "open but hidden: shown");
        assert!(!d.hidden);
        // The scopes' own window has nothing to do with the bars.
        let mut d = Dock { hidden: true, scopes_undocked: true, ..Dock::default() };
        assert!(d.toggle(Panel::Scopes, false, false) && d.hidden);
    }

    #[test]
    fn a_window_place_that_makes_no_sense_is_dropped() {
        assert_eq!(reachable(None, 1.0), None);
        assert_eq!(reachable(Some([0.0, 0.0, 10.0, 10.0]), 1.0), None);
        assert_eq!(reachable(Some([f32::NAN, 0.0, 400.0, 600.0]), 1.0), None);
        assert_eq!(reachable(Some([1e6, 1e6, 400.0, 600.0]), 1.0), None);
    }
}
