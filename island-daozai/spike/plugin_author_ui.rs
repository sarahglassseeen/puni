//! 插件开发者工具中的模板、校验与指南。

use super::{market, option_card, settings_control_row, settings_hint};
use eframe::egui;
use std::path::PathBuf;

pub(super) const GUIDE: &str =
    "https://github.com/Renly1994/xiaotang-daozai-plugins/blob/main/docs/author-submission.md";

#[derive(Clone, Default)]
pub(super) struct AuthorTools {
    draft: Option<TemplateDraft>,
    notice: Option<Notice>,
}

#[derive(Clone, Default)]
struct TemplateDraft {
    id: String,
    name: String,
    author: String,
}

#[derive(Clone)]
enum Notice {
    Created(PathBuf),
    Valid(String),
    Error(String),
}

pub(super) enum Action {
    Create,
    Validate,
}

fn template_id_error(id: &str) -> Option<&'static str> {
    if id.bytes().any(|byte| byte.is_ascii_uppercase()) {
        Some(crate::tr!("请将插件 ID 中的大写字母改成小写。", "The plugin ID has small letters only: change the capitals.", "ID plugin chỉ có chữ thường, hãy đổi các chữ hoa."))
    } else {
        (!super::super::valid_id(id)).then_some(crate::tr!("请按上方格式填写插件 ID。", "Write the plugin ID as described above.", "Hãy viết ID plugin theo đúng cách ghi ở trên."))
    }
}

impl AuthorTools {
    /// 直接进入「从模板创建」表单，教程里的按钮用。
    pub(super) fn template() -> Self {
        Self {
            draft: Some(TemplateDraft::default()),
            notice: None,
        }
    }

    /// 刚创建好的插件文件夹。
    pub(super) fn created_dir(&self) -> Option<&std::path::Path> {
        match self.notice.as_ref() {
            Some(Notice::Created(manifest)) => manifest.parent(),
            _ => None,
        }
    }

    pub(super) fn creating(&self) -> bool {
        self.draft.is_some()
    }

    pub(super) fn menu(
        &mut self,
        ui: &mut egui::Ui,
        watching: &mut bool,
        logs: &[String],
    ) -> Option<Action> {
        if option_card(
            ui,
            crate::tr!("从模板创建", "Create from template", "Tạo từ mẫu"),
            crate::tr!("生成可编辑的发薪倒计时插件、封面和许可证", "Makes a payday countdown for you to change, with cover and licence", "Tạo sẵn plugin đếm ngược ngày lương để bạn sửa, kèm ảnh bìa và giấy phép"),
            false,
        ) {
            self.draft = Some(TemplateDraft::default());
            self.notice = None;
            ui.ctx().request_repaint();
        }
        let mut action = None;
        ui.horizontal_wrapped(|ui| {
            if ui
                .button(crate::tr!("本地校验", "Check a plugin", "Kiểm tra plugin"))
                .on_hover_text(crate::tr!("选择 plugin.json，检查清单、入口和封面并试跑卡片", "Choose a plugin.json: manifest, script and cover are checked, and the card is tried out", "Chọn plugin.json để kiểm tra tệp khai báo, script, ảnh bìa và chạy thử thẻ"))
                .clicked()
            {
                action = Some(Action::Validate);
            }
            if ui.link(crate::tr!("投稿指南", "Submission guide", "Hướng dẫn gửi plugin")).clicked() {
                ui.ctx().open_url(egui::OpenUrl::new_tab(GUIDE));
            }
        });
        ui.checkbox(watching, crate::tr!("监视文件变化", "Watch files for changes", "Theo dõi thay đổi của tệp"));
        ui.collapsing(crate::tr!("脚本日志", "Script log", "Nhật ký script"), |ui| {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(500));
            if logs.is_empty() {
                settings_hint(ui, crate::tr!("本地插件运行后，日志显示在这里。", "What local plugins log while they run is shown here.", "Nhật ký của plugin cục bộ hiện ở đây khi chúng chạy."));
            }
            egui::ScrollArea::vertical()
                .max_height(145.0)
                .show(ui, |ui| {
                    for line in logs {
                        ui.label(line);
                    }
                });
        });
        self.show_notice(ui);
        action
    }

    pub(super) fn form(&mut self, ui: &mut egui::Ui) -> Option<Action> {
        let draft = self.draft.as_mut()?;
        let input = |ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str, limit| {
            settings_control_row(ui, label, 90.0, |ui| {
                ui.add_sized(
                    [ui.available_width(), 26.0],
                    egui::TextEdit::singleline(value)
                        .hint_text(hint)
                        .char_limit(limit),
                )
            });
        };
        input(ui, crate::tr!("插件 ID", "Plugin ID", "ID plugin"), &mut draft.id, crate::tr!("例如 xiaoming.payday", "For example anna.payday", "Ví dụ: lan.ngay-luong"), 64);
        settings_hint(
            ui,
            crate::tr!("用英文句点分隔，每段以小写英文字母开头，只能用小写字母、数字和连字符，最多 64 个字符。", "Two or more parts with a dot between them. Each begins with a small letter and has only small letters a-z, digits and hyphens; at most 64 characters in all.", "Gồm các phần cách nhau bằng dấu chấm. Mỗi phần bắt đầu bằng chữ thường, chỉ dùng chữ thường không dấu a-z, chữ số và dấu gạch nối; tối đa 64 ký tự."),
        );
        let id = draft.id.trim();
        let id_error = template_id_error(id);
        if let Some(message) = id_error.filter(|_| !id.is_empty()) {
            ui.colored_label(ui.visuals().error_fg_color, message);
        }
        input(ui, crate::tr!("插件名称", "Plugin name", "Tên plugin"), &mut draft.name, crate::tr!("例如 我的发薪倒计时", "For example My payday countdown", "Ví dụ: Đếm ngược ngày lương"), 80);
        input(ui, crate::tr!("作者名称", "Author", "Tên tác giả"), &mut draft.author, crate::tr!("你的名字或昵称", "Your name or nickname", "Tên hoặc biệt danh của bạn"), 80);
        let ready =
            id_error.is_none() && !draft.name.trim().is_empty() && !draft.author.trim().is_empty();
        self.show_notice(ui);
        let (back, create) = ui
            .horizontal_wrapped(|ui| {
                let back = ui.button(crate::tr!("返回", "Back", "Quay lại")).clicked();
                let create = ui
                    .add_enabled(ready, egui::Button::new(crate::tr!("选择位置并创建…", "Choose a folder and create…", "Chọn nơi lưu và tạo…")))
                    .clicked();
                (back, create)
            })
            .inner;
        if back {
            self.draft = None;
            self.notice = None;
            ui.ctx().request_repaint();
        }
        create.then_some(Action::Create)
    }

    pub(super) fn run(&mut self, action: Action) {
        match action {
            Action::Create => {
                let Some(draft) = self.draft.as_ref() else {
                    return;
                };
                if let Some(message) = template_id_error(draft.id.trim()) {
                    self.notice = Some(Notice::Error(message.into()));
                    return;
                }
                match crate::system::pick_folder_for(crate::tr!("选择插件模板的保存位置", "Choose where to save the plugin template", "Chọn nơi lưu mẫu plugin")) {
                    Ok(Some(parent)) => match market::create_template(
                        &parent,
                        draft.id.trim(),
                        draft.name.trim(),
                        draft.author.trim(),
                    ) {
                        Ok(manifest) => {
                            self.draft = None;
                            self.notice = Some(Notice::Created(manifest));
                        }
                        Err(error) => self.notice = Some(Notice::Error(error.to_string())),
                    },
                    Ok(None) => {}
                    Err(error) => self.notice = Some(Notice::Error(error.to_string())),
                }
            }
            Action::Validate => {
                match crate::system::pick_files_for(crate::tr!("选择要校验的 plugin.json", "Choose the plugin.json to check", "Chọn plugin.json cần kiểm tra"), false) {
                    Ok(files) => {
                        if let Some(path) = files.first() {
                            self.notice = Some(match market::validate_project(path) {
                                Ok(message) => Notice::Valid(message),
                                Err(error) => Notice::Error(crate::tr!("校验失败：{error}", "The check failed: {error}", "Kiểm tra không đạt: {error}";)),
                            });
                        }
                    }
                    Err(error) => self.notice = Some(Notice::Error(error.to_string())),
                }
            }
        }
    }

    fn show_notice(&mut self, ui: &mut egui::Ui) {
        match self.notice.as_ref() {
            Some(Notice::Created(manifest)) => {
                ui.label(crate::tr!("已创建插件模板", "The plugin template is ready", "Đã tạo mẫu plugin"));
                settings_hint(ui, &manifest.display().to_string());
                if let Some(directory) = manifest.parent() {
                    if ui.button(crate::tr!("打开目录", "Open folder", "Mở thư mục")).clicked() {
                        let mut explorer = std::process::Command::new("explorer.exe");
                        explorer.arg(directory);
                        if let Err(error) = crate::child_process::spawn(&mut explorer) {
                            self.notice = Some(Notice::Error(crate::tr!("无法打开目录：{error}", "The folder could not be opened: {error}", "Không mở được thư mục: {error}";)));
                        }
                    }
                }
            }
            Some(Notice::Valid(message)) => {
                ui.label(message);
            }
            Some(Notice::Error(message)) => {
                ui.colored_label(ui.visuals().error_fg_color, message);
            }
            None => {}
        }
    }
}
