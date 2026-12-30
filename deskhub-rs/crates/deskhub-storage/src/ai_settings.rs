use base64::Engine;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{SettingsRepository, StorageError};

const AI_SETTINGS_ENTROPY: &[u8] = b"DeskHub.AiSettings.v1";
pub const DEFAULT_CONTEXT_WINDOW_TOKENS: u32 = 128_000;
pub const MIN_CONTEXT_WINDOW_TOKENS: u32 = 4_096;
pub const MAX_CONTEXT_WINDOW_TOKENS: u32 = 1_048_576;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AiSettings {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub reasoning: String,
    pub context_window_tokens: u32,
}

impl AiSettings {
    pub fn effective_context_window(&self) -> u32 {
        self.context_window_tokens
            .clamp(MIN_CONTEXT_WINDOW_TOKENS, MAX_CONTEXT_WINDOW_TOKENS)
    }
}

/// 100% 字节级兼容原 .NET `AiSettingsStore`（Entropy = `"DeskHub.AiSettings.v1"`）。
pub struct AiSettingsStore<'a> {
    settings: &'a SettingsRepository,
}

impl<'a> AiSettingsStore<'a> {
    pub fn new(settings: &'a SettingsRepository) -> Self {
        Self { settings }
    }

    pub fn load(&self) -> Result<Option<AiSettings>, StorageError> {
        let Some(base_url) = self
            .settings
            .get_app_setting("ai.baseUrl")?
            .filter(|s| !s.trim().is_empty())
        else {
            return Ok(None);
        };
        let Some(model) = self
            .settings
            .get_app_setting("ai.model")?
            .filter(|s| !s.trim().is_empty())
        else {
            return Ok(None);
        };

        let mut api_key = String::new();
        if let Some(key_enc) = self
            .settings
            .get_app_setting("ai.key.enc")?
            .filter(|s| !s.trim().is_empty())
            && let Ok(cipher) = base64::engine::general_purpose::STANDARD.decode(key_enc.trim())
                && let Ok(plain) =
                    deskhub_win32::dpapi_unprotect(&cipher, Some(AI_SETTINGS_ENTROPY), false)
                {
                    let z = Zeroizing::new(plain);
                    if let Ok(s) = std::str::from_utf8(&z) {
                        api_key = s.to_string();
                    }
                }

        let reasoning = self.settings.get_app_setting("ai.reasoning")?.unwrap_or_default();
        let context_window_tokens = self
            .settings
            .get_app_setting("ai.contextWindow")?
            .and_then(|raw| raw.trim().parse::<u32>().ok())
            .filter(|v| (MIN_CONTEXT_WINDOW_TOKENS..=MAX_CONTEXT_WINDOW_TOKENS).contains(v))
            .unwrap_or(DEFAULT_CONTEXT_WINDOW_TOKENS);

        Ok(Some(AiSettings {
            base_url,
            api_key,
            model,
            reasoning,
            context_window_tokens,
        }))
    }

    pub fn save(&self, value: &AiSettings) -> Result<(), StorageError> {
        self.settings.set_app_setting("ai.baseUrl", &value.base_url)?;
        self.settings.set_app_setting("ai.model", &value.model)?;
        self.settings.set_app_setting("ai.reasoning", &value.reasoning)?;
        self.settings.set_app_setting(
            "ai.contextWindow",
            &value.effective_context_window().to_string(),
        )?;

        if value.api_key.is_empty() {
            self.settings.set_app_setting("ai.key.enc", "")?;
        } else {
            let cipher = deskhub_win32::dpapi_protect_current_user(
                value.api_key.as_bytes(),
                Some(AI_SETTINGS_ENTROPY),
            )
            .map_err(|e| StorageError::InvalidState(e.to_string()))?;
            let encoded = base64::engine::general_purpose::STANDARD.encode(cipher);
            self.settings.set_app_setting("ai.key.enc", &encoded)?;
        }
        Ok(())
    }
}
