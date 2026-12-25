//! What Syncly remembers between runs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::renderer::Channel;

/// The longest delay a speaker can be given.
pub const MAX_DELAY_MS: f32 = 1000.0;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Speaker {
    /// Shown while the speaker is away.
    pub name: String,
    pub enabled: bool,
    pub delay_ms: f32,
    /// 0 to 1.
    pub volume: f32,
    pub channel: Channel,
}

/// One setting at a time, so that changing the volume can never bring back an old delay.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Change {
    Enabled(bool),
    Volume(f32),
    Delay(f32),
    Channel(Channel),
}

impl Speaker {
    pub fn change(&mut self, change: Change) {
        match change {
            Change::Enabled(on) => self.enabled = on,
            Change::Volume(volume) => self.volume = volume.clamp(0.0, 1.0),
            Change::Delay(ms) => self.delay_ms = ms.clamp(0.0, MAX_DELAY_MS),
            Change::Channel(channel) => self.channel = channel,
        }
    }
}

impl Default for Speaker {
    fn default() -> Self {
        Self { name: String::new(), enabled: false, delay_ms: 0.0, volume: 0.8, channel: Channel::Stereo }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// By device id.
    pub speakers: BTreeMap<String, Speaker>,
    /// Chosen microphone, by device id.
    pub microphone: Option<String>,
}

impl Config {
    pub fn default_path() -> PathBuf {
        dirs::config_dir().unwrap_or_default().join("syncly").join("settings.json")
    }

    /// Missing or unreadable settings mean starting fresh, never failing to start.
    pub fn load(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else { return Self::default() };
        serde_json::from_str(&text).unwrap_or_else(|e| {
            log::warn!("ignoring unreadable settings in {}: {e}", path.display());
            Self::default()
        })
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Replace in one step, so a crash cannot leave half a file.
        let partial = path.with_extension("json.new");
        std::fs::write(&partial, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(&partial, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_a_restart_and_damage() {
        let dir = std::env::temp_dir().join(format!("syncly-config-{}", std::process::id()));
        let path = dir.join("nested").join("settings.json");
        let mut config = Config::default();
        let speaker =
            Speaker { name: "JBL".into(), enabled: true, delay_ms: 183.5, volume: 0.4, channel: Channel::Left };
        config.speakers.insert("jbl".into(), speaker);
        config.save(&path).unwrap();
        assert_eq!(Config::load(&path), config);

        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(Config::load(&path), Config::default());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
