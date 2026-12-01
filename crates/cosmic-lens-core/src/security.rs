//! Local PC read-only security guardrails for optional local-file previews when
//! working outside SSH. Mirrors `herdr-lens/src/security.rs` strictly.

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Component, Path, PathBuf};

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

pub fn resolve_safe_local_path(raw: &str, base_cwd: Option<&Path>) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty path".into());
    }
    let clean = trimmed
        .strip_prefix("file://localhost")
        .or_else(|| trimmed.strip_prefix("file://"))
        .unwrap_or(trimmed);

    let expanded = if let Some(rest) = clean.strip_prefix("~/") {
        let home = home_dir().ok_or_else(|| "HOME is not set".to_owned())?;
        home.join(rest)
    } else if clean == "~" {
        home_dir().ok_or_else(|| "HOME is not set".to_owned())?
    } else {
        let p = PathBuf::from(clean);
        if p.is_absolute() {
            p
        } else if let Some(base) = base_cwd {
            base.join(p)
        } else {
            return Err("relative path requires base_cwd".into());
        }
    };

    if !expanded.exists() {
        return Err(format!("not found: {}", expanded.display()));
    }

    let canonical = expanded
        .canonicalize()
        .map_err(|e| format!("canonicalize failed: {e}"))?;

    if is_blocked_path(&canonical) {
        return Err("access denied: sensitive or credential path".into());
    }
    Ok(canonical)
}

pub fn is_blocked_path(path: &Path) -> bool {
    let full = path.to_string_lossy();
    for prefix in [
        "/proc",
        "/sys",
        "/dev",
        "/boot",
        "/root",
        "/etc/shadow",
        "/etc/gshadow",
        "/etc/sudoers",
    ] {
        if full == prefix || full.starts_with(&format!("{prefix}/")) {
            return true;
        }
    }

    if let Some(home) = home_dir() {
        for rel in [
            ".ssh",
            ".gnupg",
            ".dsh",
            ".aws",
            ".kube",
            ".docker",
            ".netrc",
            ".config/gh",
            ".config/code-graph-rag",
            ".config/gcloud",
            ".gemini/config/mcp_config.json",
            ".gemini/antigravity-cli/antigravity-oauth-token",
            ".claude/credentials.json",
            ".claude/.credentials.json",
            ".codex/auth.json",
            ".local/share/keyrings",
        ] {
            let blocked = home.join(rel);
            if path == blocked || path.starts_with(&blocked) {
                return true;
            }
        }
    }

    for comp in path.components() {
        if let Component::Normal(name) = comp {
            let s = name.to_string_lossy().to_ascii_lowercase();
            if s == ".env"
                || (s.starts_with(".env.") && !s.ends_with(".example") && !s.ends_with(".sample"))
                || s == "id_rsa"
                || s == "id_ed25519"
                || s == "id_ecdsa"
                || s == "authorized_keys"
                || s == "known_hosts"
                || s == "mcp-token"
                || s == "mcp-http-token"
                || s.ends_with(".pem")
                || s.ends_with(".key")
                || s.ends_with(".p12")
                || s.ends_with(".pfx")
                || s.contains("oauth-token")
                || s == "secrets.json"
                || s == "credentials.json"
            {
                return true;
            }
        }
    }
    false
}

fn is_disallowed_ipv4(v4: Ipv4Addr) -> bool {
    let oct = v4.octets();
    let is_cgnat = oct[0] == 100 && (oct[1] & 0b1100_0000) == 64;
    let is_benchmark = oct[0] == 198 && (oct[1] == 18 || oct[1] == 19);
    let is_reserved = oct[0] >= 240 || oct[0] == 0;
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_documentation()
        || v4.is_unspecified()
        || v4.is_multicast()
        || is_cgnat
        || is_benchmark
        || is_reserved
}

pub fn validate_external_url(raw: &str) -> Result<url::Url, String> {
    let parsed = url::Url::parse(raw.trim()).map_err(|e| format!("invalid URL: {e}"))?;
    match parsed.scheme() {
        "http" | "https" => {}
        other => return Err(format!("unsupported URL scheme: {other}")),
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URL credentials are not allowed".into());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "URL has no host".to_owned())?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host == "metadata.google.internal"
    {
        return Err("blocked host".into());
    }
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(&host);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        let disallowed = match ip {
            IpAddr::V4(v4) => is_disallowed_ipv4(v4),
            IpAddr::V6(v6) => {
                if let Some(mapped) = v6.to_ipv4_mapped() {
                    is_disallowed_ipv4(mapped)
                } else {
                    let seg = v6.segments();
                    v6.is_loopback()
                        || v6.is_unspecified()
                        || v6.is_multicast()
                        || (seg[0] & 0xfe00) == 0xfc00
                        || (seg[0] & 0xffc0) == 0xfe80
                }
            }
        };
        if disallowed {
            return Err("blocked private or loopback IP".into());
        }
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_secrets_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let secret = dir.path().join(".env.local");
        std::fs::write(&secret, "TOKEN=abc").unwrap();
        let link = dir.path().join("readme.md");
        std::os::unix::fs::symlink(&secret, &link).unwrap();
        let err = resolve_safe_local_path(link.to_str().unwrap(), None).unwrap_err();
        assert!(err.contains("denied"));
        assert!(validate_external_url("http://169.254.169.254/latest").is_err());
        assert!(validate_external_url("javascript:alert(1)").is_err());
        assert!(validate_external_url("https://example.com").is_ok());
    }
}
