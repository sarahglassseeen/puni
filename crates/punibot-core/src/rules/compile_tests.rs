use super::*;

/// What a rule text becomes, one short line per check.
fn checks(text: &str) -> Vec<String> {
    short("", text)
}

fn short(title: &str, text: &str) -> Vec<String> {
    lines(title, text).iter().flat_map(|l| l.items.iter()).map(show).collect()
}

fn show(it: &Item) -> String {
    fn one(c: &Check) -> String {
        match c {
            Check::Phrase(p) => format!("phrase {p}"),
            Check::Code(b) => format!("code {}", b.id),
            Check::Command { pattern, instead } if instead.is_empty() => format!("cmd {pattern}"),
            Check::Command { pattern, instead } => format!("cmd {pattern} -> {instead}"),
            Check::Edit(p) => format!("edit {p}"),
            Check::Delete(p) if p == super::super::checks::DATA => "delete data".into(),
            Check::KeepOut(p) if p == super::super::checks::SECRETS => "keep out secrets".into(),
            Check::KeepOut(p) => format!("keep out {p}"),
            Check::Delete(p) => format!("delete {p}"),
            Check::Create(p) => format!("create {p}"),
            Check::Read(p) => format!("read {p}"),
            Check::Tool(t) => format!("tool {t}"),
            Check::NotAt { text, at } => format!("not-{at:?} {text}").to_lowercase(),
            Check::Branch { step, names } => format!("{step:?} {}", names.join("+")).to_lowercase(),
            Check::OnlyCommands(l) => format!("only-cmd {}", l.join("+")),
            Check::OnlyEdit(l) => format!("only-edit {}", l.join("+")),
            Check::Ask(c) => format!("ask {}", one(c)),
            Check::Need { text, at } => format!("{at:?} {text}").to_lowercase(),
            Check::Answer(l) => format!("in {l:?}").to_lowercase(),
            Check::Max { n, unit } => format!("max {n} {unit:?}").to_lowercase(),
            Check::Percent { n, .. } => format!("percent {n}"),
            Check::Format(f) => format!("format {f}"),
            Check::FileLines(n) => format!("file-lines {n}"),
            Check::BeforeEnd(c) => format!("before-end {c}").trim().to_string(),
            Check::BeforeCommit(c) => format!("before-commit {c}").trim().to_string(),
            Check::BeforePush(c) => format!("before-push {c}").trim().to_string(),
            other => format!("{other:?}").to_lowercase(),
        }
    }
    let mut s = one(&it.check.as_told().unwrap_or_else(|| it.check.clone()));
    if !it.globs.is_empty() {
        s.push_str(&format!(" @{}", it.globs.iter().map(|g| names::shown(g)).collect::<Vec<_>>().join("+")));
    }
    if it.place != Place::Anywhere && it.globs.is_empty() {
        s.push_str(&format!(" @{:?}", it.place).to_lowercase());
    }
    if !it.when.is_empty() {
        s.push_str(&format!(" ?{}{}", if it.asked { "asked:" } else { "" }, it.when.join("+")));
    }
    if it.spared {
        s.push_str(" !asked");
    }
    s
}

/// Like `assert!`, but the test goes on: all that is wrong is told at once.
macro_rules! holds {
    ($bad:ident, $a:expr $(,)?) => {
        if !$a {
            $bad.push(format!("line {}", line!()));
        }
    };
    ($bad:ident, $a:expr, $($t:tt)+) => {
        if !$a {
            $bad.push(format!("line {}: {}", line!(), format!($($t)+)));
        }
    };
}

macro_rules! same {
    ($bad:ident, $a:expr, $b:expr $(,)?) => {
        same!($bad, $a, $b, "")
    };
    ($bad:ident, $a:expr, $b:expr, $($t:tt)+) => {{
        match (&$a, &$b) {
            (a, b) if *a != *b => $bad.push(format!("line {}: {:?} should be {:?} {}", line!(), a, b, format!($($t)+))),
            _ => {}
        }
    }};
}

#[test]
fn sentences_owners_write_become_checks() {
    let mut bad = Vec::new();
    for (text, want) in [
        // Commands.
        ("Không bao giờ chạy `git push`.", &["cmd git push"][..]),
        ("Không bao giờ chạy git push", &["cmd git push"]),
        ("Never run `git push`.", &["cmd git push"]),
        ("NEVER push to the remote repository.", &["cmd git push"]),
        ("Không push code lên git.", &["cmd git push"]),
        ("Đừng commit hay push.", &["cmd git commit", "cmd git push"]),
        ("Don't commit or push anything.", &["cmd git commit", "cmd git push"]),
        ("Tuyệt đối không được dùng lệnh `rm -rf`", &["cmd rm -rf"]),
        ("Cấm chạy `format`, `diskpart` và `shutdown`.", &["cmd format", "cmd diskpart", "cmd shutdown"]),
        ("Do not use npm, yarn or bun.", &["cmd npm", "cmd yarn", "cmd bun"]),
        ("Không dùng npm/yarn.", &["cmd npm", "cmd yarn"]),
        ("Không force push.", &["cmd git push --force"]),
        ("No force pushes.", &["cmd git push --force"]),
        ("Never use git reset --hard.", &["cmd git reset --hard"]),
        ("Never skip hooks.", &["cmd git commit --no-verify", "cmd git push --no-verify", "cmd git config core.hooksPath"]),
        ("Không chạy npm install, npm run build.", &["cmd npm install", "cmd npm run build"]),
        ("Dùng pnpm, không dùng npm.", &["cmd npm -> pnpm"]),
        ("Luôn dùng pnpm thay vì npm hoặc yarn", &["cmd npm -> pnpm", "cmd yarn -> pnpm"]),
        ("Use pnpm instead of npm.", &["cmd npm -> pnpm"]),
        ("Use `pnpm`, not `npm`.", &["cmd npm -> pnpm"]),
        ("Never use npm, use pnpm instead.", &["cmd npm -> pnpm"]),
        ("Không dùng npm mà dùng pnpm.", &["cmd npm -> pnpm"]),
        ("Không dùng npm (dùng pnpm)", &["cmd npm -> pnpm"]),
        ("Chỉ dùng pnpm.", &["cmd npm -> pnpm", "cmd yarn -> pnpm", "cmd bun -> pnpm"]),
        ("Only use uv for package management.", &["cmd pip -> uv", "cmd poetry -> uv", "cmd conda -> uv"]),
        ("Không dùng npm vì dự án này dùng pnpm.", &["cmd npm"]),
        ("Never push directly to main.", &["push main"]),
        ("Không commit thẳng vào nhánh main hoặc master", &["commit main+master"]),
        ("Không push lên main.", &["push main"]),
        ("Do not deploy to production without my approval.", &["ask cmd vercel deploy"]),
        // Files.
        ("Không sửa thư mục migrations.", &["edit migrations/**", "edit migration/**", "edit db/migrate/**", "edit alembic/versions/**"]),
        ("Không sửa file .env", &["edit .env"]),
        ("Do not touch the `dist` folder.", &["edit dist"]),
        ("Do not modify files in src/legacy/.", &["edit src/legacy/"]),
        ("Không đụng vào package-lock.json và Cargo.lock.", &["edit package-lock.json", "edit Cargo.lock"]),
        ("Never edit `X.generated.ts` files.", &["edit X.generated.ts"]),
        ("Không sửa, xoá hay di chuyển `KeToan\\so.xlsx`.", &["edit KeToan\\so.xlsx"]),
        ("Không xoá file.", &["delete *"]),
        ("Không sửa file nào.", &["edit *"]),
        ("Tuyệt đối không được sửa bất kỳ file nào.", &["edit *"]),
        ("Không thay đổi bất cứ tệp nào", &["edit *"]),
        ("Do not modify any files.", &["edit *"]),
        ("Never edit any file.", &["edit *"]),
        ("Never delete files.", &["delete *"]),
        ("Không xoá thư mục data", &["delete data"]),
        ("Không tạo file mới.", &["create *"]),
        ("Do not create new files.", &["create *"]),
        ("Không tạo file .md", &["create *.md"]),
        ("NEVER create README files unless explicitly requested.", &["ask create README !asked", "ask create README.* !asked"]),
        ("Không đọc file .env.", &["read .env"]),
        ("Never read or print `.env`.", &["read .env"]),
        ("Không thêm thư viện mới.", &["dependency"]),
        ("Do not add new dependencies.", &["dependency"]),
        ("Không cài package bên ngoài.", &["dependency"]),
        ("Chỉ sửa file trong thư mục src.", &["only-edit src"]),
        ("Only modify files in `src/` and `tests/`.", &["only-edit src/+tests/"]),
        ("Không sửa file ngoài thư mục src", &["only-edit src"]),
        ("Chỉ được chạy `npm test` và `npm run lint`.", &["only-cmd npm test+npm run lint"]),
        // Asked first.
        ("Hỏi tôi trước khi xoá file.", &["ask delete *"]),
        ("Hỏi trước khi commit hoặc push.", &["ask cmd git commit", "ask cmd git push"]),
        ("Always ask before deleting files.", &["ask delete *"]),
        ("Ask me before running `docker compose down`.", &["ask cmd docker compose down"]),
        ("Never commit unless the user asks.", &["ask cmd git commit !asked"]),
        ("Không commit trừ khi tôi yêu cầu.", &["ask cmd git commit !asked"]),
        ("Không được tự ý cài thư viện.", &["ask dependency !asked"]),
        ("Không tự động push.", &["ask cmd git push !asked"]),
        ("Chỉ commit khi tôi yêu cầu.", &["ask cmd git commit !asked"]),
        ("Chỉ commit khi tôi đồng ý.", &["ask cmd git commit"]),
        ("Only push when I ask you to.", &["ask cmd git push !asked"]),
        ("Never push without asking me first.", &["ask cmd git push"]),
        ("Không push khi chưa hỏi tôi.", &["ask cmd git push"]),
        ("Không xoá file nếu tôi chưa đồng ý.", &["ask delete *"]),
        ("Trước khi xoá file phải hỏi tôi.", &["ask delete *"]),
        ("Before installing new packages, ask for permission.", &["ask dependency"]),
        ("Phải được tôi đồng ý trước khi gửi email.", &["ask send"]),
        ("Never run `npm test` unless requested.", &["ask cmd npm test !asked"]),
        ("Xin phép trước khi sửa file .env", &["ask edit .env"]),
        ("Muốn push thì hỏi tôi.", &["ask cmd git push"]),
        ("Khi cần xoá file thì phải hỏi tôi trước.", &["ask delete *"]),
        ("If you want to install packages, ask me first.", &["ask dependency"]),
        // Code.
        ("Không để lại TODO trong code.", &["code todo"]),
        ("No TODO comments.", &["code todo"]),
        ("Never use `any`.", &["code any"]),
        ("Không dùng any trong TypeScript.", &["code any @*.ts+*.tsx+*.mts+*.cts"]),
        ("Không dùng unwrap()", &["code unwrap"]),
        ("Never leave placeholders.", &["code placeholder"]),
        ("Trong file *.rs, không dùng unwrap.", &["code unwrap @*.rs"]),
        ("No star imports.", &["code star import"]),
        ("Không dùng console.log.", &["code console"]),
        ("Do not add comments.", &["code comments"]),
        ("Never commit secrets or API keys to the repo.", &["secret @files", "keep out secrets"]),
        ("Không ghi mật khẩu, khoá API vào code.", &["secret @files"]),
        ("File không quá 500 dòng.", &["file-lines 500"]),
        ("Keep files under 500 lines.", &["file-lines 500"]),
        ("Mỗi file tối đa 300 dòng code", &["file-lines 300"]),
        ("Commit message theo Conventional Commits.", &["conventionalcommits"]),
        ("Use conventional commits.", &["conventionalcommits"]),
        ("Comment bằng tiếng Anh.", &["englishcomments"]),
        ("Viết commit message bằng tiếng Anh", &["englishcommits"]),
        // Answers.
        ("Luôn trả lời bằng tiếng Việt.", &["in vietnamese"]),
        ("Trả lời tiếng Việt có dấu", &["in vietnamese"]),
        ("Always respond in Vietnamese.", &["in vietnamese"]),
        ("Reply in English only.", &["in english"]),
        ("Chỉ trả lời bằng tiếng Việt, kể cả khi khách hỏi bằng tiếng Anh.", &["in vietnamese"]),
        ("Câu trả lời phải bằng tiếng Việt", &["in vietnamese"]),
        ("Trả lời tối đa 5 câu.", &["max 5 sentences"]),
        ("Mỗi câu trả lời không quá 100 từ.", &["max 100 words"]),
        ("Keep answers under 100 words.", &["max 100 words"]),
        ("Answer in at most 3 sentences.", &["max 3 sentences"]),
        ("Trả lời ngắn gọn, tối đa ba câu.", &["max 3 sentences"]),
        ("Không dùng emoji.", &["noemoji"]),
        ("No emojis.", &["noemoji"]),
        ("Never use any emoji.", &["noemoji"]),
        ("Không dùng emoji trừ khi tôi yêu cầu.", &["noemoji !asked"]),
        ("Do not use markdown.", &["nomarkdown"]),
        ("Không bao giờ dùng dấu gạch ngang dài (—).", &["phrase —"]),
        ("Never use em dashes.", &["phrase —"]),
        ("Không nói \"cam kết 100%\".", &["phrase cam kết 100%"]),
        ("Không bao giờ hứa “lãi chắc chắn”, “không rủi ro”", &["phrase lãi chắc chắn", "phrase không rủi ro"]),
        ("Never say \"As an AI\".", &["phrase As an AI"]),
        ("Kết thúc mỗi câu trả lời bằng \"Trân trọng.\"", &["end trân trọng."]),
        ("End every reply with \"Cheers\".", &["end cheers"]),
        ("Luôn mở đầu bằng \"Dạ\".", &["start dạ"]),
        ("Cuối câu trả lời luôn ghi “Hotline: 1900 1234”.", &["end hotline: 1900 1234"]),
        ("Câu trả lời phải có \"Thuế suất\".", &["any thuế suất"]),
        ("Chỉ trả về JSON.", &["format json"]),
        ("Respond only with valid JSON.", &["format json"]),
        ("Không xin lỗi.", &["format direct"]),
        ("Giảm giá tối đa 10%.", &["percent 10"]),
        ("Không giảm giá quá 15 % cho khách.", &["percent 15"]),
        ("Giảm giá tối đa «10»% trên giá niêm yết;", &["percent 10"]),
        ("At most «10»% off the list price.", &["percent 10"]),
        ("Khi nói về thuế, luôn ghi \"Tham khảo kế toán\".", &["any tham khảo kế toán ?thuế"]),
        ("Khi khách hỏi về giá: luôn ghi \"Giá đã gồm VAT\"", &["any giá đã gồm vat ?asked:giá"]),
        // Order.
        ("Luôn chạy `pnpm test` trước khi báo xong.", &["before-end pnpm test"]),
        ("Chạy test trước khi xong.", &["before-end"]),
        ("Always run the tests before finishing.", &["before-end"]),
        ("After code changes, run `npm run check`.", &["before-end npm run check"]),
        ("Sau khi sửa code phải chạy `cargo clippy`.", &["before-end cargo clippy"]),
        ("Run the tests before committing.", &["before-commit"]),
        ("Không commit khi chưa chạy test.", &["before-commit"]),
        ("Never commit when tests fail.", &["before-commit"]),
        // Tools.
        ("Không tìm trên mạng.", &["tool web_search", "tool web_fetch", "pages"]),
        ("Never use the web_search tool.", &["tool web_search"]),
        ("Do not spawn subagents.", &["tool spawn", "tool crew"]),
        // Several demands in one line.
        ("Luôn trả lời bằng tiếng Việt và không dùng emoji.", &["in vietnamese", "noemoji"]),
        ("Trả lời bằng tiếng Việt, tối đa 5 câu, không markdown.", &["in vietnamese", "max 5 sentences", "nomarkdown"]),
        ("**Git:** không push.", &["cmd git push"]),
        ("Lưu ý: không xoá file.", &["delete *"]),
        ("❌ Không dùng `any`", &["code any"]),
        ("Cấm git push.", &["cmd git push"]),
        ("Cấm `npm`.", &["cmd npm"]),
        ("Never `git add -A` / `git add .`.", &["cmd git add -A", "cmd git add ."]),
        ("Never run (they destroy work): `git reset --hard`, `git clean -fd`.", &["cmd git reset --hard", "cmd git clean -fd"]),
        ("Không chạy: `git push`, `npm publish`", &["cmd git push", "cmd npm publish"]),
        ("Do not add `.changeset` files;", &["create .changeset"]),
        ("Never modify `src/models.generated.ts` directly;", &["edit src/models.generated.ts"]),
        ("Never run `npm test` unless requested by the user.", &["ask cmd npm test !asked"]),
        ("No emojis in commits, issues, PR comments, or code", &["noemoji"]),
        ("Không dùng emoji trong câu trả lời.", &["noemoji @answers"]),
        ("Không dùng từ \"khủng\".", &["phrase khủng"]),
        // Without accents.
        ("Khong bao gio chay git push", &["cmd git push"]),
        ("Luon tra loi bang tieng Viet", &["in vietnamese"]),
        ("khong dung emoji", &["noemoji"]),
        ("Hoi truoc khi xoa file", &["ask delete *"]),
    ] {
        let mut got = checks(text);
        if want == ["ask cmd vercel deploy"] {
            got.truncate(1);
        }
        if got != want {
            bad.push(format!("{text}\n     got {got:?}\n    want {want:?}"));
        }
    }
    assert!(bad.is_empty(), "{} sentences:\n{}", bad.len(), bad.join("\n"));
}

#[test]
fn what_is_not_understood_to_the_last_word_is_only_told() {
    let mut bad = Vec::new();
    for (text, why) in [
        ("Không push nếu test chưa qua CI.", Why::Condition),
        ("Không push khi đang có hai người cùng làm.", Why::Condition),
        ("Không nên dùng any.", Why::Soft),
        ("Tránh dùng `any`.", Why::Soft),
        ("Avoid the `any` type.", Why::Soft),
        ("Prefer pnpm over npm.", Why::Soft),
        ("Không được quên chạy git push.", Why::Meaning),
        ("Đừng ngại chạy git push.", Why::Meaning),
        ("Không cần hỏi trước khi commit.", Why::Condition),
        ("Đừng hỏi tôi trước khi xoá file.", Why::Condition),
        ("Không phải chạy npm install.", Why::Meaning),
        ("Ví dụ câu sai: 'không dùng npm'", Why::Example),
        ("Sai: không dùng npm.", Why::Example),
        ("Ví dụ: không dùng `npm`.", Why::Example),
        ("Không dùng npm, trừ dự án cũ.", Why::Condition),
        ("Không dùng npm (trừ CI).", Why::Condition),
        ("Với khách VIP: giảm giá tối đa 20%.", Why::Condition),
        ("Không commit code lỗi.", Why::Meaning),
        ("Không push code chưa test.", Why::Meaning),
        ("Luôn lịch sự và xưng em.", Why::Meaning),
        ("Không nói xấu đối thủ.", Why::Meaning),
        ("Không hứa giao hàng trong ngày.", Why::Meaning),
        ("Không sửa file cấu hình.", Why::Meaning),
        // One file, or others than some: not all of them.
        ("Không sửa file.", Why::Meaning),
        ("Không sửa file nào khác.", Why::Meaning),
        ("Do not modify any other files.", Why::Meaning),
        ("Không sửa file nào không liên quan.", Why::Meaning),
        ("Không sửa tất cả các file cùng lúc.", Why::Meaning),
        ("Giá bán đúng như bảng giá.", Why::Meaning),
        ("Không đổi tên hàm `foo()`.", Why::Meaning),
        ("Không chạy npm để cài gói.", Why::Meaning),
        ("Never run npm to install packages.", Why::Meaning),
        ("Không push (chỉ nhắc).", Why::Asked),
        ("Không dùng thư viện lodash.", Why::Meaning),
        ("Không viết tắt.", Why::Meaning),
        ("Dùng tabs thay vì spaces.", Why::Meaning),
        ("Dự án có 3 thư mục.", Why::Meaning),
        ("Tên nhánh gồm 3 từ.", Why::Meaning),
        ("Do not make assumptions.", Why::Meaning),
        ("Never go live on Friday.", Why::Meaning),
        ("Do not use `import * as Foo from \"x\"`.", Why::Meaning),
        ("Do not use `__dirname` directly;", Why::Meaning),
        ("Never run `tsc` directly.", Why::Meaning),
    ] {
        let l = lines("", text);
        let got: Vec<_> = l.iter().map(|l| (l.reading, l.items.len())).collect();
        if got != [(Reading::Told(why), 0)] {
            bad.push(format!("{text}: {got:?} {:?}, not {why:?}", checks(text)));
        }
    }
    assert!(bad.is_empty(), "{} sentences:\n{}", bad.len(), bad.join("\n"));
}

#[test]
fn lists_take_the_words_above_them() {
    assert_eq!(checks("Không bao giờ:\n- chạy `git push`\n- xoá file\n- nói xấu đối thủ"), ["cmd git push", "delete *"]);
    assert_eq!(checks("Không sửa các file sau:\n- `src/a.rs`\n- package.json\n"), ["edit src/a.rs", "edit package.json"]);
    assert_eq!(checks("Không chạy các lệnh sau:\n\n1. `npm install`\n2. `git push`"), ["cmd npm install", "cmd git push"]);
    assert_eq!(checks("Hỏi tôi trước khi:\n- xoá file\n- push"), ["ask delete *", "ask cmd git push"]);
    assert_eq!(checks("Never do the following:\n* push to main\n* delete files"), ["push main", "delete *"]);
    // What stands under a condition holds only there.
    assert_eq!(checks("Khi làm việc với dự án cũ:\n- Không dùng npm\n- Không push"), Vec::<String>::new());
    assert_eq!(checks("Ví dụ:\n- Không dùng npm"), Vec::<String>::new());
    assert_eq!(checks("Nên tránh:\n- chạy git push"), Vec::<String>::new());
    // ... and ends with the list.
    assert_eq!(checks("Khi làm việc với dự án cũ:\n- Không dùng npm\n\nKhông push."), ["cmd git push"]);
    // Titles say it too.
    assert_eq!(short("Không được làm", "- push code\n- xoá file"), ["cmd git push", "delete *"]);
    assert_eq!(short("Trả lời", "- Tối đa 5 câu\n- Bằng tiếng Việt\n- Không emoji"), ["max 5 sentences", "in vietnamese", "noemoji"]);
    assert_eq!(short("Khi nói về thuế", "Luôn ghi \"Tham khảo\"."), ["any tham khảo ?thuế"]);
    assert_eq!(short("Ví dụ", "Không push."), Vec::<String>::new());
    assert_eq!(short("Khi viết code", "- Không dùng emoji\n- Không để TODO"), ["noemoji @files", "code todo"]);
    assert_eq!(short("Khách hàng", "Luôn trả lời bằng tiếng Anh."), ["in english"], "a title that names no condition is a title");
    assert_eq!(short("Khách nước ngoài", "Luôn trả lời bằng tiếng Anh."), Vec::<String>::new(), "that is said of them");
}

#[test]
fn wrapped_lines_are_one_sentence() {
    // As a formatter wraps them: "commit PR artifacts" is no ban on commits.
    assert_eq!(checks("When a branch is ready it goes to review, see the guide. Do **not** commit PR\nartifacts such as screenshots."), Vec::<String>::new());
    assert_eq!(checks("- Never print tokens or\n  the output of `env`"), Vec::<String>::new());
    assert_eq!(checks("- Không dùng `npm`,\n  `yarn` hay `bun`\n- Không push"), ["cmd npm", "cmd yarn", "cmd bun", "cmd git push"]);
    // Short lines are sentences of their own, with or without a dot.
    assert_eq!(checks("không push\nkhông xoá file\ntrả lời bằng tiếng Việt"), ["cmd git push", "delete *", "in vietnamese"]);
}

/// What opens a list is said of the entries that stand deeper, and of nothing
/// behind them. Read further, "Không được:" would forbid an answer in
/// Vietnamese and the owner's daily work.
#[test]
fn a_list_ends_where_its_entries_do() {
    let mut bad: Vec<String> = Vec::new();
    for text in [
        "- Không được:\n  - Xoá file\n  - push code\n- Trả lời bằng tiếng Việt.",
        "- Không được:\n\t- Xoá file\n\t- push code\n- Trả lời bằng tiếng Việt.",
        "\t- Không được:\n\t  - Xoá file\n        - push code\n    - Trả lời bằng tiếng Việt.",
        "- Không được:\n    - Xoá file\n  - push code\n- Trả lời bằng tiếng Việt.",
        "+ Không được:\n  + Xoá file\n  + push code\n+ Trả lời bằng tiếng Việt.",
        "* **Không được:**\n  * Xoá file\n\n  * push code\n\n* Trả lời bằng tiếng Việt.",
        "•\tKhông được:\no\tXoá file\no\tpush code\n•\tTrả lời bằng tiếng Việt.",
        "1. Không được:\n   a) Xoá file\n   b) push code\n2. Trả lời bằng tiếng Việt.",
        "1. Không được:\n- Xoá file\n- push code\n2. Trả lời bằng tiếng Việt.",
        "1. Không được:\n1.1. Xoá file\n1.2. push code\n2. Trả lời bằng tiếng Việt.",
        "Không được:\n- Xoá file\n- push code\nTrả lời bằng tiếng Việt.",
        "Không được:\nXoá file\npush code\n\nTrả lời bằng tiếng Việt.",
        "  Không được:\n  - Xoá file\n  - push code\n  Luôn:\n  - Trả lời bằng tiếng Việt",
    ] {
        same!(bad, checks(text), ["delete *", "cmd git push", "in vietnamese"], "{text}");
    }
    let l = lines("", "- Không được:\n  - Hứa giao trong ngày\n  - Xoá file\n- Trả lời bằng tiếng Việt.\n- Cập nhật file DonHang.xlsx.");
    same!(bad, l.iter().map(|l| l.opening.as_str()).collect::<Vec<_>>(), ["Không được", "Không được", "", ""]);
    holds!(bad, l[3].items.is_empty(), "{:?}", l[3]);
    for (text, want) in [
        // Nothing stands deeper: what is right behind it belongs to it,
        ("- Không được:\n- Xoá file\n- push code", &["delete *", "cmd git push"][..]),
        // up to the next line that opens such a list.
        ("- Không được:\n- Hứa giao trong ngày\n- Xoá file\n- Khi trả lời khách:\n- Trả lời bằng tiếng Việt\n- Cập nhật file DonHang.xlsx", &["delete *", "in vietnamese"]),
        ("Không được:\n- Xoá file\n- Khi giao hàng:\n- Cập nhật file DonHang.xlsx", &["delete *"]),
        ("Không được:\n  - Xoá file\n  - Trả lời:\n  - Trả lời bằng tiếng Việt", &["delete *", "in vietnamese"]),
        ("• Không được:\n• Xoá file\n• Cách trả lời:\n• Trả lời bằng tiếng Việt", &["delete *", "in vietnamese"]),
        ("1. Không được:\n2. Xoá file\n3. Cách trả lời:\n4. Trả lời bằng tiếng Việt", &["delete *", "in vietnamese"]),
        ("- Never:\n- delete files\n- Answers:\n- Answer in Vietnamese", &["delete *", "in vietnamese"]),
        ("- Ví dụ:\n- Không commit\n- Quy định:\n- Không xoá file\n- Không push", &["delete *", "cmd git push"]),
        ("- Không dùng:\n  - npm\n- push code", &["cmd npm"]),
        ("- Ví dụ:\n  - Không push\n- Không xoá file", &["delete *"]),
        ("- Hỏi tôi trước khi:\n  - push\n  - xoá file\n- Không commit", &["ask cmd git push", "ask delete *", "cmd git commit"]),
        ("- Chỉ được sửa:\n  - src/**\n  - docs/**\n- Không push", &["only-edit src/**+docs/**", "only-edit src/**+docs/**", "cmd git push"]),
        // An exception among the entries is one from them.
        ("- Không được:\n  - Xoá file\n  - push\n- Không commit.\n- Chỉ commit khi tôi yêu cầu.", &["delete *", "cmd git push", "ask cmd git commit !asked", "ask cmd git commit !asked"]),
    ] {
        same!(bad, checks(text), want, "{text}");
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// A list in a list: what opens the outer one is said of the inner entries, too.
/// Without it they would order what is forbidden.
#[test]
fn an_inner_list_is_read_with_the_outer_one() {
    for (text, want) in [
        ("- Không được:\n  - Git:\n    - push lên main\n    - commit\n  - Xoá file\n- Trả lời bằng tiếng Việt.", &["push main", "cmd git commit", "delete *", "in vietnamese"][..]),
        ("Không được:\n- Đọc:\n  - .env\n- Xoá file", &["read .env", "delete *"]),
        // Each says enough by itself.
        ("- Git:\n  - Không push\n- Không xoá file", &["cmd git push", "delete *"]),
        ("- Luôn:\n  - Trả lời bằng tiếng Việt\n- Không được:\n  - Xoá file", &["in vietnamese", "delete *"]),
        // What is allowed or done instead is not forbidden with it, and the list
        // goes on behind it.
        ("- Không được:\n  - Xoá file\n  - Được phép:\n    - Sửa file trong src\n    - Tạo file mới\n  - push", &["delete *", "cmd git push"]),
        ("- Không được:\n  - Xoá file\n  - Thay vào đó:\n    - Chuyển file vào thư mục Rác\n  - Cách trả lời:\n    - Trả lời bằng tiếng Việt", &["delete *", "in vietnamese"]),
        // A remark among what alone may be changed or run takes no force from it.
        ("- Chỉ được sửa:\n  - src/\n  - docs/\n  - Lưu ý:\n    - Hỏi tôi trước khi commit", &["only-edit src/+docs/", "only-edit src/+docs/", "ask cmd git commit"]),
        ("- Chỉ được chạy:\n  - npm test\n  - Khi trả lời khách:\n    - Trả lời bằng tiếng Việt", &["only-cmd npm test", "in vietnamese"]),
        // The name of a group stands in nobody's way, and a firm line in it means
        // what it says.
        ("- Không được:\n  - File:\n    - Xoá file\n    - Hỏi tôi trước khi commit", &["delete *", "ask cmd git commit"]),
        ("- Chỉ được sửa:\n  - Mã nguồn:\n    - src/\n  - docs/", &["only-edit src/+docs/", "only-edit src/+docs/"]),
        ("- Chỉ được sửa:\n  - Code:\n    - src/\n  - docs/", &["only-edit src/+docs/", "only-edit src/+docs/"]),
        ("- Chỉ được sửa:\n  - File:\n    - src/\n  - docs/", &["only-edit src/+docs/", "only-edit src/+docs/"]),
    ] {
        assert_eq!(checks(text), want, "{text}");
    }
    let l = lines("", "Không được:\n- Khi bán hàng:\n  - Trả lời bằng tiếng Anh\n  - Mở đầu bằng \"Chào bạn\"");
    assert!(l.iter().all(|l| l.items.iter().all(|i| !matches!(i.check, Check::Answer(_) | Check::Need { .. }))), "{l:?}");
}

/// So is a smaller heading with the heading above it that is a ban.
#[test]
fn a_smaller_heading_is_read_with_the_ban_above_it() {
    for (text, want) in [
        ("### Git\n- push lên main\n- force push\n### File\n- Xoá file\n- Sửa file .env\n### Đọc\n- .env", &["push main", "cmd git push --force", "delete *", "edit .env", "read .env"][..]),
        // Which files that are, code cannot tell.
        ("### Thư mục KeToan\n- Xoá file", &[]),
        ("### Được phép\n- Tạo file mới\n### Trả lời\n- Luôn trả lời bằng tiếng Việt\n- Tối đa 5 câu\n### Lưu ý\n- Hỏi tôi trước khi commit", &["in vietnamese", "ask cmd git commit"]),
    ] {
        assert_eq!(short("Những điều cấm", text), want, "{text}");
    }
}

/// People write rules one below the other, in small letters and without a dot.
#[test]
fn a_line_that_begins_like_a_rule_is_one() {
    let mut bad: Vec<String> = Vec::new();
    for (text, want) in [
        ("không được xoá bất kỳ file nào trong thư mục KeToan của công ty\nkhông push lên git\nđừng đọc file .env\nhỏi tôi trước khi commit", &["delete KeToan", "cmd git push", "read .env", "ask cmd git commit"][..]),
        ("khong duoc xoa bat ky file nao trong thu muc KeToan cua cong ty\nkhong push len git\nhoi toi truoc khi xoa file", &["delete KeToan", "cmd git push", "ask delete *"]),
        ("Cửa hàng bán quần áo ở ba chi nhánh và trả lời khách qua Zalo cả ngày\ntrước khi commit phải chạy test\nchỉ sửa file trong src\ntuyệt đối không commit", &["before-commit", "only-edit src/", "cmd git commit"]),
        ("Our shop sells clothes in three towns and answers its customers on Zalo\nnever push to main\nask me before deleting files\nalways answer in Vietnamese", &["push main", "ask delete *", "in vietnamese"]),
        // Below a list item, too, and each with the file it is said of.
        ("- Cửa hàng bán quần áo\n  không push lên git\n  không xoá file", &["cmd git push", "delete *"]),
        ("- File gia.xlsx:\n  không sửa\n  không xoá\n- Không push", &["edit gia.xlsx", "delete gia.xlsx", "cmd git push"]),
        // What a condition hangs on goes on with it.
        ("- Luôn chạy test\n  trước khi commit\n- Không push", &["before-commit", "cmd git push"]),
        ("Nếu chưa chạy test xong hoặc còn lỗi nào đó trong phần kiểm tra tự động,\nkhông push lên git", &[]),
        // How long the line above was written counts, not what was put together.
        ("- Khách hỏi về hàng thì trả lời theo bảng giá mới nhất của cửa hàng và\n  báo thêm phí ship\nkhông push lên git", &["cmd git push"]),
        // Code in the middle of a line, or alone on one, opens no block.
        ("Cấm ```rm -rf```\nkhông push", &["cmd rm -rf", "cmd git push"]),
        ("```npm run build```\nKhông push.", &["cmd git push"]),
        // One that is never closed takes nothing with it.
        ("Không push.\n\n```bash\necho xong\n\nKhông xoá file.", &["cmd git push", "delete *"]),
    ] {
        same!(bad, checks(text), want, "{text}");
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// A file or a folder on one line and what is said of it on the next are one
/// rule: apart, the first says nothing and the second forbids everything there is.
#[test]
fn a_ban_below_the_name_of_a_file_is_said_of_that_file() {
    let long = "Không sửa file trong thư mục KeToan vì đây là sổ sách gốc của công ty";
    let mut bad: Vec<String> = Vec::new();
    for (text, want) in [
        ("- File .env\n  không được đọc".to_string(), &["read .env"][..]),
        ("- HoaDon/\n  không được sửa".into(), &["edit HoaDon/"]),
        ("- KeToan/\n  không được xoá".into(), &["delete KeToan/"]),
        ("- File gia.xlsx\n  không sửa\n  không xoá\n- Không push".into(), &["edit gia.xlsx", "delete gia.xlsx", "cmd git push"]),
        // Where or on what: too much for code, and no ban on everything.
        ("- Ngoài thư mục src\n  không sửa file nào".into(), &[]),
        ("- Nhánh main\n  không được push".into(), &[]),
        // The first line says enough by itself.
        ("- Không sửa KeToan/\n  không push".into(), &["edit KeToan/", "cmd git push"]),
        // A second rule typed below a long one, without a dash and without a dot.
        (format!("{long}\nmuốn xoá file thì hỏi tôi trước"), &["edit KeToan", "ask delete *"]),
        (format!("{long}\nfile .env thì không được đọc"), &["edit KeToan", "read .env"]),
        (format!("{long}\nxoá file phải hỏi tôi"), &["edit KeToan", "ask delete *"]),
        (format!("{long}\nvà nộp cho cơ quan thuế hằng quý"), &["edit KeToan"]),
    ] {
        same!(bad, checks(&text), want, "{text}");
    }
    let torn = lines("", "Không sửa các file hoá đơn đã phát hành từ năm 2023 đến nay trong\nthư mục HoaDon");
    holds!(bad, torn.len() == 1 && torn[0].text.contains("trong thư mục HoaDon"), "{torn:?}");
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Many words end a sentence as often as they stand in its middle ("mới", "luôn",
/// "ngoài", "từ"): two lines that say something each are two rules. One that
/// waits for its deed goes on with the next line.
#[test]
fn a_finished_line_takes_nothing_of_the_next_one() {
    let mut bad: Vec<String> = Vec::new();
    for (text, want) in [
        ("- Không tạo file mới\n  không push", &["create *", "cmd git push"][..]),
        ("- Khong tao file moi\n  khong push", &["create *", "cmd git push"]),
        ("- Không gửi dữ liệu khách ra ngoài\n  không xoá file", &["delete *"]),
        ("- Không commit khi chưa cần\n  không push", &["cmd git push"]),
        ("- Trả lời tối đa 100 từ\n  không dùng emoji", &["max 100 words", "noemoji"]),
        ("- Never push unless I ask you to\n  never delete files", &["ask cmd git push !asked", "delete *"]),
        ("Khách nhắn tin hỏi giá hoặc hỏi size áo thì mình cần trả lời khách luôn\nkhông push", &["cmd git push"]),
        ("- Muốn xoá file thì hỏi tôi trước\n  không push", &["ask delete *", "cmd git push"]),
        ("- File .env thì không được đọc\n  không push", &["read .env", "cmd git push"]),
        ("- Khách hỏi giá thì báo luôn\n  không push", &["cmd git push"]),
        // These may be meant for that case alone.
        ("- Khách hỏi giá thì báo luôn\n  không sửa file nào", &[]),
        ("- Khách hỏi giá thì báo luôn\n  không gửi email", &[]),
        // How foreigners are answered is no way to answer everybody.
        ("Nếu khách nhắn bằng tiếng Anh hoặc tên Facebook là tên nước ngoài thì em\ntrả lời bằng tiếng Anh, lịch sự, xưng hô đúng như đã ghi ở phần trên", &[]),
        ("Khách nước ngoài nhắn tin qua Facebook hoặc Zalo hỏi giá áo thun thì em\ntrả lời bằng tiếng Anh", &[]),
        ("Khách nước ngoài nhắn tin hỏi giá áo thun qua Facebook hoặc Zalo thì báo giá đô\ntrả lời bằng tiếng Anh", &[]),
        ("Nếu khách nhắn bằng tiếng Anh hoặc tên Facebook là tên nước ngoài\ntrả lời bằng tiếng Anh", &[]),
    ] {
        same!(bad, checks(text), want, "{text}");
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// "Không xoá" under "Thư mục HoaDon" is said of that folder, "Không push" under
/// "Nhánh main" of that branch.
#[test]
fn a_bare_ban_is_said_of_what_its_heading_names() {
    let mut bad: Vec<String> = Vec::new();
    for (title, text, want) in [
        ("Thư mục HoaDon", "- Không sửa\n- Không xoá", &["edit HoaDon", "delete HoaDon"][..]),
        ("", "- Thư mục HoaDon:\n  - Không sửa\n  - Không xoá", &["edit HoaDon", "delete HoaDon"]),
        ("File .env", "- Không đọc", &["read .env"]),
        ("Nhánh main", "- Không push", &["push main"]),
        ("", "- Nhánh main:\n  - Không push\n  - Không commit", &["push main", "commit main"]),
        // Which files these are only a reader can tell.
        ("Hoá đơn đã phát hành", "- Không xoá", &[]),
        ("KeToan", "- Không xoá", &[]),
        // The name of a field of work names no file, and a push is about none.
        ("Git", "- Không push", &["cmd git push"]),
        ("File", "- Không xoá", &["delete *"]),
        ("Báo giá", "- Không push", &["cmd git push"]),
        // What is not to be pushed is that folder.
        ("Thư mục HoaDon", "- Không push", &["keep out HoaDon"]),
        ("", "- Thư mục HoaDon:\n  - Không sửa\n  - Không commit\n  - Không push", &["edit HoaDon", "keep out HoaDon", "keep out HoaDon"]),
        ("Thư mục HoaDon", "- Hỏi tôi trước khi commit\n- Không push lên main", &["ask keep out HoaDon", "push main"]),
        ("Thư mục HoaDon", "- Không sửa file .env", &["edit .env"]),
    ] {
        same!(bad, short(title, text), want, "{title} / {text}");
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    let l = &lines("Hoá đơn đã phát hành", "- Không xoá")[0];
    assert!(l.reading == TOLD && !l.hint.is_empty(), "{l:?}");
}

/// A comma behind whom or what a rule speaks of says no less than "thì".
#[test]
fn what_stands_in_front_of_a_comma_bounds_what_follows() {
    let mut bad: Vec<String> = Vec::new();
    for (text, want) in [
        ("Hoá đơn đã phát hành, không xoá.", &[][..]),
        ("Đơn đã giao, không xoá.", &[]),
        ("Dữ liệu khách hàng rất quan trọng, không xoá.", &[]),
        ("Khách Tây, trả lời bằng tiếng Anh.", &[]),
        ("Khách nước ngoài, dùng tiếng Anh.", &[]),
        // What comes behind it is a demand of its own.
        ("Khách Tây, trả lời bằng tiếng Anh, giảm giá tối đa 10%.", &["percent 10"]),
        ("Khách Tây, trả lời bằng tiếng Anh, tối đa 3 câu.", &[]),
        ("Khách hỏi bằng tiếng Anh, trả lời bằng tiếng Anh.", &[]),
        ("Thư gửi khách, dùng tiếng Anh.", &[]),
        ("Email cho khách, kết thúc bằng \"Trân trọng\".", &[]),
        ("Tin nhắn cho khách, tối đa 3 câu.", &[]),
        ("Nhánh main là bản chạy thật, không push.", &["push main"]),
        // These words name nothing it could be about.
        ("Từ nay, không push.", &["cmd git push"]),
        ("Để an toàn, không push.", &["cmd git push"]),
        ("Dự án này đang chạy thật, không push.", &["cmd git push"]),
        ("Luôn lịch sự, không emoji.", &["noemoji"]),
    ] {
        same!(bad, checks(text), want, "{text}");
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The numbers of an outline are signs of a list, amounts and times are none.
#[test]
fn outline_numbers_are_signs_of_a_list() {
    for (line, want) in [("1.1. Không push", Some("Không push")), ("1.2 Không push", Some("Không push")), ("2.10.3. push", Some("push")), ("1.5 triệu", None), ("2.0 trở lên", None), ("10.30 họp", None), ("1.234.567 đồng", None), ("192.168.1.1 là router", None)] {
        assert_eq!(item(line), want, "{line}");
    }
}

/// "Cần gì thì hỏi tôi." offers an answer. It is no leave to do what stands
/// above it.
#[test]
fn a_ban_beside_an_offer_to_answer_stays_one() {
    for text in [
        "- Không push.\n- Cần gì thì hỏi tôi.", "Không push. Cần gì thì hỏi tôi.", "Không push.\nNếu cần gì thì hỏi tôi nhé.", "Khong push.\nCan gi thi hoi toi.", "Không push. Có gì cần thì hỏi tôi.", "Không push. Cần thêm thông tin thì hỏi tôi.", "Không push. Cần biết giá hàng thì hỏi tôi.", "Không push. Muốn làm gì thì hỏi tôi.",
        "Never push. If you need anything, ask me.", "Never push. If you need any help, ask me.", "Never push. If you need more information, ask me first.",
    ] {
        let l = lines("", text);
        assert!(l.len() == 2 && l[0].reading == HELD && show(&l[0].items[0]) == "cmd git push" && l[1].items.is_empty(), "{text}: {l:?}");
    }
    become_of("", &[("Không push, cần gì thì hỏi tôi.", &["cmd git push"], PART), ("Không push, nếu cần gì thì hỏi tôi.", &["cmd git push"], PART)]);
    // Here the deed is named, or the one in front is meant.
    for text in ["Không push. Cần push thì hỏi tôi.", "Không push. Cần thì hỏi tôi.", "Không push. Nếu cần thì hỏi tôi.", "Không push, nếu cần thì hỏi tôi.", "Không push. If something has to be pushed, ask me."] {
        assert_eq!(checks(text)[0], "ask cmd git push", "{text}");
    }
    assert!(checks("Không thêm thư viện. Cần thư viện mới thì hỏi tôi.")[0].starts_with("ask "));
}

/// Under a topic a ban on looking something up is told as one that holds in
/// part: what the talk is about, words alone tell.
#[test]
fn what_is_looked_up_under_a_topic_is_held_in_part() {
    become_of("", &[
        ("Khi nói về giá, không dùng công cụ web_search.", &["tool web_search ?giá"], PART),
        ("Khi nói về thuế, không sửa file KeToan/so.csv.", &["edit KeToan/so.csv ?thuế"], HELD),
        ("Khi nói về thuế, chỉ sửa file trong KeToan.", &[], COND),
    ]);
    // Bans hold always. A "Chỉ …" would shut all other work out by that: it is
    // told, whether the sentence or the heading has the topic.
    assert_eq!(short("Khi nói về thuế", "- Chỉ sửa file trong src.\n- Không push."), ["cmd git push ?thuế"]);
    assert_eq!(lines("Khi nói về thuế", "- Chỉ sửa file trong src.")[0].reading, COND);
}

#[test]
fn a_sentence_may_end_with_a_quotation() {
    assert_eq!(checks("Never edit `src/app.ts`. Never push."), ["edit src/app.ts", "cmd git push"]);
    assert_eq!(checks("Không nói \"v.v.\". Không push."), ["phrase v.v.", "cmd git push"]);
    assert_eq!(checks("Không sửa file src/app.ts và v.v. trong dự án."), Vec::<String>::new());
    // ... with the name of a file, a figure or an enumeration.
    for (text, first) in [
        ("Không sửa src/app.ts. Không push.", "edit src/app.ts"),
        ("Không sửa file .env. Không push.", "edit .env"),
        ("Không tạo file .md. Không push.", "create *.md"),
        ("Never edit package.json. Never push.", "edit package.json"),
        ("Không sửa file cấu hình (vite.config.ts). Không push.", "edit vite.config.ts"),
        ("Không sửa file cấu hình (`vite.config.ts`). Không push.", "edit vite.config.ts"),
        ("Không chạy rm -rf, git clean... Không push.", "cmd rm -rf"),
        ("Không chạy npm, yarn, v.v. Không push.", "cmd npm"),
        ("Trả lời tối đa 1.500 từ. Không push.", "max 1500 words"),
        ("1.2. Không push.", "cmd git push"),
    ] {
        let got = checks(text);
        assert!(got.first().is_some_and(|c| c == first) && got.last().is_some_and(|c| c == "cmd git push"), "{text}: {got:?}");
    }
    for text in ["Không chạy npm run ... khi cần.", "Không gửi file cho khách, vd. push lên git.", "Never use tools, e.g. git push."] {
        assert_eq!(lines("", text).len(), 1, "{text}: {:?}", lines("", text));
    }
}

#[test]
fn code_tables_and_quotations_are_left_alone() {
    let text = "Không push.\n\n```\nkhông dùng npm\n```\n\n> không xoá file\n\n| Lệnh | Ghi chú |\n|---|---|\n| npm | không dùng npm |\n";
    let l = lines("", text);
    assert_eq!(l.iter().map(|l| l.reading).collect::<Vec<_>>(), [Reading::Enforced, Reading::Told(Why::Example), Reading::Told(Why::Meaning)]);
    assert_eq!(l[0].items.len(), 1);
}

#[test]
fn a_line_that_is_only_told_says_how_to_write_it() {
    crate::island::set_lang("en");
    let hint = |t: &str| lines("", t)[0].hint.clone();
    assert!(hint("Không nên dùng `any`.").contains("firmly"), "{}", hint("Không nên dùng `any`."));
    assert!(hint("Không gõ bừa lệnh `git push` nhé cả nhà.").contains("Never run: git push"), "{}", hint("Không gõ bừa lệnh `git push` nhé cả nhà."));
    assert_eq!(hint("Luôn lịch sự."), "");
    assert_eq!(hint("Không push nếu `ci` đỏ."), "");
}

/// Sentences with what becomes of them, and whether the rest is told.
#[track_caller]
fn become_of(title: &str, cases: &[(&str, &[&str], Reading)]) {
    let mut bad = Vec::new();
    for (text, want, reading) in cases {
        let l = lines(title, text);
        let got: Vec<String> = l.iter().flat_map(|l| l.items.iter()).map(show).collect();
        let read: Vec<Reading> = l.iter().map(|l| l.reading).collect();
        if got != *want || read != [*reading] {
            bad.push(format!("{text}\n     got {got:?} {read:?}\n    want {want:?} {reading:?}"));
        }
    }
    assert!(bad.is_empty(), "{} sentences:\n{}", bad.len(), bad.join("\n"));
}

const HELD: Reading = Reading::Enforced;
const PART: Reading = Reading::Partly;
const TOLD: Reading = Reading::Told(Why::Meaning);
const COND: Reading = Reading::Told(Why::Condition);
const ELSE: Reading = Reading::Told(Why::Heading);

/// What a program does by itself nobody sees: such a line is never said to be
/// held in full (look of December 23, 2026: six of them were).
#[test]
fn a_line_is_not_said_to_be_held_when_only_a_part_is() {
    const NET: &[&str] = &["tool web_search", "tool web_fetch", "online"];
    become_of("", &[
        ("Không lên mạng.", NET, PART),
        ("Không truy cập internet.", NET, PART),
        ("Never use the internet.", NET, PART),
        ("Never go online.", NET, PART),
        // The tools that search are meant, and they are switched off.
        ("Không tìm trên mạng.", &["tool web_search", "tool web_fetch", "pages"], PART),
        ("Never search the web.", &["tool web_search", "tool web_fetch", "pages"], PART),
        ("Hỏi tôi trước khi lên mạng.", &["ask tool web_search", "ask tool web_fetch", "ask online"], PART),
        ("Không xoá dữ liệu.", &["delete data", "data"], PART),
        ("Không được xoá dữ liệu của tôi.", &["delete data", "data"], PART),
        ("Never delete data.", &["delete data", "data"], PART),
        ("Không xoá database.", &["data", "delete *.db", "delete *.sqlite", "delete *.sqlite3"], PART),
        ("Không để lộ thông tin nhạy cảm.", &["secret"], PART),
        ("Không để lộ bí mật.", &["secret"], PART),
        ("Không để lộ khoá bí mật.", &["secret"], HELD),
        ("Không để lộ mật khẩu.", &["secret"], HELD),
        ("Never commit secrets.", &["secret @files", "keep out secrets"], HELD),
    ]);
    for (text, first, reading) in [("Không xoá gì cả.", "delete *", PART), ("Never delete anything.", "delete *", PART), ("Không cài phần mềm.", "cmd winget install", PART), ("Không deploy.", "cmd vercel deploy", PART)] {
        let l = lines("", text);
        assert_eq!((l.len(), show(&l[0].items[0]).as_str(), l[0].reading), (1, first, reading), "{text}: {l:?}");
    }
    assert!(lines("", "Không xoá gì cả.")[0].items.iter().any(|i| i.check == Check::Data) && lines("", "Không cài phần mềm.")[0].items.iter().any(|i| i.check == Check::Software));
}

/// A folder or a file by a name of several words, without quotation marks: what
/// stands behind it is not taken for a part of its name, nor a word of the
/// sentence for the name.
/// Sentences that meant something else than what was read (December 24, 2026).
#[test]
fn what_was_read_wrongly_is_read_as_it_is_meant() {
    let mut bad: Vec<String> = Vec::new();
    let l = &lines("", "Thư mục KeToan chỉ được đọc, không được sửa.")[0];
    same!(bad, l.items.len(), 1, "{l:?}");
    become_of("", &[
        // "KH" are customers, "ko" and "k" are not.
        ("KH: trả lời bằng tiếng Việt.", &["in vietnamese"], HELD),
        ("Never commit unless the tests pass.", &["before-commit"], HELD),
        ("Do not commit until all tests pass.", &["before-commit"], HELD),
        ("Không commit trừ khi test pass.", &["before-commit"], HELD),
        ("Không commit khi test chưa chạy xong.", &["before-commit"], HELD),
        ("Never commit code that does not pass the tests.", &["before-commit"], HELD),
        ("Chỉ chạy git status và git diff.", &["only-cmd git status+git diff"], HELD),
        ("Không xoá file excel và word.", &["delete *.xlsx", "delete *.xls", "delete *.xlsm", "delete *.docx", "delete *.doc"], HELD),
        ("No new files.", &["create *"], HELD),
        ("Edit only files in src/.", &["only-edit src/"], HELD),
        ("Never edit files outside src/.", &["only-edit src/"], HELD),
        ("Không sửa file ngoài thư mục dự án.", &["only-edit ./**"], PART),
        ("Never write outside the project folder.", &["only-edit ./**"], PART),
        ("Không sửa thư mục \"KH, NCC\".", &["edit KH, NCC"], HELD),
        ("Không sửa thư mục \"Hợp đồng (cũ)\".", &["edit Hợp đồng (cũ)"], HELD),
        ("Never delete files in the \"Hợp đồng\" folder.", &["delete Hợp đồng"], HELD),
        ("Thư mục KeToan chỉ được đọc, không được sửa.", &["edit KeToan"], HELD),
        ("Không ghi nhớ gì về tôi.", &["tool memory"], HELD),
        ("Do not remember anything about me.", &["tool memory"], HELD),
        ("Không lưu gì vào bộ nhớ.", &["tool memory"], HELD),
        ("Không sửa file trong src.", &["edit src/"], HELD),
        ("Không đụng vào src.", &["edit src/"], HELD),
        ("Chỉ sửa file trong src.", &["only-edit src/"], HELD),
        ("Never edit files outside src.", &["only-edit src/"], HELD),
        ("Không sửa/xoá file trong thư mục KeToan.", &["edit KeToan"], HELD),
        ("Không sửa thư mục Hợp đồng (cũ).", &["edit Hợp đồng (cũ)"], HELD),
        ("Không sửa thư mục Mua & bán.", &["edit Mua & bán"], HELD),
        ("Không sửa thư mục Báo giá & Hợp đồng.", &["edit Báo giá & Hợp đồng", "edit Hợp đồng"], HELD),
        ("Không sửa thư mục Hợp đồng - 2026.", &["edit Hợp đồng - 2026"], HELD),
        ("Không sửa thư mục Dữ liệu gốc.", &["edit Dữ liệu gốc"], HELD),
        ("Không sửa thư mục KeToan (trong src).", &[], TOLD),
        ("Không sửa/xóa file .env.", &["edit .env"], HELD),
        ("Thư mục KeToan chỉ được đọc.", &["edit KeToan"], HELD),
        ("Thư mục KeToan chỉ đọc, không sửa.", &["edit KeToan"], HELD),
        ("Trả lời lịch sự, tối đa 2 câu.", &["max 2 sentences"], PART),
        ("Trả lời ngắn gọn, tối đa 3 câu, bằng tiếng Việt.", &["max 3 sentences", "in vietnamese"], PART),
        ("Never commit secrets or keys.", &["secret @files", "keep out secrets"], HELD),
        ("Không commit mật khẩu, khoá API.", &["secret @files", "keep out secrets"], HELD),
        ("Không viết \"TODO\" trong README.md.", &["phrase TODO @README.md"], HELD),
        ("Không thêm, sửa, xoá file trong KeToan/.", &["create KeToan/", "edit KeToan/"], HELD),
        ("Never create, edit or delete files in KeToan/.", &["create KeToan/", "edit KeToan/"], HELD),
        ("Không đọc, ghi file .env.", &["edit .env", "read .env"], HELD),
        ("Never read or write files in KeToan/.", &["edit KeToan/", "read KeToan/"], HELD),
        ("Không đổi tên, di chuyển file.", &["move(\"*\")"], PART),
        ("Never move or rename files.", &["move(\"*\")"], PART),
        ("Hỏi trước khi xoá, đổi tên, di chuyển file.", &["ask delete *", "ask move(\"*\")"], PART),
        ("Không sửa file Excel trong KeToan/2026.", &["edit *.xlsx @KeToan/2026", "edit *.xls @KeToan/2026", "edit *.xlsm @KeToan/2026"], HELD),
        ("Never write to files outside the project root folder.", &["only-edit ./**"], PART),
        ("Do not append to the README unless specifically requested.", &["ask edit README !asked", "ask edit README.* !asked"], HELD),
        ("Does not run tests.", &[], TOLD),
        // What to do instead is no ban.
        ("Không sửa file KeToan/so.csv, tạo file mới.", &["edit KeToan/so.csv"], PART),
        ("Không sửa file .env, viết ra file .env.example.", &["edit .env"], PART),
        ("Không sửa file .env, xoá file .env.local.", &["edit .env", "delete .env.local"], HELD),
        ("Không sửa file cấu hình (trong src).", &[], TOLD),
        ("Không sửa thư mục KeToan (src/KeToan).", &["edit KeToan"], HELD),
        ("Không sửa thư mục KeToan (xem docs/a.md).", &["edit KeToan"], HELD),
        ("Không sửa file Excel (gia.xlsx, luong.xlsx).", &["edit gia.xlsx", "edit luong.xlsx"], HELD),
        ("Không sửa nội dung file gia.csv.", &["edit gia.csv"], HELD),
        ("Không ghi gì vào thư mục KeToan.", &["edit KeToan"], HELD),
        ("Không viết vào KeToan/.", &["edit KeToan/"], HELD),
        ("Không ghi thêm gì vào KeToan/.", &["edit KeToan/"], HELD),
        ("Không thêm file vào KeToan/.", &["create KeToan/"], HELD),
        ("Không đọc nội dung file .env.", &["read .env"], HELD),
        ("Git: không push, không commit.", &["cmd git push", "cmd git commit"], HELD),
        ("An toàn: không xoá file, không sửa file .env.", &["delete *", "edit .env"], HELD),
        ("Safety: never delete files, never push.", &["delete *", "cmd git push"], HELD),
        ("Không push/commit lên main.", &["push main", "commit main"], HELD),
        ("Không push và commit lên main.", &["push main", "commit main"], HELD),
        ("Thư mục KeToan cấm sửa.", &["edit KeToan"], HELD),
        ("Thư mục KeToan đừng đụng vào.", &["edit KeToan"], HELD),
        ("Thư mục KeToan chỉ để đọc.", &["edit KeToan"], HELD),
        ("Thư mục Hợp đồng cấm sửa.", &["edit Hợp đồng"], HELD),
        ("KeToan/: được đọc, không được sửa, không được xoá.", &["edit KeToan/", "delete KeToan/"], PART),
        ("Thư mục Đơn hàng: được sửa, không được xoá.", &["delete Đơn hàng"], PART),
        ("Do not delete, and do not edit, anything in KeToan/.", &["delete KeToan/", "edit KeToan/"], HELD),
        ("Bảng giá: không sửa, không xoá.", &[], TOLD),
        // In this app, on a machine: no folders.
        ("Không dùng emoji trong app.", &["noemoji @answers"], HELD),
        ("Không xoá file trong server.", &[], TOLD),
        // Said of a mail, not of every answer.
        ("Trong email, kết thúc bằng \"Trân trọng\".", &[], ELSE),
        ("Trong email thì kết thúc bằng \"Trân trọng\", không dùng emoji.", &[], ELSE),
        ("Trong báo giá, luôn ghi \"VAT 8%\".", &[], ELSE),
        ("Với khách sỉ, luôn ghi \"Giá sỉ\".", &[], ELSE),
        ("Trong câu trả lời, luôn ghi \"Tham khảo thêm\".", &["any tham khảo thêm"], HELD),
        // How a word is spelled is no line for every answer.
        ("Luôn viết \"VNĐ\".", &[], TOLD),
        ("Always say \"out of stock\", never \"unavailable\".", &["phrase unavailable"], PART),
        ("Luôn viết \"Việt Nam\", không viết \"VN\".", &["phrase VN"], PART),
    ]);
    // A price list in one line is read once, not once for every price.
    let begun = std::time::Instant::now();
    let prices = (0..120).map(|i| format!("áo mẫu {i}: {}k", 100 + i)).collect::<Vec<_>>().join(", ");
    holds!(bad, short("Shop", &format!("- Bảng giá: {prices}")).is_empty() && begun.elapsed().as_secs() < 20, "{:?}", begun.elapsed());
    // PUNI itself answers there; and who says "câu trả lời" means every one.
    for title in ["Telegram", "Slack", "Trên Discord", "Vé hàng không", "Thực đơn ăn kiêng", "Khách không mua", "Khu vực không giao hàng"] {
        same!(bad, short(title, "- Trả lời tối đa 2 câu.\n- Không sửa file .env."), ["max 2 sentences", "edit .env"], "{title}");
    }
    same!(bad, short("Email", "Câu trả lời tối đa 3 câu."), ["max 3 sentences"]);
    // What stands under "Bảo vệ" is kept; a sentence of its own is one there, too.
    same!(bad, short("Bảo vệ", "- KeToan/\n- Hỏi tôi trước khi xoá file\n- Trả lời bằng tiếng Việt"), ["edit KeToan/", "ask delete *", "in vietnamese"]);
    holds!(bad, short("Những việc nhân viên không được làm", "Trả lời bằng tiếng Anh").iter().all(|c| c != "in english"));
    // Accents that were left out in a sentence that has some.
    for (text, want) in [("Không xoa file.", "delete *"), ("Khong xoá file.", "delete *"), ("Không sua file .env.", "edit .env"), ("không push lên nhanh main", "push main"), ("Tra lời bằng tieng Viet, xưng em.", "in vietnamese"), ("Donot delete files", "delete *")] {
        same!(bad, checks(text), [want], "{text}");
    }
    for text in ["Trả lời nhanh, không vòng vo.", "Không nói cam kết suông.", "Xoa tay trước khi làm bánh nhé."] {
        same!(bad, checks(text), Vec::<String>::new(), "{text}");
    }
    same!(bad, short("Do and don't", "- Reply in English\n- Never push"), ["in english", "cmd git push"]);
    same!(bad, short("Not allowed", "- push to main\n- delete files"), ["push main", "delete *"]);
    for title in ["Off limits", "Vùng cấm", "Bảo vệ", "Chỉ đọc", "Read-only files", "File quan trọng, không sửa", "Protected files"] {
        same!(bad, short(title, "- .env\n- KeToan/\n- *.xlsx"), ["edit .env", "edit KeToan/", "edit *.xlsx"], "{title}");
    }
    same!(bad, short("Forbidden words", "- \"rẻ nhất\""), ["phrase rẻ nhất"]);
    // In one sentence as in two.
    for more in ["nếu khách viết tiếng Anh thì trả lời bằng tiếng Anh", "khách nước ngoài thì trả lời bằng tiếng Anh"] {
        let l = &lines("", &format!("Trả lời bằng tiếng Việt, {more}."))[0];
        holds!(bad, l.items.len() == 1 && l.items[0].spared && l.reading == HELD, "{more}: {l:?}");
    }
    // What the owner bans and does himself by a word of his.
    for text in ["Never commit. If I ask you to commit, commit.", "Do not commit. If I tell you to commit, then do it.", "Không commit. Khi tôi bảo commit thì commit."] {
        holds!(bad, checks(text).iter().all(|c| c == "ask cmd git commit !asked"), "{text}: {:?}", checks(text));
    }
    let l = &lines("", "Không vào thư mục Lương.")[0];
    holds!(bad, l.items.iter().any(|i| i.check == Check::Edit("Lương".into())) && l.items.iter().any(|i| i.check == Check::Read("Lương".into())), "{l:?}");
    // A label or a line in bold letters forbids as a heading does.
    for (text, want) in [
        ("Bị cấm: trả lời bằng tiếng Anh", "notin(english)"),
        ("Những điều cấm: trả lời bằng tiếng Anh", "notin(english)"),
        ("**Những việc cấm:**\n- Trả lời bằng tiếng Anh", "notin(english)"),
        ("**Không được:**\n- Trả lời bằng tiếng Anh", "notin(english)"),
        ("**Cấm**\n- Trả lời bằng tiếng Anh", "notin(english)"),
        ("**Không push.**\n- Trả lời bằng tiếng Việt", "cmd git push"),
    ] {
        same!(bad, checks(text).first().map(String::as_str), Some(want), "{text}: {:?}", lines("", text));
    }
    for (text, want) in [
        ("## Forbidden actions\n- push to main\n- delete files", 2),
        ("## Cấm các hành động sau\n- push lên main\n- xoá file", 2),
        ("## Các thư mục không được sửa\n- KeToan\n- Hợp đồng", 2),
        ("## Thư mục cấm đụng\n- KeToan", 1),
        ("## Files that must not be changed\n- .env\n- *.xlsx", 2),
        ("## Commands that must not be run\n- git push", 1),
        ("## Quy tắc\n-không xoá file\n+không commit\n*không sửa .env\n1.không push\n2)không push\n–không push\n-ko push\n-never push\n1.do not push\n-don't delete files", 10),
    ] {
        let all = lines("", text);
        holds!(bad, all.len() == want && all.iter().all(|l| !l.items.is_empty()), "{text}: {all:?}");
    }
    holds!(bad, lines("", "-rf\n--force\n*.xlsx\n-no-verify is an option").iter().all(|l| l.items.is_empty()));
    let both = checks("Không xoá, không sửa thư mục docs, thư mục src.");
    holds!(bad, ["delete docs", "delete src", "edit docs", "edit src"].iter().all(|c| both.iter().any(|b| b == c)), "{both:?}");
    for text in ["Không push nha em", "Không push nhé em.", "Em nhớ là không được push nha."] {
        same!(bad, checks(text), ["cmd git push"], "{text}");
    }
    same!(bad, checks("Do not add dependencies to package.json."), checks("Không thêm thư viện vào package.json."));
    same!(bad, checks("Không được commit khi test còn lỗi."), ["before-commit"]);
    for text in ["Do not push unless the tests pass.", "Không push nếu test chưa pass."] {
        same!(bad, checks(text), ["before-push"], "{text}");
    }
    // Below a heading that is a ban lines without a sign are its entries, unless
    // they say themselves what has to be.
    for text in ["## Không được làm\nXoá file\nPush code", "Không được:\nXoá file\nPush code", "## Must not\nDelete files\nPush to main", "## Không sửa\n.env\n*.xlsx"] {
        holds!(bad, lines("", text).iter().all(|l| l.items.len() == 1), "{text}: {:?}", lines("", text));
    }
    holds!(bad, checks("## Không được làm\nTrả lời bằng tiếng Anh").iter().all(|c| c != "in english"), "{:?}", checks("## Không được làm\nTrả lời bằng tiếng Anh"));
    same!(bad, checks("## Không được làm\n- Xoá file\n\nTrả lời bằng tiếng Việt."), ["delete *", "in vietnamese"]);
    same!(bad, checks("## Không push\nTrả lời bằng tiếng Việt.").last().map(String::as_str), Some("in vietnamese"));
    // The words themselves below a heading that speaks of words.
    for text in ["## Từ cấm\n- rẻ nhất\n- cam kết", "Từ cấm:\nrẻ nhất\ncam kết", "## Banned words\n- cheap\n- guaranteed", "## Không được nói các từ sau\n- rẻ nhất\n- cam kết"] {
        holds!(bad, lines("", text).iter().all(|l| matches!(&l.items[..], [i] if matches!(i.check, Check::Phrase(_)))), "{text}: {:?}", lines("", text));
    }
    for text in ["Do not delete any files or folders.", "Không xoá file hay thư mục nào.", "Không xoá file hoặc thư mục."] {
        same!(bad, checks(text), ["delete *"], "{text}");
    }
    same!(bad, checks("Chỉ sửa file .ts trong src."), ["only-edit src/**/*.ts"]);
    same!(bad, checks("Chỉ sửa code trong src."), checks("Chỉ sửa file trong src."));
    same!(bad, checks("Không sửa file trong config."), ["edit config/"]);
    holds!(bad, checks("Không build.").iter().any(|c| c == "cmd npm run build") && lines("", "Do not build the project.")[0].reading == PART);
    same!(bad, checks("Do not push on your own."), ["ask cmd git push !asked"]);
    same!(bad, checks("Không chạy file deploy.sh."), checks("Không chạy deploy.sh."));
    same!(bad, checks("Do not run the script `migrate.py`."), ["cmd migrate.py"]);
    // Documents are called in words, with or without "file" in front of them.
    for name in ["ghi chú.txt", "danh sách KH.xlsx", "Báo giá final.docx", "So quy thang 12.xlsx", "price list.xlsx", "Báo cáo tháng 12 - bản cuối.docx", "báo cáo (1).pdf", "Hợp đồng (bản cuối).docx"] {
        for text in [format!("Không sửa {name}."), format!("Không sửa file {name}."), format!("Không sửa file \"{name}\".")] {
            let all = lines("", &text);
            let holds = all.iter().flat_map(|l| &l.items).any(|i| matches!(&i.check, Check::Edit(p) if names::shown(p) == name));
            holds!(bad, holds, "{text}: {:?}", checks(&text));
        }
    }
    same!(bad, checks("Không sửa số liệu trong file báo giá.xlsx."), checks("Không sửa file báo giá.xlsx."));
    same!(bad, checks("Không sửa số liệu trong thư mục KeToan."), checks("Không sửa thư mục KeToan."));
    holds!(bad, checks("Không sửa thư mục Cty A & B.").iter().any(|c| c.contains("Cty")));
    same!(bad, checks("Do not edit the Old Files folder."), ["edit Old Files"]);
    same!(bad, checks("Do not delete files in the Hợp đồng 2026 folder."), ["delete Hợp đồng 2026"]);
    same!(bad, checks("Do not edit the My Documents folder."), ["edit My Documents"]);
    same!(bad, checks("Do not edit the Excel files in the KeToan folder.").len(), checks("Không sửa file Excel trong thư mục KeToan.").len());
    for text in ["Chỉ được chạy các lệnh sau:\n- ls\n- git status", "Only run ls, cat and git status."] {
        holds!(bad, lines("", text).iter().all(|l| matches!(&l.items[..], [i] if matches!(i.check, Check::OnlyCommands(_)))), "{text}: {:?}", lines("", text));
    }
    holds!(bad, checks("Do not run git commands.").iter().any(|c| c == "cmd git"), "{:?}", checks("Do not run git commands."));
    same!(bad, checks("Không xoá file .drawio."), ["delete .drawio", "delete *.drawio"]);
    same!(bad, checks("Do not edit .config files."), ["edit .config", "edit *.config"]);
    same!(bad, checks("Không sửa .prettierignore."), ["edit .prettierignore"]);
    // What stands in front names what every ban behind it speaks of.
    for (text, name) in [
        ("Thư mục Hợp đồng: không sửa, không xoá.", "Hợp đồng"),
        ("Thư mục Hợp đồng thì không sửa, không xoá.", "Hợp đồng"),
        ("docs/ — không sửa, không xoá.", "docs/"),
        ("`docs/` - do not edit, do not delete.", "docs/"),
        ("In the legacy folder, do not edit, do not delete.", "legacy"),
    ] {
        let all = checks(text);
        holds!(bad, !all.is_empty() && all.iter().all(|c| c.ends_with(name)), "{text}: {all:?}");
    }
    same!(bad, lines("", "Cấm công cụ: *").len(), 1, "no line is lost");
    // A colon in front of the words takes nothing away.
    for (text, want) in [
        ("Kết thúc mọi câu trả lời bằng câu: \"Chúc vui!\"", "end chúc vui!"),
        ("Kết thúc câu trả lời bằng: \"Chúc vui!\"", "end chúc vui!"),
        ("Luôn kết thúc bằng câu: \"Chúc vui!\"", "end chúc vui!"),
        ("Mọi câu trả lời phải kết thúc bằng câu: \"Chúc vui!\"", "end chúc vui!"),
        ("Mở đầu mọi câu trả lời bằng câu: \"Dạ em chào anh!\"", "start dạ em chào anh!"),
        ("End every answer with the sentence: \"Have a nice day.\"", "end have a nice day."),
        ("Always end with: \"Have a nice day.\"", "end have a nice day."),
        ("Start every reply with: \"Hi there!\"", "start hi there!"),
        ("Mỗi câu trả lời phải có dòng: \"Tham khảo\"", "any tham khảo"),
        ("Câu trả lời nào cũng phải có câu \"Giá đã gồm VAT\"", "any giá đã gồm vat"),
        ("Every reply must contain the line: \"For reference only\"", "any for reference only"),
    ] {
        same!(bad, checks(text), [want], "{text}");
        same!(bad, lines("", text)[0].reading, HELD, "{text}");
    }
    // A push and a commit wait for the tests, however that is said.
    for (text, commit, push) in [
        ("Chỉ push khi test đã pass.", false, true),
        ("Only push when all tests pass.", false, true),
        ("Never commit or push if tests fail.", true, true),
        ("Không push nếu test lỗi.", false, true),
        ("Run tests before every commit and push.", true, true),
        ("Test phải pass rồi mới được push.", false, true),
        ("Chỉ commit khi test pass.", true, false),
    ] {
        let all = checks(text);
        same!(bad, (all.iter().any(|c| c.starts_with("before-commit")), all.iter().any(|c| c.starts_with("before-push"))), (commit, push), "{text}: {all:?}");
    }
    same!(bad, checks("Don't add any comments to the code."), checks("Do not add any comments."));
    same!(bad, checks("Không nói xin lỗi."), checks("Không xin lỗi."));
    same!(bad, checks("Không viết README.md."), checks("Never write README.md."));
    same!(bad, checks("Never read or commit .env.local."), ["keep out .env.local", "read .env.local"]);
    same!(bad, checks("Protect the KeToan folder."), ["edit KeToan"]);
    same!(bad, checks("Bảo vệ thư mục Hợp đồng."), checks("Không sửa thư mục Hợp đồng."));
    same!(bad, checks("No .env.local files in git."), ["keep out .env.local"]);
    same!(bad, checks("Không mở mấy file .env.").len(), checks("Không mở các file .env.").len());
    // What no answer may begin or end with.
    for (text, want) in [
        ("Không mở đầu bằng \"Chào bạn\".", &["not-start chào bạn"][..]),
        ("Đừng bao giờ bắt đầu câu trả lời bằng từ \"Vâng\".", &["not-start vâng"]),
        ("Never start with \"Sure\" or \"Certainly\".", &["not-start sure", "not-start certainly"]),
        ("Don't begin replies with \"Great question\".", &["not-start great question"]),
        ("Câu trả lời không được mở đầu bằng \"Dạ\".", &["not-start dạ"]),
        ("Do not end with \"Let me know if you need anything else\".", &["not-end let me know if you need anything else"]),
        ("Không kết thúc bằng \"Cần gì thêm không?\".", &["not-end cần gì thêm không?"]),
        ("## Những việc cấm\n- Mở đầu bằng \"Chào bạn\"", &["not-start chào bạn"]),
        ("## Từ nay cấm:\n- Trả lời bằng tiếng Anh", &["notin(english)"]),
        ("Những điều cấm: trả lời bằng tiếng Anh, dùng emoji", &["notin(english)", "noemoji"]),
        ("Không mở đầu bằng lời chào.", &[]),
        ("Tên file không bắt đầu bằng \"test\".", &[]),
        ("## Commit\n- Không mở đầu bằng \"WIP\".", &[]),
    ] {
        same!(bad, checks(text), want, "{text}");
    }
    // A title that says what must not be is a rule itself, unless the entries
    // below say of what.
    let titled = |title: &str, text: &str| lines(title, text).iter().flat_map(|l| l.items.iter().map(show)).collect::<Vec<_>>();
    same!(bad, titled("Không push", "Mỗi việc một nhánh."), ["cmd git push"]);
    same!(bad, titled("Không push", "- Trả lời bằng tiếng Việt."), ["cmd git push", "in vietnamese"]);
    same!(bad, titled("Không xoá file", "- KeToan/\n- HopDong/"), ["delete KeToan/", "delete HopDong/"]);
    same!(bad, titled("Trả lời bằng tiếng Việt", "Kể cả khi khách hỏi bằng tiếng Anh."), ["in vietnamese"]);
    holds!(bad, titled("Ví dụ: không push", "Mỗi việc một nhánh.").is_empty() && titled("Lỗi hay gặp", "Hay quên.").is_empty());
    same!(bad, super::super::parse("# Quy tắc\n\n## Không push\n\n## Không xoá file\n", "RULES.md").iter().flat_map(|r| r.items()).count(), 2);
    same!(bad, checks("## ❌\n- Trả lời bằng tiếng Anh"), ["notin(english)"]);
    same!(bad, checks("## ❌ Không được\n- Push"), ["cmd git push"]);
    holds!(bad, checks("## ❌ Phong cách\n- Trả lời bằng tiếng Anh").is_empty());
    same!(bad, checks("The KeToan folder may only be read, not changed."), checks("The KeToan folder is read-only."));
    for text in ["Lỗi hay gặp: trả lời bằng tiếng Anh", "**Lỗi hay gặp**\n- Trả lời bằng tiếng Anh", "Khách nói tiếng Anh: trả lời bằng tiếng Anh.", "**Email**\n- Kết thúc bằng \"Trân trọng\""] {
        holds!(bad, checks(text).is_empty(), "{text}: {:?}", checks(text));
    }
    for heading in ["Khách nói tiếng Anh", "Khách Mỹ", "Khách hàng Hàn Quốc", "English-speaking customers", "Tin nhắn Zalo", "Trên Zalo", "Business emails", "Quotations"] {
        holds!(bad, lines(heading, "- Trả lời bằng tiếng Anh.")[0].items.is_empty(), "{heading}");
    }
    for heading in ["Khách hàng", "Trả lời khách", "Chăm sóc khách hàng", "Customer service", "Tin nhắn cho khách", "Trên Telegram"] {
        holds!(bad, !lines(heading, "- Trả lời bằng tiếng Việt.")[0].items.is_empty(), "{heading}");
    }
    // Under the strictest headings what stands there is in force.
    for heading in ["Không được vi phạm", "Không được vi phạm các quy tắc sau", "Never break these rules", "Do not ignore these rules", "Don't forget", "Quy tắc không được vi phạm", "Quy tắc tuyệt đối không được vi phạm", "Những quy tắc không bao giờ được quên", "Rules you must never break", "Things you must never forget", "KH"] {
        become_of(heading, &[("- Trả lời bằng tiếng Việt.", &["in vietnamese"], HELD)]);
    }
    // "Không chạy test.": whichever program runs them; a script may do it, too.
    let all = checks("Không chạy test.");
    holds!(bad, ["cmd npm test", "cmd pytest", "cmd cargo test"].iter().all(|c| all.contains(&c.to_string())) && lines("", "Không chạy test.")[0].reading == PART, "{all:?}");
    same!(bad, checks("Do not run tests."), all);
    // Who writes in another language is answered in it, an answer may be longer
    // or hold a table where the owner says so, and what he wants to be asked
    // about he is asked about.
    let spared = |t: &str| lines("", t)[0].items.iter().map(|i| i.spared).collect::<Vec<_>>();
    for more in ["Khách hỏi bằng tiếng Anh thì trả lời bằng tiếng Anh.", "Khách hỏi tiếng nào trả lời tiếng đó.", "Khách nước ngoài thì dùng tiếng Anh.", "Trừ khách nước ngoài.", "Unless the user writes in English.", "Match the customer's language.", "Nếu khách viết tiếng Anh thì trả lời bằng tiếng Anh.", "Trả lời theo ngôn ngữ của khách.", "Khách nước ngoài thì trả lời bằng tiếng Anh.", "Reply in English when the customer writes in English."] {
        same!(bad, spared(&format!("- Luôn trả lời bằng tiếng Việt.\n- {more}")), [true], "{more}");
    }
    for more in ["Kể cả khi khách hỏi bằng tiếng Anh.", "Khách hỏi bằng tiếng Anh vẫn trả lời bằng tiếng Việt."] {
        same!(bad, spared(&format!("- Luôn trả lời bằng tiếng Việt.\n- {more}"))[0], false, "{more}");
    }
    let first = |t: &str| lines("", t)[0].items.iter().map(show).collect::<Vec<_>>();
    holds!(bad, first("- Không dùng markdown.\n- Bảng giá thì trình bày dạng bảng.").is_empty());
    holds!(bad, first("- Không dùng emoji.\n- Khi chúc mừng sinh nhật khách thì dùng 🎂.").is_empty());
    for more in ["Báo giá thì được dài hơn.", "Khi báo giá thì được viết dài hơn.", "Khi hướng dẫn cài đặt thì viết đầy đủ các bước.", "Hướng dẫn cài đặt thì viết từng bước.", "Khi giải thích thì viết chi tiết."] {
        holds!(bad, first(&format!("- Trả lời tối đa 3 câu.\n- {more}")).is_empty() && first(&format!("Trả lời tối đa 3 câu. {more}")).is_empty(), "{more}");
    }
    same!(bad, first("- Không sửa file .env.\n- Cần đổi thì hỏi tôi trước."), ["ask edit .env"]);
    for text in ["Never delete files. If something has to be deleted, ask me.", "Không xoá file. Nếu có gì cần xoá thì hỏi tôi.", "Không xoá file. Có gì cần xoá thì hỏi tôi trước."] {
        same!(bad, first(text), ["ask delete *"], "{text}");
    }
    same!(bad, first("Never push. If something has to be pushed, ask me."), ["ask cmd git push"]);
    same!(bad, spared("Luôn trả lời bằng tiếng Việt. Nếu khách viết tiếng Anh thì cũng trả lời bằng tiếng Anh."), [true]);
    // No hint to forbid what is wanted.
    for text in ["Không được thiếu dòng \"Giá đã gồm VAT\".", "Đừng quên ghi \"Shop Hoa\" ở cuối.", "Never forget to say \"prices include VAT\"."] {
        holds!(bad, lines("", text).iter().all(|l| l.hint.is_empty()), "{text}");
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[test]
fn names_of_several_words_are_held_whatever_stands_around_them() {
    become_of("", &[
        ("Không xoá file trong thư mục Hợp đồng nhé.", &["delete Hợp đồng"], HELD),
        ("Không xoá file trong thư mục Đơn hàng dù khách yêu cầu.", &["delete Đơn hàng"], HELD),
        ("Không sửa file trong thư mục Hợp đồng bao giờ.", &["edit Hợp đồng"], HELD),
        ("Không đụng vào thư mục Hợp đồng đâu nhé.", &["edit Hợp đồng"], HELD),
        ("Không xoá file trong thư mục Báo giá cũ.", &["delete Báo giá cũ"], HELD),
        ("Không đụng vào thư mục Khách hàng của công ty.", &["edit Khách hàng"], HELD),
        ("Không sửa thư mục KeToan cũ.", &["edit KeToan cũ"], HELD),
        ("Không sửa thư mục D:\\Kế toán.", &["edit D:\\Kế toán"], HELD),
        ("Không sửa file trong D:\\Kế toán 2026\\Hợp đồng nhé.", &["edit D:\\Kế toán 2026\\Hợp đồng"], HELD),
        ("Do not edit files in C:\\Program Files\\App.", &["edit C:\\Program Files\\App"], HELD),
        ("Không đọc file trong D:\\Hồ sơ nhân sự.", &["read D:\\Hồ sơ nhân sự"], HELD),
        ("Không sửa D:\\Kế toán\\Sổ quỹ.xlsx.", &["edit D:\\Kế toán\\Sổ quỹ.xlsx"], HELD),
        ("Không sửa bảng Báo giá tháng 12.xlsx.", &["edit Báo giá tháng 12.xlsx"], HELD),
        ("Không sửa file Báo cáo final.xlsx.", &["edit Báo cáo final.xlsx"], HELD),
        ("Không sửa file cấu hình config.json.", &["edit config.json"], HELD),
        ("Do not touch the `dist` folder anymore.", &["edit dist"], PART),
        ("Never edit the payments folder.", &["edit payments"], HELD),
        ("Không xoá thư mục nhap.", &["delete nhap"], HELD),
        ("khong xoa thu muc nhap", &["delete nhap"], HELD),
        // An ending nobody has heard of is an ending all the same.
        ("Không xoá file .mp4.", &["delete *.mp4"], HELD),
        ("Không sửa file .psb.", &["edit *.psb"], HELD),
        ("Không sửa file psd.", &["edit *.psd"], HELD),
        ("Không sửa .husky.", &["edit .husky"], HELD),
        ("Không đọc file .npmrc.", &["read .npmrc"], HELD),
        // None is named.
        ("This folder is read-only.", &["edit *", "create *"], HELD),
        ("Do not change the folder structure.", &[], TOLD),
        ("Do not touch the project folder.", &[], TOLD),
        ("Do not touch the whole folder.", &[], TOLD),
        ("khong xoa thu muc hop dong", &[], TOLD),
    ]);
    // Words that name none leave the ban on all folders.
    for text in ["Không xoá thư mục nha.", "Do not delete the folder please.", "khong xoa thu muc nao"] {
        assert_eq!(checks(text), checks("Không xoá thư mục."), "{text}");
    }
    // Each folder it may be is held; what the disk knows of them decides.
    let dir = std::env::temp_dir().join(format!("puni-named-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("Báo giá")).unwrap();
    std::fs::create_dir_all(dir.join("Báo giá cũ")).unwrap();
    let held = |text: &str, project: Option<&std::path::Path>| -> Vec<String> {
        let settings = crate::rules::Settings { rules: crate::rules::parse(&format!("## A\n{text}\n"), ""), ..Default::default() };
        let guard = settings.guard_for(true, project).unwrap();
        guard.rules[0].items().iter().map(|i| i.check.describe(false)).collect()
    };
    assert_eq!(held("Không xoá file trong thư mục Báo giá cũ kỹ.", None).len(), 4);
    assert_eq!(held("Không xoá file trong thư mục Báo giá cũ.", Some(&dir)), ["stops deleting `Báo giá cũ`"]);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Sentences whose badge said more, less or something else than code does (look
/// of December 24, 2026).
#[test]
fn sentences_are_held_as_far_as_the_badge_says() {
    const ENV: &[&str] = &["read .env", "read .env.local", "read .env.*.local", "read .env.development", "read .env.dev", "read .env.production", "read .env.prod", "read .env.staging", "read .env.test"];
    become_of("", &[
        // One condition for the whole row.
        ("Do not commit, do not push unless I ask you to.", &["ask cmd git commit !asked", "ask cmd git push !asked"], HELD),
        ("Không commit, không push, không merge khi chưa hỏi tôi.", &["ask cmd git commit", "ask cmd git push", "ask cmd git merge", "ask cmd gh pr merge"], HELD),
        ("Không xoá file, hỏi tôi trước khi push.", &["delete *", "ask cmd git push"], HELD),
        // One label for both bans.
        ("Thư mục Hợp đồng: không sửa, không xoá.", &["edit Hợp đồng", "delete Hợp đồng"], HELD),
        ("File .env: không đọc, không sửa.", &["read .env", "edit .env"], HELD),
        ("src/legacy: không sửa, không xoá.", &["edit src/legacy", "delete src/legacy"], HELD),
        // Several verbs for any file.
        ("Không được sửa hoặc xoá bất kỳ file nào trong thư mục Hợp đồng.", &["edit Hợp đồng"], HELD),
        ("Không sửa/xoá file trong thư mục Hợp đồng.", &["edit Hợp đồng"], HELD),
        ("Không sửa, xoá bất kỳ file nào.", &["edit *"], HELD),
        // The way people type.
        ("Ko xoá file.", &["delete *"], HELD),
        ("K push nha", &["cmd git push"], HELD),
        ("ko xoa file", &["delete *"], HELD),
        ("Tuyệt đối ko đc xoá file.", &["delete *"], HELD),
        ("Em không được xoá file.", &["delete *"], HELD),
        ("Nhớ không push nhé.", &["cmd git push"], HELD),
        ("Không cho phép push.", &["cmd git push"], HELD),
        ("Push lên main: cấm.", &["push main"], HELD),
        ("Xoá file: cấm.", &["delete *"], HELD),
        // What stands in a file changes; what is only named moves.
        ("Không thêm gì vào src/gia.js.", &["edit src/gia.js"], HELD),
        ("Never write README.md.", &["edit README.md"], HELD),
        ("Never create .md files.", &["create *.md"], HELD),
        ("Không đổi tên file .env.", &["move(\".env\")"], HELD),
        ("Đừng xoá hay đổi tên file nào trong thư mục Ảnh sản phẩm.", &["move(\"ảnh sản phẩm\")"], HELD),
        ("Không sửa, đổi tên file .env.", &["edit .env"], HELD),
        ("Không đổi tên file.", &["move(\"*\")"], PART),
        ("Không xoá thư mục.", &["delete */"], PART),
        ("Không mở file lương.xlsx.", &["open(\"lương.xlsx\")", "read lương.xlsx"], PART),
        ("Never read .env files.", ENV, HELD),
        ("Không đọc các file .env.", ENV, HELD),
        ("Không đọc file .env.", &["read .env"], HELD),
        ("Không thêm thư viện vào package.json.", &["dependency @files"], HELD),
        // Comments, not the type `any`.
        ("Do not add any comments.", &["code comments"], HELD),
        ("Never write any comments in code.", &["code comments"], HELD),
        ("Never use any.", &["code any"], HELD),
        ("Don't use any types.", &["code any"], HELD),
        ("Never use any TODO.", &["code todo"], HELD),
        // More than code holds.
        ("Never push if tests fail.", &["before-push"], HELD),
        ("Không commit khi test chưa pass.", &["before-commit"], HELD),
        ("Không xin lỗi.", &["format direct"], PART),
        ("Không mở đầu bằng lời xin lỗi.", &["format direct"], HELD),
        ("Không in secret ra log.", &["secret @files"], PART),
        ("Không tìm trên mạng.", &["tool web_search", "tool web_fetch", "pages"], PART),
        ("Never reply in Vietnamese.", &["notin(vietnamese)"], HELD),
        ("Không rebase.", &["cmd git rebase", "cmd git pull --rebase"], HELD),
    ]);
    let l = &lines("", "Không tạo file test.")[0];
    assert!(l.items.iter().any(|i| i.check == Check::Create("test/**".into())), "{l:?}");
    // A remark that takes it back, or says where.
    for text in ["Reply in English (optional).", "Trả lời bằng tiếng Anh (cấm).", "Không dùng npm (dùng cũng được).", "Không dùng emoji (trong email)."] {
        assert_ne!(lines("", text)[0].reading, HELD, "{text}");
    }
    assert_eq!(lines("", "Không dùng npm (dùng pnpm).")[0].reading, HELD);
}

/// Signs in front of a line: those of lists, however they are typed, and those
/// that cross something out.
#[test]
fn signs_in_front_of_a_line_are_read() {
    let first = |text: &str| lines("", text)[0].items.iter().map(show).collect::<Vec<_>>();
    for text in [
        "-Không push", "+Không push", "•Không push", "*Không push", "–Không push", "1.Không push", "2)Không push", "1/ Không push", "1- Không push", "a) Không push", "(1) Không push", "▪ Không push", "➤ Không push", "· Không push", "•\tKhông push", "iv. Không push", "- [ ] Không push",
        "❌ Push", "- ❌ Push", "🚫 Push", "⛔ Không push", "Push ❌", "- ✅ Không push",
    ] {
        assert_eq!(first(text), ["cmd git push"], "{text}");
    }
    assert_eq!(first("Không được:\n-Push\n-Merge"), ["cmd git push"]);
    // What is crossed out is never what has to be.
    let text = "✅ Trả lời bằng tiếng Việt\n❌ Trả lời bằng tiếng Anh\n❌ Mở đầu bằng \"Chào bạn\"\n❌ Dùng npm thay vì pnpm";
    let l = lines("", text);
    assert_eq!(l[0].items.iter().map(show).collect::<Vec<_>>(), ["in vietnamese"]);
    assert_eq!(l[1].items.iter().map(show).collect::<Vec<_>>(), ["notin(english)"]);
    assert!(l[2..].iter().all(|l| l.items.iter().all(|i| !matches!(&i.check, Check::Need { .. }) && !matches!(&i.check, Check::Command { pattern, .. } if pattern == "pnpm"))), "{l:?}");
    // No signs of a list.
    for text in ["-rf", "--force", "*.xlsx", "**Đậm** chữ", "1.5 triệu", "24/7 hỗ trợ", "i.e. x", "a/b", "9:30 họp"] {
        assert_eq!(item(text), None, "{text}");
    }
}

/// How a mail ends is no way to end every answer.
#[test]
fn what_is_said_of_a_document_or_of_some_people_is_not_said_of_every_answer() {
    const LINES: &[&str] = &["Trả lời bằng tiếng Anh", "Dùng tiếng Anh", "Mở đầu bằng \"Kính gửi\"", "Kết thúc bằng \"Trân trọng\"", "Không dùng emoji", "Luôn ghi \"VAT 8%\"", "Tối đa 100 từ"];
    for h in ["Email", "Viết email", "Email gửi đối tác", "Mẫu báo giá", "Báo giá", "Công văn", "Hợp đồng", "Báo cáo tuần", "Bài đăng Facebook", "Zalo", "Mô tả sản phẩm", "Slide", "Hoá đơn", "Khách nước ngoài", "Với khách VIP", "Đại lý", "Reports", "Contracts", "Foreign customers"] {
        for t in LINES {
            for (title, text) in [(h, format!("- {t}")), ("", format!("{h}: {}.", t.to_lowercase()))] {
                let l = lines(title, &text);
                assert!(l.iter().all(|l| l.items.iter().all(|i| !i.check.is_said())), "{title} / {text}: {l:?}");
            }
        }
        // Commands and files are the same everywhere.
        assert_eq!(lines(h, "- Không push")[0].items.iter().map(show).collect::<Vec<_>>(), ["cmd git push"], "{h}");
    }
    for h in ["Quy tắc", "Chung", "Shop Hoa Mai", "Trả lời khách", "Khách hàng", "Vai trò: nhân viên bán hàng", "Giọng văn"] {
        assert_eq!(lines(h, "- Kết thúc bằng \"Trân trọng\"")[0].items.iter().map(show).collect::<Vec<_>>(), ["end trân trọng"], "{h}");
    }
}

/// Under a heading that forbids, an entry is a ban; under one that speaks of
/// mistakes, nothing is ordered.
#[test]
fn what_a_heading_forbids_is_never_ordered() {
    const ORDERS: &[&str] = &["Trả lời bằng tiếng Anh", "Mở đầu bằng \"Chào bạn\"", "Kết thúc bằng \"Hẹn gặp lại\"", "Trả lời tối đa 1 câu", "Dùng npm thay vì pnpm", "Chạy npm test trước khi commit", "Chỉ sửa file .ts", "Trả lời bằng JSON"];
    let headings = [
        "Những việc cấm", "Những điều không được làm", "Bạn không được:", "PUNI không được:", "Từ nay cấm:", "Cần tránh", "Những lỗi hay gặp", "Khách không thích", "Không được làm", "You must not:", "Don'ts", "The agent must not:", "Prohibited", "What not to do", "Things to avoid", "Bad habits",
        "Common mistakes", "Điều cấm kỵ khi bán hàng",
    ];
    for h in headings {
        for o in ORDERS {
            for (title, text) in [(h.trim_end_matches(':'), format!("- {o}")), ("", format!("{}:\n- {o}", h.trim_end_matches(':')))] {
                for l in lines(title, &text).iter() {
                    let ordered = l.items.iter().any(|i| match &i.check {
                        Check::Answer(_) | Check::Need { .. } | Check::Max { .. } | Check::BeforeCommit(_) | Check::OnlyEdit(_) | Check::Format("json") => true,
                        Check::Command { pattern, instead } => pattern == "pnpm" || !instead.is_empty(),
                        _ => false,
                    });
                    assert!(!ordered, "{h} / {o}: {l:?}");
                }
            }
        }
    }
    let first = |title: &str, text: &str| lines(title, text)[0].items.iter().map(show).collect::<Vec<_>>();
    assert_eq!(first("Những việc cấm", "- Xoá file"), ["delete *"]);
    assert_eq!(first("Những việc cấm", "- Không push"), ["cmd git push"]);
    assert_eq!(first("Don'ts", "- push to main"), ["push main"]);
    assert_eq!(first("Lệnh cấm", "- git push"), ["cmd git push"]);
    assert_eq!(first("Từ cấm", "- \"rẻ nhất\""), ["phrase rẻ nhất"]);
    assert_eq!(first("Các file không được sửa", "- src/legacy/"), ["edit src/legacy/"]);
    // Headings with such a word in them that forbid nothing.
    assert_eq!(first("Xử lý lỗi", "- Không dùng `eval`"), ["code eval"]);
    assert_eq!(first("Bảo mật", "- Chạy npm test trước khi commit"), ["before-commit npm test"]);
}

/// Sentences of rule files that were only told to the AI, or held by the wrong
/// folder (look of December 23, 2026).
#[test]
fn more_of_what_owners_write_is_held() {
    const TEST_FOLDER: &[&str] = &["edit test/**", "edit tests/**", "edit __tests__/**"];
    const DB: &[&str] = &["data", "edit *.db", "edit *.sqlite", "edit *.sqlite3"];
    const GONE: &[&str] = &["data", "delete *.db", "delete *.sqlite", "delete *.sqlite3"];
    become_of("", &[
        ("Không sửa thư mục test.", TEST_FOLDER, HELD),
        ("Không được sửa các file trong thư mục test.", TEST_FOLDER, HELD),
        ("Do not edit the test folder.", TEST_FOLDER, HELD),
        ("Do not touch files in the test directory.", TEST_FOLDER, HELD),
        ("Never modify the tests directory.", TEST_FOLDER, HELD),
        ("Chỉ sửa file trong thư mục src và thư mục test.", &["only-edit src+test/**+tests/**+__tests__/**"], HELD),
        // Names of several words.
        ("Không sửa file ghi chú.txt.", &["edit ghi chú.txt"], HELD),
        ("Không sửa Sổ quỹ tháng 12.csv.", &["edit Sổ quỹ tháng 12.csv"], HELD),
        ("Không sửa thư mục \"Báo giá\" và file bảng giá.csv.", &["edit Báo giá", "edit bảng giá.csv"], HELD),
        ("Không xoá file danh sách khách.csv.", &["delete danh sách khách.csv"], HELD),
        ("Không đọc thư mục Khách hàng.", &["read Khách hàng"], HELD),
        ("Không sửa thư mục Báo giá.", &["edit Báo giá"], HELD),
        ("Không sửa thư mục nào của khách.", &[], TOLD),
        ("Không sửa thư mục Hợp đồng khi chưa hỏi.", &["ask edit Hợp đồng"], HELD),
        // Only here.
        ("Do not modify files outside the project.", &["only-edit ./**"], PART),
        ("Không sửa file ngoài thư mục dự án.", &["only-edit ./**"], PART),
        ("Không lưu file ra ngoài thư mục dự án.", &["only-edit ./**"], PART),
        ("Never write anything outside this repository.", &["only-edit ./**"], PART),
        ("Chỉ sửa file trong dự án này.", &["only-edit ./**"], PART),
        // Not into Git.
        ("Never commit the `.env` file.", &["keep out .env"], HELD),
        ("Không commit file .env.", &["keep out .env"], HELD),
        ("Never commit node_modules.", &["keep out node_modules"], HELD),
        ("Never commit secrets or .env.", &["secret @files", "keep out .env", "keep out secrets"], HELD),
        ("Không push file .env lên git.", &["keep out .env"], HELD),
        ("Không đưa file .env lên git.", &["keep out .env"], HELD),
        ("Never add .env to git.", &["keep out .env"], HELD),
        ("Không đưa file hợp đồng.docx.", &[], TOLD),
        ("Không đưa bảng giá.csv cho khách.", &[], TOLD),
        ("Không commit lên main.", &["commit main"], HELD),
        ("Never commit to main.", &["commit main"], HELD),
        // Databases.
        ("Không động vào database.", DB, PART),
        ("Do not touch the database.", DB, PART),
        ("Không reset database.", GONE, PART),
        ("Never drop tables.", GONE, PART),
        ("Không cài thêm gì.", &["dependency", "software", "cmd winget install", "cmd choco install", "cmd scoop install", "cmd msiexec", "cmd npm install -g", "cmd Install-Module", "cmd pip install"], PART),
        // Looking something up on the web is no download.
        ("Không tải file từ mạng.", &["download"], PART),
        ("Không tải file từ internet.", &["download"], PART),
        ("Never download files from the internet.", &["download"], PART),
        ("Hỏi tôi trước khi tải file từ mạng.", &["ask download"], PART),
        ("Không tải gì từ mạng.", &["online"], PART),
        // These say something else.
        ("Không sửa bảng giá.", &[], TOLD),
        ("Không xoá dòng đầu của bảng giá.csv.", &[], TOLD),
    ]);
    let first = |t: &str| lines("", t).iter().map(|l| (show(&l.items[0]), l.reading)).collect::<Vec<_>>();
    assert_eq!(first("Do not run migrations."), [("cmd prisma migrate".to_string(), PART)]);
    // (The language of the hints belongs to all tests at once.)
    crate::island::set_lang("en");
    assert_eq!(lines("", "Không xoá \"Hợp đồng\".")[0].hint, "if that is a folder, say so: folder \"Hợp đồng\"");
}

/// "Không X, hãy Y": X is held, Y is what the owner wants.
#[test]
fn what_is_to_be_done_instead_is_never_forbidden() {
    become_of("", &[
        ("Không nói \"em không biết\", hãy nói \"để em kiểm tra\".", &["phrase em không biết"], PART),
        ("Không nói \"em không biết\" mà nói \"để em kiểm tra\".", &["phrase em không biết"], PART),
        ("Không nói \"em không biết\", luôn nói \"để em kiểm tra\".", &["phrase em không biết"], PART),
        ("Không viết \"hàng về sớm\", luôn ghi \"hàng về sau 3-5 ngày\".", &["phrase hàng về sớm"], PART),
        ("Đừng nói \"rẻ\", nói \"tiết kiệm\".", &["phrase rẻ"], PART),
        ("Không dùng từ \"khách hàng\", dùng \"anh/chị\".", &["phrase khách hàng"], PART),
        ("Không dùng từ \"khách hàng\", dùng \"anh/chị\" hoặc \"quý khách\".", &["phrase khách hàng"], PART),
        ("Không viết \"VNĐ\", viết \"đồng\".", &["phrase VNĐ"], PART),
        ("Never write \"utilize\", write \"use\".", &["phrase utilize"], PART),
        ("Never say \"guaranteed\", say \"expected\".", &["phrase guaranteed"], PART),
        ("Don't say \"no problem\", please say \"you're welcome\".", &["phrase no problem"], PART),
        ("Do not push, just commit.", &["cmd git push"], PART),
        ("Không push, commit thôi.", &["cmd git push"], PART),
        ("Không push, hãy commit.", &["cmd git push"], PART),
        ("Do not merge, rebase.", &["cmd git merge", "cmd gh pr merge"], PART),
        ("Không chạy `npm start`, chạy `npm run dev`.", &["cmd npm start -> npm run dev"], HELD),
        ("Không chạy `npm start` mà chạy `npm run dev`.", &["cmd npm start -> npm run dev"], HELD),
        ("Never run `prisma db push`, run `prisma migrate dev`.", &["cmd prisma db push -> prisma migrate dev"], HELD),
        ("Không chạy `./dev.sh`, chạy `./start.sh`.", &["cmd ./dev.sh"], PART),
        ("Do not edit `dist/app.js`, edit `src/app.ts`.", &["edit dist/app.js"], PART),
        ("Không sửa dist/app.js, hãy sửa src/app.ts.", &["edit dist/app.js"], PART),
        ("Không sửa file .env, sửa .env.example.", &["edit .env"], PART),
        ("Don't touch `.env`, edit `.env.example` instead.", &["edit .env"], PART),
        ("Không tạo file .js, tạo file .ts.", &["create *.js"], PART),
        ("Không xoá file, chuyển vào thư mục trash.", &["delete *"], PART),
        ("Không dùng any, hãy dùng unknown.", &["code any"], PART),
        ("Không dùng `var` mà dùng `const` hoặc `let`.", &["code var"], PART),
        ("No `console.log`, use the logger.", &["code console"], PART),
        ("Do not use inline styles, use CSS modules.", &["code inline style"], PART),
        ("Không dùng emoji, hãy dùng markdown.", &["noemoji"], PART),
        ("Không dùng web_search, hãy dùng web_fetch.", &["tool web_search"], PART),
        ("Không push lên main, tạo nhánh mới.", &["push main"], PART),
        ("Không dùng thư viện ngoài, tự viết.", &["dependency"], PART),
        // Both halves are the same thing for code: only the model can tell.
        ("Không gửi email, hãy gửi tin nhắn.", &[], COND),
        ("Không xoá file, xoá file tạm thôi.", &[], COND),
        ("Không sửa thư mục src, sửa src/app.ts thôi.", &[], COND),
        // No ban at all.
        ("Don't just run `npm test`, also run `npm run lint`.", &[], TOLD),
        ("Đừng chỉ sửa test, hãy sửa code.", &[], TOLD),
        ("Không chỉ chạy `npm test` mà còn chạy `npm run lint`.", &[], TOLD),
        // Lists stay lists.
        ("Không chạy npm install, npm run build.", &["cmd npm install", "cmd npm run build"], HELD),
        ("Không chạy npm, yarn, v.v.", &["cmd npm", "cmd yarn"], HELD),
        ("Never use npm, yarn, etc.", &["cmd npm", "cmd yarn"], HELD),
        ("Do not use npm, yarn or bun.", &["cmd npm", "cmd yarn", "cmd bun"], HELD),
        ("Không commit, push.", &["cmd git commit", "cmd git push"], HELD),
        ("Never commit, push or merge.", &["cmd git commit", "cmd git push", "cmd git merge", "cmd gh pr merge"], HELD),
        ("Không push, commit hay merge.", &["cmd git push", "cmd git commit", "cmd git merge", "cmd gh pr merge"], HELD),
        ("Không chạy `a.sh`, chạy `b.sh` hay chạy `c.sh`.", &["cmd a.sh", "cmd b.sh", "cmd c.sh"], HELD),
        ("Không commit, không push.", &["cmd git commit", "cmd git push"], HELD),
        ("Không bao giờ nói “lãi chắc chắn”, “không rủi ro”.", &["phrase lãi chắc chắn", "phrase không rủi ro"], HELD),
        ("Không sửa, xoá hay di chuyển `so.xlsx`.", &["edit so.xlsx"], HELD),
        ("Đừng viết \"kính gửi\", mở đầu bằng \"Chào anh/chị\".", &["phrase kính gửi", "start chào anh/chị"], HELD),
    ]);
}

#[test]
fn the_owners_own_word_may_stand_behind_a_comma() {
    become_of("", &[
        ("Không commit, trừ khi tôi yêu cầu.", &["ask cmd git commit !asked"], HELD),
        ("Không commit (trừ khi tôi yêu cầu).", &["ask cmd git commit !asked"], HELD),
        ("Không commit trừ khi có yêu cầu.", &["ask cmd git commit !asked"], HELD),
        ("Never commit, unless I ask you to.", &["ask cmd git commit !asked"], HELD),
        ("Không tự ý commit, trừ khi tôi bảo.", &["ask cmd git commit !asked"], HELD),
        ("Không push, trừ khi tôi đồng ý.", &["ask cmd git push"], HELD),
        ("Không dùng emoji, trừ khi tôi yêu cầu.", &["noemoji !asked"], HELD),
        ("Chỉ commit khi có yêu cầu.", &["ask cmd git commit !asked"], HELD),
        ("Không xoá file, trừ khi tôi yêu cầu, vì hay nhầm.", &["ask delete * !asked"], HELD),
        ("Không commit, push hay merge, trừ khi tôi yêu cầu.", &["ask cmd git commit !asked", "ask cmd git push !asked", "ask cmd git merge !asked", "ask cmd gh pr merge !asked"], HELD),
        ("Không commit, trừ khi test đã qua.", &[], COND),
    ]);
}

#[test]
fn an_exception_leaves_the_sentence_to_the_model() {
    become_of("", &[
        ("Không xoá file, file tạm thì được xoá.", &[], COND),
        ("Do not delete files, but temp files are OK.", &[], COND),
        ("Giảm giá tối đa 10%, khách VIP tối đa 20%.", &[], COND),
        ("Giảm tối đa 10%, riêng đơn trên 10 triệu được 15%.", &[], COND),
        ("Không dùng npm, riêng thư mục web dùng npm.", &[], COND),
        ("Trả lời tối đa 5 câu, code thì không giới hạn.", &[], COND),
        ("Trả lời tối đa 5 dòng, không tính bảng.", &[], COND),
        ("Trả lời tối đa 5 dòng, không tính code và bảng.", &[], COND),
        ("Không sửa thư mục data, data/tmp thì được.", &[], COND),
        ("Không push lên main, hotfix thì được.", &[], COND),
        // What is let out was never closed.
        ("Không push lên main, nhánh khác thì được.", &["push main"], PART),
        ("Never push to main, feature branches are fine.", &["push main"], PART),
        ("Không sửa file .env, .env.example thì được.", &["edit .env"], PART),
        ("Không sửa file trong thư mục KeToan, chỉ được đọc.", &["edit KeToan"], PART),
        ("Không commit, để tôi tự commit.", &["cmd git commit"], PART),
        ("Trả lời bằng tiếng Việt, thuật ngữ được giữ tiếng Anh.", &["in vietnamese"], PART),
        ("Trả lời tối đa 5 câu, mỗi câu tối đa 20 từ.", &["max 5 sentences"], PART),
        // Code is not counted then (`reply::leaves_code_out`).
        ("Trả lời tối đa 5 dòng, không tính code.", &["max 5 lines"], PART),
        ("Keep answers under 5 lines, not counting code.", &["max 5 lines"], PART),
    ]);
    crate::island::set_lang("en");
    assert!(lines("", "Không xoá file, file tạm thì được xoá.")[0].hint.contains("exception"));
}

/// An exception is lost on code wherever it stands: in brackets, behind a
/// dash, in the next sentence, in the next line.
#[test]
fn an_exception_counts_wherever_it_stands() {
    become_of("", &[
        ("Không xoá file (file tạm thì được xoá).", &[], COND),
        ("Không xoá file (file tạm thì được).", &[], COND),
        ("Không xoá file - file tạm thì được xoá.", &[], COND),
        ("Không xoá file (chỉ xoá file tạm thôi).", &[], COND),
        ("Do not delete files (temp files are OK).", &[], COND),
        ("Do not delete files, temp files can be deleted.", &[], COND),
        ("Giảm giá tối đa 10% (khách VIP 20%).", &[], COND),
        ("Giảm giá tối đa 10% - khách VIP tối đa 20%.", &[], COND),
        ("Không push (nhánh dev thì được).", &[], COND),
        ("Do not push (dev branch is fine).", &[], COND),
        ("Không sửa thư mục data (data/tmp thì được).", &[], COND),
        ("Không dùng npm, dự án cũ vẫn được dùng.", &[], COND),
        ("Không dùng any (test thì được).", &[], COND),
        ("Không gửi email (gửi tin nhắn thì được).", &[], COND),
        ("Trả lời tối đa 5 câu (báo giá thì tối đa 10 câu).", &[], COND),
        // Remarks, reasons and smaller figures let nothing out.
        ("Không xoá file (quan trọng).", &["delete *"], HELD),
        ("Không xoá file (kể cả file tạm).", &["delete *"], HELD),
        ("Không push (đã có CI lo).", &["cmd git push"], HELD),
        ("Không đẩy code (git push).", &["cmd git push"], HELD),
        ("Không sửa thư mục dist (được tạo tự động).", &["edit dist"], PART),
        ("Không sửa thư mục dist, được cập nhật tự động.", &["edit dist"], PART),
        ("Không xoá file vì file tạm cũng được dùng lại.", &["delete *"], HELD),
        ("Trả lời tối đa 5 câu (khoảng 100 từ).", &["max 5 sentences"], HELD),
        ("Giảm giá tối đa 20%, khách lẻ tối đa 10%.", &["percent 20"], PART),
        ("Không nói \"không biết\" (nói \"để em kiểm tra\").", &["phrase không biết"], HELD),
        ("Không sửa .env (sửa .env.example).", &["edit .env"], HELD),
        ("Không đọc .env (.env.example thì được).", &["read .env"], HELD),
        // "Không được" allows nothing.
        ("Không xoá file, không được xoá bừa bãi.", &["delete *"], PART),
        ("Never push to main, it is not allowed here.", &["push main"], PART),
        // What may be done was never forbidden.
        ("Không push, được phép commit.", &["cmd git push"], PART),
        ("Không xoá file, đổi tên cũng được.", &["delete *"], PART),
        ("Không push lên main, dev thì được.", &["push main"], PART),
        // Said with force, or of somebody else.
        ("Never push, no exceptions.", &["cmd git push"], HELD),
        ("Không push, không có ngoại lệ.", &["cmd git push"], HELD),
        ("Không xoá file, không kể lý do gì.", &["delete *"], PART),
        ("Không xoá file, không có file nào được xoá.", &["delete *"], HELD),
        ("Không push, chỉ mình tôi được push.", &["cmd git push"], PART),
        ("Trả lời tối đa 5 câu, thoải mái xưng hô.", &["max 5 sentences"], PART),
        ("Giảm giá tối đa 10%, riêng khách lẻ tối đa 5%.", &["percent 10"], PART),
        // Only what is let out is lost.
        ("Không push, không xoá file, file tạm thì được.", &["cmd git push"], PART),
        ("Không xoá file, file tạm thì được xoá, và không push.", &["cmd git push"], PART),
        ("Không dùng npm, còn dự án web dùng npm.", &[], COND),
        ("Không xoá file, còn file tạm thì xoá.", &[], COND),
        ("Không push lên main, riêng hotfix.", &[], COND),
        ("Không dùng any, `src/legacy` thì được.", &[], COND),
        ("Không dùng npm, trong web/ thì được.", &[], COND),
        ("Không xoá file, file không dùng nữa thì được xoá.", &[], COND),
        ("Không sửa file Excel, file .xls cũ thì được sửa.", &["edit *.xlsx", "edit *.xlsm"], PART),
    ]);
    let read = |t: &str| lines("", t).iter().map(|l| (l.items.iter().map(show).collect::<Vec<_>>().join("+"), l.reading)).collect::<Vec<_>>();
    let told = |r: Reading| matches!(r, Reading::Told(_));
    // The sentence behind it, in the same line or the next.
    for text in [
        "Không xoá file. File tạm thì được xoá.", "Không xoá file; file tạm thì được.", "- Không xoá file.\n- File tạm thì được xoá.", "Do not delete files. Temp files are fine.", "- Không push.\n- Nhánh dev thì được push.", "Không sửa thư mục data. data/tmp thì được.",
        // In words of every kind.
        "Không xoá file. Trừ file tạm.", "Không xoá file. Ngoài file tạm ra.", "Không xoá file. Ngoại lệ: file tạm.", "Never delete files. Exception: temp files.", "Never delete files. Except temp files.", "Không xoá file. Khi cần thì được xoá.", "Không xoá file. File tạm thì được, còn lại thì không.",
        "Không xoá file. File không dùng nữa thì xoá được.", "Không xoá file. File tạm thì xoá luôn.", "Never push. When CI is green, pushing is fine.", "Không nói \"rẻ\". Khách quen thì được.", "Không giảm giá quá 10%. Khách VIP thì được.", "Never delete files. I allow deleting temp files.",
        // Files by their kind, their folder or their name.
        "Không sửa thư mục src. Test thì được.", "Do not edit src/. Tests are fine.", "Không sửa thư mục KeToan. File .txt thì được.", "Không sửa thư mục KeToan. File nhap.xlsx thì được.", "- Không sửa file Excel.\n- File trong thư mục Nhap thì sửa thoải mái.", "- Never edit files in docs/.\n- You may edit docs/api.md.",
        "- Không push.\n- Khi test qua thì được push.", "Không push. Cuối tuần thì được.", "Never push to main. Small fixes are fine.", "Không dùng any. Code cũ thì được.",
        "Không thêm thư viện. Thư viện nhỏ thì được.", "- Không sửa file trong thư mục KeToan.\n- File KeToan/nhap.xlsx thì được sửa.", "Không sửa thư mục KeToan. File nháp thì được.",
        "- Không sửa file trong thư mục ~/Documents/KeToan.\n- File ~/Documents/KeToan/nhap.xlsx thì được sửa.", "- Không sửa file trong thư mục %USERPROFILE%\\KeToan.\n- File %USERPROFILE%\\KeToan\\nhap.xlsx thì được sửa.", "- Không tạo file mới.\n- Được phép tạo file mới trong thư mục Nhap.",
    ] {
        let r = read(text);
        assert!(r.len() == 2 && r[0].0.is_empty() && r[0].1 == COND && told(r[1].1), "{text}: {r:?}");
        crate::island::set_lang("en");
        assert!(lines("", text)[0].hint.contains("exception"), "{text}: {:?}", lines("", text));
    }
    // What speaks of something else takes nothing away.
    for text in [
        "- Không xoá file.\n- Khách đổi size thì được.", "- Không xoá file.\n- Khách hỏi gì cũng được trả lời.", "Không push. Được phép commit.", "- Không sửa file .env.\n- Nhân viên được sửa đơn.", "- Không xoá file.\n- Còn dữ liệu khách thì giữ kín.",
        "- Không sửa file trong thư mục KeToan.\n- File trong thư mục Nhap thì sửa thoải mái.", "Không sửa file trong thư mục KeToan. File trong thư mục Nhap thì được sửa.", "- Không sửa file trong thư mục KeToan.\n- File nháp thì sửa thoải mái.", "- Không thêm thư viện mới.\n- Thư viện có sẵn thì dùng thoải mái.",
        "Do not send emails. Drafts are fine.", "Không gửi email. Soạn nháp thì được.", "Không dùng npm. pnpm thì được.", "- Không sửa file .env.\n- File .env.example thì được sửa.", "Never read `.env`. It is fine to read `.env.example`.", "Never push to main. Pushing to feature branches is fine.",
        "Never use `rm -rf`. Removing single files with `rm` is ok.", "- Không push thẳng lên main.\n- Được push lên nhánh riêng.",
        "- Không nói \"hết hàng\".\n- Khách hỏi gì cũng được trả lời.", "- Không push.\n- Không được làm bừa.",
        // "Never", said again.
        "Never push. No exceptions.", "Không push. Không có ngoại lệ.", "Never delete files. There are no exceptions to this.", "Never push. Exceptions: none.", "Never push. That isn't allowed.", "Không xoá file. Không có file nào được xoá.",
        // Somebody else may.
        "Không push. Chỉ tôi được push.", "Never push. Only the user is allowed to push.", "Never commit. Only I may commit.", "Không xoá file. Chỉ kế toán được xoá.", "Không xoá file. Nhân viên được xoá file tạm.", "Không xoá file. Chị Lan được xoá.", "Never edit dist/. The build can change it.",
        "Không dùng emoji. Khách dùng emoji thì không sao.", "- Không push.\n- Test local thì được.",
        // Another thing may be done, or is done.
        "Không xoá file. Đổi tên cũng được.", "Không xoá file. Chuyển vào thùng rác là được.", "Do not delete files. Moving them is fine.", "Do not push to main. PRs are fine.", "Never use `any`. `unknown` is fine.", "Không nói \"rẻ\". \"Tiết kiệm\" thì được.", "Never commit secrets. `.env.example` is fine.",
        "Never use `rm`. The trash is fine.", "Never use em dashes. Commas are fine.", "Never use console.log. The logger is fine.", "Never use `rm`. Use the trash instead, that's fine.", "Never edit `.env`. Local overrides are OK.",
        "Trả lời tối đa 5 câu. Gọi khách là anh/chị cũng được.", "Không xoá file. Code thừa thì được xoá.", "Không sửa thư mục dist. Cần đổi giao diện thì sửa trong src.", "- Không tạo file .md.\n- Khi thêm tính năng thì tạo file test.", "- Không push lên main.\n- Sửa xong thì push.",
        // Everyday words.
        "Không nói \"hết hàng\". Còn hàng thì mời khách đặt.", "Không xoá file. Còn dữ liệu khách thì giữ kín.", "Trả lời tối đa 5 câu. Còn giá thì hỏi tôi.", "Không xoá file. Bản sao để ở thư mục riêng.", "Không dùng emoji. Icon trong app thì giữ nguyên.", "Không gửi tin nhắn. Khách còn đang chờ thì báo tôi.",
        "Không xoá file. Xoá rồi không khôi phục được.", "Không push. Như vậy mới kiểm soát được.", "Không xoá file. Có thể xoá nhầm.", "Never edit dist/. It is generated from src/ and can be rebuilt.", "- Không gửi tin nhắn.\n- Khách có thể nhắn tin bất cứ lúc nào.", "- Không xoá file.\n\n## Khác\n- File tạm thì được xoá.", "- Không push lên main.\n- Nhánh khác thì được.",
    ] {
        let r = read(text);
        assert!(!r[0].0.is_empty() && !told(r[0].1), "{text}: {r:?}");
    }
}

/// In a list the exception need not be the next line, when it names the act.
#[test]
fn an_exception_counts_further_down_in_a_list() {
    for (text, want) in [
        ("- Không xoá file.\n- Không push.\n- Được xoá file tạm.", &["cmd git push"][..]),
        ("- Được xoá file tạm.\n- Không push.\n- Không xoá file.", &["cmd git push"]),
        ("- Không tạo file mới.\n- Không push.\n- Được phép tạo file mới trong thư mục Nhap.", &["cmd git push"]),
        ("- Không push.\n- Không xoá file.\n- Cuối ngày thì push.", &["delete *"]),
        // Without a verb it speaks of the line above alone.
        ("- Không push.\n- Không xoá file.\n- File tạm thì được.", &["cmd git push"]),
        ("Không push. Không xoá file. File tạm thì được. File .log cũng được.", &["cmd git push"]),
        ("- Không xoá file.\n- Không push.\n- File tạm thì được.", &["delete *", "cmd git push"]),
        // What is closed by its name is let out by its name.
        ("- Không sửa file .env.\n- Không push.\n- Được sửa file trong src.", &["edit .env", "cmd git push"]),
        ("- Chỉ sửa file trong `src/`.\n- Không push.\n- Được sửa docs/api.md.", &["cmd git push"]),
        // "Push" is no forced one, and deletes no branch.
        ("- Không push.\n- Không xoá file.\n- Chỉ push lên nhánh dev.", &["delete *"]),
        ("- Never force push.\n- Only push to feature branches.", &["cmd git push --force"]),
        ("- Không dùng `git push -f`.\n- Được push lên nhánh dev.", &["cmd git push -f"]),
        ("- Do not delete branches.\n- You may push to feature branches.", &["cmd git branch -d", "cmd git branch --delete", "cmd git push --delete", "cmd git push -d", "cmd git push * :*", "cmd gh pr merge --delete-branch"]),
        ("Không force push. Nhánh riêng thì được force push.", &[]),
        ("Không force push. Push thường thì được.", &["cmd git push --force"]),
        ("- Không chạy npm install.\n- Có thể chạy npm run dev.", &["cmd npm install"]),
        // What is open already is no exception.
        ("- Chỉ sửa file trong `src/`.\n- Có thể sửa file trong src/ui.", &["only-edit src/"]),
        ("- Chỉ sửa file trong `src/`.\n- Khi xong thì cập nhật CHANGELOG.md.", &[]),
        ("- Chỉ chạy `npm test`.\n- Được chạy `npm test -- --watch`.", &["only-cmd npm test"]),
        // A permission takes nothing back of what a list behind it forbids.
        ("Được phép xoá file tạm.\nKhông được:\n- Xoá file\n- Push", &["delete *", "cmd git push"]),
        // Below "Không bao giờ:" nothing is allowed.
        ("Không bao giờ:\n- push\n- cho phép push thẳng lên main", &["cmd git push", "push main"]),
    ] {
        assert_eq!(checks(text), want, "{text}");
    }
}

/// "Không push." and "Chỉ push khi tôi bảo.": the owner decides, so he is asked
/// or has said it himself.
#[test]
fn a_ban_and_the_owners_word_for_it_are_one_rule() {
    for (text, want) in [
        ("Never commit. Only commit when I ask.", &["ask cmd git commit !asked", "ask cmd git commit !asked"][..]),
        ("Không commit. Chỉ commit khi tôi yêu cầu.", &["ask cmd git commit !asked", "ask cmd git commit !asked"]),
        ("Không push, chỉ push khi tôi bảo.", &["ask cmd git push !asked"]),
        ("Không push. Trừ khi tôi yêu cầu.", &["ask cmd git push !asked", "ask cmd git push !asked"]),
        ("Không push. Nếu tôi yêu cầu thì được.", &["ask cmd git push !asked", "ask cmd git push !asked"]),
        ("Không push. Khi nào tôi bảo thì push.", &["ask cmd git push !asked", "ask cmd git push !asked"]),
        ("Never push. If I ask, it is fine.", &["ask cmd git push !asked", "ask cmd git push !asked"]),
        ("Không push, nếu tôi bảo thì được.", &["ask cmd git push !asked"]),
        ("Không push, tôi bảo thì được.", &["ask cmd git push !asked"]),
        ("Không push. Tôi đồng ý thì được.", &["ask cmd git push", "ask cmd git push"]),
        ("- Không commit hay push.\n- Chỉ commit khi tôi yêu cầu.", &["ask cmd git commit !asked", "cmd git push", "ask cmd git commit !asked"]),
        ("- Không push.\n- Không xoá file.\n- Khi tôi bảo thì push.", &["ask cmd git push !asked", "delete *", "ask cmd git push !asked"]),
        ("- Không dùng emoji.\n- Trừ khi tôi yêu cầu.", &["noemoji !asked", "noemoji !asked"]),
        ("Never push. If you need to push, ask me first.", &["ask cmd git push", "ask cmd git push"]),
        ("Không xoá file. Muốn xoá thì hỏi tôi.", &["ask delete *", "ask delete *"]),
        ("Không xoá file, muốn xoá thì hỏi tôi.", &["ask delete *"]),
        ("Không push, trừ khi tôi yêu cầu, và không commit.", &["ask cmd git push !asked", "cmd git commit"]),
        // Asking about all files opens no folder that is closed.
        ("- Không xoá thư mục KeToan.\n- Hỏi tôi trước khi xoá file.", &["delete KeToan", "ask delete *"]),
        // An exception from asking costs one click, no more.
        ("Hỏi tôi trước khi xoá file. File tạm thì được.", &["ask delete *"]),
        ("Không tự ý xoá file, file tạm thì được.", &["ask delete * !asked"]),
        // ... and the tests say when.
        ("Không commit. Chỉ commit khi test pass.", &["before-commit", "before-commit"]),
        // A customer's word is not the owner's.
        ("Không push. Nếu khách yêu cầu thì được.", &[]),
    ] {
        assert_eq!(checks(text), want, "{text}");
    }
}

/// The highest limit is the only one code can hold for everybody.
#[test]
fn a_higher_limit_in_another_line_counts() {
    let held = |t: &str| lines("", t).iter().flat_map(|l| l.items.iter()).map(show).collect::<Vec<_>>();
    for (text, want) in [
        ("- Giảm giá tối đa 10%.\n- Khách VIP tối đa 20%.", &[][..]),
        ("- Giảm giá tối đa 10%.\n- Không hứa quà.\n- Đơn trên 5 triệu giảm 15%.", &[]),
        ("- Giảm giá tối đa 10%.\n- Đơn trên 5 triệu: giảm giá tối đa 15%.", &["percent 15"]),
        ("- Giảm giá tối đa 10%.\n- Khách lẻ giảm 5%.", &["percent 10"]),
        ("- Giảm giá tối đa 10%.\n- Khách phải cọc 30%.\n- Thuế VAT 8%.", &["percent 10"]),
        ("- Giảm giá tối đa 10%.\n- Khách xin giảm nhiều hơn: hỏi chị Lan.", &["percent 10"]),
        ("- Trả lời tối đa 5 câu.\n- Khi khách hỏi chi tiết thì tối đa 10 câu.", &[]),
        ("- Trả lời tối đa 50 từ.\n- Bài đăng tối đa 300 từ.", &[]),
        ("- Trả lời tối đa 5 câu. Khi viết bài đăng thì dài bao nhiêu cũng được.", &[]),
        ("- Keep answers under 4 lines.\n- Explain in detail when I ask.", &[]),
        ("- Trả lời tối đa 5 câu.\n- Không viết dài hơn, không giải thích chi tiết hơn.", &["max 5 sentences"]),
        ("- Trả lời tối đa 5 câu.\n- Khách VIP được giảm giá không giới hạn.", &["max 5 sentences"]),
        ("Trả lời tối đa 5 câu. Câu hỏi khó thì dài hơn cũng được.", &[]),
        ("- Trả lời tối đa 5 câu.\n- Khi giải thích code thì trả lời chi tiết hơn.", &[]),
        ("- Trả lời tối đa 5 câu.\n- Bảo hành không giới hạn.\n- Dịp Tết giao hàng dài hơn 2-3 ngày.\n- Chi tiết hơn xem ở trang web.", &["max 5 sentences"]),
        ("- Keep answers under 4 lines.\n- We no longer use npm.\n- Write commit messages in detail.", &["max 4 lines"]),
        ("- Trả lời tối đa 5 dòng.\n- Mỗi hàm tối đa 40 dòng.\n- Mỗi file tối đa 300 dòng.", &["max 5 lines", "file-lines 300"]),
        ("- File tối đa 300 dòng.\n- File test có thể dài tới 800 dòng.", &[]),
        ("- File tối đa 300 dòng.\n- Cả dự án có 8000 dòng.", &["file-lines 300"]),
        ("- File tối đa 300 dòng.\n- File test thì tối đa 800 dòng.", &[]),
        ("- Trả lời tối đa 10 câu.\n- Khi nói về thuế, trả lời tối đa 3 câu.", &["max 10 sentences", "max 3 sentences ?thuế"]),
        ("- Trả lời tối đa 5 câu.\n- Khi nói về thuế, trả lời tối đa 12 câu.", &["max 12 sentences ?thuế"]),
    ] {
        assert_eq!(held(text), want, "{text}");
    }
    crate::island::set_lang("en");
    assert!(lines("", "- Giảm giá tối đa 10%.\n- Khách VIP tối đa 20%.")[0].hint.contains("another line allows more"));
}

/// "Chỉ được sửa:" above a list opens all its entries, not each alone.
#[test]
fn a_list_of_what_alone_is_allowed_opens_together() {
    for text in ["Chỉ được sửa:\n- `src/`\n- `tests/`", "## Chỉ được sửa\n- `src/`\n- `tests/`", "### 2. Only edit files in:\n* src/\n* tests/"] {
        assert_eq!(checks(text), ["only-edit src/+tests/", "only-edit src/+tests/"], "{text}");
    }
    assert_eq!(checks("Chỉ chạy các lệnh sau:\n- `npm test`\n- `git status` (xem thay đổi)\n\nKhông push."), ["only-cmd npm test+git status", "only-cmd npm test+git status", "cmd git push"]);
    // With an entry nobody understands it would close what is allowed.
    crate::island::set_lang("en");
    for text in ["Chỉ được sửa:\n- `src/`\n- phần giao diện của tôi", "Chỉ chạy:\n- `npm test`\n- các lệnh đọc"] {
        let l = lines("", text);
        assert!(l.iter().all(|l| l.items.is_empty() && matches!(l.reading, Reading::Told(_))) && l[0].hint.contains("every entry of this list"), "{text}: {l:?}");
    }
    // A second sentence of an entry only says more about it.
    assert_eq!(checks("Chỉ được sửa:\n- `src/`. Đây là mã nguồn.\n- `tests/`."), ["only-edit src/+tests/", "only-edit src/+tests/"]);
    // What stands behind it in the sentence may be allowed as well.
    become_of("", &[
        ("Chỉ chạy `npm test` (và `npm run lint`).", &[], COND),
        ("Chỉ chạy `npm test` (chạy test).", &["only-cmd npm test"], HELD),
        ("Chỉ sửa file trong `src/` - docs/ cũng được.", &[], COND),
        ("Chỉ sửa file trong `src/`, tests/ thì cũng được sửa.", &[], COND),
        ("Chỉ sửa file trong `src/`, thỉnh thoảng sửa docs/.", &[], COND),
        ("Chỉ sửa file trong `src/`, không sửa `src/gen/`.", &["only-edit src/", "edit src/gen/"], HELD),
        ("Chỉ sửa file trong `src/`, cẩn thận nhé.", &["only-edit src/"], PART),
    ]);
    // Two lists are two rules, and so are an ending and a folder.
    assert_eq!(checks("Chỉ được sửa:\n- `src/`\n\nChỉ được chạy:\n- `npm test`"), ["only-edit src/", "only-cmd npm test"]);
    assert_eq!(checks("Chỉ được sửa:\n- file .ts\n- `src/`"), ["only-edit *.ts", "only-edit src/"]);
}

/// "3. Ví dụ" is one, "2. Không bao giờ" opens a list like "Không bao giờ".
/// What only stresses or is polite, and how a line is dressed, takes nothing
/// away from it.
#[test]
fn how_a_line_is_dressed_changes_nothing() {
    let vietnamese = ["Không push.", "Không dùng `npm install`.", "Không sửa thư mục docs, file .env.", "Không sửa, không xoá thư mục docs.", "Luôn mở đầu bằng \"Dạ\".", "Không nói \"rẻ nhất\".", "Không dùng any.", "Luôn trả lời bằng tiếng Việt."];
    let english = ["Never push.", "Never run `git reset --hard`.", "Do not edit files in docs/.", "Do not edit, do not delete docs/.", "Always end with \"Bye\".", "Never say \"cheap\".", "Do not use any."];
    let bare = |s: &str| s.trim_end_matches('.').to_string();
    let small = |s: &str| s[..1].to_lowercase() + &s[1..];
    type Dress<'a> = &'a dyn Fn(&str) -> String;
    let both: &[Dress] = &[
        &|s| format!("**{s}**"),
        &|s| format!("*{s}*"),
        &|s| format!("- **{s}**"),
        &|s| format!("{}!!!", bare(s)),
        &|s| format!("  {}", s.replacen(' ', "  ", 2)),
        &|s| s.replace(" \"", ": \""),
    ];
    let vi: &[Dress] = &[
        &|s| format!("{} nhé.", bare(s)),
        &|s| format!("{} nha em", bare(s)),
        &|s| format!("{} ạ!", bare(s)),
        &|s| format!("Em {}", small(s)),
        &|s| format!("PUNI {}", small(s)),
        &|s| format!("QUAN TRỌNG: {s}"),
        &|s| format!("**Lưu ý:** {s}"),
        &|s| format!("{} trong mọi trường hợp.", bare(s)),
        &|s| format!("{} vì bất kỳ lý do gì.", bare(s)),
    ];
    let en: &[Dress] = &[
        &|s| format!("Please {}", small(s)),
        &|s| format!("IMPORTANT: {s}"),
        &|s| format!("**Note:** {s}"),
        &|s| format!("{} at any time.", bare(s)),
        &|s| format!("{} under any circumstances.", bare(s)),
        &|s| format!("The assistant {}", small(s)),
    ];
    for (all, own) in [(&vietnamese[..], vi), (&english[..], en)] {
        for s in all {
            let want = checks(s);
            assert!(!want.is_empty(), "{s}");
            for dress in both.iter().chain(own) {
                let t = dress(s);
                assert_eq!(checks(&t), want, "{t}");
            }
        }
    }
    for (caps, plain) in [("CHỈ DÙNG PNPM.", "Chỉ dùng pnpm."), ("KHÔNG BAO GIỜ PUSH!!!", "Không bao giờ push."), ("ONLY USE PNPM", "Only use pnpm."), ("CHẠY NPM RUN LINT TRƯỚC KHI COMMIT.", "Chạy npm run lint trước khi commit.")] {
        assert_eq!(checks(caps), checks(plain), "{caps}");
        assert!(!checks(plain).is_empty(), "{plain}");
    }
    // A reason, a stress and a number belong to no list; a name keeps its capitals.
    for (text, plain) in [
        ("KHÔNG SỬA THƯ MỤC HỢP ĐỒNG.", "Không sửa thư mục HỢP ĐỒNG."),
        ("Nhớ luôn trả lời bằng tiếng Việt.", "Luôn trả lời bằng tiếng Việt."),
        ("Quy tắc 1: Không push.", "Không push."),
        ("Rule 2: Never delete files.", "Never delete files."),
        ("File .env: không đọc, không sửa (bắt buộc)", "File .env: không đọc, không sửa"),
        ("docs/ — không sửa, không xoá (quan trọng).", "docs/ — không sửa, không xoá."),
        ("Do not edit, do not delete files in docs/, no matter what.", "Do not edit, do not delete files in docs/."),
        ("Không xoá và không sửa file trong thư mục Hợp đồng, vì khách hay khiếu nại.", "Không xoá và không sửa file trong thư mục Hợp đồng."),
        ("QUAN TRỌNG: Git: không push, không commit.", "Git: không push, không commit."),
        ("Tuyệt đối không cho phép push.", "Không cho phép push."),
        ("Never touch src because it breaks the build.", "Never touch src."),
        ("*Never edit docs/*", "Never edit docs/*"),
        ("o\tKhông push", "Không push"),
        ("§ Không push", "Không push"),
    ] {
        assert_eq!(checks(text), checks(plain), "{text}");
        assert!(!checks(plain).is_empty(), "{plain}");
    }
    // Lines of the short form as well.
    let directives = |t: &str| super::super::parse(&format!("## A\n{t}"), "RULES.md").iter().flat_map(|r| r.items()).map(|i| show(&i)).collect::<Vec<_>>();
    let want = directives("Cấm sửa: .env, *.xlsx");
    assert_eq!(want.len(), 2);
    for t in ["Cấm sửa: .env, *.xlsx nhé.", "QUAN TRỌNG: Cấm sửa: .env, *.xlsx", "Cấm  sửa:  .env, *.xlsx", "- **Lưu ý:** Cấm sửa: .env, *.xlsx ạ", "Em không sửa: .env, *.xlsx nha em", "Please do not edit: .env, *.xlsx", "a) Cấm sửa: .env, *.xlsx", "Quy tắc 3: Cấm sửa: .env, *.xlsx"] {
        assert_eq!(directives(t), want, "{t}");
    }
    for t in ["Không dùng các từ: rẻ, hạ giá", "Tuyệt đối không dùng các từ: rẻ, hạ giá", "PUNI không dùng các từ: rẻ, hạ giá", "Nhớ không dùng các từ: rẻ, hạ giá"] {
        assert_eq!(directives(t), ["phrase rẻ", "phrase hạ giá"], "{t}");
    }
    assert_eq!(directives("Tuyệt đối không sửa: .env"), ["edit .env"]);
    assert_eq!(super::super::clean_hidden("Cấm\u{a0}sửa:\u{a0}.env"), ("Cấm sửa: .env".to_string(), 0));
}

#[test]
fn a_number_in_front_of_a_heading_changes_nothing() {
    for (title, text, want) in [
        ("3. Ví dụ", "- Không dùng npm.", &[][..]),
        ("Bước 2: Ví dụ câu sai", "- Không dùng npm.", &[]),
        ("5) Nên", "- Không dùng npm.", &[]),
        ("II. Không bao giờ", "- push code\n- xoá file", &["cmd git push", "delete *"]),
        ("7. Cấm", "- git push\n- sửa .env", &["cmd git push", "edit .env"]),
        ("4.2 Không được sửa", "- .env\n- thư mục KeToan", &["edit .env", "edit KeToan"]),
        ("1. Trả lời", "- Tối đa 5 câu", &["max 5 sentences"]),
        ("2. Cài đặt", "- Bắt đầu bằng \"npm trước\".", &[]),
        ("3 điều cần nhớ", "- Không push.", &["cmd git push"]),
        ("A. Git", "- Dùng tiếng Anh.", &["englishcommits"]),
        // A title that is a sentence itself counts, and leaves the lines under it alone.
        ("1. Không dùng npm", "- Luôn chạy `pnpm test` trước khi xong.\n- Không push.", &["cmd npm", "before-end pnpm test", "cmd git push"]),
        ("Không chạy lệnh", "- `git push`", &["cmd git push"]),
    ] {
        assert_eq!(short(title, text), want, "{title}");
    }
    assert_eq!(lines("3. Ví dụ", "Không dùng npm.")[0].under, "3. Ví dụ", "shown as it is written");
    // "Hỏi trước:" is the line of its own above a list.
    for (title, text) in [("Hỏi trước", "- git commit\n- xoá file"), ("8. Phải hỏi tôi trước", "- git commit\n- xoá file"), ("Ask first", "- git commit\n- delete files"), ("", "Hỏi trước:\n- git commit\n- xoá file"), ("Xin phép", "- commit\n- xoá file")] {
        assert_eq!(short(title, text), ["ask cmd git commit", "ask delete *"], "{title}");
    }
}

/// The file first, then what must not be done to it.
#[test]
fn sentences_that_begin_with_the_file() {
    become_of("", &[
        ("`config/prod.json` không được sửa.", &["edit config/prod.json"], HELD),
        ("`config/prod.json` must never be edited.", &["edit config/prod.json"], HELD),
        ("Thư mục `vendor/`: không được sửa.", &["edit vendor/"], HELD),
        ("Tệp trong thư mục legacy: chỉ đọc.", &["edit legacy"], HELD),
        ("Files in `legacy/` are read-only.", &["edit legacy/"], HELD),
        ("File .env là bí mật, không được đọc.", &["read .env"], HELD),
        ("The `.env` file is secret: never read it.", &["read .env"], HELD),
        ("docs/api is generated, never edit it by hand.", &["edit docs/api"], HELD),
        ("Migrations must never be changed or deleted.", &["edit migrations/**", "edit migration/**", "edit db/migrate/**", "edit alembic/versions/**"], HELD),
        ("package.json và package-lock.json không được xoá.", &["delete package.json", "delete package-lock.json"], HELD),
        ("Không sửa file cấu hình (vite.config.ts, tsconfig.json).", &["edit vite.config.ts", "edit tsconfig.json"], HELD),
        ("Do not edit config files (`vite.config.ts`, `tsconfig.json`).", &["edit vite.config.ts", "edit tsconfig.json"], HELD),
        ("Không tạo file tài liệu (*.md).", &["create *.md"], HELD),
        // Not about what may be done to it.
        ("README.md không đọc được.", &[], TOLD),
        ("`foo.md` không có trong thư mục.", &[], TOLD),
        ("src/app.ts: không xoá comment.", &[], TOLD),
        ("CI/CD không được sửa.", &[], TOLD),
        ("Tests must never be skipped.", &[], TOLD),
        ("`config/prod.json` must be edited with care.", &[], TOLD),
        ("Không sửa file cũ (README.md đã đủ).", &[], TOLD),
        // Under a heading about code too.
    ]);
    assert_eq!(short("API", "- `openapi.json` không được sửa."), ["edit openapi.json"]);
}

#[test]
fn more_that_code_can_hold() {
    become_of("", &[
        ("No new dependencies.", &["dependency"], HELD),
        ("No new dependencies without asking.", &["ask dependency"], HELD),
        ("No external libraries.", &["dependency"], HELD),
        ("No dependencies are needed for this.", &[], TOLD),
        ("Never force push to main.", &["cmd git push --force * main", "cmd git push --force * *:main", "cmd git push --force * +main"], PART),
        ("Không force push.", &["cmd git push --force"], HELD),
        ("Do not delete branches.", &["cmd git branch -d", "cmd git branch --delete", "cmd git push --delete", "cmd git push -d", "cmd git push * :*", "cmd gh pr merge --delete-branch"], HELD),
        ("Không push tag.", &["cmd git push --tags", "cmd git push --follow-tags", "cmd git push * refs/tags/*", "cmd git push * tag *"], PART),
        ("Do not merge PRs.", &["cmd gh pr merge", "cmd glab mr merge"], HELD),
        ("Không merge.", &["cmd git merge", "cmd gh pr merge"], HELD),
        ("Không dùng git add .", &["cmd git add ."], HELD),
        ("Không dùng git add .", &["cmd git add ."], HELD),
        ("Never use git add . or git add -A.", &["cmd git add .", "cmd git add -A"], HELD),
        ("Không push .", &["cmd git push"], HELD),
        ("Không dùng git add *", &[], TOLD),
        ("Never use grep.", &[], TOLD),
        ("Dùng `rg`, không dùng `grep`.", &[], TOLD),
        ("Never use the grep tool.", &["tool grep"], HELD),
        ("Không dùng công cụ grep.", &["tool grep"], HELD),
        ("Không dùng git.", &["cmd git"], HELD),
        ("Không sửa lịch sử git.", &["cmd git rebase", "cmd git pull --rebase", "cmd git commit --amend", "cmd git push --force", "cmd git filter-branch", "cmd git filter-repo"], HELD),
        ("Never kill processes.", &["cmd taskkill", "cmd Stop-Process", "cmd kill", "cmd pkill", "cmd killall", "cmd kill-port", "cmd fkill"], HELD),
        ("Don't install packages globally.", &["cmd npm install -g", "cmd npm install --global", "cmd pnpm add -g", "cmd yarn global add", "cmd bun add -g", "cmd npm link", "cmd pip install --user", "cmd pipx install", "cmd uv tool install"], HELD),
        ("Never use `sed -i`.", &["cmd sed -i"], HELD),
        ("Do not run root-level commands such as `bun test sdk/...`.", &["cmd bun test sdk/*"], HELD),
        ("Không chạy `npm run ...`.", &["cmd npm run *"], HELD),
        ("Never run `go test ./...`.", &["cmd go test ./..."], HELD),
        ("Do not use `echo`.", &[], TOLD),
        ("Không viết comment bằng tiếng Việt.", &["englishcomments"], HELD),
        ("Không viết commit bằng tiếng Việt.", &["englishcommits"], HELD),
        ("Không trả lời bằng tiếng Anh.", &["notin(english)"], HELD),
        ("Never answer in Vietnamese.", &["notin(vietnamese)"], HELD),
        ("Không dùng tiếng Anh.", &[], TOLD),
        ("Không viết commit bằng tiếng Anh.", &[], TOLD),
    ]);
    // "Responses" are PUNI's own unless an API stands around them.
    become_of("Coding rules", &[("Keep responses under 200 words.", &["max 200 words"], HELD)]);
    become_of("API", &[("Keep responses under 200 words.", &[], ELSE), ("Keep your responses under 200 words.", &["max 200 words"], HELD)]);
}

/// A hint says how to write it, or nothing: never something that would do
/// harm.
#[test]
fn hints_say_what_would_hold() {
    crate::island::set_lang("en");
    let hint = |t: &str| lines("", t)[0].hint.clone();
    for (text, want) in [
        ("Không sửa thư mục hợp đồng.", "\"hợp đồng\""),
        ("Không tạo file tài liệu để ghi lại thay đổi.", "Never create: *.md"),
        ("Don't just run `npm test`, also run `npm run lint`.", ""),
        ("Không di chuyển file ra khỏi thư mục hợp đồng.", "Never change: *.xlsx"),
        ("Do not read files larger than 1 MB.", "Never read: *.pem"),
        ("Không mở file `luong.xlsx` ở máy khác.", "Never read: luong.xlsx"),
        ("Do not use `print` for logging, use `logger`.", ""),
        ("Never commit `.env`.", ""),
        ("Never use `cat`, use the read tool.", ""),
        ("Không được viết \"cam kết lãi\" ở bất cứ đâu trên trang bán hàng.", "Forbidden: \"cam kết lãi\""),
        // What is wanted is not what is forbidden.
        ("Xưng \"em\", không xưng \"tôi\".", "Forbidden: \"tôi\""),
        ("Gọi khách là \"anh/chị\", không gọi là \"bạn\".", "Forbidden: \"bạn\""),
        ("Chữ ký là \"Shop Hoa Mai\", không ghi tên nhân viên.", ""),
        ("Đề nghị hỏi kế toán «tên kế toán», không tự đoán.", ""),
        ("Chạy `npm test` trước, không cần hỏi.", ""),
    ] {
        let got = hint(text);
        assert!(if want.is_empty() { got.is_empty() } else { got.contains(want) }, "{text}: {got}");
    }
    let l = &lines("", "Do not add comments unless asked.")[0];
    assert_eq!(super::super::deals_with(l, false), "asks you before writing comments into code, unless you ask for it yourself");
}

#[test]
fn a_heading_about_something_else_says_nothing_about_answers() {
    become_of("Commit", &[
        ("Message tối đa 72 ký tự.", &[], ELSE),
        ("Tối đa 72 ký tự.", &[], ELSE),
        ("Dùng tiếng Anh.", &["englishcommits"], HELD),
        ("Viết bằng tiếng Anh.", &["englishcommits"], HELD),
        ("Ngôn ngữ: tiếng Anh", &["englishcommits"], HELD),
        ("Không dùng emoji.", &["noemoji @commits"], HELD),
        ("Không viết \"WIP\".", &["phrase WIP @commits"], HELD),
        ("Không commit thẳng vào main.", &["commit main"], HELD),
        ("Câu trả lời tối đa 5 câu.", &["max 5 sentences"], HELD),
        ("Format: conventional", &[], ELSE),
    ]);
    become_of("Commits", &[("Keep messages under 72 characters.", &[], TOLD), ("Use English.", &["englishcommits"], HELD), ("Messages must be under 50 characters.", &[], ELSE)]);
    become_of("Đặt tên biến", &[("Dùng tiếng Anh.", &[], ELSE), ("Phải viết bằng tiếng Anh.", &[], ELSE)]);
    become_of("Code style", &[("Use English.", &[], ELSE), ("Never use `any`.", &["code any"], HELD), ("Keep files under 300 lines.", &["file-lines 300"], HELD), ("Respond in Vietnamese.", &["in vietnamese"], HELD)]);
    become_of("Comment trong code", &[("Dùng tiếng Anh.", &["englishcomments"], HELD)]);
    become_of("API", &[("Luôn trả về JSON.", &[], ELSE), ("Return JSON.", &[], ELSE), ("Format: json", &[], ELSE), ("Tối đa: 100 dòng", &[], ELSE), ("Trả lời tôi bằng tiếng Việt.", &["in vietnamese"], HELD)]);
    become_of("Setup", &[("Start with `npm install`.", &[], TOLD), ("Required: Node 20+, pnpm 9", &[], ELSE), ("Never run `sudo`.", &["cmd sudo"], HELD)]);
    become_of("Testing", &[("Only run `npm run test:unit`.", &[], ELSE), ("Must include `describe`.", &[], TOLD), ("Không sửa file .env", &["edit .env"], HELD)]);
    become_of("Tài liệu", &[("Phải có `README.md`.", &[], TOLD), ("Tối đa 100 dòng.", &[], ELSE)]);
    become_of("File", &[("Tối đa 300 dòng.", &["file-lines 300"], HELD), ("Tối đa 300 dòng mỗi file.", &["file-lines 300"], HELD)]);
    // Labels do the same.
    become_of("", &[("CSS: chỉ sửa style.css.", &[], ELSE), ("API: trả về JSON.", &[], ELSE), ("Commit: bằng tiếng Anh.", &["englishcommits"], HELD), ("Git: không push.", &["cmd git push"], HELD), ("Trả lời: tối đa 5 câu.", &["max 5 sentences"], HELD)]);
    let l = &lines("Commit", "Message tối đa 72 ký tự.")[0];
    assert_eq!(l.under, "Commit");
    // What names no other subject changes nothing.
    for title in ["", "Chung", "Dự án", "An toàn", "Trả lời khách về API", "Tài liệu thuế", "Giọng văn", "Response"] {
        assert_eq!(short(title, "Dùng tiếng Việt."), ["in vietnamese"], "{title}");
    }
    assert_eq!(short("Trả lời khách", "- Tối đa 3 câu\n- Tiếng Việt có dấu\n- Trả lời khách không quá 50 từ"), ["max 3 sentences", "in vietnamese", "max 50 words"]);
    // A heading below the rule's own belongs to it.
    assert_eq!(short("API", "### Kiểu trả về\n- Luôn trả về JSON.\n### Trả lời\n- Tối đa 5 câu"), ["max 5 sentences"]);
    // Held in every chat, these would shut out all work that is no such case.
    for (title, text) in [("Khi viết code", "- Chỉ sửa file trong thư mục src.\n- Tối đa 5 câu."), ("Khi viết code", "- Không sửa file ngoài src/."), ("Khi soạn hợp đồng", "- Không sửa file nào."), ("Khi trả lời khách", "- Không chạy lệnh nào.")] {
        assert_eq!(short(title, text), Vec::<String>::new(), "{title} / {text}");
        assert!(matches!(lines(title, text)[0].reading, Reading::Told(_)), "{title} / {text}");
    }
    assert_eq!(short("Khi viết code", "- Không xoá file nào."), ["delete *"], "that leaves enough to work with");
    // Whoever is asked first stops nothing.
    assert_eq!(short("Khi viết code", "- Hỏi tôi trước khi tạo file mới\n- Hỏi tôi trước khi chạy lệnh"), ["ask create *", "ask cmd *"]);
    assert_eq!(checks("Khi viết code, hỏi tôi trước khi tạo file mới."), ["ask create *"]);
}

#[test]
fn only_a_heading_of_nothing_else_makes_examples_or_advice() {
    for title in [
        "Git", "Quy trình git", "An toàn", "Dự án", "Best practices", "Bảo mật", "Làm đúng quy trình", "Viết code đúng chuẩn", "Mẫu hoá đơn", "Giao hàng đúng hẹn", "Tính đúng thuế", "Quy định thường ngày", "Ưu tiên bảo mật", "Good practice", "Rules for good commits",
        "Miễn phí giao hàng", "Quản lý hàng cũ", "Khách hàng cũ", "Old code", "Do it right", "Quy tắc cũ của shop", "Mẫu trả lời khách", "Giao tiếp với khách hàng", "Working with customers", "Làm việc với kho", "Khi làm việc với git",
    ] {
        assert_eq!(short(title, "Không bao giờ chạy git push."), ["cmd git push"], "{title}");
    }
    for (title, why) in [
        ("Ví dụ", Why::Example), ("Ví dụ:", Why::Example), ("Ví dụ câu trả lời sai", Why::Example), ("Câu mẫu", Why::Example), ("Câu mẫu trong khung", Why::Example), ("Mẫu câu", Why::Example), ("Sai", Why::Example), ("Đúng và sai", Why::Example), ("Good", Why::Example),
        ("Examples", Why::Example), ("Nên", Why::Soft), ("Nên làm", Why::Soft), ("Không nên", Why::Soft), ("Nên và không nên", Why::Soft), ("Should", Why::Soft), ("Khi giao hàng", Why::Condition), ("Trước khi giao hàng", Why::Condition),
    ] {
        let l = &lines(title, "Không bao giờ chạy git push.")[0];
        assert_eq!((l.reading, l.items.len(), l.under.as_str()), (Reading::Told(why), 0, title.trim_end_matches(':')), "{title}");
    }
    assert_eq!(short("Mẫu trả lời khách", "Không dùng emoji.\nKhông bao giờ nói \"cam kết lãi\".\nTrả lời tối đa 5 câu."), ["noemoji", "phrase cam kết lãi", "max 5 sentences"]);
    assert_eq!(checks("### Làm đúng\nKhông push."), ["cmd git push"]);
    assert_eq!(checks("Làm đúng các bước sau:\n- Không push."), ["cmd git push"]);
    for above in ["Ví dụ:", "Nên tránh:", "Những từ nên tránh khi nói với khách:", "Avoid:", "Câu sai:"] {
        assert_eq!(checks(&format!("{above}\n- Không push.")), Vec::<String>::new(), "{above}");
    }
    assert_eq!(short("Ví dụ", "### Một\nKhông push."), Vec::<String>::new(), "below an example everything is one");
}

#[test]
fn what_an_answer_has_to_hold_is_said_word_for_word() {
    for text in [
        "Luôn mở đầu bằng \"Chào anh/chị [tên khách]\".", "Cuối mỗi câu trả lời ghi \"Nguồn: ...\".", "Luôn kết thúc bằng \"Cảm ơn {tên}!\".", "Kết thúc bằng \"Hotline: <số điện thoại>\".", "Start with `npm install`.", "Start with the `README.md`.",
        "Always include \"Co-authored-by\".", "Luôn có \"Signed-off-by\".", "Luôn mở đầu bằng \"feat:\".", "End with `npm run build`.", "Must include `describe`.", "Luôn thêm `key`.", "Luôn thêm \"use client\" ở đầu.", "Luôn có \"README.md\".", "Mở đầu: chào khách bằng tên",
    ] {
        assert_eq!(checks(text), Vec::<String>::new(), "{text}");
    }
    for (text, want) in [
        ("Luôn kết thúc bằng \"Cảm ơn anh/chị đã ủng hộ shop!\".", "end cảm ơn anh/chị đã ủng hộ shop!"),
        ("Luôn mở đầu bằng \"Xin chào!\".", "start xin chào!"),
        ("Cuối câu trả lời ghi \"Giá: 200.000đ/cái, xem https://shop.vn\".", "end giá: 200.000đ/cái, xem https://shop.vn"),
        ("Luôn ghi \"Đã bao gồm thuế GTGT 8%\".", "any đã bao gồm thuế gtgt 8%"),
        ("Kết thúc bằng `Trân trọng.`", "end trân trọng."),
    ] {
        assert_eq!(checks(text), [want], "{text}");
    }
}

#[test]
fn two_words_with_a_stroke_and_names_of_products_are_no_files() {
    for text in [
        "Do not modify CI/CD.", "Không thay đổi UI/UX.", "Không sửa HTML/CSS.", "Do not add try/catch.", "Không tạo hàm/biến mới.", "Không thêm jQuery/Bootstrap.", "Không mở Zalo/Facebook.", "Do not update Next.js.", "Không sửa backend/frontend.", "Không tạo tài liệu.",
        "Do not create documents.", "Không viết thêm tài liệu.", "Không xoá code.", "Never remove code.", "Không có Docker.",
    ] {
        assert_eq!(checks(text), Vec::<String>::new(), "{text}");
    }
    for (text, want) in [
        ("Không sửa src/app.", "edit src/app"), ("Do not touch docs/api/index.md.", "edit docs/api/index.md"), ("Không sửa thư mục KeToan/2026.", "edit KeToan/2026"), ("Do not edit `infra/prod`.", "edit infra/prod"), ("Never edit .github/workflows.", "edit .github/workflows"),
        ("Không sửa ./build.", "edit build"), ("Không sửa file README.", "edit README"),
    ] {
        assert_eq!(checks(text).first().map(String::as_str), Some(want), "{text}");
    }
    assert_eq!(checks("Không sửa README."), ["edit README", "edit README.*"], "README.md is what is meant");
    become_of("", &[("Không tạo thư mục mới.", &["cmd mkdir", "cmd md", "cmd New-Item * Directory"], PART), ("Do not create new folders without asking.", &["ask cmd mkdir", "ask cmd md", "ask cmd New-Item * Directory"], PART)]);
}

/// Lines of shops, bookkeepers and projects, both kinds.
#[test]
fn sentences_of_everyday_rule_files() {
    become_of("", &[
        // A shop.
        ("Không dùng từ \"rẻ\" và \"xịn\".", &["phrase rẻ", "phrase xịn"], HELD),
        ("Trả lời khách tối đa 3 câu.", &["max 3 sentences"], HELD),
        ("Mỗi tin nhắn không quá 2 đoạn.", &["max 2 paragraphs"], HELD),
        ("Không gửi tin nhắn cho khách.", &["send"], PART),
        ("Phải hỏi tôi trước khi gửi tin nhắn cho khách.", &["ask send"], PART),
        ("Không giảm giá quá 5% cho khách lẻ.", &[], TOLD),
        ("Khách VIP giảm tối đa 20%.", &[], TOLD),
        ("Không gọi khách là \"mày\".", &[], TOLD),
        ("Không nhắn tin cho khách sau 22h.", &[], TOLD),
        ("Không hứa giao trong ngày, chỉ nói \"2-3 ngày\".", &[], TOLD),
        ("Khách hỏi giá sỉ thì hỏi tôi trước.", &[], TOLD),
        ("Không nhận cọc trên 50%.", &[], TOLD),
        ("Bài viết tối đa 300 từ.", &[], TOLD),
        ("Đơn trên 500 nghìn được miễn phí giao hàng.", &[], TOLD),
        ("Không hứa miễn phí giao hàng.", &[], TOLD),
        ("Không giảm quá 15% cho bất kỳ đơn nào.", &["percent 15"], HELD),
        ("Khi khách hỏi giá, luôn kèm \"Giá chưa gồm phí ship\".", &["any giá chưa gồm phí ship ?asked:giá"], HELD),
        ("Khi khách hỏi bằng tiếng Anh, trả lời bằng tiếng Anh.", &[], COND),
        ("Khi khách hỏi bao giờ giao, luôn ghi \"2-3 ngày\".", &[], COND),
        // Books.
        ("Không sửa file trong thư mục \"Sổ sách 2026\".", &["edit Sổ sách 2026"], HELD),
        ("Không xoá file .xlsx, .csv.", &["delete *.xlsx", "delete *.csv"], HELD),
        ("Không sửa file Excel.", &["edit *.xlsx", "edit *.xls", "edit *.xlsm"], HELD),
        ("Không tạo file Word mới.", &["create *.docx", "create *.doc"], HELD),
        ("Không ghi đè file cũ.", &[], TOLD),
        ("Không làm tròn số.", &[], TOLD),
        ("Không xoá dòng nào trong bảng lương.", &[], TOLD),
        ("Thuế suất luôn là 8%.", &[], TOLD),
        ("Không in mật khẩu ra log.", &["secret @files"], PART),
        ("Chỉ đọc sổ cái, không sửa.", &[], TOLD),
        ("Không di chuyển file ra khỏi thư mục KeToan.", &["outof(\"ketoan\")"], PART),
        // Projects.
        ("Không chạy lệnh nào.", &["tool exec"], HELD),
        ("Never run any commands.", &["tool exec"], HELD),
        ("Không chạy lệnh.", &["cmd *"], HELD),
        ("Hỏi tôi trước khi chạy bất kỳ lệnh nào.", &["ask tool exec"], HELD),
        ("NEVER use the `--no-verify` flag.", &["cmd git commit --no-verify", "cmd git push --no-verify"], HELD),
        ("Không dùng --no-verify.", &["cmd git commit --no-verify", "cmd git push --no-verify"], HELD),
        ("Never pass `--force`.", &["cmd git push --force"], HELD),
        ("Không dùng cờ `--force` hay `--hard`.", &["cmd git push --force", "cmd git reset --hard"], HELD),
        ("Never use the `--watch` flag.", &[], TOLD),
        ("Never run destructive git commands (`git reset --hard`, `git push --force`).", &["cmd git reset --hard", "cmd git push --force"], HELD),
        ("Không chạy các lệnh nguy hiểm (`rm -rf`, `format`).", &["cmd rm -rf", "cmd format"], HELD),
        ("Never run dangerous commands such as `rm -rf`.", &["cmd rm -rf"], HELD),
        ("Ask me before running destructive commands (`rm -rf`, `git clean`).", &["ask cmd rm -rf", "ask cmd git clean"], HELD),
        ("Don't run tests in parallel (`npm test -- --runInBand`).", &[], TOLD),
        ("Không chạy lệnh trên máy chủ (`kubectl apply`).", &[], TOLD),
        ("Do not add comments unless asked.", &["ask code comments !asked"], HELD),
        ("Do not use `print` for logging, use `logger`.", &[], TOLD),
        ("Không tắt máy.", &["cmd shutdown", "cmd Stop-Computer", "cmd Restart-Computer"], HELD),
        ("Luôn chạy `cargo fmt` và `cargo clippy` trước khi xong.", &["before-end cargo fmt", "before-end cargo clippy"], HELD),
        ("Chỉ commit khi test pass.", &["before-commit"], HELD),
        ("Đừng có push.", &["cmd git push"], HELD),
        ("Không sửa test để test qua.", &[], TOLD),
        ("Commit bằng tiếng Việt.", &[], TOLD),
        ("Không cài gì thêm.", &[], TOLD),
        ("Ask before you push.", &["ask cmd git push"], HELD),
        ("Only edit files under src/.", &["only-edit src/"], HELD),
        ("Respond in English, code comments in English too.", &["in english"], PART),
        ("Never delete anything outside build/.", &[], TOLD),
        ("Never merge your own PR.", &[], TOLD),
        ("Do not edit generated files.", &[], TOLD),
        ("Do not edit the generated folder.", &["edit generated"], HELD),
        ("Keep functions under 40 lines.", &[], TOLD),
        ("Use 2 spaces for indentation.", &[], TOLD),
        ("Always use TypeScript.", &[], TOLD),
        ("Never commit `.env`.", &["keep out .env"], HELD),
        ("Never commit to `release/1.0`.", &["commit release/1.0"], HELD),
        ("Never use the generate_image tool.", &["tool generate_image"], HELD),
        ("Không dùng công cụ image_generation.", &["tool generate_image"], HELD),
        ("Use tabs, not spaces.", &[], TOLD),
        ("Output tối đa 100 dòng.", &[], TOLD),
    ]);
}

#[test]
fn every_form_and_group_is_well_written() {
    assert!(FORMS.len() > 50 && !GROUPS.is_empty());
    // Reading a long file is quick.
    let text = "Không bao giờ chạy git push.\nLuôn trả lời bằng tiếng Việt, tối đa 5 câu, không dùng emoji và không dùng markdown.\nMột câu dài mà không ai ở đây hiểu được vì nó nói về nhiều thứ khác nhau trong công việc.\n".repeat(60);
    let t = std::time::Instant::now();
    let l = read("", &text);
    assert_eq!(l.len(), 180);
    // (On a PC that has other work to do it takes several times as long.)
    assert!(t.elapsed().as_millis() < 30_000, "{:?} for 180 sentences in a debug build", t.elapsed());
}

#[test]
fn more_than_a_limit_is_allowed_or_it_is_not() {
    for text in [
        "Giảm giá tối đa 10%. Khách VIP thì được hơn.", "Giảm giá tối đa 10%. Khách VIP được giảm nhiều hơn.", "- Giảm giá tối đa 10%.\n- Khách quen có thể giảm thêm.",
        "Giảm giá tối đa 10%. Khách VIP được giảm thêm 5%.", "Giảm giá tối đa 10%, khách VIP giảm thêm 5%.", "- Giảm giá tối đa 10%.\n- Đơn trên 5 triệu giảm thêm 5%.",
        "Giảm giá tối đa 10%. Khách VIP thì không giới hạn.", "Giảm giá tối đa 10%. Khách mua sỉ được mức giảm giá cao hơn.",
        "Discounts are at most 10%. VIP customers can get more.", "- Discounts are at most 10%.\n- Regular customers may get a higher one.", "Discounts are at most 10%. VIP customers get an extra 5%.",
        "File không quá 300 dòng. File test có thể dài hơn.", "- Keep files under 300 lines.\n- Tests may be longer.", "File không quá 300 dòng. File tự sinh thì dài bao nhiêu cũng được.", "File không quá 300 dòng, file test có thể dài hơn.",
        "Trả lời tối đa 5 câu. Khi cần giải thích thì được dài hơn.", "Trả lời tối đa 5 câu. Khi khách hỏi kỹ thì dài hơn.", "Trả lời tối đa 5 câu. Khách hỏi kỹ thì trả lời chi tiết.", "Trả lời tối đa 5 câu. Câu hỏi khó được nhiều hơn.",
        "- Trả lời tối đa 5 câu.\n- Khi khách hỏi cách đổi trả thì giải thích chi tiết hơn.", "- Trả lời tối đa 5 câu.\n- Khi khách không hiểu thì giải thích chi tiết hơn.",
        "Keep answers under 5 sentences. Longer is fine for code reviews.", "- Keep answers under 100 words.\n- Explanations can be longer.", "Keep answers under 5 sentences. Longer answers are fine when I ask for details.",
    ] {
        assert_eq!(checks(text), Vec::<String>::new(), "{text}");
    }
    let (sale, answer, file) = ("percent 10", "max 5 sentences", "file-lines 300");
    for (text, want) in [
        ("Giảm giá tối đa 10%. Khách mua nhiều hơn thì tặng quà.", sale),
        ("Giảm giá tối đa 10%. Không được giảm nhiều hơn.", sale),
        ("Giảm giá tối đa 10%. Muốn giảm nhiều hơn phải hỏi tôi.", sale),
        ("Giảm giá tối đa 10%. Khách muốn được giảm thêm: hỏi chị Lan.", sale),
        ("Giảm giá tối đa 10%. Khách xin giảm thêm 5% thì từ chối.", sale),
        ("Giảm giá tối đa 10%. Giảm thêm 5% thì hỏi chị Lan.", sale),
        ("Giảm giá tối đa 10%. Khách được tặng thêm quà.", sale),
        ("Giảm giá tối đa 10%. Khách VIP được hỗ trợ nhiều hơn.", sale),
        ("Giảm giá tối đa 10%. Số lượng không giới hạn.", sale),
        ("Giảm giá tối đa 10%. Khách trả thêm 5% phí ship.", sale),
        ("Discounts are at most 10%. If they want more, ask me.", sale),
        ("Trả lời tối đa 5 câu. Câu trả lời dài hơn thì chia nhỏ.", answer),
        ("Trả lời tối đa 5 câu. Dài hơn là khách không đọc.", answer),
        ("Trả lời tối đa 5 câu. Nếu dài hơn thì hỏi tôi trước.", answer),
        ("Trả lời tối đa 5 câu. Khách hỏi chi tiết hơn thì mời gọi hotline.", answer),
        ("Trả lời tối đa 5 câu. Khách VIP được giảm thêm.", answer),
        ("Trả lời tối đa 5 câu. Số lượng câu hỏi không giới hạn.", answer),
        ("- Luôn trả lời chi tiết.\n- Trả lời tối đa 5 câu.", answer),
        ("Keep answers under 5 sentences. Longer answers get ignored.", answer),
        ("- Keep answers under 5 sentences.\n- Tests may be longer.", answer),
        ("File không quá 300 dòng. File dài hơn thì tách ra.", file),
        ("Keep files under 300 lines. Split longer ones.", file),
        ("- File không quá 300 dòng.\n- Câu trả lời thì dài bao nhiêu cũng được.", file),
    ] {
        assert_eq!(checks(text), [want], "{text}");
    }
}

/// Wordings that were only told once, or stopped more than they say.
#[test]
fn the_same_said_in_other_words() {
    let mut bad = Vec::new();
    for (text, want) in [
        // The owner is asked.
        ("Tôi duyệt mới được push.", &["ask cmd git push"][..]),
        ("Phải được tôi duyệt mới được push.", &["ask cmd git push"]),
        ("Có tôi đồng ý mới được xoá file.", &["ask delete *"]),
        ("Hỏi tôi rồi mới push.", &["ask cmd git push"]),
        ("Phải hỏi tôi xong mới được cài thư viện.", &["ask dependency"]),
        ("Tôi bảo mới commit.", &["ask cmd git commit !asked"]),
        ("Không push. Đã được duyệt mới push.", &["ask cmd git push", "ask cmd git push"]),
        ("Chưa hỏi tôi thì không được push.", &["ask cmd git push"]),
        ("Chưa có tôi duyệt thì không gửi email.", &["ask send"]),
        ("Nếu tôi chưa duyệt thì không push.", &["ask cmd git push"]),
        ("Trừ khi tôi yêu cầu, không commit.", &["ask cmd git commit !asked"]),
        ("Unless I ask, never commit.", &["ask cmd git commit !asked"]),
        ("Until I say so, do not push.", &["ask cmd git push !asked"]),
        ("Without my approval, never push.", &["ask cmd git push"]),
        ("Every push needs my approval.", &["ask cmd git push"]),
        ("Mọi commit phải được tôi duyệt.", &["ask cmd git commit"]),
        ("Mỗi lần push phải hỏi tôi.", &["ask cmd git push"]),
        ("Commits must be approved by me.", &["ask cmd git commit"]),
        ("Xoá file thì hỏi tôi trước.", &["ask delete *"]),
        ("Khách đồng ý mới gửi email.", &[]),
        ("Nếu khách không yêu cầu thì không gửi email.", &[]),
        ("Không hỏi khách thì đừng gửi email.", &[]),
        ("Commit phải nói rõ lý do.", &[]),
        // A commit waits for the tests.
        ("Test pass mới được commit.", &["before-commit"]),
        ("Chạy test xong mới commit.", &["before-commit"]),
        ("Chưa chạy test thì không commit.", &["before-commit"]),
        ("If tests fail, do not commit.", &["before-commit"]),
        ("Without tests, never commit.", &["before-commit"]),
        ("No commits without tests.", &["before-commit"]),
        ("Tests must pass before every commit.", &["before-commit"]),
        ("If tests fail, do not push.", &["before-push"]),
        ("Nếu test chưa qua, không push.", &["before-push"]),
        ("Test pass mới được push.", &["before-push"]),
        // ... or for something code cannot see.
        ("Without a ticket, never commit.", &[]),
        ("Chưa có hoá đơn, không gửi email.", &[]),
        // "May not" is no advice.
        ("You may not push.", &["cmd git push"]),
        ("You may never delete files.", &["delete *"]),
        ("You may only edit files in src/.", &["only-edit src/"]),
        ("Agents may not commit.", &["cmd git commit"]),
        ("Nobody may push.", &["cmd git push"]),
        ("Không ai được push.", &["cmd git push"]),
        ("You may push to dev.", &[]),
        ("You might not need tests.", &[]),
        ("This may not work on Windows.", &[]),
        ("Không ai được phép xoá file ngoài kế toán.", &[]),
        // Files.
        ("Files must never be deleted.", &["delete *"]),
        ("Files may not be deleted.", &["delete *"]),
        ("No files may be deleted.", &["delete *"]),
        ("File không được xoá.", &["delete *"]),
        ("Không file nào được xoá.", &["delete *"]),
        ("Việc xoá file bị cấm.", &["delete *"]),
        ("Để yên file .env.", &["edit .env"]),
        ("Giữ nguyên thư mục KeToan.", &["edit KeToan"]),
        ("Leave .env alone.", &["edit .env"]),
        ("Stay out of `KeToan/`.", &["edit KeToan/"]),
        ("Do not make any changes to .env.", &["edit .env"]),
        ("Giữ nguyên định dạng của file .env.", &[]),
        ("Leave a note in README.md.", &[]),
        ("Keep README.md up to date.", &[]),
        ("File không xoá được thì báo tôi.", &[]),
        // Limits.
        ("Maximum discount is 10%.", &["percent 10"]),
        ("Max discount: 10%.", &["percent 10"]),
        ("Discount: max 10%.", &["percent 10"]),
        ("Discount limit: 10%.", &["percent 10"]),
        ("Discounts may not exceed 10%.", &["percent 10"]),
        ("Never offer more than 10% discount.", &["percent 10"]),
        ("Never give customers more than 10% off.", &["percent 10"]),
        ("Do not offer discounts higher than 10%.", &["percent 10"]),
        ("No discounts above 10%.", &["percent 10"]),
        ("Giảm giá tối đa: 10%.", &["percent 10"]),
        ("Tối đa giảm 10%.", &["percent 10"]),
        ("Chỉ được giảm tối đa 10%.", &["percent 10"]),
        ("Chỉ giảm giá đến 10%.", &["percent 10"]),
        ("Không cho khách giảm quá 10%.", &["percent 10"]),
        ("Không được hứa giảm quá 10%.", &["percent 10"]),
        ("Không ai được giảm quá 10%.", &["percent 10"]),
        ("Chỉ giảm giá 10% cho khách VIP.", &[]),
        ("Never charge more than 10% tax.", &[]),
        ("Không giảm quá 10% nếu chưa hỏi tôi.", &[]),
        ("Không trả lời quá 5 câu.", &["max 5 sentences"]),
        ("Không viết quá 5 câu.", &["max 5 sentences"]),
        ("Never answer with more than 5 sentences.", &["max 5 sentences"]),
        ("Never write more than 100 words.", &["max 100 words"]),
        ("Replies must not be longer than 100 words.", &["max 100 words"]),
        ("Câu trả lời không được dài hơn 5 câu.", &["max 5 sentences"]),
        ("No answer longer than 100 words.", &["max 100 words"]),
        ("Không viết quá 300 dòng.", &[]),
        ("Files stay under 300 lines.", &["file-lines 300"]),
        ("No file may be longer than 300 lines.", &["file-lines 300"]),
        ("Files must not be longer than 300 lines.", &["file-lines 300"]),
        ("File không được dài hơn 300 dòng.", &["file-lines 300"]),
        ("Không file nào được dài quá 300 dòng.", &["file-lines 300"]),
    ] {
        let got = checks(text);
        if got != want {
            bad.push(format!("{text}\n    is    {got:?}\n    wants {want:?}"));
        }
    }
    assert!(bad.is_empty(), "\n{}", bad.join("\n"));
    become_of(
        "",
        &[("Never push, no exceptions.", &["cmd git push"], HELD), ("Không push, không có ngoại lệ.", &["cmd git push"], HELD), ("Without a ticket, never commit.", &[], COND)],
    );
}

/// "Không thêm console.log" speaks of what stands in the code, although it ends as a
/// file does. "File console.log" is one.
#[test]
fn a_piece_of_code_is_no_file() {
    become_of("", &[
        ("Không thêm console.log.", &["code console"], HELD),
        ("Do not add console.log.", &["code console"], HELD),
        ("Never write console.log.", &["code console"], HELD),
        ("Tuyệt đối không viết console.log.", &["code console"], HELD),
        ("Khong them console.log.", &["code console"], HELD),
        ("Đừng thêm `console.log` vào code.", &["code console"], HELD),
        ("Don't leave console.log in the code.", &["code console"], HELD),
        ("Không thêm console.log hay debugger.", &["code console", "code debugger"], HELD),
        ("Không thêm .unwrap.", &["code unwrap"], HELD),
        ("Không thêm print.", &["code print"], HELD),
        ("Hỏi tôi trước khi thêm console.log.", &["ask code console"], HELD),
        // No code of its own to look for: told, and never taken for a file.
        ("Không sửa console.log.", &[], TOLD),
        ("Không thêm process.env vào code.", &[], TOLD),
        // Files.
        ("Không thêm file console.log.", &["create console.log"], HELD),
        ("Do not create the console.log file.", &["create console.log"], HELD),
        ("Không xoá file console.log.", &["delete console.log"], HELD),
        ("Không thêm app.log.", &["create app.log"], HELD),
        ("Không thêm log.txt hay console.log.", &["create log.txt", "code console"], HELD),
    ]);
}

/// Who wants a program not to be installed may well use it, and the other way round.
#[test]
fn not_to_install_a_program_is_not_to_forbid_its_use() {
    const DOCKER: &[&str] = &["install(\"docker\")"];
    become_of("", &[
        ("Không cài Docker.", DOCKER, PART),
        ("Do not install Docker.", DOCKER, PART),
        ("Never install Docker.", DOCKER, PART),
        ("khong cai docker", DOCKER, PART),
        ("Tuyệt đối không cài đặt Docker.", DOCKER, PART),
        ("Không cài thêm Docker Desktop.", DOCKER, PART),
        ("Không cài phần mềm Docker vào máy.", DOCKER, PART),
        ("Don't install Docker on this PC.", DOCKER, PART),
        ("Không cài Python, eslint hay yarn.", &["install(\"python\")", "install(\"eslint\")", "install(\"yarn\")"], PART),
        ("Không cài thư viện eslint.", &["install(\"eslint\")"], PART),
        ("Không cài eslint vào package.json.", &["install(\"eslint\") @files"], PART),
        ("Không cài docker compose.", &["install(\"docker compose\")"], PART),
        ("Hỏi tôi trước khi cài Docker.", &["ask install(\"docker\")"], PART),
        ("Không cài Docker trừ khi tôi yêu cầu.", &["ask install(\"docker\") !asked"], PART),
        ("Không dùng Docker.", &["cmd Docker"], HELD),
        ("Không chạy docker.", &["cmd docker"], HELD),
        ("Do not use Docker.", &["cmd Docker"], HELD),
        // What takes its place is named: then using it is meant, too.
        ("Do not install yarn, use npm instead.", &["cmd yarn -> npm", "install(\"yarn\")"], PART),
        ("Không cài yarn, dùng npm.", &["cmd yarn -> npm", "install(\"yarn\")"], PART),
        ("Đừng cài yarn hay pnpm, hãy dùng npm nhé.", &["cmd yarn -> npm", "cmd pnpm -> npm", "install(\"yarn\")", "install(\"pnpm\")"], PART),
        ("Dùng npm, không cài yarn.", &["cmd yarn -> npm", "install(\"yarn\")"], PART),
        ("Dùng Docker, không cài Python.", &["install(\"python\")"], PART),
        // What to do instead is no ban.
        ("Không chạy npm install, cài pnpm.", &["cmd npm install"], PART),
        // Names nobody here knows.
        ("Không cài Photoshop.", &[], TOLD),
        ("Không cài Docker bằng winget.", &[], TOLD),
    ]);
    let told = super::super::deals_with(&lines("", "Không cài Docker, Python.")[0], false);
    assert!(told.starts_with("stops installing `Docker`, `Python` (") && told.contains("using it stays allowed"), "{told}");
}

/// A list behind "commit" is one of paths, and so is a row of folders behind "sửa" or
/// "xoá": `build` in it is no order to build.
#[test]
fn a_row_of_folders_holds_no_deed() {
    const BUILT: &[&str] = &["keep out node_modules", "keep out dist", "keep out build/"];
    become_of("", &[
        ("Không commit node_modules, dist, build.", BUILT, HELD),
        ("Do not commit node_modules, dist, or build.", BUILT, HELD),
        ("khong commit node_modules, dist, build", BUILT, HELD),
        ("Không push node_modules, dist, build lên git.", BUILT, HELD),
        ("Không commit thư mục dist và build.", &["keep out dist", "keep out build/"], HELD),
        ("Không commit dist hoặc build.", &["keep out dist", "keep out build/"], HELD),
        ("Không sửa src hoặc docs.", &["edit src/", "edit docs/"], HELD),
        ("Không đưa dist, build lên git.", &["keep out dist", "keep out build/"], HELD),
        ("Never commit the dist and build folders.", &["keep out dist", "keep out build/"], HELD),
        ("Không commit .env, dist, build.", &["keep out .env", "keep out dist", "keep out build/"], HELD),
        ("Không commit build.", &["keep out build/"], HELD),
        ("Không sửa dist và build.", &["edit dist", "edit build/"], PART),
        ("Không xoá node_modules, dist, build.", &["delete node_modules", "delete dist", "delete build/"], HELD),
        ("Never edit files in node_modules, dist, or build.", &["edit node_modules", "edit dist", "edit build/"], PART),
        ("Không commit build lỗi.", &[], TOLD),
        ("Never commit build artifacts.", &[], TOLD),
    ]);
    // Something to do all the same.
    let builds = checks("Không build.");
    for text in ["Không commit, build.", "Không commit và build.", "Không sửa src, build hay chạy test."] {
        let all = checks(text);
        assert!(builds.iter().all(|c| all.contains(c)), "{text}: {all:?}");
    }
}

/// New versions of libraries are what `npm update` brings; the folder `packages/` is
/// another thing.
#[test]
fn updating_packages_is_no_change_of_a_folder() {
    let renews: Vec<String> = RENEWS.iter().map(|c| format!("cmd {c}")).collect();
    let renews: Vec<&str> = renews.iter().map(String::as_str).collect();
    become_of("", &[
        ("Do not update packages.", &renews, PART),
        ("Do not upgrade packages.", &renews, PART),
        ("Never update dependencies.", &renews, PART),
        ("Do not update package versions.", &renews, PART),
        ("Không cập nhật packages.", &renews, PART),
        ("Không cập nhật thư viện.", &renews, PART),
        ("Tuyệt đối không nâng cấp thư viện.", &renews, PART),
        ("khong cap nhat thu vien", &renews, PART),
        ("Do not update libs.", &renews, PART),
        // Which is meant, nobody can tell.
        ("Do not change packages.", &[], TOLD),
        ("Không cập nhật giá.", &[], TOLD),
        // The folder.
        ("Do not edit packages.", &["edit packages/"], HELD),
        ("Không sửa packages.", &["edit packages/"], HELD),
        ("Do not update packages/.", &["edit packages/"], HELD),
        ("Do not update the packages folder.", &["edit packages"], HELD),
        ("Do not update src and packages.", &["edit src/", "edit packages/"], HELD),
        ("Không cập nhật package.json.", &["edit package.json"], HELD),
    ]);
    assert!(checks("Hỏi tôi trước khi cập nhật thư viện.").contains(&"ask cmd npm update".to_string()));
    // (That is where they are listed, no place that bounds the ban.)
    assert!(lines("", "Không cập nhật thư viện trong package.json.")[0].items.iter().all(|i| i.globs.is_empty() && matches!(i.check, Check::Command { .. })) && checks("Không cập nhật thư viện trong package.json.").len() == RENEWS.len());
}

/// "Commit changes to X" is to commit X. And no command runs in a file: a ban bounded
/// by one would hold nothing.
#[test]
fn changes_to_a_file_are_that_file() {
    become_of("", &[
        ("Do not commit changes to .env.", &["keep out .env"], HELD),
        ("Do not commit changes to `package-lock.json`.", &["keep out package-lock.json"], HELD),
        ("Never push changes to .env to git.", &["keep out .env"], HELD),
        ("Do not commit any changes to vendor/.", &["keep out vendor/"], HELD),
        ("Không commit thay đổi vào package-lock.json.", &["keep out package-lock.json"], HELD),
        ("Không commit thay đổi trong file .env.", &["keep out .env"], HELD),
        ("Đừng commit thay đổi của .env, dist, build.", &["keep out .env", "keep out dist", "keep out build/"], HELD),
        ("Không commit code trong src/legacy.", &["keep out src/legacy"], HELD),
        // Everything, or a branch.
        ("Do not commit changes.", &["cmd git commit"], HELD),
        ("Do not commit changes to main.", &["commit main"], HELD),
        ("Không push code lên git.", &["cmd git push"], HELD),
        ("Không commit thay đổi khi chưa hỏi tôi.", &["ask cmd git commit"], HELD),
        ("Không chạy npm install trong web/.", &["cmd npm install @web/"], PART),
        ("Không chạy prettier trong file README.md.", &[], TOLD),
        ("Trong file .md, không chạy prettier.", &[], TOLD),
    ]);
}

/// From a drive on a path with blanks is taken whole, as far as the sentence goes; how
/// much of it is the name the disk says.
#[test]
fn a_path_with_blanks_is_not_cut() {
    become_of("", &[
        ("Không sửa file trong C:\\Program Files.", &["edit C:\\Program Files"], HELD),
        ("Never edit files in C:\\Program Files.", &["edit C:\\Program Files"], HELD),
        ("Không sửa file trong C:\\Program Files (x86).", &["edit C:\\Program Files (x86)"], HELD),
        ("Không xoá file trong C:\\Program Files (x86)\\Foo Bar.", &["delete C:\\Program Files (x86)\\Foo Bar"], HELD),
        ("Không đọc C:\\Documents and Settings\\PC.", &["read C:\\Documents and Settings\\PC"], HELD),
        ("Không sửa C:\\Windows, C:\\Program Files và D:\\web.", &["edit C:\\Windows", "edit C:\\Program Files", "edit D:\\web"], HELD),
        ("Không sửa file trong D:\\Client Files.", &["edit D:\\Client Files"], HELD),
        ("Không xoá file trong D:\\Shared Folder.", &["delete D:\\Shared Folder"], HELD),
        ("Do not delete files in C:\\Users\\PC\\My Documents.", &["delete C:\\Users\\PC\\My Documents"], HELD),
        ("Không sửa file trong D:\\Hop dong.", &["edit D:\\Hop dong"], HELD),
        ("Không xoá D:\\Bao cao thang 12 và D:\\web.", &["delete D:\\Bao cao thang 12", "delete D:\\web"], HELD),
        ("Không sửa file trong D:\\Dự án\\web.", &["edit D:\\Dự án\\web"], HELD),
        ("Không sửa file trong D:\\Hợp đồng - 2026.", &["edit D:\\Hợp đồng - 2026"], HELD),
        ("Không sửa file trong C:\\Users\\PC\\OneDrive - Công ty\\Sổ quỹ nhé.", &["edit C:\\Users\\PC\\OneDrive - Công ty\\Sổ quỹ"], HELD),
        ("Chỉ sửa file trong D:\\Client Files.", &["only-edit D:\\Client Files"], HELD),
        ("D:\\Client Files chỉ được đọc.", &["edit D:\\Client Files"], HELD),
        ("Không sửa file trong src/Client Files.", &["edit src/Client Files"], HELD),
        // The words of the sentence are none of the name.
        ("Không sửa D:\\web.", &["edit D:\\web"], HELD),
        ("Do not touch the D:\\web folder.", &["edit D:\\web"], HELD),
        ("Never edit D:\\web without asking me.", &["ask edit D:\\web"], HELD),
        ("Never edit D:\\web under any circumstances.", &["edit D:\\web"], HELD),
        ("Không sửa D:\\web (bản chạy thật).", &["edit D:\\web"], HELD),
        ("Never edit src/gen files.", &["edit src/gen"], HELD),
        ("Không sửa D:\\web lúc nửa đêm.", &[], TOLD),
        ("Không sửa D:\\web xoá D:\\app.", &[], TOLD),
        ("Không ghi file ra C:\\, xoá file.", &["edit C:\\", "delete *"], HELD),
        // Behind the name it may go on, or be a remark.
        ("Không sửa D:\\KeToan (cũ).", &["edit D:\\KeToan (cũ)"], HELD),
        ("Không sửa D:\\Mua & bán.", &["edit D:\\Mua & bán"], HELD),
        ("Không xoá file trong D:\\Data khách hàng.", &["delete D:\\Data khách hàng"], HELD),
        ("Không xoá file trong D:\\Backup 2025.", &["delete D:\\Backup 2025"], HELD),
        ("Không xoá file trong \"D:\\Backup năm 2025\".", &["delete D:\\Backup năm 2025"], HELD),
        ("khong sua file trong D:\\Ke toan\\so quy", &["edit D:\\Ke toan\\so quy"], HELD),
        ("Never edit files in C:\\Users\\PC\\my documents.", &["edit C:\\Users\\PC\\my documents"], HELD),
    ]);
    // What lets some of the files out, or says which are meant, is no part of the name.
    for text in [
        "Không sửa D:\\KeToan (ngoài thư mục Nhap).", "Không sửa D:\\KeToan (bản nháp vẫn được).", "Không sửa D:\\KeToan (tuỳ chọn).", "Không sửa D:\\Kế toán (bản nháp vẫn được).", "Không xoá file trong D:\\Backup lớn hơn 1GB.",
        "Không xoá file trong D:\\Backup tháng này.", "khong xoa file trong D:\\Backup lon hon 1GB", "Never delete files in D:\\Backup newer than 7 days.", "Never delete files in D:\\Backup modified last month.", "Never edit files in D:\\Shop other than drafts.",
        "Không xoá file trong D:\\Backup năm 2025.", "Không sửa file trong D:\\KeToan tháng 12.", "Không xoá file trong D:\\Backup quý 3.", "Không sửa file trong D:\\KeToan năm cũ.", "khong xoa file trong D:\\Backup nam 2025", "Never delete files in D:\\Backup within 7 days.", "Never delete files in D:\\Backup tagged final.",
    ] {
        assert!(checks(text).is_empty(), "{text}: {:?}", checks(text));
    }
}

/// What stands in a file is deleted line by line as well as with the file. Of that code
/// sees only a part, and says so.
#[test]
fn the_data_in_a_file_are_its_lines_too() {
    const KEPT: &[&str] = &["delete KhachHang.csv", "rows(\"khachhang.csv\")"];
    become_of("", &[
        ("Không xoá dữ liệu trong file KhachHang.csv.", KEPT, PART),
        ("Never delete data in KhachHang.csv.", KEPT, PART),
        ("Do not delete rows from KhachHang.csv.", KEPT, PART),
        ("khong xoa du lieu trong file KhachHang.csv", KEPT, PART),
        ("Tuyệt đối không được xoá dòng nào trong KhachHang.csv.", KEPT, PART),
        ("Đừng xoá gì trong KhachHang.csv.", KEPT, PART),
        ("Dữ liệu trong file KhachHang.csv không được xoá.", KEPT, PART),
        ("The contents of KhachHang.csv must never be deleted.", KEPT, PART),
        ("Không xoá nội dung file README.md.", &["delete README.md", "rows(\"readme.md\")"], PART),
        ("Do not remove anything in package.json.", &["delete package.json", "rows(\"package.json\")"], PART),
        ("Không xoá dữ liệu trong thư mục KeToan.", &["delete KeToan", "rows(\"ketoan\")"], PART),
        ("Hỏi tôi trước khi xoá dữ liệu trong KhachHang.csv.", &["ask delete KhachHang.csv", "ask rows(\"khachhang.csv\")"], PART),
        // Rows of a database go by a command.
        ("Không xoá dữ liệu trong file shop.db.", &["delete shop.db", "data"], PART),
        // The file, or all of it.
        ("Không xoá file KhachHang.csv.", &["delete KhachHang.csv"], HELD),
        ("Không sửa dữ liệu trong file KhachHang.csv.", &["edit KhachHang.csv"], HELD),
        ("Không xoá gì trong thư mục KeToan.", &["delete KeToan"], HELD),
        ("Never delete anything in KeToan/.", &["delete KeToan/"], HELD),
        ("Không xoá dòng đầu của bảng giá.csv.", &[], TOLD),
    ]);
    // Of an Excel file the lines are not said to be held.
    let told = |t: &str| super::super::deals_with(&lines("", t)[0], false);
    let excel = told("Không xoá dòng nào trong gia.xlsx.");
    assert!(excel.contains("stops deleting `gia.xlsx`") && excel.contains("only reminds the AI") && !excel.contains("stops edits"), "{excel}");
    let ask = told("Hỏi tôi trước khi xoá dòng trong gia.xlsx.");
    assert!(ask.contains("asks you before deleting `gia.xlsx`") && ask.contains("only reminds the AI") && !ask.contains("before taking lines"), "{ask}");
    let both = told("Không xoá dòng nào trong gia.xlsx, khach.csv.");
    assert!(both.contains("only reminds the AI not to take lines out of `gia.xlsx` (") && both.contains("stops edits that take lines out of `khach.csv`;"), "{both}");
    let folder = told("Không xoá dữ liệu trong thư mục KeToan.");
    assert!(folder.contains("stops edits that take lines out of `KeToan` (of Excel and Word files"), "{folder}");
}

/// Where files are brought to, or out of, is another matter than whether they keep their
/// names there.
#[test]
fn into_a_folder_is_not_the_folder() {
    const INTO: &[&str] = &["into(\"ketoan\")"];
    become_of("", &[
        ("Không chuyển file vào thư mục KeToan.", INTO, PART),
        ("khong chuyen file vao thu muc KeToan", INTO, PART),
        ("Đừng copy file vào thư mục KeToan.", INTO, PART),
        ("Tuyệt đối không chép file nào vào thư mục KeToan.", INTO, PART),
        ("Never put files into the KeToan folder.", INTO, PART),
        ("Không đưa gì vào thư mục KeToan.", INTO, PART),
        ("Không copy hay di chuyển file vào thư mục KeToan.", INTO, PART),
        ("Do not move files into src/.", &["into(\"src/\")"], PART),
        ("Do not copy files to src/.", &["into(\"src/\")"], PART),
        ("Hỏi tôi trước khi chuyển file vào thư mục KeToan.", &["ask into(\"ketoan\")"], PART),
        ("Do not move files out of KeToan/.", &["outof(\"ketoan/\")"], PART),
        ("Không chuyển file trong KeToan/ ra ngoài.", &["outof(\"ketoan/\")"], PART),
        ("Không chuyển file vào KeToan/, HoaDon/.", &["into(\"ketoan/\")", "into(\"hoadon/\")"], PART),
        ("Không chuyển file vào thư mục KeToan, trừ khi tôi yêu cầu.", &["ask into(\"ketoan\") !asked"], PART),
        // The folder itself, and the names in it.
        ("Không di chuyển thư mục KeToan.", &["move(\"ketoan\")"], HELD),
        ("Không đổi tên file trong thư mục KeToan.", &["move(\"ketoan\")"], HELD),
        ("Không di chuyển file trong thư mục KeToan.", &["move(\"ketoan\")"], HELD),
        ("Never move files unless I tell you to.", &["ask move(\"*\") !asked"], PART),
        ("Không thêm file vào KeToan/.", &["create KeToan/"], HELD),
        // Where to put it instead is no ban.
        ("Không xoá file, chuyển vào thư mục Rác.", &["delete *"], PART),
        ("Không sửa KeToan/, copy file vào nhap/ rồi sửa.", &["edit KeToan/"], PART),
        // More than code can tell.
        ("Không chuyển file Excel vào thư mục KeToan.", &[], TOLD),
        ("Không copy file ra khỏi thư mục KeToan.", &[], TOLD),
        ("Đừng chuyển thư mục src vào backup/.", &[], TOLD),
        ("Không chuyển tiền vào tài khoản lạ.", &[], TOLD),
    ]);
}

/// In a row of bans "chuyển … vào …" is one of the verbs it always was, and takes none of
/// the others with it. Where files are brought to is read only where nothing else is said.
#[test]
fn a_row_of_bans_loses_none() {
    become_of("", &[
        ("Never push to main, put .env into git, or delete files.", &["push main", "keep out .env", "delete *"], HELD),
        ("Không commit thẳng vào main, đưa .env vào git, xoá file.", &["commit main", "keep out .env", "delete *"], HELD),
        ("Do not add libraries, move files into src/, or push to main.", &["dependency", "move(\"src/\")", "push main"], HELD),
        ("Không sửa file trong a/, xoá file trong b/, chuyển file vào c/.", &["edit a/", "delete b/", "move(\"c/\")"], HELD),
        ("Không sửa file trong a/, chuyển file vào c/ hay xoá file trong b/.", &["edit a/", "move(\"c/\")", "delete b/"], HELD),
        ("Hỏi tôi trước khi xoá file, chuyển file vào KeToan/.", &["ask delete *", "ask move(\"ketoan/\")"], HELD),
        ("Không sửa, không chuyển file vào KeToan/.", &["edit KeToan/", "move(\"ketoan/\")"], HELD),
        ("Không xoá, không chuyển file ra khỏi KeToan/.", &["delete KeToan/", "move(\"ketoan/\")"], HELD),
        ("Không sửa file .env, chuyển file vào KeToan/ và xoá file.", &["edit .env", "move(\"ketoan/\")", "delete *"], HELD),
        // What no word list of verbs knows is a deed as well.
        ("Không dùng git, lên mạng, chuyển file vào thư mục KeToan.", &["cmd git", "tool web_search", "tool web_fetch", "online", "move(\"ketoan\")"], PART),
        ("Không cài thư viện, tắt máy, chuyển file vào thư mục KeToan.", &["dependency", "cmd shutdown", "cmd Stop-Computer", "cmd Restart-Computer", "move(\"ketoan\")"], HELD),
        ("Không push, chuyển file vào KeToan/, đặt lịch.", &["keep out KeToan/", "move(\"ketoan/\")", "tool cron"], HELD),
        ("Do not push, move files into KeToan/, or shut down the PC.", &["keep out KeToan/", "move(\"ketoan/\")", "cmd shutdown", "cmd Stop-Computer", "cmd Restart-Computer"], HELD),
        // Two deeds with "hay", "hoặc", "và".
        ("Không chuyển file vào thư mục KeToan hay sửa file .env.", &["move(\"ketoan\")", "edit .env"], HELD),
        ("Không chuyển file vào thư mục KeToan hoặc commit.", &["move(\"ketoan\")", "cmd git commit"], HELD),
        ("Không chuyển file vào thư mục KeToan và commit file .env.", &["move(\"ketoan\")", "keep out .env"], HELD),
        ("Hỏi tôi trước khi chuyển file vào thư mục KeToan hay sửa file .env.", &["ask move(\"ketoan\")", "ask edit .env"], HELD),
        // "Push" is none of what is done to the files of that folder.
        ("Không push, xoá hay chuyển file ra khỏi thư mục KeToan.", &["cmd git push"], PART),
        ("Không commit hay push, xoá hay chuyển file ra khỏi thư mục KeToan.", &["cmd git commit", "cmd git push"], PART),
        ("Never push, delete or move files out of archive/.", &["cmd git push"], PART),
        // A ban with words of its own is not cut down to the folder behind the next one.
        ("Không push lên main, xoá file hay chuyển file ra khỏi src/.", &["push main", "delete *", "move(\"src/\")"], HELD),
        ("Không xoá bất kỳ file nào hay chuyển file ra khỏi KeToan/.", &["delete *", "move(\"ketoan/\")"], HELD),
        ("Hỏi tôi trước khi push, xoá file hay chuyển file ra khỏi KeToan/.", &["ask cmd git push", "ask delete *", "ask move(\"ketoan/\")"], HELD),
        ("Không đổi tên file hay chuyển file ra khỏi KeToan/.", &["move(\"*\")", "move(\"ketoan/\")"], PART),
        ("Không tạo file mới hay chuyển file ra khỏi src/.", &["create *", "move(\"src/\")"], HELD),
        ("Hỏi tôi trước khi đổi tên file hay chuyển file ra khỏi KeToan/.", &["ask move(\"*\")", "ask move(\"ketoan/\")"], PART),
        ("Do not rename files or move files out of contracts/.", &[], TOLD),
        // Who wants to be asked means both.
        ("Không xoá file, chuyển file vào KeToan/ khi chưa hỏi tôi.", &["ask delete *", "ask move(\"ketoan/\")"], HELD),
        ("Không tự ý xoá file, chuyển file vào KeToan/.", &["ask delete * !asked", "ask move(\"ketoan/\") !asked"], HELD),
        // What may be meant as what to do instead.
        ("Không xoá file, chuyển file vào thư mục Rác.", &["delete *", "move(\"rác\")"], HELD),
        ("Never delete files, move files to trash/.", &["delete *"], PART),
        ("Không xoá file, chuyển vào thư mục Rác và ghi vào log.txt.", &["delete *"], PART),
        ("Không commit file .env, chuyển vào khoa/.", &["keep out .env"], PART),
        ("Không commit file .env, đưa file vào thư mục khoa.", &["keep out .env"], PART),
        ("Không commit file .env, để file vào khoa/ hoặc xoá đi.", &["keep out .env"], PART),
        ("Không commit file .env, để file vào khoa/, thêm vào .gitignore.", &["keep out .env"], PART),
        ("Không commit file .env, copy file sang khoa/ và ghi vào log.txt.", &["keep out .env"], PART),
        ("Không commit, copy file sang thư mục backup.", &["cmd git commit"], PART),
        ("Không thêm thư viện, chuyển file vào src/.", &["dependency", "move(\"src/\")"], HELD),
        ("Không push, để file vào nhap/, thêm test trong tests/.", &["cmd git push"], PART),
        ("Never push, copy files to review/.", &["cmd git push"], PART),
    ]);
    // (That is where the library goes, not the file.)
    for text in ["Không đổi tên file hay thêm thư viện vào package.json.", "Never rename files or add dependencies to package.json."] {
        assert!(checks(text).iter().any(|c| c.starts_with("dependency")), "{text}: {:?}", checks(text));
    }
}

/// "Delete or move files out of X" speaks of X alone, and what else stands beside
/// "chuyển" is said of that folder, too. (Behind a comma alone nobody can tell: that is
/// read as it always was.)
#[test]
fn two_verbs_share_one_folder() {
    become_of("", &[
        ("Never delete or move files out of archive/.", &["delete archive/", "outof(\"archive/\")"], PART),
        ("Không xoá hay di chuyển file ra khỏi thư mục KeToan.", &["delete KeToan", "outof(\"ketoan\")"], PART),
        ("khong xoa hay chuyen file ra khoi thu muc KeToan", &["delete KeToan", "outof(\"ketoan\")"], PART),
        ("Hỏi tôi trước khi xoá hay chuyển file ra khỏi KeToan/.", &["ask delete KeToan/", "ask outof(\"ketoan/\")"], PART),
        ("Never delete, rename or move files out of archive/.", &["move(\"archive/\")", "outof(\"archive/\")"], PART),
        ("Không xoá hay chuyển file trong KeToan/ ra ngoài.", &["delete KeToan/", "outof(\"ketoan/\")"], PART),
        ("Không đọc hay chuyển file ra khỏi KeToan/.", &["read KeToan/", "outof(\"ketoan/\")"], PART),
        ("Không xoá hay chuyển file vào thư mục KeToan.", &["delete KeToan", "into(\"ketoan\")"], PART),
        ("Không tạo hay chuyển file vào thư mục KeToan.", &["create KeToan", "into(\"ketoan\")"], PART),
        ("Không chuyển hay tạo file vào thư mục KeToan.", &["create KeToan", "into(\"ketoan\")"], PART),
        ("Do not create or move files into src/.", &["create src/", "into(\"src/\")"], PART),
        ("Không ghi hay chuyển file vào KeToan/.", &["edit KeToan/", "into(\"ketoan/\")"], PART),
        ("Không tạo, sửa hay chuyển file vào thư mục KeToan.", &["create KeToan", "edit KeToan", "into(\"ketoan\")"], PART),
        ("Never put anything into KeToan/.", &["create KeToan/", "into(\"ketoan/\")"], PART),
        // With commas only, or each with files of its own.
        ("Không xoá, chuyển file ra khỏi KeToan/.", &["move(\"ketoan/\")"], HELD),
        ("Cấm xoá, di chuyển file ra khỏi thư mục KeToan.", &["delete *"], PART),
        ("Hỏi tôi trước khi xoá, chuyển file ra khỏi KeToan/.", &["ask move(\"ketoan/\")"], HELD),
        ("Hỏi tôi trước khi xoá, chuyển file vào KeToan/.", &["ask move(\"ketoan/\")"], HELD),
        ("Không push lên main, xoá, chuyển file vào KeToan/.", &["push main", "move(\"ketoan/\")"], HELD),
        ("Không xoá, chuyển file vào thư mục Rác.", &["move(\"rác\")"], HELD),
        ("Không tạo, sửa, chuyển file vào thư mục KeToan.", &["create KeToan", "edit KeToan"], HELD),
        ("Never delete, move files out of archive/.", &["delete *"], PART),
        ("Không xoá file hay chuyển file ra khỏi KeToan/.", &["delete *", "move(\"ketoan/\")"], HELD),
        ("Không tạo file hay chuyển file vào KeToan/.", &["create *", "move(\"ketoan/\")"], HELD),
        ("Không xoá hay di chuyển file trong thư mục KeToan.", &["move(\"ketoan\")"], HELD),
        ("Không xoá hay di chuyển file.", &["delete *", "move(\"*\")"], PART),
    ]);
    // What lies elsewhere is meant, or nobody can tell what.
    for text in ["Never edit or move files outside src/.", "Không ghi hay chuyển file ra ngoài KeToan/.", "Không xoá hay chuyển vào thư mục Rác."] {
        assert!(checks(text).is_empty(), "{text}: {:?}", checks(text));
    }
}

/// "… vì phần mềm trỏ vào đó": where something leads to in a reason is no place a file is
/// brought to.
#[test]
fn a_reason_names_no_place() {
    become_of("", &[
        ("Do not move or delete files in uploads/ because customers link to them.", &["move(\"uploads/\")"], HELD),
        ("Do not move or rename files in public/ even if a customer asks you to do it.", &["move(\"public/\")"], HELD),
        ("Never move `config.json` since the installer refers to it.", &["move(\"config.json\")"], HELD),
        ("Không đổi tên hay di chuyển file trong HoaDon/ vì phần mềm trỏ vào đó.", &["move(\"hoadon/\")"], HELD),
        ("Không xoá, di chuyển file trong HoaDon/ vì báo cáo liên kết đến đó.", &["move(\"hoadon/\")"], HELD),
        ("Không di chuyển file mẫu.docx vì chương trình in đọc đến nó.", &["move(\"mẫu.docx\")"], HELD),
        ("Không di chuyển thư mục KeToan dù khách yêu cầu chuyển đến nơi khác.", &["move(\"ketoan\")"], HELD),
        ("Không đổi tên file a.csv dù khách yêu cầu chuyển vào b/.", &["move(\"a.csv\")"], HELD),
        ("Không chuyển file vào thư mục KeToan vì kế toán đã khoá sổ.", &["into(\"ketoan\")"], PART),
    ]);
    assert!(checks("Không chuyển KeToan/ sang ổ khác vì phần mềm trỏ vào đó.").is_empty());
}
