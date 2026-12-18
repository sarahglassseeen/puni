use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "../../assets/templates/"]
pub struct BuiltinTemplates;

#[derive(RustEmbed)]
#[folder = "../../assets/skills/"]
pub struct BuiltinSkills;

pub const MCP_PRESETS_JSON: &str = include_str!("../../../assets/mcp_presets.json");
pub const CHANNEL_MANIFESTS_JSON: &str = include_str!("../../../assets/channel_manifests.json");
