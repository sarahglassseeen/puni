//! Approval questions in the user's language. Why a call is asked about is
//! written in English where it is found out ([`super::command_risk`],
//! [`super::approval`]), because the model reads it too; on screen it has to be
//! Vietnamese when the app is. A test reads those two files, so a new reason
//! without a translation is noticed.

/// (reason, Vietnamese); both follow "this …" / "việc này sẽ …".
const REASONS: &[(&str, &str)] = &[
    ("asks for administrator rights", "xin quyền quản trị viên"),
    ("changes Git's own files (hooks there run by themselves)", "sửa file riêng của Git (hook trong đó tự chạy)"),
    ("changes PUNI's own settings or sign-ins", "sửa cài đặt hoặc đăng nhập của chính PUNI"),
    ("changes the owner's rules", "sửa quy tắc của chủ máy"),
    ("changes a file of Windows", "sửa file của Windows"),
    ("changes how Windows starts", "đổi cách Windows khởi động"),
    ("changes keys or sign-in files", "sửa khoá hoặc file đăng nhập"),
    ("changes scheduled tasks", "sửa tác vụ theo lịch của Windows"),
    ("changes the firewall", "sửa tường lửa"),
    ("changes user accounts", "sửa tài khoản người dùng Windows"),
    ("changes what runs by itself at sign-in or in every shell", "sửa những gì tự chạy khi đăng nhập hoặc mở shell"),
    ("changes which scripts Windows runs", "đổi loại script Windows được phép chạy"),
    ("connects to another computer over SSH", "kết nối tới một máy khác qua SSH"),
    ("deletes Docker data", "xoá dữ liệu Docker"),
    ("deletes a branch even if it was never merged", "xoá nhánh dù chưa được gộp"),
    ("deletes a branch or tag on the server", "xoá nhánh hoặc thẻ trên máy chủ"),
    ("deletes a reference", "xoá một tham chiếu của Git"),
    ("deletes backups", "xoá bản sao lưu"),
    ("deletes database tables", "xoá bảng trong cơ sở dữ liệu"),
    ("deletes event logs", "xoá nhật ký sự kiện của Windows"),
    ("deletes every file it finds", "xoá mọi file tìm thấy"),
    ("deletes files through .NET", "xoá file qua .NET"),
    ("deletes files with their uncommitted changes (git rm -f)", "xoá file cùng các thay đổi chưa commit trong đó (git rm -f)"),
    ("deletes or archives something on GitHub", "xoá hoặc đưa vào lưu trữ thứ gì đó trên GitHub"),
    ("deletes registry keys", "xoá khoá registry"),
    ("deletes stashed changes", "xoá các thay đổi đã cất bằng git stash"),
    ("deletes the files another command lists", "xoá các file mà một lệnh khác liệt kê"),
    ("deletes the reflog, the last way back to lost commits", "xoá reflog, đường cuối để lấy lại commit đã mất"),
    ("deletes things in the cluster", "xoá tài nguyên trong cluster"),
    ("deletes unreachable commits for good", "xoá hẳn các commit không còn nhánh nào giữ"),
    ("deletes untracked files for good (git clean)", "xoá hẳn các file Git chưa theo dõi (git clean)"),
    ("deletes what is piped into it", "xoá mọi thứ được chuyển vào nó"),
    ("destroys infrastructure", "huỷ hạ tầng đang chạy"),
    ("changes PUNI's own scheduled tasks or triggers", "sửa tác vụ theo lịch hoặc trigger của chính PUNI"),
    ("gives PUNI work that it does later without asking", "giao cho PUNI việc nó sẽ tự làm về sau mà không hỏi lại bạn"),
    ("empties the recycle bin", "dọn sạch thùng rác"),
    ("would erase a disk", "xoá sạch một ổ đĩa"),
    ("would overwrite a disk", "ghi đè một ổ đĩa"),
    ("would format a drive", "định dạng lại một ổ đĩa"),
    ("would freeze the computer (fork bomb)", "làm treo máy (fork bomb)"),
    ("would end PUNI itself", "tắt chính PUNI"),
    ("ends a process Windows needs", "tắt một tiến trình Windows cần"),
    ("hides its command in many nested shells", "giấu lệnh thật trong nhiều lớp shell"),
    ("installs or removes something that starts by itself", "cài hoặc gỡ thứ tự khởi động cùng máy"),
    ("overwrites the history on the server (git push --force)", "ghi đè lịch sử trên máy chủ (git push --force)"),
    ("publishes to PyPI", "xuất bản lên PyPI"),
    ("publishes to crates.io", "xuất bản lên crates.io"),
    ("publishes to the package registry", "xuất bản lên kho gói công khai"),
    ("removes a worktree with its uncommitted changes", "xoá worktree cùng các thay đổi chưa commit"),
    ("rewrites the whole history", "viết lại toàn bộ lịch sử"),
    ("runs a script straight from the internet", "chạy thẳng một script tải từ mạng"),
    ("shuts the computer down or signs the user out", "tắt máy hoặc đăng xuất"),
    ("takes ownership of files", "giành quyền sở hữu file"),
    ("throws away uncommitted changes (git checkout)", "bỏ các thay đổi chưa commit (git checkout)"),
    ("throws away uncommitted changes (git reset --hard)", "bỏ các thay đổi chưa commit (git reset --hard)"),
    ("throws away uncommitted changes (git restore)", "bỏ các thay đổi chưa commit (git restore)"),
    ("throws away uncommitted changes (git switch)", "bỏ các thay đổi chưa commit (git switch)"),
    ("weakens the computer's protection", "làm yếu lớp bảo vệ của máy"),
    ("wipes free space for good", "xoá sạch vùng trống trên ổ đĩa"),
];

/// What "deletes …" names when it is more than a path.
fn place(what: &str) -> String {
    match what {
        "the root of the drive" => "gốc ổ đĩa".into(),
        "the home folder" => "thư mục cá nhân".into(),
        "the project folder" => "thư mục dự án".into(),
        "everything in the project folder" => "mọi thứ trong thư mục dự án".into(),
        "the project's Git history" => "lịch sử Git của dự án".into(),
        _ => {
            if let Some(d) = what.strip_prefix("the drive ") {
                format!("ổ đĩa {d}")
            } else if let Some(d) = what.strip_prefix("the ").and_then(|r| r.strip_suffix(" folder")) {
                format!("thư mục {d}")
            } else {
                what.into()
            }
        }
    }
}

fn vietnamese(why: &str) -> Option<String> {
    if let Some((_, vi)) = REASONS.iter().find(|(en, _)| *en == why) {
        return Some(vi.to_string());
    }
    let what = why.strip_prefix("deletes ")?;
    Some(if let Some(v) = what.strip_prefix("folders named by a variable ") {
        format!("xoá thư mục có tên lấy từ một biến {v}")
    } else if let Some(p) = what.strip_suffix(" and everything in it") {
        format!("xoá {p} và mọi thứ bên trong")
    } else if let Some(p) = what.strip_suffix(", outside the project") {
        format!("xoá {p}, nằm ngoài dự án")
    } else if let Some(p) = what.strip_suffix(", in a folder that only shows when it runs") {
        format!("xoá {p}, trong một thư mục chỉ biết được khi lệnh chạy")
    } else {
        format!("xoá {}", place(what))
    })
}

/// [`super::approval::Waiting::why`] in the app's language, to stand behind
/// "this" / "việc này sẽ". What is not known stays English.
pub fn why(why: &str) -> String {
    let vi = if crate::island::ui_vi() { vietnamese(why) } else { None };
    vi.unwrap_or_else(|| why.to_string())
}

/// [`super::approval::Waiting::remember`] in the app's language: the kinds
/// that are not the beginning of a command or the name of a tool.
pub fn remember(what: &str) -> String {
    match what {
        super::approval::LOOKING if crate::island::ui_vi() => "các lệnh chỉ xem".into(),
        super::approval::FILES if crate::island::ui_vi() => "việc sửa file".into(),
        _ => match what.strip_prefix(super::approval::TYPING) {
            Some(program) if crate::island::ui_vi() => format!("việc gõ vào {program}"),
            _ => what.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reason_has_its_translation() {
        let found = regex::Regex::new(r#"(?:danger\(|Dangerous\(|return Some\()"([a-z][^"{}]*)""#).unwrap();
        let mut n = 0;
        for src in [include_str!("command_risk.rs"), include_str!("approval.rs")] {
            let code = src.split("#[cfg(test)]").next().unwrap();
            for c in found.captures_iter(code) {
                n += 1;
                assert!(REASONS.iter().any(|(en, _)| *en == &c[1]), "no Vietnamese for {:?}: add it to REASONS", &c[1]);
            }
        }
        assert!(n >= 45, "only {n} reasons were found: did the way they are written change?");
    }

    #[test]
    fn reasons_with_a_name_in_them() {
        let vi = |s: &str| vietnamese(s).unwrap();
        assert_eq!(vi("deletes src and everything in it"), "xoá src và mọi thứ bên trong");
        assert_eq!(vi(r"deletes D:\data, outside the project"), r"xoá D:\data, nằm ngoài dự án");
        assert_eq!(vi("deletes folders named by a variable ($dir)"), "xoá thư mục có tên lấy từ một biến ($dir)");
        assert_eq!(vi("deletes dist, in a folder that only shows when it runs"), "xoá dist, trong một thư mục chỉ biết được khi lệnh chạy");
        assert_eq!(vi("deletes the Desktop folder"), "xoá thư mục Desktop");
        assert_eq!(vi("deletes the drive D:"), "xoá ổ đĩa D:");
        assert_eq!(vi("deletes a.txt, b.txt"), "xoá a.txt, b.txt");
        assert_eq!(vietnamese("something new"), None);
    }
}
