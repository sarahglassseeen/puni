//! Chat channel drivers for punibot. Each platform is a module behind a
//! cargo feature; [`register_all`] makes the enabled ones available to
//! `punibot_core::channels` (call it before `Runtime::start`).
//!
//! The driver interface (`Channel`, `ChannelFactory`, `ChannelContext`,
//! `Inbound`, `Outbound`, `Target`) is in `punibot_core::channels`.

#[cfg(feature = "discord")]
pub mod discord;
#[cfg(feature = "email")]
pub mod email;
#[cfg(feature = "matrix")]
pub mod matrix;
#[cfg(feature = "mattermost")]
pub mod mattermost;
#[cfg(feature = "napcat")]
pub mod napcat;
#[cfg(feature = "signal")]
pub mod signal;
#[cfg(feature = "slack")]
pub mod slack;
#[cfg(feature = "telegram")]
pub mod telegram;

#[cfg(feature = "feishu")]
pub mod feishu;
#[cfg(feature = "dingtalk")]
pub mod dingtalk;
#[cfg(feature = "qq")]
pub mod qq;
#[cfg(feature = "wecom")]
pub mod wecom;
#[cfg(feature = "weixin")]
pub mod weixin;
#[cfg(feature = "mochat")]
pub mod mochat;
#[cfg(feature = "whatsapp_agent")]
pub mod whatsapp_agent;
#[cfg(feature = "whatsapp")]
pub mod whatsapp;
#[cfg(feature = "msteams")]
pub mod msteams;
#[cfg(feature = "linear")]
pub mod linear;
#[cfg(any(feature = "msteams", feature = "linear"))]
pub mod webhook;

pub mod util;
pub(crate) mod ws;

use punibot_core::channels::register_driver;
use std::sync::Arc;

/// Register every channel driver compiled into this build.
pub fn register_all() {
    #[cfg(feature = "telegram")]
    register_driver(Arc::new(telegram::Factory));
    #[cfg(feature = "discord")]
    register_driver(Arc::new(discord::Factory));
    #[cfg(feature = "slack")]
    register_driver(Arc::new(slack::Factory));
    #[cfg(feature = "email")]
    register_driver(Arc::new(email::Factory));
    #[cfg(feature = "mattermost")]
    register_driver(Arc::new(mattermost::Factory));
    #[cfg(feature = "matrix")]
    register_driver(Arc::new(matrix::Factory));
    #[cfg(feature = "signal")]
    register_driver(Arc::new(signal::Factory));
    #[cfg(feature = "napcat")]
    register_driver(Arc::new(napcat::Factory));
    #[cfg(feature = "feishu")]
    register_driver(Arc::new(feishu::Factory));
    #[cfg(feature = "dingtalk")]
    register_driver(Arc::new(dingtalk::Factory));
    #[cfg(feature = "qq")]
    register_driver(Arc::new(qq::Factory));
    #[cfg(feature = "wecom")]
    register_driver(Arc::new(wecom::Factory));
    #[cfg(feature = "weixin")]
    register_driver(Arc::new(weixin::Factory));
    #[cfg(feature = "mochat")]
    register_driver(Arc::new(mochat::Factory));
    #[cfg(feature = "whatsapp_agent")]
    register_driver(Arc::new(whatsapp_agent::Factory));
    #[cfg(feature = "whatsapp")]
    register_driver(Arc::new(whatsapp::Factory));
    #[cfg(feature = "msteams")]
    register_driver(Arc::new(msteams::Factory));
    #[cfg(feature = "linear")]
    register_driver(Arc::new(linear::Factory));
}
