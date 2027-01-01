use super::*;
use crate::rules::parse;

struct Dir(PathBuf);

impl Dir {
    fn new(files: &[(&str, &str)]) -> Self {
        let d = Dir(std::env::temp_dir().join(format!("puni-net-{}", uuid::Uuid::new_v4().simple())));
        files.iter().for_each(|(f, t)| d.put(f, t));
        d
    }
    fn put(&self, f: &str, t: &str) {
        let p = self.0.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, t).unwrap();
    }
    /// What is left of a text; the same text when nothing was taken out.
    fn shows(&self, rule: &str, text: &str) -> String {
        let c = Closed::of(&parse(&format!("## A\nCấm đọc: {rule}"), "RULES.md")).unwrap();
        c.screen(text, &[&self.0]).map_or_else(|| text.to_string(), |t| t.trim_end_matches("\n(What comes from files the owner's rules keep closed is left out.)").to_string())
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The `.env` of an ordinary project.
const ENV: &str = "# Server\nPORT=3000\nNODE_ENV=production\nDEBUG=true\nLOG_LEVEL=info\nAPP_URL=http://localhost:3000\nAPI_URL=https://api.congty.vn/v1\nDB_HOST=db.internal.congty.vn\nDATABASE_URL=postgres://app:Mat-Khau-9x@db:5432/shop\nREDIS_URL=redis://localhost:6379\nAPI_KEY=made-up-value-123\nSTRIPE_KEY=\"sk_test_51AbCdEfGhIjKlMnOp\"\nJWT_SECRET=correct horse battery\nSORT_KEY=created_at\nMAX_UPLOAD=10485760\nCOMPANY=Gilotex Vietnam\nTAX_ID=0312345678\nRELEASED=2026-01-05\nPIN=4821\n#-----------------\n";

#[test]
fn secrets_are_taken_out_and_common_values_stay() {
    let d = Dir::new(&[(".env", ENV)]);
    let s = |t: &str| d.shows(".env", t);
    // Wherever they stand.
    assert_eq!(s("key is made-up-value-123!"), "key is (left out: .env)!");
    assert_eq!(s("  - STRIPE_KEY: sk_test_51AbCdEfGhIjKlMnOp\n"), "  - STRIPE_KEY: (left out: .env)");
    assert_eq!(s("url=postgres://app:Mat-Khau-9x@db:5432/shop"), "url=(left out: .env)");
    assert_eq!(s("password Mat-Khau-9x refused"), "password (left out: .env) refused");
    assert_eq!(s("correct horse battery"), "(left out: .env)");
    assert_eq!(s("tax 0312345678."), "tax (left out: .env).");
    // Everyday output of a server, a build and Git.
    for t in [
        "listening on http://localhost:3000 (production)", "NODE_ENV=production next build", "PORT=3000", "DEBUG=true LOG_LEVEL=info", "select * from users order by created_at", "const MAX = 10485760;", "commit by Gilotex Vietnam on 2026-01-05", "redis://localhost:6379 connected", "GET https://api.congty.vn/v1/users 200", "true false null 4821 3000", "#-----------------", "fetch db.internal.congty.vn",
    ] {
        assert_eq!(s(t), t);
    }
    // What `env` and `docker compose config` print: beside its name.
    assert_eq!(s("COMPANY=Gilotex Vietnam\nPORT=3000\nDB_HOST=db.internal.congty.vn\nNODE_ENV=production"), "COMPANY=(left out: .env)\nPORT=3000\nDB_HOST=(left out: .env)\nNODE_ENV=production");
    assert_eq!(s("      API_URL: https://api.congty.vn/v1\n      PIN: \"4821\""), "      API_URL: (left out: .env)\n      PIN: \"(left out: .env)\"");
    assert_eq!(s("PIN=48210 PINS=4821"), "PIN=48210 PINS=4821", "whole names and whole values");
    assert_eq!(s("{\"SORT_KEY\":\"created_at\",\"a\":1}"), "{\"SORT_KEY\":\"(left out: .env)\",\"a\":1}");
    // Two on one line, and letters of more than one byte around them.
    assert_eq!(s("Ưu đãi made-up-value-123 và 0312345678 ở đây"), "Ưu đãi (left out: .env) và (left out: .env) ở đây");
}

#[test]
fn a_very_short_address_is_nothing_to_look_for() {
    assert_eq!((worth("A", "://:x@"), worth("A", "a://:x@")), (Worth::Nothing, Worth::Nothing));
    for env in ["A=://:x@\n", "A=a://:x@\n", "A=a://b:c@d\n"] {
        let d = Dir::new(&[(".env", env)]);
        assert_eq!(d.shows(".env", "hello world ://:x@"), "hello world ://:x@", "{env}");
    }
    assert_eq!((head(b"abc"), head(b"abcdefghij")), (*b"abc\0\0\0\0\0", *b"abcdefgh"));
    // An address with its login is one, and so is the password by itself.
    let d = Dir::new(&[(".env", "A=redis://:matkhau9@db\n")]);
    assert_eq!(d.shows(".env", "to redis://:matkhau9@db"), "to (left out: .env)");
    assert_eq!(d.shows(".env", "with matkhau9"), "with (left out: .env)");
}

#[test]
fn what_the_example_says_is_no_secret() {
    let d = Dir::new(&[(".env", "JWT_SECRET=dev-secret-123\nAPI_KEY=made-up-value-123\nDB_HOST=db.congty.vn\n"), (".env.example", "JWT_SECRET=dev-secret-123\nAPI_KEY=\nDB_HOST=db.congty.vn\n")]);
    let t = "JWT_SECRET=dev-secret-123\nAPI_KEY=made-up-value-123\nDB_HOST=db.congty.vn";
    assert_eq!(d.shows(".env", t), "JWT_SECRET=dev-secret-123\nAPI_KEY=(left out: .env)\nDB_HOST=db.congty.vn");
    // Closed itself, it tells nothing.
    assert_eq!(d.shows(".env*", t).matches("left out").count(), 3);
}

#[test]
fn lines_of_tables_and_texts_are_taken_out() {
    let csv = "Mã;Tên;Giá vốn\nSP01;Áo thun nam;125000\nSP02;Quần dài;210000\n";
    let doc = "# Bảng lương\n\nCỘNG HÒA XÃ HỘI CHỦ NGHĨA VIỆT NAM\nĐộc lập - Tự do - Hạnh phúc\n\nLương của chị Hoa là 25 triệu một tháng.\n---\n";
    let key = "-----BEGIN CERTIFICATE-----\nMIIDdzCCAl+gAwIBAgIEAgAAuTANBgkqhkiG9w0BAQUFADBaMQswCQYDVQQGEwJJ\nRTESMBAGA1UEChMJQmFsdGltb3JlMRMwEQYDVQQLEwpDeWJlclRydXN0MSIwIAYD\n-----END CERTIFICATE-----\n";
    let d = Dir::new(&[("KeToan/gia.csv", csv), ("KeToan/luong.md", doc), ("KeToan/tool.py", "import os\nfor row in rows:\n    print(row)\nlai_gop = doanh_thu - gia_von - chi_phi_ban_hang\n"), ("x.pem", key)]);
    let s = |t: &str| d.shows("KeToan/**, *.pem", t);
    assert_eq!(s("KeToan/gia.csv:2:SP01;Áo thun nam;125000"), "KeToan/gia.csv:2:(left out: KeToan/gia.csv)");
    assert_eq!(s("> Lương của chị Hoa là 25 triệu một tháng."), "> (left out: KeToan/luong.md)");
    assert_eq!(s("MIIDdzCCAl+gAwIBAgIEAgAAuTANBgkqhkiG9w0BAQUFADBaMQswCQYDVQQGEwJJ"), "(left out: x.pem)");
    assert_eq!(s("lai_gop = doanh_thu - gia_von - chi_phi_ban_hang"), "(left out: KeToan/tool.py)");
    for t in ["CỘNG HÒA XÃ HỘI CHỦ NGHĨA VIỆT NAM\nĐộc lập - Tự do - Hạnh phúc", "import os\nfor row in rows:\n    print(row)", "---", "-----BEGIN CERTIFICATE-----"] {
        assert_eq!(s(t), t);
    }
    // A form that is in many of them.
    for i in 0..3 {
        d.put(&format!("KeToan/don{i}.txt"), &format!("Kính gửi: Ban giám đốc công ty\nNgười số {i} xin nghỉ {i}{i}{i}{i} ngày\n"));
    }
    // (A list of files counts for a while: as long as twenty walks take.)
    for _ in 0..200 {
        if s("Người số 2 xin nghỉ 2222 ngày").contains("left out") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(s("Kính gửi: Ban giám đốc công ty"), "Kính gửi: Ban giám đốc công ty");
    assert_eq!(s("Người số 2 xin nghỉ 2222 ngày"), "(left out: KeToan/don2.txt)");
}

/// Where a line was cut most of a long key would be left, and its other end
/// with the next search.
#[test]
fn what_is_left_of_a_cut_key_goes_too() {
    let key: String = (0..300u32).map(|i| char::from(b'A' + (i * 7 % 26) as u8)).collect::<String>() + "xyz0123456789";
    let d = Dir::new(&[(".env", &format!("PRIVATE_KEY={key}\nPORT=3000\n")), ("AGENTS.md", &format!("Dùng khoá {key} khi gọi API.\nChạy test trước khi commit.\n")), ("mo/AGENTS.md", "Mật khẩu kho: 8899\n")]);
    let s = |t: String| d.shows(".env", &t);
    let gap = "(left out: .env)";
    assert_eq!(s(format!("> 2| const b = '{}… [line of 712 characters]", &key[..200])), format!("> 2| const b = '{gap}… [line of 712 characters]"));
    assert_eq!(s(format!("> 2| …{}'; next()… [line of 712 characters]", &key[100..])), format!("> 2| …{gap}'; next()… [line of 712 characters]"));
    assert_eq!(s(format!("> 2| …{}… [line of 900 characters]", &key[50..250])), format!("> 2| …{gap}… [line of 900 characters]"));
    // Nothing of it: as it was.
    for t in ["Đang tải… xong", "const a = 'hello world, this is long… [line of 712 characters]", "…"] {
        assert_eq!(s(t.into()), t);
    }
    // A thousand cut lines beside a long closed table take no time, and what
    // is of the table is found all the same.
    let rows: String = (0..6_000u32).map(|i| format!("Khách số {i};09{:08};Hà Nội phố {};{}\n", i * 7919 % 99_999_999, i % 97, i * 31)).collect();
    let shop = Dir::new(&[("KeToan/khach.csv", &rows)]);
    let begun = std::time::Instant::now();
    let wide: String = (0..1_000).map(|i| format!("cột {i} của một bảng rất rộng, dài hơn màn hình…phần sau của dòng {i} không ai đọc được…\n")).collect();
    assert_eq!(shop.shows("KeToan/**", &wide), wide);
    let row = rows.lines().nth(2_345).unwrap();
    assert!(shop.shows("KeToan/**", &format!("{wide}…{}", &row[4..])).contains("(left out: KeToan/khach.csv)"));
    assert!(begun.elapsed().as_secs() < 30, "{:?}", begun.elapsed());
    // What PUNI itself tells of the project.
    let root = &d.0;
    let told = |rule: &str, file: &str| {
        let c = Closed::of(&parse(&format!("## A\nCấm đọc: {rule}"), "f")).unwrap();
        let path = root.join(file);
        c.told(&path, std::fs::read_to_string(&path).unwrap(), root)
    };
    assert_eq!(told(".env", "AGENTS.md").unwrap(), format!("Dùng khoá {gap} khi gọi API.\nChạy test trước khi commit.\n"));
    assert!(told("thư mục mo", "mo/AGENTS.md").is_none() && told("AGENTS.md", "AGENTS.md").is_none());
    let files = |rule: &str| {
        let c = Closed::of(&parse(&format!("## A\nCấm đọc: {rule}"), "f"));
        crate::coding::project::instruction_files(root, c.as_deref(), |_, _| false).into_iter().map(|f| f.text).collect::<Vec<_>>().join("|")
    };
    assert!(files(".env").contains(gap) && !files(".env").contains(&key[..40]) && files("AGENTS.md").is_empty());
}

#[test]
fn files_that_may_be_read_lose_only_secrets() {
    let d = Dir::new(&[(".env", ENV)]);
    let c = Closed::of(&parse("## A\nCấm đọc: .env", "f")).unwrap();
    let rules = parse("## A\nCấm đọc: .env", "f");
    let scope = crate::state::WorkspaceScope::new(&d.0.to_string_lossy(), false);
    let t = "DB_HOST=db.internal.congty.vn\nAPI_KEY=made-up-value-123";
    assert!(withheld(&rules, "read_file", t, &scope).unwrap().starts_with("DB_HOST=db.internal.congty.vn\nAPI_KEY=(left out: .env)\n(What comes from files"));
    assert!(withheld(&rules, "exec", t, &scope).unwrap().starts_with("DB_HOST=(left out: .env)\n"));
    // (The answer of an edit shows lines of the file.)
    assert!(withheld(&rules, "write_file", t, &scope).unwrap().contains("API_KEY=(left out: .env)"));
    assert!(withheld(&rules, "memory", t, &scope).is_none() && withheld(&rules, "exec", "PORT=3000", &scope).is_none());
    assert!(c.screen("", &[&d.0]).is_none());
}

#[test]
fn an_answer_about_a_closed_file_does_not_quote_it() {
    let d = Dir::new(&[(".env", ENV), ("a.txt", "PORT=3000\n")]);
    let c = Closed::of(&parse("## A\nCấm đọc: .env", "f")).unwrap();
    assert!(c.quotable(&[d.0.join("a.txt")]).is_none());
    let lines = c.quotable(&[d.0.join("a.txt"), d.0.join(".env")]).unwrap();
    let told = unquoted("Wrote .env (1 lines, +1/-19)\nIt replaced a file of 19 lines; you have not read it in this conversation. These lines are gone:\n2| PORT=3000\n4| DEBUG=true\n\nYour text is kept.", &lines);
    assert!(told.starts_with("Wrote .env (1 lines, +1/-19)\nIt replaced a file of 19 lines; you have not read it in this conversation. These lines are gone:\n2| (left out)\n4| (left out)\n\nYour text is kept."), "{told}");
    let told = unquoted("old_text not found in .env. The closest is line 2: `PORT=3000`.", &lines);
    assert!(told.starts_with("old_text not found in .env. The closest is line 2: `(left out)`.\n(The owner's rules"), "{told}");
    assert_eq!(unquoted("Updated .env (1 replacement at line 2)", &lines), "Updated .env (1 replacement at line 2)");
    // Its own words may be those that stand for them.
    let own = ["(left out)".to_string(), "left".into()];
    assert!(unquoted("closest: `left` or `(left out)`", &own).starts_with("closest: `(left out)` or `(left out)`\n"));
}

#[test]
fn a_secret_that_is_still_being_printed_waits() {
    let d = Dir::new(&[(".env", ENV)]);
    let c = Closed::of(&parse("## A\nCấm đọc: .env", "f")).unwrap();
    let (shown, held) = c.screen_running("start\nkey: made-up-va", &[&d.0]);
    assert_eq!((shown.as_str(), held.as_str()), ("start\nkey: ", "made-up-va"));
    let (shown, held) = c.screen_running("start\nkey: made-up-value-123 ok", &[&d.0]);
    assert!(shown.starts_with("start\nkey: (left out: .env) ok") && held.is_empty(), "{shown}");
    let (shown, held) = c.screen_running("waiting for port 3000 ...", &[&d.0]);
    assert_eq!((shown.as_str(), held.as_str()), ("waiting for port 3000 ...", ""));
}

#[test]
fn the_file_is_read_again_when_it_changes() {
    let d = Dir::new(&[(".env", "API_KEY=first-value-11\n")]);
    assert_eq!(d.shows(".env", "first-value-11"), "(left out: .env)");
    std::thread::sleep(std::time::Duration::from_millis(60));
    d.put(".env", "API_KEY=second-value-222\n");
    assert_eq!(d.shows(".env", "first-value-11 second-value-222"), "first-value-11 (left out: .env)");
}

#[test]
fn a_large_output_costs_little() {
    let rows: String = (0..8_000).map(|i| format!("SP{i:05};Hàng số {i};{}\n", i * 1370)).collect();
    let d = Dir::new(&[("KeToan/gia.csv", &rows), (".env", ENV)]);
    let c = Closed::of(&parse("## A\nCấm đọc: KeToan/**, .env", "f")).unwrap();
    let text = "2026-01-05 12:00:01 INFO request id=8842 path=/api/orders took 12 ms\n".repeat(14_000);
    let t = std::time::Instant::now();
    assert!(c.screen(&text, &[&d.0]).is_none());
    let first = t.elapsed();
    let t = std::time::Instant::now();
    assert!(c.screen(&text, &[&d.0]).is_none());
    println!("1 MB of output: {first:?}, then {:?}", t.elapsed());
    // One line of a megabyte does not take longer than many.
    let one = "API_KEY ".repeat(120_000);
    let t = std::time::Instant::now();
    assert!(c.screen(&one, &[&d.0]).is_none());
    println!("one long line: {:?}", t.elapsed());
    assert!(t.elapsed() < std::time::Duration::from_secs(5));
}
