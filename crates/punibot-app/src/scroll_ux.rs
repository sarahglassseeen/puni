//! Windows-style middle-mouse-button autoscroll (hold-drag-release and
//! click-to-toggle modes) with a themed circular anchor indicator.

use eframe::egui;

/// Vertical deadzone (in logical points) around the anchor origin where no
/// scrolling occurs.
const DEADZONE: f32 = 12.0;

/// Maximum autoscroll speed in logical points per second.
const MAX_SPEED: f32 = 2800.0;

/// Maximum per-frame time step used to integrate velocity so frame hitches
/// cannot jump the scroll position.
const MAX_DT: f32 = 0.05;

/// Radius of the circular autoscroll anchor indicator (28 px diameter).
const ANCHOR_RADIUS: f32 = 14.0;

/// Minimum inset from `viewport` edges for the painted anchor center.
const ANCHOR_INSET: f32 = 18.0;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum State {
    #[default]
    Inactive,
    Active {
        origin: egui::Pos2,
        holding: bool,
        dragged: bool,
        last_dy: f32,
    },
}

#[derive(Clone, Copy, Debug)]
struct FrameInput {
    focused: bool,
    middle_pressed: bool,
    middle_down: bool,
    primary_pressed: bool,
    secondary_pressed: bool,
    escape_pressed: bool,
    press_origin: Option<egui::Pos2>,
    latest_pos: Option<egui::Pos2>,
    stable_dt: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct StepOutput {
    delta_y: f32,
    cursor: Option<egui::CursorIcon>,
    repaint: bool,
}

impl StepOutput {
    const IDLE: Self = Self {
        delta_y: 0.0,
        cursor: None,
        repaint: false,
    };
}

/// Stateful controller for Windows-style middle-mouse autoscroll.
#[derive(Default)]
pub struct MiddleScroll {
    state: State,
}

impl MiddleScroll {
    /// Cancel autoscroll (call on chat switch, page switch, or window blur).
    pub fn cancel(&mut self) {
        self.state = State::Inactive;
    }

    /// Whether middle-mouse autoscroll is currently active.
    pub fn active(&self) -> bool {
        !matches!(self.state, State::Inactive)
    }

    /// Process middle-mouse press/release/drag and cancel events inside `viewport`.
    /// Returns vertical scroll delta in egui `scroll_with_delta` sign convention:
    /// positive = scroll UP (toward top), negative = scroll DOWN (toward bottom).
    /// Sets appropriate cursor icon and calls `ctx.request_repaint()` while active.
    pub fn update(&mut self, ctx: &egui::Context, viewport: egui::Rect) -> f32 {
        let input = ctx.input(|i| FrameInput {
            focused: i.viewport().focused.unwrap_or(true),
            middle_pressed: i.pointer.button_pressed(egui::PointerButton::Middle),
            middle_down: i.pointer.button_down(egui::PointerButton::Middle),
            primary_pressed: i.pointer.button_pressed(egui::PointerButton::Primary),
            secondary_pressed: i.pointer.button_pressed(egui::PointerButton::Secondary),
            escape_pressed: i.key_pressed(egui::Key::Escape),
            press_origin: i.pointer.press_origin(),
            latest_pos: i.pointer.latest_pos(),
            stable_dt: i.stable_dt,
        });
        let out = self.step(input, viewport);
        if let Some(icon) = out.cursor {
            ctx.set_cursor_icon(icon);
        }
        if out.repaint {
            ctx.request_repaint();
        }
        out.delta_y
    }

    /// Paint the themed Windows-style circular autoscroll anchor indicator inside `viewport`
    /// when active (center dot + up/down directional arrows, highlighting active direction).
    pub fn paint(&self, ui: &egui::Ui, viewport: egui::Rect) {
        let State::Active { origin, last_dy, .. } = self.state else {
            return;
        };
        if viewport.width() <= 0.0 || viewport.height() <= 0.0 {
            return;
        }

        let center = clamp_center(origin, viewport);
        let rect = egui::Rect::from_center_size(center, egui::vec2(ANCHOR_RADIUS * 2.0, ANCHOR_RADIUS * 2.0));
        let painter = ui
            .ctx()
            .layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("middle-scroll-anchor"),
            ))
            .with_clip_rect(viewport);
        let p = crate::style::palette(ui);

        for shadow in crate::style::float_shadows(p) {
            painter.add(shadow.as_shape(rect, ANCHOR_RADIUS));
        }
        painter.circle(
            center,
            ANCHOR_RADIUS,
            p.card.gamma_multiply(0.92),
            egui::Stroke::new(1.0, p.border_strong),
        );
        painter.circle_filled(center, 2.5, p.fg);

        let up_color = if last_dy < -DEADZONE { p.accent } else { p.muted_fg };
        let down_color = if last_dy > DEADZONE { p.accent } else { p.muted_fg };

        // Clockwise winding in screen coordinates (+y points down).
        painter.add(egui::Shape::convex_polygon(
            vec![
                center + egui::vec2(0.0, -10.0),
                center + egui::vec2(3.5, -6.0),
                center + egui::vec2(-3.5, -6.0),
            ],
            up_color,
            egui::Stroke::NONE,
        ));
        painter.add(egui::Shape::convex_polygon(
            vec![
                center + egui::vec2(-3.5, 6.0),
                center + egui::vec2(3.5, 6.0),
                center + egui::vec2(0.0, 10.0),
            ],
            down_color,
            egui::Stroke::NONE,
        ));
    }

    fn step(&mut self, input: FrameInput, viewport: egui::Rect) -> StepOutput {
        if !input.focused {
            self.cancel();
            return StepOutput::IDLE;
        }

        match self.state {
            State::Inactive => {
                if input.middle_pressed {
                    if let Some(pos) = input.press_origin.or(input.latest_pos) {
                        if viewport.contains(pos) {
                            self.state = State::Active {
                                origin: pos,
                                holding: true,
                                dragged: false,
                                last_dy: 0.0,
                            };
                            return StepOutput {
                                delta_y: 0.0,
                                cursor: Some(egui::CursorIcon::AllScroll),
                                repaint: true,
                            };
                        }
                    }
                }
                StepOutput::IDLE
            }
            State::Active {
                origin,
                mut holding,
                mut dragged,
                mut last_dy,
            } => {
                if input.escape_pressed
                    || input.primary_pressed
                    || input.secondary_pressed
                    || (!holding && input.middle_pressed)
                {
                    self.state = State::Inactive;
                    return StepOutput::IDLE;
                }

                if let Some(pos) = input.latest_pos {
                    last_dy = pos.y - origin.y;
                }
                if last_dy.abs() > DEADZONE {
                    dragged = true;
                }

                if holding && !input.middle_down {
                    if dragged {
                        self.state = State::Inactive;
                        return StepOutput::IDLE;
                    }
                    holding = false;
                }

                self.state = State::Active {
                    origin,
                    holding,
                    dragged,
                    last_dy,
                };

                let vel = autoscroll_velocity(last_dy);
                let cursor = if vel.abs() > 0.0 {
                    egui::CursorIcon::ResizeVertical
                } else {
                    egui::CursorIcon::AllScroll
                };
                let dt = if input.stable_dt.is_finite() {
                    input.stable_dt.clamp(0.0, MAX_DT)
                } else {
                    0.0
                };
                StepOutput {
                    delta_y: vel * dt,
                    cursor: Some(cursor),
                    repaint: true,
                }
            }
        }
    }
}

/// Compute vertical velocity (px/s, positive = scroll up, negative = scroll down) from
/// pointer offset `dy = pointer_y - anchor_y` outside `DEADZONE`.
pub fn autoscroll_velocity(dy: f32) -> f32 {
    if !dy.is_finite() || dy.abs() <= DEADZONE {
        return 0.0;
    }
    let d = dy.abs() - DEADZONE;
    let speed = (d * 2.2 + (d / 26.0).powi(2) * 320.0).min(MAX_SPEED);
    -dy.signum() * speed
}

fn clamp_center(origin: egui::Pos2, viewport: egui::Rect) -> egui::Pos2 {
    let bounds = viewport.shrink(ANCHOR_INSET);
    let fallback = viewport.center();
    let x = if bounds.min.x <= bounds.max.x {
        origin.x.clamp(bounds.min.x, bounds.max.x)
    } else {
        fallback.x
    };
    let y = if bounds.min.y <= bounds.max.y {
        origin.y.clamp(bounds.min.y, bounds.max.y)
    } else {
        fallback.y
    };
    egui::pos2(x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn viewport() -> egui::Rect {
        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(400.0, 600.0))
    }

    fn base_input() -> FrameInput {
        FrameInput {
            focused: true,
            middle_pressed: false,
            middle_down: false,
            primary_pressed: false,
            secondary_pressed: false,
            escape_pressed: false,
            press_origin: None,
            latest_pos: None,
            stable_dt: 0.016,
        }
    }

    fn middle_press(pos: egui::Pos2) -> FrameInput {
        FrameInput {
            middle_pressed: true,
            middle_down: true,
            press_origin: Some(pos),
            latest_pos: Some(pos),
            ..base_input()
        }
    }

    #[test]
    fn velocity_deadzone_and_non_finite() {
        assert_eq!(autoscroll_velocity(0.0), 0.0);
        assert_eq!(autoscroll_velocity(DEADZONE), 0.0);
        assert_eq!(autoscroll_velocity(-DEADZONE), 0.0);
        assert_eq!(autoscroll_velocity(11.9), 0.0);
        assert_eq!(autoscroll_velocity(-11.9), 0.0);
        assert_eq!(autoscroll_velocity(f32::NAN), 0.0);
        assert_eq!(autoscroll_velocity(f32::INFINITY), 0.0);
    }

    #[test]
    fn velocity_sign_monotonic_and_clamped() {
        let down = autoscroll_velocity(DEADZONE + 26.0);
        let up = autoscroll_velocity(-(DEADZONE + 26.0));
        assert!(down < 0.0);
        assert!(up > 0.0);
        assert!((down.abs() - 377.2).abs() < 1e-3);
        assert_eq!(down, -up);

        let v1 = autoscroll_velocity(20.0).abs();
        let v2 = autoscroll_velocity(40.0).abs();
        let v3 = autoscroll_velocity(80.0).abs();
        assert!(v1 < v2 && v2 < v3);

        assert_eq!(autoscroll_velocity(10_000.0), -MAX_SPEED);
        assert_eq!(autoscroll_velocity(-10_000.0), MAX_SPEED);
    }

    #[test]
    fn press_inside_activates_and_outside_ignores() {
        let mut ms = MiddleScroll::default();
        let vp = viewport();

        let outside = ms.step(middle_press(egui::pos2(450.0, 200.0)), vp);
        assert_eq!(outside, StepOutput::IDLE);
        assert!(!ms.active());

        let inside = ms.step(middle_press(egui::pos2(200.0, 300.0)), vp);
        assert!(ms.active());
        assert_eq!(inside.delta_y, 0.0);
        assert_eq!(inside.cursor, Some(egui::CursorIcon::AllScroll));
        assert!(inside.repaint);
    }

    #[test]
    fn click_release_toggles_and_second_click_cancels() {
        let mut ms = MiddleScroll::default();
        let vp = viewport();
        let anchor = egui::pos2(200.0, 300.0);

        ms.step(middle_press(anchor), vp);
        // Release within deadzone -> stays active in toggle mode.
        let released = ms.step(
            FrameInput {
                middle_down: false,
                latest_pos: Some(egui::pos2(200.0, 304.0)),
                ..base_input()
            },
            vp,
        );
        assert!(ms.active());
        assert_eq!(released.delta_y, 0.0);
        assert_eq!(released.cursor, Some(egui::CursorIcon::AllScroll));
        assert!(released.repaint);

        // Moving pointer downward scrolls down (negative delta_y).
        let scrolling = ms.step(
            FrameInput {
                latest_pos: Some(egui::pos2(200.0, 338.0)),
                stable_dt: 0.02,
                ..base_input()
            },
            vp,
        );
        assert!(ms.active());
        assert!(scrolling.delta_y < 0.0);
        assert_eq!(scrolling.cursor, Some(egui::CursorIcon::ResizeVertical));
        assert!(scrolling.repaint);

        // Temporarily missing pointer position keeps last_dy.
        let kept = ms.step(
            FrameInput {
                latest_pos: None,
                stable_dt: 0.02,
                ..base_input()
            },
            vp,
        );
        assert!(ms.active());
        assert_eq!(kept.delta_y, scrolling.delta_y);

        // Second middle press cancels.
        let second = ms.step(middle_press(egui::pos2(200.0, 338.0)), vp);
        assert!(!ms.active());
        assert_eq!(second, StepOutput::IDLE);
    }

    #[test]
    fn press_drag_release_exits_on_release() {
        let mut ms = MiddleScroll::default();
        let vp = viewport();
        let anchor = egui::pos2(200.0, 300.0);

        ms.step(middle_press(anchor), vp);
        let drag = ms.step(
            FrameInput {
                middle_down: true,
                latest_pos: Some(egui::pos2(200.0, 250.0)),
                stable_dt: 0.02,
                ..base_input()
            },
            vp,
        );
        assert!(ms.active());
        assert!(drag.delta_y > 0.0);
        assert_eq!(drag.cursor, Some(egui::CursorIcon::ResizeVertical));

        let release = ms.step(
            FrameInput {
                middle_down: false,
                latest_pos: Some(egui::pos2(200.0, 250.0)),
                ..base_input()
            },
            vp,
        );
        assert!(!ms.active());
        assert_eq!(release, StepOutput::IDLE);
    }

    #[test]
    fn escape_buttons_blur_and_cancel_reset() {
        let vp = viewport();
        let anchor = egui::pos2(200.0, 300.0);

        let cancel_cases = [
            FrameInput { escape_pressed: true, ..base_input() },
            FrameInput { primary_pressed: true, ..base_input() },
            FrameInput { secondary_pressed: true, ..base_input() },
            FrameInput { focused: false, ..base_input() },
        ];
        for cancel_input in cancel_cases {
            let mut ms = MiddleScroll::default();
            ms.step(middle_press(anchor), vp);
            assert!(ms.active());
            let out = ms.step(cancel_input, vp);
            assert!(!ms.active());
            assert_eq!(out, StepOutput::IDLE);
        }

        let mut ms = MiddleScroll::default();
        ms.step(middle_press(anchor), vp);
        assert!(ms.active());
        ms.cancel();
        assert!(!ms.active());
    }

    #[test]
    fn dt_is_clamped_and_center_clamps_safely() {
        let mut ms = MiddleScroll::default();
        let vp = viewport();
        ms.step(middle_press(egui::pos2(200.0, 300.0)), vp);
        let clamped = ms.step(
            FrameInput {
                middle_down: true,
                latest_pos: Some(egui::pos2(200.0, 1000.0)),
                stable_dt: 1.0,
                ..base_input()
            },
            vp,
        );
        assert_eq!(clamped.delta_y, -MAX_SPEED * MAX_DT);

        let edge = clamp_center(egui::pos2(-50.0, 900.0), vp);
        assert_eq!(edge, egui::pos2(ANCHOR_INSET, 600.0 - ANCHOR_INSET));

        let tiny = egui::Rect::from_min_max(egui::pos2(10.0, 20.0), egui::pos2(30.0, 40.0));
        assert_eq!(clamp_center(egui::pos2(12.0, 22.0), tiny), tiny.center());
    }
}
