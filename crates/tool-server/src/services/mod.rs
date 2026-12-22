pub mod ast_obfuscation;
pub mod build;
pub mod export;
pub mod feishu;
pub mod obfuscation;
pub mod package_tasks;
pub mod parameters;
pub mod placeholders;
pub mod preps;
pub mod preview;
pub mod projects;
pub mod settings;

use crate::state::AppState;
use base64::{Engine as _, engine::general_purpose::STANDARD};

pub struct Redactor(Vec<String>);
impl Redactor {
    pub async fn for_app(state: &AppState) -> Self {
        let settings = state.get_settings().await;
        let mut secrets = Vec::new();
        let git = settings.git_config;
        if !git.password.is_empty() {
            secrets.push(STANDARD.encode(format!("{}:{}", git.username, git.password)));
            secrets.push(git.password);
        }
        for bot in settings.feishu_bots {
            if !bot.api_key.is_empty() {
                if let Some(key) = bot.api_key.rsplit('/').next().filter(|v| v.len() >= 8) {
                    secrets.push(key.to_owned());
                }
                secrets.push(bot.api_key);
            }
        }
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        Self(secrets)
    }
    pub fn clean(&self, raw: &str) -> String {
        let mut text = raw.to_owned();
        for secret in &self.0 {
            if text.contains(secret) {
                text = text.replace(secret, "[已隐藏]");
            }
        }
        text
    }
}

pub async fn redact(state: &AppState, raw: &str) -> String {
    Redactor::for_app(state).await.clean(raw)
}
