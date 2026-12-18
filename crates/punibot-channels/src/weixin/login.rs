//! WeChat QR sign-in (nanobot's `connect.py` + `_qr_login`): get a QR code
//! from `get_bot_qrcode`, show it, poll `get_qrcode_status` until the scan
//! is confirmed. Handles the host redirect after the scan, the verification
//! number WeChat may ask for, and refreshing an expired or blocked QR code
//! (at most 3 times). The token is saved to `account.json` and returned for
//! the config.

use super::*;
use punibot_core::channels::LoginStep;

const MAX_QR_REFRESH: u32 = 3;
const LOGIN_DEADLINE: Duration = Duration::from_secs(600);
const QR_POLL_TIMEOUT: Duration = Duration::from_secs(60);
const CODE_WAIT: Duration = Duration::from_secs(300);
const SCAN_HINT: &str = "Scan with WeChat on your phone (Me → Scan), then confirm on the phone.";

/// Tokens we already have, so WeChat can recognise an existing binding.
fn local_tokens(ctx: &ChannelContext, acc: &Account) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in [ctx.str("token"), acc.token.trim().to_string()] {
        if !t.is_empty() && !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

async fn fetch_qr(ctx: &ChannelContext, s: &Settings, tokens: &[String]) -> Result<(String, String), String> {
    let call = |list: Vec<String>| {
        post(&ctx.http, &s.base_url, "ilink/bot/get_bot_qrcode?bot_type=3", json!({ "local_token_list": list }), "", &s.route_tag, API_TIMEOUT, false)
    };
    let mut data = call(tokens.to_vec()).await.map_err(|e| format!("Unable to start WeChat QR login: {e}"))?;
    let rejected = [int_field(&data, "ret"), int_field(&data, "errcode")].contains(&ERR_INVALID_ARGUMENT);
    if !tokens.is_empty() && rejected {
        // Saved credentials refused: ask again without them.
        data = call(Vec::new()).await.map_err(|e| format!("Unable to start WeChat QR login: {e}"))?;
    }
    check(&data).map_err(|e| format!("Unable to start WeChat QR login: {e}"))?;
    let id = str_field(&data, "qrcode").to_string();
    if id.is_empty() {
        return Err("WeChat returned no QR code.".into());
    }
    let img = str_field(&data, "qrcode_img_content");
    Ok((id.clone(), if img.is_empty() { id } else { img.to_string() }))
}

pub(super) async fn qr_login(ctx: &ChannelContext, login: &Login) -> Result<Map<String, Value>, String> {
    let s = Settings::from_ctx(ctx);
    let acc = load_account(&s.state_dir);
    let tokens = local_tokens(ctx, &acc);
    let cancelled = || Err::<Map<String, Value>, String>("WeChat login cancelled.".into());
    let deadline = Instant::now() + LOGIN_DEADLINE;

    let (mut qr_id, qr_url) = fetch_qr(ctx, &s, &tokens).await?;
    login.show(LoginStep::Qr { data: qr_url, hint: SCAN_HINT.into() });
    let mut poll_base = s.base_url.clone();
    let mut verify = String::new();
    let mut refreshes = 0u32;
    loop {
        if login.is_cancelled() {
            return cancelled();
        }
        if Instant::now() >= deadline {
            return Err("This WeChat login has expired. Start again.".into());
        }
        let mut url = format!("{}/ilink/bot/get_qrcode_status?qrcode={}", poll_base.trim_end_matches('/'), urlencoding::encode(&qr_id));
        if !verify.is_empty() {
            url.push_str(&format!("&verify_code={}", urlencoding::encode(&verify)));
        }
        let data = match get(&ctx.http, &url, &s.route_tag, QR_POLL_TIMEOUT).await {
            Ok(d) => d,
            Err(e) if e.retryable() => {
                if !login.sleep(Duration::from_secs(1)).await {
                    return cancelled();
                }
                continue;
            }
            Err(e) => return Err(format!("WeChat QR login failed: {e}")),
        };
        match str_field(&data, "status") {
            "confirmed" => {
                let token = str_field(&data, "bot_token").trim().to_string();
                if token.is_empty() {
                    return Err("WeChat confirmed the scan but returned no token.".into());
                }
                let base = str_field(&data, "baseurl").trim().trim_end_matches('/').to_string();
                let config_token = ctx.str("token");
                let replaced = if !config_token.is_empty() && config_token != token { crypto::sha256_hex(config_token.as_bytes()) } else { String::new() };
                let account = Account {
                    token: token.clone(),
                    base_url: if base.is_empty() { s.base_url.clone() } else { base.clone() },
                    replaced_config_token_sha256: replaced,
                    ..Default::default()
                };
                write_account(&s.state_dir, &account);
                let user = str_field(&data, "ilink_user_id");
                login.show(LoginStep::Done(if user.is_empty() { "WeChat is connected.".into() } else { format!("WeChat is connected ({user}).") }));
                let mut out = Map::new();
                out.insert("token".into(), json!(token));
                if !base.is_empty() {
                    out.insert("baseUrl".into(), json!(base));
                }
                return Ok(out);
            }
            "scaned" => login.show(LoginStep::Working("Scanned. Confirm the sign-in on your phone.".into())),
            "scaned_but_redirect" => {
                let host = str_field(&data, "redirect_host").trim();
                if !host.is_empty() {
                    poll_base = if host.starts_with("http://") || host.starts_with("https://") { host.to_string() } else { format!("https://{host}") };
                }
            }
            "need_verifycode" => {
                let prompt = if verify.is_empty() {
                    "Enter the number shown in WeChat to continue."
                } else {
                    "That verification code did not match. Enter the new number shown in WeChat."
                };
                match login.ask(prompt, CODE_WAIT).await {
                    Some(code) if !code.trim().is_empty() => verify = code.trim().to_string(),
                    _ => return cancelled(),
                }
                continue;
            }
            "verify_code_blocked" | "expired" => {
                let blocked = str_field(&data, "status") == "verify_code_blocked";
                let reason = if blocked { "Too many incorrect verification attempts. Try again later." } else { "This WeChat QR code expired. Start again." };
                refreshes += 1;
                if refreshes > MAX_QR_REFRESH {
                    return Err(reason.into());
                }
                let (id, img) = fetch_qr(ctx, &s, &tokens).await.map_err(|e| format!("Could not refresh the WeChat QR code: {e}"))?;
                qr_id = id;
                poll_base = s.base_url.clone();
                verify.clear();
                let hint = if blocked { "Verification was blocked. Scan the new QR code to try again." } else { "The QR code expired: scan the new one." };
                login.show(LoginStep::Qr { data: img, hint: hint.into() });
                continue;
            }
            "binded_redirect" => {
                // Already bound to this instance: keep the saved login.
                return match tokens.first() {
                    Some(t) => {
                        login.show(LoginStep::Done("WeChat is already connected.".into()));
                        let mut out = Map::new();
                        out.insert("token".into(), json!(t));
                        Ok(out)
                    }
                    None => Err("WeChat reports an existing binding, but no local credentials were found.".into()),
                };
            }
            _ => {}
        }
        if !login.sleep(Duration::from_secs(1)).await {
            return cancelled();
        }
    }
}
