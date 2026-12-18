//! Interactive sign-in for channels that need one (QR scan, OAuth, a code
//! sent to the phone). The driver's [`super::ChannelFactory::login`] runs
//! the flow and reports each step through a [`Login`]; Settings shows the
//! step (QR code, link, code prompt) and can answer or cancel. On success
//! the returned settings are merged into `channels.<name>`, saved, and the
//! channel is restarted.

use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::*;

#[derive(Debug, Clone, PartialEq)]
pub enum LoginStep {
    /// Something is happening ("Waiting for the scan…").
    Working(String),
    /// Show `data` as a QR code, with a line of explanation.
    Qr { data: String, hint: String },
    /// Open this link in the browser.
    OpenUrl { url: String, hint: String },
    /// Ask the user to type a code (verification code, pairing code).
    AskCode(String),
    Done(String),
    Failed(String),
}

/// The handle a driver uses during [`super::ChannelFactory::login`].
#[derive(Clone)]
pub struct Login {
    step: Arc<Mutex<LoginStep>>,
    input: Arc<Mutex<Option<String>>>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

impl Default for Login {
    fn default() -> Self {
        Self {
            step: Arc::new(Mutex::new(LoginStep::Working("Starting…".into()))),
            input: Arc::default(),
            cancelled: Arc::default(),
        }
    }
}

impl Login {
    /// Show a step to the user.
    pub fn show(&self, step: LoginStep) {
        *self.step.lock().unwrap() = step;
    }

    pub fn step(&self) -> LoginStep {
        self.step.lock().unwrap().clone()
    }

    /// The user closed the dialog: stop as soon as possible.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Show `prompt` and wait for the user's answer (`None` when cancelled
    /// or after `timeout`).
    pub async fn ask(&self, prompt: &str, timeout: Duration) -> Option<String> {
        self.input.lock().unwrap().take();
        self.show(LoginStep::AskCode(prompt.to_string()));
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            if self.is_cancelled() {
                return None;
            }
            if let Some(v) = self.input.lock().unwrap().take() {
                self.show(LoginStep::Working("Checking…".into()));
                return Some(v);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        None
    }

    /// Sleep that ends early when cancelled. Returns false when cancelled.
    pub async fn sleep(&self, d: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + d;
        while tokio::time::Instant::now() < deadline {
            if self.is_cancelled() {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(200).min(d)).await;
        }
        !self.is_cancelled()
    }
}

/// Running sign-ins, one per channel.
#[derive(Default)]
pub(crate) struct Logins(Mutex<HashMap<String, Login>>);

impl ChannelManager {
    /// Start the interactive sign-in of a channel with these settings.
    pub fn start_login(&self, state: &Arc<AppState>, name: &str, section: Map<String, Value>) -> Result<(), String> {
        let factory = driver(name).ok_or_else(|| format!("punibot cannot run the '{name}' channel yet"))?;
        if !factory.supports_login() {
            return Err("This channel has no interactive sign-in.".into());
        }
        let login = Login::default();
        if let Some(old) = self.logins.0.lock().unwrap().insert(name.to_string(), login.clone()) {
            old.cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let (st, n) = (state.clone(), name.to_string());
        tokio::spawn(async move {
            let cfg = st.config.read().await.clone();
            let ctx = ChannelContext::new(st.clone(), &n, section.clone(), &cfg);
            let result = factory.login(&ctx, login.clone()).await;
            if login.is_cancelled() {
                return;
            }
            match result {
                Ok(fields) => {
                    let saved = {
                        let mut c = st.config.write().await;
                        let mut sec = c.channels.get(&n).and_then(Value::as_object).cloned().unwrap_or(section);
                        for (k, v) in fields {
                            settings::set_field(&mut sec, &k, Some(v));
                        }
                        c.channels.insert(n.clone(), Value::Object(sec));
                        crate::config::save_config(&c).map(|_| c.clone()).map_err(|e| e.to_string())
                    };
                    match saved {
                        Ok(cfg) => {
                            if !matches!(login.step(), LoginStep::Done(_)) {
                                login.show(LoginStep::Done("Signed in.".into()));
                            }
                            st.channels.sync_channel(&st, &cfg, &n).await;
                        }
                        Err(e) => login.show(LoginStep::Failed(e)),
                    }
                }
                Err(e) => login.show(LoginStep::Failed(e)),
            }
            st.broadcast_all(&json!({ "event": "channels_changed" })).await;
        });
        Ok(())
    }

    /// The current step of a channel's sign-in, if one was started.
    pub fn login_step(&self, name: &str) -> Option<LoginStep> {
        self.logins.0.lock().unwrap().get(name).map(Login::step)
    }

    /// Answer an [`LoginStep::AskCode`] prompt.
    pub fn login_answer(&self, name: &str, text: &str) {
        if let Some(l) = self.logins.0.lock().unwrap().get(name) {
            *l.input.lock().unwrap() = Some(text.trim().to_string());
        }
    }

    /// Cancel and forget a channel's sign-in.
    pub fn login_cancel(&self, name: &str) {
        if let Some(l) = self.logins.0.lock().unwrap().remove(name) {
            l.cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
}
