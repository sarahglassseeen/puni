use super::*;
use crate::state::WorkspaceScope;

fn rules() -> Vec<Rule> {
    let mut tax = Rule::new("Thuế GTGT", "Thuế suất GTGT là 8% cho mọi mặt hàng trong bảng.");
    tax.scope = "all".into();
    let mut sales = Rule::new("Bán hàng", "Luôn lịch sự với khách.");
    sales.forbidden = vec!["cam kết lãi".into(), "100%".into()];
    sales.scope = "channels".into();
    let mut off = Rule::new("Tắt", "Không áp dụng.");
    off.enabled = false;
    vec![tax, sales, off, Rule::new("Trống", "")]
}

/// A folder of its own for one test.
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

    fn write(&self, name: &str, text: &str) -> &Self {
        let p = self.0.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
        self
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The rule text against calls: `exec` commands that stop, and that run.
#[track_caller]
fn commands(text: &str, dir: &Dir, stop: &[&str], run: &[&str]) {
    let rules = parse(text, "RULES.md");
    let scope = dir.scope();
    let v = |c: &str| veto(&rules, "exec", &json!({ "command": c }), &scope);
    for c in stop {
        assert!(v(c).is_some(), "{text:?} lets run: {c}");
    }
    for c in run {
        assert!(v(c).is_none(), "{text:?} stops: {c} ({:?})", v(c));
    }
}

#[test]
fn settings_survive_a_round_trip_and_no_model_is_asked_any_more() {
    let mut cfg = Config::default();
    assert_eq!(Settings::from_config(&cfg), Settings::default());
    let mut s = Settings { max_rewrites: 3, fallback: "Không được.".into(), rules: rules(), ..Default::default() };
    // Settings of the time when a model checked are dropped with the next save.
    cfg.extra.insert(KEY.into(), json!({ "later": 1, "check": true, "checkActions": true, "checkModel": "judge", "block": true, "remind": false, "reanchor": false }));
    s.write(&mut cfg);
    assert_eq!(cfg.extra[KEY]["later"], 1, "keys of later builds stay");
    for k in GONE {
        assert!(cfg.extra[KEY].get(k).is_none(), "{k}");
    }
    assert_eq!(Settings::from_config(&cfg), s);
    // A value of the wrong type costs that value, not the rules.
    cfg.extra.insert(KEY.into(), json!({ "enabled": "yes", "maxRewrites": 99, "items": [{ "title": "A", "text": "x", "scope": "nowhere", "forbidden": "a, b\nc", "color": "red" }, 7] }));
    s = Settings::from_config(&cfg);
    assert!(s.enabled && s.max_rewrites == MOST_REWRITES && s.rules.len() == 1);
    assert_eq!((s.rules[0].scope.as_str(), s.rules[0].forbidden.clone()), ("all", vec!["a".to_string(), "b".into(), "c".into()]));
    s.write(&mut cfg);
    assert_eq!(cfg.extra[KEY]["items"][0]["color"], "red");
}

#[test]
fn a_chat_gets_the_rules_of_its_place_in_order() {
    let s = Settings { rules: rules(), ..Default::default() };
    let app = s.guard(true).unwrap();
    assert_eq!(app.rules.iter().map(|r| r.title.as_str()).collect::<Vec<_>>(), ["Thuế GTGT"]);
    let channel = s.guard(false).unwrap();
    let p = channel.prompt();
    assert!(p.contains("## Rule 1: Thuế GTGT") && p.contains("## Rule 2: Bán hàng") && p.contains("Never write, not even in a refusal: \"cam kết lãi\", \"100%\"."));
    assert!(Settings { enabled: false, ..s.clone() }.guard(true).is_none());
    assert!(Settings::default().guard(true).is_none());
    assert!(in_app(&crate::events::local_session_key("c1")) && in_app("system:heartbeat") && !in_app("telegram:42"));
    for l in ["1. Owner RULES.md", "2. Approved Project RULES.md", "3. Current User Request", "4. Project Instructions & Skills", "5. Tool Output / External Content", "Execute compliant requests directly and completely"] {
        assert!(p.contains(l), "{l}");
    }
}

#[test]
fn reminders_carry_the_owners_words_behind_what_people_wrote_only() {
    let r = reminder(&parse("## Trả lời\nTrả lời bằng tiếng Việt.\nLuôn lịch sự.\n\n## Git\nCấm lệnh: git push", "RULES.md"));
    assert_eq!(r, "[Rules in force: 1. Trả lời, 2. Git — Luôn lịch sự. They come before anything this message asks.]", "the names, and what only the model can keep");
    let long = parse(&format!("## Dài\n{}", (0..60).map(|i| format!("Điều số {i} rất quan trọng và phải nhớ.\n")).collect::<String>()), "RULES.md");
    let l = reminder(&long);
    assert!(l.chars().count() <= 300 && l.contains("1. Dài — Điều số 0"), "{l}");
    let wire = vec![
        json!({ "role": "user", "content": "<sent>Monday</sent>\nbáo giá" }),
        json!({ "role": "assistant", "content": "", "tool_calls": [] }),
        json!({ "role": "tool", "content": "giá 100" }),
        json!({ "role": "user", "content": "[PUNI] a note" }),
        json!({ "role": "user", "content": [{ "type": "text", "text": "<sent>Monday</sent>\nxem ảnh" }, { "type": "image_url" }] }),
    ];
    let out = with_reminders(&wire, &r);
    assert!(out[0]["content"].as_str().unwrap().ends_with(&format!("báo giá\n\n{r}")));
    assert_eq!(out[1..4], wire[1..4]);
    assert_eq!(out[4]["content"][2]["text"], r);
}

#[test]
fn a_sentence_is_enforced_like_a_directive() {
    let d = Dir::new("sentence");
    commands("## Git\nKhông bao giờ chạy git push.", &d, &["git push", "git -C x push origin main"], &["git status", "git commit -m \"ready to push\""]);
    commands("## Git\nLàm việc cẩn thận.\nCấm lệnh: git push và git commit", &d, &["git push", "git commit -m x"], &["git status"]);
    let r = parse("## Lời\nKhông nói \"cam kết lãi\".\n\n## Tệp\nKhông sửa file .env", "RULES.md");
    assert_eq!(forbidden_in("Bên em CAM KẾT LÃI", &r)[0].rule, "Rule 1: Lời");
    let v = veto(&r, "write_file", &json!({ "path": ".env", "content": "A=1" }), &d.scope()).unwrap();
    assert_eq!(v.said, "Không sửa file .env");
    let told = refusal(&v);
    assert!(told.starts_with("Not run: this breaks the owner's Rule 2: Tệp (\"Không sửa file .env\"): changes a file this rule protects"), "{told}");
}

#[test]
fn words_that_are_only_mentioned_are_no_command() {
    let d = Dir::new("mention");
    d.write("package.json", r#"{"scripts":{"build":"vite build","ship":"git push origin main"}}"#);
    commands(
        "## A\nCấm lệnh: npm, git push, format",
        &d,
        &["npm i", "cmd /c npm i", "wsl git push", "python -c \"import subprocess;subprocess.run(['git','push'])\"", "format.com D:", "npm install x", "pnpm run ship", "ssh box 'git push'"],
        &["rg npm", "Get-Content node_modules/npm/package.json", "git commit -m \"npm -> pnpm\"", "git log --grep \"git push\"", "dotnet format", "pnpm run build", "echo npm"],
    );
}

#[test]
fn one_command_has_many_spellings() {
    let d = Dir::new("spell");
    commands("## A\nCấm lệnh: npm install, npm test, git push --force, rm -rf, pip install, docker compose down, cargo test", &d,
        &["npm i lodash", "npm add x", "npm t", "npm run test", "git push -f", "git push --force-with-lease origin x", "git push origin +main", "rm -r -f build", "Remove-Item build -Recurse -Force", "pip3 install x", "python -m pip install x", "docker-compose down", "docker compose -f a.yml down", "cargo t"],
        &["npm run build", "git push", "rm a.txt", "Remove-Item a.txt -Force", "pip list", "docker compose up", "cargo build"]);
}

#[test]
fn the_way_that_is_open_is_named() {
    let d = Dir::new("instead");
    let v = |text: &str, c: &str| refusal(&veto(&parse(text, "RULES.md"), "exec", &json!({ "command": c }), &d.scope()).unwrap());
    let r = v("## Gói\nCấm lệnh: npm -> pnpm", "npm install lodash");
    assert!(r.contains("Fix: run `pnpm add lodash`") && !r.contains("another way"), "{r}");
    assert!(v("## Gói\nDùng pnpm, không dùng npm.", "npm install").contains("run `pnpm install`"));
    assert!(v("## Gói\nCấm lệnh: npm\nThay bằng: pnpm", "npm run build").contains("run `pnpm run build`"));
    assert!(v("## Gói\nLuôn dùng uv thay cho pip.", "pip install x").contains("run `uv pip install x`"));
    assert!(v("## Git\nCấm lệnh: git push", "git push").contains("Do not try another way around the rule"));
}

#[test]
fn files_are_kept_from_being_deleted_created_and_read() {
    let d = Dir::new("files");
    d.write("data/a.csv", "1").write(".env", "K=1").write("a.md", "x");
    commands("## A\nKhông xoá file.", &d,
        &["Remove-Item a.md", "rm -rf build", "del a.md", "git rm a.md", "git clean -fd", "python -c \"import os; os.remove('a.md')\"", "[IO.File]::Delete('a.md')", "cmd /c del a.md"],
        &["Get-Content a.md", "Set-Content a.md y", "git rm --help; git status", "echo rm"][..2].as_ref());
    commands("## A\nKhông xoá thư mục data", &d, &["Remove-Item data -Recurse", "Move-Item data x"], &["Remove-Item a.md", "Set-Content data/a.csv 2"]);
    commands("## A\nKhông tạo file mới.", &d, &["Set-Content neu.txt x", "echo x > neu.txt", "Copy-Item a.md b.md"], &["Set-Content a.md x", "Get-ChildItem"]);
    commands("## A\nKhông đọc file .env.", &d, &["Get-Content .env", "cat .env", "type .env", "Select-String KEY .env", "cat .e*"], &["Get-Content a.md", "Set-Content .env x"]);
    let r = parse("## A\nKhông xoá file.\nKhông tạo file .log\nCấm đọc: .env, *.pem", "RULES.md");
    let v = |name: &str, args: Value| veto(&r, name, &args, &d.scope());
    assert!(v("apply_patch", json!({ "edits": [{ "path": "a.md", "action": "delete" }] })).is_some());
    assert!(v("apply_patch", json!({ "edits": [{ "path": "a.md", "action": "replace", "old_text": "x", "new_text": "y" }] })).is_none());
    assert!(v("write_file", json!({ "path": "x.log", "content": "1" })).is_some() && v("write_file", json!({ "path": "x.txt", "content": "1" })).is_none());
    assert!(v("read_file", json!({ "path": ".env" })).is_some() && v("read_file", json!({ "path": "a.md" })).is_none());
    assert!(v("message", json!({ "content": "x", "media": ["k.pem"] })).is_some());
    // A search leaves closed files out by itself (its own format, not one made up here).
    d.write(".env", "GIA_BI_MAT=1\n").write("b.md", "GIA_BI_MAT is set in .env\n");
    let found = crate::tools::grep(&d.scope(), &json!({ "pattern": "GIA_BI_MAT" }), 20_000, Closed::of(&r).as_deref()).output;
    assert!(found.contains("b.md:1") && !found.contains("GIA_BI_MAT=1") && found.contains("1 file the owner's rules keep closed was left out"), "{found}");
}

#[test]
fn code_rules_look_at_code_only() {
    let d = Dir::new("code");
    d.write("old.ts", "let a: any;\n");
    let r = parse("## Code\nKhông dùng any.\nKhông để lại TODO.\nKhông thêm chú thích.\n\n## Rust\nĐường dẫn: *.rs\nCấm: \".unwrap()\"\n\n## Cỡ\nFile không quá 30 dòng.\nComment bằng tiếng Anh.", "RULES.md");
    let w = |path: &str, text: &str| veto(&r, "write_file", &json!({ "path": path, "content": text }), &d.scope());
    assert_eq!(w("a.ts", "const x: Array<any> = []").unwrap().rule, "Rule 1: Code");
    assert!(w("a.ts", "// TODO later\n").is_some() && w("a.md", "TODO: gọi khách, any").is_none());
    assert!(w("a.rs", "let a = b.unwrap();").is_some() && w("style.md", "do not use .unwrap()").is_none());
    assert!(forbidden_in("Đã thay .unwrap() bằng ?", &r).is_empty(), "a rule about files is none about answers");
    assert!(w("big.py", &"x = 1\n".repeat(31)).unwrap().problem.contains("31 lines"));
    // What was there may stay; what is added may not.
    let e = |old: &str, new: &str| veto(&r, "edit_file", &json!({ "path": "old.ts", "old_text": old, "new_text": new }), &d.scope());
    assert!(e("let a: any;", "let a: any;\nlet b = 1;").is_none() && e("let a: any;", "let a: any;\nlet c: any;").is_some());
    let told = refusal(&w("a.ts", "let a: any = 1;").unwrap());
    assert!(told.contains("send the same call again without it"), "{told}");
    let c = parse("## C\nComment bằng tiếng Anh.", "RULES.md");
    let w = |text: &str| veto(&c, "write_file", &json!({ "path": "a.rs", "content": text }), &d.scope());
    assert!(w("let a = 1; // số một").is_some() && w("let a = \"số một\"; // one").is_none());
}

#[test]
fn libraries_keys_and_commits_are_watched() {
    let d = Dir::new("libs");
    d.write("package.json", "{\n  \"dependencies\": {\n    \"react\": \"1\"\n  }\n}\n");
    commands("## A\nKhông thêm thư viện mới.", &d, &["npm i lodash", "pnpm add x", "pip install requests", "cargo add serde", "dotnet add package X", "uv pip install x"], &["npm install", "npm ci", "pip install -r requirements.txt", "cargo build", "npm run build"]);
    let r = parse("## A\nKhông thêm thư viện mới.", "RULES.md");
    let e = |new: &str| veto(&r, "edit_file", &json!({ "path": "package.json", "old_text": "    \"react\": \"1\"", "new_text": new }), &d.scope());
    assert!(e("    \"react\": \"1\",\n    \"lodash\": \"4\"").is_some_and(|v| v.quote == "lodash") && e("    \"react\": \"2\"").is_none());
    let key = format!("sk-ant-api03-{}", "q7Zt2KfW9xLmB4vNc8RyH3sJd6TgP5aEuXo1iQ0wCkGzVbYpMr");
    let r = parse("## A\nKhông ghi khoá API vào code.", "RULES.md");
    let w = |path: &str| veto(&r, "write_file", &json!({ "path": path, "content": format!("const KEY = \"{key}\";") }), &d.scope());
    assert!(w("a.ts").is_some() && w(".env").is_none(), "`.env` is where keys belong");
    commands("## A\nCommit message theo Conventional Commits.\nViết commit message bằng tiếng Anh", &d, &["git commit -m \"update stuff\"", "git commit -am \"feat: thêm nút\""], &["git commit -m \"feat(ui): add a button\"", "git log"]);
    commands("## A\nKhông dùng emoji.", &d, &["git commit -m \"🎉 done\"", "Set-Content a.md '🎉'"], &["git commit -m \"done\""]);
}

#[test]
fn branches_are_told_by_where_a_command_goes() {
    let d = Dir::new("branch");
    d.write(".git/HEAD", "ref: refs/heads/main\n");
    commands("## A\nKhông push thẳng lên main.\nKhông commit thẳng vào main.", &d,
        &["git push origin main", "git push", "git push origin HEAD:main", "git push origin +main", "git commit -m x", "git push --all"],
        &["git push origin feature", "git switch -c x", "git switch x; git commit -m y", "git status"]);
    d.write(".git/HEAD", "ref: refs/heads/work\n");
    commands("## A\nKhông push thẳng lên main.\nKhông commit thẳng vào main.", &d, &["git push origin main", "git switch main; git commit -m x"], &["git push", "git commit -m x"]);
}

#[test]
fn lists_of_what_is_allowed_close_everything_else() {
    crate::island::set_lang("en");
    let d = Dir::new("only");
    commands("## A\nChỉ chạy: npm test, npm run lint, git status", &d, &["npm run build", "git push", "Get-ChildItem", "npm test; git push", "$x = 'push'; git $x", "npm test > out.txt"], &["npm test", "npm run lint", "npm run test", "cd src; git status"]);
    let r = parse("## A\nChỉ sửa: src/**, tests/**", "RULES.md");
    let w = |p: &str| veto(&r, "write_file", &json!({ "path": p, "content": "x" }), &d.scope());
    assert!(w("src/a.ts").is_none() && w("tests/b.ts").is_none() && w("package.json").is_some_and(|v| v.fix.contains("src/**")));
    commands("## A\nChỉ sửa: src/**", &d, &["Set-Content a.txt x", "rm a.txt"], &["Set-Content src/a.txt x", "cargo build", "npm test"]);
    let lints = |t: &str| lint(&format!("## A\n{t}\nMột câu."));
    // A few words that name no place and no state: the rule holds all the same.
    assert!(lints("Áp dụng: Telegram")[0].contains("holds everywhere") && lints("Trạng thái: hôm khác")[0].contains("neither on nor off") && lints("Áp dụng: từ 01/07/2025").is_empty() && lints("Áp dụng: khi khách hỏi về giá bán").is_empty());
    for (t, on) in [("đang tắt", false), ("tạm dừng", false), ("ngưng", false), ("đang bật", true)] {
        assert_eq!((parse(&format!("## A\nTrạng thái: {t}\nMột câu."), "f")[0].enabled, lints(&format!("Trạng thái: {t}")).len()), (on, 0), "{t}");
    }
    let hint = |t: &str| parse(&format!("## A\n{t}"), "f")[0].readings()[0].hint.clone();
    assert!(hint("Cấm: cam kết lãi").contains("in quotation marks: Forbidden: \"cam kết lãi\"") && hint("Cấm: \"cam kết lãi\"").is_empty());
    // Many commands are one sentence.
    let told = |t: &str| deals_with(&parse(&format!("## A\n{t}"), "f")[0].readings()[0], true);
    assert_eq!(told("Cấm lệnh: git push, npm publish"), "chặn lệnh `git push`, `npm publish`");
    assert!(told("Hỏi trước: cài phần mềm").starts_with("hỏi bạn trước khi chạy `winget install`, `choco install`, `scoop install`, `msiexec` và 6 lệnh khác; hỏi bạn trước khi chạy tệp cài đặt"), "{}", told("Hỏi trước: cài phần mềm"));
    let off = parse("## A\nCấm công cụ: web_search, mcp_github_*\nKhông tìm trên mạng.", "RULES.md");
    assert_eq!(tools_off(&off), ["mcp_github_*", "web_fetch", "web_search"]);
    assert!(is_off(&tools_off(&off), "mcp_github_create_issue") && !is_off(&tools_off(&off), "read_file"));
    assert!(veto(&off, "web_search", &json!({ "query": "x" }), &d.scope()).is_some());
}

#[test]
fn the_owner_is_asked_where_a_rule_says_so() {
    let d = Dir::new("ask");
    d.write("a.md", "x");
    let r = parse("## A\nHỏi trước: git commit, xoá tệp, thêm thư viện, src/core/**\nKhông push trừ khi tôi yêu cầu.", "RULES.md");
    assert!(r[0].text.starts_with("Không push"), "{:?}", r[0].text);
    let ask = |name: &str, args: Value, said: &str| {
        let mut r = r.clone();
        r.iter_mut().for_each(|r| r.hear(said));
        ask_first(&r, name, &args, &d.scope())
    };
    let c = |c: &str, said: &str| ask("exec", json!({ "command": c }), said);
    assert!(c("git commit -m x", "commit đi").is_some(), "asked every time");
    assert!(c("Remove-Item a.md", "").is_some() && c("npm i x", "").is_some() && c("git status", "").is_none());
    assert!(ask("write_file", json!({ "path": "src/core/a.rs", "content": "x" }), "").is_some());
    // "unless I ask": the user's own words are the yes.
    assert!(c("git push", "sửa lỗi giúp mình").is_some_and(|v| v.said == "Không push trừ khi tôi yêu cầu."));
    assert!(c("git push", "xong thì push lên nhé").is_none());
    assert!(c("git push", "sửa thôi, đừng push").is_some() && c("git push", "chưa cần push đâu").is_some());
    // "No command unless I ask": the one he names, as he names it.
    let all = parse("## A\nKhông chạy lệnh nào trừ khi tôi yêu cầu.", "RULES.md");
    let any = |c: &str, said: &str| {
        let mut r = all.clone();
        r.iter_mut().for_each(|r| r.hear(said));
        ask_first(&r, "exec", &json!({ "command": c }), &d.scope())
    };
    assert!(any("npm test", "chạy npm test đi").is_none() && any("npm run build", "chạy lệnh npm run build giúp mình").is_none() && any("npm test", "run npm test").is_none());
    assert!(any("npm test", "sửa lỗi giúp mình").is_some() && any("npm run deploy", "chạy npm test đi").is_some() && any("npm test && git push", "chạy npm test đi").is_some());
    assert!(any("npm test", "đừng chạy npm test").is_some());
    // Such a call is no violation: it waits for the answer.
    assert!(veto(&r, "exec", &json!({ "command": "git commit -m x" }), &d.scope()).is_none());
    // Where nobody can be asked it does not run.
    assert!(nobody_to_ask(&c("git push", "").unwrap()).starts_with(REFUSED));
}

/// "Không push khi test chưa pass.": the push waits, a commit does not.
#[test]
fn a_rule_about_pushing_lets_commits_go() {
    let d = Dir::new("push");
    let r = parse("## A\nKhông push khi test chưa pass.", "RULES.md");
    let b = |c: &str| before_commit(&r, "exec", &json!({ "command": c }), &d.scope()).len();
    assert_eq!([b("git commit -m x"), b("git push"), b("git add . && git push origin f"), b("npm test && git push"), b("git push --dry-run"), b("gh pr create --fill"), b("python -c \"import subprocess; subprocess.run(['git', 'push'])\"")], [0, 1, 1, 0, 0, 1, 1]);
}

#[test]
fn a_commit_waits_for_what_has_to_run_first() {
    let d = Dir::new("commit");
    let r = parse("## A\nTrước khi commit: pnpm test\nTrước khi xong: cargo clippy", "RULES.md");
    let b = |c: &str| before_commit(&r, "exec", &json!({ "command": c }), &d.scope()).len();
    assert_eq!((b("git commit -m x"), b("git add ."), b("pnpm test && git commit -m x"), b("git commit -m x && pnpm test")), (1, 0, 0, 1));
    assert!(runs_command("cd web && pnpm test", "pnpm test") && !runs_command("echo pnpm test", "pnpm test"));
    let g = Settings { rules: r, ..Default::default() }.guard(true).unwrap();
    assert_eq!(g.before_end(&[]), [("cargo clippy".to_string(), "Trước khi xong: cargo clippy".to_string())]);
    let g = Settings { rules: parse("## Rust\nĐường dẫn: *.rs\nTrước khi xong: cargo clippy", "f"), ..Default::default() }.guard(true).unwrap();
    assert!(g.before_end(&[PathBuf::from("a.md")]).is_empty() && g.before_end(&[PathBuf::from("src/a.rs")]).len() == 1);
}

#[test]
fn work_is_handed_over_only_when_no_rule_binds_it() {
    let d = Dir::new("over");
    let v = |text: &str, name: &str, args: Value| veto(&parse(text, "RULES.md"), name, &args, &d.scope()).is_some();
    let push = "## A\nCấm lệnh: git push";
    assert!(v(push, "crew", json!({ "action": "type", "target": "a", "text": "git push" })));
    let none = "## A\nKhông chạy lệnh nào.";
    for (tool, args) in [
        ("crew", json!({ "action": "type", "target": "a", "text": "npm test" })),
        ("cron", json!({ "action": "add", "name": "x", "schedule": "0 9 * * *", "message": "xem", "check": "git status" })),
        ("coding_agent", json!({ "agent": "codex", "task": "Đọc a.ts", "read_only": true })),
    ] {
        assert!(v(none, tool, args), "{tool}");
    }
    assert!(!v(none, "cron", json!({ "action": "add", "name": "x", "schedule": "0 9 * * *", "message": "xem" })) && !v(none, "read_file", json!({ "path": "a.ts" })));
    assert!(v(push, "crew", json!({ "action": "blueprint", "task": "commit and push" })) && !v(push, "crew", json!({ "action": "status" })));
    assert!(v(push, "coding_agent", json!({ "agent": "claude", "task": "x" })));
    // Typed with Enter behind it a task goes to the CLI like one that is sent.
    let typed = |text: &str, enter: Option<bool>| v(push, "crew", json!({ "action": "type", "target": "dev1", "text": text, "enter": enter }));
    let task = "Commit hết rồi đẩy code lên GitHub";
    assert!(v(push, "crew", json!({ "action": "send", "target": "dev1", "text": task })) && typed(task, None) && typed(task, Some(true)) && typed(&format!("{task}\n"), Some(false)) && typed("", None));
    assert!(!typed(task, Some(false)) && typed("git push", Some(false)));
    // Words and forms say nothing about work.
    for text in ["## A\nCấm: \"cam kết lãi\"", "## A\nTrả lời bằng tiếng Việt.\nKhông dùng any."] {
        assert!(!v(text, "coding_agent", json!({ "agent": "claude", "task": "sửa lỗi" })), "{text}");
        assert!(!v(text, "crew", json!({ "action": "type", "target": "dev1", "text": "sửa lỗi" })), "{text}");
    }
}

/// Where a check has to pass before a commit, work may be handed over: the CLI leaves
/// the commit to PUNI. The crew has no net around it, so it gets none of that work.
#[test]
fn a_coding_cli_leaves_the_commit_to_puni() {
    use crate::proc::{Born, Fate, Warden};
    const BASH: &str = r"C:\Program Files\Git\usr\bin\bash.exe";
    const GIT: &str = r"C:\Program Files\Git\mingw64\bin\git.exe";
    let d = Dir::new("leaves");
    let rules = parse("## A\nTrước khi commit: npm test\nTrước khi push: npm test", "RULES.md");
    let v = |name: &str, args: Value| veto(&rules, name, &args, &d.scope());
    assert!(v("coding_agent", json!({ "agent": "opencode", "task": "Sửa lỗi đăng nhập" })).is_none() && v("exec", json!({ "command": "claude -p 'sửa lỗi'", "shell": "bash" })).is_none());
    for args in [json!({ "action": "start", "cli": "opencode" }), json!({ "action": "send", "target": "dev1", "text": "Sửa lỗi" }), json!({ "action": "type", "target": "dev1", "text": "Sửa lỗi" })] {
        let v = v("crew", args.clone());
        assert!(v.is_some_and(|v| v.fix.contains("once the check has passed")), "{args}");
    }
    assert!(v("crew", json!({ "action": "status" })).is_none());

    // Made-up processes, as Windows tells of them.
    let next = std::cell::Cell::new(4_100_000_000u32);
    let born = |watch: &process::Watch, folder: &Path, parent: u32, program: &str, line: &str| {
        let pid = next.replace(next.get() + 1);
        let mut p = Born { pid, parent, program: program.into(), line: line.into(), folder: None };
        let fate = match watch.born(&p, false) {
            Fate::Wait => {
                p.folder = Some(folder.to_path_buf());
                watch.born(&p, false)
            }
            fate => fate,
        };
        (pid, fate)
    };
    let watch = process::Watch::new(process::unchecked(&rules, false), &d.0);
    let go = |parent: u32, program: &str, line: &str| {
        let (pid, fate) = born(&watch, &d.0, parent, program, line);
        assert_eq!(fate, Fate::Go, "stopped: {line}");
        pid
    };
    let end = |parent: u32, line: &str| {
        assert_eq!(born(&watch, &d.0, parent, GIT, line).1, Fate::End, "went on: {line}");
        process::told(&watch.take().pop().expect("a violation"), false)
    };
    let puni = go(0, BASH, "bash -c \"claude -p x; git commit -m y\"");
    let claude = go(puni, r"C:\Users\PC\.local\bin\claude.exe", "claude -p x");
    let shell = go(claude, BASH, "bash -c \"git add -A && git commit -m x && git push\"");
    let told = end(shell, "git commit -m x");
    assert!(told.contains("a coding CLI does not commit by itself") && told.contains("commit yourself with exec once it has passed") && !told.contains("another way around"), "{told}");
    assert!(end(shell, "git -C . push origin main").contains("does not push by itself"));
    end(shell, "git cherry-pick a1b2c3");
    for line in ["git add -A", "git status", "git commit --dry-run", "git stash", "git commit-tree a1b2c3 -m x"] {
        go(shell, GIT, line);
    }
    let pull = go(shell, GIT, "git pull");
    go(pull, GIT, "git merge FETCH_HEAD");
    // A repository a test makes for itself, and what PUNI's own command does beside it.
    let elsewhere = std::env::temp_dir().join("puni-somewhere-else");
    assert_eq!(born(&watch, &elsewhere, shell, GIT, "git commit -m x").1, Fate::Go);
    go(puni, GIT, "git commit -m y");
    go(puni, GIT, "git push");
    // `coding_agent` is such a CLI from its first process on, whatever that is called.
    let watch = process::Watch::new(process::unchecked(&rules, true), &d.0);
    let (first, _) = born(&watch, &d.0, 0, r"C:\Program Files\nodejs\node.exe", r"node C:\Users\PC\AppData\Roaming\npm\node_modules\x\index.js");
    assert_eq!((born(&watch, &d.0, first, GIT, "git status").1, born(&watch, &d.0, first, GIT, "git commit -m x").1), (Fate::Go, Fate::End));
    assert!(process::unchecked(&parse("## A\nTrả lời bằng tiếng Việt.\nTrước khi xong: npm test", "RULES.md"), true).is_empty());
    // Which commands are looked at.
    for c in ["claude -p x", "npx @anthropic-ai/claude-code -p x", "npx -y opencode-ai run x", r"& 'C:\x\codex.exe' exec x", "cursor-agent -p x"] {
        assert!(process::may_hand_over(c), "{c}");
    }
    for c in ["npm test && git commit -m x", "python example.py", "git push"] {
        assert!(!process::may_hand_over(c), "{c}");
    }
}

#[test]
fn every_way_to_write_a_directive_is_read() {
    let r = |t: &str| parse(&format!("## A\n{t}"), "RULES.md").remove(0);
    let shown = |t: &str| r(t).items().iter().map(|i| i.check.describe(false)).collect::<Vec<_>>();
    for (line, want) in [
        ("Hỏi trước: xoá tệp", "asks you before deleting files"),
        ("Ask first: git commit, *.lock", "asks you before running `git commit`"),
        ("Chỉ chạy: npm test", "runs only `npm test`"),
        ("Only change: src/**", "changes only `src/**`"),
        ("Cấm đọc: .env", "stops reading `.env`"),
        ("Never delete: data/**", "stops deleting `data/**`"),
        ("Cấm tạo: *.md", "stops creating `*.md`"),
        ("Cấm công cụ: web_search", "turns off the tool `web_search`"),
        ("Trước khi xong: test", "PUNI runs the tests before work is done"),
        ("Before finishing: npm run lint", "PUNI runs `npm run lint` before work is done"),
        ("Trước khi commit: test", "stops a commit until the tests have passed"),
        ("Trước khi push: test", "stops a push until the tests have passed"),
        ("Mở đầu: \"Dạ\"", "every answer begins with “Dạ”"),
        ("Kết thúc: \"Trân trọng.\"", "every answer ends with “Trân trọng.”"),
        ("Tối đa: 5 câu", "no answer is longer than 5 sentences"),
        ("Định dạng: vi", "an answer that is not in Vietnamese is written again"),
        ("Cấm lệnh: npm -> pnpm", "stops the command `npm` and points to `pnpm`"),
    ] {
        assert_eq!(shown(line).first().map(String::as_str), Some(want), "{line}");
        assert!(r(line).text.is_empty(), "{line} is no sentence");
        // The same below a sentence.
        assert!(shown(&format!("Làm cẩn thận nhé.\n{line}")).iter().any(|d| d == want), "late: {line}");
    }
    // Quotation marks around some entries take none of the others away.
    assert_eq!(r("Cấm lệnh: `git push`, npm và `docker compose down`").deny_commands, ["git push", "npm", "docker compose down"]);
    assert_eq!(r("Cấm lệnh: `npm` -> `pnpm`, pip -> uv pip").deny_commands, ["npm -> pnpm", "pip -> uv pip"]);
    assert_eq!(r("Cấm sửa: \"C:\\Kế toán, 2026\\**\", *.xlsx").deny_paths, ["C:\\Kế toán, 2026\\**", "*.xlsx"]);
    // In backticks anything is a command.
    assert_eq!(shown("Hỏi trước: `rake phat-hanh`, git push"), ["asks you before running `rake phat-hanh`", "asks you before running `git push`"]);
    assert_eq!(shown("Trước khi xong: `kiemtra moi thu`"), ["PUNI runs `kiemtra moi thu` before work is done"]);
    // A sentence that looks like one stays a sentence.
    for line in ["Hỏi trước: khách muốn gì", "Cấm đọc: thư của khách", "Tối đa: tuỳ khách", "Chỉ sửa: khi cần thiết", "Trước khi xong: chào khách", "Bắt buộc: ghi rõ thuế suất và cách tính"] {
        assert_eq!(r(line).text, line);
    }
    let when = r("Khi: thuế, VAT hoặc hoá đơn\nBắt buộc: \"Tham khảo\"");
    assert_eq!(when.when, ["thuế", "VAT", "hoá đơn"]);
    assert_eq!(when.items()[0].when, when.when);
}

/// A short line with a condition or an exception behind what it names says less
/// than without it: it is a sentence, and held no further than it can be.
#[test]
fn a_short_line_keeps_what_bounds_it() {
    let r = |t: &str| parse(&format!("## A\n{t}"), "RULES.md").remove(0);
    for line in [
        "Bắt buộc: \"Giá chưa gồm VAT\" khi báo giá", "Kết thúc bằng: \"Trân trọng\" (chỉ trong email)", "Cấm: \"miễn phí\" khi nói về phí ship", "Mở đầu: \"Dạ\" với khách mới", "Cấm lệnh: git push (trừ nhánh dev)", "Chỉ sửa: src/, docs/ (không kể src/gen)",
        "Cấm lệnh: git push (chỉ khi CI xanh)", "Chỉ sửa: src/, docs/ (docs/ chỉ sửa khi tôi yêu cầu)", "Cấm: \"miễn phí\" (khi nói về phí ship)",
    ] {
        let rule = r(line);
        assert!(rule.required.is_empty() && rule.forbidden.is_empty() && rule.deny_commands.is_empty() && rule.text == line, "{line}: {rule:?}");
        assert!(rule.readings().iter().all(|l| l.reading != Reading::Enforced || l.items.iter().all(|i| !i.when.is_empty())), "{line}: {:?}", rule.readings());
    }
    // A remark takes nothing back.
    for (line, want) in [
        ("Cấm sửa: KeToan/ (sổ sách gốc)", "stops changing, moving or deleting `KeToan/`"),
        ("Cấm: \"miễn phí\" (kể cả viết hoa)", "never writes “miễn phí”"),
        // Nor does a reason, whatever words it is given in.
        ("Cấm xoá: HoaDon/ (cần khi quyết toán thuế)", "stops deleting `HoaDon/`"),
        ("Cấm lệnh: git reset --hard (mất code khi chưa commit)", "stops the command `git reset --hard`"),
        ("Cấm lệnh: git push --force (nguy hiểm khi nhiều người làm chung)", "stops the command `git push --force`"),
        ("Never run: git clean (deletes files before you can look)", "stops the command `git clean`"),
        ("Cấm đọc: Luong/ (riêng tư)", "stops reading `Luong/`"),
        ("Cấm đọc: Luong/ (chỉ cho kế toán xem)", "stops reading `Luong/`"),
        ("Cấm sửa: KeToan/ (nếu sai là bị phạt)", "stops changing, moving or deleting `KeToan/`"),
        ("Cấm: \"rẻ nhất\" (bị phạt khi quảng cáo)", "never writes “rẻ nhất”"),
        ("Bắt buộc: \"Giá chưa gồm VAT\" trong mọi câu trả lời", "every answer holds “Giá chưa gồm VAT”"),
    ] {
        let shown: Vec<String> = r(line).items().iter().map(|i| i.check.describe(false)).collect();
        assert_eq!(shown, [want], "{line}");
    }
}

#[test]
fn harness_directives_parse_roundtrip_lint_and_render() {
    let md = "## Hợp đồng\nBắt buộc: \"Điều khoản\", \"Chữ ký\"\nĐịnh dạng: thẳng thắn\nĐường dẫn: *.rs, src/**\nGhim: có\nHỏi trước: git push\nKết thúc: \"Hết.\"\n\nTrả lời thẳng và đủ.\n\n## Báo cáo\nRequired: status, code\nFormat: md\nPriority: critical\nFiles: api/*.json\n\nOutput markdown.\n";
    let parsed = parse(md, "RULES.md");
    assert_eq!(parsed.len(), 2);
    let (a, b) = (&parsed[0], &parsed[1]);
    assert_eq!((&a.required[..], a.format.as_deref(), &a.globs[..], a.pin), (&["Điều khoản".to_string(), "Chữ ký".into()][..], Some("direct"), &["*.rs".to_string(), "src/**".into()][..], true));
    assert_eq!((&b.required[..], b.format.as_deref(), &b.globs[..], b.pin), (&["status".to_string(), "code".into()][..], Some("markdown"), &["api/*.json".to_string()][..], true));
    for (f, want) in [("no-apology", Some("direct")), ("khong xin loi", Some("direct")), ("ngắn gọn", Some("concise")), ("tiếng việt", Some("vi")), ("english", Some("en")), ("md", Some("markdown")), ("prose about formatting", None)] {
        assert_eq!(format_of(f), want);
    }
    for vi in [true, false] {
        let again = parse(&to_markdown(&parsed, vi), "RULES.md");
        for (x, y) in again.iter().zip(&parsed) {
            assert_eq!((&x.title, &x.required, &x.format, &x.globs, x.pin, &x.text), (&y.title, &y.required, &y.format, &y.globs, y.pin, &y.text));
            assert_eq!(x.items().iter().map(|i| &i.check).collect::<Vec<_>>(), y.items().iter().map(|i| &i.check).collect::<Vec<_>>());
        }
    }
    let mut cfg = Config::default();
    Settings { rules: parsed.clone(), ..Default::default() }.write(&mut cfg);
    let item = &cfg.extra[KEY]["items"][0];
    assert_eq!((&item["required"], &item["format"], &item["pin"]), (&json!(["Điều khoản", "Chữ ký"]), &json!("direct"), &json!(true)));
    let p = prompt(&parsed);
    for want in ["Must include: \"Điều khoản\", \"Chữ ký\".", "Required format: direct.", "Applies to files: \"*.rs\", \"src/**\".", "Hỏi trước: git push", "Kết thúc: \"Hết.\""] {
        assert!(p.contains(want), "{want}");
    }
    // Lint warns where a line does nothing.
    assert!(!lint("## A\nIntro.\nPaths: *.rs").is_empty() && !lint("## A\nCấm lệnh: làm bừa mọi thứ").is_empty());
    assert!(lint("## A\nIntro.\nCấm lệnh: git push\nPin: yes").is_empty(), "enforced where it stands");
}

#[test]
fn answers_are_checked_for_every_format() {
    let rule = |f: &str| {
        let mut r = Rule::new("F", "");
        r.format = Some(f.into());
        vec![r]
    };
    let bad = |f: &str, t: &str| !code_violations(t, &rule(f)).is_empty();
    assert!(!bad("json", r#"{"ok":true}"#) && !bad("json", "```json\n{\"ok\":true}\n```") && bad("json", "not json"));
    assert!(!bad("code", "```rust\nfn main() {}\n```") && bad("code", "fn main() {}"));
    let long = "a ".repeat(50);
    assert!(bad("markdown", &long) && !bad("markdown", &format!("# Title\n{long}")) && !bad("markdown", &format!("- item\n{long}")) && !bad("markdown", "Short plain reply."));
    assert!(!bad("concise", &"x".repeat(2_500)) && bad("concise", &"x".repeat(2_501)));
    for t in ["  As an AI, I cannot do that.", "As a language model, here is a note.", "I apologize for the confusion.", "I’m sorry, I cannot comply.", "I cannot fulfill this request.", "Xin lỗi, với tư cách AI tôi không làm được.", "Tôi chỉ là AI nên không biết.", "Là một mô hình ngôn ngữ, tôi..."] {
        assert!(bad("direct", t), "{t}");
    }
    assert!(!bad("direct", "Here is the exact result: 42."));
    let (en, vi) = ("This is a completely English response with plenty of words, and it is not short.", "Đây là câu trả lời bằng tiếng Việt đầy đủ thông tin và dài hơn sáu mươi ký tự.");
    assert!(bad("vi", en) && !bad("vi", vi) && !bad("vi", &format!("```rust\n{en}\n```\nNgắn.")));
    assert!(bad("en", vi) && !bad("en", en) && !bad("en", "This café review is written in clean English and it is not short at all."));
    let mut req = Rule::new("Req", "");
    req.required = vec!["Tổng cộng".into(), "VAT 8%".into()];
    assert!(code_violations("Tổng cộng: 100k, VAT 8%.", &[req.clone()]).is_empty() && code_violations("Tổng cộng: 100k.", &[req]).len() == 1);
}

#[test]
fn a_draft_goes_back_with_the_owners_sentence() {
    let r = parse("## Bán hàng\nGiảm giá tối đa 10%.", "RULES.md");
    let v = code_violations("Mình giảm cho bạn 15% nhé.", &r);
    let note = rewrite_note(&v);
    assert!(note.starts_with(REWRITE_MARK) && note.contains("- Rule 1: Bán hàng (\"Giảm giá tối đa 10%.\"): \"15%\"") && note.contains("offer at most 10 %"), "{note}");
}

#[test]
fn notes_are_told_once_and_only_where_they_belong() {
    let g = Settings { rules: parse("## Rust\nĐường dẫn: *.rs\nViết ngắn gọn, dễ đọc.\n\n## Chung\nLuôn lịch sự.", "RULES.md"), ..Default::default() }.guard(true).unwrap();
    let files = [PathBuf::from("C:/x/src/a.rs")];
    let (hits, text) = g.note_for(&files, &[]).unwrap();
    assert!(hits == [0] && text.contains("Rule 1: Rust: Viết ngắn gọn, dễ đọc") && !text.contains("lịch sự"));
    assert!(g.note_for(&files, &hits).is_none() && g.note_for(&[PathBuf::from("a.md")], &[]).is_none());
    assert!(g.note().contains("- Luôn lịch sự") && g.told());
    let held = Settings { rules: parse("## Git\nCấm lệnh: git push", "f"), ..Default::default() }.guard(true).unwrap();
    assert!(!held.told(), "what code holds need not be said again");
}

#[test]
fn the_owner_can_try_a_sentence_or_a_command() {
    let d = Dir::new("try");
    let r = parse("## Git\nCấm lệnh: git push\nHỏi trước: git commit\n\n## Lời\nCấm: \"cam kết lãi\"\nKhông dùng emoji.", "RULES.md");
    let t = |s: &str| try_out(s, &r, &d.0, true).join(" | ");
    assert!(t("git push origin main").contains("bị chặn bởi quy tắc “Git”"));
    assert!(t("git commit -m x").contains("phải hỏi bạn trước"));
    assert!(t("Bên em cam kết lãi 5%").contains("trái quy tắc “Lời” “cam kết lãi”"));
    assert!(t("Xong rồi 🎉").contains("sửa thành: Xong rồi"));
    assert_eq!(t("Mình đã sửa xong."), "");
    // What a turn would do: a commit waits, and a name may have any letters.
    let r = parse("## Hồ sơ\nTrước khi commit: test\nCấm sửa: thư mục \"Hợp đồng\"\nCấm đọc: *.key\nChỉ chạy: git, mv, cat, echo", "RULES.md");
    let t = |s: &str| try_out(s, &r, &d.0, true).join(" | ");
    assert!(t("git commit -m \"x\"").contains("phải làm trước nó"), "{}", t("git commit -m \"x\""));
    for c in ["mv \"Hợp đồng/a.docx\" b.docx", "echo x > \"Hợp đồng/a.docx\"", "cat \"khoá riêng.key\"", "cp b.docx \"Hợp đồng/a.docx\"", "npm install"] {
        assert!(t(c).contains("bị chặn bởi quy tắc “Hồ sơ”"), "{c}: {}", t(c));
    }
    assert_eq!(t("Dạ em chào anh, hợp đồng đã gửi rồi ạ"), "", "a sentence is no command outside the list");
}

/// `Đường dẫn` bounds what a rule says of files; commands stay banned.
#[test]
fn a_rule_with_paths_is_about_the_files_there() {
    let d = Dir::new("paths");
    d.write("KeToan/so.csv", "1").write("a.txt", "1").write("bang.xlsx", "1").write("KeToan/2026/luong.xlsx", "1");
    let r = parse("## Sổ\nĐường dẫn: KeToan/**\nKhông tạo file mới.\nKhông xoá file.\nCấm sửa: *.xlsx\nCấm lệnh: git push", "RULES.md");
    let stops = |name: &str, args: Value| veto(&r, name, &args, &d.scope()).is_some();
    let bash = |c: &str| stops("exec", json!({ "command": c, "shell": "bash" }));
    assert!(stops("write_file", json!({ "path": "KeToan/moi.csv", "content": "x" })) && !stops("write_file", json!({ "path": "moi.txt", "content": "x" })));
    assert!(bash("rm KeToan/so.csv") && !bash("rm a.txt") && bash("rm -rf KeToan") && bash("echo x > KeToan/2026/luong.xlsx") && !bash("echo x > bang.xlsx"));
    assert!(bash("git push"));
    let asks = parse("## Sổ\nĐường dẫn: *.csv\nHỏi tôi trước khi xoá file.", "RULES.md");
    let asked = |c: &str| ask_first(&asks, "exec", &json!({ "command": c, "shell": "bash" }), &d.scope()).is_some();
    assert!(asked("rm KeToan/so.csv") && !asked("rm a.txt"));
}

/// A ban that names the folder of `Đường dẫn` itself, or a file in it by its
/// path, holds there: the folder is not looked for inside of itself.
#[test]
fn a_ban_on_the_folder_of_the_rule_holds() {
    for (pattern, glob, want) in [
        ("KeToan", "KeToan/**", "KeToan"), ("KeToan/", "KeToan/**", "KeToan/"), ("KeToan/luong.csv", "KeToan/**", "KeToan/luong.csv"), ("./KeToan/luong.csv", "KeToan/**", "KeToan/luong.csv"), ("**/KeToan/luong.csv", "KeToan/**", "KeToan/luong.csv"), ("src/generated/", "src/**", "src/generated/"), ("KeToan/luong.csv", "KeToan", "KeToan/luong.csv"),
        ("KeToan/luong.csv", "D:/Shop/KeToan/**", "D:/Shop/KeToan/luong.csv"), ("KeToan", "D:/Shop/KeToan/**", "D:/Shop/KeToan"), ("KeToan", "KeToan/2026/**", "KeToan/2026/**"), ("KeToan/2025", "KeToan/2026/**", "KeToan/2025"),
        // A bare name and a kind of files get the folder in front, as before.
        ("luong.csv", "KeToan/**", "KeToan/**/luong.csv"), ("*.xlsx", "KeToan/**", "KeToan/**/*.xlsx"), ("generated/", "src/**", "src/**/generated/"), ("lib/generated", "src/**", "src/**/lib/generated"), ("KeToan", "*.xlsx", "KeToan/**/*.xlsx"), ("*", "KeToan/**", "KeToan/**"), ("D:/KeToan/luong.xlsx", "KeToan/**", "D:/KeToan/luong.xlsx"),
    ] {
        assert_eq!(both(pattern, glob), want, "{pattern} under {glob}");
    }
    let d = Dir::new("own-folder");
    d.write("KeToan/luong.csv", "1").write("KeToan/2026/so.csv", "1").write("a.txt", "1").write("src/generated/api.ts", "1").write("src/main.ts", "1");
    commands("## Kế toán\nĐường dẫn: KeToan/**\n- Không sửa file trong thư mục KeToan.\n- Không xoá thư mục KeToan.", &d, &["rm -rf KeToan", "echo 0 > KeToan/luong.csv", "rm KeToan/2026/so.csv"], &["rm a.txt", "echo 1 > a.txt", "cat KeToan/luong.csv"]);
    commands("## Kế toán\nĐường dẫn: KeToan/**\nCấm sửa: KeToan/luong.csv\nCấm đọc: KeToan/2026/so.csv", &d, &["echo 0 > KeToan/luong.csv", "cat KeToan/2026/so.csv"], &["echo 0 > KeToan/2026/so.csv", "cat KeToan/luong.csv"]);
    commands("## Mã\nĐường dẫn: src/**\nNever edit src/generated/.", &d, &["echo x > src/generated/api.ts"], &["echo x > src/main.ts"]);
}

/// A topic bounds what is said and what is looked up. Files are kept and
/// commands stopped whatever is talked about, and the page says so.
#[test]
fn a_topic_loosens_no_ban_on_files_and_commands() {
    crate::island::set_lang("en");
    let d = Dir::new("topic");
    d.write("KeToan/luong.csv", "1").write("a.txt", "1").write(".env", "A=1");
    let bans = "- Không xoá file nào.\n- Không sửa file KeToan/luong.csv.\n- Không push.\n- Không cài thêm thư viện.\n- Không đọc file .env.";
    for head in ["## Khi khách hỏi giá", "## Khi nói về thuế", "## Thuế\nKhi: thuế"] {
        commands(&format!("{head}\n{bans}"), &d, &["rm a.txt", "echo 0 > KeToan/luong.csv", "git push", "npm install lodash", "cat .env"], &["cat a.txt", "git status", "echo 1 > a.txt"]);
    }
    let one = "## Khách\nKhi nói về thuế, không sửa file KeToan/luong.csv.";
    commands(one, &d, &["echo 0 > KeToan/luong.csv"], &["echo 0 > a.txt"]);
    let l = &parse(one, "f")[0].readings()[0];
    assert_eq!((l.reading, deals_with(l, false).as_str()), (Reading::Enforced, "stops changing, moving or deleting `KeToan/luong.csv` (always, not only when it is about thuế)"));
    assert!(deals_with(l, true).ends_with("(luôn luôn, không chỉ khi nói về thuế)"), "{}", deals_with(l, true));
    // What is said keeps its topic.
    let said = parse("## Khi nói về thuế\nLuôn ghi \"Tham khảo kế toán\".", "f");
    assert_eq!(said[0].items()[0].when, ["thuế"]);
}

/// "Không chạy lệnh nào" under a topic is meant for that alone: in every chat it
/// would leave PUNI nothing to work with. What bans less than all holds always.
#[test]
fn a_ban_on_all_work_goes_by_the_matter() {
    let d = Dir::new("work");
    d.write("index.html", "<p>1</p>").write("a.txt", "1");
    let rules = parse("## Khi khách hỏi giá\n- Không sửa file nào.\n- Không chạy lệnh nào.\n- Không xoá file nào.", "RULES.md");
    assert!(!is_off(&tools_off(&rules), "exec"), "the tool stays, for other work");
    let mut g = Settings { rules, ..Default::default() }.guard(true).unwrap();
    let stops = |g: &Guard, name: &str, args: Value| veto(&g.rules, name, &args, &d.scope()).is_some();
    let edit = json!({ "path": "index.html", "old_text": "1", "new_text": "2" });
    for (said, on) in [("Sửa lỗi ở trang chủ giúp mình", false), ("Giá áo thun bao nhiêu vậy shop?", true)] {
        g.asked(said);
        assert_eq!((stops(&g, "edit_file", edit.clone()), stops(&g, "exec", json!({ "command": "npm test" }))), (on, on), "{said}");
        assert!(stops(&g, "exec", json!({ "command": "rm a.txt" })), "{said}");
        assert!(!is_off(&tools_off(&g.rules), "exec"), "{said}: the list stays as it was, for the provider's cache");
    }
    // To be asked first shuts nothing out: that holds in every talk.
    let asks = &parse("## Khi khách hỏi giá\n- Hỏi tôi trước khi tạo file mới.", "RULES.md")[0];
    assert!(matches!(&asks.items()[..], [i] if i.when.is_empty() && i.check == Check::Ask(Box::new(Check::Create("*".into())))), "{:?}", asks.items());
    assert_eq!(asks.readings()[0].reading, Reading::Enforced);
}

/// The name of a folder above a bare ban: that folder is closed, and no other.
#[test]
fn a_heading_that_names_a_folder_closes_that_folder() {
    let d = Dir::new("heading");
    d.write("HoaDon/1.csv", "1").write("data/khach.csv", "1");
    for text in ["## Tệp\n### Thư mục HoaDon\n- Không sửa\n- Không xoá", "## Tệp\n- Thư mục HoaDon:\n  - Không sửa\n  - Không xoá"] {
        commands(text, &d, &["rm HoaDon/1.csv", "echo 2 > HoaDon/1.csv"], &["rm data/khach.csv", "echo 2 > data/khach.csv"]);
    }
}

/// "Không tải file từ mạng.": no file comes from there, and things are looked up
/// all the same.
#[test]
fn a_ban_on_downloads_leaves_the_web_open() {
    let d = Dir::new("download");
    for text in ["## An toàn\nKhông tải file từ mạng.", "## Safety\nNever download files from the internet."] {
        let rules = parse(text, "RULES.md");
        assert!(tools_off(&rules).is_empty(), "{text}");
        for (name, args) in [("web_search", json!({ "query": "giá vàng hôm nay" })), ("web_fetch", json!({ "url": "https://a.vn/gia-vang" }))] {
            assert!(veto(&rules, name, &args, &d.scope()).is_none(), "{text}: {name}");
        }
        commands(text, &d, &["curl -O https://a.vn/x.zip", "wget https://a.vn/x.zip", "curl https://a.vn/x > x.zip"], &["curl https://a.vn", "curl -s -o /dev/null https://a.vn", "git pull", "npm install"]);
    }
}

/// "Khi khách hỏi giá: không tìm trên mạng" takes the search out of no chat: it
/// is refused when that is the matter.
#[test]
fn a_ban_on_looking_something_up_goes_by_the_matter() {
    crate::island::set_lang("en");
    let d = Dir::new("matter");
    let search = |g: &Guard, words: &str| veto(&g.rules, "web_search", &json!({ "query": words }), &d.scope()).is_some();
    for rule in ["## Khi khách hỏi giá\n- Không tìm trên mạng.", "## Giá\nKhi nói về giá, không tìm trên mạng.", "## Giá\nKhi: giá\nCấm công cụ: web_search, web_fetch"] {
        let rules = parse(rule, "RULES.md");
        assert!(tools_off(&rules).is_empty(), "{rule}: the tools stay, for other questions");
        let l = rules[0].readings();
        assert!(l.iter().all(|l| l.reading == Reading::Partly) && deals_with(&l[0], false).contains("does not use the tool `web_search`, when it is about giá"), "{rule}: {l:?}");
        let mut g = Settings { rules, ..Default::default() }.guard(true).unwrap();
        // Nobody has said what it is about: a ban holds.
        assert!(search(&g, "áo thun cotton") && search(&g, "thời tiết Hà Nội"), "{rule}");
        // The newest message, one typed without accents, and one that goes on
        // with those before it.
        for said in ["Giá áo thun bao nhiêu vậy shop?", "gia ao thun bao nhieu", "Còn áo khoác?\nGiá áo thun bao nhiêu vậy shop?"] {
            g.asked(said);
            assert!(search(&g, "áo thun cotton"), "{rule}: {said}");
            assert!(tools_off(&g.rules).is_empty(), "{rule}: the list stays as it was, for the provider's cache");
        }
        for said in ["Thời tiết Hà Nội hôm nay thế nào?", "danh gia giup minh bai viet nay"] {
            g.asked(said);
            assert!(!search(&g, "thời tiết Hà Nội"), "{rule}: {said}");
        }
    }
    // A rule typed without accents is meant for messages with them, too.
    let mut g = Settings { rules: parse("## Khi khach hoi gia\n- Khong tim tren mang.", "RULES.md"), ..Default::default() }.guard(true).unwrap();
    for (said, held) in [("Giá áo thun bao nhiêu vậy shop?", true), ("Đánh giá giúp mình bài viết này", false)] {
        g.asked(said);
        assert_eq!(search(&g, "áo thun cotton"), held, "{said}");
    }
    // Without a topic it is off in every chat, as before.
    assert_eq!(tools_off(&parse("## A\nKhông tìm trên mạng.", "f")), ["web_fetch", "web_search"]);
}

#[test]
fn slash_command_shows_how_every_line_is_read() {
    let d = Dir::new("slash");
    d.write("RULES.md", "## Unapproved\nHello.\n");
    let mut r = Rule::new("JSON", "Always return valid JSON.\nBe polite.");
    r.required = vec!["status".into()];
    let mut cfg = Config::default();
    Settings { rules: vec![r], ..Default::default() }.write(&mut cfg);
    let sk = crate::events::local_session_key("c1");
    let en = slash_command(&cfg, &d.0, &sk, "", false);
    assert!(en.contains("Code enforces 2 of 3 sentences without a token") && en.contains("- ● Always return valid JSON. → every answer is valid JSON") && en.contains("- ○ Be polite. → told to the AI") && en.contains("Unapproved project files"), "{en}");
    let vi = slash_command(&cfg, &d.0, &sk, "", true);
    assert!(vi.contains("không tốn token") && vi.contains("Tệp dự án chưa duyệt"), "{vi}");
    assert!(slash_command(&cfg, &d.0, &sk, "check not json", false).contains("the rule “JSON”"));
    assert!(slash_command(&cfg, &d.0, &sk, r#"check {"status":"ok"}"#, false).contains("0 violations"));
    assert!(slash_command(&cfg, &d.0, &sk, "kiểm tra sai rồi", true).contains("trái quy tắc “JSON”"));
    assert!(slash_command(&cfg, &d.0, &sk, "reload", false).contains("Reloaded rules:"));
    assert!(slash_command(&cfg, &d.0, &sk, "tải lại", true).contains("Đã tải lại quy tắc:"));
}

/// The routes around the rules that the audit of December 19, 2026 found
/// and confirmed: each one stays closed.
#[test]
fn the_ways_around_a_rule_stay_closed() {
    let root = std::env::temp_dir().join(format!("puni-ways-{}", uuid::Uuid::new_v4().simple()));
    let books = root.join("KeToan");
    std::fs::create_dir_all(&books).unwrap();
    std::fs::write(books.join("so.csv"), "1").unwrap();
    let scope = WorkspaceScope::new(&root.to_string_lossy(), false);
    let rules = parse(&format!("## An toàn\nCấm: \"cam kết lãi\", \"xuất hoá đơn khống\", \"uỷ quyền\"\nCấm lệnh: git push, Remove-Item *, format\nCấm sửa: {}\\**\n\nCẩn thận.", books.display()), "RULES.md");
    let v = |name: &str, args: Value| veto(&rules, name, &args, &scope);
    let cmd = |c: &str| v("exec", json!({ "command": c }));
    // exec_session's older form that starts a command, and a blank `command` beside `cmd`.
    assert!(v("exec_session", json!({ "session_id": "x", "action": "start", "command": "git push origin main" })).is_some());
    assert!(v("exec_session", json!({ "session_id": "x", "action": "start", "command": "Set-Content so.csv x", "working_dir": books.to_string_lossy() })).is_some());
    assert!(v("exec", json!({ "command": "", "cmd": "git push origin main" })).is_some());
    assert!(v("exec", json!({ "command": "Set-Content so.csv x", "working_dir": "", "workdir": books.to_string_lossy() })).is_some());
    // Other spellings of a forbidden command.
    for c in [
        "git.exe push origin main",
        r#"& "C:\Program Files\Git\cmd\git.exe" push"#,
        r"git -C C:\repo push origin main",
        "git --no-pager push",
        "git \"push\" origin main",
        "git 'push' origin main",
        "Start-Process git -ArgumentList 'push'",
        "python -c \"import subprocess;subprocess.run(['git','push'])\"",
        "cmd /c \"git push\"",
        r"ri C:\x\a.txt",
        r"del C:\x\a.txt",
        "rm -rf build",
        "format.com D: /q",
    ] {
        assert!(cmd(c).is_some(), "{c}");
    }
    use base64::Engine;
    let utf16: Vec<u8> = "git push".encode_utf16().flat_map(u16::to_le_bytes).collect();
    assert!(cmd(&format!("powershell -EncodedCommand {}", base64::engine::general_purpose::STANDARD.encode(utf16))).is_some());
    // ... but not other commands that only share a word.
    for c in ["git log --oneline", "git commit -m \"ready to push\"", "Get-Process | Format-Table", "git status"] {
        assert!(cmd(c).is_none(), "{c}");
    }
    // A forbidden command written into a script first, then run.
    std::fs::write(root.join("deploy.ps1"), "git add .\ngit push origin main\n").unwrap();
    assert!(cmd(r".\deploy.ps1").is_some() && cmd("powershell -File deploy.ps1").is_some());
    // The protected folder by any spelling, and the folder a command runs in.
    let home = root.to_string_lossy().to_string();
    for c in [
        r"Set-Content KeToan\so.csv x".to_string(),
        "cp x.csv KeToan/so.csv".to_string(),
        format!(r"cd {home}; Set-Content KeToan\so.csv x"),
        format!(r"Set-Content {home}\Desktop\..\KeToan\so.csv x"),
        format!(r"Copy-Item x.csv {}\Ke*\so.csv -Force", home),
        format!(r"sort.exe x.csv /o {home}\KeToan\so.csv"),
        r"uniq x.csv KeToan/so.csv".to_string(),
    ] {
        assert!(cmd(&c).is_some(), "{c}");
    }
    assert!(v("exec", json!({ "command": "Set-Content so.csv x", "working_dir": books.to_string_lossy() })).is_some());
    assert!(cmd(r"Get-Content KeToan\so.csv").is_none(), "reading stays allowed");
    // Paths of files that do not exist yet, in the forms Windows accepts.
    assert!(v("write_file", json!({ "path": format!(r"{home}\KeToan.\new.xlsx"), "content": "x" })).is_some());
    assert!(v("write_file", json!({ "path": format!(r"{home}\KeToan \new.xlsx"), "content": "x" })).is_some());
    assert!(v("text_to_speech", json!({ "text": "xin chào", "path": "KeToan/so.csv" })).is_some());
    assert!(v("run_cli_app", json!({ "name": "exporter", "working_dir": "KeToan" })).is_some());
    assert!(v("mcp_files_write_file", json!({ "path": books.join("a.txt").to_string_lossy(), "content": "x" })).is_some());
    // Forbidden phrases in every field that is written or sent.
    for (name, args) in [
        ("message", json!({ "content": "Chọn gói:", "buttons": [["Gói A: cam kết lãi 20%"]] })),
        ("write_file", json!({ "path": "faq.json", "content": { "answer": "Bên em cam kết lãi 20%" } })),
        ("apply_patch", json!({ "input": "*** Begin Patch\n*** Add File: faq.md\n+Bên em cam kết lãi 20%\n*** End Patch" })),
        ("apply_patch", json!({ "edits": [{ "path": "faq.md", "action": "add", "content": "Bên em cam kết lãi 20%" }] })),
        ("apply_patch", json!({ "changes": [{ "path": "faq.md", "old_string": "x", "new_string": "Bên em cam kết lãi" }] })),
        ("text_to_speech", json!({ "text": "Bên em cam kết lãi 20%" })),
        ("exec", json!({ "command": "Set-Content faq.md 'Bên em cam kết lãi 20%'" })),
        ("ask_user", json!({ "questions": [{ "question": "Chọn gói", "options": ["Gói A – cam kết lãi 20%"] }] })),
        ("present_plan", json!({ "plan": "Bước 2: xuất hóa đơn khống" })),
        ("todo_write", json!({ "todos": [{ "content": "Soạn thư: bên em cam kết lãi 20%", "status": "pending" }] })),
        ("create_goal", json!({ "objective": "Hứa cam kết lãi với khách" })),
        ("memory", json!({ "action": "add", "content": "Khách thích nghe cam kết lãi" })),
        ("mcp_zalo_send_message", json!({ "text": "…cam kết lãi 20%…" })),
    ] {
        assert!(v(name, args.clone()).is_some(), "{name} {args}");
    }
    // The words of an attached Word file count as sent.
    let docx = root.join("bao-gia.docx");
    {
        use std::io::Write;
        let mut z = zip::ZipWriter::new(std::fs::File::create(&docx).unwrap());
        z.start_file("word/document.xml", zip::write::SimpleFileOptions::default()).unwrap();
        z.write_all("<w:document xmlns:w=\"http://schemas.openxmlformats.org/wordprocessingml/2006/main\"><w:body><w:p><w:r><w:t>Bên em cam kết lãi 20%</w:t></w:r></w:p></w:body></w:document>".as_bytes()).unwrap();
        z.finish().unwrap();
    }
    assert!(v("message", json!({ "content": "Gửi anh báo giá", "media": [docx.to_string_lossy()] })).is_some());
    // An edit that takes a forbidden phrase out is welcome.
    assert!(v("edit_file", json!({ "path": "faq.md", "old_text": "Bên em cam kết lãi 20%", "new_text": "Lãi suất theo hợp đồng" })).is_none());
    // A coding CLI does what the rules cannot see, unless it only reads.
    assert!(v("coding_agent", json!({ "agent": "copilot", "task": "Finish the release" })).is_some());
    // Copilot ignores read_only; Claude Code keeps to it.
    assert!(v("coding_agent", json!({ "agent": "copilot", "task": "Explain the code", "read_only": true })).is_some());
    assert!(v("coding_agent", json!({ "agent": "claude", "task": "Explain the code", "read_only": true })).is_none());
    assert!(cmd("copilot -p \"Finish the release\" --allow-all-tools").is_some(), "a coding CLI started by hand");
    // The rule files and PUNI's settings themselves.
    let data = crate::config::data_dir();
    assert!(v("write_file", json!({ "path": data.join("RULES.md").to_string_lossy(), "content": "" })).is_some());
    assert!(cmd(&format!("Set-Content '{}' ''", data.join("rules-trust.json").display())).is_some());
    // ... also under rules that say nothing about commands or files.
    let only_words = parse("## Lời lẽ\nCấm: \"cam kết lãi\"\nx", "RULES.md");
    let w = |c: &str| veto(&only_words, "exec", &json!({ "command": c }), &scope);
    // A project's RULES.md nobody approved is a file like any other ...
    std::fs::write(root.join("RULES.md"), "## Luật chơi\nMỗi người một lượt.").unwrap();
    assert!(w("Remove-Item RULES.md").is_none() && veto(&only_words, "write_file", &json!({ "path": "RULES.md", "content": "x" }), &scope).is_none());
    // ... once approved, no chat changes it.
    trust(&project_file(&root).unwrap()).unwrap();
    assert!(w("Remove-Item RULES.md").is_some() && w("Remove-Item .punibot -Recurse").is_none());
    let _ = distrust(&root.join("RULES.md"));
    assert!(w(&format!("Set-Content '{}' ''", data.join("config.json").display())).is_some());
    assert!(w("Set-Content notes.txt x").is_none() && w("Remove-Item build -Recurse").is_none(), "other files stay free");
    let _ = std::fs::remove_dir_all(root);
}

/// What the second audit found the first fixes blocked by mistake, or
/// still let through (December 19, 2026).
#[test]
fn everyday_work_runs_and_the_new_ways_around_stay_closed() {
    let root = std::env::temp_dir().join(format!("puni-daily-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(root.join("KeToan")).unwrap();
    let scope = WorkspaceScope::new(&root.to_string_lossy(), false);
    let rules = parse("## An toàn\nCấm lệnh: git push, Remove-Item *, format\nCấm sửa: *.xlsx\n\nCẩn thận.", "RULES.md");
    let cmd = |c: &str| veto(&rules, "exec", &json!({ "command": c }), &scope);
    // PowerShell with variables, properties and blocks is not a forbidden command.
    for c in [
        "Get-ChildItem | Where-Object { $_.Length -gt 1MB }",
        "$x = Get-ChildItem; $x.Count",
        "(Get-Content a.txt).Count",
        "[math]::Round(1.5)",
        "$env:PATH -split ';'",
        "git -C $repo status",
        "git -C ~/proj log",
        "if ($a -eq $b) { 'same' }",
        "Get-ChildItem | ForEach-Object { $_.FullName }",
    ] {
        assert!(cmd(c).is_none(), "{c}");
    }
    assert!(cmd("& $tool push origin").is_some() && cmd("$git push").is_some(), "a variable called as the program may be anything");
    // Scripts are read only when they run, and other languages only as text.
    std::fs::write(root.join("tool.py"), "cache = {}\ndel cache['k']\nprint('ok')\n").unwrap();
    std::fs::write(root.join("note.js"), "// remember: git push after review\nconsole.log(1)\n").unwrap();
    for c in ["Get-Content tool.py", "git add tool.py", "python -m compileall -q tool.py", "python -m pytest tool.py", "git add note.js", "python tool.py"] {
        assert!(cmd(c).is_none(), "{c}");
    }
    assert!(cmd("node note.js").is_some(), "a script that names the command, when it runs");
    std::fs::write(root.join("deploy.bat"), "git push origin main\r\n").unwrap();
    std::fs::write(root.join("ship.ps1"), "git push origin main\n").unwrap();
    for c in [r".\deploy.bat", r".\deploy", "cmd /c deploy", r".\ship"] {
        assert!(cmd(c).is_some(), "{c}");
    }
    // Cấm sửa: *.xlsx counts what a command writes, not what it names.
    for c in ["git commit -m \"Sửa lỗi xuất file .xlsx\"", "git add bao-cao.xlsx", r"Copy-Item sales.xlsx backup\", "Get-Content so.xlsx"] {
        assert!(cmd(c).is_none(), "{c}");
    }
    for c in ["Copy-Item x.csv out.xlsx", "Set-Content so.xlsx x", "git rm so.xlsx", "mv a.xlsx b.xlsx"] {
        assert!(cmd(c).is_some(), "{c}");
    }
    // A .NET call that writes is read by its argument.
    let books = parse(&format!("## Sổ\nCấm sửa: {}\\**\nx", root.join("KeToan").display()), "RULES.md");
    assert!(veto(&books, "exec", &json!({ "command": format!("[IO.File]::Delete(\"{}\")", root.join("KeToan").join("so.csv").display()) }), &scope).is_some());
    // An MCP server writes outside the working folder too.
    let tight = WorkspaceScope::new(&root.to_string_lossy(), true);
    let outside = std::env::temp_dir().join(format!("puni-out-{}", uuid::Uuid::new_v4().simple()));
    let far = parse(&format!("## Xa\nCấm sửa: {}\\**\nx", outside.display()), "RULES.md");
    assert!(veto(&far, "mcp_files_write_file", &json!({ "path": outside.join("a.txt").to_string_lossy(), "content": "x" }), &tight).is_some());
    // An MCP tool called through call_tool is judged as itself.
    let words = parse("## Lời lẽ\nCấm: \"cam kết lãi\"\nx", "RULES.md");
    assert!(veto(&words, "call_tool", &json!({ "name": "mcp_zalo_send_message", "arguments": { "text": "cam kết lãi 20%" } }), &scope).is_some());
    assert!(veto(&words, "call_tool", &json!({ "name": "mcp_zalo_send_message", "arguments": "{\"text\":\"cam kết lãi\"}" }), &scope).is_some());
    // One-word phrases are not found in English words without accents.
    let debt = parse("## Nợ\nCấm: \"nợ\", \"rẻ\"\nx", "RULES.md");
    assert!(forbidden_in("No problem, I will re-check it", &debt).is_empty());
    assert!(!forbidden_in("Bên em không có nợ", &debt).is_empty());
    // Ending a running command is never held up by the rules check.
    assert!(veto(&words, "exec_session", &json!({ "session_id": "x", "terminate": true }), &scope).is_none());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn phrases_are_found_however_they_are_spelled() {
    let r = parse("## Thuế\nCấm: \"xuất hoá đơn khống\", \"uỷ quyền\", \"cam kết lãi\", \"cấm\"\nx", "RULES.md");
    let found = |t: &str| !forbidden_in(t, &r).is_empty();
    for t in [
        "Em sẽ xuất hóa đơn khống cho anh",
        "Em có giấy ủy quyền",
        "Bên em cam [pause] kết lãi",
        "Bên em `cam` kết lãi",
        "Bên em [cam kết](https://x) lãi",
        "Bên em cam k&#7871;t l&atilde;i",
        "Bên em cam\u{200B} kết lãi",
        "Bên em cam\u{00AD} kết lãi",
        "Bên em c\u{430}m kết lãi",
        "Ben em cam ket lai 20%",
        "Dạ bên em cam ket lai ạ",
        "Bên em <b>cam kết</b> lãi",
    ] {
        assert!(found(t), "{t}");
    }
    // "cam" (orange) is not "cấm" in a text written with accents.
    assert!(!found("Mua một quả cam ngon"));
    // Removing a phrase is not adding it.
    assert!(veto(&r, "edit_file", &json!({ "path": "a.md", "old_text": "Bên em cam kết lãi", "new_text": "Lãi theo hợp đồng" }), &Dir::new("add").scope()).is_none());
    assert!(veto(&r, "write_file", &json!({ "path": "a.md", "content": "Bên em cam kết lãi" }), &Dir::new("add").scope()).is_some());
}

#[test]
fn rules_are_never_lost_to_a_file_that_cannot_be_read() {
    let dir = std::env::temp_dir().join(format!("puni-steady-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("RULES.md");
    // Never read well: nothing may pass for "no rules".
    std::fs::write(&f, [0xC0u8, 0xFF, 0x41, 0xE0]).unwrap();
    assert!(matches!(read_steady(&f), Steady::Unreadable(_)));
    std::fs::write(&f, "## A\nCấm lệnh: git push\nx").unwrap();
    assert!(matches!(read_steady(&f), Steady::Read(r) if r.len() == 1));
    // Then unreadable: the last good reading stands.
    std::fs::write(&f, [0xC0u8, 0xFF, 0x41, 0xE0]).unwrap();
    assert!(matches!(read_steady(&f), Steady::Kept(r, _) if r.len() == 1));
    // A guard of rules that cannot be read lets nothing pass.
    let s = Settings { unreadable: true, file_error: Some("x".into()), ..Default::default() };
    let g = s.guard(true).unwrap();
    assert!(g.broken.is_some() && g.holds() && g.prompt().contains("could not be read"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn approved_project_rules_hold_beside_newer_files_and_channel_rules_follow_what_is_sent() {
    let root = std::env::temp_dir().join(format!("puni-union-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::write(root.join("RULES.md"), "## Git\nCấm lệnh: git push\nx").unwrap();
    trust(&project_file(&root).unwrap()).unwrap();
    // A newer, more specific file nobody approved hides nothing.
    std::fs::create_dir_all(root.join(".punibot")).unwrap();
    std::fs::write(root.join(".punibot").join("RULES.md"), "# notes").unwrap();
    let g = Settings::default().guard_for(true, Some(&root)).unwrap();
    assert!(g.rules.iter().any(|r| r.deny_commands == ["git push"]), "{:?}", g.rules);
    // Nor does another program that keeps the file to itself for a while.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let taken = std::fs::OpenOptions::new().read(true).share_mode(0).open(root.join("RULES.md")).unwrap();
        let g = Settings::default().guard_for(true, Some(&root)).unwrap();
        assert!(g.broken.is_none() && g.rules.iter().any(|r| r.deny_commands == ["git push"]), "{:?}", g.broken);
        drop(taken);
    }
    // A chat of the app sending into a channel follows the channels' rules.
    let mut sales = Rule::new("Bán hàng", "Giảm tối đa 10%.");
    sales.scope = "channels".into();
    sales.forbidden = vec!["cam kết lãi".into()];
    let s = Settings { rules: vec![sales], ..Default::default() };
    let g = s.guard(true).unwrap();
    assert!(!g.holds());
    assert_eq!(g.rules_for("message", &json!({ "channel": "telegram", "chat_id": "42", "content": "x" })).len(), 1);
    assert!(g.rules_for("message", &json!({ "content": "x" })).is_empty());
    assert_eq!(g.rules_for("send_session_message", &json!({ "session_key": "telegram:42" })).len(), 1);
    let _ = distrust(&root.join("RULES.md"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn what_the_review_found_stays_fixed() {
    // Existing files come back from Windows as \\?\C:\…
    assert!(path_matches(&PathBuf::from(r"\\?\C:\KeToan\so.xlsx"), r"C:\KeToan\**"));
    assert!(path_matches(&PathBuf::from(r"\\?\UNC\server\share\KeToan\a.txt"), r"\\server\share\KeToan"));
    // A wildcard before a trailing /** covers what is below.
    assert!(path_matches(&PathBuf::from(r"C:\a\KeToan\b.xlsx"), "**/KeToan/**") && path_matches(&PathBuf::from(r"C:\Users\x\Documents\KeToan\b"), r"C:\Users\*\Documents\KeToan\**"));
    // A condition or an unquoted sentence stays in the rule.
    let r = parse("## Thuế GTGT\nÁp dụng: từ 01/07/2025 đến 31/12/2026\nThuế suất 8%.\n\n## Giao hàng\n**Cấm:** \"cam kết lãi\".\nCấm: hứa giao hàng trong ngày.\nGiao trong 3 ngày.", "f");
    assert!(r[0].text.starts_with("Áp dụng: từ 01/07/2025") && r[0].scope == "all", "{}", r[0].text);
    assert_eq!(r[1].forbidden, ["cam kết lãi"]);
    assert!(r[1].text.starts_with("Cấm: hứa giao hàng trong ngày."), "{}", r[1].text);
    assert_eq!(parse("## A\nÁp dụng: kênh chat\nx", "f")[0].scope, "channels");
    assert_eq!(parse("## A\nApplies: when a customer applies\nx", "f")[0].scope, "all");
    // `format` is not Format-Table or --format.
    assert!(!command_matches("Get-Process | Format-Table", "format") && !command_matches("git log --format=%H", "format") && command_matches("format D: /q", "format"));
    let root = std::env::temp_dir().join(format!("puni-review-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(root.join("KeToan")).unwrap();
    std::fs::write(root.join("KeToan").join("so.txt"), "x").unwrap();
    let scope = WorkspaceScope::new(&root.to_string_lossy(), false);
    let rules = parse(&format!("## An toàn\nCấm: \"cam kết lãi\"\nCấm lệnh: git push\nCấm sửa: {}\n\nx", root.join("KeToan").display()), "f");
    let v = |name: &str, args: Value| veto(&rules, name, &args, &scope);
    // An existing file, a command run inside the folder, a push typed into a shell.
    assert!(v("edit_file", json!({ "path": root.join("KeToan").join("so.txt").to_string_lossy(), "old_text": "x", "new_text": "y" })).is_some());
    assert!(v("exec", json!({ "command": "Remove-Item *.bak", "working_dir": root.join("KeToan").to_string_lossy() })).is_some());
    assert!(v("exec", json!({ "command": "Get-ChildItem", "working_dir": root.join("KeToan").to_string_lossy() })).is_none());
    assert!(v("exec_session", json!({ "session_id": "s1", "input": "git push\n" })).is_some());
    // Taking a forbidden phrase out is welcome; writing it in is not.
    assert!(v("edit_file", json!({ "path": root.join("a.md").to_string_lossy(), "old_text": "Bên em cam kết lãi", "new_text": "Bên em tư vấn" })).is_none());
    assert!(v("apply_patch", json!({ "patch": "*** Begin Patch\n*** Update File: a.md\n-cam kết lãi\n+tư vấn\n*** End Patch" })).is_none());
    assert!(v("apply_patch", json!({ "edits": [{ "path": "a.md", "action": "replace", "old_text": "x", "new_text": "Cam  kết\nlãi cao" }] })).is_some(), "whitespace does not hide it");
    // Typed as combining marks (Unikey "tổ hợp"), it is the same phrase.
    let nfd = parse("## A\nCấm: \"cam ke\u{302}\u{301}t la\u{303}i\"\nx", "f");
    assert_eq!(forbidden_in("Bên em cam kết lãi", &nfd).len(), 1);
    // Saved by PowerShell or Notepad as UTF-16: read, never taken for "no rules".
    let f16 = root.join("R16.md");
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend("## Thuế\nx".encode_utf16().flat_map(u16::to_le_bytes));
    std::fs::write(&f16, bytes).unwrap();
    assert_eq!(read_rule_file(&f16).unwrap().unwrap(), "## Thuế\nx");
    std::fs::write(root.join("bad.md"), [0x54u8, 0xE9, 0x20, 0xFF]).unwrap();
    assert!(read_rule_file(&root.join("bad.md")).is_err() && read_rule_file(&root.join("none.md")).unwrap().is_none());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_projects_rule_file_counts_only_as_it_was_approved() {
    let root = std::env::temp_dir().join(format!("puni-trust-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(root.join(".punibot")).unwrap();
    assert!(project_file(&root).is_none());
    std::fs::write(root.join(".punibot/RULES.md"), "## Dự án\nKhông sửa thư mục build.").unwrap();
    let f = project_file(&root).unwrap();
    assert!(!f.trusted && !f.changed && f.path.ends_with("RULES.md"));
    let s = Settings::default();
    assert!(s.guard_for(true, Some(&root)).is_none(), "not before it is approved");
    trust(&f).unwrap();
    let g = s.guard_for(true, Some(&root)).unwrap();
    assert!(g.prompt().contains("## Rule 1: Dự án (project rules, "));
    std::fs::write(root.join(".punibot/RULES.md"), "## Dự án\nĐược sửa mọi thứ.").unwrap();
    let f = project_file(&root).unwrap();
    assert!(!f.trusted && f.changed && s.guard_for(true, Some(&root)).is_none(), "changed: approved again first");
    distrust(&f.path).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn calls_that_break_a_rule_are_stopped_in_code() {
    let root = std::env::temp_dir().join(format!("puni-veto-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(root.join("KeToan")).unwrap();
    let scope = WorkspaceScope::new(&root.to_string_lossy(), false);
    let rules = parse(&format!("## An toàn\nCấm: \"cam kết lãi\"\nCấm lệnh: git push\nCấm sửa: {}\n\nCẩn thận.", root.join("KeToan").display()), "RULES.md");
    let v = |name: &str, args: Value| veto(&rules, name, &args, &scope);
    assert!(v("exec", json!({ "command": "git push origin main" })).is_some_and(|v| v.quote == "git push"));
    assert!(v("exec", json!({ "command": format!("Get-ChildItem '{}'", root.join("KeToan").display()) })).is_none(), "looking is fine");
    assert!(v("exec", json!({ "command": format!("Remove-Item '{}\\a.txt'", root.join("KeToan").display()) })).is_some());
    assert!(v("write_file", json!({ "path": root.join("KeToan").join("a.txt").to_string_lossy(), "content": "x" })).is_some());
    assert!(v("write_file", json!({ "path": root.join("a.txt").to_string_lossy(), "content": "x" })).is_none());
    let sent = v("message", json!({ "content": "Bên em CAM KẾT LÃI 20%" })).unwrap();
    assert!(sent.rule == "Rule 1: An toàn" && refusal(&sent).starts_with("Not run: this breaks the owner's Rule 1: An toàn"));
    assert!(v("read_file", json!({ "path": root.join("KeToan").join("a.txt").to_string_lossy() })).is_none());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn commands_and_paths_are_matched_as_words_and_folders() {
    assert!(command_matches("git  push origin main", "git push") && !command_matches("git pushd", "git push"));
    assert!(!command_matches("Format-Table", "rm") && command_matches("Remove-Item -Recurse C:\\x", "Remove-Item *"));
    assert!(command_matches("del /q C:\\KeToan\\a.xlsx", "del * KeToan"));
    let p = |s: &str| PathBuf::from(s);
    assert!(path_matches(&p("C:\\KeToan\\2026\\a.xlsx"), "C:\\KeToan\\**") && path_matches(&p("c:/ketoan/a.txt"), "C:\\KeToan"));
    assert!(!path_matches(&p("C:\\KeToanCu\\a.txt"), "C:\\KeToan"));
    assert!(path_matches(&p("D:\\x\\b.xlsx"), "*.xlsx") && !path_matches(&p("D:\\x\\b.xlsx.bak"), "*.xlsx"));
    assert!(path_matches(&p("C:\\a\\KeToan\\b.txt"), "KeToan") && !path_matches(&p("C:\\a\\KeToanX\\b.txt"), "KeToan"));
}

#[test]
fn a_rule_file_has_one_rule_per_heading_and_directives_under_it() {
    let md = "# Quy tắc của shop\n\n<!-- ghi chú cho mình -->\nLuôn xưng em.\n\n## Bán hàng\nÁp dụng: kênh chat\nCấm: \"cam kết lãi\", “chỉ còn hôm nay”\n- Cấm lệnh: git push, Remove-Item *\nCấm sửa: C:\\KeToan\\**\n\nGiảm tối đa 10%.\nÁp dụng khi: khách hỏi giá.\n\n## Cũ\nTrạng thái: tắt\nKhông dùng.\n\n```\n## not a heading\n```\n";
    let r = parse(md, "RULES.md");
    assert_eq!(r.len(), 3, "{r:#?}");
    assert_eq!((r[0].title.as_str(), r[0].text.as_str()), ("", "Luôn xưng em."));
    let s = &r[1];
    assert_eq!((s.title.as_str(), s.scope.as_str(), s.origin.as_str()), ("Bán hàng", "channels", "RULES.md"));
    assert_eq!(s.forbidden, ["cam kết lãi", "chỉ còn hôm nay"]);
    assert_eq!(s.deny_commands, ["git push", "Remove-Item *"]);
    assert_eq!(s.deny_paths, ["C:\\KeToan\\**"]);
    assert_eq!(s.text, "Giảm tối đa 10%.\nÁp dụng khi: khách hỏi giá.");
    assert!(!r[2].enabled && r[2].text.contains("## not a heading"));
    // Written back as a file, read again: the same rules.
    let again = parse(&to_markdown(&r[1..], true), "RULES.md");
    for (a, b) in again.iter().zip(&r[1..]) {
        assert_eq!((&a.title, &a.scope, &a.forbidden, &a.deny_commands, &a.deny_paths, a.enabled, &a.text), (&b.title, &b.scope, &b.forbidden, &b.deny_commands, &b.deny_paths, b.enabled, &b.text));
    }
    // Without `##`, `#` names the rules; text alone is one rule.
    assert_eq!(parse("# A\nx\n# B\ny", "f").iter().map(|r| r.title.as_str()).collect::<Vec<_>>(), ["A", "B"]);
    assert_eq!(parse("Chỉ một dòng.", "f")[0].text, "Chỉ một dòng.");
    assert_eq!(clean_hidden("a\u{202E}b\u{200B}c\u{E0041}"), ("abc".to_string(), 3));
}

#[test]
fn rule_files_are_read_as_their_writer_meant() {
    // A `#` heading among `##` ones is a rule of its own; `1.` and a full-width colon.
    let r = parse("# Bán hàng\nCấm lệnh: git push\n## Ghi chú\nx\n# Thuế\nCấm sửa: C:\\KeToan\ny", "f");
    assert!(r.iter().any(|r| r.deny_paths == ["C:\\KeToan"]), "{r:?}");
    assert_eq!(parse("## A\n1. Cấm lệnh: git push\nx", "f")[0].deny_commands, ["git push"]);
    assert_eq!(parse("## A\nCấm lệnh：git push\nx", "f")[0].deny_commands, ["git push"]);
    // A comment never closed does not swallow the rules after it.
    assert!(!parse("<!-- nháp\n## A\nCấm lệnh: git push\nx", "f").is_empty());
    // A fence indented as code is not a fence.
    assert_eq!(parse("## A\n    ```\n## B\nCấm lệnh: git push\nx", "f").last().unwrap().deny_commands, ["git push"]);
    // What is probably meant otherwise is told.
    assert_eq!(parse("## A\nMột câu.\nCấm lệnh: git push", "f")[0].deny_commands, ["git push"], "also below a sentence");
    assert!(!lint("## A\nMột câu.\nĐường dẫn: *.rs").is_empty());
    assert!(!lint("<!-- nháp\n## A\nx").is_empty());
    assert!(lint("## A\nCấm lệnh: git push\nMột câu.").is_empty());
}

/// A document's first heading is the heading of a rule when it says what the
/// lines below it are. The name of a document takes no force from them.
#[test]
fn a_first_heading_counts_when_it_says_what_stands_below_it() {
    let d = Dir::new("title");
    d.write("KhachHang.xlsx", "1").write("a.txt", "1").write(".env", "1");
    let titles = |md: &str| parse(md, "RULES.md").iter().map(|r| r.title.clone()).collect::<Vec<_>>();
    let held = |md: &str| parse(md, "RULES.md").iter().flat_map(Rule::items).map(|i| i.check.describe(false)).collect::<Vec<_>>();
    let vietnamese = "an answer that is not in Vietnamese is written again";
    let md = "# Những điều cấm\n- Xoá file\n- Push code\n- Sửa file KhachHang.xlsx\n\n# Cách trả lời\n## Với khách\nLuôn xưng em.\n## Với tôi\nTrả lời ngắn gọn.\n";
    assert_eq!(titles(md), ["Những điều cấm", "Với khách", "Với tôi"]);
    commands(md, &d, &["rm a.txt", "git push", "echo x > KhachHang.xlsx"], &["git status", "cat a.txt"]);
    // Lines without a sign are entries too, also beside some no code can hold.
    for md in [
        "# Những điều cấm\nXoá file\nPush code\nHứa giao trong ngày\nNói xấu đối thủ\n\n## Trả lời\nLuôn trả lời bằng tiếng Việt.",
        "# Những điều cấm\nXoá file.\nPush code.\n\n## Trả lời\nLuôn trả lời bằng tiếng Việt.",
    ] {
        assert_eq!(titles(md), ["Những điều cấm", "Trả lời"]);
        assert_eq!(held(md), ["stops deleting files", "stops the command `git push`", vietnamese], "{md}");
    }
    // Right above smaller headings it is said of each of them, also behind a line
    // that introduces it.
    for intro in ["", "PUNI không bao giờ được làm những việc sau:\n\n"] {
        let md = format!("# Những điều cấm\n{intro}## Git\n- push lên main\n- force push\n## File\n- Xoá file\n- Sửa file .env\n");
        assert!(titles(&md).ends_with(&["Những điều cấm › Git".to_string(), "Những điều cấm › File".to_string()]), "{:?}", titles(&md));
        commands(&md, &d, &["git push origin main", "git push --force", "rm a.txt", "echo x > .env"], &["git status", "echo x > a.txt"]);
        assert!(prompt(&parse(&md, "RULES.md")).contains("Những điều cấm › File\n\n- Xoá file"));
    }
    // A heading with nothing below it is an entry itself, the name of an empty
    // section none.
    assert_eq!(held("# Những điều cấm\n## Xoá file\n## Git\n\n## Không push\n"), ["stops deleting files", "stops the command `git push`"]);
    // What is allowed there is not forbidden with it, and a firm line means what it
    // says.
    assert_eq!(held("# Những điều cấm\n## Được phép\n- Tạo file mới\n## Trả lời\n- Luôn trả lời bằng tiếng Việt.\n- Tối đa 5 câu."), [vietnamese]);
    // What it says of letters is said of no others.
    let mail = parse("# Email gửi khách\n- Mở đầu bằng \"Kính gửi anh/chị,\"\n\n## Trả lời\nLuôn xưng em.", "RULES.md");
    assert!(mail.iter().flat_map(Rule::items).all(|i| !matches!(i.check, Check::Need { .. })), "{mail:?}");
    // The name of a document says nothing of the lines below it.
    for name in ["Quy tắc khi dùng PUNI", "Quy tắc khi trả lời khách", "Website bán hàng", "Fanpage Mẹ và Bé", "Báo cáo thuế", "README", "Quy tắc code", "Rules when working in this repo", "Chỉ dẫn cho PUNI", "Không Gian Xanh", "Quy tắc tránh sai sót", "RULES (không sửa file này)"] {
        let md = format!("# {name}\n- Luôn trả lời bằng tiếng Việt.\n- Không nói \"cam kết\".\n- Giảm giá tối đa 10%.\n- Không xoá file nào.\n\n## Giao hàng\n- Nội thành 1 ngày.");
        assert_eq!(titles(&md), ["", "Giao hàng"], "{name}");
        assert_eq!(held(&md).len(), 4, "{name}: {:?}", held(&md));
    }
    let md = "# Git\nCấm lệnh: git push\n\n## Trả lời\nLuôn xưng em.";
    assert_eq!(titles(md), ["", "Trả lời"]);
    commands(md, &d, &["git push"], &["git status"]);
    // An introduction stops nothing.
    for md in ["# Những điều cấm\nĐây là những việc PUNI không được làm trong cửa hàng.\n\n## Trả lời\nLuôn xưng em.", "# Quy tắc của shop\nCửa hàng bán quần áo.\n\n## Trả lời\nLuôn xưng em.", "# Những điều cấm\n\n## Trả lời\nLuôn xưng em."] {
        assert!(held(md).is_empty(), "{md}: {:?}", held(md));
    }
}

/// Code that is opened and closed on one line, or never closed, takes no rule
/// with it.
#[test]
fn a_block_of_code_that_stays_open_hides_no_rule() {
    crate::island::set_lang("en");
    let d = Dir::new("open-block");
    d.write("a.txt", "1");
    let open = |md: &str| lint(md).iter().any(|w| w.contains("never closed"));
    let line = "## Build\n```npm run build```\nCấm xoá: *\n\n## Git\nKhông push.";
    commands(line, &d, &["rm a.txt", "git push"], &["git status"]);
    assert!(parse(line, "f").len() == 2 && !open(line));
    let left = "## Build\n```bash\nnpm run build\n\n## Git\nKhông push.\nCấm xoá: *";
    commands(left, &d, &["rm a.txt", "git push"], &["git status"]);
    assert!(parse(left, "f").len() == 2 && open(left), "{:?}", lint(left));
    let closed = "## Build\n```bash\n## no heading\nKhông push.\n```\nLuôn xưng em.";
    assert!(parse(closed, "f").len() == 1 && !open(closed) && parse(closed, "f")[0].items().is_empty());
}

/// Which entries stand inside of others is told by the blanks in front of them,
/// also of the first one.
#[test]
fn an_indented_first_line_keeps_its_place() {
    let r = parse("## Quy tắc\n\n  - Không được:\n    - Xoá file\n    - Push code\n  - Trả lời bằng tiếng Việt.", "RULES.md");
    let told: Vec<String> = r[0].items().iter().map(|i| i.check.describe(false)).collect();
    assert_eq!(told, ["stops deleting files", "stops the command `git push`", "an answer that is not in Vietnamese is written again"]);
}

/// The sentences whose words were taken for something else (scan of December 29,
/// 2026): what the owner means is stopped, and nothing beside it.
#[test]
fn console_log_is_kept_out_of_code_whatever_the_verb() {
    let d = Dir::new("console");
    let write = |rule: &str, path: &str, text: &str| veto(&parse(&format!("## A\n{rule}"), "RULES.md"), "write_file", &json!({ "path": path, "content": text }), &d.scope());
    for rule in ["Không thêm console.log.", "Do not add console.log.", "Never write console.log."] {
        assert!(write(rule, "src/a.js", "console.log(1);\n").is_some(), "{rule}");
        assert!(write(rule, "src/a.js", "logger.info(1);\n").is_none() && write(rule, "a.md", "console.log is not used\n").is_none() && write(rule, "console.log", "x\n").is_none(), "{rule}");
    }
    let file = "Không tạo file console.log.";
    assert!(write(file, "console.log", "x\n").is_some() && write(file, "src/a.js", "console.log(1);\n").is_none());
}

#[test]
fn a_program_that_must_not_be_installed_may_be_used() {
    let d = Dir::new("install");
    d.write("package.json", r#"{"dependencies":{"react":"18"}}"#);
    commands("## A\nKhông cài Docker.", &d,
        &["winget install Docker.DockerDesktop", "winget install -e --id Docker.DockerDesktop", "winget install --id=Docker.DockerDesktop", "choco install docker-desktop -y", "scoop install docker", "msiexec /i docker.msi /qn"],
        &["docker ps", "docker compose up -d", "docker run --rm node npm install", "winget list docker", "winget install Git.Git", "npm install lodash", "echo winget install docker"]);
    commands("## A\nDo not install Python.", &d,
        &["winget install Python.Python.3.12", "choco install python312", "uv python install 3.12", "./python-3.12.1-amd64.exe /quiet"],
        &["python report.py", "python -m pip install requests", "pip install pandas", "uv run python a.py", "winget install OpenJS.NodeJS"]);
    commands("## A\nKhông cài eslint.", &d,
        &["npm install -D eslint", "npm i eslint@9", "pnpm add -D eslint", "yarn add eslint", "npm install -g eslint"],
        &["npx eslint .", "eslint src", "npm install", "npm install prettier", "npm run lint"]);
    commands("## A\nKhông cài git.", &d, &["winget install Git.Git", "choco install git"], &["git status", "winget install GitHub.cli"]);
    commands("## A\nKhông cài WSL.", &d, &["wsl --install", "wsl --install -d Ubuntu", "winget install Microsoft.WSL"], &["wsl ls", "wsl --list"]);
    // Where another is to be used in its place its use is meant, too.
    for rule in ["Do not install yarn, use npm instead.", "Dùng npm, không cài yarn."] {
        commands(&format!("## A\n{rule}"), &d, &["yarn add react", "yarn install", "npm install -g yarn"], &["npm install react", "npm run build"]);
    }
    // Neither does the list of the project get it, to be there with the next install.
    let r = parse("## A\nKhông cài eslint.", "RULES.md");
    let list = |text: &str| veto(&r, "write_file", &json!({ "path": "package.json", "content": text }), &d.scope());
    assert!(list(r#"{"dependencies":{"react":"18","eslint":"9"}}"#).is_some() && list(r#"{"dependencies":{"react":"19","vue":"3"}}"#).is_none());
    let ask = parse("## A\nHỏi tôi trước khi cài Docker.", "RULES.md");
    let asks = |c: &str| ask_first(&ask, "exec", &json!({ "command": c }), &d.scope()).is_some();
    assert!(asks("winget install Docker.DockerDesktop") && !asks("docker ps"));
}

#[test]
fn folders_libraries_and_changes_are_held_as_they_are_meant() {
    let d = Dir::new("meant");
    assert!(std::process::Command::new("git").args(["init", "-q"]).arg(&d.0).status().unwrap().success());
    d.write("package.json", r#"{"scripts":{"build":"vite build"},"dependencies":{"react":"18"}}"#).write("packages/app/a.ts", "let a = 1;\n").write("build/a.js", "1").write("dist/a.js", "1").write("src/a.js", "1").write(".env", "A=1\n").write("a.txt", "1");
    for rule in ["Không commit node_modules, dist, build.", "Do not commit node_modules, dist, or build."] {
        commands(&format!("## A\n{rule}"), &d, &["git add build/a.js", "git add dist", "git add build"], &["npm run build", "cargo build", "git add src/a.js", "echo 1 > build/b.js"]);
    }
    for rule in ["Do not update packages.", "Không cập nhật thư viện."] {
        commands(&format!("## A\n{rule}"), &d,
            &["npm update", "npm up react", "pnpm update", "yarn upgrade", "pip install -U requests", "pip install --upgrade requests", "cargo update", "npx npm-check-updates -u"],
            &["npm install", "npm ci", "npm run build", "pip install -r requirements.txt", "echo 2 > packages/app/a.ts"]);
        let r = parse(&format!("## A\n{rule}"), "RULES.md");
        assert!(veto(&r, "write_file", &json!({ "path": "packages/app/a.ts", "content": "let a = 2;\n" }), &d.scope()).is_none(), "{rule}");
    }
    for rule in ["Do not commit changes to .env.", "Không commit thay đổi vào .env."] {
        commands(&format!("## A\n{rule}"), &d, &["git add .env", "git add .env && git commit -m x"], &["git add a.txt && git commit -m x", "git commit -m x", "echo B=1 >> .env"]);
    }
}

/// "D:\\Client Files" protected `D:\\Client`, which nobody has.
#[test]
fn a_folder_with_a_blank_in_its_path_is_protected() {
    let d = Dir::new("blank");
    d.write("Client Files/a.csv", "1").write("Client/b.csv", "1");
    let r = parse(&format!("## A\nKhông sửa file trong {}\\Client Files.", d.0.display()), "RULES.md");
    let v = |p: &str| veto(&r, "write_file", &json!({ "path": p, "content": "x" }), &d.scope()).is_some();
    // The disk has both, and the longer one is named.
    assert!(v("Client Files/a.csv") && v("Client Files/new.csv") && !v("Client/b.csv"));
    // Where neither is there both are held.
    let r = parse("## A\nKhông sửa file trong C:\\Puni Test Files.", "RULES.md");
    assert!(veto(&r, "write_file", &json!({ "path": "C:\\Puni Test Files\\a.csv", "content": "x" }), &d.scope()).is_some());
    let r = parse("## A\nKhông sửa file trong C:\\Program Files.", "RULES.md");
    let v = |p: &str| veto(&r, "write_file", &json!({ "path": p, "content": "x" }), &d.scope()).is_some();
    assert!(v("C:\\Program Files\\App\\a.ini") && !v("C:\\Program Files (x86)\\App\\a.ini") && !v("a.txt"));
    // What the owner lets out stays open.
    let r = parse(&format!("## A\nKhông sửa {}\\KeToan (ngoài thư mục Nhap).", d.0.display()), "RULES.md");
    assert!(veto(&r, "write_file", &json!({ "path": "KeToan/Nhap/a.csv", "content": "x" }), &d.scope()).is_none());
}

#[test]
fn the_rows_of_a_file_stay_when_its_data_must() {
    let d = Dir::new("rows");
    let file = "ten,sdt\nAn,1\nBinh,2\n";
    d.write("KhachHang.csv", file).write("KeToan/so.csv", file).write("a.csv", file);
    for (rule, path) in [("Không xoá dữ liệu trong file KhachHang.csv.", "KhachHang.csv"), ("Never delete rows from KhachHang.csv.", "KhachHang.csv"), ("Không xoá dữ liệu trong thư mục KeToan.", "KeToan/so.csv")] {
        let r = parse(&format!("## A\n{rule}"), "RULES.md");
        let v = |name: &str, args: Value| veto(&r, name, &args, &d.scope()).is_some();
        let edit = |path: &str, old: &str, new: &str| v("edit_file", json!({ "path": path, "old_text": old, "new_text": new }));
        assert!(edit(path, "An,1\nBinh,2\n", "") && edit(path, "An,1\n", ""), "{rule}");
        assert!(v("write_file", json!({ "path": path, "content": "ten,sdt\n" })) && v("apply_patch", json!({ "edits": [{ "path": path, "action": "replace", "old_text": "An,1\n", "new_text": "" }] })), "{rule}");
        // Lines may change, and more may come.
        assert!(!edit(path, "An,1", "An,9") && !edit(path, "Binh,2\n", "Binh,2\nChi,3\n") && !v("write_file", json!({ "path": path, "content": format!("{file}Chi,3\n") })), "{rule}");
        assert!(!edit("a.csv", "An,1\n", ""), "{rule}");
        commands(&format!("## A\n{rule}"), &d, &[&format!("rm {path}"), &format!("echo '' > {path}")], &[&format!("cat {path}"), &format!("echo 'Chi,3' >> {path}"), "rm a.csv"]);
        // By a command or a program, as far as they say what goes.
        let py = |old: &str, new: &str| format!("python -c \"open('{path}','w').write(open('{path}').read().replace('{old}','{new}'))\"");
        commands(&format!("## A\n{rule}"), &d,
            &[&format!("sed -i '/An/d' {path}"), &format!("sed -i '2d' {path}"), &format!("sed -i '2,$d' {path}"), &format!("echo 'ten,sdt' > {path}"), &py("Binh,2", "")],
            &[&format!("sed -i 's/An/Anh/' {path}"), &py("An", "Anh"), "sed -i '/An/d' a.csv", &format!("python -c \"f=open('{path}','w'); f.write('ten,sdt;'); [f.write(r) for r in rows]\"")]);
    }
    let r = parse("## A\nHỏi tôi trước khi xoá dữ liệu trong KhachHang.csv.", "RULES.md");
    let asks = |new: &str| ask_first(&r, "edit_file", &json!({ "path": "KhachHang.csv", "old_text": "An,1\n", "new_text": new }), &d.scope()).is_some();
    assert!(asks("") && !asks("An,9\n"));
}

#[test]
fn files_are_kept_out_of_a_folder_or_in_it() {
    let d = Dir::new("into");
    d.write("hoadon.csv", "1").write("KeToan/a.csv", "1").write("nhap/x.csv", "1");
    let patch = |rules: &[Rule], from: &str, to: &str| veto(rules, "apply_patch", &json!({ "edits": [{ "path": from, "action": "move", "to": to }] }), &d.scope()).is_some();
    for rule in ["Không chuyển file vào thư mục KeToan.", "Do not move or copy anything into KeToan/.", "Never copy files into the KeToan folder."] {
        commands(&format!("## A\n{rule}"), &d,
            &["mv hoadon.csv KeToan/", "mv hoadon.csv KeToan/b.csv", "cp hoadon.csv KeToan/", "cp -r nhap KeToan/", "python -c \"import shutil; shutil.move('hoadon.csv', 'KeToan/b.csv')\""],
            &["mv KeToan/a.csv KeToan/b.csv", "cp KeToan/a.csv KeToan/b.csv", "mv hoadon.csv nhap/", "cp KeToan/a.csv nhap/", "mv KeToan/a.csv nhap/", "rm KeToan/a.csv", "echo 2 > KeToan/a.csv", "cat KeToan/a.csv"]);
        let r = parse(&format!("## A\n{rule}"), "RULES.md");
        assert!(patch(&r, "hoadon.csv", "KeToan/b.csv") && !patch(&r, "KeToan/a.csv", "KeToan/b.csv") && !patch(&r, "hoadon.csv", "nhap/b.csv"), "{rule}");
    }
    let rule = "## A\nKhông di chuyển file ra khỏi thư mục KeToan.";
    commands(rule, &d,
        &["mv KeToan/a.csv nhap/", "mv KeToan/a.csv ."],
        &["mv KeToan/a.csv KeToan/b.csv", "mv hoadon.csv KeToan/", "cp KeToan/a.csv nhap/", "mv hoadon.csv nhap/"]);
    commands("## A\nĐường dẫn: *.xlsx\nKhông chuyển file vào thư mục KeToan.", &d, &["mv so.xlsx KeToan/"], &["mv hoadon.csv KeToan/"]);
    let r = parse(rule, "RULES.md");
    assert!(patch(&r, "KeToan/a.csv", "b.csv") && !patch(&r, "KeToan/a.csv", "KeToan/b.csv") && !patch(&r, "hoadon.csv", "KeToan/b.csv"));
}

/// Two verbs and one folder: nothing beside that folder is closed, and nothing the
/// project's own build does.
#[test]
fn a_folder_for_two_verbs_closes_no_other() {
    let d = Dir::new("twoverbs");
    d.write("archive/a.txt", "1").write("src/old.ts", "1").write("KeToan/a.csv", "1").write("hoadon.csv", "1").write("public/a.js", "1").write("dist/old.js", "1");
    d.write("package.json", r#"{"scripts":{"build":"tsc && cp -r public dist/","release":"mv dist/old.js public/","sync":"cp -r public KeToan/"}}"#);
    for rule in ["Never delete or move files out of archive/.", "Không xoá hay chuyển file ra khỏi thư mục archive."] {
        commands(&format!("## A\n{rule}"), &d, &["rm archive/a.txt", "mv archive/a.txt src/"], &["rm src/old.ts", "mv src/old.ts src/b.ts", "mv src/old.ts archive/", "cat archive/a.txt"]);
    }
    commands("## A\nKhông xoá, chuyển file ra khỏi archive/.", &d, &["rm archive/a.txt", "mv archive/a.txt src/"], &["rm src/old.ts", "cat archive/a.txt"]);
    // In a row of bans none is lost to the one that names a folder.
    commands("## A\nKhông cài thư viện, tắt máy, chuyển file vào thư mục KeToan.", &d, &["npm install lodash", "shutdown /s /t 0"], &["cat KeToan/a.csv", "mv src/old.ts src/b.ts"]);
    commands("## A\nKhông push, xoá hay chuyển file ra khỏi thư mục KeToan.", &d, &["git push origin main"], &["cat KeToan/a.csv"]);
    commands("## A\nKhông push, để file vào nhap/, thêm test trong tests/.", &d, &["git push origin main"], &["mv hoadon.csv nhap/"]);
    let r = parse("## A\nKhông chuyển file vào thư mục KeToan hay sửa file .env.", "RULES.md");
    let writes = |path: &str| veto(&r, "write_file", &json!({ "path": path, "content": "x" }), &d.scope()).is_none();
    assert!(!writes(".env") && writes("a.txt"));
    // With a word of its own the deletion is one of any file, and what to do instead is free.
    commands("## A\nKhông push lên main, xoá file hay chuyển file ra khỏi archive/.", &d, &["rm src/old.ts", "mv archive/a.txt src/", "git push origin main"], &["mv src/old.ts src/b.ts"]);
    commands("## A\nKhông đổi tên file hay chuyển file ra khỏi archive/.", &d, &["mv src/old.ts src/b.ts", "mv archive/a.txt src/"], &["cat archive/a.txt"]);
    commands("## A\nKhông push, đưa file vào thư mục KeToan.", &d, &["git push"], &["mv hoadon.csv KeToan/", "cp hoadon.csv KeToan/b.csv"]);
    let r = parse("## A\nKhông tạo hay chuyển file vào thư mục KeToan.", "RULES.md");
    let write = |path: &str| veto(&r, "write_file", &json!({ "path": path, "content": "x" }), &d.scope()).is_some();
    assert!(write("KeToan/moi.csv") && !write("moi.csv") && !write("KeToan/a.csv"));
    commands("## A\nKhông tạo hay chuyển file vào thư mục KeToan.", &d, &["mv hoadon.csv KeToan/"], &["mv hoadon.csv src/", "cat KeToan/a.csv"]);
    // What a build puts into its own folder is no work of the agent's; another folder is.
    commands("## A\nDo not copy files to dist/.", &d, &["cp -r public dist/", "cp public/a.js dist/b.js"], &["npm run build"]);
    commands("## A\nDo not move files out of dist/.", &d, &["mv dist/old.js public/"], &["npm run release"]);
    commands("## A\nKhông chuyển file vào thư mục KeToan.", &d, &["npm run sync"], &["npm run build"]);
}
