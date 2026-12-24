//! The playlist panel: a header (view, Add, Clear), the list (only the rows in sight are laid
//! out, so thousands of items cost nothing) and the total running time at the bottom.

use egui::{Align2, Color32, FontId, RichText, Sense, Stroke, Ui, pos2, vec2};

use crate::playlist::{Item, Kind, Len, Playlist, Row, Summary, View, fmt_duration};
use crate::theme;

const ROW_H: f32 = 22.0;
const FOOTER_H: f32 = 30.0;
/// The bar at the left of the A item.
const A_BAR: f32 = 3.0;

/// What the panel asks the app to do.
pub enum PanelAction {
    /// Open as A (at its remembered frame).
    Open(Item),
    /// Compare A with it (open as B; Alt+click).
    OpenB(Item),
    /// Show the Add dialog.
    Add,
}

impl Playlist {
    /// The panel. `b_open`: B is open (A and B are tagged then).
    pub fn panel(&mut self, ui: &mut Ui, b_open: bool, hint: &str) -> Option<PanelAction> {
        let mut act = None;
        self.build_rows();
        let panel_rect = ui.max_rect();
        // A click anywhere else takes the keys away from the list.
        if ui.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !panel_rect.contains(p))) {
            self.focused = false;
        }

        ui.horizontal(|ui| {
            let grouped = self.view == View::Grouped;
            if ui.selectable_label(grouped, "Folders").on_hover_text("Group the items by the folder they are in").clicked() {
                self.view = View::Grouped;
            }
            if ui.selectable_label(!grouped, "List").on_hover_text("One flat list").clicked() {
                self.view = View::Flat;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.confirm_clear {
                    if ui.button("Cancel").clicked() {
                        self.confirm_clear = false;
                    }
                    if ui.button(RichText::new("Clear all").color(theme::WARN_TEXT)).clicked() {
                        self.clear();
                        self.confirm_clear = false;
                    }
                } else {
                    let clear = ui.add_enabled(!self.items().is_empty(), egui::Button::new("Clear"));
                    if clear.on_hover_text("Take every item out of the playlist (the files stay)").clicked() {
                        self.confirm_clear = true;
                    }
                    if ui.button("+ Add").on_hover_text("Add files or a folder (every movie and sequence in it and its subfolders); dropping them here does the same").clicked() {
                        act = Some(PanelAction::Add);
                    }
                }
            });
        });
        if self.scanning() {
            let p = &self.progress;
            let (folders, found) = (p.folders.load(std::sync::atomic::Ordering::Relaxed), p.found.load(std::sync::atomic::Ordering::Relaxed));
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new(format!("Adding … {folders} folders, {found} found")).weak());
                if ui.small_button("Stop").on_hover_text("Stop looking through folders (what was found stays)").clicked() {
                    self.stop_scans();
                }
            });
        }
        ui.separator();

        let footer_h = FOOTER_H + if self.selected.len() > 1 { 22.0 } else { 0.0 };
        let list_h = (ui.available_height() - footer_h).max(ROW_H);
        if self.is_loading() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Loading the playlist …").weak());
            });
        } else if self.items().is_empty() && !self.scanning() {
            ui.add_space(8.0);
            ui.label(RichText::new("Drop files or folders here. A folder adds every movie and sequence in it and in its subfolders.").weak());
            ui.add_space(4.0);
            ui.label(RichText::new(format!("Double-click an item to open it; Ctrl and Shift select several; Alt+click compares A with it. {hint}")).weak().small());
        }
        let mut area = egui::ScrollArea::vertical().auto_shrink([false, false]).max_height(list_h);
        if std::mem::take(&mut self.scroll_to_a)
            && let Some(r) = self.a_row()
        {
            let offset = self.list_offset;
            let y = r as f32 * ROW_H;
            if y < offset || y + ROW_H > offset + list_h {
                area = area.vertical_scroll_offset((y - list_h / 2.0).max(0.0));
            }
        }
        let rows = self.rows.clone();
        let out = area.show_rows(ui, ROW_H, rows.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for row in &rows[range] {
                match *row {
                    Row::Group(g) => self.group_row(ui, g),
                    Row::Item(i) => {
                        if let Some(a) = self.item_row(ui, i, b_open) {
                            act = Some(a);
                        }
                    }
                }
            }
        });
        self.list_offset = out.state.clamped_offset().y;

        let selected = (self.selected.len() > 1).then(|| self.selection_summary());
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            ui.add_space(4.0);
            footer(ui, &self.total, selected.as_ref());
            ui.separator();
        });

        if self.drop_hover {
            let p = ui.painter();
            p.rect_filled(panel_rect.shrink(2.0), 4.0, theme::OVERLAY_SHADE);
            p.rect_stroke(panel_rect.shrink(3.0), 4.0, Stroke::new(1.5, theme::ACCENT_GOLD), egui::StrokeKind::Inside);
            p.text(panel_rect.center(), Align2::CENTER_CENTER, "Drop to add to the playlist", FontId::proportional(15.0), theme::TEXT_STRONG);
        }
        act
    }

    fn group_row(&mut self, ui: &mut Ui, g: usize) {
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
        let group = &self.groups[g];
        let folder = group.folder.clone();
        let collapsed = self.collapsed.contains(&folder);
        let p = ui.painter_at(rect);
        if resp.hovered() {
            p.rect_filled(rect, 2.0, ui.visuals().widgets.hovered.weak_bg_fill);
        }
        let c = pos2(rect.left() + 9.0, rect.center().y);
        let col = theme::TEXT_SUBTLE;
        // A painted triangle: right when folded, down when open.
        let tri = if collapsed {
            vec![pos2(c.x - 2.5, c.y - 4.0), pos2(c.x + 3.0, c.y), pos2(c.x - 2.5, c.y + 4.0)]
        } else {
            vec![pos2(c.x - 4.0, c.y - 2.5), pos2(c.x + 4.0, c.y - 2.5), pos2(c.x, c.y + 3.0)]
        };
        p.add(egui::Shape::convex_polygon(tri, col, Stroke::NONE));
        let right = summary_text(&group.summary);
        let mono = FontId::monospace(11.5);
        let right_w = p.layout_no_wrap(right.clone(), mono.clone(), col).size().x;
        p.text(pos2(rect.right() - 6.0, rect.center().y), Align2::RIGHT_CENTER, right, mono, theme::TEXT_WEAK);
        let name = folder_label(&folder);
        let mut job = egui::text::LayoutJob::simple_singleline(name, FontId::proportional(13.0), theme::TEXT_STRONG);
        job.wrap = egui::text::TextWrapping::truncate_at_width((rect.width() - 30.0 - right_w - 12.0).max(20.0));
        let galley = p.layout_job(job);
        p.galley(pos2(rect.left() + 20.0, rect.center().y - galley.size().y / 2.0), galley, theme::TEXT_STRONG);
        let ids: Vec<u64> = group.items.iter().map(|&i| self.items()[i].id).collect();
        let resp = resp.on_hover_text(folder.display().to_string());
        if resp.clicked() {
            self.toggle_group(&folder);
        }
        resp.context_menu(|ui| {
            if ui.button(format!("Remove these {} item{}", ids.len(), if ids.len() == 1 { "" } else { "s" })).clicked() {
                self.remove(&ids);
                ui.close();
            }
        });
    }

    fn item_row(&mut self, ui: &mut Ui, i: usize, b_open: bool) -> Option<PanelAction> {
        let indent = if self.view == View::Grouped { 16.0 } else { 0.0 };
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
        let it = &self.items()[i];
        let (is_a, is_b) = (self.a == Some(it.id), b_open && self.b == Some(it.id));
        let selected = self.selected.contains(&it.id);
        let p = ui.painter_at(rect);
        if selected {
            p.rect_filled(rect, 2.0, theme::ROW_SELECTED);
        } else if resp.hovered() {
            p.rect_filled(rect, 2.0, ui.visuals().widgets.hovered.weak_bg_fill);
        }
        if is_a {
            p.rect_filled(egui::Rect::from_min_size(rect.min, vec2(A_BAR, rect.height())), 1.0, theme::ACCENT_GOLD);
        }
        let text = if is_a { theme::ACCENT_TEXT } else { theme::TEXT_BODY };
        let x0 = rect.left() + 4.0 + indent;
        paint_icon(&p, pos2(x0 + 7.0, rect.center().y), it.kind);
        // Right: the length, and A / B tags while comparing.
        let mono = FontId::monospace(11.5);
        let (len_text, len_col) = len_text(it);
        let mut right = rect.right() - 6.0;
        let len_w = p.text(pos2(right, rect.center().y), Align2::RIGHT_CENTER, len_text, mono, len_col).width();
        right -= len_w + 6.0;
        for (on, tag, col) in [(is_b, "B", theme::COMPARE_B), (is_a && b_open, "A", theme::COMPARE_A)] {
            if on {
                let r = p.text(pos2(right, rect.center().y), Align2::RIGHT_CENTER, tag, FontId::proportional(12.0), col);
                p.rect_stroke(r.expand2(vec2(3.0, 1.0)), 2.0, Stroke::new(1.0, col), egui::StrokeKind::Outside);
                right -= r.width() + 10.0;
            }
        }
        let name_x = x0 + 20.0;
        let mut job = egui::text::LayoutJob::simple_singleline(it.name(), FontId::proportional(13.0), text);
        job.wrap = egui::text::TextWrapping::truncate_at_width((right - name_x - 4.0).max(20.0));
        let galley = p.layout_job(job);
        p.galley(pos2(name_x, rect.center().y - galley.size().y / 2.0), galley, text);
        // A small mark: the item will open where it was left.
        if it.position.is_some() && !is_a {
            p.circle_filled(pos2(rect.left() + 2.5 + indent, rect.center().y), 1.6, theme::TEXT_MUTED);
        }

        let item = it.clone();
        let resp = resp.on_hover_ui(|ui| hover(ui, &item));
        let mut act = None;
        let m = ui.input(|i| i.modifiers);
        if resp.double_clicked() {
            act = Some(PanelAction::Open(item.clone()));
        } else if resp.clicked() {
            self.focused = true;
            if m.alt {
                act = Some(PanelAction::OpenB(item.clone()));
            } else {
                self.click(item.id, m.ctrl || m.command, m.shift);
            }
        } else if resp.secondary_clicked() {
            self.focused = true;
            // A right click on an unselected item selects it (its menu acts on it).
            if !self.selected.contains(&item.id) {
                self.click(item.id, false, false);
            }
        }
        let n_sel = self.selected.len();
        resp.context_menu(|ui| {
            if ui.button("Open").clicked() {
                act = Some(PanelAction::Open(item.clone()));
                ui.close();
            }
            if item.kind != Kind::Sound && item.kind != Kind::Disc && ui.button("Compare A with it (as B)").on_hover_text("Alt+click").clicked() {
                act = Some(PanelAction::OpenB(item.clone()));
                ui.close();
            }
            if item.position.is_some() && ui.button("Start from the beginning next time").clicked() {
                self.forget_position(item.id);
                ui.close();
            }
            ui.separator();
            let what = if n_sel > 1 && self.selected.contains(&item.id) { format!("Remove {n_sel} items from playlist") } else { "Remove from playlist".into() };
            if ui.button(what).on_hover_text("Delete").clicked() {
                if n_sel > 1 && self.selected.contains(&item.id) {
                    self.remove_selected();
                } else {
                    self.remove(&[item.id]);
                }
                ui.close();
            }
        });
        act
    }
}

fn hover(ui: &mut Ui, it: &Item) {
    ui.label(it.path.display().to_string());
    match it.len {
        Len::Known { frames, fps, assumed } => {
            let rate = if assumed { format!("{fps} fps assumed (the files carry no rate)") } else { format!("{} fps", (fps * 1000.0).round() / 1000.0) };
            ui.label(RichText::new(format!("{frames} frames at {rate}")).weak());
        }
        Len::Pending => {
            ui.label(RichText::new("Length not measured yet").weak());
        }
        Len::Unknown => {
            let why = it.note.clone().unwrap_or_else(|| if it.kind == Kind::Disc { "A disc: its titles' lengths are known once it is open".into() } else { "Length unknown".into() });
            ui.label(RichText::new(why).weak());
        }
    }
    if let Some(f) = it.position.filter(|_| it.kind.has_position()) {
        ui.label(RichText::new(format!("Opens at frame {f}, where it was left")).weak());
    }
}

fn len_text(it: &Item) -> (String, Color32) {
    match it.len {
        Len::Known { frames: 1, .. } if it.kind == Kind::Still => ("still".into(), theme::TEXT_MUTED),
        Len::Known { assumed, .. } => {
            let t = fmt_duration(it.len.seconds().unwrap_or(0.0));
            (if assumed { format!("~{t}") } else { t }, theme::TEXT_WEAK)
        }
        Len::Pending => ("…".into(), theme::TEXT_MUTED),
        Len::Unknown if it.note.is_some() => ("?".into(), theme::WARN_TEXT),
        Len::Unknown => ("–".into(), theme::TEXT_MUTED),
    }
}

/// `12 · 1:02:03` for a folder heading.
fn summary_text(s: &Summary) -> String {
    let approx = if s.assumed > 0 || s.unknown > 0 || s.pending > 0 { "~" } else { "" };
    format!("{} · {approx}{}", s.items, fmt_duration(s.seconds))
}

fn footer(ui: &mut Ui, s: &Summary, selected: Option<&Summary>) {
    if let Some(sel) = selected {
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("{} selected", sel.items)).color(theme::ACCENT_TEXT));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(summary_text(sel).split(" · ").nth(1).unwrap_or_default().to_string()).monospace().color(theme::ACCENT_TEXT));
            });
        });
    }
    ui.horizontal(|ui| {
        let n = s.items;
        ui.label(RichText::new(format!("{n} item{}", if n == 1 { "" } else { "s" })).weak());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let approx = if s.assumed > 0 || s.unknown > 0 || s.pending > 0 { "~" } else { "" };
            let r = ui.label(RichText::new(format!("Total {approx}{}", fmt_duration(s.seconds))).strong().monospace());
            let mut notes = Vec::new();
            if s.pending > 0 {
                notes.push(format!("{} not measured yet", s.pending));
            }
            if s.unknown > 0 {
                notes.push(format!("{} of unknown length (not counted)", s.unknown));
            }
            if s.assumed > 0 {
                notes.push(format!("{} timed at {} fps (their files carry no rate)", s.assumed, crate::playlist::ASSUMED_FPS));
            }
            if !notes.is_empty() {
                r.on_hover_text(notes.join("\n"));
            }
            if s.pending > 0 {
                ui.spinner().on_hover_text("Measuring lengths");
            }
        });
    });
}

/// The folder's name with its parent's (`Reel 1` alone says little): `Film\Reel 1`.
fn folder_label(folder: &std::path::Path) -> String {
    let mut parts: Vec<String> = folder.components().rev().take(2).map(|c| c.as_os_str().to_string_lossy().trim_end_matches('\\').to_string()).filter(|s| !s.is_empty()).collect();
    parts.reverse();
    if parts.is_empty() { folder.display().to_string() } else { parts.join("\\") }
}

/// A small painted icon (the fonts have no file symbols), like the Open dialog's.
fn paint_icon(p: &egui::Painter, c: egui::Pos2, kind: Kind) {
    use egui::Rect;
    match kind {
        Kind::Sequence => {
            let col = theme::ICON_SEQUENCE;
            let r = Rect::from_center_size(c, vec2(14.0, 11.0));
            p.rect_filled(r, 1.0, col);
            for i in 0..3 {
                let x = r.left() + 2.5 + i as f32 * 4.5;
                p.rect_filled(Rect::from_center_size(pos2(x, r.top() + 1.6), vec2(2.0, 1.6)), 0.0, theme::SURFACE_WELL);
                p.rect_filled(Rect::from_center_size(pos2(x, r.bottom() - 1.6), vec2(2.0, 1.6)), 0.0, theme::SURFACE_WELL);
            }
        }
        Kind::Still => {
            let col = theme::TEXT_WEAK;
            let r = Rect::from_center_size(c, vec2(12.0, 10.0));
            p.rect_stroke(r, 1.0, Stroke::new(1.2, col), egui::StrokeKind::Inside);
            p.add(egui::Shape::convex_polygon(vec![pos2(r.left() + 2.0, r.bottom() - 2.0), pos2(c.x, c.y - 1.0), pos2(r.right() - 2.0, r.bottom() - 2.0)], col, Stroke::NONE));
        }
        Kind::Movie => {
            let col = theme::ICON_MOVIE;
            let r = Rect::from_center_size(c, vec2(14.0, 11.0));
            p.rect_stroke(r, 1.5, Stroke::new(1.2, col), egui::StrokeKind::Inside);
            p.add(egui::Shape::convex_polygon(vec![pos2(c.x - 2.5, c.y - 3.0), pos2(c.x + 3.5, c.y), pos2(c.x - 2.5, c.y + 3.0)], col, Stroke::NONE));
        }
        Kind::Sound => {
            for (dx, h) in [(-4.0, 5.0), (0.0, 11.0), (4.0, 7.0)] {
                p.rect_filled(Rect::from_center_size(pos2(c.x + dx, c.y), vec2(2.2, h)), 1.0, theme::ICON_SOUND);
            }
        }
        Kind::Disc => {
            p.circle_stroke(c, 5.5, Stroke::new(1.4, theme::ICON_DISC));
            p.circle_stroke(c, 1.8, Stroke::new(1.1, theme::ICON_DISC));
        }
    }
}
