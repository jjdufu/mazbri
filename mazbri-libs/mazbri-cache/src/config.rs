use serde::{Deserialize, Serialize};
use std::collections::HashMap;
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheConfig {
    pub default_ttl: u64,
    pub max_cache_size: u64,
    pub max_entry_size: u64,
    pub api_ttl: HashMap<String, u64>,
    pub tenant_isolated: bool,
}
impl Default for CacheConfig {
    fn default() -> Self {
        let mut api_ttl = HashMap::new();
        api_ttl.insert("/api/v1/*".to_string(), 300);
        Self {
            default_ttl: 300,
            max_cache_size: 1024 * 1024 * 1024,
            max_entry_size: 1024 * 1024,
            api_ttl,
            tenant_isolated: true,
        }
    }
}
impl CacheConfig {
    #[must_use]
    pub fn get_ttl(&self, endpoint: &str) -> std::time::Duration {
        if let Some(&ttl) = self.api_ttl.get(endpoint) {
            return std::time::Duration::from_secs(ttl);
        }
        let mut best: Option<(&str, usize, u64)> = None;
        for (pattern, &ttl) in &self.api_ttl {
            if let Some(prefix) = pattern.strip_suffix('*')
                && endpoint.starts_with(prefix)
            {
                let pref_len = prefix.len();
                let replace = match best {
                    None => true,
                    Some((best_pat, best_len, _)) => {
                        pref_len > best_len
                            || (pref_len == best_len && pattern.as_str() < best_pat)
                    }
                };
                if replace {
                    best = Some((pattern.as_str(), pref_len, ttl));
                }
            }
        }
        if let Some((_, _, ttl)) = best {
            return std::time::Duration::from_secs(ttl);
        }
        std::time::Duration::from_secs(self.default_ttl)
    }
}
