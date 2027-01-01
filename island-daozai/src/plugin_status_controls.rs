use std::collections::BTreeMap;

use eframe::egui;

use crate::{
    paint::{self, Card, H},
    plugin_status::{CanvasField, PluginStatus, StatusAction, StatusField, StatusItem, StatusLayout},
    theme::{self, size, W},
};

pub(super) const MAX_FIELDS: usize = 3;
pub(super) const ACTION_HEIGHT: f32 = 26.0;
const FIELD_HEIGHT: f32 = 31.0;
const MULTILINE_ROW_HEIGHT: f32 = 15.0;
pub(crate) const DEFAULT_FORM_HEIGHT: f32 = FIELD_HEIGHT * MAX_FIELDS as f32 + ACTION_HEIGHT;

fn field_extra_height(field: &StatusField, text: &str) -> f32 {
    if !field.multiline {
        return 0.0;
    }
    // 状态页字段使用固定内容宽度，中文占两个半角字符的宽度。
    let rows: usize = text.split('\n').map(|line| {
        line.chars().map(|ch| if ch.is_ascii() { 1usize } else { 2 }).sum::<usize>()
            .div_ceil(36).max(1)
    }).sum();
    (rows.clamp(1, 6) - 1) as f32 * MULTILINE_ROW_HEIGHT
}

pub(crate) fn extra_fields_height(status: &PluginStatus) -> f32 {
    status.fields.iter().map(|field| {
        field_extra_height(field, field.value.as_deref().unwrap_or_default())
    }).sum()
}

/// 画布外单独显示的输入框总高度；多行输入按已有内容加高。
pub(super) fn fields_height(status: Option<&PluginStatus>, layout: Option<&StatusLayout>) -> f32 {
    status.map_or(FIELD_HEIGHT * MAX_FIELDS as f32, |status| {
        standalone_fields(status, layout)
            .map(|field| FIELD_HEIGHT + field_extra_height(field, field.value.as_deref().unwrap_or_default()))
            .sum()
    })
}

pub(super) fn standalone_fields<'a>(
    status: &'a PluginStatus,
    layout: Option<&'a StatusLayout>,
) -> impl Iterator<Item = &'a StatusField> + 'a {
    status.fields.iter().filter(move |field| {
        layout.is_none_or(|layout| !layout.active_canvas_fields(status).any(|anchor| anchor.key == field.key))
    })
}

pub(super) fn standalone_actions<'a>(
    status: &'a PluginStatus,
    layout: Option<&'a StatusLayout>,
) -> impl Iterator<Item = (usize, &'a StatusAction)> + Clone + 'a {
    status.actions.iter().enumerate().filter(move |(_, action)| {
        layout.is_none_or(|layout| !layout.active_canvas_fields(status)
            .any(|anchor| anchor.action.as_deref() == Some(action.id.as_str())))
    })
}

#[derive(Default)]
pub(crate) struct InteractionResponse {
    pub(crate) focused: bool,
    pub(crate) gained_focus: bool,
    pub(crate) canvas_animating: bool,
    pub(crate) canvas_scroll: Option<egui::Rect>,
    pub(crate) form_scroll_areas: Vec<egui::Rect>,
    pub(crate) canvas_repaint: Option<std::time::Duration>,
}

#[derive(Clone)]
pub(crate) enum ClickTarget {
    Button(usize),
    Item(usize),
    CopyItem(usize),
    Canvas(crate::plugin_canvas::live::Hit),
}

pub(crate) struct Interaction<'a> {
    plugin: &'a str,
    revision: u64,
    form: &'a mut BTreeMap<String, String>,
    enabled: bool,
    fields_open: bool,
    filled: BTreeMap<String, u64>,
    clicked: Option<ClickTarget>,
    response: InteractionResponse,
}

impl<'a> Interaction<'a> {
    pub(crate) fn new(
        plugin: &'a str,
        revision: u64,
        form: &'a mut BTreeMap<String, String>,
        enabled: bool,
    ) -> Self {
        Self {
            plugin,
            revision,
            form,
            enabled,
            fields_open: enabled,
            filled: Default::default(),
            clicked: None,
            response: Default::default(),
        }
    }

    /// `open`: the fields take keys, also while a refresh keeps the actions
    /// waiting. `filled`: the revision whose output last filled each field;
    /// one that is missing here counts as filled by the current revision.
    pub(crate) fn with_fields(mut self, open: bool, filled: BTreeMap<String, u64>) -> Self {
        self.fields_open = open;
        self.filled = filled;
        self
    }

    pub(crate) fn finish(self) -> (InteractionResponse, Option<ClickTarget>) {
        (self.response, self.clicked)
    }

    pub(super) fn actions(&mut self, c: &Card, status: &PluginStatus, x: f32, y: f32, width: f32, layout: Option<&StatusLayout>) {
        let actions = standalone_actions(status, layout);
        let gap = 6.0;
        let width = ((width + gap) / actions.clone().count().max(1) as f32 - gap).min(98.0);
        for (column, (index, action)) in actions.enumerate() {
            let x = x + column as f32 * (width + gap);
            let card = if self.enabled || action.open.is_some() || action.copy.is_some() {
                c.clone()
            } else {
                c.ghost().faded(0.65)
            };
            let id = format!(
                "plugin-action:{}:{}:{}",
                self.plugin, self.revision, action.id
            );
            let (button, body) = paint::capsule(
                &card,
                x,
                y,
                width,
                ACTION_HEIGHT,
                &id,
                theme::BTN,
                theme::BTN_HOVER,
            );
            let label = body.fit(&action.label, size::SMALL, W::Semibold, width - 12.0);
            body.centered_text(
                x + width / 2.0,
                y + ACTION_HEIGHT / 2.0,
                &label,
                size::SMALL,
                W::Semibold,
                theme::WHITE,
                H::Center,
            );
            if button.clicked() {
                self.clicked = Some(ClickTarget::Button(index));
            }
        }
    }

    pub(super) fn list_target(
        &mut self,
        c: &Card,
        item: &StatusItem,
        index: usize,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    ) -> f32 {
        let mut body_width = width;
        let key = (self.plugin, self.revision, index);
        if item.copy.is_some() && item.action.is_some() {
            let copy_width = 44.0;
            body_width -= copy_width + 6.0;
            let copy_x = x + width - copy_width;
            let (button, body) = paint::capsule(
                c,
                copy_x,
                y + 1.0,
                copy_width,
                height - 2.0,
                &format!("plugin-list-copy:{key:?}"),
                theme::BTN,
                theme::BTN_HOVER,
            );
            body.centered_text(
                copy_x + copy_width / 2.0,
                y + height / 2.0,
                "复制",
                size::TINY,
                W::Semibold,
                theme::WHITE,
                H::Center,
            );
            if button.clicked() {
                self.clicked = Some(ClickTarget::CopyItem(index));
            }
        }
        if item.open.is_some()
            || (item.copy.is_some() && item.action.is_none())
            || (self.enabled && item.action.is_some())
        {
            let hit = c.hit(x, y, body_width, height, ("plugin-list-item", key));
            if hit.hovered() && c.live {
                c.fill(x, y, body_width, height, 6.0, theme::BTN);
            }
            if hit.clicked() {
                self.clicked = Some(ClickTarget::Item(index));
            }
        }
        body_width
    }

    pub(super) fn fields(&mut self, c: &Card, status: &PluginStatus, x: f32, mut y: f32, width: f32, layout: Option<&StatusLayout>) {
        let label_width = 82.0;
        for field in standalone_fields(status, layout) {
            let extra = field_extra_height(field, field.value.as_deref().unwrap_or_default());
            let top = y;
            y += FIELD_HEIGHT + extra;
            let label = c.fit(&field.label, size::SMALL, W::Regular, label_width - 6.0);
            c.centered_text(
                x,
                top + 12.0,
                &label,
                size::SMALL,
                W::Regular,
                theme::GRAY,
                H::Left,
            );
            let rect = c.rect(x + label_width, top, width - label_width, 24.0 + extra);
            let entry = self.field(c, field, rect, None);
            if self.sends(c, &entry, entry.submitted) {
                if let Some(index) = status.actions.iter().position(|action| action.open.is_none() && action.copy.is_none()) {
                    self.clicked = Some(ClickTarget::Button(index));
                }
            }
        }
    }

    pub(super) fn canvas_fields(&mut self, c: &Card, status: &PluginStatus, layout: &StatusLayout, x: f32, y: f32) {
        for anchor in layout.active_canvas_fields(status) {
            let field = status.fields.iter().find(|field| field.key == anchor.key).unwrap();
            let [left, top, width, height] = anchor.rect.map(f32::from);
            let rect = c.rect(x + left, y + top, width, height);
            let entry = self.field(c, field, rect, Some(anchor));
            // 单行在回车时提交；多行回车换行，Ctrl+Enter 提交。
            let enter = !field.multiline && c.live && self.fields_open && entry.response.lost_focus()
                && c.ui.input(|input| input.key_pressed(egui::Key::Enter));
            if self.sends(c, &entry, enter || entry.submitted) {
                self.clicked = status.actions.iter()
                    .position(|action| Some(action.id.as_str()) == anchor.action.as_deref())
                    .map(ClickTarget::Button);
            }
        }
    }

    /// Enter sends what stands in the field. No action is taken while a refresh
    /// runs, since it was meant for the page that is about to change, so Enter
    /// waits for the new page instead of being lost. It waits only as long as
    /// the field stays in view with its text: nothing is sent later on, when
    /// the user comes back to the page.
    fn sends(&mut self, c: &Card, entry: &FieldEntry, enter: bool) -> bool {
        let ctx = c.ui.ctx();
        let id = entry.response.id;
        let wish = enter || c.live && self.waits(c, id);
        if wish && !self.enabled {
            let pass = ctx.cumulative_pass_nr();
            ctx.data_mut(|data| data.insert_temp(id, pass));
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
            // Still at it: the island must not fold up before the text is sent.
            self.response.focused = true;
            return false;
        }
        if wish {
            ctx.data_mut(|data| data.remove::<u64>(id));
        }
        wish
    }

    /// Whether Enter waits in this field, which was in view in the last pass too.
    fn waits(&self, c: &Card, id: egui::Id) -> bool {
        let ctx = c.ui.ctx();
        ctx.data(|data| data.get_temp::<u64>(id))
            .is_some_and(|pass| pass + 1 >= ctx.cumulative_pass_nr())
    }

    fn field(&mut self, c: &Card, field: &StatusField, rect: egui::Rect, anchor: Option<&CanvasField>) -> FieldEntry {
        // The focus, the cursor, the input method and the undo steps hang on this
        // id. It must outlive every refresh that leaves the text alone, and change
        // with a text the user has not typed, which they would not fit.
        let filled = self.filled.get(&field.key).copied().unwrap_or(self.revision);
        let id = egui::Id::new(("plugin-field", self.plugin, filled, &field.key, c.live));
        let mut ui = egui::Ui::new(
            c.ui.ctx().clone(),
            id,
            egui::UiBuilder::new()
                .max_rect(rect)
                .layer_id(c.painter.layer_id())
                .style(c.ui.style().clone()),
        );
        let clip = rect.intersect(c.painter.clip_rect());
        ui.set_clip_rect(clip);
        if field.multiline && c.live && clip.is_positive() {
            self.response.form_scroll_areas.push(clip);
        }
        ui.multiply_opacity(c.painter.opacity());
        let input_id = id.with("value");
        let open = c.live && self.fields_open && !self.waits(c, input_id);
        let value = self.form.entry(field.key.clone()).or_default();
        let submitted = field.multiline && open
            && ui.memory(|memory| memory.has_focus(input_id))
            && ui.input_mut(|input| input.consume_key(egui::Modifiers::CTRL, egui::Key::Enter));
        let mut input = if field.multiline {
            egui::TextEdit::multiline(value)
        } else {
            egui::TextEdit::singleline(value).vertical_align(egui::Align::Center)
        }
            .id(input_id)
            .font(c.font(size::BODY, W::Regular))
            .text_color(theme::WHITE)
            .desired_width(rect.width())
            .desired_rows(1)
            .char_limit(field.max)
            .interactive(open);
        if let Some(anchor) = anchor {
            input = input.frame(false).margin(egui::Margin::symmetric((6.0 * c.s).round() as i8, 0));
            if let Some(hint) = &anchor.placeholder {
                input = input.hint_text(hint);
            }
        }
        let response = if field.multiline {
            egui::ScrollArea::vertical().id_salt(id.with("scroll"))
                .max_height(rect.height()).auto_shrink([false, false])
                .show(&mut ui, |ui| ui.add(input)).inner
        } else {
            ui.put(rect, input)
        }.on_hover_text(&field.label);
        if response.changed() {
            value.retain(|ch| field.accepts_char(ch));
            if field.multiline {
                ui.ctx().request_repaint();
            }
        }
        self.response.gained_focus |= response.gained_focus();
        self.response.focused |= open && response.has_focus();
        FieldEntry { response, submitted }
    }
}

/// 一个输入框本帧的结果：多行输入用 Ctrl+Enter 提交。
struct FieldEntry {
    response: egui::Response,
    submitted: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiline_status_field_grows_until_six_rows() {
        let field: StatusField = serde_json::from_value(serde_json::json!({
            "key":"note","label":"便签","max":100,"multiline":true
        })).unwrap();
        assert!(field.accepts("第一行\n第二行"));
        assert!(!field.accepts("第一行\u{0000}"));
        assert_eq!(field_extra_height(&field, "单行"), 0.0);
        assert_eq!(field_extra_height(&field, "第一行\n第二行"), MULTILINE_ROW_HEIGHT);
        assert_eq!(field_extra_height(&field, &"空行\n".repeat(10)), 5.0 * MULTILINE_ROW_HEIGHT);
        let legacy: StatusField = serde_json::from_value(serde_json::json!({
            "key":"note","label":"便签","max":100
        })).unwrap();
        assert!(!legacy.accepts("旧版\n单行"));
    }
}
