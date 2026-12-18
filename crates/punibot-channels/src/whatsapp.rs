//! WhatsApp linked device (`whatsapp`): registered, but not available.
//!
//! nanobot links a WhatsApp account as a companion device through neonize
//! (Go whatsmeow): a Noise XX handshake over WebSocket to web.whatsapp.com,
//! WhatsApp's binary XML node encoding and protobuf schemas, the Signal
//! protocol (X3DH, double ratchet, sender keys for groups) for end-to-end
//! encryption, QR pairing with ADV device identity signatures, app-state
//! sync (LTHash patches) and media encryption. A faithful pure-Rust port is
//! a whatsmeow-sized project (tens of thousands of lines plus generated
//! protobuf code), tracks an undocumented protocol that changes without
//! notice, and puts the user's personal account at risk of a ban for
//! running an unofficial client. punibot points users to the official
//! WhatsApp Agent Platform API instead (`whatsapp_agent`).

use punibot_core::channels::{async_trait, Channel, ChannelContext, ChannelFactory};
use std::sync::Arc;

pub const UNAVAILABLE: &str =
    "WhatsApp linked-device login is not available in punibot; use the WhatsApp Agent API channel (whatsapp_agent) instead.";

pub struct Factory;

#[async_trait]
impl ChannelFactory for Factory {
    fn name(&self) -> &'static str {
        "whatsapp"
    }

    fn create(&self, _ctx: ChannelContext) -> Result<Arc<dyn Channel>, String> {
        Err(UNAVAILABLE.into())
    }

    async fn verify(&self, _ctx: &ChannelContext) -> Result<String, String> {
        Err(UNAVAILABLE.into())
    }

    fn supports_login(&self) -> bool {
        false
    }
}
