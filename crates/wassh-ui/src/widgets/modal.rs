//! Modal dialogs.
//!
//! A dimmed backdrop (`rgba(0,0,0,.55)`), a centred panel with radius 8, a 16 px title and
//! a right-aligned footer. Escape, a backdrop click or the
//! ✕ button dismisses.

use std::fmt::Debug;
use std::hash::Hash;

use egui::{Align2, Color32, Context, FontId, Id, Pos2, Sense, Stroke, Ui, Vec2};
use wassh_core::Palette;

use crate::terminal_view::to_color32;

/// Alpha of the backdrop, ~0.55 black.
pub const BACKDROP_ALPHA: u8 = 140;
/// Corner radius of the dialog panel.
pub const DIALOG_RADIUS: u8 = 8;
/// Default dialog width.
pub const DIALOG_WIDTH: f32 = 520.0;
/// Height of the title strip.
pub const HEADER_HEIGHT: f32 = 46.0;
/// Height of the footer strip.
pub const FOOTER_HEIGHT: f32 = 54.0;
/// Padding around the dialog body.
pub const BODY_PADDING: f32 = 16.0;
/// Room a dialog leaves at the window's edges.
const WINDOW_MARGIN: f32 = 80.0;
/// Narrowest a dialog may become in a small window.
const MIN_DIALOG_WIDTH: f32 = 320.0;
const MODAL_FRAME_ID: &str = "wassh-modal-frame";

pub fn modal_shown(ctx: &Context) -> bool {
    ctx.data(|data| data.get_temp::<u64>(Id::unique(MODAL_FRAME_ID)))
        == Some(ctx.cumulative_frame_nr())
}

/// Width of a dialog: `wanted`, but never wider than the window it opens in.
pub fn dialog_width(ctx: &Context, wanted: f32) -> f32 {
    let screen = ctx.content_rect().width();
    (screen - WINDOW_MARGIN).clamp(MIN_DIALOG_WIDTH, wanted.max(MIN_DIALOG_WIDTH))
}

/// A modal's geometry and dismissal state.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ModalResponse {
    /// True when the user asked to close the dialog.
    pub dismissed: bool,
    /// Outer bounds of the visible dialog.
    pub rect: Option<egui::Rect>,
}

impl ModalResponse {
    /// True while the dialog should stay open.
    pub fn is_open(&self) -> bool {
        !self.dismissed
    }
}

fn modal_backdrop(ctx: &Context, id: &(impl Hash + Debug)) -> bool {
    let frame = ctx.cumulative_frame_nr();
    ctx.data_mut(|data| data.insert_temp(Id::unique(MODAL_FRAME_ID), frame));
    let screen = ctx.content_rect();
    let mut dismissed = ctx.input(|input| input.key_pressed(egui::Key::Escape));
    // Every id below hangs off the dialog's own id: two modals can be open in one frame
    // (a plugin's editor and a dialog it opens on top of itself), and shared ids in two
    // layers trip egui's "widget id changed layer_id during the frame" assertion.
    let backdrop_id = Id::unique("wassh-modal-backdrop").with(&id);
    egui::Area::new(backdrop_id)
        .order(egui::Order::Middle)
        .fixed_pos(screen.min)
        .interactable(true)
        .show(ctx, |ui| {
            let (rect, response) = ui.allocate_exact_size(screen.size(), Sense::click());
            ui.painter()
                .rect_filled(rect, 0.0, Color32::from_black_alpha(BACKDROP_ALPHA));
            if response.clicked() {
                dismissed = true;
            }
        });
    dismissed
}

/// Draw a modal dialog and return whether it was dismissed.
///
/// `body` receives a [`Ui`] inside the dialog and is expected to draw the footer itself with
/// [`footer`] when it needs action buttons.
pub fn modal(
    ctx: &Context,
    id: impl Hash + Debug,
    palette: &Palette,
    title: &str,
    width: f32,
    body: impl FnOnce(&mut Ui),
) -> ModalResponse {
    modal_at(ctx, id, palette, title, width, Align2::CENTER_CENTER, body)
}

/// Draw a modal dialog anchored to the given edge or center of the application.
pub fn modal_at(
    ctx: &Context,
    id: impl Hash + Debug,
    palette: &Palette,
    title: &str,
    width: f32,
    anchor: Align2,
    body: impl FnOnce(&mut Ui),
) -> ModalResponse {
    let mut dismissed = modal_backdrop(ctx, &id);
    let panel_id = Id::unique("wassh-modal").with(&id);
    let close_id = Id::unique("wassh-modal-close").with(&id);
    let response = egui::Area::new(panel_id)
        .order(egui::Order::Foreground)
        .anchor(anchor, Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(width);
            let frame = egui::Frame::NONE
                .fill(to_color32(palette.bg_panel))
                .stroke(Stroke::new(1.0, to_color32(palette.border)))
                .corner_radius(DIALOG_RADIUS)
                .inner_margin(egui::Margin::ZERO);
            frame.show(ui, |ui| {
                ui.set_width(width);

                // Header: title on the left, close button on the right.
                let (header, _) = ui.allocate_exact_size(
                    Vec2::new(width, HEADER_HEIGHT),
                    Sense::hover(),
                );
                ui.painter().text(
                    Pos2::new(header.left() + BODY_PADDING, header.center().y),
                    Align2::LEFT_CENTER,
                    title,
                    FontId::proportional(16.0),
                    to_color32(palette.text),
                );
                let close_rect = egui::Rect::from_center_size(
                    Pos2::new(header.right() - BODY_PADDING - 10.0, header.center().y),
                    Vec2::splat(24.0),
                );
                let close = ui.interact(close_rect, close_id, Sense::click());
                let close_colour = if close.hovered() {
                    to_color32(palette.danger)
                } else {
                    to_color32(palette.text_muted)
                };
                if close.hovered() {
                    ui.painter()
                        .rect_filled(close_rect, 4, to_color32(palette.bg_panel_2));
                }
                ui.painter().text(
                    close_rect.center(),
                    Align2::CENTER_CENTER,
                    "\u{2715}",
                    FontId::proportional(13.0),
                    close_colour,
                );
                if close.clicked() {
                    dismissed = true;
                }
                ui.painter().hline(
                    header.x_range(),
                    header.bottom(),
                    Stroke::new(1.0, to_color32(palette.border)),
                );

                ui.add_space(BODY_PADDING);
                ui.horizontal(|ui| {
                    ui.add_space(BODY_PADDING);
                    ui.vertical(|ui| {
                        ui.set_width(width - BODY_PADDING * 2.0);
                        body(ui);
                    });
                });
                ui.add_space(BODY_PADDING);
            });
        });

    ModalResponse {
        dismissed,
        rect: Some(response.response.rect),
    }
}

/// A movable, resizable modal whose geometry is retained under `id` in egui memory.
/// `resize_to` applies a one-frame size request without disabling subsequent manual resizing.
pub fn resizable_modal(
    ctx: &Context,
    id: impl Hash + Debug,
    palette: &Palette,
    title: &str,
    default_size: Vec2,
    resize_to: Option<Vec2>,
    body: impl FnOnce(&mut Ui),
) -> ModalResponse {
    let dismissed = modal_backdrop(ctx, &id);
    let mut open = true;
    let size = default_size.min(ctx.content_rect().size());
    let mut window = egui::Window::new(egui::RichText::new(title).color(to_color32(palette.text)))
        .id(Id::unique("wassh-modal").with(&id))
        .order(egui::Order::Foreground)
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .drag_area(egui::WindowDrag::TitleBar)
        .default_size(size)
        .min_size(Vec2::splat(MIN_DIALOG_WIDTH).min(size))
        .default_pos(ctx.content_rect().center() - size / 2.0)
        .frame(
            egui::Frame::window(&ctx.global_style())
                .fill(to_color32(palette.bg_panel))
                .stroke(Stroke::new(1.0, to_color32(palette.border)))
                .corner_radius(DIALOG_RADIUS)
                .inner_margin(BODY_PADDING),
        );
    if let Some(requested) = resize_to {
        let requested = requested
            .max(Vec2::splat(MIN_DIALOG_WIDTH))
            .min(ctx.content_rect().size());
        window = window.min_size(requested).max_size(requested);
    }
    let response = window.show(ctx, |ui| {
        ui.set_min_size(ui.available_size());
        body(ui);
    });
    ModalResponse {
        dismissed: dismissed || !open,
        rect: response.map(|response| response.response.rect),
    }
}

/// Draw a footer with right-aligned action buttons.
pub fn footer(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    ui.add_space(8.0);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.horizontal(|ui| {
            add(ui);
        });
    });
    let _ = ui.available_height();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backdrop_is_about_fifty_five_percent_black() {
        let alpha = BACKDROP_ALPHA as f32 / 255.0;
        assert!((alpha - 0.55).abs() < 0.01, "alpha was {alpha}");
    }

    #[test]
    fn modal_response_reports_open_state() {
        assert!(ModalResponse::default().is_open());
        assert!(!ModalResponse {
            dismissed: true,
            ..Default::default()
        }.is_open());
    }

    #[test]
    fn modal_is_marked_only_in_the_frame_it_is_shown() {
        let ctx = Context::default();
        let input = egui::RawInput::default();
        let output = ctx.run_pass(input.clone(), |ctx| {
            assert!(!modal_shown(ctx));
            modal(ctx, "test", &Palette::dark(), "Test", DIALOG_WIDTH, |_| {});
            assert!(modal_shown(ctx));
        });
        output.drop_without_applying_deltas();
        let output = ctx.run_pass(input, |ctx| assert!(!modal_shown(ctx)));
        output.drop_without_applying_deltas();
    }

    #[test]
    fn two_modals_can_be_open_in_the_same_frame() {
        // A plugin editor can open a dialog on top of itself (the AI agent's "Add a
        // provider" sits on its settings editor). Both use a ✕ button and a backdrop, so
        // those widget ids have to be per dialog — shared ones made egui panic with
        // "widget id changed layer_id during the frame".
        let ctx = Context::default();
        let palette = Palette::dark();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                Vec2::new(900.0, 700.0),
            )),
            ..Default::default()
        };
        for _ in 0..2 {
            let output = ctx.run_pass(input.clone(), |ctx| {
                let outer = modal(
                    ctx,
                    ("plugin-settings-editor", "ai-agent"),
                    &palette,
                    "AI agent providers",
                    420.0,
                    |ui| {
                        ui.label("outer body");
                    },
                );
                let inner = modal(
                    ctx,
                    "ai-agent-add-provider",
                    &palette,
                    "Add a provider",
                    360.0,
                    |ui| {
                        ui.label("inner body");
                    },
                );
                assert!(outer.is_open() && inner.is_open(), "no events, no dismissal");
            });
            output.drop_without_applying_deltas();
        }
    }

    #[test]
    fn resizable_modal_retains_dragged_and_resized_geometry_when_reopened() {
        const SCREEN_SIZE: Vec2 = Vec2::new(1200.0, 1000.0);
        const DEFAULT_SIZE: Vec2 = Vec2::new(640.0, 480.0);
        const FITTED_SIZE: Vec2 = Vec2::new(560.0, 400.0);
        const DRAG_OFFSET: Vec2 = Vec2::new(60.0, 40.0);
        const RESIZE_OFFSET: Vec2 = Vec2::new(100.0, 80.0);
        const TITLE_INSET: f32 = 12.0;
        const RESIZE_INSET: f32 = 2.0;
        const TOLERANCE: f32 = 2.0;
        let ctx = Context::default();
        let palette = Palette::dark();
        let id = "resizable-modal-test";
        let panel_id = Id::unique("wassh-modal").with(id);
        let resize_to = std::cell::Cell::new(None);
        let frame = |events, title, size| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, SCREEN_SIZE)),
                events,
                ..Default::default()
            };
            let output = ctx.run_pass(input, |ctx| {
                assert!(
                    resizable_modal(ctx, id, &palette, title, size, resize_to.take(), |ui| {
                        ui.label("Loading…");
                    })
                    .is_open()
                );
                assert!(modal_shown(ctx));
            });
            output.drop_without_applying_deltas();
            ctx.memory(|memory| memory.area_rect(panel_id))
                .expect("modal window")
        };
        let pointer_button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(Vec::new(), "First document", DEFAULT_SIZE);
        let initial = frame(Vec::new(), "First document", DEFAULT_SIZE);
        assert!(initial.width() >= DEFAULT_SIZE.x - TOLERANCE, "{initial:?}");
        assert!(
            initial.height() >= DEFAULT_SIZE.y - TOLERANCE,
            "{initial:?}"
        );
        resize_to.set(Some(FITTED_SIZE));
        frame(Vec::new(), "First document", DEFAULT_SIZE);
        let initial = frame(Vec::new(), "First document", DEFAULT_SIZE);
        assert!(
            (initial.size() - FITTED_SIZE).length() <= TOLERANCE,
            "{initial:?}"
        );
        let title_pos = egui::pos2(initial.center().x, initial.top() + TITLE_INSET);
        frame(
            vec![
                egui::Event::PointerMoved(title_pos),
                pointer_button(title_pos, true),
            ],
            "First document",
            DEFAULT_SIZE,
        );
        frame(
            vec![egui::Event::PointerMoved(title_pos + DRAG_OFFSET)],
            "First document",
            DEFAULT_SIZE,
        );
        let moved = frame(
            vec![pointer_button(title_pos + DRAG_OFFSET, false)],
            "First document",
            DEFAULT_SIZE,
        );
        assert!(
            (moved.min - initial.min - DRAG_OFFSET).length() <= TOLERANCE,
            "{initial:?} -> {moved:?}"
        );
        let corner = moved.max - Vec2::splat(RESIZE_INSET);
        frame(
            vec![
                egui::Event::PointerMoved(corner),
                pointer_button(corner, true),
            ],
            "First document",
            DEFAULT_SIZE,
        );
        frame(
            vec![egui::Event::PointerMoved(corner + RESIZE_OFFSET)],
            "First document",
            DEFAULT_SIZE,
        );
        let resized = frame(
            vec![pointer_button(corner + RESIZE_OFFSET, false)],
            "First document",
            DEFAULT_SIZE,
        );
        assert!(
            (resized.size() - moved.size() - RESIZE_OFFSET).length() <= TOLERANCE,
            "{moved:?} -> {resized:?}"
        );
        let output = ctx.run_pass(egui::RawInput::default(), |_| {});
        output.drop_without_applying_deltas();
        let reopened = frame(Vec::new(), "Another document", DEFAULT_SIZE);
        assert!(
            (reopened.min - resized.min).length() <= TOLERANCE,
            "{resized:?} -> {reopened:?}"
        );
        assert!(
            (reopened.size() - resized.size()).length() <= TOLERANCE,
            "{resized:?} -> {reopened:?}"
        );
    }
}
