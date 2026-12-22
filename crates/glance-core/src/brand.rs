use std::path::PathBuf;

/// Primary environment variable used to override the product/agent name everywhere.
pub const ENV_APP_NAME: &str = "DESKTOP_AGENT_APP_NAME";
/// Secondary fallback environment variable.
pub const ENV_APP_NAME_FALLBACK: &str = "GLANCE_APP_NAME";
/// Default temporary brand name.
pub const DEFAULT_APP_NAME: &str = "Glance";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrandConfig {
    pub display_name: String,
    pub slug: String,
}

impl BrandConfig {
    pub fn from_env() -> Self {
        let raw = std::env::var(ENV_APP_NAME)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var(ENV_APP_NAME_FALLBACK)
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or_else(|| DEFAULT_APP_NAME.to_string());
        Self::from_name(&raw)
    }

    pub fn from_name(display_name: &str) -> Self {
        let trimmed = display_name.trim();
        let display = if trimmed.is_empty() {
            DEFAULT_APP_NAME.to_string()
        } else {
            trimmed.to_string()
        };
        let slug = slugify(&display);
        Self {
            display_name: display,
            slug,
        }
    }

    pub fn mcp_server_name(&self) -> String {
        format!("{}-desktop", self.slug)
    }

    pub fn data_dir(&self) -> PathBuf {
        if let Ok(custom) = std::env::var("DESKTOP_AGENT_DATA_DIR")
            && !custom.trim().is_empty()
        {
            return PathBuf::from(custom);
        }
        let base = std::env::var("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        base.join(&self.slug)
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir().join("logs")
    }

    pub fn audit_log_path(&self) -> PathBuf {
        self.data_dir().join("audit.jsonl")
    }

    pub fn admin_policy_path(&self) -> PathBuf {
        self.data_dir().join("admin_policy.json")
    }

    pub fn unlock_session_path(&self) -> PathBuf {
        self.data_dir().join("unlock_session.json")
    }
}

pub fn slugify(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_dash = true;
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "glance".to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugifies_display_names() {
        let b = BrandConfig::from_name("My Desktop Agent 2.0");
        assert_eq!(b.display_name, "My Desktop Agent 2.0");
        assert_eq!(b.slug, "my-desktop-agent-2-0");
        assert_eq!(b.mcp_server_name(), "my-desktop-agent-2-0-desktop");
    }

    #[test]
    fn empty_name_falls_back_to_default() {
        let b = BrandConfig::from_name("   ");
        assert_eq!(b.display_name, "Glance");
        assert_eq!(b.slug, "glance");
    }
}
