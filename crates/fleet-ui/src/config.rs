//! Persistent user configuration stored at `~/.config/a440mux/config.toml`.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub theme: String,
    pub font_family: Option<String>,
    pub font_size: f32,
    pub max_cols: usize,
    pub max_rows: usize,
    pub inline_diff: bool,
    pub normalize_diff: bool,
    pub max_scrollback: usize,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            theme: "tokyo-day".to_string(),
            font_family: None,
            font_size: 14.0,
            max_cols: 5,
            max_rows: 5,
            inline_diff: true,
            normalize_diff: true,
            max_scrollback: 5_000,
        }
    }
}

impl AppConfig {
    pub fn default_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("a440mux")
            .join("config.toml")
    }

    pub fn load_default() -> Self {
        let path = Self::default_path();
        Self::load_from(&path).unwrap_or_default()
    }

    pub fn load_from(path: &Path) -> std::io::Result<Self> {
        let content = fs::read_to_string(path)?;
        toml::from_str(&content)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))
    }

    pub fn save_to(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let text = toml::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;
        fs::write(path, text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_and_reloads_app_config() {
        let path = std::env::temp_dir().join(format!(
            "a440mux_test_config_{}.toml",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);

        let mut cfg = AppConfig::default();
        cfg.theme = "tokyo-dark".to_string();
        cfg.font_size = 15.5;
        cfg.save_to(&path).unwrap();

        let loaded = AppConfig::load_from(&path).unwrap();
        assert_eq!(loaded.theme, "tokyo-dark");
        assert!((loaded.font_size - 15.5).abs() < 0.01);

        let _ = fs::remove_file(&path);
    }
}
