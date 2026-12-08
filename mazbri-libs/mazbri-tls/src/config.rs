/// 由代码构造（bootstrap + 证书管理），不从配置文件反序列化。
#[derive(Debug, Clone)]
pub struct TlsConfig {
    pub cert_service_url: String,
    pub service_identity: String,
    pub renewal_threshold_days: i64,
    pub cert_service_token: String,
    pub verify_peer: bool,
}

fn default_renewal_threshold() -> i64 {
    30
}

impl Default for TlsConfig {
    fn default() -> Self {
        Self {
            cert_service_url: String::new(),
            service_identity: String::new(),
            renewal_threshold_days: default_renewal_threshold(),
            cert_service_token: String::new(),
            verify_peer: true,
        }
    }
}
