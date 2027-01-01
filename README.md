# PUNI

Trợ lý AI cho máy tính Windows, viết hoàn toàn bằng Rust: một file `PUNI.exe`, giao diện gốc (egui), Dynamic Island, linh vật cáo trên màn hình, nói chuyện bằng giọng nói và trò chuyện qua nhiều kênh chat. Không Python, không WebView.

**Phát triển bởi CTY GILOTEX VN — <https://gilotex.pro.vn/>**

## Tải về

Trang phát hành: **<https://github.com/sarahglassseeen/puni/releases/latest>** (Windows 10/11 64-bit).

- **`PUNI-Setup-<phiên bản>.exe`** (khuyên dùng): bộ cài tiếng Việt / tiếng Anh, không cần quyền quản trị. Cài vào `%LOCALAPPDATA%\Programs\PUNI`, tạo lối tắt Start menu, có mục gỡ trong *Settings → Apps*; khi gỡ sẽ hỏi có xoá dữ liệu không (mặc định giữ lại).
- **`PUNI.exe`**: bản chạy ngay, không cần cài. Lần đầu chạy, PUNI tự tạo lối tắt trong Start menu và khởi động cùng Windows.
- **`PUNI-Remote-<phiên bản>.apk`**: app điện thoại (Android 8 trở lên) để xem và điều khiển PUNI trên máy tính trong cùng mạng Wi-Fi. Mở APK trên điện thoại, cho phép cài từ nguồn này; rồi trên máy tính vào *Cài đặt → Điều khiển từ xa*, bật lên, bấm *Mở tường lửa* nếu trang báo đang bị chặn (Windows sẽ hỏi quyền quản trị), và quét mã QR.

Hướng dẫn chi tiết và mã SHA-256 nằm trong trang phát hành.

---

## PUNI làm được gì

- **Chat với nhiều nhà cung cấp model** (OpenAI, Anthropic, DeepSeek, OpenRouter, Gemini, Groq, Ollama, LM Studio, Azure, Bedrock, Copilot, Codex… hơn 30). API riêng thêm bao nhiêu cũng được, mỗi cái có link, key và model của nó; chọn model nào thì PUNI dùng đúng link và key của model đó. Ghép nhiều model thành **combo**: model đang dùng bị lỗi, hết hạn mức hay bị giới hạn thì PUNI tự chuyển sang model kế tiếp trong combo. Chọn model của từng nhà cung cấp ngay dưới khung soạn tin; mỗi model có thông số riêng (token tối đa, cửa sổ ngữ cảnh, temperature, mức suy luận, hỗ trợ ảnh) trong Cài đặt → Nhà cung cấp. Mức suy luận của từng chat chỉnh ngay cạnh tên model (nút "Suy luận" hoặc lệnh `/effort`), hiển thị đầy đủ 7 mức: `tắt`, `tối thiểu`, `thấp`, `trung bình`, `cao`, `rất cao`, `tối đa`.
- **Agent làm việc trên máy**: đọc/sửa file, chạy lệnh (Git Bash khi máy có cài, cú pháp PowerShell thì chạy PowerShell), tìm web, MCP, skills, agent con (có thể chạy model khác khi người dùng yêu cầu), lập kế hoạch, mục tiêu, tác vụ theo lịch.
- **Trợ lý lập trình**: kiểm tra sau mỗi lần sửa, chạy test liên quan, LSP, tìm mã, điểm khôi phục (`/rewind`), và chạy Claude Code, Codex, Gemini CLI, Qwen Code, OpenCode… khi cần.
- **PUNI Crew (`/crew`)**: điều phối song song nhiều CLI lập trình qua tool gốc `crew` (không cần cấu hình MCP), hỗ trợ hạng nhất **Aizen** cùng 12 CLI khác với Radar CLI & cài nhanh Aizen, **Đội hình 1 chạm** (`Build + Review`, `Song song 2 Worktree`), **Hội đồng Arena** (so sánh 2–3 AI, chấm điểm & gộp bản tốt nhất), màn hình trực tiếp & mạng đa máy SSH.
- **Nhập và đồng bộ hội thoại từ CLI khác**: Claude Code, Codex, MiniMax, Aizen, pi, Qoder, OpenCode, Kilo, Grok CLI, WorkBuddy, CodeBuddy, Qwen Code, Gemini CLI, Antigravity (Cài đặt → Lập trình hoặc `/import`). Chat đã nhập được cập nhật khi mở lại; bật "Tự đồng bộ" cho một CLI thì hội thoại mới của nó tự thành chat.
- **Bộ nhớ dài hạn 3 tầng tối ưu token**: **Core** (`USER.md`/`MEMORY.md`) giữ ổn định từng byte cho prompt cache; **Archival Semantic Vault** (`vault.sqlite3`, SQLite FTS5/BM25) hỗ trợ tìm tiếng Việt không dấu, lưu lịch sử song thời gian (`valid_from`/`valid_until`/`superseded_by`), tự gợi nhớ ngắn gọn ngoài system prompt với `$0` chi phí embedding API; và **Episodic** tìm lại trong lịch sử hội thoại. Hỗ trợ `/memory search`, `/memory history`, `/memory stats` (và `/memory undo`).
- **Quy tắc bắt buộc (`RULES.md`), ép bằng mã, không tốn token kiểm tra**: viết câu bình thường ("Không bao giờ chạy git push.", "Dùng pnpm, không dùng npm.", "Giảm giá tối đa 10%.") hoặc dòng lệnh (`Cấm lệnh:`, `Chỉ chạy:`, `Cấm sửa:`, `Chỉ sửa:`, `Cấm xoá:`, `Cấm đọc:`, `Hỏi trước:`, `Trước khi xong:`, `Trước khi commit:`, `Trước khi push:`, `Cấm công cụ:`, `Cấm:`, `Bắt buộc:`, `Tối đa:`, `Định dạng:`…). Lệnh và tệp trái quy tắc bị chặn trước khi chạy; điều không đọc thấy trong câu lệnh (script tự gọi `git push`, chương trình tự ghi tệp) bị chặn lúc chạy: tiến trình trái quy tắc bị dừng ngay khi vừa sinh ra, tệp bị cấm được giữ khoá trong lúc lệnh chạy (với build, trình quản lý gói và Git thì PUNI so lại sau khi chạy rồi trả tệp về như cũ). Câu trả lời trái quy tắc được máy sửa, trả cho AI viết lại một lần, hoặc cắt bỏ trước khi hiện. **Cài đặt → Quy tắc** cho biết từng dòng PUNI tự chặn, chặn một phần hay chỉ nhắc AI, và có ô để thử một câu hay một lệnh. Giới hạn: điều chỉ có nghĩa trong lời văn (giọng điệu, ý tứ) thì chỉ nhắc AI được; chương trình chạy bằng quyền quản trị hoặc do Windows khởi động hộ (WMI, lịch tác vụ) không bị theo dõi; mỗi lần giữ khoá được tối đa 3.000 tệp; chương trình tự lên mạng hay tự xoá dữ liệu trong cơ sở dữ liệu thì PUNI chỉ nhận ra qua câu lệnh và mã của nó, nên những câu như vậy ghi là “Một phần”. Lệnh: `/rules`, `/rules kiểm tra <nội dung>`, `/rules tải lại`.
- **Giọng nói**: gọi "Hey PUNI", trò chuyện rảnh tay (chào tạm biệt thì PUNI trả lời rồi tự tắt), đọc câu trả lời bằng ElevenLabs (xem [hướng dẫn lấy token bằng F12](#hướng-dẫn-bật-giọng-nói-elevenlabs-lấy-token-bằng-f12) bên dưới).
- **Linh vật cáo** trên màn hình; cảm xúc và cử chỉ do chính model đang trả lời quyết định.
- **Điều khiển từ xa (PUNI Remote)**: chat với PUNI, xem AI đang làm gì, duyệt lệnh, trả lời câu hỏi và kế hoạch ngay trên điện thoại Android cùng mạng Wi-Fi. Kết nối mã hoá TLS có ghim chứng chỉ, ghép đôi bằng mã QR dùng một lần, thu hồi từng máy bất cứ lúc nào; không đi qua máy chủ trung gian nào. Mặc định tắt.
- **Dynamic Island** phía trên màn hình (dựa trên 岛仔 / Daozai).
- **Tuỳ chỉnh giao diện bằng AI (`/theme`)**: dùng lệnh `/theme <mô tả>` để nhờ AI tự thiết kế bảng màu, cỡ chữ, độ bo góc, hình nền và áp dụng trực tiếp ngay trên app (tương tự `/theme` của Antigravity), kèm 10 bộ giao diện có sẵn (`Catppuccin`, `Tokyo Night`, `Dracula`, `Nord`, `Everforest`, `Gruvbox Material`, `One Dark Pro`, `Vesper`, `Sakura`, `Mặc định`). Quản lý nhanh trong **Cài đặt → Chung** hoặc dùng `/theme list`, `/theme <tên>`, `/theme light|dark|system`, `/theme reset`.
- **Kênh chat**: Telegram, Discord, Slack, Email, Matrix, Mattermost, Signal, Feishu, DingTalk, WeCom, QQ, WeChat, WhatsApp, Microsoft Teams, Linear…
- **Dán ảnh bằng Ctrl+V**, kéo thả file, đọc PDF/DOCX/XLSX/PPTX.
- **Máy chủ API cục bộ** nói giao thức OpenAI / Claude / Gemini, chạy qua Gemini Web.

## Build

Yêu cầu: Windows 10/11, Rust stable (toolchain MSVC).

```powershell
cargo build --release -p punibot      # -> target/release/PUNI.exe
cargo run -p punibot                  # bản debug, có cửa sổ console để xem log
cargo test --workspace                # toàn bộ test
.\installer\build.ps1                 # bộ cài -> target\installer\PUNI-Setup-<phiên bản>.exe (cần Inno Setup 6)
```

Thử app mà không đụng dữ liệu thật: đặt biến môi trường `PUNIBOT_HOME` trỏ tới một thư mục tạm trước khi chạy.

## Cấu trúc thư mục

| Thư mục | Nội dung |
|---|---|
| `crates/punibot-core` | Lõi: cấu hình, nhà cung cấp model, vòng lặp agent, tool, bộ nhớ, MCP, skill, lịch, kênh chat, giọng nói (ElevenLabs), điều khiển từ xa (`remote/`), Gemini Web |
| `crates/punibot-channels` | Driver cho từng nền tảng chat |
| `crates/punibot-app` | App `PUNI.exe`: giao diện egui, khay hệ thống, micro, "Hey PUNI", trang cài đặt |
| `crates/punibot-mascot`, `crates/punibot-pet` | Linh vật cáo: khung xương, vật lý, cử chỉ; cửa sổ linh vật trên desktop |
| `island-daozai/` | Dynamic Island (bản chép và vá của 岛仔 / Daozai) |
| `vendor/` | Crate chép vào và vá (`egui_commonmark_backend`) |
| `assets/` | Prompt mẫu, agent, skill có sẵn, icon, font icon, hình linh vật |
| `scripts/elevenlabs-get-token.js` | Script lấy ElevenLabs refresh token trên Console trình duyệt (F12) |
| `scripts/mascot/` | Script đóng gói hình linh vật |
| `scripts/lab/` | Bộ đo agent: 15 việc thật (sửa lỗi, đổi tên, log lớn, máy chủ, quy tắc…) chạy cùng lúc rồi tự kiểm tra kết quả, đếm token và thời gian |
| `installer/` | Bộ cài Inno Setup: `puni.iss`, tiếng Việt cho bộ cài (`Vietnamese.isl`), `build.ps1` |
| `THIRD_PARTY_LICENSES/` | Nguyên văn giấy phép của các dự án có mã được chép hoặc chuyển thể |

## Hướng dẫn bật giọng nói ElevenLabs (lấy token bằng F12)

PUNI dùng tài khoản ElevenLabs để đọc câu trả lời và chép lời nói (Scribe). Bạn có thể lấy refresh token trực tiếp trên trình duyệt — không cần API key:

1. Mở **<https://elevenlabs.io/app/>** và đăng nhập tài khoản ElevenLabs.
2. Bấm **F12** → chuyển sang tab **Console** (lần đầu trình duyệt có thể chặn dán: gõ `allow pasting` rồi bấm **Enter**).
3. Sao chép đoạn script bên dưới (hoặc lấy trực tiếp từ [`scripts/elevenlabs-get-token.js`](scripts/elevenlabs-get-token.js)), dán vào **Console** rồi bấm **Enter**.
4. Sao chép chuỗi token (bắt đầu bằng `AMf-...`) hiện ra trong Console (script cũng tự thử sao chép vào clipboard).
5. Mở PUNI → **Cài đặt → Giọng nói → Dán refresh token → Lưu token**.

> **Dùng nhiều tài khoản:** đăng nhập từng tài khoản ở một hồ sơ trình duyệt hoặc cửa sổ ẩn danh riêng rồi lặp lại các bước trên. PUNI sẽ đọc song song nhiều đoạn cùng lúc và tự động chuyển sang tài khoản khác khi một tài khoản hết hạn mức ký tự.

File nguồn: [`scripts/elevenlabs-get-token.js`](scripts/elevenlabs-get-token.js)

```js
// Lấy ElevenLabs refresh token cho PUNI (không cần API key).
// Cách dùng:
//   1. Mở https://elevenlabs.io/app/ và đăng nhập tài khoản ElevenLabs.
//   2. Bấm F12 → mở tab Console (nếu trình duyệt chặn dán, gõ: allow pasting rồi Enter).
//   3. Dán toàn bộ script này vào Console và bấm Enter.
//   4. Sao chép chuỗi token (bắt đầu bằng AMf-…) hiện ra rồi dán vào:
//      PUNI → Cài đặt → Giọng nói → Dán refresh token → Lưu token.
//
// Get an ElevenLabs refresh token for PUNI (no API key needed).
// How to use:
//   1. Open https://elevenlabs.io/app/ and sign in to your ElevenLabs account.
//   2. Press F12 → open the Console tab (if prompted, type: allow pasting and press Enter).
//   3. Paste this entire script into the Console and press Enter.
//   4. Copy the AMf-… token into:
//      PUNI → Settings → Voice → Or paste a refresh token → Save token.

(async () => {
  const authKey = Object.keys(localStorage).find((k) => {
    if (!k.startsWith('firebase:authUser:')) return false;
    try {
      const data = JSON.parse(localStorage.getItem(k) || 'null');
      return Boolean(data && data.stsTokenManager && data.stsTokenManager.refreshToken);
    } catch {
      return false;
    }
  });
  if (!authKey) {
    throw new Error('Không tìm thấy phiên đăng nhập Firebase (firebase:authUser:*). Hãy mở https://elevenlabs.io/app/ và đăng nhập trước.');
  }

  const user = JSON.parse(localStorage.getItem(authKey) || '{}');
  const apiKey = user.apiKey || ('AIzaSyBSsRE_' + '1Os04-bxpd5JTLIniy3UK4OqKys');
  const refreshToken = user.stsTokenManager && user.stsTokenManager.refreshToken;
  const email = user.email || '(không rõ)';
  if (!refreshToken) {
    throw new Error('Không tìm thấy refreshToken trong phiên đăng nhập hiện tại.');
  }

  const res = await fetch(`https://securetoken.googleapis.com/v1/token?key=${encodeURIComponent(apiKey)}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/x-www-form-urlencoded' },
    body: new URLSearchParams({
      grant_type: 'refresh_token',
      refresh_token: refreshToken,
    }),
  });
  if (!res.ok) {
    const errText = await res.text().catch(() => '');
    throw new Error(`Làm mới token thất bại (HTTP ${res.status}): ${errText}`);
  }

  const tok = await res.json();
  const refreshTokenNew = tok.refresh_token || refreshToken;
  if (!refreshTokenNew) {
    throw new Error('Phản hồi không chứa refresh_token hợp lệ.');
  }

  if (tok.refresh_token && tok.refresh_token !== refreshToken) {
    user.stsTokenManager.refreshToken = tok.refresh_token;
    if (tok.id_token) {
      user.stsTokenManager.accessToken = tok.id_token;
    }
    if (tok.expires_in) {
      user.stsTokenManager.expirationTime = Date.now() + Number(tok.expires_in) * 1000;
    }
    localStorage.setItem(authKey, JSON.stringify(user));
  }

  let copied = false;
  if (typeof copy === 'function') {
    try { copy(refreshTokenNew); copied = true; } catch (e) {}
  }

  console.log([
    '===== ELEVENLABS TOKEN (PUNI) =====',
    `Email: ${email}`,
    refreshTokenNew,
    copied
      ? 'Đã tự động sao chép token. Dán vào: PUNI → Cài đặt → Giọng nói → Dán refresh token → Lưu token'
      : 'Hãy sao chép token (AMf-…) ở trên rồi dán vào: PUNI → Cài đặt → Giọng nói → Dán refresh token → Lưu token',
    '===================================',
  ].join('\n'));

  return refreshTokenNew;
})();
```

---

## Nguồn gốc: fork, mã lấy về và ý tưởng

PUNI bắt đầu là bản viết lại bằng Rust của **nanobot**, rồi lấy thêm mã và ý tưởng từ các dự án dưới đây. Mỗi mục ghi rõ: của ai, dự án gì, trang web, giấy phép, PUNI lấy gì và nằm ở đâu. Danh sách gốc bằng tiếng Anh ở [`NOTICE.md`](NOTICE.md).

### 1. Dự án gốc và mã chép nguyên vào (fork / vendored)

| Dự án | Tác giả | Trang web | Giấy phép | PUNI lấy gì | Ở đâu |
|---|---|---|---|---|---|
| **nanobot** | Xubin Ren và cộng sự (HKUDS) | <https://github.com/HKUDS/nanobot> · <https://nanobot.wiki> | MIT | Dự án gốc mà PUNI port sang Rust: bảng nhà cung cấp model (`registry.py`), định dạng `config.json`, schema các tool, prompt và skill đầu tiên, phần lớn kênh chat (Email, Feishu, Linear, Matrix, Mochat, MS Teams, WeChat iLink, WhatsApp agent…), Agent Plugins, client tạo ảnh và chép lời. Prompt và hầu hết skill đã được viết lại. | `crates/punibot-core/src/registry.rs`, `config.rs`, `media_ai.rs`, `plugins.rs`, `crates/punibot-channels/src/*`, `assets/` |
| **岛仔 / Daozai (xiaotang-daozai)** | 小唐的Token (Renly1994) và cộng sự Daozai | <https://github.com/Renly1994/xiaotang-daozai> | MIT | Toàn bộ Dynamic Island, chép ở commit `5cf28e3` rồi vá: chạy trong `PUNI.exe island`, trang trạng thái PUNI, nhúng trang cài đặt vào PUNI, thêm tiếng Việt, giao diện theo PUNI | `island-daozai/` (giấy phép: `island-daozai/LICENSE`) |
| **egui_commonmark** | lampsitter | <https://github.com/lampsitter/egui_commonmark> | MIT OR Apache-2.0 | Bản chép crate `egui_commonmark_backend` 0.27.0, vá để có chữ đậm, giãn dòng và màu link | `vendor/egui_commonmark_backend/` |
| **egui / eframe** | Emil Ernerfeldt và cộng sự | <https://github.com/emilk/egui> · <https://www.egui.rs> | MIT OR Apache-2.0 | Bản 0.31.1 của `eframe`, `egui`, `egui-wgpu`, `egui-winit` chép vào và vá cho Dynamic Island (PUNI dùng egui 0.38 từ crates.io) | `island-daozai/vendor/` |
| **wgpu** | gfx-rs | <https://github.com/gfx-rs/wgpu> · <https://wgpu.rs> | MIT OR Apache-2.0 | `wgpu-hal` 24.0.4 chép vào và vá | `island-daozai/vendor/wgpu-hal` |
| **rust-imap** | Jon Gjengset và cộng sự | <https://github.com/jonhoo/rust-imap> | MIT OR Apache-2.0 | `imap` 2.4.1 chép vào và vá | `island-daozai/vendor/imap` |
| **tokio-imap** | Dirkjan Ochtman và cộng sự | <https://github.com/djc/imap-proto> | MIT OR Apache-2.0 | `imap-proto` 0.10.2 chép vào và vá | `island-daozai/vendor/imap-proto` |
| **ureq** | Martin Algesten và cộng sự | <https://github.com/algesten/ureq> | MIT OR Apache-2.0 | `ureq` 2.12.1 chép vào và vá | `island-daozai/vendor/ureq` |
| **HaloBattery** | HeyOkay và cộng sự | <https://github.com/HeyOkay/HaloBattery> | MIT (bản đã chép, xem `upstream/LICENSE`) | Đọc pin chuột, tai nghe không dây cho Dynamic Island | `island-daozai/vendor/halo-battery` |

Dynamic Island còn dùng icon thương hiệu, cách làm và mã tham khảo của nhiều dự án khác (fly-island, lobe-icons, CodexBar, ai-usagebar…). Danh sách đầy đủ kèm giấy phép do Daozai ghi trong [`island-daozai/THIRD_PARTY_NOTICES.txt`](island-daozai/THIRD_PARTY_NOTICES.txt).

### 2. Mã chuyển thể (viết lại theo mã của dự án khác)

| Dự án | Tác giả | Trang web | Giấy phép | PUNI lấy gì | Ở đâu |
|---|---|---|---|---|---|
| **aizen** | Aizen authors (talmetis-labs) | <https://github.com/talmetis-labs/aizen> · <https://aizen.talmetis.com> | Apache-2.0 | Đọc ở release 0.7.13 và 0.7.14 rồi viết lại cho PUNI: cổng kiểm tra sau khi sửa, phát hiện lặp, lệnh slash tuỳ biến, đọc file hướng dẫn dự án, nhập hội thoại Claude Code / Codex, chế độ duyệt và luật lệnh chỉ đọc, tìm mã BM25, bộ tool LSP, hook, làm mới token đăng nhập, ghép nối cổng Aizen, gấp tool cũ cục bộ, không gửi lại ảnh trùng. "Aizen" là nhãn hiệu của Aizen authors; PUNI không phải Aizen. | `crates/punibot-core/src/coding/*`, `oauth.rs`, `oauth_aizen.rs`, `context_condense.rs`, `context.rs` (giấy phép và NOTICE: `THIRD_PARTY_LICENSES/aizen-*`) |
| **gemini-web-to-api** | Nguyễn Tuấn Thành (ntthanh2603) | <https://github.com/ntthanh2603/gemini-web-to-api> | MIT | Port sang Rust: client Gemini Web dùng cookie trình duyệt (chat, ảnh, nhạc, video, canvas) và máy chủ API nói giao thức OpenAI / Claude / Gemini | `crates/punibot-core/src/gemini_web/`, `gemini_api/` |
| **Phosphor Icons** | Helena Zhang, Tobias Fried (Phosphor Icons) | <https://phosphoricons.com> · <https://github.com/phosphor-icons/core> | MIT | Font icon `Phosphor.ttf` dùng cho mọi icon trong app; bảng mã ký tự lấy theo crate **egui-phosphor** của amPerl (<https://github.com/amPerl/egui-phosphor>, MIT OR Apache-2.0) | `assets/fonts/Phosphor.ttf`, `crates/punibot-app/src/icons.rs` |

### 3. Ý tưởng tham khảo (không chép mã)

Ngày 16/12/2026, vòng lặp agent, tool, skill, bộ nhớ và cách hỏi người dùng được làm lại sau khi đọc mã nguồn hoặc tài liệu công khai của khoảng bốn mươi agent. Mã và câu chữ là của PUNI; ý tưởng và con số lấy từ:

| Dự án | Của ai / trang web | Giấy phép | Ý tưởng PUNI dùng |
|---|---|---|---|
| Codex | OpenAI — <https://github.com/openai/codex> | Apache-2.0 | Định dạng patch và cách khớp đoạn (`tools/patch.rs`), phiên exec, nội dung checkpoint hội thoại, khoá prompt cache, giao diện "Đã làm …" cuối lượt |
| Every Code | just-every — <https://github.com/just-every/code> | Apache-2.0 | Lệnh chạy nền tự báo khi xong |
| Gemini CLI, Qwen Code | Google — <https://github.com/google-gemini/gemini-cli>; Qwen — <https://github.com/QwenLM/qwen-code> | Apache-2.0 | Thoát vòng lặp, che output tool cũ, chế độ lập kế hoạch có file kế hoạch, câu hỏi có lựa chọn |
| goose | Block — <https://github.com/aaif-goose/goose> | Apache-2.0 | Kiểm tra lặp, đánh giá tool chỉ đọc, kiểm tra cuối của mục tiêu |
| forge | Antinomy — <https://github.com/tailcallhq/forgecode> | Apache-2.0 | Sửa tham số tool, nhắc khi lặp vô ích |
| Mistral Vibe | Mistral AI — <https://github.com/mistralai/mistral-vibe> | Apache-2.0 | Hỏi lại một lần xem đã xong hết chưa |
| Kimi CLI, Cline, Letta Code, vtcode | Moonshot AI, Cline, Letta, vinhnx — <https://github.com/MoonshotAI/kimi-cli> · <https://github.com/cline/cline> · <https://github.com/letta-ai/letta-code> · <https://github.com/vinhnx/VTCode> | Apache-2.0 | Ngân sách ngữ cảnh, đọc trước khi ghi, khối bộ nhớ, xem lại một cuộc chat đã lắng |
| OpenCode, Kilo Code | SST / Anomaly — <https://opencode.ai>; Kilo — <https://github.com/Kilo-Org/kilocode> | MIT | Sửa file chịu được khoảng trắng sai, giữ output trong file, cắt tỉa, quyền theo agent |
| Hermes Agent | Nous Research — <https://github.com/NousResearch/hermes-agent> | MIT | Hình dạng và giới hạn của tool `memory`, xem lại chat bằng tín hiệu rẻ, đặt tiêu đề, tìm toàn văn, tác vụ theo lịch chạy im lặng |
| OpenClaw | <https://github.com/openclaw/openclaw> | MIT | Phát hiện chữ stream bị lặp, sửa transcript, danh sách skill vừa ngân sách |
| oh-my-pi, pi-mono | can1357, badlogic — <https://github.com/can1357/oh-my-pi> · <https://github.com/earendil-works/pi> | MIT | Báo luật khi đụng tới file của nó, che bí mật |
| OpenHands, gptme, mini-swe-agent, trae-agent, plandex | <https://github.com/OpenHands> · <https://github.com/gptme/gptme> · <https://github.com/SWE-agent/mini-swe-agent> · <https://github.com/bytedance/trae-agent> · <https://github.com/plandex-ai/plandex> | MIT | Phát hiện kẹt, điều kiện dừng, kiểm tra sau khi sửa |
| superpowers | obra — <https://github.com/obra/superpowers> | MIT | Bố cục một lần review và một lần debug (skill có sẵn) |
| Aider | Paul Gauthier — <https://github.com/Aider-AI/aider> · <https://aider.chat> | Apache-2.0 | Báo lỗi ngay sau khi sửa, chỉ lỗi mới |

Claude Code, Copilot CLI, Cursor, Amp, Droid, Warp chỉ được tham khảo qua tài liệu công khai.

Để nhập hội thoại (`coding/foreign/`), PUNI đọc định dạng lưu trữ của Claude Code, Codex, MiniMax Agent, Aizen, pi, Qoder, OpenCode, Kilo, Grok CLI, WorkBuddy/CodeBuddy, Qwen Code, Gemini CLI và Antigravity từ chính các tệp chúng ghi trên máy người dùng và tài liệu công khai (pi: `docs/session-format.md` trong gói npm). Chỉ đọc, không chép mã. Tên các sản phẩm là nhãn hiệu của chủ sở hữu. Crush (FSL) và phần `engine/`, `proxy/` của rtk (BUSL) có được xem qua nhưng không lấy gì.

Ngày 18/12/2026, khung chat và chuyển động được làm lại sau khi đọc mã hoặc ghi chú thiết kế của:

| Dự án | Trang web | Ý tưởng PUNI dùng |
|---|---|---|
| AffectUI (flohoeller, MIT) | <https://www.affectui.com> · <https://github.com/flohoeller/affectui> | Mỗi vùng chỉ một chuyển động, nhóm bước tool nói việc đã làm, thời gian gập/mở |
| Motion, anime.js, ola, shifty | <https://github.com/motiondivision/motion> · <https://github.com/juliangarnier/anime> · <https://github.com/franciscop/ola> · <https://github.com/jeremyckahn/shifty> | Đường cong ease-out, giảm chuyển động nhưng giữ đổi màu |
| assistant-ui, Vercel AI SDK, streamdown | <https://github.com/assistant-ui/assistant-ui> · <https://github.com/vercel/ai> · <https://github.com/vercel/streamdown> | Chữ stream đều tốc độ, giữ lại markdown viết dở (`md_tail.rs`) |
| OpenCode, Cherry Studio, Cline, Jan, Chatbox, LibreChat | <https://opencode.ai> · <https://github.com/CherryHQ/cherry-studio> · <https://github.com/janhq/jan> · <https://github.com/chatboxai/chatbox> · <https://github.com/LibreChat-AI/LibreChat> | Hiệu ứng ánh sáng chạy đều, không báo chờ dưới nửa giây, diff vẽ như review |
| use-stick-to-bottom, LobeHub | <https://github.com/stackblitz-labs/use-stick-to-bottom> · <https://github.com/lobehub/lobehub> | Bám cuối hội thoại cho tới khi người dùng cuộn lên, nút "xuống mới nhất" có số đếm |
| ZCode (ghi chú thiết kế), Zed, goose | <https://github.com/zai-org> · <https://github.com/zed-industries/zed> · <https://github.com/aaif-goose/goose> | Nhóm bước kể bước đang chạy rồi tóm tắt theo loại, trạng thái nằm trên icon của bước |
| Emil Kowalski, Rauno Freiberg, Vercel Web Interface Guidelines, Apple HIG, Material 3, Fluent | <https://emilkowal.ski> · <https://rauno.me> · <https://vercel.com/design/guidelines> | Thời lượng theo tần suất dùng, không animate khi bấm phím, góc bo đồng tâm, bóng nhiều lớp, độ tương phản |

Cũng ngày 18/12/2026, trang **Quy tắc** (Cài đặt → Quy tắc, `rules.rs`) được làm theo cách các hãng và nghiên cứu dưới đây ép model theo chính sách. Chỉ lấy ý tưởng, không gọi dịch vụ nào của họ. (Bảng ghi lại nguồn của bản đầu tiên: từ 22/12/2026 không còn lượt gọi model riêng nào để kiểm tra câu trả lời hay hành động, xem bảng cuối mục này.)

| Nguồn | Trang web | Ý tưởng PUNI dùng |
|---|---|---|
| OpenAI Model Spec, "The Instruction Hierarchy", hướng dẫn prompt GPT-4.1/GPT-5 | <https://model-spec.openai.com> · <https://arxiv.org/abs/2404.13208> | Quy tắc nằm trong lời nhắc hệ thống, nói rõ thứ tự ưu tiên, nhắc lại ở cuối |
| Anthropic (hướng dẫn prompt, Claude Code, Constitutional Classifiers) | <https://www.anthropic.com/research/next-generation-constitutional-classifiers> | Lời nhắc cạnh mỗi tin nhắn, chấm câu trả lời cùng với câu hỏi |
| AWS Bedrock Guardrails (Automated Reasoning checks) | <https://docs.aws.amazon.com/bedrock/latest/userguide/guardrails.html> | Lọc cụm từ cấm không cần model; chỉ ra quy tắc bị vi phạm để viết lại vài vòng |
| NVIDIA NeMo Guardrails, Guardrails AI | <https://github.com/NVIDIA/NeMo-Guardrails> · <https://github.com/guardrails-ai/guardrails> | Một lượt gọi riêng kiểm tra câu trả lời trước khi hiện; viết lại, rồi cảnh báo hoặc từ chối |
| Claude Code, OpenAI Codex, Cursor, Windsurf, Kiro, Gemini CLI; báo cáo "Rules File Backdoor" của Pillar Security | <https://code.claude.com/docs/en/hooks> · <https://developers.openai.com/codex/rules> · <https://geminicli.com/docs/hooks/reference/> | Quy tắc trong tệp RULES.md, mỗi tiêu đề một quy tắc; tệp của dự án chỉ có hiệu lực khi được duyệt; bỏ ký tự ẩn; chặn lệnh, đường dẫn và cụm từ cấm bằng mã trước khi chạy |
| Anthropic (tool search, deferred tools), OpenAI `tool_search`, Cursor | <https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-search-tool> · <https://cursor.com/blog/dynamic-context-discovery> | Hoãn công cụ ít dùng sau `tool_search` để mỗi yêu cầu nhẹ hơn |
| Lost in the Middle, IFScale, RuLES, IFEval, nghiên cứu về tự sửa lỗi | <https://arxiv.org/abs/2307.03172> · <https://arxiv.org/abs/2507.11538> · <https://arxiv.org/abs/2311.04235> | Nhắc lại để model không trôi, quy tắc ngắn và kiểm tra được, phản hồi từ bên ngoài |

Ngày 20/12/2026, bộ nhớ dài hạn 3 tầng và cơ chế tối ưu token (`memory.rs`, `memory/vault.rs`, `memory/learn.rs`) được thiết kế dựa trên ý tưởng từ các dự án mã nguồn mở dưới đây. Chỉ tham khảo ý tưởng, không chép mã và không gọi dịch vụ nào của họ:

| Nguồn | Trang web | Ý tưởng PUNI dùng |
|---|---|---|
| Letta / MemGPT (Apache-2.0) | <https://github.com/letta-ai/letta> | Phân tầng Core (`USER.md` / `MEMORY.md`) và Archival (`vault.sqlite3`) |
| Zep / Graphiti (Apache-2.0) | <https://github.com/getzep/graphiti> | Hiệu lực song thời gian (`valid_from`, `valid_until`, `superseded_by`) để lưu lịch sử không ghi đè mất dữ liệu cũ |
| Mem0 (Apache-2.0) | <https://github.com/mem0ai/mem0> | Khử trùng lặp và cập nhật bộ nhớ có cấu trúc |
| SimpleMem (MIT) | <https://github.com/aiming-lab/SimpleMem> | Nén ngữ nghĩa gọn nhẹ và truy xuất tốn ít token |
| OpenViking (AGPL-3.0), MemPalace (MIT), SQLite FTS5/BM25 và mẫu prompt caching | <https://github.com/volcengine/OpenViking> · <https://github.com/MemPalace/mempalace> | Đánh chỉ mục cục bộ không tốn chi phí API embedding, truy xuất theo tầng và chèn gợi nhớ không phá prompt cache |

Cũng ngày 20/12/2026, cơ chế áp dụng quy tắc `RULES.md` được nâng cấp lên harness 6 lớp dựa trên các mẫu thiết kế công khai dưới đây (chỉ tham khảo ý tưởng, không chép mã và không gọi dịch vụ nào của họ; khung `<system-reminder>` và bước kiểm tra ngữ nghĩa bằng model đã bỏ từ 22/12/2026):

| Nguồn | Ý tưởng PUNI dùng |
|---|---|
| Claude Code | Khung `<system-reminder>` để neo lại quy tắc động và chèn lại sau khi nén ngữ cảnh |
| OpenAI Codex | Thứ bậc ưu tiên chỉ thị 5 mức (Instruction Hierarchy): quy tắc chủ máy > quy tắc dự án đã duyệt > yêu cầu người dùng > hướng dẫn dự án/skill > dữ liệu công cụ/bên ngoài |
| Cursor | Quy tắc phạm vi theo đường dẫn kiểu `.mdc` (`Đường dẫn:` / `Paths:`) chỉ kích hoạt khi chạm tệp khớp mẫu |
| WorkBuddy / ZCode | Khung bao harness tách biệt nhắc lại quy tắc và trích dẫn quy tắc vi phạm khỏi lịch sử hội thoại |
| Guardrails AI, NVIDIA NeMo Guardrails | Bộ kiểm tra đầu ra tất định không tốn lượt LLM (`Bắt buộc:`, `Định dạng:`) chạy trước bước kiểm tra ngữ nghĩa |
| **PUNI Crew** (`y5ez3g/facadecode`, MIT; `talmetis-labs/aizen`, Apache-2.0) | <https://github.com/y5ez3g/facadecode> · <https://github.com/talmetis-labs/aizen> — Bộ chạy PTY (`v0.1.1`, tải riêng hoặc đặt trong `crew-runtime/`, không kèm trong repo) và tích hợp hạng nhất Aizen CLI cho **PUNI Crew** (`crew`, `/crew`, Đội hình 1 chạm, Hội đồng Arena, màn hình trực tiếp & mạng SSH) |

Ngày 22/12/2026, phần gọi công cụ, chạy lệnh, vòng lặp lập trình và cách ép `RULES.md` được làm lại sau khi đọc mã nguồn hoặc tài liệu của các agent dưới đây. Chỉ lấy ý tưởng, không chép mã:

| Nguồn | Trang web | Ý tưởng PUNI dùng |
|---|---|---|
| DeepSeek Harness (MIT), tài liệu API và thẻ model DeepSeek V4.1 | <https://github.com/deepseek-ai/deepseek-harness> · <https://api-docs.deepseek.com/guides/thinking_mode> · <https://api-docs.deepseek.com/guides/kv_cache> | Quy tắc tuyệt đối là mã chạy trước công cụ, không phải model tự chấm; ít công cụ nhưng rõ; gửi lại phần suy luận của lượt trước; giữ nguyên phần đầu yêu cầu để dùng lại bộ nhớ đệm |
| Claude Code (tài liệu hooks, quyền, trí nhớ) | <https://code.claude.com/docs/en/hooks> · <https://code.claude.com/docs/en/memory> | Phân biệt điều được ép bằng mã và điều chỉ nhắc model |
| OpenAI Codex, Gemini CLI, Qwen Code, Cline (Apache-2.0) | <https://github.com/openai/codex> · <https://github.com/google-gemini/gemini-cli> · <https://github.com/QwenLM/qwen-code> · <https://github.com/cline/cline> | Đọc lệnh như shell sẽ chạy, nhận tham số của CLI khác, báo phần nào của bản vá đã ghi |
| pi, OpenCode, mini-SWE-agent (MIT), Kimi CLI (Apache-2.0) | <https://github.com/earendil-works/pi> · <https://github.com/anomalyco/opencode> · <https://github.com/SWE-agent/mini-swe-agent> · <https://github.com/MoonshotAI/kimi-cli> | Git Bash làm shell mặc định trên Windows, lệnh dài đi qua tệp, `GIT_EDITOR` khi không có người |
| ContextCov, IFScale và các nghiên cứu về tệp quy tắc cho agent | <https://arxiv.org/html/2603.00822v2> · <https://arxiv.org/abs/2507.11538> | Đổi câu trong tệp quy tắc thành phép kiểm tra bằng mã |

### 4. Tài nguyên và công cụ

| Thứ | Của ai / trang web | Ghi chú |
|---|---|---|
| Hình linh vật cáo | CTY GILOTEX VN | Vẽ bằng Nano Banana (Google) trên Google Flow, qua công cụ **gflow-cli** của ffroliva (<https://github.com/ffroliva/gflow-cli> · <https://ffroliva.github.io/gflow-cli/>, MIT); tách lớp và đóng gói bằng `scripts/mascot/` |
| Earshot (phát hiện giọng nói) | pykeio — <https://github.com/pykeio/earshot> | MIT OR Apache-2.0, dùng qua crates.io |
| Tên múi giờ của Windows | Unicode CLDR — <https://github.com/unicode-org/cldr> | Bảng đối chiếu với múi giờ quốc tế trong `island-daozai/src/mail.rs` theo `windowsZones` công khai (Unicode License v3); PUNI tự viết lại, không chép tệp |
| Font chữ | Microsoft (Segoe UI, Cascadia Mono), Google Fonts (DM Sans) | Lấy từ Windows lúc chạy, không kèm trong repo |
| App điện thoại PUNI Remote (APK ở trang phát hành) | CTY GILOTEX VN | Dùng AndroidX, Jetpack Compose, CameraX (Google), Kotlin, kotlinx.coroutines, kotlinx.serialization (JetBrains), OkHttp và Okio (Square — <https://github.com/square/okhttp>), ZXing core (<https://github.com/zxing/zxing>) theo Apache-2.0 (toàn văn ở `THIRD_PARTY_LICENSES/aizen-Apache-2.0.txt`); trong CameraX có libyuv (BSD 3-Clause, `THIRD_PARTY_LICENSES/libyuv-BSD-3-Clause.txt`), trong OkHttp có dữ liệu Public Suffix List (<https://publicsuffix.org/list/>, MPL 2.0); font icon Phosphor (MIT) |
| Windows API | Microsoft | SAPI (nhận "Hey PUNI" khi chưa dạy giọng), GDI+ (đọc ảnh), waveIn/waveOut, DirectComposition, Job Object |
| Inno Setup | Jordan Russell, Martijn Laan — <https://jrsoftware.org/isinfo.php> | Dùng để làm bộ cài `PUNI-Setup-*.exe` (Inno Setup License); bản dịch tiếng Việt các màn hình cài đặt do CTY GILOTEX VN viết (`installer/Vietnamese.isl`) |

### 5. Dịch vụ và công cụ bên ngoài PUNI kết nối tới (không có mã của họ trong repo)

- **ElevenLabs** (<https://elevenlabs.io>): đọc câu trả lời và chép lời nói (Scribe).
- **Nhà cung cấp model**: OpenAI, Anthropic, Google, DeepSeek, OpenRouter, Groq, Mistral, xAI, Moonshot, Zhipu, Qwen, Ollama, LM Studio, vLLM… (bảng đầy đủ ở `crates/punibot-core/src/registry.rs`).
- **Gemini** trên web (<https://gemini.google.com>) bằng cookie của người dùng.
- **CLI lập trình** do người dùng tự cài, PUNI chỉ gọi: Claude Code (Anthropic), Codex (OpenAI), Gemini CLI (Google), Qwen Code, OpenCode, GitHub Copilot CLI, Cursor, aizen, Antigravity, Kiro, Kimi, Droid.
- **signal-cli** (AsamK — <https://github.com/AsamK/signal-cli>, GPL-3.0) chạy như tiến trình riêng cho kênh Signal; **NapCat / OneBot v11** cho QQ.
- **Máy chủ MCP** trong danh mục cài nhanh (`assets/mcp_presets.json`): mỗi mục trỏ về repo của chính tác giả.

### 6. Thư viện Rust dùng trực tiếp (crates.io)

Các crate dưới đây được tải qua Cargo, không chép vào repo; phiên bản chính xác nằm trong `Cargo.lock`.

| Crate | Phiên bản | Giấy phép | Trang |
|---|---|---|---|
| `ab_glyph` | 0.2.32 | Apache-2.0 | <https://github.com/alexheretic/ab-glyph> |
| `aes` | 0.8.4 | MIT OR Apache-2.0 | <https://github.com/RustCrypto/block-ciphers> |
| `async-trait` | 0.1.92 | MIT OR Apache-2.0 | <https://github.com/dtolnay/async-trait> |
| `base64` | 0.22.1 | MIT OR Apache-2.0 | <https://github.com/marshallpierce/rust-base64> |
| `bytemuck` | 1.25.2 | Zlib OR Apache-2.0 OR MIT | <https://github.com/Lokathor/bytemuck> |
| `chrono` | 0.4.45 | MIT OR Apache-2.0 | <https://github.com/chronotope/chrono> |
| `chrono-tz` | 0.10.4 | MIT OR Apache-2.0 | <https://github.com/chronotope/chrono-tz> |
| `clipboard-win` | 5.4.3 | BSL-1.0 | <https://github.com/DoumanAsh/clipboard-win> |
| `cron` | 0.15.0 | MIT OR Apache-2.0 | <https://github.com/zslayton/cron> |
| `digest_auth` | 0.3.1 | MIT | <https://git.ondrovo.com/packages/digest_auth_rs> |
| `dirs` | 5.0.1 | MIT OR Apache-2.0 | <https://github.com/soc/dirs-rs> |
| `earshot` | 2.0.0 | MIT OR Apache-2.0 | <https://github.com/pykeio/earshot> |
| `eframe` | 0.38.0 và 0.31.1 | MIT OR Apache-2.0 | <https://github.com/emilk/egui/tree/main/crates/eframe> |
| `egui-wgpu` | 0.31.1 | MIT OR Apache-2.0 | <https://github.com/emilk/egui/tree/master/crates/egui-wgpu> |
| `egui_commonmark` | 0.27.0 | MIT OR Apache-2.0 | <https://github.com/lampsitter/egui_commonmark> |
| `egui_extras` | 0.31.1 | MIT OR Apache-2.0 | <https://github.com/emilk/egui> |
| `flate2` | 1.1.11 | MIT OR Apache-2.0 | <https://github.com/rust-lang/flate2-rs> |
| `futures-util` | 0.3.34 | MIT OR Apache-2.0 | <https://github.com/rust-lang/futures-rs> |
| `iana-time-zone` | 0.1.65 | MIT OR Apache-2.0 | <https://github.com/strawlab/iana-time-zone> |
| `image` | 0.25.10 | MIT OR Apache-2.0 | <https://github.com/image-rs/image> |
| `imap` | 2.4.1 | Apache-2.0/MIT | <https://github.com/jonhoo/rust-imap> |
| `imap-proto` | 0.10.2 | MIT/Apache-2.0 | <https://github.com/djc/tokio-imap> |
| `keyring` | 3.6.3 | MIT OR Apache-2.0 | <https://github.com/hwchen/keyring-rs> |
| `libsqlite3-sys` | 0.30.1 | MIT | <https://github.com/rusqlite/rusqlite> |
| `log` | 0.4.35 | MIT OR Apache-2.0 | <https://github.com/rust-lang/log> |
| `lopdf` | 0.47.0 | MIT | <https://github.com/J-F-Liu/lopdf> |
| `mailparse` | 0.18.0 | 0BSD | <https://github.com/staktrace/mailparse> |
| `memmap2` | 0.9.12 | MIT OR Apache-2.0 | <https://github.com/RazrFalcon/memmap2-rs> |
| `minijinja` | 2.24.0 | Apache-2.0 | <https://github.com/mitsuhiko/minijinja> |
| `native-tls` | 0.2.18 | MIT OR Apache-2.0 | <https://github.com/rust-native-tls/rust-native-tls> |
| `pollster` | 0.4.0 | Apache-2.0/MIT | <https://github.com/zesterer/pollster> |
| `qrcode` | 0.14.1 | MIT OR Apache-2.0 | <https://github.com/kennytm/qrcode-rust> |
| `quick-xml` | 0.37.5 | MIT | <https://github.com/tafia/quick-xml> |
| `raw-window-handle` | 0.6.2 | MIT OR Apache-2.0 OR Zlib | <https://github.com/rust-windowing/raw-window-handle> |
| `rcgen` | 0.13.2 | MIT OR Apache-2.0 | <https://github.com/rustls/rcgen> |
| `regex` | 1.13.2 | MIT OR Apache-2.0 | <https://github.com/rust-lang/regex> |
| `reqwest` | 0.12.28 | MIT OR Apache-2.0 | <https://github.com/seanmonstar/reqwest> |
| `rfd` | 0.18.0 | MIT | <https://github.com/PolyMeilex/rfd> |
| `ring` | 0.17.14 | Apache-2.0 AND ISC | <https://github.com/briansmith/ring> |
| `roxmltree` | 0.19.0 | MIT OR Apache-2.0 | <https://github.com/RazrFalcon/roxmltree> |
| `rquickjs` | 0.8.1 | MIT | <https://github.com/DelSkayn/rquickjs> |
| `rrule` | 0.14.0 | MIT OR Apache-2.0 | <https://github.com/fmeringdal/rust-rrule> |
| `rusqlite` | 0.32.1 | MIT | <https://github.com/rusqlite/rusqlite> |
| `rust-embed` | 8.14.0 | MIT | <https://pyrossh.dev/repos/rust-embed> |
| `rustls-pki-types` | 1.16.0 | MIT OR Apache-2.0 | <https://github.com/rustls/pki-types> |
| `serde` | 1.0.229 | MIT OR Apache-2.0 | <https://github.com/serde-rs/serde> |
| `serde_json` | 1.0.154 | MIT OR Apache-2.0 | <https://github.com/serde-rs/json> |
| `svgtypes` | 0.13.0 | MIT/Apache-2.0 | <https://github.com/RazrFalcon/svgtypes> |
| `tokio` | 1.54.1 | MIT | <https://github.com/tokio-rs/tokio> |
| `tokio-rustls` | 0.26.6 | MIT OR Apache-2.0 | <https://github.com/rustls/tokio-rustls> |
| `tokio-tungstenite` | 0.29.0 | MIT | <https://github.com/snapview/tokio-tungstenite> |
| `tray-icon` | 0.27.0 | MIT OR Apache-2.0 | <https://github.com/tauri-apps/tray-icon> |
| `tungstenite` | 0.28.0 | MIT OR Apache-2.0 | <https://github.com/snapview/tungstenite-rs> |
| `unicode-normalization` | 0.1.26 | (MIT OR Apache-2.0) AND Unicode-3.0 | <https://github.com/unicode-rs/unicode-normalization> |
| `ureq` | 2.12.1 | MIT OR Apache-2.0 | <https://github.com/algesten/ureq> |
| `url` | 2.5.9 | MIT OR Apache-2.0 | <https://github.com/servo/rust-url> |
| `urlencoding` | 2.1.3 | MIT | <https://github.com/kornelski/rust_urlencoding> |
| `uuid` | 1.29.3 | Apache-2.0 OR MIT | <https://github.com/uuid-rs/uuid> |
| `walkdir` | 2.5.1 | Unlicense/MIT | <https://github.com/BurntSushi/walkdir> |
| `wasmi` | 0.46.0 | MIT OR Apache-2.0 | <https://github.com/wasmi-labs/wasmi> |
| `webpki-roots` | 1.0.12 | CDLA-Permissive-2.0 | <https://github.com/rustls/webpki-roots> |
| `wgpu` | 24.0.5 | MIT OR Apache-2.0 | <https://github.com/gfx-rs/wgpu> |
| `windows` | 0.58.0 | MIT OR Apache-2.0 | <https://github.com/microsoft/windows-rs> |
| `windows-sys` | 0.61.2 | MIT OR Apache-2.0 | <https://github.com/microsoft/windows-rs> |
| `winresource` | 0.1.34 | MIT | <https://github.com/BenjaminRi/winresource> |
| `zip` | 2.6.1 và 9.9.0 | MIT | <https://github.com/zip-rs/zip2> |
| `zstd` | 0.13.6 | BSD-3-Clause | <https://github.com/gyscos/zstd-rs> |

---

## Giấy phép

- Phần mã riêng của PUNI: © 2026 CTY GILOTEX VN — <https://gilotex.pro.vn/>.
- Mọi phần của bên thứ ba giữ giấy phép gốc của họ: xem [`NOTICE.md`](NOTICE.md), [`THIRD_PARTY_LICENSES/`](THIRD_PARTY_LICENSES), [`island-daozai/LICENSE`](island-daozai/LICENSE), [`island-daozai/THIRD_PARTY_NOTICES.txt`](island-daozai/THIRD_PARTY_NOTICES.txt) và các file `LICENSE*` trong `vendor/`, `island-daozai/vendor/`, `assets/fonts/`.
- Tên và logo của các sản phẩm được nhắc tới thuộc về chủ sở hữu của chúng.

**CTY GILOTEX VN** · <https://gilotex.pro.vn/>
