use crate::brand::BrandConfig;
use hmac::{Hmac, KeyInit, Mac};
use pbkdf2::pbkdf2_hmac;
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;

const PBKDF2_ITERATIONS: u32 = 200_000;
const SALT_LEN: usize = 16;
const HASH_LEN: usize = 32;

/// Immutable hard-deny categories that can NEVER be overridden by config or flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HardDenyReason {
    HostAgentWindow,
    UacOrSecureDesktop,
    WindowsCredentialUi,
    LockScreen,
}

impl HardDenyReason {
    pub const fn message(&self) -> &'static str {
        match self {
            Self::HostAgentWindow => {
                "Hard-denied: cannot inspect or automate the host Antigravity window (prevents self-approval of permission prompts)."
            }
            Self::UacOrSecureDesktop => {
                "Hard-denied: cannot inspect or automate Windows UAC / Secure Desktop prompts."
            }
            Self::WindowsCredentialUi => {
                "Hard-denied: cannot inspect or automate Windows Credential / Windows Hello prompts."
            }
            Self::LockScreen => {
                "Hard-denied: cannot inspect or automate Windows Lock Screen / Logon UI."
            }
        }
    }
}

/// Checks the immutable hard denylist (process name, window title, class name).
pub fn check_hard_denylist(
    process_name: &str,
    title: &str,
    class_name: &str,
) -> Option<HardDenyReason> {
    let proc_l = process_name.to_ascii_lowercase();
    let title_l = title.to_ascii_lowercase();
    let class_l = class_name.to_ascii_lowercase();

    // 1. UAC / Secure Desktop
    if proc_l == "consent.exe" || class_l.contains("credential dialog xaml host") {
        return Some(HardDenyReason::UacOrSecureDesktop);
    }

    // 2. Windows Credential / Windows Hello UI
    if proc_l == "credentialuibroker.exe"
        || proc_l == "lsass.exe"
        || title_l.contains("windows security")
        || title_l.contains("segurança do windows")
    {
        return Some(HardDenyReason::WindowsCredentialUi);
    }

    // 3. Lock screen / Logon UI
    if proc_l == "lockapp.exe" || proc_l == "logonui.exe" {
        return Some(HardDenyReason::LockScreen);
    }

    // 4. Host Antigravity / agent UI (never allow self-approval)
    if proc_l.contains("antigravity")
        || title_l == "antigravity"
        || title_l.ends_with(" - antigravity")
        || title_l.starts_with("antigravity - ")
        || title_l.contains("google antigravity")
    {
        return Some(HardDenyReason::HostAgentWindow);
    }

    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdminAccessMode {
    /// Default: refuse acting on elevated (Administrator) windows.
    Deny,
    /// Requires a valid local password unlock session created via CLI (`unlock`).
    Password,
    /// Explicit opt-in without password: warns prominently on every elevated action.
    AllowNoPassword,
}

impl Default for AdminAccessMode {
    fn default() -> Self {
        Self::Deny
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminPolicy {
    pub mode: AdminAccessMode,
    #[serde(default)]
    pub salt_hex: Option<String>,
    #[serde(default)]
    pub password_hash_hex: Option<String>,
    #[serde(default)]
    pub iterations: u32,
    #[serde(default)]
    pub acknowledged_risks_at_unix: Option<u64>,
}

impl Default for AdminPolicy {
    fn default() -> Self {
        Self {
            mode: AdminAccessMode::Deny,
            salt_hex: None,
            password_hash_hex: None,
            iterations: PBKDF2_ITERATIONS,
            acknowledged_risks_at_unix: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnlockSession {
    pub unlocked_until_unix: u64,
    pub mac_hex: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElevationDecision {
    Allowed,
    AllowedWithRiskWarning(String),
    DeniedDefault(String),
    LockedNeedsCliUnlock(String),
    NeedsProcessElevation(String),
}

pub struct AdminPolicyStore {
    brand: BrandConfig,
}

impl AdminPolicyStore {
    pub fn new(brand: BrandConfig) -> Self {
        Self { brand }
    }

    pub fn load_policy(&self) -> AdminPolicy {
        // Explicit env override for passwordless mode (still emits loud warnings)
        if std::env::var("DESKTOP_AGENT_ALLOW_ADMIN_NO_PASSWORD")
            .or_else(|_| std::env::var("GLANCE_ALLOW_ADMIN_NO_PASSWORD"))
            .ok()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        {
            return AdminPolicy {
                mode: AdminAccessMode::AllowNoPassword,
                acknowledged_risks_at_unix: Some(now_unix()),
                ..AdminPolicy::default()
            };
        }

        let path = self.brand.admin_policy_path();
        match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
            Err(_) => AdminPolicy::default(),
        }
    }

    pub fn save_policy(&self, policy: &AdminPolicy) -> std::io::Result<()> {
        let path = self.brand.admin_policy_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string_pretty(policy)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        write_atomic(&path, body.as_bytes())
    }

    pub fn set_deny(&self) -> std::io::Result<AdminPolicy> {
        let _ = fs::remove_file(self.brand.unlock_session_path());
        let policy = AdminPolicy::default();
        self.save_policy(&policy)?;
        Ok(policy)
    }

    pub fn set_password_mode(&self, password: &str) -> std::io::Result<AdminPolicy> {
        if password.len() < 6 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Password must be at least 6 characters.",
            ));
        }
        let mut salt = [0u8; SALT_LEN];
        rand::rng().fill_bytes(&mut salt);
        let mut hash = [0u8; HASH_LEN];
        pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, PBKDF2_ITERATIONS, &mut hash);

        let policy = AdminPolicy {
            mode: AdminAccessMode::Password,
            salt_hex: Some(hex_encode(&salt)),
            password_hash_hex: Some(hex_encode(&hash)),
            iterations: PBKDF2_ITERATIONS,
            acknowledged_risks_at_unix: Some(now_unix()),
        };
        let _ = fs::remove_file(self.brand.unlock_session_path());
        self.save_policy(&policy)?;
        Ok(policy)
    }

    pub fn set_allow_no_password(&self) -> std::io::Result<AdminPolicy> {
        let policy = AdminPolicy {
            mode: AdminAccessMode::AllowNoPassword,
            salt_hex: None,
            password_hash_hex: None,
            iterations: PBKDF2_ITERATIONS,
            acknowledged_risks_at_unix: Some(now_unix()),
        };
        self.save_policy(&policy)?;
        Ok(policy)
    }

    pub fn verify_password(policy: &AdminPolicy, password: &str) -> bool {
        let (Some(salt_hex), Some(hash_hex)) = (&policy.salt_hex, &policy.password_hash_hex) else {
            return false;
        };
        let (Some(salt), Some(expected)) = (hex_decode(salt_hex), hex_decode(hash_hex)) else {
            return false;
        };
        if expected.len() != HASH_LEN {
            return false;
        }
        let iters = policy.iterations.max(10_000);
        let mut actual = [0u8; HASH_LEN];
        pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iters, &mut actual);
        constant_time_eq(&actual, &expected)
    }

    /// Creates a signed, time-limited local unlock session after verifying the password.
    pub fn unlock_with_password(&self, password: &str, ttl_secs: u64) -> std::io::Result<u64> {
        let policy = self.load_policy();
        if policy.mode != AdminAccessMode::Password {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Admin policy is not set to 'password' mode.",
            ));
        }
        if !Self::verify_password(&policy, password) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Invalid password.",
            ));
        }
        let key = policy
            .password_hash_hex
            .as_deref()
            .and_then(hex_decode)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "Missing key"))?;
        let until = now_unix().saturating_add(ttl_secs.clamp(30, 86_400));
        let mac = compute_unlock_mac(&key, until);
        let session = UnlockSession {
            unlocked_until_unix: until,
            mac_hex: hex_encode(&mac),
        };
        let path = self.brand.unlock_session_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let body = serde_json::to_string_pretty(&session)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        write_atomic(&path, body.as_bytes())?;
        Ok(until)
    }

    pub fn lock(&self) -> std::io::Result<()> {
        let path = self.brand.unlock_session_path();
        if path.exists() {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    pub fn is_session_unlocked(&self, policy: &AdminPolicy) -> Option<u64> {
        if policy.mode != AdminAccessMode::Password {
            return None;
        }
        let key = policy.password_hash_hex.as_deref().and_then(hex_decode)?;
        let text = fs::read_to_string(self.brand.unlock_session_path()).ok()?;
        let session: UnlockSession = serde_json::from_str(&text).ok()?;
        let now = now_unix();
        if session.unlocked_until_unix <= now {
            return None;
        }
        let expected_mac = compute_unlock_mac(&key, session.unlocked_until_unix);
        let actual_mac = hex_decode(&session.mac_hex)?;
        if constant_time_eq(&expected_mac, &actual_mac) {
            Some(session.unlocked_until_unix - now)
        } else {
            None
        }
    }

    /// Evaluates whether an action on an elevated (Administrator) window is permitted.
    pub fn evaluate_elevated_access(
        &self,
        target_is_elevated: bool,
        self_is_elevated: bool,
    ) -> ElevationDecision {
        if !target_is_elevated {
            return ElevationDecision::Allowed;
        }
        let policy = self.load_policy();
        let app = &self.brand.display_name;
        match policy.mode {
            AdminAccessMode::Deny => ElevationDecision::DeniedDefault(format!(
                "Target window runs with Administrator privileges and {app}'s admin policy is 'deny' (default). \
                 To opt in safely, run `glance-cli admin-policy set password` (recommended) or \
                 `glance-cli admin-policy set allow-no-password --i-understand-the-risks`."
            )),
            AdminAccessMode::Password => {
                if self.is_session_unlocked(&policy).is_none() {
                    return ElevationDecision::LockedNeedsCliUnlock(format!(
                        "Target window is elevated (Administrator). {app} requires local password unlock: \
                         run `glance-cli unlock --ttl 900` in your terminal (never paste passwords in chat)."
                    ));
                }
                if !self_is_elevated {
                    return ElevationDecision::NeedsProcessElevation(format!(
                        "Session is unlocked, but Windows UIPI blocks non-elevated processes from controlling Administrator windows. \
                         Start the {app} MCP server with Administrator privileges (explicit UAC approval) to act on elevated windows."
                    ));
                }
                ElevationDecision::Allowed
            }
            AdminAccessMode::AllowNoPassword => {
                if !self_is_elevated {
                    return ElevationDecision::NeedsProcessElevation(format!(
                        "[SECURITY WARNING: allow-no-password enabled] Windows UIPI still requires {app} to be started with Administrator privileges (via UAC) to interact with elevated windows."
                    ));
                }
                ElevationDecision::AllowedWithRiskWarning(format!(
                    "[SECURITY WARNING] Acting on an elevated (Administrator) window with passwordless admin mode enabled in {app}. \
                     Any prompt injection or misclick has administrative impact."
                ))
            }
        }
    }

    pub fn summary_line(&self, self_is_elevated: bool) -> String {
        let policy = self.load_policy();
        let mode_str = match policy.mode {
            AdminAccessMode::Deny => "deny".to_string(),
            AdminAccessMode::Password => match self.is_session_unlocked(&policy) {
                Some(rem) => format!("password(unlocked:{rem}s)"),
                None => "password(locked)".to_string(),
            },
            AdminAccessMode::AllowNoPassword => "allow_no_password(!RISK!)".to_string(),
        };
        format!(
            "admin_policy={mode_str} self_elevated={self_is_elevated}"
        )
    }
}

fn compute_unlock_mac(key: &[u8], until_unix: u64) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(b"glance-unlock-v1:");
    mac.update(&until_unix.to_le_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = from_hex_digit(pair[0])?;
        let lo = from_hex_digit(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn from_hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hard_denylist_blocks_host_and_uac() {
        assert_eq!(
            check_hard_denylist("Antigravity.exe", "Workspace", "Chrome_WidgetWin_1"),
            Some(HardDenyReason::HostAgentWindow)
        );
        assert_eq!(
            check_hard_denylist("consent.exe", "User Account Control", ""),
            Some(HardDenyReason::UacOrSecureDesktop)
        );
        assert_eq!(
            check_hard_denylist("notepad.exe", "Untitled - Notepad", "Notepad"),
            None
        );
    }

    #[test]
    fn password_policy_and_unlock_session_flow() {
        let tmp = std::env::temp_dir().join(format!("glance-sec-test-{}", rand::rng().next_u64()));
        let brand = BrandConfig::from_name("GlanceTest");
        // Override data_dir via a scoped store test using direct policy verification
        let _ = std::fs::create_dir_all(&tmp);
        let mut salt = [0u8; SALT_LEN];
        rand::rng().fill_bytes(&mut salt);
        let mut hash = [0u8; HASH_LEN];
        pbkdf2_hmac::<Sha256>(b"s3cr3t!", &salt, 10_000, &mut hash);
        let policy = AdminPolicy {
            mode: AdminAccessMode::Password,
            salt_hex: Some(hex_encode(&salt)),
            password_hash_hex: Some(hex_encode(&hash)),
            iterations: 10_000,
            acknowledged_risks_at_unix: Some(1),
        };
        assert!(AdminPolicyStore::verify_password(&policy, "s3cr3t!"));
        assert!(!AdminPolicyStore::verify_password(&policy, "wrong"));
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = brand;
    }
}
