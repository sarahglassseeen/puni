//! Scan-to-create sign-in (nanobot's `qr_register`): the Feishu/Lark
//! accounts service registers a new "PersonalAgent" bot app when the user
//! scans a QR code with the mobile app, then hands out its App ID and App
//! Secret (a device-code flow). Hidden setting (for tests): `accountsBase`.

use std::time::Duration;

use punibot_core::channels::{ChannelContext, Login, LoginStep};
use serde_json::{json, Map, Value};

const FEISHU_ACCOUNTS: &str = "https://accounts.feishu.cn";
const LARK_ACCOUNTS: &str = "https://accounts.larksuite.com";
const REGISTRATION_PATH: &str = "/oauth/v1/app/registration";

fn accounts_base(ctx: &ChannelContext, domain: &str) -> String {
    let fixed = ctx.str("accountsBase");
    let base = if !fixed.is_empty() {
        fixed
    } else if domain == "lark" {
        LARK_ACCOUNTS.into()
    } else {
        FEISHU_ACCOUNTS.into()
    };
    base.trim_end_matches('/').to_string()
}

/// POST form fields; the answer is JSON even on HTTP errors (a pending
/// poll is a 400).
async fn post(ctx: &ChannelContext, base: &str, fields: &[(&str, &str)]) -> Result<Value, String> {
    let resp = ctx.http.post(format!("{base}{REGISTRATION_PATH}")).form(fields).timeout(Duration::from_secs(10)).send().await.map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    resp.json::<Value>().await.map_err(|_| format!("HTTP {status}"))
}

/// PersonalAgent codes use `/page/cli`: rewrite the known landing page only.
pub(crate) fn cli_url(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut u) if u.scheme() == "https" && matches!(u.host_str(), Some("open.feishu.cn" | "open.larksuite.com")) && u.path() == "/page/launcher" => {
            u.set_path("/page/cli");
            u.to_string()
        }
        _ => url.to_string(),
    }
}

pub(crate) async fn login(ctx: &ChannelContext, login: Login) -> Result<Map<String, Value>, String> {
    let mut domain = if ctx.str("domain").eq_ignore_ascii_case("lark") { "lark".to_string() } else { "feishu".to_string() };
    login.show(LoginStep::Working("Preparing Feishu/Lark sign-in…".into()));
    let base = accounts_base(ctx, &domain);
    let unreachable = |e: String| format!("Unable to start Feishu/Lark sign-in: {e}");

    let init = post(ctx, &base, &[("action", "init")]).await.map_err(unreachable)?;
    let methods = init.get("supported_auth_methods").and_then(Value::as_array).cloned().unwrap_or_default();
    if !methods.iter().any(|m| m == "client_secret") {
        return Err(format!("Feishu/Lark registration does not support client_secret sign-in (supported: {})", Value::Array(methods)));
    }
    let begin = post(ctx, &base, &[("action", "begin"), ("archetype", "PersonalAgent"), ("auth_method", "client_secret"), ("request_user_info", "open_id")])
        .await
        .map_err(unreachable)?;
    let device_code = begin.get("device_code").and_then(Value::as_str).filter(|c| !c.is_empty()).ok_or("Feishu/Lark registration did not return a device code")?;
    let qr = begin.get("verification_uri_complete").and_then(Value::as_str).filter(|c| !c.is_empty()).ok_or("Feishu/Lark registration did not return a sign-in link")?;
    let interval = begin.get("interval").and_then(Value::as_u64).unwrap_or(5).clamp(1, 60);
    let expire = begin.get("expires_in").or_else(|| begin.get("expire_in")).and_then(Value::as_u64).unwrap_or(600);
    login.show(LoginStep::Qr {
        data: cli_url(qr),
        hint: "Scan with the Feishu or Lark app and approve: a new bot app is created and its credentials are saved here.".into(),
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(expire);
    while tokio::time::Instant::now() < deadline {
        if login.is_cancelled() {
            return Err("Cancelled.".into());
        }
        if let Ok(res) = post(ctx, &accounts_base(ctx, &domain), &[("action", "poll"), ("device_code", device_code), ("tp", "ob_app")]).await {
            if res.pointer("/user_info/tenant_brand").and_then(Value::as_str) == Some("lark") {
                domain = "lark".into();
            }
            let s = |k: &str| res.get(k).and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string);
            if let (Some(app_id), Some(secret)) = (s("client_id"), s("client_secret")) {
                return Ok(finish(ctx, &login, app_id, secret, &domain));
            }
            if let Some(err @ ("access_denied" | "expired_token")) = res.get("error").and_then(Value::as_str) {
                return Err(format!("Authorization was cancelled or expired ({err})."));
            }
        }
        if !login.sleep(Duration::from_secs(interval)).await {
            return Err("Cancelled.".into());
        }
    }
    Err("Authorization timed out.".into())
}

/// The settings to save. A different app than before starts with no
/// approved users (nanobot's identity boundary).
fn finish(ctx: &ChannelContext, login: &Login, app_id: String, secret: String, domain: &str) -> Map<String, Value> {
    let old_app = ctx.str("appId");
    let old_domain = if ctx.str("domain").eq_ignore_ascii_case("lark") { "lark" } else { "feishu" };
    let mut out = Map::new();
    if !old_app.is_empty() && (old_app != app_id || old_domain != domain) {
        out.insert("allowFrom".into(), json!([]));
        for (ch, sender) in punibot_core::pairing::approved_list() {
            if ch == ctx.name {
                punibot_core::pairing::revoke(&ch, &sender);
            }
        }
    }
    login.show(LoginStep::Done(format!("Feishu/Lark bot created (App ID {app_id}, {domain}).")));
    out.insert("appId".into(), json!(app_id));
    out.insert("appSecret".into(), json!(secret));
    out.insert("domain".into(), json!(domain));
    out.insert("enabled".into(), json!(true));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launcher_links_become_cli_links() {
        assert_eq!(cli_url("https://open.feishu.cn/page/launcher?user_code=AB-CD#x"), "https://open.feishu.cn/page/cli?user_code=AB-CD#x");
        assert_eq!(cli_url("https://open.larksuite.com/page/launcher?a=1"), "https://open.larksuite.com/page/cli?a=1");
        assert_eq!(cli_url("https://evil.example/page/launcher?a=1"), "https://evil.example/page/launcher?a=1");
        assert_eq!(cli_url("https://open.feishu.cn/page/other"), "https://open.feishu.cn/page/other");
    }
}
