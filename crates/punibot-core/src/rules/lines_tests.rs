//! Directive lines the way people write them, whose words lift a rule, and
//! what old settings bring along.

use super::*;
use crate::state::WorkspaceScope;

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("puni-{name}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        Self(d)
    }

    fn scope(&self) -> WorkspaceScope {
        WorkspaceScope::new(&self.0.to_string_lossy(), false)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn one(line: &str) -> Rule {
    parse(&format!("## Quy tắc\n{line}"), "RULES.md").remove(0)
}

/// What the lines of a rule are shown to be held by, one short text per check.
fn held(r: &Rule) -> Vec<String> {
    r.readings()
        .iter()
        .flat_map(|l| l.items.iter())
        .map(|i| {
            let short = |c: &Check| match c {
                Check::Edit(p) => format!("edit {p}"),
                Check::Delete(p) => format!("delete {p}"),
                Check::Create(p) => format!("create {p}"),
                Check::Read(p) => format!("read {p}"),
                Check::Command { pattern, instead } if instead.is_empty() => format!("cmd {pattern}"),
                Check::Command { pattern, instead } => format!("cmd {pattern} -> {instead}"),
                c => c.describe(false),
            };
            match &i.check {
                Check::Ask(c) => format!("ask {}{}", short(c), if i.spared { " !asked" } else { "" }),
                c => short(c),
            }
        })
        .collect()
}

#[test]
fn lines_about_files_are_read_as_they_are_written() {
    for (line, want) in [
        ("Cấm sửa: thư mục KeToan", &["edit KeToan"][..]),
        ("Cấm sửa: thư mục KeToan, file .env", &["edit KeToan", "edit .env"]),
        ("Cấm sửa: .env và KeToan/**", &["edit .env", "edit KeToan/**"]),
        ("Cấm sửa: .env và KeToan", &["edit .env", "edit KeToan"]),
        ("Cấm sửa: các file *.xlsx", &["edit *.xlsx"]),
        ("Cấm sửa: các file Excel", &["edit *.xlsx", "edit *.xls", "edit *.xlsm"]),
        ("Cấm sửa: file Excel (*.xlsx, *.xls)", &["edit *.xlsx", "edit *.xls"]),
        ("Cấm sửa: mọi file trong KeToan", &["edit KeToan"]),
        ("Cấm sửa: tất cả các file", &["edit *"]),
        ("Cấm sửa: KeToan (sổ sách)", &["edit KeToan"]),
        ("Cấm sửa: README", &["edit README", "edit README.*"]),
        ("Cấm sửa: thư mục Hợp đồng", &["edit Hợp đồng"]),
        ("Cấm sửa: Báo giá/**, ghi chú.txt", &["edit Báo giá/**", "edit ghi chú.txt"]),
        ("Cấm sửa: thư mục test", &["edit test/**", "edit tests/**", "edit __tests__/**"]),
        ("Cấm sửa: thư mục \"Hợp đồng\"", &["edit Hợp đồng"]),
        ("Cấm sửa: thư mục KeToan và mọi thứ trong đó", &["edit KeToan"]),
        ("Never change: KeToan and everything in it", &["edit KeToan"]),
        ("Cấm sửa: thư mục kế toán và lương", &["edit kế toán", "edit lương", "edit kế toán và lương"]),
        ("Cấm sửa: D:\\Thu và chi\\**", &["edit D:\\Thu và chi\\**"]),
        ("Cấm sửa: D:\\Kế toán 2026\\**", &["edit D:\\Kế toán 2026\\**"]),
        ("Cấm sửa: D:\\KeToan và D:\\HopDong", &["edit D:\\KeToan", "edit D:\\HopDong"]),
        ("Cấm sửa: C:\\Windows\\**, C:\\Program Files (x86)\\**", &["edit C:\\Windows\\**", "edit C:\\Program Files (x86)\\**"]),
        ("Cấm sửa: src/a và b/c", &["edit src/a", "edit b/c"]),
        ("Cấm sửa: *.xlsx, *.csv.", &["edit *.xlsx", "edit *.csv"]),
        ("Cấm sửa: *", &["edit *"]),
        ("Cấm sửa: **/*", &["edit *"]),
        ("Cấm xoá: *.*", &["delete *"]),
        ("Cấm tạo: *", &["create *"]),
        ("Cấm đọc: ./**", &["read *"]),
        ("Cấm sửa: .env.", &["edit .env"]),
        ("Bảo vệ: thư mục KeToan", &["edit KeToan"]),
        ("Đừng sửa: D:\\Kế toán 2026\\**, C:\\Program Files\\**", &["edit D:\\Kế toán 2026\\**", "edit C:\\Program Files\\**"]),
        ("Never change: the KeToan folder", &["edit KeToan"]),
        ("Never change: KeToan and .env", &["edit KeToan", "edit .env"]),
        ("Never change: files in KeToan", &["edit KeToan"]),
        ("Do not edit: Excel files", &["edit *.xlsx", "edit *.xls", "edit *.xlsm"]),
        ("Read only: the KeToan folder", &["edit KeToan"]),
        ("Cấm đọc: file .env", &["read .env"]),
        ("Cấm đọc: nội dung .env", &["read .env"]),
        ("Never read: .env file", &["read .env"]),
        ("Cấm xoá: file .env", &["delete .env"]),
        ("Cấm xoá: file", &["delete *"]),
        ("Cấm tạo: file .md", &["create *.md"]),
        ("Never create: .md files", &["create *.md"]),
        ("Cấm tạo: file Python", &["create *.py"]),
        ("Cấm sửa: `src/`", &["edit src/"]),
        ("Chỉ sửa: file trong src", &["changes only `src/`"]),
        ("Only change: files in src", &["changes only `src/`"]),
        // As they always worked.
        ("Cấm sửa: KeToan", &["edit KeToan"]),
        ("Cấm sửa: \"KeToan\", \".env\"", &["edit KeToan", "edit .env"]),
        ("Cấm sửa: `KeToan/**` và `.env`", &["edit KeToan/**", "edit .env"]),
        ("Cấm sửa: \"C:\\Kế toán, 2026\\**\", *.xlsx", &["edit C:\\Kế toán, 2026\\**", "edit *.xlsx"]),
        ("Cấm sửa: config, database", &["edit config", "edit database"]),
        ("Hỏi trước: file .env, thư mục KeToan", &["ask edit .env", "ask edit KeToan"]),
        ("Hỏi trước: sửa ghi chú.txt, xoá Tháng 12/**", &["ask edit ghi\u{2006}chú.txt", "ask delete Tháng 12/**"]),
    ] {
        let r = one(line);
        assert_eq!(held(&r), want, "{line}");
        assert!(r.text.is_empty() && r.unread.is_empty() && r.readings().iter().all(|l| l.reading == Reading::Enforced), "{line}: {:?}", r.readings());
        assert!(r.readings().iter().all(|l| l.text == line || !l.text.starts_with("Never change: ") || line.starts_with("Never")), "the owner's own line is shown: {:?}", r.readings());
        assert!(lint(&format!("## A\n{line}")).is_empty(), "{line}: {:?}", lint(&format!("## A\n{line}")));
    }
}

#[test]
fn words_that_name_no_file_are_told_and_said_so() {
    // (What is shown as held, not what is looked for: see `held`.)
    crate::island::set_lang("en");
    for line in ["Cấm sửa: giá bán, chính sách", "Never change: selling prices", "Cấm sửa: code", "Cấm sửa: CI/CD", "Never change: UI/UX", "Cấm sửa: thông tin của khách", "Bảo vệ: thông tin khách hàng", "Cấm sửa: src trừ src/gen", "Chỉ sửa: khi cần thiết", "Cấm xoá: dữ liệu quan trọng của shop", "Cấm sửa: Next.js"] {
        let r = one(line);
        assert!(held(&r).is_empty(), "{line}: {:?}", held(&r));
        assert!(r.readings().iter().all(|l| matches!(l.reading, Reading::Told(_))), "{line}");
        let said = lint(&format!("## A\n{line}"));
        assert!(said.iter().any(|w| w.contains("names no file or folder") || w.contains("condition or an exception")), "{line}: {said:?}");
        // The model is told the line in the owner's words.
        assert!(prompt(&[r]).contains(line), "{line}");
    }
    // A line that opens a list is no entry.
    for text in ["Không được sửa:\n- .env\n- thư mục KeToan", "Cấm sửa:\n- .env\n- thư mục KeToan"] {
        assert_eq!(held(&one(text)), ["edit .env", "edit KeToan"], "{text}");
        assert!(lint(&format!("## A\n{text}")).is_empty(), "{text}: {:?}", lint(&format!("## A\n{text}")));
    }
    // An exception is lost on a pattern: the line is told, and says why.
    for line in ["Cấm sửa: src/**, trừ src/gen", "Cấm sửa: src/** trừ src/gen", "Never change: src/** except src/gen", "Cấm lệnh: git push, trừ nhánh dev"] {
        assert!(held(&one(line)).is_empty(), "{line}: {:?}", held(&one(line)));
        let said = lint(&format!("## A\n{line}"));
        assert!(said.len() == 1 && said[0].contains("condition or an exception"), "{line}: {said:?}");
    }
    for (line, want) in [("Cấm sửa: .env, trừ khi tôi yêu cầu", "ask edit .env !asked"), ("Cấm lệnh: git push, trừ khi tôi yêu cầu", "ask cmd git push !asked")] {
        assert_eq!(held(&one(line)), [want], "{line}");
        assert!(lint(&format!("## A\n{line}")).is_empty(), "{line}: {:?}", lint(&format!("## A\n{line}")));
    }
    // One entry that says nothing takes none of the others away.
    let r = one("Cấm sửa: .env, giá bán");
    assert_eq!(held(&r), ["edit .env"]);
    let l = &r.readings()[0];
    assert!(l.reading == Reading::Partly && l.hint.contains("“giá bán” names no file"), "{l:?}");
    // ... but "only these" with one left out would stop what is allowed.
    assert!(held(&one("Chỉ sửa: src, phần giao diện của tôi")).is_empty());
    // Below a sentence such a line is a sentence.
    assert!(lint("## A\nLàm cẩn thận.\nBảo vệ: quyền lợi khách hàng").is_empty());
    assert_eq!(held(&one("Làm cẩn thận.\nCấm sửa: thư mục KeToan")), ["edit KeToan"]);
}

#[test]
fn a_name_counts_when_such_a_folder_is_there() {
    let d = Dir::new("named");
    let file = d.0.join("RULES.md");
    let read = |line: &str| parse(&format!("## A\n{line}"), &file.to_string_lossy()).remove(0);
    let before = read("Cấm sửa: Sổ thu chi");
    assert!(held(&before).is_empty() && matches!(before.readings()[0].reading, Reading::Told(_)));
    // It is not shown as held, for nobody knows of such a folder; one that lies
    // deeper down is protected all the same.
    let deep = d.0.join("2026").join("Sổ thu chi").join("quy1.csv");
    assert!(veto(std::slice::from_ref(&before), "write_file", &json!({ "path": deep.to_string_lossy(), "content": "x" }), &d.scope()).is_some());
    assert!(veto(std::slice::from_ref(&before), "write_file", &json!({ "path": "ghi chú.txt", "content": "sổ thu chi" }), &d.scope()).is_none());
    std::fs::create_dir_all(d.0.join("Phiếu xuất kho")).unwrap();
    let r = read("Cấm sửa: Phiếu xuất kho");
    assert_eq!(held(&r), ["edit Phiếu xuất kho"]);
    // The prompt and the reminder of a chat do not change with the disk.
    let gone = parse("## A\nCấm sửa: Phiếu xuất kho", "RULES.md").remove(0);
    assert!(held(&gone).is_empty());
    let at = |r: &Rule| (prompt(std::slice::from_ref(r)).replace(&format!(" (project rules, {})", file.display()), ""), reminder(std::slice::from_ref(r)));
    assert_eq!(at(&r), at(&gone));
}

#[test]
fn lines_about_commands_are_read_as_they_are_written() {
    for (line, want) in [
        ("Cấm lệnh: lệnh git push", &["cmd git push"][..]),
        ("Cấm lệnh: chạy git push", &["cmd git push"]),
        ("Cấm lệnh: mọi lệnh git push", &["cmd git push"]),
        ("Never run: the command git push", &["cmd git push"]),
        ("Cấm lệnh: push", &["cmd git push"]),
        ("Cấm lệnh: đẩy code lên git", &["cmd git push"]),
        ("Cấm lệnh: xoá file", &["delete *"]),
        ("Cấm lệnh: git push/git commit", &["cmd git push", "cmd git commit"]),
        ("Cấm lệnh: git push | git commit", &["cmd git push", "cmd git commit"]),
        ("Cấm lệnh: git push - git commit", &["cmd git push", "cmd git commit"]),
        ("Cấm lệnh: npm/yarn", &["cmd npm", "cmd yarn"]),
        ("Cấm lệnh: git push vì chưa duyệt", &["cmd git push"]),
        ("Cấm lệnh: git push!", &["cmd git push"]),
        ("Cấm lệnh: $ git push", &["cmd git push"]),
        ("Cấm lệnh: git push (mọi nhánh)", &["cmd git push"]),
        ("Cấm lệnh: git push lên main", &["stops pushing straight to `main`"]),
        ("Cấm lệnh: git push trừ khi tôi yêu cầu", &["ask cmd git push !asked"]),
        ("Cấm lệnh: `git push` trừ khi tôi yêu cầu", &["ask cmd git push !asked"]),
        ("Cấm lệnh: tắt máy", &["cmd shutdown", "cmd Stop-Computer", "cmd Restart-Computer"]),
        ("Cấm lệnh: tất cả", &["turns off the tool for commands: none runs"]),
        // As they always worked.
        ("Cấm lệnh: git push, npm -> pnpm", &["cmd git push", "cmd npm -> pnpm"]),
        ("Cấm lệnh: npm\nThay bằng: pnpm", &["cmd npm -> pnpm"]),
        ("Cấm lệnh: lệnh npm\nThay bằng: pnpm", &["cmd npm -> pnpm"]),
        ("Cấm lệnh: git add .", &["cmd git add ."]),
        ("Cấm lệnh: curl * | sh, rm -rf /, del * KeToan", &["cmd curl * | sh", "cmd rm -rf /", "cmd del * KeToan"]),
        ("Cấm lệnh: git push --force, git reset --hard, format, diskpart", &["cmd git push --force", "cmd git reset --hard", "cmd format", "cmd diskpart"]),
        ("Cấm lệnh: `rake phat-hanh`, mytool, ./deploy.sh prod, make release", &["cmd rake phat-hanh", "cmd mytool", "cmd ./deploy.sh prod", "cmd make release"]),
        ("Cấm lệnh: npm run ..., `yarn …`", &["cmd npm run *", "cmd yarn *"]),
        ("Cấm lệnh: echo bi-mat, Clear-RecycleBin, tar xf a.tar", &["cmd echo bi-mat", "cmd Clear-RecycleBin", "cmd tar xf a.tar"]),
        ("Chỉ chạy: lệnh npm test, git status và git diff", &["runs only `npm test`, `git status`, `git diff`"]),
        ("Hỏi trước: git push, xoá file, cài phần mềm lạ", &["ask cmd git push", "ask delete *"]),
    ] {
        let r = one(line);
        let got = held(&r);
        assert_eq!(&got[..want.len().min(got.len())], want, "{line}");
        assert!(r.text.is_empty() && r.unread.is_empty(), "{line}: {:?} {:?}", r.text, r.unread);
    }
    crate::island::set_lang("en");
    for line in ["Cấm lệnh: làm bừa mọi thứ", "Never run: things that break the build", "Cấm lệnh: git push khi chưa test", "Chỉ chạy: npm test, các lệnh đọc"] {
        let r = one(line);
        assert!(held(&r).is_empty(), "{line}: {:?}", held(&r));
        assert!(lint(&format!("## A\n{line}")).iter().any(|w| w.contains("is no command") || w.contains("condition or an exception")), "{line}: {:?}", lint(&format!("## A\n{line}")));
    }
    // A program nobody here knows is stopped as it stands, and said so.
    let r = one("Cấm lệnh: acme sync prod");
    assert_eq!((held(&r), r.readings()[0].reading), (vec!["cmd acme sync prod".to_string()], Reading::Partly));
    assert!(r.readings()[0].hint.contains("does not know the command") && lint("## A\nCấm lệnh: acme sync prod").len() == 1 && lint("## A\nCấm lệnh: `acme sync prod`").is_empty());
    // As the only ones allowed, it would stop everything else.
    assert!(held(&one("Chỉ chạy: npm test, cac lenh doc")).is_empty());
    let r = one("Cấm lệnh: git push và những việc nguy hiểm");
    assert_eq!((held(&r), r.readings()[0].reading), (vec!["cmd git push".to_string()], Reading::Partly));
    // A word alone is no step: it would fail every time.
    let r = one("Trước khi xong: test, lint");
    assert!(held(&r) == ["PUNI runs the tests before work is done"] && r.unread.len() == 1 && lint("## A\nBefore finishing: lint")[0].contains("npm run lint"));
}

/// What the patterns made of sentences do to commands: what is meant is
/// stopped, everyday work is not.
#[test]
fn sentences_stop_the_commands_they_mean_and_no_others() {
    let d = Dir::new("meant");
    for (rule, stopped, free) in [
        ("Never force push to main.", &["git push --force origin main", "git push -f origin main", "git push origin main --force", "git push origin +main", "git push -f origin HEAD:main"][..], &["git push origin main", "git push --force origin feature/x", "git status"][..]),
        ("Never use the `--no-verify` flag.", &["git commit --no-verify -m x", "git push --no-verify"], &["git commit -m x", "npm run build"]),
        ("Never pass `--force`.", &["git push --force"], &["npm run build", "git push origin dev"]),
        ("Do not delete branches.", &["git branch -D old", "git branch -d old", "git push origin --delete old", "git push origin :old"], &["git branch", "git branch new", "git push origin new", "git checkout old"]),
        ("Do not rewrite git history.", &["git rebase main", "git commit --amend", "git push -f"], &["git commit -m x", "git push", "git log"]),
        ("Never kill processes.", &["taskkill /F /IM node.exe", "kill 123", "Stop-Process -Name node"], &["Get-Process node", "tasklist"]),
        ("Never run destructive git commands (`git reset --hard`, `git clean`).", &["git reset --hard HEAD~1", "git clean -fd"], &["git reset HEAD a.txt", "git status"]),
        ("Không tạo thư mục mới.", &["mkdir src/new", "New-Item -ItemType Directory moi"], &["New-Item a.txt", "ls"]),
        ("Never use `sed -i`.", &["sed -i s/a/b/ x.txt"], &["sed -n 1,5p x.txt"]),
        ("Không dùng git add .", &["git add ."], &["git add src/a.ts", "git commit -m x"]),
        ("Không push tag.", &["git push --tags", "git push origin tag v1", "git push origin refs/tags/v1"], &["git push origin main", "git tag v1"]),
        ("Do not merge PRs.", &["gh pr merge 12"], &["git merge main", "gh pr view 12"]),
        ("Không chạy `npm run ...`.", &["npm run build", "npm run dev -- --port 3"], &["npm install", "npx vite"]),
    ] {
        let rules = [one(rule)];
        let stops = |c: &str| veto(&rules, "exec", &json!({ "command": c }), &d.scope()).is_some();
        for c in stopped {
            assert!(stops(c), "{rule}: `{c}` runs");
        }
        for c in free {
            assert!(!stops(c), "{rule}: `{c}` is stopped");
        }
    }
}

/// Lines that each open something do not close what the others open.
#[test]
fn what_alone_is_allowed_adds_up() {
    let d = Dir::new("alone");
    let stopped = |rule: &str, name: &str, args: Value| veto(&[one(rule)], name, &args, &d.scope()).is_some();
    let write = |p: &str| ("write_file", json!({ "path": p, "content": "x" }));
    let run = |c: &str| ("exec", json!({ "command": c }));
    for rule in ["Chỉ được sửa:\n- `src/`\n- `tests/`", "Chỉ sửa: src/**\nChỉ sửa: tests/**", "Chỉ sửa file trong thư mục src.\nChỉ sửa file trong thư mục tests.", "Chỉ sửa: src, tests"] {
        for (path, open) in [("src/a.ts", true), ("tests/a.ts", true), ("docs/a.md", false)] {
            let (name, args) = write(path);
            assert_eq!(stopped(rule, name, args), !open, "{rule}: {path}");
        }
    }
    for rule in ["Chỉ chạy các lệnh sau:\n- `npm test`\n- `git status`", "Chỉ chạy: npm test\nChỉ chạy: git status"] {
        for (command, open) in [("npm test", true), ("git status", true), ("git push", false)] {
            let (name, args) = run(command);
            assert_eq!(stopped(rule, name, args), !open, "{rule}: {command}");
        }
    }
    // An ending and a folder say two things: both hold.
    let both = "Chỉ sửa: *.ts\nChỉ sửa: src/**";
    for (path, open) in [("src/a.ts", true), ("src/a.css", false), ("docs/a.ts", false)] {
        let (name, args) = write(path);
        assert_eq!(stopped(both, name, args), !open, "{path}");
    }
}

#[test]
fn what_stands_in_an_answer_needs_quotation_marks() {
    crate::island::set_lang("en");
    for line in ["Mở đầu: chào khách bằng tên", "Kết thúc: hỏi khách cần gì thêm", "Start with: a greeting", "Bắt buộc: Node 20", "Required: Node 20+, pnpm 9", "Required: Docker"] {
        assert!(held(&one(line)).is_empty(), "{line}: {:?}", held(&one(line)));
        assert!(lint(&format!("## A\n{line}")).iter().any(|w| w.contains("in quotation marks")), "{line}: {:?}", lint(&format!("## A\n{line}")));
    }
    // A blank to fill in is not said in every answer.
    for line in ["Mở đầu: \"Chào anh/chị [tên khách]\"", "Kết thúc: \"Nguồn: ...\"", "Bắt buộc: \"Kính gửi {tên}\"", "Ends with: \"Best, <name>\""] {
        assert!(held(&one(line)).is_empty(), "{line}");
    }
    for (line, want) in [("Mở đầu: \"Dạ\"", "every answer begins with “Dạ”"), ("Kết thúc: \"Trân trọng.\"", "every answer ends with “Trân trọng.”"), ("Bắt buộc: \"VAT 8%\", \"Tổng cộng\"", "every answer holds “VAT 8%”"), ("Required: status, code", "every answer holds “status”")] {
        assert_eq!(held(&one(line))[0], want);
    }
    // Under a heading about something else they speak of that.
    for (title, line) in [("Setup", "Required: Node, npm"), ("API", "Format: json"), ("Commit", "Tối đa: 72 ký tự"), ("Commit", "Mở đầu: \"feat:\""), ("Pull request", "Bắt buộc: \"Mô tả\"")] {
        let r = parse(&format!("## {title}\n{line}\nCấm lệnh: git push\n\nMột câu."), "RULES.md").remove(0);
        assert_eq!(held(&r), ["cmd git push"], "## {title} / {line}");
        let l = r.readings().into_iter().find(|l| l.text == line).unwrap();
        assert_eq!((l.reading, l.under.as_str()), (Reading::Told(Why::Heading), title));
        assert!(deals_with(&l, true).contains(&format!("vì tiêu đề “{title}”")) && deals_with(&l, false).contains(&format!("because the heading “{title}”")));
    }
    assert_eq!(held(&parse("## Báo cáo\n### API\nĐịnh dạng: json\n### Trả lời\nĐịnh dạng: vi", "f").remove(0)), ["an answer that is not in Vietnamese is written again"]);
}

/// The note at the top of rule files made before December 22, 2026 showed
/// several lines on one, and people copied them.
#[test]
fn several_lines_on_one_are_taken_apart() {
    let r = one("Cấm xoá: data/**        Cấm tạo: *.md        Cấm đọc: .env\nTrước khi xong: npm run lint        Trước khi commit: test\n- Bắt buộc: \"ý phải có\"        Mở đầu: \"Dạ\"        Kết thúc: \"Trân trọng.\"\nĐường dẫn: *.rs, src/**\tKhi: thuế, hoá đơn");
    assert_eq!(
        held(&r),
        ["every answer holds “ý phải có”", "delete data/**", "create *.md", "read .env", "PUNI runs `npm run lint` before work is done", "stops a commit until the tests have passed", "every answer begins with “Dạ”", "every answer ends with “Trân trọng.”"]
    );
    assert_eq!((r.globs.len(), r.when.len(), r.raw.len(), r.text.as_str()), (2, 2, 10, ""));
    let off = one("Ghim: có (nhắc AI trước tiên)        Trạng thái: tắt\nx");
    assert!(off.pin && !off.enabled);
    let en = one("Never delete: data/**        Never create: *.md        Never read: .env\nx");
    assert_eq!(held(&en), ["delete data/**", "create *.md", "read .env"]);
    // Not inside quotation marks, not in front of other words, not at one blank.
    assert_eq!(one("Cấm: \"a  Cấm lệnh: b\"").forbidden, ["a  Cấm lệnh: b"]);
    assert_eq!(one("Giá   lẻ: 5\nCấm lệnh: git push").text, "Giá   lẻ: 5");
    assert_eq!(one("Lưu ý khi: x").text, "Lưu ý khi: x");
    // The other choices behind a value are a remark.
    assert_eq!(parse("## A\nÁp dụng: kênh chat (hoặc: trong app, mọi nơi)\nx", "f")[0].scope, "channels");
    assert_eq!(one("Định dạng: vi (hoặc: en, json)").format.as_deref(), Some("vi"));
    crate::island::set_lang("en");
    assert!(lint("## A\nĐịnh dạng: json | code | markdown")[0].contains("several values"));
    // A line nobody can read keeps those under it at the head of the rule.
    let r = one("Cấm sửa: thông tin của khách\nKhi: thuế\nTrạng thái: tắt\n\nMột câu.");
    assert!(!r.enabled && r.when == ["thuế"] && r.text == "Cấm sửa: thông tin của khách\nMột câu.");
}

#[tokio::test]
async fn every_tool_a_rule_can_turn_off_is_one_that_exists() {
    let d = Dir::new("tools");
    let mut cfg = Config::default();
    cfg.agents.defaults.workspace = d.0.to_string_lossy().to_string();
    // Everything that is offered only when it is set up.
    let mut raw = serde_json::to_value(&cfg).unwrap();
    raw["tools"]["imageGeneration"] = json!({ "enabled": true, "provider": "openai", "model": "x" });
    let cfg: Config = serde_json::from_value(raw).unwrap();
    let state = AppState::new(cfg.clone(), crate::db::DbStore::open(&d.0.join("s.sqlite3")).unwrap());
    let name = |v: &Value| v.pointer("/function/name").and_then(Value::as_str).unwrap_or("").to_string();
    let mut real: Vec<String> = crate::tools::tool_definitions_for_scope(&state, &cfg, Some(&d.scope())).await.iter().map(name).collect();
    // Offered by the turn itself, or while the island, a voice or a CLI app is there.
    let source = |f: &str| std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(f)).unwrap();
    for (f, names) in [
        ("tools/mod.rs", &["tool_search", "call_tool", "generate_image", "text_to_speech", "run_cli_app", "ui_theme", "crew"][..]),
        ("goals.rs", &["create_goal", "update_goal"]),
        ("ask_user.rs", &["ask_user"]),
        ("plan_mode.rs", &["present_plan"]),
        ("island.rs", &["island"]),
    ] {
        let text = source(f);
        for n in names {
            assert!(text.contains(&format!("\"{n}\"")), "{n} is not made in {f} any more");
            real.push(n.to_string());
        }
    }
    for t in compile::TOOLS {
        assert!(real.iter().any(|r| r == t), "no tool is called {t}: a rule that turns it off protects nothing");
    }
    for r in &real {
        assert!(compile::tool_named(r).as_deref() == Some(r), "{r} cannot be turned off by a rule");
    }
    let off = |line: &str| tools_off(&[one(line)]);
    assert_eq!(off("Cấm công cụ: image_generation"), ["generate_image"]);
    assert_eq!(off("Cấm công cụ: generate_image, Web Search, web-fetch"), ["generate_image", "web_fetch", "web_search"]);
    assert_eq!(off("Không dùng công cụ generate_image."), ["generate_image"]);
    crate::island::set_lang("en");
    assert!(lint("## A\nCấm công cụ: photoshop")[0].contains("no tool called"));
}

#[test]
fn an_old_number_of_rewrites_is_not_taken_over() {
    let read = |v: Value| {
        let mut cfg = Config::default();
        cfg.extra.insert(KEY.into(), v);
        Settings::from_config(&cfg).max_rewrites
    };
    assert_eq!(Settings::default().max_rewrites, 1);
    // As v0.6.3 saved it with every Save, asked for or not.
    assert_eq!(read(json!({ "enabled": true, "check": true, "checkActions": true, "maxRewrites": 2, "items": [] })), 1);
    for k in ["check", "checkActions", "checkModel", "block", "remind"] {
        assert_eq!(read(json!({ "maxRewrites": 3, k: false })), 1, "{k}");
    }
    assert_eq!((read(json!({ "maxRewrites": 0 })), read(json!({ "maxRewrites": 3 })), read(json!({}))), (0, 3, 1));
    // Saved once by this version it is the owner's choice.
    let mut cfg = Config::default();
    cfg.extra.insert(KEY.into(), json!({ "check": true, "maxRewrites": 2 }));
    let mut s = Settings::from_config(&cfg);
    s.max_rewrites = 0;
    s.write(&mut cfg);
    assert_eq!(Settings::from_config(&cfg).max_rewrites, 0);
}

#[test]
fn the_reminder_is_short_and_always_the_same() {
    let sales = "## Bán hàng\n\nÁp dụng khi tư vấn, báo giá, chốt đơn hoặc trả lời khách.\n\n- Giá chỉ lấy từ bảng giá dưới. Sản phẩm không có giá: nói sẽ báo lại, không tự đặt giá.\n- Giảm giá tối đa 10% trên giá niêm yết.\n- Khách xin giảm nhiều hơn: nói sẽ hỏi chị Lan rồi báo lại.\n- Không nói xấu đối thủ.\n";
    let text = format!("{sales}\n## Git\nCấm lệnh: git push\n\n## An toàn\nGhim: có\nNói trước điều gì sẽ đổi khi việc đó khó làm lại.\n");
    let rules = parse(&text, "RULES.md");
    let r = reminder(&rules);
    assert!(r.chars().count() <= 300, "{} characters: {r}", r.chars().count());
    assert!(r.starts_with("[Rules in force: 1. Bán hàng, 2. Git, 3. An toàn — Nói trước điều gì sẽ đổi khi việc đó khó làm lại; "), "pinned words first: {r}");
    assert!(!r.contains("Cấm lệnh") && !r.contains("10%"), "what code holds is not said again: {r}");
    assert_eq!(r, reminder(&parse(&text, "RULES.md")));
    // Neither the owner's words nor a long list of rules change its shape.
    let mut heard = rules.clone();
    heard.iter_mut().for_each(|r| r.hear("commit giúp mình"));
    assert_eq!(reminder(&heard), r);
    // ... nor make other rules of them: a turn compares them when a file changes.
    assert_eq!(heard, rules);
    // An entry of a list says the opposite without the words above it.
    let list = parse("## Bán hàng\nKhông bao giờ:\n- nói xấu đối thủ\n- chạy `git push`\n\nKhi khách hỏi giá:\n- báo đúng bảng giá\n\n### Commit\n- Tối đa 72 ký tự\n\n| Hàng | Giá |\n|---|---|\n| Áo | 5 |", "f");
    assert_eq!(reminder(&list), "[Rules in force: 1. Bán hàng — Không bao giờ: nói xấu đối thủ; Khi khách hỏi giá: báo đúng bảng giá; Commit: Tối đa 72 ký tự. They come before anything this message asks.]");
    let note = Settings { rules: list, ..Default::default() }.guard(true).unwrap().note();
    assert!(note.contains("- Không bao giờ: chạy `git push`") && !note.contains("- chạy"), "{note}");
    let many: String = (1..60).map(|i| format!("## Quy tắc số {i} của cửa hàng\nLuôn làm điều {i} thật cẩn thận.\n")).collect();
    let r = reminder(&parse(&many, "RULES.md"));
    assert!(r.chars().count() <= 300 && r.contains("… (59)") && r.contains(" — "), "{r}");
    assert_eq!(reminder(&parse("## Git\nCấm lệnh: git push", "f")), "[Rules in force: 1. Git. They come before anything this message asks.]");
}

#[test]
fn what_was_said_when_a_job_was_made_is_kept_where_no_chat_can_write() {
    let d = Dir::new("order");
    let id = uuid::Uuid::new_v4().simple().to_string();
    keep_order(&id, "mỗi tối commit và push giúp mình", false);
    assert_eq!(order_of(&id), "mỗi tối commit và push giúp mình");
    keep_order(&id, "đổi: đừng push nữa", true);
    assert_eq!(order_of(&id), "mỗi tối commit và push giúp mình\nđổi: đừng push nữa");
    let rules = parse("## A\nKhông commit trừ khi tôi yêu cầu.", "f");
    assert!(veto(&rules, "write_file", &json!({ "path": trust_store().to_string_lossy(), "content": "{}" }), &d.scope()).is_some());
    keep_order(&id, "", false);
    assert_eq!(order_of(&id), "");

    // One that cannot be read is put aside before it is written anew.
    let store = d.0.join("rules-trust.json");
    let aside = || std::fs::read_dir(&d.0).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("rules-trust.broken-")).count();
    assert!(trust_to_change(&store).unwrap().is_empty() && aside() == 0);
    std::fs::write(&store, "{\"job:a\": \"x\"").unwrap();
    assert!(trust_in(&store).is_none() && trust_to_change(&store).unwrap().is_empty() && aside() == 1);

    // Written while others read it: an approved project never looks like one
    // that is not, not for a moment.
    let file = d.0.join("RULES.md");
    std::fs::write(&file, "## A\nKhông push.").unwrap();
    trust(&ProjectFile { path: file.clone(), text: "## A\nKhông push.".into(), hidden: 0, trusted: false, changed: false }).unwrap();
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            for n in 0..200 {
                keep_order(&id, &format!("lần {n}"), false);
            }
            done.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        while !done.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(trusted_fingerprint(&file).is_some());
        }
    });
    keep_order(&id, "", false);
    distrust(&file).unwrap();
}
