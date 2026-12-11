//! `delayed.toml`: who may use the host, and what each of them may do.
//!
//! ```toml
//! [[user]]
//! name = "alice"
//! token = "…"                          # `delayed add-user alice` makes one
//! models = ["anthropic/claude-sonnet-*"]
//! default_model = "anthropic/claude-sonnet-5-5"
//! variants = ["low", "medium"]         # effort levels allowed
//! daily_tokens = 2_000_000
//! daily_usd = 5.0
//! prompts_per_minute = 6
//! workdir = "/home/me/shared/alice"
//! shell = false                        # terminal / shell routes
//! files = false                        # direct file-browser routes
//! permissions = [{ action = "bash", resource = "*", effect = "ask" }]
//! ```

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::identity::{token_from, write_private, TOKEN_LEN};

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct User {
    pub name: String,
    pub token: String,
    /// No restrictions at all (for the host's own devices).
    #[serde(default)]
    pub admin: bool,
    /// Refuse everything from this user.
    #[serde(default)]
    pub blocked: bool,
    /// Allowed models as `provider/model`; `*` is a wildcard. Empty = any.
    #[serde(default)]
    pub models: Vec<String>,
    /// Model used when a session is created without one.
    pub default_model: Option<String>,
    /// Allowed model variants (effort levels). Empty = any.
    #[serde(default)]
    pub variants: Vec<String>,
    pub daily_tokens: Option<u64>,
    pub daily_usd: Option<f64>,
    pub prompts_per_minute: Option<u32>,
    /// Every request from this user runs in this directory.
    pub workdir: Option<PathBuf>,
    #[serde(default)]
    pub shell: bool,
    #[serde(default)]
    pub files: bool,
    /// OpenCode permission rules added to each of this user's sessions.
    #[serde(default)]
    pub permissions: Vec<serde_json::Value>,
}

impl User {
    pub fn model_allowed(&self, provider: &str, id: &str) -> bool {
        if self.admin || self.models.is_empty() {
            return true;
        }
        let full = format!("{provider}/{id}");
        self.models.iter().any(|p| glob(p, &full))
    }

    pub fn variant_allowed(&self, variant: Option<&str>) -> bool {
        if self.admin || self.variants.is_empty() {
            return true;
        }
        let v = variant.unwrap_or("default");
        self.variants.iter().any(|p| glob(p, v))
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default, rename = "user")]
    users: Vec<User>,
}

/// Users indexed by the hash their client sends.
#[derive(Debug, Default, Clone)]
pub(crate) struct Users {
    by_token: HashMap<[u8; TOKEN_LEN], User>,
}

impl Users {
    pub fn single_admin(name: &str, secret: &str) -> Self {
        let mut by_token = HashMap::new();
        by_token.insert(
            token_from(secret),
            User {
                name: name.into(),
                token: secret.into(),
                admin: true,
                ..Default::default()
            },
        );
        Users { by_token }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("read {}", path.display()))?;
        let file: File =
            toml::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
        let mut by_token = HashMap::new();
        let mut names = std::collections::HashSet::new();
        for u in file.users {
            if u.token.len() < 16 {
                bail!("user {}: token must be at least 16 characters", u.name);
            }
            if !names.insert(u.name.clone()) {
                bail!("user {} is listed twice", u.name);
            }
            if by_token.insert(token_from(&u.token), u.clone()).is_some() {
                bail!("user {}: token is already used by another user", u.name);
            }
        }
        Ok(Users { by_token })
    }

    pub fn by_token(&self, t: &[u8; TOKEN_LEN]) -> Option<&User> {
        self.by_token.get(t)
    }

    pub fn by_name(&self, name: &str) -> Option<&User> {
        self.by_token.values().find(|u| u.name == name)
    }

    pub fn all(&self) -> impl Iterator<Item = &User> {
        self.by_token.values()
    }
}

pub(crate) fn mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// `*` matches any run of characters; everything else is literal.
pub(crate) fn glob(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !text.starts_with(first) || !text[first.len()..].ends_with(last) {
        return false;
    }
    let mut rest = &text[first.len()..text.len() - last.len()];
    for mid in &parts[1..parts.len() - 1] {
        match rest.find(mid) {
            Some(i) => rest = &rest[i + mid.len()..],
            None => return false,
        }
    }
    true
}

/// `delayed add-user NAME`: append a user with a fresh token to the file.
pub(crate) fn add_user(path: &Path, name: &str) -> Result<String> {
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        bail!("name may only contain letters, digits, '-', '_' and '.'");
    }
    let existing = if path.exists() {
        let users = Users::load(path)?;
        if users.by_name(name).is_some() {
            bail!("user {name} already exists in {}", path.display());
        }
        std::fs::read_to_string(path)?
    } else {
        String::new()
    };
    let token = crate::identity::random_hex(24);
    let block = format!(
        "{sep}[[user]]
name = \"{name}\"
token = \"{token}\"
# models = [\"anthropic/claude-sonnet-*\"]
# default_model = \"anthropic/claude-sonnet-5-5\"
# variants = [\"low\", \"medium\"]
daily_tokens = 1_000_000
prompts_per_minute = 6
# workdir = \"/path/they/may/work/in\"
shell = false
files = false
",
        sep = if existing.is_empty() || existing.ends_with("\n\n") {
            ""
        } else if existing.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        }
    );
    write_private(path, &(existing + &block))?;
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::glob;

    #[test]
    fn globs() {
        assert!(glob("*", "anything"));
        assert!(glob("anthropic/claude-sonnet-*", "anthropic/claude-sonnet-5-5"));
        assert!(!glob("anthropic/claude-sonnet-*", "anthropic/claude-opus-5-5"));
        assert!(glob("*/claude-*-5-5", "anthropic/claude-haiku-5-5"));
        assert!(glob("low", "low"));
        assert!(!glob("low", "lower"));
        assert!(!glob("a*a", "a"));
    }
}
