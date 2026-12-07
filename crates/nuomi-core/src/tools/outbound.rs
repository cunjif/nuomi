//! Outbound allowlist (ADR-0045 T2.3).
//!
//! A deployment-level guard for every model-reachable outbound endpoint:
//! MCP HTTP servers and integration webhooks. An empty list means "no extra
//! restriction" (the endpoint is already user configuration); a non-empty
//! list is enforced before any request leaves the kernel.

use std::collections::HashSet;

use crate::store::StoreError;

/// App-setting key: comma-separated hostnames (exact or leading-dot suffix).
pub const HOSTS_KEY: &str = "tools.outbound_hosts";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutboundPolicy {
    hosts: HashSet<String>,
}

impl OutboundPolicy {
    pub fn from_csv(raw: &str) -> Self {
        let hosts = raw
            .split(',')
            .map(|host| host.trim().trim_start_matches('.').to_lowercase())
            .filter(|host| !host.is_empty())
            .collect();
        Self { hosts }
    }

    /// Reads the setting; a missing row or unreadable DB means "unrestricted"
    /// so a boot failure never blocks every integration.
    pub fn from_conn(conn: &rusqlite::Connection) -> Result<Self, StoreError> {
        let raw = crate::store::repos::settings::get(conn, HOSTS_KEY)?.unwrap_or_default();
        Ok(Self::from_csv(&raw))
    }

    pub fn is_empty(&self) -> bool {
        self.hosts.is_empty()
    }

    pub fn allows_host(&self, host: &str) -> bool {
        if self.hosts.is_empty() {
            return true;
        }
        let host = host.trim().trim_start_matches('.').to_lowercase();
        self.hosts
            .iter()
            .any(|allowed| host == *allowed || host.ends_with(&format!(".{allowed}")))
    }

    pub fn allows_url(&self, url: &str) -> bool {
        if self.hosts.is_empty() {
            return true;
        }
        url::Url::parse(url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(str::to_string))
            .is_some_and(|host| self.allows_host(&host))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_policy_allows_everything() {
        let policy = OutboundPolicy::default();
        assert!(policy.allows_url("https://example.com/hook"));
        assert!(policy.allows_host("anything"));
    }

    #[test]
    fn exact_and_subdomain_hosts_are_allowed() {
        let policy = OutboundPolicy::from_csv("api.example.com, .trusted.org");
        assert!(policy.allows_url("https://api.example.com/v1"));
        assert!(policy.allows_url("https://sub.trusted.org/hook"));
        assert!(!policy.allows_url("https://evil.com/api.example.com"));
        assert!(!policy.allows_url("https://example.com.evil.io"));
    }

    #[test]
    fn malformed_urls_are_denied_when_restricted() {
        let policy = OutboundPolicy::from_csv("example.com");
        assert!(!policy.allows_url("not a url"));
        assert!(!policy.allows_url("file:///etc/passwd"));
    }
}
