//! Read the old settings as defaults; the new native Settings window writes
//! only the options it owns, to a separate file.

use std::{collections::HashMap, fs::File, io::Read, path::PathBuf};

use serde_json::Value;

#[derive(Clone, Debug, PartialEq)]
pub struct Preferences {
    pub open_on_hover: bool,
    pub show_keep_awake: bool,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub santa_hat: bool,
    pub main_id: &'static str,
    pub main_name: &'static str,
    pub main_color: [u8; 3],
    pub declared: Vec<Pill>,
    pub airdrop_name: String,
    pub airdrop_directory: String,
    pub language: String,
    pub(crate) colors: HashMap<String, [u8; 3]>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pill {
    pub id: &'static str,
    pub name: &'static str,
    pub color: [u8; 3],
}

// Keep compact mini-pills in the same order as the existing pill catalog.
const PILLS: &[(&str, &str, [u8; 3])] = &[
    ("integration_claude", "VS Code", [0xf5, 0xf6, 0xf8]),
    ("integration_vscode", "VS Code", [0x38, 0xbd, 0xf8]),
    ("agent_cursor", "Cursor", [0xc0, 0xc4, 0xcc]),
    ("agent_antigravity", "Antigravity", [0xe8, 0x79, 0xf9]),
    ("agent_codex", "Codex", [0x2d, 0xd4, 0xbf]),
    ("agent_gemini", "Gemini CLI", [0x8a, 0xb4, 0xf8]),
    ("agent_copilot", "Copilot CLI", [0x81, 0x8c, 0xf8]),
    ("agent_muse", "Muse Code", [0x38, 0xbd, 0xf8]),
    ("agent_opencode", "OpenCode", [0x4a, 0xde, 0x80]),
    ("agent_amp", "Amp", [0xf5, 0x9e, 0x0b]),
    ("agent_hermes", "Hermes", [0xc0, 0x84, 0xfc]),
    ("agent_claude-desktop", "Claude Desktop", [0xd9, 0x77, 0x57]),
    ("ai_anthropic", "Anthropic", [0xe0, 0x79, 0x50]),
    ("ai_google", "Google AI", [0x42, 0x85, 0xf4]),
    ("ai_openai", "OpenAI", [0x10, 0xa3, 0x7f]),
    ("ai_ollama", "Ollama", [0xfa, 0xcc, 0x15]),
    ("ai_lmstudio", "LM Studio", [0xa3, 0xe6, 0x35]),
    ("integration_resend", "Resend", [0x22, 0xc5, 0x5e]),
    ("integration_n8n", "n8n", [0xf2, 0x9b, 0x38]),
    ("integration_vercel", "Vercel", [0x7c, 0x5c, 0xff]),
    ("integration_github", "GitHub", [0xf4, 0x50, 0x5e]),
    ("integration_notion", "Notion", [0x8c, 0x8c, 0x8c]),
    ("integration_calcom", "Cal.com", [0xc9, 0x95, 0x6a]),
    ("integration_stripe", "Stripe", [0x05, 0x70, 0xde]),
    ("integration_spotify", "Spotify", [0x1d, 0xb9, 0x54]),
    ("integration_system", "System monitor", [0x38, 0xbd, 0xf8]),
    ("integration_media", "Media", [0xf5, 0xa5, 0x24]),
    ("integration_clock", "Clock", [0x22, 0xd3, 0xee]),
];

impl Default for Preferences {
    fn default() -> Self {
        Self::from_value(&Value::Null)
    }
}

impl Preferences {
    pub(crate) fn config_home() -> Option<PathBuf> {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
    }

    pub fn load() -> Self {
        #[cfg(target_os = "linux")]
        if let Some(store) = crate::settings::Store::for_user() {
            return store.load();
        }
        let Some(dir) = Self::config_home() else {
            return Self::default();
        };
        read_legacy(&dir.join("mochi/settings.json"))
            .as_ref()
            .map(Self::from_value)
            .unwrap_or_default()
    }

    pub(crate) fn from_value(config: &Value) -> Self {
        let main = match config["mainPill"].as_str() {
            Some("agent_cursor") => "agent_cursor",
            Some("agent_antigravity") => "agent_antigravity",
            Some("agent_codex") => "agent_codex",
            _ => "integration_claude",
        };
        let &(main_id, name, color) = PILLS.iter().find(|p| p.0 == main).unwrap_or(&PILLS[0]);
        let colors = config["pillColors"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(id, value)| Some((id.clone(), parse_rgb(value.as_str()?)?)))
            .collect::<HashMap<_, _>>();
        let color_for = |id: &str, default| colors.get(id).copied().unwrap_or(default);
        let selected = config["activeIntegrations"].as_array();
        let declared = PILLS
            .iter()
            .filter(|(id, _, _)| {
                *id != main_id
                    && selected.is_some_and(|chosen| {
                        chosen.iter().any(|entry| entry.as_str() == Some(*id))
                    })
            })
            .take(4)
            .map(|&(id, name, color)| Pill {
                id,
                name,
                color: color_for(id, color),
            })
            .collect();
        let coordinate = |key: &str| {
            let n = config[key].as_f64()?;
            (0.0..=32768.0).contains(&n).then_some(n.round() as i32)
        };
        Self {
            open_on_hover: config["openOnHover"].as_bool().unwrap_or(false),
            show_keep_awake: config["showKeepAwakeInNotch"].as_bool().unwrap_or(true),
            x: coordinate("islandX"),
            y: coordinate("islandY"),
            santa_hat: config["mochiOutfit"].as_str() == Some("santaHat"),
            main_id,
            main_name: name,
            main_color: color_for(main_id, color),
            declared,
            airdrop_name: config["airdropName"].as_str().unwrap_or("Mochi").to_owned(),
            airdrop_directory: config["airdropDirectory"].as_str().unwrap_or("").to_owned(),
            language: config["language"].as_str().unwrap_or("").to_owned(),
            colors,
        }
    }

    pub fn color(&self, id: &str) -> [u8; 3] {
        self.colors
            .get(id)
            .copied()
            .or_else(|| PILLS.iter().find(|p| p.0 == id).map(|p| p.2))
            .unwrap_or([0x93, 0x98, 0xa1])
    }
}

pub(crate) fn read_legacy(path: &std::path::Path) -> Option<Value> {
    const LIMIT: u64 = 1024 * 1024;
    if !path.metadata().ok()?.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    // A malformed or missing legacy file should not prevent a native start.
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > LIMIT {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn parse_rgb(value: &str) -> Option<[u8; 3]> {
    let hex = value.strip_prefix('#').filter(|hex| hex.len() == 6)?;
    let n = u32::from_str_radix(hex, 16).ok()?;
    let [_, r, g, b] = n.to_be_bytes();
    Some([r, g, b])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn restores_legacy_position_hat_and_pill_colors() {
        let p = Preferences::from_value(&json!({
            "islandX": 120, "islandY": 8, "openOnHover": true,
            "mainPill": "agent_codex", "mochiOutfit": "santaHat",
            "activeIntegrations": ["integration_system", "agent_opencode", "integration_clock", "integration_media"],
            "pillColors": {"integration_system": "#A22643"}
        }));
        assert_eq!((p.x, p.y), (Some(120), Some(8)));
        assert!(p.santa_hat && p.open_on_hover);
        assert_eq!(p.main_name, "Codex");
        assert_eq!(
            p.declared.iter().map(|pill| pill.color).collect::<Vec<_>>(),
            [
                [0x4a, 0xde, 0x80],
                [0xa2, 0x26, 0x43],
                [0xf5, 0xa5, 0x24],
                [0x22, 0xd3, 0xee]
            ]
        );
    }
}
